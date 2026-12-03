//! The first concrete providers and their dispatcher (#67 slice 7).
//!
//! [`Service`] names the repository's own abstract service identities, each
//! with one typed [`Signature`]. A registry entry implements a service when
//! the catalog given to [`Dispatcher::new`] says so and the signatures are
//! identical. The dispatcher maps each preflight binding (its position is
//! the [`ImportId`]) to a service once, so a call costs one O(1) index
//! before the provider's own work.
use super::errno::Errno;
use super::files::{Files, PATH_MAX, Plan, STAT_LEN, SeekPlan};
use super::reads::{ReadPath, Reads};
use super::sync::{Objects, Step, finished};
use super::waits::{Handle, Kind, Limits, WaitError, Waits};
use super::{
    Arg, Args, Bound, Len, Null, Provider, ProviderKey, Registry, Ret, Signature, Status, Value,
    Width, decode,
};
use crate::Error;
use crate::coordinator::{
    Coordinator, ImportId, MemoryPort, Notifier, ParticipantId, Request, Sealed, ServiceAccess,
    WaitToken,
};
use nw_kernel::{GuestClock, Services};
use std::fmt;

/// An abstract startup service. Names are the repository's own; binding a
/// console import to one is the private requirement matrix's decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Service {
    /// `(path, flags) -> fd`.
    FileOpen,
    /// `(fd) -> 0`.
    FileClose,
    /// `(fd, buffer, len) -> bytes read` at the descriptor offset.
    FileRead,
    /// `(fd, buffer, len, offset) -> bytes read`; the offset is unchanged.
    FilePread,
    /// `(fd, offset, whence) -> new offset`.
    FileSeek,
    /// `(fd, record) -> 0`, writing a STAT_LEN-byte record.
    FileStat,
    /// `(path, record) -> 0`, writing a STAT_LEN-byte record.
    PathStat,
    /// `(handle out, reset, initially signalled) -> 0`.
    EventCreate,
    /// `(handle) -> 0`.
    EventSignal,
    /// `(handle, timeout ns) -> 0`.
    EventWait,
    /// `(handle) -> 0`.
    EventClose,
    /// `(handle out) -> 0`.
    MutexCreate,
    /// `(handle, timeout ns) -> 0`.
    MutexLock,
    /// `(handle) -> 0`, EBUSY when owned.
    MutexTrylock,
    /// `(handle) -> 0`.
    MutexUnlock,
    /// `(handle) -> 0`.
    MutexClose,
}

const FD: Arg = Arg::Int {
    width: Width::W32,
    signed: true,
};
const U32: Arg = Arg::Int {
    width: Width::W32,
    signed: false,
};
const U64: Arg = Arg::Int {
    width: Width::W64,
    signed: false,
};
const I64: Arg = Arg::Int {
    width: Width::W64,
    signed: true,
};
const PATH: Arg = Arg::Str {
    max: PATH_MAX,
    null: Null::Rejected,
};
/// A read destination address. It is not a marshalled buffer: FreeBSD
/// checks only the bytes a read copies (prefix semantics), and a read may
/// be longer than any marshalling cap. Every write is checked first.
const DESTINATION: Arg = U64;
const RECORD: Arg = Arg::Out {
    len: Len::Fixed(STAT_LEN as u32),
    null: Null::Rejected,
};
const HANDLE_OUT: Arg = Arg::Out {
    len: Len::Fixed(8),
    null: Null::Rejected,
};
/// `int`: 0 or a negated error.
const STATUS: Ret = Ret::Int {
    width: Width::W32,
    signed: true,
};
/// `ssize_t` / `off_t`: a count or offset, or a negated error.
const SIZE: Ret = Ret::Int {
    width: Width::W64,
    signed: true,
};
const fn signature(args: &'static [Arg], ret: Ret) -> Signature {
    Signature { args, ret }
}

impl Service {
    pub const ALL: [Self; 16] = [
        Self::FileOpen,
        Self::FileClose,
        Self::FileRead,
        Self::FilePread,
        Self::FileSeek,
        Self::FileStat,
        Self::PathStat,
        Self::EventCreate,
        Self::EventSignal,
        Self::EventWait,
        Self::EventClose,
        Self::MutexCreate,
        Self::MutexLock,
        Self::MutexTrylock,
        Self::MutexUnlock,
        Self::MutexClose,
    ];

    /// Whether argument `i` is a path, so that an unterminated string is
    /// ENAMETOOLONG rather than EINVAL.
    fn path_arg(self, i: usize) -> bool {
        matches!(self, Self::FileOpen | Self::PathStat) && i == 0
    }

    /// The declared System V signature. O(1).
    pub fn signature(self) -> Signature {
        match self {
            Self::FileOpen => signature(&[PATH, U32], STATUS),
            Self::FileClose => signature(&[FD], STATUS),
            Self::FileRead => signature(&[FD, DESTINATION, U64], SIZE),
            Self::FilePread => signature(&[FD, DESTINATION, U64, I64], SIZE),
            Self::FileSeek => signature(&[FD, I64, FD], SIZE),
            Self::FileStat => signature(&[FD, RECORD], STATUS),
            Self::PathStat => signature(&[PATH, RECORD], STATUS),
            Self::EventCreate => signature(&[HANDLE_OUT, U32, U32], STATUS),
            Self::MutexCreate => signature(&[HANDLE_OUT], STATUS),
            Self::EventWait | Self::MutexLock => signature(&[U64, U64], STATUS),
            Self::EventSignal
            | Self::EventClose
            | Self::MutexTrylock
            | Self::MutexUnlock
            | Self::MutexClose => signature(&[U64], STATUS),
        }
    }
    /// An implemented provider of this service under `key`.
    pub fn provider(self, key: ProviderKey<'static>) -> Provider {
        Provider {
            key,
            signature: self.signature(),
            status: Status::Implemented,
        }
    }
}

/// Why a dispatcher could not be built. Redacted: indexes only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchError {
    /// Catalog index whose key is not in the registry.
    Unknown(usize),
    /// Catalog index whose service signature differs from the registered one.
    Signature(usize),
    /// Catalog index naming a provider an earlier entry already named.
    Duplicate(usize),
    /// Import id bound to an implemented provider no catalog entry handles.
    Unhandled(usize),
    /// A binding names a provider outside the registry.
    Binding(usize),
    /// A read limit is zero.
    Limits,
    /// A host reader thread could not start.
    Thread,
    Allocation,
}
impl DispatchError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unknown(_) => "dispatch-provider-unknown",
            Self::Signature(_) => "dispatch-signature-mismatch",
            Self::Duplicate(_) => "dispatch-provider-duplicate",
            Self::Unhandled(_) => "dispatch-import-unhandled",
            Self::Binding(_) => "dispatch-binding-invalid",
            Self::Limits => "dispatch-limits-invalid",
            Self::Thread => "dispatch-thread-failed",
            Self::Allocation => "dispatch-allocation-failed",
        }
    }
}
impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for DispatchError {}

/// The driver's provider state: the import table, the descriptor table and
/// the sync objects. Every call runs on the driver thread in a sealed epoch.
pub struct Dispatcher {
    /// The same session the host reader pool wakes. Provider state never moves
    /// between coordinators, even when their guest addresses match.
    owner: Notifier,
    /// `ImportId` -> service; `None` for a weak import bound to a
    /// diagnostic trap, which stops the session when called.
    by_import: Box<[Option<Service>]>,
    files: Files,
    reads: Reads,
    sync: Objects,
}

fn table<T: Clone>(len: usize, fill: T) -> Result<Box<[T]>, DispatchError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| DispatchError::Allocation)?;
    v.resize(len, fill);
    Ok(v.into_boxed_slice())
}

/// An unsigned or signed decoded integer as its 64-bit pattern.
fn int(args: &Args, i: usize) -> Result<i64, Error> {
    match args.value(i) {
        Some(Value::Unsigned(v)) => Ok(v as i64),
        Some(Value::Signed(v)) => Ok(v),
        // Signatures are fixed above, so this is a provider bug.
        _ => Err(Error::Host),
    }
}

impl Dispatcher {
    /// Builds the import table from preflight `bindings` (position = import
    /// id) and a `catalog` naming which registry key implements which
    /// service. Every catalog key must be registered with exactly the
    /// service's signature, once. Every binding to an `Implemented`
    /// provider must be handled; a binding to a `DiagnosticTrap` traps.
    /// O(C log P + I + P) time and O(I + P) memory for C catalog entries,
    /// P providers and I bindings. Files are opened through `files`; sync
    /// deadlines use `clock`; `reads` sizes the read path and starts its
    /// host reader threads, which wake the driver through its notifier
    /// (`Coordinator::notifier`) when read work lands.
    pub fn new(
        registry: &Registry,
        bindings: &[Bound],
        catalog: &[(ProviderKey<'static>, Service)],
        files: Services,
        clock: GuestClock,
        limits: Limits,
        reads: ReadPath,
    ) -> Result<Self, DispatchError> {
        if !reads.limits.valid() {
            return Err(DispatchError::Limits);
        }
        let mut handlers = table(registry.len(), None)?;
        for (i, &(key, service)) in catalog.iter().enumerate() {
            let id = registry.find(key).map_err(|_| DispatchError::Unknown(i))?;
            let slot = &mut handlers[id.0 as usize];
            if registry.providers[id.0 as usize].signature != service.signature() {
                return Err(DispatchError::Signature(i));
            }
            if slot.replace(service).is_some() {
                return Err(DispatchError::Duplicate(i));
            }
        }
        let mut by_import = table(bindings.len(), None)?;
        for (import, bound) in bindings.iter().enumerate() {
            let index = bound.provider.0 as usize;
            let provider = registry
                .get(bound.provider)
                .ok_or(DispatchError::Binding(import))?;
            by_import[import] = match (provider.status, handlers[index]) {
                (Status::Implemented, Some(service)) => Some(service),
                (Status::Implemented, None) => return Err(DispatchError::Unhandled(import)),
                (Status::DiagnosticTrap, _) => None,
                (Status::Unsupported, _) => return Err(DispatchError::Binding(import)),
            };
        }
        Ok(Self {
            owner: reads.notifier.clone(),
            by_import,
            reads: Reads::new(reads.limits, &files, reads.notifier)
                .map_err(|_| DispatchError::Thread)?,
            files: Files::new(files),
            sync: Objects::new(clock, limits),
        })
    }

    /// The service bound to `import`, if it is implemented. O(1).
    pub fn service(&self, import: ImportId) -> Option<Service> {
        self.by_import.get(import.0 as usize).copied().flatten()
    }

    /// Gives a participant its guest thread (see [`Waits::thread`]). Call
    /// it once per participant before its first sync call.
    pub fn attach(&mut self, participant: ParticipantId) -> Result<Handle, WaitError> {
        self.sync.attach(participant)
    }
    /// Records the exit of a participant's guest thread: every mutex it
    /// still owns becomes abandoned (ENOTRECOVERABLE for its waiters). A
    /// detached thread's object is released now; a `joinable` one stays
    /// until a join takes its exit value (`Waits` releases it then).
    pub fn detach(
        &mut self,
        participant: ParticipantId,
        value: u64,
        joinable: bool,
    ) -> Result<usize, WaitError> {
        self.sync.detach(participant, value, joinable)
    }
    /// The wait table, for `expire` and `next_deadline` in the driver loop.
    pub fn waits(&mut self) -> &mut Waits<WaitToken> {
        &mut self.sync.waits
    }
    pub fn clock(&self) -> &GuestClock {
        &self.sync.clock
    }
    /// Open guest file descriptors.
    pub fn open_files(&self) -> usize {
        self.files.open_count()
    }
    /// Reads in flight on the host reader pool.
    pub fn reads_in_flight(&self) -> usize {
        self.reads.len()
    }
    /// Asynchronous read slices copied so far, for cost tests.
    #[cfg(test)]
    pub(super) fn read_slices(&self) -> u64 {
        self.reads.slices
    }
    /// Holds (or releases) every read copy, so a test can act while reads
    /// are in flight.
    #[cfg(test)]
    pub(super) fn hold_reads(&mut self, held: bool) {
        self.reads.hooks.held = held;
    }
    /// Seeks blocked behind a read at their descriptor offset.
    #[cfg(test)]
    pub(super) fn seeks_waiting(&self) -> usize {
        self.reads.seeks_waiting()
    }
    /// Whether a host reader has finished a slice not yet copied.
    #[cfg(test)]
    pub(super) fn slice_landed(&self) -> bool {
        self.reads.landed()
    }
    /// The read path's test hooks.
    #[cfg(test)]
    pub(super) fn read_hooks(&mut self) -> &mut super::reads::Hooks {
        &mut self.reads.hooks
    }
    /// Reader threads still running, readable after the dispatcher drops.
    #[cfg(test)]
    pub(super) fn live_readers(&self) -> Box<dyn Fn() -> usize + Send + Sync> {
        self.reads.live_readers()
    }
    /// Replaces the reader pool with one whose readers sleep `delay` before
    /// each host read.
    #[cfg(test)]
    pub(super) fn delay_readers(
        &mut self,
        reads: ReadPath,
        delay: std::time::Duration,
    ) -> Result<(), Error> {
        self.reads = Reads::delayed(reads.limits, &self.files.services, reads.notifier, delay)?;
        Ok(())
    }
    /// Read slices in the host pool or awaiting their copy.
    #[cfg(test)]
    pub(super) fn slices_outstanding(&self) -> u32 {
        self.reads.outstanding()
    }
    /// The most bytes one sealed epoch copied for reads.
    #[cfg(test)]
    pub(super) fn max_epoch_copy(&self) -> usize {
        self.reads.max_copied
    }
    /// Whether a sealed epoch has work even if no participant calls: a
    /// resolved wait, a finished read slice or a seek that ran. The driver
    /// seals another epoch while this holds; otherwise it waits in
    /// `Coordinator::wait_for_request` (a landed slice notifies it).
    pub fn has_ready(&self) -> bool {
        self.sync.waits.has_ready() || self.reads.has_ready()
    }
    /// Removes every blocked wait and read and returns their tokens. For
    /// after `Coordinator::cancel`, `close` or `abort` only (see
    /// `Waits::drain`). A read still in a host reader is dropped when it
    /// comes back; nothing is written after this.
    pub fn drain(&mut self) -> Result<Vec<WaitToken>, Error> {
        let mut tokens = self.sync.waits.drain();
        tokens.extend(self.reads.drain(&mut self.files)?);
        Ok(tokens)
    }

    /// Serves one import call of a sealed epoch: decodes it against the
    /// bound service's signature, runs the provider and answers with
    /// [`Coordinator::respond`] (a value or a negated guest error) or, for
    /// a wait that cannot finish now, [`Coordinator::block`]. `Err` is a
    /// host failure that the driver answers with [`Coordinator::abort`]:
    /// an unbound import or a diagnostic trap (`MissingImport`), a copy
    /// failure, contention or a kernel failure. O(1) dispatch, then the
    /// provider's cost.
    pub fn serve<P: MemoryPort + 'static>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        request: Request,
    ) -> Result<(), Error> {
        coordinator.check_service(sealed, &self.owner)?;
        let service = self.service(request.import).ok_or(Error::MissingImport)?;
        let signature = service.signature();
        let answer = match service {
            Service::EventWait | Service::MutexLock | Service::MutexTrylock => {
                match coordinator.service(sealed, |access| decode(access, &signature, &request))? {
                    Err(fault) => Err(Errno::of_fault(fault, false)),
                    Ok(args) => {
                        let (kind, timeout) = match service {
                            Service::EventWait => (Kind::Event, Some(int(&args, 1)? as u64)),
                            Service::MutexLock => (Kind::Mutex, Some(int(&args, 1)? as u64)),
                            _ => (Kind::Mutex, None),
                        };
                        let raw = int(&args, 0)? as u64;
                        let cookie = service as u64;
                        match self
                            .sync
                            .wait(participant, kind, raw, timeout, cookie, || {
                                coordinator.block(sealed, participant)
                            })? {
                            Step::Blocked => return Ok(()),
                            Step::Answer(answer) => answer,
                        }
                    }
                }
            }
            Service::FileRead | Service::FilePread => {
                let sync_max = self.reads.sync_max();
                let files = &mut self.files;
                let plan = coordinator.service(sealed, |access| {
                    let args = match decode(access, &signature, &request)? {
                        Ok(args) => args,
                        Err(fault) => return Ok(Plan::Answer(Err(Errno::of_fault(fault, false)))),
                    };
                    let at = match service {
                        Service::FilePread => Some(int(&args, 3)?),
                        _ => None,
                    };
                    let (fd, address, len) = (int(&args, 0)?, int(&args, 1)?, int(&args, 2)?);
                    match files.plan(fd, address as u64, len as u64, at, sync_max) {
                        Plan::Now(call) => files.read_now(access, call).map(Plan::Answer),
                        plan => Ok(plan),
                    }
                })?;
                match plan {
                    Plan::Answer(answer) => answer,
                    Plan::Later(call) => {
                        let token = coordinator.block(sealed, participant)?;
                        return self.reads.start(&mut self.files, call, token);
                    }
                    Plan::Now(_) => return Err(Error::Host),
                }
            }
            Service::FileSeek => {
                let files = &mut self.files;
                let plan = coordinator.service(sealed, |access| {
                    Ok(match decode(access, &signature, &request)? {
                        Err(fault) => Err(Errno::of_fault(fault, false)),
                        Ok(args) => Ok((int(&args, 0)?, int(&args, 1)?, int(&args, 2)?)),
                    })
                })?;
                match plan
                    .map(|(fd, offset, whence)| (files.seek(fd, offset, whence), offset, whence))
                {
                    Err(errno) => Err(errno),
                    Ok((SeekPlan::Answer(answer), ..)) => answer,
                    Ok((SeekPlan::Later(file), offset, whence)) => {
                        let token = coordinator.block(sealed, participant)?;
                        return self
                            .reads
                            .start_seek(&mut self.files, file, offset, whence, token);
                    }
                }
            }
            _ => coordinator.service(sealed, |access| {
                self.call(access, service, &signature, &request, participant)
            })?,
        };
        let rax = answer.unwrap_or_else(Errno::ret);
        coordinator.respond(sealed, participant, signature.ret.reply(rax))
    }

    /// Runs a provider that answers within this service call.
    fn call<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        service: Service,
        signature: &Signature,
        request: &Request,
        participant: ParticipantId,
    ) -> Result<Result<u64, Errno>, Error> {
        let args = match decode(access, signature, request)? {
            Ok(args) => args,
            Err(fault) => return Ok(Err(Errno::of_fault(fault, service.path_arg(fault.arg)))),
        };
        let path = || args.input(0).ok_or(Error::Host);
        match service {
            Service::FileOpen => self.files.open(path()?, int(&args, 1)? as u32),
            Service::FileClose => self.files.close(int(&args, 0)?),
            Service::FileStat => match self.files.fstat(int(&args, 0)?) {
                Ok(record) => deliver(access, &args, &record),
                Err(errno) => Ok(Err(errno)),
            },
            Service::PathStat => match self.files.stat(path()?)? {
                Ok(record) => deliver(access, &args, &record),
                Err(errno) => Ok(Err(errno)),
            },
            Service::EventCreate => {
                let created = self
                    .sync
                    .event(int(&args, 1)? as u64, int(&args, 2)? != 0)?;
                self.created(access, &args, created)
            }
            Service::MutexCreate => {
                let created = self.sync.mutex()?;
                self.created(access, &args, created)
            }
            Service::EventSignal => self.sync.signal(int(&args, 0)? as u64),
            Service::EventClose => self.sync.close(int(&args, 0)? as u64, Kind::Event),
            Service::MutexClose => self.sync.close(int(&args, 0)? as u64, Kind::Mutex),
            Service::MutexUnlock => self.sync.unlock(participant, int(&args, 0)? as u64),
            Service::EventWait
            | Service::MutexLock
            | Service::MutexTrylock
            | Service::FileRead
            | Service::FileSeek
            | Service::FilePread => Err(Error::Host),
        }
    }

    /// Delivers a new handle through output 0. If the destination faults
    /// at write time the object is closed again, so a failed create leaves
    /// nothing behind.
    fn created<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        args: &Args,
        created: Result<Handle, Errno>,
    ) -> Result<Result<u64, Errno>, Error> {
        let handle = match created {
            Ok(handle) => handle,
            Err(errno) => return Ok(Err(errno)),
        };
        match deliver(access, args, &handle.raw().to_le_bytes())? {
            Ok(value) => Ok(Ok(value)),
            Err(errno) => {
                self.sync.undo(handle)?;
                Ok(Err(errno))
            }
        }
    }

    /// In a sealed epoch: completes every resolved sync wait of an earlier
    /// epoch with its guest code in its service's result type (see
    /// [`Waits::complete_ready`]), then copies finished read slices (at
    /// most one slice of bytes per epoch) and completes finished reads.
    /// Returns the calls completed; a host failure comes back with the
    /// count so far for [`Coordinator::abort`].
    pub fn complete_ready<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
    ) -> Result<usize, (usize, Error)> {
        coordinator
            .check_service(sealed, &self.owner)
            .map_err(|error| (0, error))?;
        let waits = self
            .sync
            .waits
            .complete_ready(coordinator, sealed, |_, completion| {
                let rax = finished(completion.outcome)?.unwrap_or_else(Errno::ret);
                let service = Service::ALL
                    .get(completion.cookie as usize)
                    .ok_or(Error::Host)?;
                Ok(service.signature().ret.reply(rax))
            })?;
        self.reads
            .pump(&mut self.files, coordinator, sealed)
            .map(|n| waits + n)
            .map_err(|(n, error)| (waits + n, error))
    }
}

/// Writes one staged output, all or nothing; a fault is EFAULT.
fn deliver<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    args: &Args,
    bytes: &[u8],
) -> Result<Result<u64, Errno>, Error> {
    Ok(args
        .write(access, &[bytes])?
        .map(|()| 0)
        .map_err(|fault| Errno::of_fault(fault, false)))
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
