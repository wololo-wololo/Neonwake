//! Static TLS planning for the x86-64 Variant II model. See docs/TLS_LIFECYCLE.md.
//!
//! The planner is pure: it reads checked loader descriptors and computes offsets.
//! It never touches guest memory. TCB/DTV placement is a [`TlsLayout`] parameter,
//! not a fixed console layout; the first-profile values are recorded in the doc.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

use nw_loader::container::dynamic::Tls;
use nw_memory::GuestVa;

mod entry;
mod pool;
pub use entry::{
    Arg, ArgBlock, Entry, EntryContext, EntryKind, EntryRequest, GuestCaller, MAX_ENTRY_AUXV,
    MAX_ENTRY_FRAME_BYTES, MAX_ENTRY_STRINGS, RETURN_SENTINEL,
};
pub(crate) use pool::ThreadIdentity;
pub use pool::{
    DEFAULT_STACK_BYTES, Footprint, MAX_STACK_BYTES, MAX_THREAD_SLOTS, PoolConfig, PoolCreateError,
    ThreadBlock, ThreadPool, footprint,
};

/// Hard upper bounds. A caller's [`TlsCaps`] may be lower, never higher.
pub const MAX_TLS_MODULES: usize = 256;
pub const MAX_STATIC_TLS_BYTES: u64 = 1 << 20;
pub const MAX_TLS_ALIGNMENT: u64 = 64 << 10;
pub const MAX_TCB_BYTES: u64 = 16 << 10;
/// Minimum tp alignment, as amd64 `TLS_TCB_ALIGN`: tp and every TCB word stay
/// aligned whatever the modules need.
pub const MIN_TCB_ALIGN: u64 = 16;

const WORD: u64 = 8;

/// Process-unique, never reused. Generations identify one plan.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
fn fresh() -> Result<u64, Error> {
    NEXT_GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| Error::Overflow)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A cap was exceeded, or a cap itself is above its hard bound.
    Limit,
    Overflow,
    /// Non-power-of-two alignment. 0 means 1, as in ELF.
    Alignment,
    /// Initialized bytes exceed memory bytes.
    TemplateSize,
    /// The TCB/DTV layout parameter is inconsistent.
    Layout,
    /// A TLS relocation's symbol value plus addend lies outside its module's
    /// block.
    Relocation,
    /// A module identity from another plan or outside this plan.
    StaleModule,
    /// A static address query is outside the module's nonempty memory extent.
    AddressRange,
    /// Supplied template bytes do not match the plan's descriptors.
    Template,
    /// Invalid thread pool placement or size.
    Config,
    /// Every thread slot is in use.
    Exhausted,
    /// Threads are still running.
    Busy,
    /// A thread block from another pool or an earlier start.
    StaleThread,
    /// Malformed entry request: a NUL inside a string, auxv type 0, a process
    /// entry without an argument block, or a block register without a block.
    Entry,
    /// The entry frame does not fit the thread's stack.
    Stack,
    /// A return to the entry's sentinel with a stack pointer other than the
    /// entry RSP + 8: the guest left its stack unbalanced.
    UnbalancedReturn,
    /// A guest access overlapped an emulator-written TCB/DTV word whose
    /// console meaning is unproven ([`TcbGuard`]). Nothing was read or written.
    UnprovenTcb,
    Memory(nw_memory::Error),
    /// The operation failed with `cause`, and releasing its partial work also
    /// failed with `cleanup`. Pool construction retains the unfinished resource
    /// ownership in `PoolCreateError` for explicit retry.
    Rollback {
        cause: nw_memory::Error,
        cleanup: nw_memory::Error,
    },
}
impl From<nw_memory::Error> for Error {
    fn from(value: nw_memory::Error) -> Self {
        Self::Memory(value)
    }
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Limit => "tls-limit",
            Self::Overflow => "tls-overflow",
            Self::Alignment => "tls-alignment",
            Self::TemplateSize => "tls-template-size",
            Self::Layout => "tls-layout",
            Self::Relocation => "tls-relocation-range",
            Self::StaleModule => "tls-stale-module",
            Self::AddressRange => "tls-address-range",
            Self::Template => "tls-template-bytes",
            Self::Config => "thread-pool-config",
            Self::Exhausted => "thread-pool-exhausted",
            Self::Busy => "thread-pool-busy",
            Self::StaleThread => "stale-thread-block",
            Self::Entry => "entry-request",
            Self::Stack => "entry-stack-overflow",
            Self::UnbalancedReturn => "entry-unbalanced-return",
            Self::UnprovenTcb => "tls-unproven-tcb-word",
            Self::Memory(_) => "guest-memory-error",
            Self::Rollback { .. } => "thread-pool-rollback-failed",
        }
    }
}

/// Module identity: a 1-based index (the DTPMOD value) plus the generation of
/// the plan that issued it. Lookups check both in O(1).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TlsModuleId {
    index: u16,
    generation: u64,
}
impl TlsModuleId {
    pub fn index(self) -> u16 {
        self.index
    }
    pub fn generation(self) -> u64 {
        self.generation
    }
}

/// Thread control block parameters. The first-profile values (self and DTV
/// words, FreeBSD DTV) are in docs/TLS_LIFECYCLE.md. Offsets are bytes from tp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TlsLayout {
    /// TCB bytes at and above tp. Nonzero.
    pub tcb_bytes: u64,
    /// Alignment of tp, combined with every module's alignment. A power of two,
    /// at least [`MIN_TCB_ALIGN`].
    pub tcb_align: u64,
    /// TCB offset of the word that holds tp itself (`mov rax, fs:0` yields tp).
    pub self_pointer: Option<u64>,
    /// TCB offset of the word that holds the DTV's guest address. `None`: no DTV.
    /// The DTV follows the FreeBSD rtld amd64 format: word 0 = generation,
    /// word 1 = highest module index, word m + 1 = module m's block address.
    pub dtv_pointer: Option<u64>,
}

impl TlsLayout {
    /// The first-profile layout: FreeBSD amd64 `struct tcb { tcb_self; tcb_dtv;
    /// tcb_thread; }` from `sys/x86/include/tls.h`, so `TLS_TCB_SIZE` is 24 bytes
    /// and `TLS_TCB_ALIGN` 16. The self word is at 0 and the DTV word at 8; the
    /// thread word at 16 belongs to the guest's thread library and starts zero.
    /// No errno or handle word is written.
    pub const FREEBSD_AMD64: Self = Self {
        tcb_bytes: 24,
        tcb_align: 16,
        self_pointer: Some(0),
        dtv_pointer: Some(8),
    };
}

/// The emulator-written control words of every thread block in one pool:
/// the bytes at and above each slot's tp that its [`StaticTlsPlan`] fills,
/// the TCB and any DTV. The static TLS blocks below tp and the errno word
/// after each block are outside.
///
/// Only the Variant II self word is independently specified: the x86-64
/// psABI TLS model requires `%fs:0` to hold the thread pointer itself. Every
/// other word (the DTV pointer, the thread-library word, the DTV itself) is a
/// donor layout choice, not a proven console field. So the admitted access is
/// exactly an 8-byte read of a slot's tp + 0 when the layout's self word is
/// at 0; any other read, write or atomic that overlaps any slot's extent,
/// including another thread's, is [`Error::UnprovenTcb`] before it touches
/// memory. Admitting another word is a code change that must cite its
/// evidence. O(1) per check.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TcbGuard {
    /// Slot 0's tp; slot i's is `first + i * stride`.
    first: u64,
    stride: u64,
    slots: u64,
    /// Guarded bytes at and above each tp: TCB, DTV padding and DTV.
    bytes: u64,
    self_word: bool,
}
impl TcbGuard {
    /// No emulator-written control words: a run without a pooled thread
    /// block (the fixture TLS page or an authored register state).
    pub const NONE: Self = Self {
        first: 0,
        stride: 0,
        slots: 0,
        bytes: 0,
        self_word: false,
    };
    /// `slots` blocks of `plan` with tp `first + i * stride`. The pool has
    /// checked that its window fits and that `stride` exceeds a block.
    pub(crate) fn new(plan: &StaticTlsPlan, first: GuestVa, stride: u64, slots: usize) -> Self {
        Self {
            first: first.0,
            stride,
            slots: slots as u64,
            // block_bytes >= static_bytes + tcb_bytes by construction.
            bytes: plan.block_bytes() - plan.static_bytes(),
            self_word: plan.layout().self_pointer == Some(0),
        }
    }
    /// Guarded bytes at and above each slot's tp.
    pub fn bytes(self) -> u64 {
        self.bytes
    }
    /// Whether a read (`write == false`) or write of `len` bytes at
    /// `address` is admitted. O(1): extents are `stride` apart, so only the
    /// first one ending after `address` can be the lowest one it overlaps.
    pub fn check(self, address: GuestVa, len: u64, write: bool) -> Result<(), Error> {
        let end = address.0.saturating_add(len);
        if self.slots == 0 || len == 0 || end <= self.first {
            return Ok(());
        }
        let mut slot = address.0.saturating_sub(self.first) / self.stride;
        let mut tp = self.first.saturating_add(slot.saturating_mul(self.stride));
        if address.0 >= tp.saturating_add(self.bytes) {
            slot += 1;
            tp = tp.saturating_add(self.stride);
        }
        if slot >= self.slots || tp >= end {
            return Ok(());
        }
        if self.self_word && !write && address.0 == tp && len == WORD {
            return Ok(());
        }
        Err(Error::UnprovenTcb)
    }
}

/// The x86-64 TLS relocation kinds (SysV psABI) whose values this plan
/// computes: the general/local-dynamic pair (16, 17) and the initial-exec
/// static offset (18).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsRelocation {
    /// `R_X86_64_DTPMOD64` (16, general/local dynamic): the module's DTPMOD
    /// value, added to the word in place.
    DtpMod64,
    /// `R_X86_64_DTPOFF64` (17, general/local dynamic): offset within the
    /// module's block, added to the word in place.
    DtpOff64,
    /// `R_X86_64_TPOFF64` (18, initial exec): offset from tp, negative in
    /// Variant II; replaces the word in place.
    TpOff64,
}

/// How a relocation kind relates to TLS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsKind {
    /// A kind [`StaticTlsPlan::relocation_value`] computes.
    Supported(TlsRelocation),
    /// Another psABI TLS kind (19-23 and 34-36: `TLSGD`, `TLSLD`, `DTPOFF32`,
    /// `GOTTPOFF`, `TPOFF32` and the TLSDESC family). The linker must reject
    /// it; it is never treated as an ordinary relocation.
    Unsupported,
    /// Not a TLS relocation.
    NotTls,
}
impl TlsKind {
    /// O(1).
    pub fn of(kind: u32) -> Self {
        match kind {
            16 => Self::Supported(TlsRelocation::DtpMod64),
            17 => Self::Supported(TlsRelocation::DtpOff64),
            18 => Self::Supported(TlsRelocation::TpOff64),
            19..=23 | 34..=36 => Self::Unsupported,
            _ => Self::NotTls,
        }
    }
}

/// Caller limits, checked before any per-module work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TlsCaps {
    pub modules: usize,
    /// Static TLS bytes below tp, including alignment padding.
    pub static_bytes: u64,
    pub alignment: u64,
}
impl TlsCaps {
    pub const MAX: Self = Self {
        modules: MAX_TLS_MODULES,
        static_bytes: MAX_STATIC_TLS_BYTES,
        alignment: MAX_TLS_ALIGNMENT,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Slot {
    tp_offset: u64,
    init: u64,
    memory: u64,
}

/// Immutable static TLS layout for one process. A thread block is
/// `[static TLS | TCB | DTV]`, with tp at the start of the TCB, so module m
/// occupies `[tp - tp_offset(m), tp - tp_offset(m) + memory_bytes(m))`.
#[derive(Debug)]
pub struct StaticTlsPlan {
    generation: u64,
    slots: Box<[Slot]>,
    static_bytes: u64,
    alignment: u64,
    layout: TlsLayout,
    dtv: Option<u64>,
    block_bytes: u64,
}

fn round_up(value: u64, align: u64) -> Result<u64, Error> {
    Ok(value.checked_add(align - 1).ok_or(Error::Overflow)? & !(align - 1))
}
fn power_of_two(align: u64) -> Result<(), Error> {
    if align.is_power_of_two() {
        Ok(())
    } else {
        Err(Error::Alignment)
    }
}

impl StaticTlsPlan {
    /// O(K) time and memory for K modules. Module order is the caller's static
    /// module order; module i receives index i + 1.
    pub fn new(modules: &[&Tls], layout: TlsLayout, caps: TlsCaps) -> Result<Self, Error> {
        if caps.modules > MAX_TLS_MODULES
            || caps.static_bytes > MAX_STATIC_TLS_BYTES
            || caps.alignment > MAX_TLS_ALIGNMENT
            || modules.len() > caps.modules
        {
            return Err(Error::Limit);
        }
        power_of_two(layout.tcb_align)?;
        if layout.tcb_align < MIN_TCB_ALIGN {
            return Err(Error::Layout);
        }
        if layout.tcb_align > caps.alignment {
            return Err(Error::Limit);
        }
        if layout.tcb_bytes == 0 || layout.tcb_bytes > MAX_TCB_BYTES {
            return Err(Error::Layout);
        }
        let words = [layout.self_pointer, layout.dtv_pointer];
        for at in words.into_iter().flatten() {
            if !at.is_multiple_of(WORD) || at.checked_add(WORD).is_none_or(|e| e > layout.tcb_bytes)
            {
                return Err(Error::Layout);
            }
        }
        if layout.self_pointer.is_some() && layout.self_pointer == layout.dtv_pointer {
            return Err(Error::Layout);
        }
        let mut slots = Vec::with_capacity(modules.len());
        let mut offset = 0u64;
        let mut alignment = layout.tcb_align;
        for tls in modules {
            // ELF: p_align 0 and 1 both mean no constraint.
            let align = tls.alignment.max(1);
            power_of_two(align)?;
            if align > caps.alignment {
                return Err(Error::Limit);
            }
            if tls.initialized_bytes > tls.memory_bytes {
                return Err(Error::TemplateSize);
            }
            let end = offset
                .checked_add(tls.memory_bytes)
                .ok_or(Error::Overflow)?;
            // FreeBSD amd64 `calculate_tls_offset`: the smallest offset >= end
            // with (-offset) % align == p_vaddr % align, so a block keeps its
            // image's misalignment. Only the low bits of end + p_vaddr matter.
            let residue = end.wrapping_add(tls.address) & (align - 1);
            offset = end
                .checked_add(align.wrapping_sub(residue) & (align - 1))
                .ok_or(Error::Overflow)?;
            if offset > caps.static_bytes {
                return Err(Error::Limit);
            }
            alignment = alignment.max(align);
            slots.push(Slot {
                tp_offset: offset,
                init: tls.initialized_bytes,
                memory: tls.memory_bytes,
            });
        }
        // tp is aligned to every module's alignment, so tp - offset is too.
        let static_bytes = round_up(offset, alignment)?;
        if static_bytes > caps.static_bytes {
            return Err(Error::Limit);
        }
        // Bounded by the caps above; these cannot overflow.
        let tcb_end = static_bytes + layout.tcb_bytes;
        let (dtv, block_bytes) = match layout.dtv_pointer {
            Some(_) => {
                let at = round_up(tcb_end, WORD)?;
                (Some(at), at + WORD * (slots.len() as u64 + 2))
            }
            None => (None, tcb_end),
        };
        Ok(Self {
            generation: fresh()?,
            slots: slots.into_boxed_slice(),
            static_bytes,
            alignment,
            layout,
            dtv,
            block_bytes,
        })
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn len(&self) -> usize {
        self.slots.len()
    }
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
    /// Identity of the module at `position` in the input order.
    pub fn module_id(&self, position: usize) -> Option<TlsModuleId> {
        (position < self.slots.len()).then(|| TlsModuleId {
            index: position as u16 + 1,
            generation: self.generation,
        })
    }
    fn slot(&self, id: TlsModuleId) -> Result<&Slot, Error> {
        if id.generation != self.generation || id.index == 0 {
            return Err(Error::StaleModule);
        }
        self.slots
            .get(usize::from(id.index) - 1)
            .ok_or(Error::StaleModule)
    }
    /// Bytes below tp where the module's block starts. O(1).
    pub fn tp_offset(&self, id: TlsModuleId) -> Result<u64, Error> {
        Ok(self.slot(id)?.tp_offset)
    }
    /// (initialized, memory) bytes of the module's template. O(1).
    pub fn template_bytes(&self, id: TlsModuleId) -> Result<(u64, u64), Error> {
        let slot = self.slot(id)?;
        Ok((slot.init, slot.memory))
    }
    /// The 64-bit word a TLS relocation stores at a target that holds
    /// `in_place`, for a symbol at `value` bytes into module `id`'s block plus
    /// `addend`. O(1). As FreeBSD rtld amd64 `reloc_non_plt`: DTPMOD64 adds
    /// the module index to the word and DTPOFF64 adds `value + addend`
    /// (`TLS_DTV_OFFSET` 0), both with rtld's unsigned wraparound; TPOFF64
    /// replaces the word with `value + addend - tp_offset`, two's complement.
    /// Where rtld would compute an offset outside the block, this rejects:
    /// `value + addend` must lie in `[0, memory_bytes]`, else `Relocation`. A
    /// stale `id` is `StaleModule`.
    pub fn relocation_value(
        &self,
        kind: TlsRelocation,
        id: TlsModuleId,
        value: u64,
        addend: i64,
        in_place: u64,
    ) -> Result<u64, Error> {
        let slot = self.slot(id)?;
        if kind == TlsRelocation::DtpMod64 {
            return Ok(in_place.wrapping_add(u64::from(id.index)));
        }
        let offset = value
            .checked_add_signed(addend)
            .filter(|&o| o <= slot.memory)
            .ok_or(Error::Relocation)?;
        Ok(match kind {
            TlsRelocation::DtpOff64 => in_place.wrapping_add(offset),
            // offset <= memory <= tp_offset, so this is the negative distance.
            _ => offset.wrapping_sub(slot.tp_offset),
        })
    }
    /// Bytes below tp: the static TLS area, including padding. Also tp's
    /// offset within a thread block.
    pub fn static_bytes(&self) -> u64 {
        self.static_bytes
    }
    /// Required alignment of tp (and of a thread block's start).
    pub fn alignment(&self) -> u64 {
        self.alignment
    }
    pub fn layout(&self) -> TlsLayout {
        self.layout
    }
    /// Offset of the DTV from the block start, if the layout has one.
    pub fn dtv_offset(&self) -> Option<u64> {
        self.dtv
    }
    /// Size of one thread block: static TLS, TCB and DTV.
    pub fn block_bytes(&self) -> u64 {
        self.block_bytes
    }
}

#[cfg(test)]
mod tests;
