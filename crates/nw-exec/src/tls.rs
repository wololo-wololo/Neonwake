//! Static TLS planning for the x86-64 Variant II model. See docs/TLS_LIFECYCLE.md.
//!
//! The planner is pure: it reads checked loader descriptors and computes offsets.
//! It never touches guest memory. TCB/DTV placement is a [`TlsLayout`] parameter,
//! not a fixed console layout; that layout is a pending joint #63/#64/#66 decision.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

use nw_loader::container::dynamic::Tls;

mod entry;
mod pool;
pub use entry::{
    Arg, ArgBlock, EntryContext, EntryKind, EntryRequest, GuestCaller, MAX_ENTRY_AUXV,
    MAX_ENTRY_FRAME_BYTES, MAX_ENTRY_STRINGS, RETURN_SENTINEL,
};
pub use pool::{
    DEFAULT_STACK_BYTES, MAX_STACK_BYTES, MAX_THREAD_SLOTS, PoolConfig, ThreadBlock, ThreadPool,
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
    /// `p_vaddr % p_align != 0`; rejected in the first profile.
    Misaligned,
    /// Initialized bytes exceed memory bytes.
    TemplateSize,
    /// The TCB/DTV layout parameter is inconsistent.
    Layout,
    /// A module identity from another plan or outside this plan.
    StaleModule,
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
    Memory(nw_memory::Error),
    /// The operation failed with `cause`, and releasing its partial work also
    /// failed with `cleanup`. The leftover memory is not retried by the pool;
    /// only `Memory::shutdown` reclaims it.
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
            Self::Misaligned => "tls-misaligned-template",
            Self::TemplateSize => "tls-template-size",
            Self::Layout => "tls-layout",
            Self::StaleModule => "tls-stale-module",
            Self::Template => "tls-template-bytes",
            Self::Config => "thread-pool-config",
            Self::Exhausted => "thread-pool-exhausted",
            Self::Busy => "thread-pool-busy",
            Self::StaleThread => "stale-thread-block",
            Self::Entry => "entry-request",
            Self::Stack => "entry-stack-overflow",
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

/// Thread control block parameters. Provisional: the real offsets, and whether a
/// DTV exists, are a pending joint #63/#64/#66 decision. Offsets are bytes from tp.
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
            if !tls.address.is_multiple_of(align) {
                return Err(Error::Misaligned);
            }
            let end = offset
                .checked_add(tls.memory_bytes)
                .ok_or(Error::Overflow)?;
            offset = round_up(end, align)?;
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
