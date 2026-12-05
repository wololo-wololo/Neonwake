//! Canonical x86-64 subset execution with logical guest RIP/RSP. Rust helpers
//! never run on the guest stack. Every access uses the current coordinator epoch.
#![forbid(unsafe_code)]
mod flags;
mod ir;
#[cfg(all(windows, target_arch = "x86_64"))]
mod native_run;
mod report;
mod run;
mod step;
mod vector;
use crate::tls::TcbGuard;
use crate::{
    Error,
    coordinator::{Coordinator, ImportId, MemoryPort, Participant},
};
#[cfg(all(windows, target_arch = "x86_64"))]
pub use native_run::NativeConfig;
use nw_memory::{ByteRange, CpuLease, GuestVa, Memory};
pub use report::{Failure, Phase, Summary};
pub(crate) use run::call_frame;
pub use run::{Outcome, StopReason};
use std::collections::BTreeMap;

pub const MAX_CODE_RANGES: usize = 4096;
pub const MAX_IMAGE_BYTES: u64 = 64 << 20;

fn guest_range(address: u64, len: usize) -> Result<GuestVa, Error> {
    // The admitted guest user address profile is lower canonical 48-bit x86-64.
    // Do not turn a noncanonical operand into a usable host/model address.
    if address >= 1 << 47
        || address
            .checked_add(len as u64)
            .is_none_or(|end| end > 1 << 47)
    {
        return Err(Error::Range);
    }
    Ok(GuestVa(address))
}
/// [`guest_range`] that also refuses unproven emulator-written TCB/DTV
/// words of the running thread's pool. O(1).
fn access(tcb: TcbGuard, address: u64, len: usize, write: bool) -> Result<GuestVa, Error> {
    let at = guest_range(address, len)?;
    tcb.check(at, len as u64, write)?;
    Ok(at)
}

/// Architectural state. GPR order is RAX,RCX,RDX,RBX,RSP,RBP,RSI,RDI,
/// R8..R15. FS/GS are logical guest bases, never host TLS or host pointers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Registers {
    pub gpr: [u64; 16],
    /// YMM0..15 as little-endian bytes. Admitted VEX.128 operations with a
    /// vector destination write the low 16 bytes and zero the high 16;
    /// admitted VEX.256 moves write all 32; those with an r64/m64 destination
    /// leave every vector unchanged.
    pub ymm: [[u8; 32]; 16],
    pub rip: u64,
    pub flags: u64,
    pub fs: u64,
    pub gs: u64,
    /// Not architectural: the thread pool's emulator-written TCB/DTV words,
    /// which every memory access refuses except a psABI self word read
    /// ([`TcbGuard`]). Read-only like the segment bases. Runs take it from
    /// their [`crate::tls::Entry`]; a caller of [`Machine::step`] with
    /// authored registers supplies it (`Default` is [`TcbGuard::NONE`]).
    pub tcb: TcbGuard,
}
impl Default for Registers {
    fn default() -> Self {
        Self {
            gpr: [0; 16],
            ymm: [[0; 32]; 16],
            rip: 0,
            flags: 2,
            fs: 0,
            gs: 0,
            tcb: TcbGuard::NONE,
        }
    }
}
impl Registers {
    pub fn args(&self) -> [u64; 6] {
        [
            self.gpr[7],
            self.gpr[6],
            self.gpr[2],
            self.gpr[1],
            self.gpr[8],
            self.gpr[9],
        ]
    }
    pub fn set_args(&mut self, args: [u64; 6]) {
        for (index, value) in [7, 6, 2, 1, 8, 9].into_iter().zip(args) {
            self.gpr[index] = value;
        }
    }
}

struct CodeRange {
    range: ByteRange,
    lease: CpuLease,
}
/// Pins executing source backings across CPU, service and GPU phases. No writable
/// alias can acquire them. Instructions are fetched/decoded on demand, so callers
/// need executable extents, not a complete list of fixture function boundaries.
pub struct Machine {
    #[cfg(all(windows, target_arch = "x86_64"))]
    native: Option<NativeConfig>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    native_counts: [std::sync::atomic::AtomicU64; 2],
    memory: Memory,
    code: Vec<CodeRange>,
    imports: BTreeMap<GuestVa, ImportId>,
    /// Import IDs at or above this are deferred-stop traps
    /// (docs/BOUNDED_STARTUP.md): reaching one stops the call in the Machine
    /// with `MissingImport` at the import address, never asking a provider.
    traps_from: Option<ImportId>,
}

/// The authored no-op cleanup procedure (#140): one `ret`. A host that has
/// no cleanup of its own writes these bytes into an executable range it owns
/// and retains for the Machine (a [`Machine::from_ranges`] extent), then
/// passes their address to `InitializedEntry::crt`. Calling it changes no
/// guest state; loader-owned finalization stays with `init::Lifecycle`.
pub const CLEANUP_STUB: [u8; 1] = [0xc3];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Continue,
    Import(ImportId),
    Return,
}

impl Machine {
    pub(crate) fn check_session<P: MemoryPort>(
        &self,
        coordinator: &Coordinator<P>,
    ) -> Result<(), Error> {
        coordinator.check_memory(&self.memory)
    }

    pub(crate) fn check_participant<P: MemoryPort>(
        &self,
        participant: &Participant<P>,
    ) -> Result<(), Error> {
        participant.check_memory(&self.memory)
    }
    /// A scalar call must start in retained code, never a logical import slot.
    /// Individual instructions remain checked when reached; this is not a full
    /// function or target-title compatibility proof.
    pub(crate) fn check_entry(&self, entry: GuestVa) -> Result<(), Error> {
        if self.imports.contains_key(&entry) {
            return Err(Error::MissingFunction);
        }
        self.range(entry.0)
            .map(|_| ())
            .map_err(|_| Error::MissingFunction)
    }

    /// Whether `at` is callable here as the cleanup procedure a CRT process
    /// entry receives in RSI (#140): nonzero, in retained code and not an
    /// import slot, else `MissingFunction`. The admitted CRT registers it
    /// with the guest C library's `atexit` without a null test, so a null or
    /// unmapped one is refused before the entry starts. O(log R) for R code
    /// ranges.
    pub(crate) fn check_cleanup(&self, at: GuestVa) -> Result<(), Error> {
        if at.0 == 0 {
            return Err(Error::MissingFunction);
        }
        self.check_entry(at)
    }

    pub fn new(
        program: &nw_loader::LoadedProgram,
        imports: &[(GuestVa, ImportId)],
    ) -> Result<Self, Error> {
        let ranges: Result<Vec<_>, _> = program
            .modules()
            .iter()
            .flat_map(|m| m.segments())
            .filter(|s| s.segment().executable() && s.segment().initialized_bytes() != 0)
            .map(|s| {
                ByteRange::new(
                    s.segment().range().start(),
                    s.segment().initialized_bytes() as u64,
                )
            })
            .collect();
        Self::from_ranges(program.memory(), &ranges?, imports)
    }
    /// Explicit executable extents for authored inputs. The interpreter checks
    /// instructions and memory itself; declaring a range never executes raw bytes.
    pub fn from_ranges(
        memory: &Memory,
        ranges: &[ByteRange],
        imports: &[(GuestVa, ImportId)],
    ) -> Result<Self, Error> {
        Self::with_limit(memory, ranges, imports, MAX_IMAGE_BYTES)
    }
    /// As [`Self::from_ranges`] with an explicit aggregate byte cap, for extents
    /// that an owner derived from final linked views and accounted itself
    /// (`crate::startup`). Admission work is O(K log K) in K ranges and does not
    /// grow with code bytes, so `max_bytes` bounds admitted storage, not work.
    pub(crate) fn with_limit(
        memory: &Memory,
        ranges: &[ByteRange],
        imports: &[(GuestVa, ImportId)],
        max_bytes: u64,
    ) -> Result<Self, Error> {
        if ranges.is_empty() || ranges.len() > MAX_CODE_RANGES || imports.len() > MAX_CODE_RANGES {
            return Err(Error::Limit);
        }
        let total = ranges
            .iter()
            .try_fold(0u64, |sum, r| sum.checked_add(r.len()))
            .ok_or(Error::Limit)?;
        if total > max_bytes {
            return Err(Error::Limit);
        }
        let mut ranges = ranges.to_vec();
        ranges.sort_unstable_by_key(|r| r.start());
        if ranges
            .windows(2)
            .any(|p| p[0].start().0 + p[0].len() > p[1].start().0)
        {
            return Err(Error::Range);
        }
        let mut code = Vec::with_capacity(ranges.len());
        for range in ranges {
            guest_range(
                range.start().0,
                usize::try_from(range.len()).map_err(|_| Error::Limit)?,
            )?;
            let mapping = memory.resolve(range)?;
            let lease = memory.try_lease_read(mapping)?;
            code.push(CodeRange { range, lease });
        }
        let mut table = BTreeMap::new();
        for &(address, id) in imports {
            guest_range(address.0, 1)?;
            if table.insert(address, id).is_some() {
                return Err(Error::MissingImport);
            }
        }
        Ok(Self {
            #[cfg(all(windows, target_arch = "x86_64"))]
            native: None,
            #[cfg(all(windows, target_arch = "x86_64"))]
            native_counts: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            memory: memory.clone(),
            code,
            imports: table,
            traps_from: None,
        })
    }
    /// Makes every import ID at or above `first` a trap. An owner that built
    /// the import table with its deferred-stop entries last (`crate::startup`)
    /// sets this once, before any run. O(1).
    pub(crate) fn with_traps_from(mut self, first: ImportId) -> Self {
        self.traps_from = Some(first);
        self
    }
    fn range(&self, ip: u64) -> Result<&CodeRange, Error> {
        let i = self.code.partition_point(|c| c.range.start().0 <= ip);
        let c = i
            .checked_sub(1)
            .and_then(|i| self.code.get(i))
            .ok_or(Error::Range)?;
        if ip >= c.range.start().0 + c.range.len() {
            return Err(Error::Range);
        }
        Ok(c)
    }
    fn target(&self, ip: u64) -> Result<(), Error> {
        if self.imports.contains_key(&GuestVa(ip)) {
            Ok(())
        } else {
            self.range(ip).map(|_| ())
        }
    }
    fn decode<P: MemoryPort>(
        &self,
        p: &Participant<P>,
        ip: u64,
    ) -> Result<ir::Decoded, (Phase, Error)> {
        let c = self.range(ip).map_err(|error| (Phase::Fetch, error))?;
        let size = (c.range.start().0 + c.range.len() - ip).min(15) as usize;
        let mut bytes = [0; 15];
        p.read_code(&c.lease, GuestVa(ip), &mut bytes[..size])
            .map_err(|error| (Phase::Fetch, error))?;
        ir::decode(ip, &bytes[..size]).map_err(|error| (Phase::Decode, error))
    }
    /// One instruction, committing registers only after its memory operation.
    /// Returns logical import/return events; no native callback or host PC leaks.
    /// An authored single-step entry point: the TCB guard is the supplied
    /// `r.tcb`, so pooled-thread execution uses [`Self::run`] with an `Entry`.
    pub fn step<P: MemoryPort>(
        &self,
        p: &mut Participant<P>,
        r: &mut Registers,
    ) -> Result<Event, Error> {
        self.step_reported(p, r).map_err(|(_, error)| error)
    }

    fn step_reported<P: MemoryPort>(
        &self,
        p: &mut Participant<P>,
        r: &mut Registers,
    ) -> Result<Event, (Phase, Error)> {
        p.check_memory(&self.memory)
            .map_err(|error| (Phase::Admission, error))?;
        p.safepoint().map_err(|error| (Phase::Safepoint, error))?;
        let _cpu = p
            .instruction_cpu()
            .map_err(|error| (Phase::Safepoint, error))?;
        let instruction = self.decode(p, r.rip)?;
        step::execute(self, p, r, instruction).map_err(|error| (Phase::Instruction, error))
    }
}
