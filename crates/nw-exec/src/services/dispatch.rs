//! The first concrete providers and their dispatcher (#67 slice 7).
//!
//! [`Service`] names the repository's own abstract service identities, each
//! with one typed [`Signature`]. A registry entry implements a service when
//! the catalog given to [`Dispatcher::new`] says so and the signatures are
//! identical. The dispatcher maps each preflight binding (its position is
//! the [`ImportId`]) to a service once, so a call costs one O(1) index
//! before the provider's own work.
use super::audio_context::{
    self as context, ATTRS_LEN, BUFFER_LEN, CONTEXT, MEMORY, PARAM_LEN, PORT, PORT_ATTRS_MAX,
    PORT_PARAM_LEN, PUSH_ARG, PortShape, SILENCE, Stage, USER, USER_KIND, require,
};
use super::audio_out::{self, Audio, Format, MAX_DEPTH, Sink, Waiter};
use super::clock;
use super::errno::Errno;
use super::files::{Files, PATH_MAX, Plan, STAT_LEN, SeekPlan};
use super::marshal::checked;
use super::process_exit::ProcessExit;
use super::reads::{ReadPath, Reads};
use super::sync::{Objects, Step, finished};
use super::threads::{ATTR_LEN, CREATE_DETACHED, CREATE_JOINABLE, Pending, Spawn, Started};
use super::waits::{Handle, Kind, Limits, Outcome, WaitError, Waits};
use super::{
    Arg, Args, Bound, Len, Null, Provider, ProviderKey, Registry, Ret, Signature, Status, Value,
    Width, decode,
};
use crate::coordinator::{
    Call, Coordinator, ImportId, MemoryPort, Notifier, ParticipantId, Request, Sealed,
    ServiceAccess, WaitToken,
};
use crate::{Error, machine::Machine};
use nw_kernel::{GuestClock, Services};
use nw_memory::GuestVa;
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
    /// `(entry, arg, attributes or null) -> thread handle`, answered in the
    /// creator's sealed epoch once the driver started the thread.
    ThreadCreate,
    /// `(value)`: never returns; the calling thread ends with `value`.
    ThreadExit,
    /// `(handle, value out or null) -> 0`, blocking until the thread exits.
    ThreadJoin,
    /// `(handle) -> 0`.
    ThreadDetach,
    /// `() -> the calling thread's handle`.
    ThreadSelf,
    /// `(destructor or 0) -> key`.
    KeyCreate,
    /// `(key) -> 0`.
    KeyDelete,
    /// `(key, value) -> 0`, for the calling thread.
    KeySetValue,
    /// `(key) -> value`, 0 for an unset or invalid key.
    KeyGetValue,
    /// `() -> the calling thread's errno word address`.
    ErrnoLocation,
    /// FreeBSD amd64 POSIX clock subset: (clock id, timespec output) -> int.
    PosixClockGettime,
    /// `(pointer to { module: u64 LE, offset: u64 LE }) -> canonical TLS VA`.
    /// Admitted static modules only; invalid input terminates the session.
    StaticTlsGetAddr,
    /// Itanium process registration: (function, context, DSO) -> signed int.
    CxaExitRegister,
    /// Itanium process finalization: (DSO or zero for all) -> void.
    CxaExitFinalize,
    /// `(user, port type, index, granule frames, rate, data format) -> port
    /// handle`, over the installed audio sink (docs/AUDIO_OUTPUT.md). A
    /// controller-speaker port is ENODEV.
    AudioOutOpen,
    /// `(handle, granule address or 0 to flush) -> 0`, blocking while the
    /// port holds its depth of unplayed granules (or until flushed).
    AudioOutOutput,
    /// `(handle) -> 0`; a caller blocked on the port gets ECANCELED.
    AudioOutClose,
    /// `(handle, channel mask, volume array address) -> 0`.
    AudioOutSetVolume,
    /// `(handle, level) -> 0`: a controller-speaker mix level.
    AudioOutSetSpeakerMix,
    /// The context library (docs/AUDIO_OUTPUT.md, "Context library"): each
    /// call admits exactly its recorded arguments, in the recorded order;
    /// anything else stops the session. `() -> 0`, once.
    AudioCtxInitialize,
    /// `(parameter record) -> 0`. Writes nothing (the defaults are not
    /// decoded); the record must be writable.
    AudioCtxResetParam,
    /// `(parameter record, size out) -> 0`, writing `audio_context::MEMORY`.
    AudioCtxQueryMemory,
    /// `(parameter record, memory, size, context out) -> 0`.
    AudioCtxCreate,
    /// `(context, attribute records, count) -> 0`. No attribute is applied.
    AudioCtxSetAttributes,
    /// `(kind, user out) -> 0` for the system user; EOPNOTSUPP, writing
    /// nothing, for any other user.
    AudioCtxUserCreate,
    /// `(context, port parameter record, port out) -> 0`, opening the port
    /// in the shared port table; EOPNOTSUPP, writing nothing, for a
    /// recorded non-main record.
    AudioCtxPortCreate,
    /// `(port, state record) -> EOPNOTSUPP`: the record is not decoded, and
    /// the recorded caller skips the port on any non-zero answer. EBADF
    /// for a handle never issued.
    AudioCtxPortGetState,
    /// `(port, attribute entries, count 1 or 3) -> 0`: names the PCM buffer
    /// the next pushes read, and stores two undecoded 32-bit words. EBADF
    /// for a handle never issued.
    AudioCtxPortSetAttributes,
    /// `(context) -> 0`. Nothing to do: each push plays its own granule.
    AudioCtxAdvance,
    /// `(context, 1) -> 0`: one granule through the context port (the
    /// named PCM buffer, read now, or silence before one is named),
    /// blocking while the port holds its depth of unplayed granules.
    AudioCtxPush,
    /// `(port) -> EBADF` for a handle never issued; destroying an issued
    /// handle is not established and stops the session.
    AudioCtxPortDestroy,
}

const I32: Arg = Arg::Int {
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
/// The thread-create attribute record; null means joinable.
const ATTRS: Arg = Arg::In {
    len: Len::Fixed(ATTR_LEN),
    null: Null::Allowed,
};
/// A join's value destination; null means the value is not wanted.
const VALUE_OUT: Arg = Arg::Out {
    len: Len::Fixed(8),
    null: Null::Allowed,
};
/// A full 64-bit value: a handle, a key value or an address.
const WORD: Ret = Ret::Int {
    width: Width::W64,
    signed: false,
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
/// A fixed-size guest record the provider reads.
const fn record_in(len: u32) -> Arg {
    Arg::In {
        len: Len::Fixed(len),
        null: Null::Rejected,
    }
}
/// A fixed-size guest record the provider writes.
const fn record_out(len: u32) -> Arg {
    Arg::Out {
        len: Len::Fixed(len),
        null: Null::Rejected,
    }
}
const PARAM_IN: Arg = record_in(PARAM_LEN);
const PARAM_OUT: Arg = record_out(PARAM_LEN);
const SIZE_OUT: Arg = record_out(8);
const ATTRS_IN: Arg = record_in(ATTRS_LEN);
const PORT_PARAM_IN: Arg = record_in(PORT_PARAM_LEN);
/// A context-library handle is 32 bits in guest memory.
const AUDIO_HANDLE_OUT: Arg = record_out(4);
const MEMORY_ARG: Arg = Arg::Buffer {
    len: Len::Arg(2),
    null: Null::Rejected,
    write: true,
};
const fn signature(args: &'static [Arg], ret: Ret) -> Signature {
    Signature { args, ret }
}

impl Service {
    pub const ALL: [Self; 47] = [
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
        Self::ThreadCreate,
        Self::ThreadExit,
        Self::ThreadJoin,
        Self::ThreadDetach,
        Self::ThreadSelf,
        Self::KeyCreate,
        Self::KeyDelete,
        Self::KeySetValue,
        Self::KeyGetValue,
        Self::ErrnoLocation,
        Self::PosixClockGettime,
        Self::StaticTlsGetAddr,
        Self::CxaExitRegister,
        Self::CxaExitFinalize,
        Self::AudioOutOpen,
        Self::AudioOutOutput,
        Self::AudioOutClose,
        Self::AudioOutSetVolume,
        Self::AudioOutSetSpeakerMix,
        Self::AudioCtxInitialize,
        Self::AudioCtxResetParam,
        Self::AudioCtxQueryMemory,
        Self::AudioCtxCreate,
        Self::AudioCtxSetAttributes,
        Self::AudioCtxUserCreate,
        Self::AudioCtxPortCreate,
        Self::AudioCtxPortGetState,
        Self::AudioCtxPortSetAttributes,
        Self::AudioCtxAdvance,
        Self::AudioCtxPush,
        Self::AudioCtxPortDestroy,
    ];

    /// Whether this is a context-library call, whose guest faults stop the
    /// session instead of answering an errno (no status of that library is
    /// established).
    fn context(self) -> bool {
        matches!(super::catalog::family(self), Self::AudioCtxInitialize)
    }

    /// Whether argument `i` is a path, so that an unterminated string is
    /// ENAMETOOLONG rather than EINVAL.
    fn path_arg(self, i: usize) -> bool {
        matches!(self, Self::FileOpen | Self::PathStat) && i == 0
    }

    /// The declared System V signature. O(1).
    pub fn signature(self) -> Signature {
        match self {
            Self::FileOpen => signature(&[PATH, U32], STATUS),
            Self::FileClose => signature(&[I32], STATUS),
            Self::FileRead => signature(&[I32, DESTINATION, U64], SIZE),
            Self::FilePread => signature(&[I32, DESTINATION, U64, I64], SIZE),
            Self::FileSeek => signature(&[I32, I64, I32], SIZE),
            Self::FileStat => signature(&[I32, RECORD], STATUS),
            Self::PathStat => signature(&[PATH, RECORD], STATUS),
            Self::EventCreate => signature(&[HANDLE_OUT, U32, U32], STATUS),
            Self::MutexCreate => signature(&[HANDLE_OUT], STATUS),
            Self::EventWait | Self::MutexLock => signature(&[U64, U64], STATUS),
            Self::EventSignal
            | Self::EventClose
            | Self::MutexTrylock
            | Self::MutexUnlock
            | Self::MutexClose
            | Self::ThreadDetach => signature(&[U64], STATUS),
            Self::ThreadCreate => signature(&[U64, U64, ATTRS], SIZE),
            Self::ThreadExit => signature(&[U64], Ret::Void),
            Self::ThreadJoin => signature(&[U64, VALUE_OUT], STATUS),
            Self::ThreadSelf | Self::ErrnoLocation => signature(&[], WORD),
            Self::KeyCreate => signature(&[U64], STATUS),
            Self::KeyDelete => signature(&[I32], STATUS),
            Self::KeySetValue => signature(&[I32, U64], STATUS),
            Self::KeyGetValue => signature(&[I32], WORD),
            // Decode the numeric VA first; clock selection precedes copy-out.
            Self::PosixClockGettime => signature(&[I32, U64], STATUS),
            Self::CxaExitRegister => signature(&[U64, U64, U64], STATUS),
            Self::CxaExitFinalize => signature(&[U64], Ret::Void),
            Self::AudioOutOpen => signature(&[I32, I32, I32, U32, U32, U32], STATUS),
            // The granule length comes from the port's format, so the
            // address is decoded as a number and checked when copied.
            Self::AudioOutOutput => signature(&[I32, U64], STATUS),
            Self::AudioOutClose => signature(&[I32], STATUS),
            // No volume is applied (see `AudioOutSetVolume` in `answer`),
            // so the array address is never read.
            Self::AudioOutSetVolume => signature(&[I32, I32, U64], STATUS),
            Self::AudioOutSetSpeakerMix => signature(&[I32, I32], STATUS),
            Self::AudioCtxInitialize => signature(&[], STATUS),
            Self::AudioCtxResetParam => signature(&[PARAM_OUT], STATUS),
            Self::AudioCtxQueryMemory => signature(&[PARAM_IN, SIZE_OUT], STATUS),
            // The memory is the size argument's bytes, checked writable.
            Self::AudioCtxCreate => {
                signature(&[PARAM_IN, MEMORY_ARG, U64, AUDIO_HANDLE_OUT], STATUS)
            }
            Self::AudioCtxSetAttributes => signature(&[U32, ATTRS_IN, U32], STATUS),
            Self::AudioCtxUserCreate => signature(&[I32, AUDIO_HANDLE_OUT], STATUS),
            Self::AudioCtxPortCreate => signature(&[U32, PORT_PARAM_IN, AUDIO_HANDLE_OUT], STATUS),
            // The state record is not decoded, so its address is not read.
            Self::AudioCtxPortGetState => signature(&[U32, U64], STATUS),
            // The entries' length follows from the count, so their address
            // is decoded as a number and checked once the count is.
            Self::AudioCtxPortSetAttributes => signature(&[U32, U64, U32], STATUS),
            Self::AudioCtxAdvance | Self::AudioCtxPortDestroy => signature(&[U32], STATUS),
            Self::AudioCtxPush => signature(&[U32, U32], STATUS),
            Self::StaticTlsGetAddr => signature(
                &[Arg::In {
                    len: Len::Fixed(16),
                    null: Null::Rejected,
                }],
                WORD,
            ),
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
    // Stop reader threads before dropping the handles their jobs use.
    reads: Reads,
    files: Files,
    sync: Objects,
    process_exit: Option<ProcessExit>,
    /// Audio output, once a host sink is installed.
    audio: Option<Audio>,
}

fn table<T: Clone>(len: usize, fill: T) -> Result<Box<[T]>, DispatchError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| DispatchError::Allocation)?;
    v.resize(len, fill);
    Ok(v.into_boxed_slice())
}
pub(super) fn catalog_handlers(
    registry: &Registry,
    catalog: &[(ProviderKey<'static>, Service)],
) -> Result<Box<[Option<Service>]>, DispatchError> {
    if catalog.len() > super::MAX_PROVIDERS {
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
    Ok(handlers)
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
/// The open call's port types (public declaration values): the main
/// output, and a controller speaker, which has no host device.
const PORT_MAIN: i64 = 0;
const PORT_CONTROLLER_SPEAKER: i64 = 4;

impl Dispatcher {
    pub(super) fn check_start<P: MemoryPort>(
        &self,
        coordinator: &Coordinator<P>,
    ) -> Result<(), Error> {
        coordinator.check_driver_start(&self.owner)
    }

    pub(super) fn main_thread(&mut self, participant: ParticipantId) -> Result<bool, Error> {
        self.sync.threads.main(participant)
    }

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
        let handlers = catalog_handlers(registry, catalog)?;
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
        let process_exit = by_import
            .iter()
            .any(|service| {
                matches!(
                    service,
                    Some(Service::CxaExitRegister | Service::CxaExitFinalize)
                )
            })
            .then(ProcessExit::new);
        Ok(Self {
            owner: reads.notifier.clone(),
            by_import,
            reads: Reads::new(reads.limits, &files, reads.notifier)
                .map_err(|_| DispatchError::Thread)?,
            files: Files::new(files),
            sync: Objects::new(clock, limits),
            process_exit,
            audio: None,
        })
    }

    /// Installs the host audio device that the audio output services use,
    /// with `depth` (1 to `audio_out::MAX_DEPTH`) unplayed granules per
    /// port. Without one, an audio output call stops the session
    /// (`UnsupportedProfile`); it never succeeds silently. A bad depth is
    /// `Limits`; a second install replaces nothing and is `Duplicate(0)`.
    pub fn install_audio(&mut self, sink: Box<dyn Sink>, depth: u32) -> Result<(), DispatchError> {
        if self.audio.is_some() {
            return Err(DispatchError::Duplicate(0));
        }
        if !(1..=MAX_DEPTH).contains(&depth) {
            return Err(DispatchError::Limits);
        }
        let audio = Audio::new(sink, depth, self.owner.clone()).ok_or(DispatchError::Allocation)?;
        self.audio = Some(audio);
        Ok(())
    }

    /// The service bound to `import`, if it is implemented. O(1).
    pub fn service(&self, import: ImportId) -> Option<Service> {
        self.by_import.get(import.0 as usize).copied().flatten()
    }

    /// Gives a participant the host-started guest thread it runs (the
    /// process main thread; see [`Waits::thread`]), with `errno` as its
    /// errno word (a #66 guest thread's `errno()`, which `ErrnoLocation`
    /// returns). Call it before the participant's first service call. Its
    /// handle is the tag its end must carry in [`Self::exited`]. As in
    /// FreeBSD, the main thread's return is process exit: its key
    /// destructors run only through `ThreadExit`. `Busy` if the slot
    /// already runs a live thread; `Limit` at the object cap.
    pub fn attach(
        &mut self,
        participant: ParticipantId,
        errno: GuestVa,
        joinable: bool,
    ) -> Result<Handle, WaitError> {
        self.sync.attach(participant, errno, joinable, true)
    }
    /// [`Self::attach`] for a host-started thread that stands in for a
    /// created one (an authored driver that starts its own guest threads):
    /// its return from the entry runs its key destructors, as a
    /// `ThreadCreate` thread's does.
    pub fn attach_created(
        &mut self,
        participant: ParticipantId,
        errno: GuestVa,
        joinable: bool,
    ) -> Result<Handle, WaitError> {
        self.sync.attach(participant, errno, joinable, false)
    }
    /// The end of a guest thread, for every thread: `tag` is its handle (a
    /// created thread's #66 `Exit::tag`, or the handle [`Self::attach`]
    /// returned) and `result` its run's result. Exits are keyed by handle,
    /// never by participant slot, because a slot can run a newly created
    /// thread before the old thread's exit reaches the driver.
    ///
    /// A value is the thread's exit: its key values are cleared, every
    /// mutex it still owns becomes abandoned (ENOTRECOVERABLE for its
    /// waiters) and a joiner gets the value; a detached thread is released
    /// now, a joinable one stays until a join takes its value. Cancellation
    /// or a closed session forgets the thread. Any other failure (a guest
    /// fault ended the thread; [`Error::KeyDestructor`] when a key
    /// destructor would have to run, which changes nothing) is returned:
    /// the driver ends the contained process with `Coordinator::abort`. An
    /// unknown tag is `Host`. Call it on the driver thread whenever an exit
    /// arrives; it needs no sealed epoch (a woken joiner completes in the
    /// next one, see `has_ready`).
    pub fn exited(&mut self, tag: u64, result: Result<u64, Error>) -> Result<usize, Error> {
        if result.is_ok()
            && let Some(process) = &self.process_exit
        {
            process.check_successful_exit(tag)?;
        }
        let sync = &mut self.sync;
        sync.threads.exited(&mut sync.waits, tag, result)
    }
    /// Live guest threads: attached or started, not yet exited.
    pub fn threads(&self) -> usize {
        self.sync.threads.live()
    }
    /// Whether this sealed epoch has `ThreadCreate` calls for
    /// [`Self::start_threads`] to answer.
    pub fn has_spawns(&self) -> bool {
        !self.sync.threads.pending.is_empty()
    }
    /// Starts the threads this sealed epoch's `ThreadCreate` calls asked
    /// for, in call order, and answers each creator in this epoch. Call it
    /// after serving the epoch's requests and before `resume` (an
    /// unanswered creator makes `resume` fail with `OutOfOrder`). `start`
    /// reserves a participant and writes the thread's initial state in this
    /// sealed epoch (for #66 guest threads, `GuestThread::start_reserved`
    /// with `Spawn::handle` as the tag and `Spawn::entry`/`arg` as the
    /// entry); the driver hands each started thread to its own host thread
    /// after `resume` and before the next quiesce, and later reports its
    /// end with [`Self::exited`]. A driver that cannot give a started
    /// thread its host thread exits its participant, frees its slot and
    /// reports `exited(handle, Err(Error::Host))`, which ends the process.
    /// `start` errors: `Limit` (every
    /// participant slot taken) and `Tls(Exhausted)` (every pool slot) are
    /// EAGAIN; `MissingFunction`, `UnsupportedProfile` and other `Tls`
    /// errors (no such entry, a rejected entry request) are EINVAL; either
    /// way the new handle is released. Any other error is a host failure,
    /// returned for `Coordinator::abort`. O(T log N) plus the starts for T
    /// threads. Validates the dispatcher's session and sealed epoch before
    /// taking pending creates or invoking `start`, including an empty batch.
    pub fn start_threads<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        mut start: impl FnMut(&mut Sealed, Spawn) -> Result<Started, Error>,
    ) -> Result<usize, Error> {
        coordinator.check_service(sealed, &self.owner)?;
        let reply = Service::ThreadCreate.signature().ret;
        let pending = std::mem::take(&mut self.sync.threads.pending);
        let count = pending.len();
        for spawn in pending {
            let started = start(
                sealed,
                Spawn {
                    handle: spawn.handle.raw(),
                    entry: spawn.entry,
                    arg: spawn.arg,
                },
            );
            let answer = match started {
                Ok(started) => {
                    self.sync.threads.adopt(
                        spawn.handle,
                        started.participant,
                        started.errno,
                        spawn.joinable,
                    );
                    Ok(spawn.handle.raw())
                }
                Err(error) => {
                    let errno = match error {
                        Error::Limit | Error::Tls(crate::tls::Error::Exhausted) => Errno::EAGAIN,
                        Error::MissingFunction | Error::UnsupportedProfile | Error::Tls(_) => {
                            Errno::EINVAL
                        }
                        error => return Err(error),
                    };
                    // Never seen by the guest, and a guessed handle is
                    // ESRCH, so nobody waits on it: it goes with no exit
                    // and no invented value.
                    self.sync
                        .waits
                        .discard(spawn.handle)
                        .map_err(|_| Error::Host)?;
                    Err(errno)
                }
            };
            let rax = answer.unwrap_or_else(Errno::ret);
            coordinator.respond(sealed, spawn.creator, reply.reply(rax))?;
        }
        Ok(count)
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
        self.sync.waits.has_ready()
            || self.reads.has_ready()
            || self.audio.as_ref().is_some_and(Audio::has_ready)
    }
    /// Removes every blocked wait and read and returns their tokens. For
    /// after `Coordinator::cancel`, `close` or `abort` only (see
    /// `Waits::drain`). A read still in a host reader is dropped when it
    /// comes back; nothing is written after this.
    pub fn drain(&mut self) -> Result<Vec<WaitToken>, Error> {
        self.sync.threads.pending.clear();
        let mut tokens = self.sync.waits.drain();
        tokens.extend(self.reads.drain(&mut self.files)?);
        if let Some(audio) = &mut self.audio {
            tokens.extend(audio.drain());
        }
        Ok(tokens)
    }

    /// Terminal session cleanup. No host reader can use a descriptor after
    /// its handle is closed. Each stage runs even when a prior stage failed.
    pub(super) fn shutdown(mut self) -> Result<(), Error> {
        let stopped = self.reads.stop();
        let drained = self.drain().map(drop);
        let closed = self.files.close_remaining();
        stopped.and(drained).and(closed)
    }

    /// Answers one call of a sealed epoch ([`Sealed::calls`]), the drivers'
    /// only entry: an import is served (decoded, run, answered or
    /// blocked); the other calls are steps of a thread's exit, whose key
    /// destructors run as guest callbacks on the exiting thread
    /// (libthr `_thread_cleanupspecific`). `Exiting` (the entry returned)
    /// begins the exit like a `ThreadExit` call; `Returned` (a destructor
    /// returned; its RAX is ignored) answers the next destructor or `Exit`.
    /// A host failure (an import's, a `Returned` of a thread not exiting,
    /// or an exit begun twice: `pthread_exit` inside a destructor,
    /// `ExitInDestructor`) is returned for `Coordinator::abort`. O(1)
    /// dispatch, then the import's cost or O(log T + KEYS_MAX) per exit
    /// step.
    pub fn answer<P: MemoryPort + 'static>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        call: Call,
    ) -> Result<(), Error> {
        self.answer_in_session(coordinator, sealed, participant, call, None)
    }

    /// A process callback provider needs the owning Machine's code admission.
    pub(super) fn answer_in_session<P: MemoryPort + 'static>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        call: Call,
        machine: Option<&Machine>,
    ) -> Result<(), Error> {
        coordinator.check_service(sealed, &self.owner)?;
        if let Some(process) = &mut self.process_exit
            && process.main.is_some()
        {
            let handle = self.sync.threads.caller(participant)?;
            match call {
                Call::Import(request) => match self
                    .by_import
                    .get(request.import.0 as usize)
                    .copied()
                    .flatten()
                {
                    Some(Service::CxaExitRegister) => {
                        let machine = machine.ok_or(Error::UnsupportedProfile)?;
                        machine.check_session(coordinator)?;
                        let function = GuestVa(request.args[0]);
                        if function.0 == 0 {
                            return Err(Error::MissingFunction);
                        }
                        machine.check_entry(function)?;
                        let (main, expected) = process.main.ok_or(Error::UnsupportedProfile)?;
                        if self.sync.threads.caller(main)? != expected {
                            return Err(Error::OutOfOrder);
                        }
                        return process.register(
                            coordinator,
                            sealed,
                            participant,
                            function,
                            request.args[1],
                            request.args[2],
                        );
                    }
                    Some(Service::CxaExitFinalize) => {
                        let machine = machine.ok_or(Error::UnsupportedProfile)?;
                        machine.check_session(coordinator)?;
                        return process.finalize(
                            coordinator,
                            sealed,
                            participant,
                            handle,
                            request.args[0],
                        );
                    }
                    Some(Service::ThreadExit) if process.owns(handle) => {
                        return Err(Error::ExitInDestructor);
                    }
                    _ => {}
                },
                Call::Exiting { value } if process.main == Some((participant, handle)) => {
                    return process.main_return(coordinator, sealed, participant, handle, value);
                }
                Call::Returned { .. } if process.owns(handle) => {
                    return process.returned(coordinator, sealed, participant);
                }
                _ => {}
            }
        }
        let step = match call {
            Call::Import(request) => return self.serve(coordinator, sealed, participant, request),
            Call::Exiting { value } => self.sync.threads.begin_exit(participant, value)?,
            Call::Returned { .. } => self.sync.threads.unwind(participant)?,
        };
        coordinator.respond(sealed, participant, step)
    }

    /// Only the dedicated Machine session chooses the process main thread.
    pub(super) fn bind_process_main(
        &mut self,
        participant: ParticipantId,
        handle: Handle,
    ) -> Result<(), Error> {
        if let Some(process) = &mut self.process_exit {
            if process.main.is_some() || self.sync.threads.caller(participant)? != handle {
                return Err(Error::OutOfOrder);
            }
            process.main = Some((participant, handle));
        }
        Ok(())
    }

    /// The session binds resolver authority from the exact GuestThread it just
    /// attached/adopted, before launching it. External drivers do not gain it
    /// merely by supplying a participant id and an errno address.
    pub(crate) fn bind_tls<P: MemoryPort + 'static>(
        &mut self,
        guest: &crate::thread::GuestThread<P>,
    ) -> Result<(), Error> {
        self.sync
            .threads
            .bind_tls(guest.id(), guest.tls_resolver(&self.owner)?)
    }

    /// Drivers answer through [`Self::answer`], which sees every call: an
    /// import served here can begin a thread's exit, whose later steps
    /// (`Call::Returned`, `Call::Exiting`) [`Sealed::requests`] does not show.
    /// Serves one import call of a sealed epoch: decodes it against the
    /// bound service's signature, runs the provider and answers with
    /// [`Coordinator::respond`] (a value or a negated guest error) or, for
    /// a wait that cannot finish now, [`Coordinator::block`]. `Err` is a
    /// host failure that the driver answers with [`Coordinator::abort`]:
    /// an unbound import or a diagnostic trap (`MissingImport`), a copy
    /// failure, contention or a kernel failure. O(1) dispatch, then the
    /// provider's cost.
    fn serve<P: MemoryPort + 'static>(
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
            Service::StaticTlsGetAddr => {
                // Copy through sealed canonical access, then release its lock
                // before taking the pool lock (thread admission takes pool first).
                let args = coordinator
                    .service(sealed, |access| decode(access, &signature, &request))?
                    .map_err(|_| Error::UnsupportedProfile)?;
                let pair = args.input(0).ok_or(Error::Host)?;
                let pair: &[u8; 16] = pair.try_into().map_err(|_| Error::Host)?;
                let words = pair.as_chunks::<8>().0;
                let module = u64::from_le_bytes(words[0]);
                let offset = u64::from_le_bytes(words[1]);
                Ok(self.sync.threads.tls_address(participant, module, offset)?)
            }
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
            Service::AudioOutOutput => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                let plan = coordinator.service(sealed, |access| {
                    let args = match decode(access, &signature, &request)? {
                        Ok(args) => args,
                        Err(fault) => return Ok(Err(Errno::of_fault(fault, false))),
                    };
                    let Some(handle) = audio.classic(int(&args, 0)? as u64) else {
                        return Ok(Err(Errno::EBADF));
                    };
                    let at = int(&args, 1)? as u64;
                    if at == 0 {
                        return Ok(Ok((handle, false)));
                    }
                    let len = match audio.ports().granule_bytes(handle) {
                        Ok(len) => len,
                        Err(errno) => return Ok(Err(errno)),
                    };
                    if checked(access.check(GuestVa(at), len, false))?.is_err() {
                        return Ok(Err(Errno::EFAULT));
                    }
                    audio.scratch.resize(len, 0);
                    access.read(GuestVa(at), &mut audio.scratch)?;
                    Ok(Ok((handle, true)))
                })?;
                match plan {
                    Err(errno) => Err(errno),
                    Ok((handle, copied)) => {
                        let (ports, granule) = audio.split();
                        let granule = copied.then_some(granule);
                        let block = || {
                            let token = coordinator.block(sealed, participant)?;
                            Ok::<_, Error>(Waiter { token, push: false })
                        };
                        match ports.output(handle, granule, block)? {
                            Ok(audio_out::Step::Blocked) => return Ok(()),
                            Ok(audio_out::Step::Done) => Ok(0),
                            Err(errno) => Err(errno),
                        }
                    }
                }
            }
            Service::AudioCtxPush => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                // The named PCM buffer is read now, at the push, into the
                // shared scratch granule; before one is named, silence.
                let (port, copied) = coordinator.service(sealed, |access| {
                    let args = decode(access, &signature, &request)?
                        .map_err(|_| Error::UnsupportedProfile)?;
                    let port = audio.context.port(int(&args, 0)?)?;
                    require(int(&args, 1)? == PUSH_ARG)?;
                    let Some(at) = audio.context.buffer() else {
                        return Ok((port, false));
                    };
                    audio.scratch.resize(BUFFER_LEN, 0);
                    read_in(access, at, &mut audio.scratch)?;
                    Ok((port, true))
                })?;
                let (ports, scratch) = audio.split();
                let granule = if copied { scratch } else { &SILENCE[..] };
                let block = || {
                    let token = coordinator.block(sealed, participant)?;
                    Ok::<_, Error>(Waiter { token, push: true })
                };
                match ports.output(port, Some(granule), block)? {
                    Ok(audio_out::Step::Blocked) => return Ok(()),
                    Ok(audio_out::Step::Done) => Ok(0),
                    // A second pusher while one is blocked is not
                    // established; a device failure is the host's.
                    Err(Errno::EBUSY) => return Err(Error::UnsupportedProfile),
                    Err(_) => return Err(Error::UnsupportedHost),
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
            Service::ThreadCreate => {
                let args =
                    coordinator.service(sealed, |access| decode(access, &signature, &request))?;
                match args {
                    Err(fault) => Err(Errno::of_fault(fault, false)),
                    Ok(args) => match self.create(participant, &args)? {
                        // Answered by `start_threads` in this epoch.
                        None => return Ok(()),
                        Some(errno) => Err(errno),
                    },
                }
            }
            Service::ThreadExit => {
                let args =
                    coordinator.service(sealed, |access| decode(access, &signature, &request))?;
                // A 64-bit integer argument cannot fault.
                let value = int(&args.map_err(|_| Error::Host)?, 0)? as u64;
                // Key destructors run first, as callbacks on this thread.
                let step = self.sync.threads.begin_exit(participant, value)?;
                return coordinator.respond(sealed, participant, step);
            }
            Service::KeySetValue => {
                let args =
                    coordinator.service(sealed, |access| decode(access, &signature, &request))?;
                // Two integer arguments cannot fault.
                let args = args.map_err(|_| Error::Host)?;
                let (key, value) = (int(&args, 0)?, int(&args, 1)? as u64);
                let set = self.sync.threads.set(participant, key, value)?;
                // A value that can need a destructor makes the thread's
                // end (a return from its entry) a call, so the destructor
                // runs on it (`answer`'s `Call::Exiting`). Not for the main
                // thread, whose return is process exit.
                let threads = &mut self.sync.threads;
                if set.is_ok() && threads.keys.destroys(key, value) && !threads.main(participant)? {
                    coordinator.call_at_exit(sealed, participant)?;
                }
                set
            }
            Service::ThreadJoin => {
                let decoded =
                    coordinator.service(sealed, |access| decode(access, &signature, &request))?;
                match decoded {
                    Err(fault) => Err(Errno::of_fault(fault, false)),
                    Ok(args) => {
                        let raw = int(&args, 0)? as u64;
                        // The completion writes the value here (0: null).
                        let cookie = match args.value(1) {
                            Some(Value::Pointer(Some(at))) => at.0,
                            _ => 0,
                        };
                        let step = self.sync.join(participant, raw, cookie, || {
                            coordinator.block(sealed, participant)
                        })?;
                        match step {
                            Step::Blocked => return Ok(()),
                            Step::Answer(Err(errno)) => Err(errno),
                            Step::Answer(Ok(value)) => coordinator.service(sealed, |access| {
                                // A null destination takes no bytes.
                                let bytes = value.to_le_bytes();
                                let bytes = args.output_len(1).map_or(&[][..], |_| &bytes[..]);
                                deliver(access, &args, bytes)
                            })?,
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
            Err(_) if service.context() => return Err(Error::UnsupportedProfile),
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
            Service::ThreadDetach => {
                let sync = &mut self.sync;
                Ok(sync.threads.detach(&mut sync.waits, int(&args, 0)? as u64))
            }
            Service::ThreadSelf => Ok(Ok(self.sync.threads.caller(participant)?.raw())),
            Service::KeyCreate => Ok(self
                .sync
                .threads
                .keys
                .create(int(&args, 0)? as u64)
                .map(|key| key as u64)),
            Service::KeyDelete => Ok(self.sync.threads.keys.delete(int(&args, 0)?).map(|()| 0)),
            Service::KeyGetValue => Ok(Ok(self.sync.threads.get(participant, int(&args, 0)?)?)),
            Service::ErrnoLocation => Ok(Ok(self.sync.threads.errno(participant)?)),
            Service::PosixClockGettime => {
                let id = int(&args, 0)? as i32;
                let output = GuestVa(int(&args, 1)? as u64);
                match clock::gettime(&self.sync.clock, access, id, output)? {
                    Ok(()) => Ok(Ok(0)),
                    Err(errno) => {
                        let at = GuestVa(self.sync.threads.errno(participant)?);
                        access.write(at, &errno.0.to_le_bytes())?;
                        Ok(Ok(u64::MAX)) // POSIX -1 in the declared signed result width.
                    }
                }
            }
            Service::EventWait
            | Service::MutexLock
            | Service::MutexTrylock
            | Service::FileRead
            | Service::FileSeek
            | Service::FilePread
            | Service::ThreadCreate
            | Service::ThreadExit
            | Service::ThreadJoin
            | Service::KeySetValue
            | Service::StaticTlsGetAddr => Err(Error::Host),
            Service::CxaExitRegister | Service::CxaExitFinalize => Err(Error::UnsupportedProfile),
            Service::AudioOutOpen => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                // The user (argument 0) is not checked: a main port plays
                // on the host device whichever user opens it.
                match (int(&args, 1)?, int(&args, 2)?) {
                    (PORT_CONTROLLER_SPEAKER, _) => Ok(Err(Errno::ENODEV)),
                    (PORT_MAIN, 0) => {
                        let [granule, rate, param] =
                            [3, 4, 5].map(|i| int(&args, i).map(|v| v as u32));
                        Ok(Format::from_param(param?, granule?, rate?)
                            .and_then(|format| audio.ports().open(format)))
                    }
                    // Another port type or index has unestablished
                    // behaviour: a first-stop refusal, not a guess.
                    _ => Err(Error::UnsupportedProfile),
                }
            }
            Service::AudioOutClose => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                match audio.classic(int(&args, 0)? as u64) {
                    Some(handle) => Ok(audio.close(handle)),
                    None => Ok(Err(Errno::EBADF)),
                }
            }
            // No level is applied to a stream, so a setter on an open
            // (main) port stops the session rather than answering a
            // success nothing honours; on any other handle it is EBADF.
            Service::AudioOutSetVolume | Service::AudioOutSetSpeakerMix => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                let handle = audio.classic(int(&args, 0)? as u64);
                if handle.is_some_and(|h| audio.ports().is_open(h)) {
                    return Err(Error::UnsupportedProfile);
                }
                Ok(Err(Errno::EBADF))
            }
            Service::AudioOutOutput | Service::AudioCtxPush => Err(Error::Host),
            Service::AudioCtxInitialize
            | Service::AudioCtxResetParam
            | Service::AudioCtxQueryMemory
            | Service::AudioCtxCreate
            | Service::AudioCtxSetAttributes
            | Service::AudioCtxUserCreate
            | Service::AudioCtxPortCreate
            | Service::AudioCtxPortGetState
            | Service::AudioCtxPortSetAttributes
            | Service::AudioCtxPortDestroy
            | Service::AudioCtxAdvance => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                audio_context_call(audio, access, service, &args)
            }
        }
    }

    /// Checks a `ThreadCreate` call and records it for `start_threads`:
    /// the attribute record (null is joinable) must hold a known detach
    /// state and a zero reserved word, else EINVAL; the new thread object
    /// is created now (EAGAIN at the object cap). `None` when recorded.
    fn create(&mut self, participant: ParticipantId, args: &Args) -> Result<Option<Errno>, Error> {
        self.sync.threads.caller(participant)?;
        let joinable = match args.input(2) {
            None => true,
            Some(record) => {
                let word = |at: usize| {
                    record
                        .get(at..at + 4)
                        .and_then(|b| b.try_into().ok())
                        .map(u32::from_le_bytes)
                        .ok_or(Error::Host)
                };
                match (word(0)?, word(4)?) {
                    (CREATE_JOINABLE, 0) => true,
                    (CREATE_DETACHED, 0) => false,
                    _ => return Ok(Some(Errno::EINVAL)),
                }
            }
        };
        let handle = match self.sync.waits.thread() {
            Ok(handle) => handle,
            Err(WaitError::Limit) => return Ok(Some(Errno::EAGAIN)),
            Err(_) => return Err(Error::Host),
        };
        self.sync.threads.pending.push(Pending {
            creator: participant,
            handle,
            entry: int(args, 0)? as u64,
            arg: int(args, 1)? as u64,
            joinable,
        });
        Ok(None)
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
            .complete_ready(coordinator, sealed, |access, completion| {
                // Only a join ends with `Joined`; its cookie is the value
                // destination (0 for none), revalidated here.
                if let Outcome::Joined(value) = completion.outcome {
                    let rax = joined(access, completion.cookie, value)?.unwrap_or_else(Errno::ret);
                    return Ok(Service::ThreadJoin.signature().ret.reply(rax));
                }
                let rax = finished(completion.outcome)?.unwrap_or_else(Errno::ret);
                let service = Service::ALL
                    .get(completion.cookie as usize)
                    .ok_or(Error::Host)?;
                Ok(service.signature().ret.reply(rax))
            })?;
        let audio = match &mut self.audio {
            Some(audio) => audio
                .complete(coordinator, sealed, |rax| {
                    Service::AudioOutOutput.signature().ret.reply(rax)
                })
                .map_err(|(n, error)| (waits + n, error))?,
            None => 0,
        };
        let done = waits + audio;
        self.reads
            .pump(&mut self.files, coordinator, sealed)
            .map(|n| done + n)
            .map_err(|(n, error)| (done + n, error))
    }
}

/// Writes a completed join's value at `at` (nothing for 0) after a fresh
/// check: a destination that is no longer mapped or writable is EFAULT, and
/// the join stays done (completion never rolls back).
fn joined<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: u64,
    value: u64,
) -> Result<Result<u64, Errno>, Error> {
    if at == 0 {
        return Ok(Ok(0));
    }
    if checked(access.check(GuestVa(at), 8, true))?.is_err() {
        return Ok(Err(Errno::EFAULT));
    }
    access.write(GuestVa(at), &value.to_le_bytes())?;
    Ok(Ok(0))
}

/// One synchronous context-library call (every one but the push). Each is
/// admitted only at its stage of the sequence and with exactly its
/// recorded values (`audio_context`), or declined with a recorded error
/// (a non-main port record or a non-system user: EOPNOTSUPP; a port call
/// on a handle never issued: EBADF); anything else, a guest fault
/// included, stops the session (`UnsupportedProfile`), and a device that
/// cannot open the port stops it as `UnsupportedHost`. O(1): every record
/// is a fixed size.
fn audio_context_call<P: MemoryPort>(
    audio: &mut Audio,
    access: &mut ServiceAccess<'_, P>,
    service: Service,
    args: &Args,
) -> Result<Result<u64, Errno>, Error> {
    let record = |i| args.input(i).ok_or(Error::Host);
    // A staged output that faults at write time stops the session too.
    let write_out = |access: &mut ServiceAccess<'_, P>, bytes: &[u8]| {
        deliver(access, args, bytes)?.map_err(|_| Error::UnsupportedProfile)?;
        Ok::<Result<u64, Errno>, Error>(Ok(0))
    };
    let ctx = &mut audio.context;
    // The port calls answer EBADF, before reading anything, for a handle
    // the sequence never issued; an issued handle of another kind still
    // stops the session below.
    if matches!(
        service,
        Service::AudioCtxPortGetState
            | Service::AudioCtxPortSetAttributes
            | Service::AudioCtxPortDestroy
    ) && !ctx.issued(int(args, 0)?)
    {
        return Ok(Err(Errno::EBADF));
    }
    match service {
        Service::AudioCtxInitialize => ctx.step(Stage::Fresh, Stage::Initialized).map(|()| Ok(0)),
        // The record was checked writable; nothing is written to it.
        Service::AudioCtxResetParam => ctx.step(Stage::Initialized, Stage::Reset).map(|()| Ok(0)),
        Service::AudioCtxQueryMemory => {
            ctx.at(Stage::Reset)?;
            require(context::param(record(0)?))?;
            let answer = write_out(access, &MEMORY.to_le_bytes())?;
            ctx.step(Stage::Reset, Stage::Queried)?;
            Ok(answer)
        }
        Service::AudioCtxCreate => {
            ctx.at(Stage::Queried)?;
            require(context::param(record(0)?) && int(args, 2)? as u64 == MEMORY)?;
            let answer = write_out(access, &CONTEXT.to_le_bytes())?;
            ctx.step(Stage::Queried, Stage::Created)?;
            Ok(answer)
        }
        Service::AudioCtxSetAttributes => {
            ctx.at(Stage::Created)?;
            require(int(args, 0)? == i64::from(CONTEXT) && int(args, 2)? == 2)?;
            let values = context::attributes(record(1)?).ok_or(Error::UnsupportedProfile)?;
            for at in values {
                let mut byte = [0];
                read_in(access, at, &mut byte)?;
                require(context::attribute_value(byte[0]))?;
            }
            ctx.step(Stage::Created, Stage::Attributed).map(|()| Ok(0))
        }
        // Everything is read and checked before anything is stored, so a
        // refused call changes nothing; `set_port` refuses a call before
        // the port exists.
        Service::AudioCtxPortSetAttributes => {
            // The count only bounds the read; `port_attributes` admits
            // exactly the recorded lists (1 or 3 entries).
            let count = int(args, 2)?;
            let bounded = (1..=i64::from(PORT_ATTRS_MAX)).contains(&count);
            require(int(args, 0)? == i64::from(PORT) && bounded)?;
            let mut records = [0; (context::ATTR_LEN * PORT_ATTRS_MAX) as usize];
            let records = &mut records[..count as usize * context::ATTR_LEN as usize];
            read_in(access, int(args, 1)? as u64, records)?;
            let (buffer_at, words_at) =
                context::port_attributes(records).ok_or(Error::UnsupportedProfile)?;
            let mut buffer = [0; 8];
            read_in(access, buffer_at, &mut buffer)?;
            let buffer = u64::from_le_bytes(buffer);
            // Checked now so a bad address stops at the call that names it;
            // the push checks it again when it reads.
            require(checked(access.check(GuestVa(buffer), BUFFER_LEN, false))?.is_ok())?;
            let words = match words_at {
                None => None,
                Some(at) => {
                    let mut words = [[0; 4]; 2];
                    for (word, at) in words.iter_mut().zip(at) {
                        read_in(access, at, word)?;
                    }
                    Some(words.map(u32::from_le_bytes))
                }
            };
            ctx.set_port(buffer, words).map(|()| Ok(0))
        }
        // Any user but the system user is declined at any stage: nothing
        // is created or written, so no stage changes.
        Service::AudioCtxUserCreate if int(args, 0)? != USER_KIND => Ok(Err(Errno::EOPNOTSUPP)),
        Service::AudioCtxUserCreate => {
            ctx.at(Stage::Attributed)?;
            let answer = write_out(access, &USER.to_le_bytes())?;
            ctx.step(Stage::Attributed, Stage::User)?;
            Ok(answer)
        }
        Service::AudioCtxPortCreate => {
            let shape = context::port_param(record(1)?);
            // A recorded non-main record, after the main port and on the
            // context, is declined: no port opens and nothing is written.
            if shape == Some(PortShape::Declined) {
                ctx.at_port()?;
                require(int(args, 0)? == i64::from(CONTEXT))?;
                return Ok(Err(Errno::EOPNOTSUPP));
            }
            ctx.at(Stage::User)?;
            require(int(args, 0)? == i64::from(CONTEXT) && shape == Some(PortShape::Main))?;
            // The handle is written before the port opens, so a refused
            // write leaves no stream behind.
            let answer = write_out(access, &PORT.to_le_bytes())?;
            let port = audio
                .ports()
                .open(context::format()?)
                .map_err(|_| Error::UnsupportedHost)?;
            audio.context.step(Stage::User, Stage::Port(port))?;
            Ok(answer)
        }
        // The handle was issued (checked above), so it is the port once
        // it is the port's handle.
        Service::AudioCtxPortGetState => {
            require(int(args, 0)? == i64::from(PORT))?;
            Ok(Err(Errno::EOPNOTSUPP))
        }
        // Destroying an issued handle is not established.
        Service::AudioCtxPortDestroy => Err(Error::UnsupportedProfile),
        Service::AudioCtxAdvance => ctx.port(int(args, 0)?).map(|_| Ok(0)),
        _ => Err(Error::Host),
    }
}

/// Reads `out.len()` guest bytes at `at` for a context-library call; a
/// range that is not readable stops the session, as every guest fault of
/// that library does. O(len).
fn read_in<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: u64,
    out: &mut [u8],
) -> Result<(), Error> {
    require(checked(access.check(GuestVa(at), out.len(), false))?.is_ok())?;
    access.read(GuestVa(at), out)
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
