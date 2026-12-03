//! The first concrete providers and their dispatcher (#67 slice 7).
//!
//! [`Service`] names the repository's own abstract service identities, each
//! with one typed [`Signature`]. A registry entry implements a service when
//! the catalog given to [`Dispatcher::new`] says so and the signatures are
//! identical. The dispatcher maps each preflight binding (its position is
//! the [`ImportId`]) to a service once, so a call costs one O(1) index
//! before the provider's own work.
use super::errno::Errno;
use super::files::{Files, PATH_MAX, STAT_LEN};
use super::sync::{Objects, Step, finished};
use super::waits::{Handle, Kind, Limits, WaitError, Waits};
use super::{
    Arg, Args, Bound, Len, Null, Provider, ProviderKey, Registry, Ret, Signature, Status, Value,
    Width, decode,
};
use crate::Error;
use crate::coordinator::{
    Coordinator, ImportId, MemoryPort, ParticipantId, Request, Sealed, ServiceAccess, WaitToken,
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
/// A read destination: argument 2 is its length. Null is allowed so that a
/// zero-length read with a null buffer succeeds; a nonzero one is EFAULT.
const DESTINATION: Arg = Arg::Buffer {
    len: Len::Arg(2),
    null: Null::Allowed,
    write: true,
};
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
    /// `ImportId` -> service; `None` for a weak import bound to a
    /// diagnostic trap, which stops the session when called.
    by_import: Box<[Option<Service>]>,
    files: Files,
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
    /// deadlines use `clock`.
    pub fn new(
        registry: &Registry,
        bindings: &[Bound],
        catalog: &[(ProviderKey<'static>, Service)],
        files: Services,
        clock: GuestClock,
        limits: Limits,
    ) -> Result<Self, DispatchError> {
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
            by_import,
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
    /// still owns becomes abandoned (ENOTRECOVERABLE for its waiters).
    pub fn detach(&mut self, participant: ParticipantId, value: u64) -> Result<usize, WaitError> {
        self.sync.detach(participant, value)
    }
    /// The wait table, for `expire`, `has_ready`, `next_deadline` and
    /// `drain` in the driver loop.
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
    /// Read chunks (at most MAX_COPY bytes each) copied into guest memory.
    pub fn read_chunks(&self) -> u64 {
        self.files.chunks()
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
        let service = self.service(request.import).ok_or(Error::MissingImport)?;
        let signature = service.signature();
        let answer = match service {
            Service::EventWait | Service::MutexLock | Service::MutexTrylock => {
                match coordinator.service(sealed, |access| decode(access, &signature, &request))? {
                    Err(fault) => Err(Errno::of_fault(fault)),
                    Ok(args) => {
                        let (kind, timeout) = match service {
                            Service::EventWait => (Kind::Event, Some(int(&args, 1)? as u64)),
                            Service::MutexLock => (Kind::Mutex, Some(int(&args, 1)? as u64)),
                            _ => (Kind::Mutex, None),
                        };
                        let raw = int(&args, 0)? as u64;
                        match self.sync.wait(participant, kind, raw, timeout, || {
                            coordinator.block(sealed, participant)
                        })? {
                            Step::Blocked => return Ok(()),
                            Step::Answer(answer) => answer,
                        }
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
            Err(fault) => return Ok(Err(Errno::of_fault(fault))),
        };
        let path = || args.input(0).ok_or(Error::Host);
        match service {
            Service::FileOpen => self.files.open(path()?, int(&args, 1)? as u32),
            Service::FileClose => self.files.close(int(&args, 0)?),
            Service::FileRead => self.files.read(access, &args, int(&args, 0)?, None),
            Service::FilePread => {
                let at = int(&args, 3)?;
                self.files.read(access, &args, int(&args, 0)?, Some(at))
            }
            Service::FileSeek => self
                .files
                .seek(int(&args, 0)?, int(&args, 1)?, int(&args, 2)?),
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
            Service::EventWait | Service::MutexLock | Service::MutexTrylock => Err(Error::Host),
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

    /// Completes every resolved sync wait of an earlier epoch with its
    /// guest code (see [`Waits::complete_ready`]). Sync waits write no
    /// guest memory, so only a host failure can stop it.
    pub fn complete_ready<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
    ) -> Result<usize, (usize, Error)> {
        self.sync
            .waits
            .complete_ready(coordinator, sealed, |_, completion| {
                let rax = finished(completion.outcome)?.unwrap_or_else(Errno::ret);
                Ok(Service::EventWait.signature().ret.reply(rax))
            })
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
        .map_err(Errno::of_fault))
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
