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
use super::equeue::{self, Flips};
use super::errno::{self, Bridge, Convention, Errno};
use super::files::{Files, PATH_MAX, Plan, STAT_LEN, SeekPlan};
use super::input::{Local, Profile, STATE_LEN, USER_LIST_LEN};
use super::marshal::checked;
use super::modules::{Image, SystemModules};
use super::network::Network;
use super::process_exit::ProcessExit;
use super::queued::Queued;
use super::reads::{Owner, ReadPath, Reads};
use super::save_data::SaveMemory;
use super::save_store::SaveStore;
use super::support::{self, Entropy};
use super::sync::{self, Objects, Step, finished};
use super::threads::{
    ATTR_LEN, CREATE_DETACHED, CREATE_JOINABLE, Pending, Spawn, Started, TeardownHook,
};
use super::vm::Vm;
use super::vm_calls;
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
    /// `(attribute slot out) -> kernel status`, creating default pthread attributes.
    KernelMutexAttrInit,
    /// `(attribute slot in/out) -> kernel status`, invalidating the handle.
    KernelMutexAttrDestroy,
    /// `(attribute slot, type: int) -> kernel status`.
    KernelMutexAttrSetType,
    /// `(attribute slot, type out) -> kernel status`.
    KernelMutexAttrGetType,
    /// `(mutex slot out, attributes slot or null, name or null) -> kernel status`.
    KernelMutexInit,
    /// `(mutex slot in/out) -> kernel status`.
    KernelMutexDestroy,
    /// `(mutex slot) -> kernel status`, blocking until acquired.
    KernelMutexLock,
    /// `(mutex slot) -> kernel status`, refusing a busy mutex.
    KernelMutexTrylock,
    /// `(mutex slot) -> kernel status`, releasing one recursion level.
    KernelMutexUnlock,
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
    /// FreeBSD amd64 `open(path, int flags, ...) -> int`: [`Self::FileOpen`]
    /// under the POSIX error convention (see [`Self::file_bridge`]).
    PosixOpen,
    /// FreeBSD `close(int) -> int`: [`Self::FileClose`], POSIX convention.
    PosixClose,
    /// FreeBSD `read(int, void *, size_t) -> ssize_t`: [`Self::FileRead`],
    /// POSIX convention.
    PosixRead,
    /// FreeBSD `pread(int, void *, size_t, off_t) -> ssize_t`:
    /// [`Self::FilePread`], POSIX convention.
    PosixPread,
    /// FreeBSD `lseek(int, off_t, int) -> off_t`: [`Self::FileSeek`],
    /// POSIX convention.
    PosixLseek,
    /// `(hook) -> 0`: the process-wide thread teardown hook, called with no
    /// arguments on each later exiting thread before its key destructors.
    /// One non-null registration only; see `docs/THREAD_EXIT_HOOK.md`.
    ThreadExitHookSet,
    /// `(system-module identifier) -> 0`, activating providers the catalog
    /// already covers; anything else stops the run (docs/MODULE_LIFECYCLE.md).
    SystemModuleLoad,
    /// `(system-module identifier) -> 0`, releasing one activation.
    SystemModuleUnload,
    /// Runtime ELF image load/start: always stops the run; no argument is read.
    ImageLoadStart,
    /// Runtime ELF image stop/unload: always stops the run; no argument is read.
    ImageStopUnload,
    /// `(initialization parameters: null) -> 0` (#136). A non-null record
    /// is refused. Errors (refused: the session ends, no code is answered):
    /// [`Local::user_init`].
    UserInitialize,
    /// `(user id out, 4 bytes) -> 0`. Errors (refused):
    /// [`Local::initial_user`].
    UserInitial,
    /// `(user list out, USER_LIST_LEN bytes) -> 0`. Errors (refused):
    /// [`Local::user_list`].
    UserList,
    /// `() -> 0` (#136). Errors (refused): [`Local::input_init`].
    InputInitialize,
    /// `(user id, type, index, parameters) -> device handle` (#136). Only
    /// type 0, index 0 and a null parameter record are proven; any other
    /// is refused. Errors (answered, the site skips the user):
    /// [`Local::open`].
    InputOpen,
    /// `(handle) -> 0` (#136). Errors (answered, the shutdown site closes
    /// never-opened slots and ignores the answer): [`Local::close`].
    InputClose,
    /// `(handle, state out, STATE_LEN bytes) -> 0` (#136). Errors
    /// (answered, the site skips the frame): [`Local::read`].
    InputRead,
    /// `(user, port type, index, granule frames, rate, data format) -> port
    /// handle`, over the installed audio sink (docs/AUDIO_OUTPUT.md). A
    /// controller-speaker port is ENODEV.
    AudioOutOpen,
    /// `(handle, granule address or 0 to flush) -> 0`, blocking while the
    /// port holds its depth of unplayed granules (or until flushed).
    AudioOutOutput,
    /// `(handle) -> 0`; a caller blocked on the port gets ECANCELED.
    AudioOutClose,
    /// `(search start, search end, len, alignment, type, phys out) -> int` (#131).
    DirectAllocate,
    /// `(len, alignment, type, phys out) -> int`: the whole direct space (#131).
    DirectAllocateMain,
    /// `(phys start, len) -> int`: one whole unmapped allocation (#131).
    DirectRelease,
    /// `() -> the direct (physical) space size` (#131).
    DirectSize,
    /// `(address in/out, len, flags, alignment) -> int` (#131).
    VirtualReserve,
    /// `(address in/out, len, prot, flags, phys, alignment) -> int` (#131).
    DirectMap,
    /// `(address in/out, len, type, prot, flags, phys, alignment) -> int` (#131).
    DirectMapTyped,
    /// `(address in/out, len, prot, flags) -> int` (#131).
    FlexibleMap,
    /// `(address in/out, len, prot, flags, name) -> int` (#131).
    FlexibleMapNamed,
    /// `(address, len) -> int` (#131).
    MemoryUnmap,
    /// `(address, len, prot) -> int` (#131).
    MemoryProtect,
    /// `(address, len, type, prot) -> int` (#131).
    MemoryTypeProtect,
    /// `(address, flags, record out, record size) -> int` (#131).
    VirtualQuery,
    /// `(hook) -> 0`: a process-wide module cleanup query hook, which takes
    /// one 32-bit argument. One non-null registration only; the runtime
    /// path that would call it is refused. See `docs/THREAD_EXIT_HOOK.md`.
    ModuleCleanupQueryHookSet,
    /// `(hook) -> 0`: a process-wide module cleanup notice hook, which takes
    /// one 32-bit argument. Same rules as `ModuleCleanupQueryHookSet`.
    ModuleCleanupNoticeHookSet,
    /// `() -> argc`: the 32-bit count at the root entry's argument block,
    /// read from the block on every call.
    ProcessArgc,
    /// `() -> argv`: the root entry block's inline vector, the same
    /// writable words the entry received.
    ProcessArgv,
    /// Kernel `open(path, int flags, mode) -> int`: [`Self::FileOpen`] under
    /// the SCE status convention (see [`Self::file_bridge`]).
    KernelOpen,
    /// Kernel `close(int) -> int`: [`Self::FileClose`], SCE status.
    KernelClose,
    /// Kernel `read(int, void *, size_t) -> ssize_t`: [`Self::FileRead`],
    /// SCE status.
    KernelRead,
    /// Kernel `pread(int, void *, size_t, off_t) -> ssize_t`:
    /// [`Self::FilePread`], SCE status.
    KernelPread,
    /// Kernel `lseek(int, off_t, int) -> off_t`: [`Self::FileSeek`], SCE
    /// status.
    KernelLseek,
    /// Queued reads (`queued`), kernel side, POSIX convention:
    /// `(prefix, paths, count, ids out, sizes out, word) -> int`, one read
    /// id and file size per `prefix + path`. The last word is never touched.
    QueuedResolve,
    /// [`Self::QueuedResolve`] for an array of paths answered one by one.
    QueuedResolveEach,
    /// `(id, record) -> int`: always refused (EOPNOTSUPP or EBADF).
    QueuedStat,
    /// `(commands, priority) -> int`: runs a command buffer's records.
    QueuedSubmit,
    /// `(commands, priority, result out, submission out) -> int`.
    QueuedSubmitResult,
    /// `(submission) -> int`, blocking until that submission has run.
    QueuedWait,
    /// Queued reads, command library: `(commands) -> int`, a new command
    /// buffer object. Its errors end the session (no status is known).
    CommandsCreate,
    /// `(commands) -> int`.
    CommandsDestroy,
    /// `(commands) -> int`: drops every record.
    CommandsReset,
    /// `(commands, base, size) -> int`: where records are written.
    CommandsSetBuffer,
    /// `(commands, label, value, flags) -> int`: a record that writes the
    /// 32-bit `value` at `label` once every earlier record has run.
    CommandsWriteLabel,
    /// `(commands, word, word) -> int`: lets the buffer take read records.
    ReadCommandsCreate,
    /// `(commands, word, word) -> int`.
    ReadCommandsDestroy,
    /// `(commands, word, word, id, destination, len, offset) -> int`: a
    /// record that reads `len` bytes of file `id` at `offset`.
    ReadCommandsFile,
    /// `(user, bus type, index, parameter) -> display handle`, over the
    /// installed GPU provider (docs/GPU_PROVIDERS.md). Only the main output
    /// opens; the auxiliary one is `ENODEV`.
    DisplayOpen,
    /// `(display) -> 0`; the display's registrations are dropped.
    DisplayClose,
    /// `(display, record) -> EOPNOTSUPP` for an open display: no output
    /// state is reported, and the record is never touched.
    DisplayOutputStatus,
    /// `(record out, pixel format, tiling, width, height, option, 0, 0) ->
    /// 0`, filling the [`ATTRIBUTE_LEN`]-byte attribute record.
    DisplaySetBufferAttribute,
    /// `(display, set, start index, entries, count, attribute record, 0, 0)
    /// -> 0`: registers `count` buffers whose addresses lead each
    /// [`BUFFER_ENTRY_LEN`]-byte entry, all or none.
    DisplayRegisterBuffers,
    /// `(display, set) -> 0`, unregistering every buffer of the set.
    DisplayUnregisterBuffers,
    /// `(display, buffer index or -1 for blank, flip mode, argument) -> 0`,
    /// after every earlier submission.
    DisplaySubmitFlip,
    /// `(display, status record out) -> 0`, writing the
    /// [`FLIP_STATUS_LEN`]-byte record.
    DisplayFlipStatus,
    /// `(submission record) -> 0` on the graphics queue; the submission is
    /// complete when it returns, and every refusal stops the session.
    GpuSubmitDraw,
    /// `(compute queue, submission record) -> 0`, as `GpuSubmitDraw`.
    GpuSubmitCompute,
    /// `(...) -> 0`: a debug registration, which no output follows.
    GpuDebugRegister,
    /// Kernel `(microseconds) -> int`: sleeps the calling thread on the
    /// guest monotonic clock; POSIX convention (see [`Self::posix`]).
    SleepMicros,
    /// Kernel `(queue out, name) -> int`: a new event queue. The name is a
    /// label that is never read. POSIX convention.
    EventQueueCreate,
    /// Kernel `(queue) -> int`; a waiter answers ECANCELED. POSIX convention.
    EventQueueDelete,
    /// Kernel `(queue, events, max, count out, timeout or null) -> int`:
    /// waits up to the `u32` microseconds the timeout points at (null never
    /// expires) for one event, writes the count (1, or 0 with an error) and
    /// no event record. POSIX convention; a timeout is ETIMEDOUT.
    EventQueueWait,
    /// `(queue, display, user data) -> 0`: the queue gets an event for
    /// every flip the display accepts. Display family and convention.
    DisplayAddFlipEvent,
    /// `(handle, information out)` (#136): always EOPNOTSUPP, and nothing
    /// is read or written, because neither the record nor the call the
    /// sites make after a 0 answer is proven. Both sites keep their
    /// defaults on any non-zero answer.
    InputInformation,
    /// `() -> 0` (#136): the host shows no splash screen, so none remains
    /// after the call. Arguments are not read.
    SplashHide,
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
    /// `(command buffer, display, buffer index or -1 for blank, flip mode,
    /// argument) -> packet`: appends a flip to the draw command buffer,
    /// performed when the submission reaches it. Every builder answers the
    /// address it wrote at (docs/GPU_PROVIDERS.md).
    GpuCommandFlip,
    /// `(command buffer, display, buffer index) -> packet`: appends nothing,
    /// since no flipped buffer is ever still being shown.
    GpuCommandWaitSafe,
    /// `(command buffer, event, 0) -> packet`: appends an addressless event
    /// of the modelled set.
    GpuCommandEvent,
    /// `(command buffer, dwords) -> packet`: appends NOPs filling exactly
    /// `dwords` dwords (none for 0).
    GpuCommandNop,
    /// `(command buffer) -> packet`: appends a prefetch parser stall.
    GpuCommandStall,
    /// `(address, dwords) -> address`: writes NOPs filling exactly `dwords`
    /// dwords at `address`, with no command buffer.
    GpuCommandSetNop,
    /// `(compute command buffer, event, 0) -> packet`: appends the compute
    /// partial flush, the only event served on a compute command buffer.
    GpuCommandComputeEvent,
    /// `(compute command buffer, cache actions, base, size, poll interval)
    /// -> packet`: appends an `ACQUIRE_MEM` over the requested range.
    GpuCommandComputeAcquire,
    /// `() -> guest pointer` to the admitted main process-parameter envelope.
    ProcessParameters,
    /// `(table or null) -> void`, retaining ten guest allocator callback slots.
    ApplicationHeapSet,
    /// `() -> null`: no sanitizer allocator replacement is installed.
    SanitizerNewReplacements,
    /// `() -> null`: no sanitizer malloc replacement is installed.
    SanitizerMallocReplacements,
    /// `(record out) -> void`, returning persistent heap-trace state pointers.
    HeapTraceInfo,
    /// `(mutex slot) -> positive errno or zero`.
    PosixMutexLock,
    /// `(mutex slot) -> positive errno or zero`.
    PosixMutexUnlock,
    /// `() -> 0`: the diagnostic hardware profile has no enhanced mode.
    HardwareEnhancedAvailable,
    /// Broadcast on a checked condition variable with no admitted waiters.
    PosixCondBroadcast,
    /// `(handle out, name, attr, initial: int, maximum: int, options) -> kernel status`.
    KernelSemaphoreCreate,
    /// `(handle, units: int, timeout or null) -> kernel status`.
    KernelSemaphoreWait,
    /// `(handle, units: int) -> kernel status`, without blocking.
    KernelSemaphorePoll,
    /// `(handle, units: int) -> kernel status`.
    KernelSemaphoreSignal,
    /// `(handle) -> kernel status`, wakes blocked calls with deletion status.
    KernelSemaphoreDelete,
    /// `(rwlock slot out, attributes or null, name or null) -> signed kernel status`.
    /// Only default (null) attributes are qualified.
    KernelRwlockInit,
    /// `(rwlock slot in/out) -> signed kernel status`.
    KernelRwlockDestroy,
    /// `(thread attribute slot out) -> kernel status`, creating default attributes.
    KernelThreadAttrInit,
    /// `(thread attribute slot in/out) -> kernel status`, clearing a live handle.
    KernelThreadAttrDestroy,
    /// `(thread, initialized attributes slot) -> kernel status`, snapshots a live pool thread.
    KernelThreadAttrGet,
    /// `(attributes slot, stack address out, size out) -> kernel status`, snapshot only.
    KernelThreadAttrGetStack,
    /// Writes the configured logical CPU mask (u64).
    KernelThreadAttrGetAffinity,
    // Offline network family (#138, `network.rs`): console result codes.
    /// `(state out) -> 0`, writing the disconnected state.
    NetStateGet,
    /// `(code, info out) -> not connected`; writes nothing.
    NetInfoGet,
    /// `(function, argument, id out) -> 0`, a connection-state callback
    /// slot that owes one *disconnected* event.
    NetCallbackRegister,
    /// `(id) -> 0`; drops an owed event.
    NetCallbackUnregister,
    /// `() -> 0` after delivering owed events as guest callbacks on the
    /// calling thread.
    NetCallbackCheck,
    /// `(user, state out) -> 0`, writing the signed-out state.
    NpStateGet,
    /// `(user, online id out) -> signed out`; writes nothing.
    NpOnlineIdGet,
    /// `(user, account id out) -> signed out`; writes nothing.
    NpAccountIdGet,
    /// `(parameter) -> request id`.
    NpRequestCreate,
    /// `(request) -> 0`.
    NpRequestDelete,
    /// `(request, result out) -> 0` (finished) after one use.
    NpRequestPoll,
    /// `(request) -> 0`.
    NpRequestAbort,
    /// `(request, user) -> 0`; the poll reports signed out.
    NpReachabilityCheck,
    /// `(request, user, age out) -> 0`; the poll reports signed out.
    NpAccountAgeGet,
    /// `(parameter) -> request id`.
    NpAuthRequestCreate,
    /// `(request, parameter, code out, issuer out) -> 0`; signed out.
    NpAuthCodeGet,
    /// `(request, parameter, token out) -> 0`; signed out.
    NpAuthIdTokenGet,
    /// `(request, result out) -> 0` (finished) after one use.
    NpAuthRequestPoll,
    /// `(request) -> 0`.
    NpAuthRequestAbort,
    /// `(request) -> 0`.
    NpAuthRequestDelete,
    /// `(function, user data) -> id`, an account-state callback slot that
    /// owes one *signed out* delivery.
    NpStateCallbackRegister,
    /// `(id) -> 0`; drops an owed delivery.
    NpStateCallbackUnregister,
    /// `() -> 0` after delivering owed account states as guest callbacks on
    /// the calling thread.
    NpCallbackCheck,
    /// `(user, country out) -> signed out` or user not found; writes nothing.
    NpAccountCountryGet,
    // Save-data memory family (#135, `save_data.rs`): console result codes.
    /// `(parameter) -> 0`; the parameter is not interpreted.
    SaveDataInitialize,
    /// `() -> 0`; prepared slots become stale.
    SaveDataTerminate,
    /// `(setup record, result out) -> 0`, loading the slot from the store.
    SaveDataMemorySetup,
    /// `(get record) -> 0`, copying slot bytes and parameter out.
    SaveDataMemoryGet,
    /// `(set record) -> 0`, committing the updated slot durably first.
    SaveDataMemorySet,
    // Support family (#139, `support.rs`): ISO C byte strings, the C++
    // pure-virtual handler, random bytes and real-time clock conversions.
    /// `memcpy(dst, src, n) -> dst`; overlapping ranges copy as `memmove`.
    MemCopy,
    /// `memset(dst, c, n) -> dst`.
    MemFill,
    /// `strlen(s) -> length`.
    StrLength,
    /// `strcmp(a, b) -> difference of the first differing bytes`.
    StrCompare,
    /// `strncmp(a, b, n)`, as [`Self::StrCompare`] over at most `n` bytes.
    StrCompareBounded,
    /// `strncpy(dst, src, n) -> dst`, padding with NULs to `n` bytes.
    StrCopyBounded,
    /// `strncat(dst, src, n) -> dst`.
    StrAppendBounded,
    /// `strstr(haystack, needle) -> match address or 0`.
    StrFind,
    /// `strtoul(s, end out or 0, base) -> value`; ERANGE in errno on overflow.
    StrToUnsignedLong,
    /// `__cxa_pure_virtual()`: never returns; the session stops.
    PureVirtualCall,
    /// `(buffer, size <= 64) -> 0`, filled from the installed entropy source.
    RandomBytes,
    /// `(tick out) -> 0`: microseconds since 0001-01-01, UTC.
    RtcCurrentTick,
    /// `(date out, zone minutes) -> 0`: the current date at a UTC offset.
    RtcCurrentClock,
    /// `(date, seconds out) -> 0 or a date error`: date to Unix seconds.
    RtcDateToUnix,
    /// `(date out, seconds) -> 0`: Unix seconds to a date.
    RtcUnixToDate,
}

/// Bytes of the display buffer attribute record.
pub const ATTRIBUTE_LEN: u32 = 24;
/// Bytes of one buffer registration entry; its first 8 are the address.
pub const BUFFER_ENTRY_LEN: u32 = 0x20;
/// Bytes of the display flip status record.
pub const FLIP_STATUS_LEN: u32 = 0x40;
/// Bytes of a submission record.
pub const SUBMISSION_LEN: u32 = 16;
/// Bytes of the guest's command-buffer object (`services::commands`).
pub const COMMAND_BUFFER_LEN: u32 = 0x38;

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
/// A memory mapping name: at most 31 bytes and the terminator.
const NAME: Arg = Arg::Str {
    max: super::vm_calls::NAME_LEN,
    null: Null::Rejected,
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
/// A 32-bit result word.
const WORD32_OUT: Arg = Arg::Out {
    len: Len::Fixed(4),
    null: Null::Rejected,
};
/// A join's value destination; null means the value is not wanted.
const VALUE_OUT: Arg = Arg::Out {
    len: Len::Fixed(8),
    null: Null::Allowed,
};
/// A GPU submission record: commands address, dwords and flags.
const SUBMISSION: Arg = Arg::In {
    len: Len::Fixed(SUBMISSION_LEN),
    null: Null::Rejected,
};
/// A guest command-buffer object, read and advanced by the builder services
/// through service access; checked writable, never staged.
const COMMAND_BUFFER: Arg = Arg::Buffer {
    len: Len::Fixed(COMMAND_BUFFER_LEN),
    null: Null::Rejected,
    write: true,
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
const fn out(len: u32) -> Arg {
    Arg::Out {
        len: Len::Fixed(len),
        null: Null::Rejected,
    }
}
const USER_OUT: Arg = out(4);
const USER_LIST_OUT: Arg = out(USER_LIST_LEN as u32);
const STATE_OUT: Arg = out(STATE_LEN as u32);
const PARAM_IN: Arg = record_in(PARAM_LEN);
const PARAM_OUT: Arg = out(PARAM_LEN);
const SIZE_OUT: Arg = out(8);
const ATTRS_IN: Arg = record_in(ATTRS_LEN);
const PORT_PARAM_IN: Arg = record_in(PORT_PARAM_LEN);
/// A context-library handle is 32 bits in guest memory.
const AUDIO_HANDLE_OUT: Arg = out(4);
const MEMORY_ARG: Arg = Arg::Buffer {
    len: Len::Fixed(MEMORY as u32),
    null: Null::Rejected,
    write: true,
};
const fn signature(args: &'static [Arg], ret: Ret) -> Signature {
    Signature { args, ret }
}

impl Service {
    pub const ALL: [Self; 156] = [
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
        Self::KernelMutexAttrInit,
        Self::KernelMutexAttrDestroy,
        Self::KernelMutexAttrSetType,
        Self::KernelMutexAttrGetType,
        Self::KernelMutexInit,
        Self::KernelMutexDestroy,
        Self::KernelMutexLock,
        Self::KernelMutexTrylock,
        Self::KernelMutexUnlock,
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
        Self::PosixOpen,
        Self::PosixClose,
        Self::PosixRead,
        Self::PosixPread,
        Self::PosixLseek,
        Self::ThreadExitHookSet,
        Self::SystemModuleLoad,
        Self::SystemModuleUnload,
        Self::ImageLoadStart,
        Self::ImageStopUnload,
        Self::UserInitialize,
        Self::UserInitial,
        Self::UserList,
        Self::InputInitialize,
        Self::InputOpen,
        Self::InputClose,
        Self::InputRead,
        Self::AudioOutOpen,
        Self::AudioOutOutput,
        Self::AudioOutClose,
        Self::DirectAllocate,
        Self::DirectAllocateMain,
        Self::DirectRelease,
        Self::DirectSize,
        Self::VirtualReserve,
        Self::DirectMap,
        Self::DirectMapTyped,
        Self::FlexibleMap,
        Self::FlexibleMapNamed,
        Self::MemoryUnmap,
        Self::MemoryProtect,
        Self::MemoryTypeProtect,
        Self::VirtualQuery,
        Self::ModuleCleanupQueryHookSet,
        Self::ModuleCleanupNoticeHookSet,
        Self::ProcessArgc,
        Self::ProcessArgv,
        Self::KernelOpen,
        Self::KernelClose,
        Self::KernelRead,
        Self::KernelPread,
        Self::KernelLseek,
        Self::QueuedResolve,
        Self::QueuedResolveEach,
        Self::QueuedStat,
        Self::QueuedSubmit,
        Self::QueuedSubmitResult,
        Self::QueuedWait,
        Self::CommandsCreate,
        Self::CommandsDestroy,
        Self::CommandsReset,
        Self::CommandsSetBuffer,
        Self::CommandsWriteLabel,
        Self::ReadCommandsCreate,
        Self::ReadCommandsDestroy,
        Self::ReadCommandsFile,
        Self::DisplayOpen,
        Self::DisplayClose,
        Self::DisplayOutputStatus,
        Self::DisplaySetBufferAttribute,
        Self::DisplayRegisterBuffers,
        Self::DisplayUnregisterBuffers,
        Self::DisplaySubmitFlip,
        Self::DisplayFlipStatus,
        Self::GpuSubmitDraw,
        Self::GpuSubmitCompute,
        Self::GpuDebugRegister,
        Self::SleepMicros,
        Self::EventQueueCreate,
        Self::EventQueueDelete,
        Self::EventQueueWait,
        Self::DisplayAddFlipEvent,
        Self::InputInformation,
        Self::SplashHide,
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
        Self::GpuCommandFlip,
        Self::GpuCommandWaitSafe,
        Self::GpuCommandEvent,
        Self::GpuCommandNop,
        Self::GpuCommandStall,
        Self::GpuCommandSetNop,
        Self::GpuCommandComputeEvent,
        Self::GpuCommandComputeAcquire,
        Self::ProcessParameters,
        Self::ApplicationHeapSet,
        Self::SanitizerNewReplacements,
        Self::SanitizerMallocReplacements,
        Self::HeapTraceInfo,
        Self::PosixMutexLock,
        Self::PosixMutexUnlock,
        Self::HardwareEnhancedAvailable,
        Self::PosixCondBroadcast,
        Self::KernelSemaphoreCreate,
        Self::KernelSemaphoreWait,
        Self::KernelSemaphorePoll,
        Self::KernelSemaphoreSignal,
        Self::KernelSemaphoreDelete,
        Self::KernelRwlockInit,
        Self::KernelRwlockDestroy,
        Self::KernelThreadAttrInit,
        Self::KernelThreadAttrDestroy,
        Self::KernelThreadAttrGet,
        Self::KernelThreadAttrGetStack,
        Self::KernelThreadAttrGetAffinity,
    ];
    /// The offline network family (#138), kept apart from [`Self::ALL`] so
    /// tables indexed by core services stay unchanged.
    pub const NETWORK: [Self; 24] = [
        Self::NetStateGet,
        Self::NetInfoGet,
        Self::NetCallbackRegister,
        Self::NetCallbackUnregister,
        Self::NetCallbackCheck,
        Self::NpStateGet,
        Self::NpOnlineIdGet,
        Self::NpAccountIdGet,
        Self::NpRequestCreate,
        Self::NpRequestDelete,
        Self::NpRequestPoll,
        Self::NpRequestAbort,
        Self::NpReachabilityCheck,
        Self::NpAccountAgeGet,
        Self::NpAuthRequestCreate,
        Self::NpAuthCodeGet,
        Self::NpAuthIdTokenGet,
        Self::NpAuthRequestPoll,
        Self::NpAuthRequestAbort,
        Self::NpAuthRequestDelete,
        Self::NpStateCallbackRegister,
        Self::NpStateCallbackUnregister,
        Self::NpCallbackCheck,
        Self::NpAccountCountryGet,
    ];
    /// The save-data memory family (#135), kept apart like [`Self::NETWORK`].
    pub const SAVE_DATA: [Self; 5] = [
        Self::SaveDataInitialize,
        Self::SaveDataTerminate,
        Self::SaveDataMemorySetup,
        Self::SaveDataMemoryGet,
        Self::SaveDataMemorySet,
    ];

    /// The support family (#139), kept apart like [`Self::NETWORK`].
    pub const SUPPORT: [Self; 15] = [
        Self::MemCopy,
        Self::MemFill,
        Self::StrLength,
        Self::StrCompare,
        Self::StrCompareBounded,
        Self::StrCopyBounded,
        Self::StrAppendBounded,
        Self::StrFind,
        Self::StrToUnsignedLong,
        Self::PureVirtualCall,
        Self::RandomBytes,
        Self::RtcCurrentTick,
        Self::RtcCurrentClock,
        Self::RtcDateToUnix,
        Self::RtcUnixToDate,
    ];

    /// Every service: [`Self::ALL`], [`Self::NETWORK`], [`Self::SAVE_DATA`],
    /// then [`Self::SUPPORT`].
    pub fn each() -> impl Iterator<Item = Self> {
        Self::ALL
            .into_iter()
            .chain(Self::NETWORK)
            .chain(Self::SAVE_DATA)
            .chain(Self::SUPPORT)
    }

    /// Whether `queued` serves this service. O(1).
    pub(crate) fn queued(self) -> bool {
        matches!(
            self,
            Self::QueuedResolve
                | Self::QueuedResolveEach
                | Self::QueuedStat
                | Self::QueuedSubmit
                | Self::QueuedSubmitResult
                | Self::QueuedWait
                | Self::CommandsCreate
                | Self::CommandsDestroy
                | Self::CommandsReset
                | Self::CommandsSetBuffer
                | Self::CommandsWriteLabel
                | Self::ReadCommandsCreate
                | Self::ReadCommandsDestroy
                | Self::ReadCommandsFile
        )
    }

    /// The authored file service a bridged file service runs, and how the
    /// bridge answers errors, or `None`. Both share one provider:
    /// descriptors, cursors, read-only capabilities and canonical copy-out
    /// are the same, and so is a success value. Only the error answer
    /// differs from the authored negated code:
    /// - [`Bridge::Posix`]: `-1` in the declared result width, with the code
    ///   in the calling thread's errno word (FreeBSD libc `__error()`);
    /// - [`Bridge::Status`]: the code's SCE status ([`Errno::status`]), with
    ///   no errno write.
    ///
    /// O(1).
    pub(crate) fn file_bridge(self) -> Option<(Self, Bridge)> {
        use Bridge::{Posix, Status};
        Some(match self {
            Self::PosixOpen => (Self::FileOpen, Posix),
            Self::PosixClose => (Self::FileClose, Posix),
            Self::PosixRead => (Self::FileRead, Posix),
            Self::PosixPread => (Self::FilePread, Posix),
            Self::PosixLseek => (Self::FileSeek, Posix),
            Self::KernelOpen => (Self::FileOpen, Status),
            Self::KernelClose => (Self::FileClose, Status),
            Self::KernelRead => (Self::FileRead, Status),
            Self::KernelPread => (Self::FilePread, Status),
            Self::KernelLseek => (Self::FileSeek, Status),
            _ => return None,
        })
    }

    fn posix_pthread(self) -> bool {
        matches!(
            self,
            Self::PosixMutexLock | Self::PosixMutexUnlock | Self::PosixCondBroadcast
        )
    }

    pub(super) fn kernel_pthread(self) -> bool {
        matches!(
            self,
            Self::KernelMutexAttrInit
                | Self::KernelMutexAttrDestroy
                | Self::KernelMutexAttrSetType
                | Self::KernelMutexAttrGetType
                | Self::KernelMutexInit
                | Self::KernelMutexDestroy
                | Self::KernelMutexLock
                | Self::KernelMutexTrylock
                | Self::KernelMutexUnlock
                | Self::KernelRwlockInit
                | Self::KernelRwlockDestroy
                | Self::KernelThreadAttrInit
                | Self::KernelThreadAttrDestroy
                | Self::KernelThreadAttrGet
                | Self::KernelThreadAttrGetStack
                | Self::KernelThreadAttrGetAffinity
        )
    }

    pub(super) fn is_semaphore(self) -> bool {
        matches!(
            self,
            Self::KernelSemaphoreCreate
                | Self::KernelSemaphoreWait
                | Self::KernelSemaphorePoll
                | Self::KernelSemaphoreSignal
                | Self::KernelSemaphoreDelete
        )
    }
    fn kernel_status(self) -> bool {
        self.kernel_pthread() || self.is_semaphore()
    }

    /// The stable repository name a provider manifest selects this service by.
    /// It is the variant name, never a console identity. O(1).
    pub fn name(self) -> &'static str {
        match self {
            Self::KernelThreadAttrGet => "KernelThreadAttrGet",
            Self::KernelThreadAttrGetStack => "KernelThreadAttrGetStack",
            Self::KernelThreadAttrGetAffinity => "KernelThreadAttrGetAffinity",
            Self::KernelThreadAttrInit => "KernelThreadAttrInit",
            Self::KernelThreadAttrDestroy => "KernelThreadAttrDestroy",
            Self::KernelRwlockInit => "KernelRwlockInit",
            Self::KernelRwlockDestroy => "KernelRwlockDestroy",
            Self::KernelSemaphoreCreate => "KernelSemaphoreCreate",
            Self::KernelSemaphoreWait => "KernelSemaphoreWait",
            Self::KernelSemaphorePoll => "KernelSemaphorePoll",
            Self::KernelSemaphoreSignal => "KernelSemaphoreSignal",
            Self::KernelSemaphoreDelete => "KernelSemaphoreDelete",

            Self::SanitizerNewReplacements => "SanitizerNewReplacements",
            Self::SanitizerMallocReplacements => "SanitizerMallocReplacements",
            Self::PosixMutexLock => "PosixMutexLock",
            Self::PosixMutexUnlock => "PosixMutexUnlock",
            Self::HardwareEnhancedAvailable => "HardwareEnhancedAvailable",
            Self::PosixCondBroadcast => "PosixCondBroadcast",
            Self::HeapTraceInfo => "HeapTraceInfo",
            Self::ApplicationHeapSet => "ApplicationHeapSet",
            Self::ProcessParameters => "ProcessParameters",
            Self::FileOpen => "FileOpen",
            Self::FileClose => "FileClose",
            Self::FileRead => "FileRead",
            Self::FilePread => "FilePread",
            Self::FileSeek => "FileSeek",
            Self::FileStat => "FileStat",
            Self::PathStat => "PathStat",
            Self::EventCreate => "EventCreate",
            Self::EventSignal => "EventSignal",
            Self::EventWait => "EventWait",
            Self::EventClose => "EventClose",
            Self::MutexCreate => "MutexCreate",
            Self::MutexLock => "MutexLock",
            Self::MutexTrylock => "MutexTrylock",
            Self::MutexUnlock => "MutexUnlock",
            Self::MutexClose => "MutexClose",
            Self::KernelMutexAttrInit => "KernelMutexAttrInit",
            Self::KernelMutexAttrDestroy => "KernelMutexAttrDestroy",
            Self::KernelMutexAttrSetType => "KernelMutexAttrSetType",
            Self::KernelMutexAttrGetType => "KernelMutexAttrGetType",
            Self::KernelMutexInit => "KernelMutexInit",
            Self::KernelMutexDestroy => "KernelMutexDestroy",
            Self::KernelMutexLock => "KernelMutexLock",
            Self::KernelMutexTrylock => "KernelMutexTrylock",
            Self::KernelMutexUnlock => "KernelMutexUnlock",
            Self::ThreadCreate => "ThreadCreate",
            Self::ThreadExit => "ThreadExit",
            Self::ThreadJoin => "ThreadJoin",
            Self::ThreadDetach => "ThreadDetach",
            Self::ThreadSelf => "ThreadSelf",
            Self::KeyCreate => "KeyCreate",
            Self::KeyDelete => "KeyDelete",
            Self::KeySetValue => "KeySetValue",
            Self::KeyGetValue => "KeyGetValue",
            Self::ErrnoLocation => "ErrnoLocation",
            Self::PosixClockGettime => "PosixClockGettime",
            Self::StaticTlsGetAddr => "StaticTlsGetAddr",
            Self::CxaExitRegister => "CxaExitRegister",
            Self::CxaExitFinalize => "CxaExitFinalize",
            Self::PosixOpen => "PosixOpen",
            Self::PosixClose => "PosixClose",
            Self::PosixRead => "PosixRead",
            Self::PosixPread => "PosixPread",
            Self::PosixLseek => "PosixLseek",
            Self::ThreadExitHookSet => "ThreadExitHookSet",
            Self::SystemModuleLoad => "SystemModuleLoad",
            Self::SystemModuleUnload => "SystemModuleUnload",
            Self::ImageLoadStart => "ImageLoadStart",
            Self::ImageStopUnload => "ImageStopUnload",
            Self::UserInitialize => "UserInitialize",
            Self::UserInitial => "UserInitial",
            Self::UserList => "UserList",
            Self::InputInitialize => "InputInitialize",
            Self::InputOpen => "InputOpen",
            Self::InputClose => "InputClose",
            Self::InputRead => "InputRead",
            Self::AudioOutOpen => "AudioOutOpen",
            Self::AudioOutOutput => "AudioOutOutput",
            Self::AudioOutClose => "AudioOutClose",
            Self::DirectAllocate => "DirectAllocate",
            Self::DirectAllocateMain => "DirectAllocateMain",
            Self::DirectRelease => "DirectRelease",
            Self::DirectSize => "DirectSize",
            Self::VirtualReserve => "VirtualReserve",
            Self::DirectMap => "DirectMap",
            Self::DirectMapTyped => "DirectMapTyped",
            Self::FlexibleMap => "FlexibleMap",
            Self::FlexibleMapNamed => "FlexibleMapNamed",
            Self::MemoryUnmap => "MemoryUnmap",
            Self::MemoryProtect => "MemoryProtect",
            Self::MemoryTypeProtect => "MemoryTypeProtect",
            Self::VirtualQuery => "VirtualQuery",
            Self::NetStateGet => "NetStateGet",
            Self::NetInfoGet => "NetInfoGet",
            Self::NetCallbackRegister => "NetCallbackRegister",
            Self::NetCallbackUnregister => "NetCallbackUnregister",
            Self::NetCallbackCheck => "NetCallbackCheck",
            Self::NpStateGet => "NpStateGet",
            Self::NpOnlineIdGet => "NpOnlineIdGet",
            Self::NpAccountIdGet => "NpAccountIdGet",
            Self::NpRequestCreate => "NpRequestCreate",
            Self::NpRequestDelete => "NpRequestDelete",
            Self::NpRequestPoll => "NpRequestPoll",
            Self::NpRequestAbort => "NpRequestAbort",
            Self::NpReachabilityCheck => "NpReachabilityCheck",
            Self::NpAccountAgeGet => "NpAccountAgeGet",
            Self::NpAuthRequestCreate => "NpAuthRequestCreate",
            Self::NpAuthCodeGet => "NpAuthCodeGet",
            Self::NpAuthIdTokenGet => "NpAuthIdTokenGet",
            Self::NpAuthRequestPoll => "NpAuthRequestPoll",
            Self::NpAuthRequestAbort => "NpAuthRequestAbort",
            Self::NpAuthRequestDelete => "NpAuthRequestDelete",
            Self::NpStateCallbackRegister => "NpStateCallbackRegister",
            Self::NpStateCallbackUnregister => "NpStateCallbackUnregister",
            Self::NpCallbackCheck => "NpCallbackCheck",
            Self::NpAccountCountryGet => "NpAccountCountryGet",
            Self::ModuleCleanupQueryHookSet => "ModuleCleanupQueryHookSet",
            Self::ModuleCleanupNoticeHookSet => "ModuleCleanupNoticeHookSet",
            Self::ProcessArgc => "ProcessArgc",
            Self::ProcessArgv => "ProcessArgv",
            Self::KernelOpen => "KernelOpen",
            Self::KernelClose => "KernelClose",
            Self::KernelRead => "KernelRead",
            Self::KernelPread => "KernelPread",
            Self::KernelLseek => "KernelLseek",
            Self::QueuedResolve => "QueuedResolve",
            Self::QueuedResolveEach => "QueuedResolveEach",
            Self::QueuedStat => "QueuedStat",
            Self::QueuedSubmit => "QueuedSubmit",
            Self::QueuedSubmitResult => "QueuedSubmitResult",
            Self::QueuedWait => "QueuedWait",
            Self::CommandsCreate => "CommandsCreate",
            Self::CommandsDestroy => "CommandsDestroy",
            Self::CommandsReset => "CommandsReset",
            Self::CommandsSetBuffer => "CommandsSetBuffer",
            Self::CommandsWriteLabel => "CommandsWriteLabel",
            Self::ReadCommandsCreate => "ReadCommandsCreate",
            Self::ReadCommandsDestroy => "ReadCommandsDestroy",
            Self::ReadCommandsFile => "ReadCommandsFile",
            Self::DisplayOpen => "DisplayOpen",
            Self::DisplayClose => "DisplayClose",
            Self::DisplayOutputStatus => "DisplayOutputStatus",
            Self::DisplaySetBufferAttribute => "DisplaySetBufferAttribute",
            Self::DisplayRegisterBuffers => "DisplayRegisterBuffers",
            Self::DisplayUnregisterBuffers => "DisplayUnregisterBuffers",
            Self::DisplaySubmitFlip => "DisplaySubmitFlip",
            Self::DisplayFlipStatus => "DisplayFlipStatus",
            Self::GpuSubmitDraw => "GpuSubmitDraw",
            Self::GpuSubmitCompute => "GpuSubmitCompute",
            Self::GpuDebugRegister => "GpuDebugRegister",
            Self::SleepMicros => "SleepMicros",
            Self::EventQueueCreate => "EventQueueCreate",
            Self::EventQueueDelete => "EventQueueDelete",
            Self::EventQueueWait => "EventQueueWait",
            Self::DisplayAddFlipEvent => "DisplayAddFlipEvent",
            Self::InputInformation => "InputInformation",
            Self::SplashHide => "SplashHide",
            Self::AudioOutSetVolume => "AudioOutSetVolume",
            Self::AudioOutSetSpeakerMix => "AudioOutSetSpeakerMix",
            Self::AudioCtxInitialize => "AudioCtxInitialize",
            Self::AudioCtxResetParam => "AudioCtxResetParam",
            Self::AudioCtxQueryMemory => "AudioCtxQueryMemory",
            Self::AudioCtxCreate => "AudioCtxCreate",
            Self::AudioCtxSetAttributes => "AudioCtxSetAttributes",
            Self::AudioCtxUserCreate => "AudioCtxUserCreate",
            Self::AudioCtxPortCreate => "AudioCtxPortCreate",
            Self::AudioCtxPortGetState => "AudioCtxPortGetState",
            Self::AudioCtxPortSetAttributes => "AudioCtxPortSetAttributes",
            Self::AudioCtxAdvance => "AudioCtxAdvance",
            Self::AudioCtxPush => "AudioCtxPush",
            Self::AudioCtxPortDestroy => "AudioCtxPortDestroy",
            Self::GpuCommandFlip => "GpuCommandFlip",
            Self::GpuCommandWaitSafe => "GpuCommandWaitSafe",
            Self::GpuCommandEvent => "GpuCommandEvent",
            Self::GpuCommandNop => "GpuCommandNop",
            Self::GpuCommandStall => "GpuCommandStall",
            Self::GpuCommandSetNop => "GpuCommandSetNop",
            Self::GpuCommandComputeEvent => "GpuCommandComputeEvent",
            Self::GpuCommandComputeAcquire => "GpuCommandComputeAcquire",
            Self::SaveDataInitialize => "SaveDataInitialize",
            Self::SaveDataTerminate => "SaveDataTerminate",
            Self::SaveDataMemorySetup => "SaveDataMemorySetup",
            Self::SaveDataMemoryGet => "SaveDataMemoryGet",
            Self::SaveDataMemorySet => "SaveDataMemorySet",
            Self::MemCopy => "MemCopy",
            Self::MemFill => "MemFill",
            Self::StrLength => "StrLength",
            Self::StrCompare => "StrCompare",
            Self::StrCompareBounded => "StrCompareBounded",
            Self::StrCopyBounded => "StrCopyBounded",
            Self::StrAppendBounded => "StrAppendBounded",
            Self::StrFind => "StrFind",
            Self::StrToUnsignedLong => "StrToUnsignedLong",
            Self::PureVirtualCall => "PureVirtualCall",
            Self::RandomBytes => "RandomBytes",
            Self::RtcCurrentTick => "RtcCurrentTick",
            Self::RtcCurrentClock => "RtcCurrentClock",
            Self::RtcDateToUnix => "RtcDateToUnix",
            Self::RtcUnixToDate => "RtcUnixToDate",
        }
    }
    /// The service with exactly this stable name. O(|ALL| + |NETWORK| + |SAVE_DATA| + |SUPPORT|) bounded
    /// comparisons.
    pub fn from_name(name: &[u8]) -> Option<Self> {
        Self::each().find(|s| s.name().as_bytes() == name)
    }

    /// The teardown hook this service registers, if it is one.
    pub(super) const fn teardown_hook(self) -> Option<TeardownHook> {
        match self {
            Self::ThreadExitHookSet => Some(TeardownHook::Thread),
            Self::ModuleCleanupQueryHookSet => Some(TeardownHook::Query),
            Self::ModuleCleanupNoticeHookSet => Some(TeardownHook::Notice),
            _ => None,
        }
    }

    /// Whether a service that is not a file bridge answers errors in the
    /// POSIX convention ([`Bridge::Posix`]): the kernel sleep and event
    /// queue calls, like the queued-read kernel calls. O(1).
    pub(crate) fn posix(self) -> bool {
        matches!(
            self,
            Self::SleepMicros
                | Self::EventQueueCreate
                | Self::EventQueueDelete
                | Self::EventQueueWait
        )
    }

    /// Whether this is a GPU submission or display service, run over the
    /// installed GPU provider. O(1). The debug registration needs none.
    pub const fn is_gpu(self) -> bool {
        matches!(
            self,
            Self::DisplayOpen
                | Self::DisplayClose
                | Self::DisplayOutputStatus
                | Self::DisplaySetBufferAttribute
                | Self::DisplayRegisterBuffers
                | Self::DisplayUnregisterBuffers
                | Self::DisplaySubmitFlip
                | Self::DisplayFlipStatus
                | Self::GpuSubmitDraw
                | Self::GpuSubmitCompute
        )
    }

    /// Whether this is a context-library call, whose guest faults stop the
    /// session instead of answering an errno (no status of that library is
    /// established).
    fn context(self) -> bool {
        matches!(super::catalog::family(self), Self::AudioCtxInitialize)
    }

    /// Whether this is a command-buffer builder service, which writes guest
    /// memory only and needs no provider. O(1).
    pub const fn is_command(self) -> bool {
        matches!(
            self,
            Self::GpuCommandFlip
                | Self::GpuCommandWaitSafe
                | Self::GpuCommandEvent
                | Self::GpuCommandNop
                | Self::GpuCommandStall
                | Self::GpuCommandSetNop
                | Self::GpuCommandComputeEvent
                | Self::GpuCommandComputeAcquire
        )
    }

    /// Whether argument `i` is a path, so that an unterminated string is
    /// ENAMETOOLONG rather than EINVAL.
    pub(super) fn path_arg(self, i: usize) -> bool {
        matches!(
            self,
            Self::FileOpen | Self::PathStat | Self::QueuedResolve | Self::QueuedResolveEach
        ) && i == 0
    }

    /// Whether this service answers a decoded console call site whose error
    /// convention is unproven: every error, a bad-argument fault included,
    /// is then refused (`Error::UnsupportedProfile`) rather than answered
    /// with an invented code. Success, where there is one, is 0. The open,
    /// read and information sites branch on any failure, and the close site
    /// ignores its answer, so those errors are answered.
    fn refuses_errors(self) -> bool {
        matches!(
            self,
            Self::UserInitialize
                | Self::UserInitial
                | Self::UserList
                | Self::SplashHide
                | Self::InputInitialize
        )
    }

    /// The declared System V signature. O(1).
    pub fn signature(self) -> Signature {
        match self {
            Self::KernelSemaphoreCreate => signature(
                &[
                    HANDLE_OUT,
                    Arg::Str {
                        max: 256,
                        null: Null::Rejected,
                    },
                    U32,
                    I32,
                    I32,
                    U64,
                ],
                STATUS,
            ),
            Self::KernelSemaphoreWait => signature(&[U64, I32, U64], STATUS),
            Self::KernelSemaphorePoll | Self::KernelSemaphoreSignal => {
                signature(&[U64, I32], STATUS)
            }
            Self::KernelSemaphoreDelete => signature(&[U64], STATUS),
            Self::ApplicationHeapSet | Self::HeapTraceInfo => signature(&[U64], Ret::Void),
            Self::ProcessParameters
            | Self::SanitizerNewReplacements
            | Self::SanitizerMallocReplacements => signature(&[], WORD),
            Self::FileOpen => signature(&[PATH, U32], STATUS),
            // C `int` flags; a mode in the variadic third register is never
            // consumed, since creation is EROFS on the read-only mounts.
            Self::PosixOpen | Self::KernelOpen => signature(&[PATH, I32], STATUS),
            Self::FileClose | Self::PosixClose | Self::KernelClose => signature(&[I32], STATUS),
            Self::FileRead | Self::PosixRead | Self::KernelRead => {
                signature(&[I32, DESTINATION, U64], SIZE)
            }
            Self::FilePread | Self::PosixPread | Self::KernelPread => {
                signature(&[I32, DESTINATION, U64, I64], SIZE)
            }
            Self::FileSeek | Self::PosixLseek | Self::KernelLseek => {
                signature(&[I32, I64, I32], SIZE)
            }
            Self::FileStat => signature(&[I32, RECORD], STATUS),
            Self::PathStat => signature(&[PATH, RECORD], STATUS),
            Self::EventCreate => signature(&[HANDLE_OUT, U32, U32], STATUS),
            Self::MutexCreate => signature(&[HANDLE_OUT], STATUS),
            Self::HardwareEnhancedAvailable => signature(&[], STATUS),
            Self::PosixMutexLock | Self::PosixMutexUnlock | Self::PosixCondBroadcast => {
                signature(&[U64], STATUS)
            }
            Self::KernelThreadAttrGet => signature(&[U64, U64], STATUS),
            Self::KernelThreadAttrGetStack => signature(&[U64, U64, U64], STATUS),
            Self::KernelThreadAttrGetAffinity => signature(&[U64, U64], STATUS),
            Self::KernelRwlockDestroy
            | Self::KernelThreadAttrInit
            | Self::KernelThreadAttrDestroy => signature(&[U64], STATUS),
            Self::KernelMutexAttrInit | Self::KernelMutexAttrDestroy => signature(&[U64], STATUS),
            Self::KernelMutexAttrSetType => signature(&[U64, I32], STATUS),
            Self::KernelMutexAttrGetType => signature(&[U64, U64], STATUS),
            Self::KernelMutexInit | Self::KernelRwlockInit => signature(
                &[
                    U64,
                    U64,
                    Arg::Str {
                        max: 256,
                        null: Null::Allowed,
                    },
                ],
                STATUS,
            ),
            Self::KernelMutexDestroy
            | Self::KernelMutexLock
            | Self::KernelMutexTrylock
            | Self::KernelMutexUnlock => signature(&[U64], STATUS),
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
            Self::ThreadSelf | Self::ErrnoLocation | Self::ProcessArgv => signature(&[], WORD),
            // C `int`, like the count the entry's CRT reads.
            Self::ProcessArgc => signature(&[], STATUS),
            Self::KeyCreate => signature(&[U64], STATUS),
            Self::KeyDelete => signature(&[I32], STATUS),
            Self::KeySetValue => signature(&[I32, U64], STATUS),
            Self::KeyGetValue => signature(&[I32], WORD),
            // Decode the numeric VA first; clock selection precedes copy-out.
            Self::PosixClockGettime => signature(&[I32, U64], STATUS),
            Self::CxaExitRegister => signature(&[U64, U64, U64], STATUS),
            Self::CxaExitFinalize => signature(&[U64], Ret::Void),
            Self::ThreadExitHookSet
            | Self::ModuleCleanupQueryHookSet
            | Self::ModuleCleanupNoticeHookSet => signature(&[U64], STATUS),
            Self::SystemModuleLoad | Self::SystemModuleUnload => signature(&[U32], STATUS),
            // Path or handle, argument count, argument vector, flags, options
            // and result pointer, as raw words: they are never decoded.
            Self::ImageLoadStart => signature(&[U64, U64, U64, U32, U64, U64], STATUS),
            Self::ImageStopUnload => signature(&[I32, U64, U64, U32, U64, U64], STATUS),
            Self::UserInitialize => signature(&[U64], STATUS),
            Self::InputInitialize | Self::SplashHide => signature(&[], STATUS),
            Self::UserInitial => signature(&[USER_OUT], STATUS),
            Self::UserList => signature(&[USER_LIST_OUT], STATUS),
            Self::InputOpen => signature(&[I32, I32, I32, U64], SIZE),
            Self::InputClose => signature(&[I32], STATUS),
            Self::InputRead => signature(&[I32, STATE_OUT], STATUS),
            Self::InputInformation => signature(&[I32, U64], STATUS),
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
            // Validate only the fixed work area, even for an invalid size.
            Self::AudioCtxCreate => {
                signature(&[PARAM_IN, MEMORY_ARG, U64, AUDIO_HANDLE_OUT], STATUS)
            }
            Self::AudioCtxSetAttributes => signature(&[U32, ATTRS_IN, U32], STATUS),
            // Only a create that issues a handle uses its output pointer.
            Self::AudioCtxUserCreate => signature(&[I32, U64], STATUS),
            Self::AudioCtxPortCreate => signature(&[U32, PORT_PARAM_IN, U64], STATUS),
            // The state record is not decoded, so its address is not read.
            Self::AudioCtxPortGetState => signature(&[U32, U64], STATUS),
            // The entries' length follows from the count, so their address
            // is decoded as a number and checked once the count is.
            Self::AudioCtxPortSetAttributes => signature(&[U32, U64, U32], STATUS),
            Self::AudioCtxAdvance | Self::AudioCtxPortDestroy => signature(&[U32], STATUS),
            Self::AudioCtxPush => signature(&[U32, U32], STATUS),
            // #131: pointers are plain 64-bit addresses the provider checks
            // and copies itself, so a bad pointer is a guest fault, not EFAULT.
            Self::DirectAllocate => signature(&[I64, I64, U64, U64, I32, U64], STATUS),
            Self::DirectAllocateMain => signature(&[U64, U64, I32, U64], STATUS),
            Self::DirectRelease => signature(&[I64, U64], STATUS),
            Self::DirectSize => signature(&[], WORD),
            Self::VirtualReserve => signature(&[U64, U64, I32, U64], STATUS),
            Self::DirectMap => signature(&[U64, U64, I32, I32, I64, U64], STATUS),
            Self::DirectMapTyped => signature(&[U64, U64, I32, I32, I32, I64, U64], STATUS),
            Self::FlexibleMap => signature(&[U64, U64, I32, I32], STATUS),
            Self::FlexibleMapNamed => signature(&[U64, U64, I32, I32, NAME], STATUS),
            Self::MemoryUnmap => signature(&[U64, U64], STATUS),
            Self::MemoryProtect => signature(&[U64, U64, I32], STATUS),
            Self::MemoryTypeProtect => signature(&[U64, U64, I32, I32], STATUS),
            Self::VirtualQuery => signature(&[U64, I32, U64, U64], STATUS),
            // Network: integer arguments only, so decoding never faults and
            // each provider checks its own nulls in the console's order.
            Self::NetStateGet | Self::NpRequestCreate | Self::NpAuthRequestCreate => {
                signature(&[U64], STATUS)
            }
            Self::NetInfoGet
            | Self::NpStateGet
            | Self::NpOnlineIdGet
            | Self::NpAccountIdGet
            | Self::NpRequestPoll
            | Self::NpAuthRequestPoll
            | Self::NpAccountCountryGet => signature(&[I32, U64], STATUS),
            Self::NetCallbackRegister => signature(&[U64, U64, U64], STATUS),
            Self::NpStateCallbackRegister => signature(&[U64, U64], STATUS),
            Self::NetCallbackUnregister
            | Self::NpRequestDelete
            | Self::NpRequestAbort
            | Self::NpAuthRequestAbort
            | Self::NpAuthRequestDelete
            | Self::NpStateCallbackUnregister => signature(&[I32], STATUS),
            Self::NetCallbackCheck | Self::NpCallbackCheck => signature(&[], STATUS),
            Self::NpReachabilityCheck => signature(&[I32, I32], STATUS),
            Self::NpAccountAgeGet => signature(&[I32, I32, U64], STATUS),
            Self::NpAuthCodeGet => signature(&[I32, U64, U64, U64], STATUS),
            Self::NpAuthIdTokenGet => signature(&[I32, U64, U64], STATUS),
            // The parameter must be null and is never dereferenced.
            Self::DisplayOpen => signature(&[I32, I32, I32, U64], STATUS),
            Self::DisplayClose => signature(&[I32], STATUS),
            // The output status record's layout is not decoded, so its
            // address is a number that is never dereferenced.
            Self::DisplayOutputStatus => signature(&[I32, U64], STATUS),
            Self::DisplaySetBufferAttribute => signature(
                &[
                    Arg::Out {
                        len: Len::Fixed(ATTRIBUTE_LEN),
                        null: Null::Rejected,
                    },
                    U64,
                    U32,
                    U32,
                    U32,
                    U32,
                    U32,
                    U32,
                ],
                STATUS,
            ),
            // The entries are read by the service once the count is checked.
            Self::DisplayRegisterBuffers => signature(
                &[
                    I32,
                    I32,
                    I32,
                    U64,
                    I32,
                    Arg::In {
                        len: Len::Fixed(ATTRIBUTE_LEN),
                        null: Null::Rejected,
                    },
                    U32,
                    U32,
                ],
                STATUS,
            ),
            Self::DisplayUnregisterBuffers => signature(&[I32, I32], STATUS),
            Self::DisplaySubmitFlip => signature(&[I32, I32, I32, I64], STATUS),
            Self::DisplayFlipStatus => signature(
                &[
                    I32,
                    Arg::Out {
                        len: Len::Fixed(FLIP_STATUS_LEN),
                        null: Null::Rejected,
                    },
                ],
                STATUS,
            ),
            // The commands the record names are decoded from canonical
            // memory by the provider, not marshalled.
            Self::GpuSubmitDraw => signature(&[SUBMISSION], STATUS),
            Self::GpuSubmitCompute => signature(&[U32, SUBMISSION], STATUS),
            // No argument is read: the registration has no effect.
            Self::GpuDebugRegister => signature(&[], STATUS),
            Self::SleepMicros => signature(&[U32], STATUS),
            // The name is a label, never dereferenced.
            Self::EventQueueCreate => signature(&[HANDLE_OUT, U64], STATUS),
            Self::EventQueueDelete => signature(&[U64], STATUS),
            // No event record is written, so the events address is a number.
            Self::EventQueueWait => signature(
                &[
                    U64,
                    U64,
                    I32,
                    WORD32_OUT,
                    Arg::In {
                        len: Len::Fixed(4),
                        null: Null::Allowed,
                    },
                ],
                STATUS,
            ),
            Self::DisplayAddFlipEvent => signature(&[U64, I32, U64], STATUS),
            // A builder answers a guest address, never an error.
            Self::GpuCommandFlip => signature(&[COMMAND_BUFFER, I32, I32, I32, I64], WORD),
            Self::GpuCommandWaitSafe => signature(&[COMMAND_BUFFER, I32, I32], WORD),
            Self::GpuCommandEvent => signature(&[COMMAND_BUFFER, U32, U32], WORD),
            Self::GpuCommandNop => signature(&[COMMAND_BUFFER, U32], WORD),
            Self::GpuCommandStall => signature(&[COMMAND_BUFFER], WORD),
            // The address is checked by the service, for the NOPs' length.
            Self::GpuCommandSetNop => signature(&[U64, U32], WORD),
            Self::GpuCommandComputeEvent => signature(&[COMMAND_BUFFER, U32, U32], WORD),
            Self::GpuCommandComputeAcquire => {
                signature(&[COMMAND_BUFFER, U32, U64, U64, U32], WORD)
            }
            // Save data (#135): record pointers as plain integers; each
            // provider checks its own nulls and copies its own records.
            Self::SaveDataInitialize | Self::SaveDataMemoryGet | Self::SaveDataMemorySet => {
                signature(&[U64], STATUS)
            }
            Self::SaveDataTerminate => signature(&[], STATUS),
            Self::SaveDataMemorySetup => signature(&[U64, U64], STATUS),
            // Support (#139): plain integers, so decoding never faults and
            // each provider checks and copies its own pointers.
            Self::MemCopy | Self::StrCopyBounded | Self::StrAppendBounded => {
                signature(&[U64, U64, U64], WORD)
            }
            Self::MemFill => signature(&[U64, I32, U64], WORD),
            Self::StrLength => signature(&[U64], WORD),
            Self::StrCompare => signature(&[U64, U64], STATUS),
            Self::StrCompareBounded => signature(&[U64, U64, U64], STATUS),
            Self::StrFind => signature(&[U64, U64], WORD),
            Self::StrToUnsignedLong => signature(&[U64, U64, I32], WORD),
            Self::PureVirtualCall => signature(&[], Ret::Void),
            Self::RandomBytes | Self::RtcDateToUnix => signature(&[U64, U64], STATUS),
            Self::RtcCurrentTick => signature(&[U64], STATUS),
            Self::RtcCurrentClock => signature(&[U64, I32], STATUS),
            Self::RtcUnixToDate => signature(&[U64, I64], STATUS),
            Self::StaticTlsGetAddr => signature(
                &[Arg::In {
                    len: Len::Fixed(16),
                    null: Null::Rejected,
                }],
                WORD,
            ),
            // Counted arrays are copied by `queued`; the last word is opaque.
            Self::QueuedResolve | Self::QueuedResolveEach => {
                signature(&[PATH, U64, U32, U64, U64, U64], STATUS)
            }
            Self::QueuedStat => signature(&[U32, U64], STATUS),
            Self::QueuedSubmit => signature(&[U64, U32], STATUS),
            Self::QueuedSubmitResult => signature(&[U64, U32, WORD32_OUT, WORD32_OUT], STATUS),
            Self::QueuedWait => signature(&[U32], STATUS),
            // A command buffer object is a key, never dereferenced.
            Self::CommandsCreate | Self::CommandsDestroy | Self::CommandsReset => {
                signature(&[U64], STATUS)
            }
            Self::CommandsSetBuffer => signature(&[U64, U64, U64], STATUS),
            Self::CommandsWriteLabel => signature(&[U64, U64, U64, U32], STATUS),
            Self::ReadCommandsCreate | Self::ReadCommandsDestroy => {
                signature(&[U64, U64, U64], STATUS)
            }
            Self::ReadCommandsFile => signature(&[U64, U64, U64, U32, U64, U64, U64], STATUS),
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
    /// A system-module table from another catalog, or a second table.
    ModuleTable,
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
            Self::ModuleTable => "dispatch-module-table-invalid",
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
    /// The admitted startup owner whose service list built the import table
    /// (`crate::startup`); 0 for [`Self::new`].
    startup_owner: u64,
    /// `ImportId` -> service; `None` for a weak import bound to a
    /// diagnostic trap, which stops the session when called.
    by_import: Box<[Option<Service>]>,
    // Stop reader threads before dropping the handles their jobs use.
    reads: Reads,
    files: Files,
    queued: Queued,
    sync: Objects,
    /// The event queues each display's flips trigger.
    flips: Flips,
    process_exit: Option<ProcessExit>,
    /// System-module activations; qualifies nothing until a table is attached.
    modules: SystemModules,
    /// Local users and input devices; none until [`Self::set_local`].
    local: Local,
    /// Audio output, once a host sink is installed.
    audio: Option<Audio>,
    /// The memory services' state; `None` until [`Dispatcher::with_memory`].
    vm: Option<Vm>,
    /// Offline network registrations and requests (#138): fixed tables.
    network: Network,
    heap_trace: Option<(nw_memory::Memory, nw_memory::Mapping)>,
    application_heap: Option<GuestVa>,
    pthreads: super::pthread::Pthreads,
    process_parameters: Option<(nw_memory::Memory, nw_memory::Mapping, nw_memory::ByteRange)>,
    /// The root entry's argument block (argc; argv at +8), the only source
    /// the argument getters answer from. `None` without one: a getter call
    /// then stops the session rather than invent arguments.
    arguments: Option<GuestVa>,
    /// The GPU submission and display provider, once installed.
    #[cfg(feature = "gpu")]
    gpu: Option<Box<super::gpu::Gpu>>,
    /// Save-data memory slots (#135); no store until
    /// [`Dispatcher::install_save_store`].
    save_data: SaveMemory,
    /// The random-bytes source (#139); none until [`Self::install_entropy`].
    entropy: Option<Box<dyn Entropy>>,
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
pub(super) fn int(args: &Args, i: usize) -> Result<i64, Error> {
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
    pub(crate) fn check_start<P: MemoryPort>(
        &self,
        coordinator: &Coordinator<P>,
    ) -> Result<(), Error> {
        coordinator.check_driver_start(&self.owner)
    }

    pub(super) fn thread_tag(&self, participant: ParticipantId) -> Result<u64, Error> {
        self.sync
            .threads
            .caller(participant)
            .map(|handle| handle.raw())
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
        Self::with_imports(by_import, 0, files, clock, limits, reads)
    }

    /// The import table of an admitted startup owner (`crate::startup`): import
    /// `i` is `services[i]`, each one resolved from its exact catalog token,
    /// then `traps` deferred-stop imports that stop the session when called
    /// (`MissingImport`). Every other part is as [`Self::new`]. O(I) for I
    /// imports.
    pub(crate) fn linked(
        startup_owner: u64,
        services: &[Service],
        traps: usize,
        files: Services,
        clock: GuestClock,
        limits: Limits,
        reads: ReadPath,
    ) -> Result<Self, DispatchError> {
        let len = services
            .len()
            .checked_add(traps)
            .ok_or(DispatchError::Allocation)?;
        let mut by_import = table(len, None)?;
        for (slot, &service) in by_import.iter_mut().zip(services) {
            *slot = Some(service);
        }
        Self::with_imports(by_import, startup_owner, files, clock, limits, reads)
    }

    /// The startup owner this dispatcher's import table came from; 0 if none.
    pub(crate) fn startup_owner(&self) -> u64 {
        self.startup_owner
    }

    fn with_imports(
        by_import: Box<[Option<Service>]>,
        startup_owner: u64,
        files: Services,
        clock: GuestClock,
        limits: Limits,
        reads: ReadPath,
    ) -> Result<Self, DispatchError> {
        if !reads.limits.valid() {
            return Err(DispatchError::Limits);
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
            startup_owner,
            by_import,
            reads: Reads::new(reads.limits, &files, reads.notifier)
                .map_err(|_| DispatchError::Thread)?,
            files: Files::new(files),
            queued: Queued::default(),
            sync: Objects::new(clock, limits),
            flips: Flips::default(),
            process_exit,
            modules: SystemModules::unissued(),
            local: Local::new(Profile::default(), None),
            audio: None,
            vm: None,
            network: Network::new(),
            heap_trace: None,
            application_heap: None,
            pthreads: super::pthread::Pthreads::new(),
            process_parameters: None,
            arguments: None,
            #[cfg(feature = "gpu")]
            gpu: None,
            save_data: SaveMemory::new(),
            entropy: None,
        })
    }

    /// Attaches the system-module table, once, after checking that it was
    /// built against exactly the `catalog` passed here. The dispatcher keeps
    /// no catalog of its own, so the caller must pass the catalog whose
    /// providers it was built from. Until then every system-module
    /// identifier is unqualified. O(1).
    pub fn attach_system_modules(
        &mut self,
        catalog: &super::catalog::Catalog,
        table: SystemModules,
    ) -> Result<(), DispatchError> {
        if self.modules.attached() || !table.issued_by(catalog) {
            return Err(DispatchError::ModuleTable);
        }
        self.modules = table;
        Ok(())
    }

    /// Supplies the session's local users and input source. Without it
    /// there is no user (the user calls are refused) and no input source
    /// (ENODEV). Call it
    /// before the first guest call: it replaces all user and device state.
    pub fn set_local(&mut self, local: Local) {
        self.local = local;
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

    /// Installs the host entropy source `RandomBytes` fills from (#139).
    /// Without one, a random-bytes call stops the session
    /// (`UnsupportedProfile`); it never answers with invented bytes. A
    /// second install replaces nothing and is `Duplicate(0)`.
    pub fn install_entropy(&mut self, entropy: Box<dyn Entropy>) -> Result<(), DispatchError> {
        if self.entropy.is_some() {
            return Err(DispatchError::Duplicate(0));
        }
        self.entropy = Some(entropy);
        Ok(())
    }

    /// Gives the memory services (#131) their state. Without it a memory
    /// service call stops the session (`UnsupportedProfile`). The Vm's
    /// Memory must be the session's canonical Memory; every call checks it.
    pub fn with_memory(mut self, vm: Vm) -> Self {
        self.vm = Some(vm);
        self
    }
    /// Binds the admitted envelope to its owning canonical storage. Only the
    /// startup owner supplies this capability; calls validate its mapping again.
    pub(crate) fn with_process_parameters(
        mut self,
        memory: nw_memory::Memory,
        parameter: Option<&crate::startup::ParameterRange>,
    ) -> Self {
        self.process_parameters = parameter.map(|p| (memory, p.mapping(), p.range()));
        self
    }

    pub(crate) fn with_heap_trace(
        mut self,
        memory: nw_memory::Memory,
        mapping: Option<nw_memory::Mapping>,
    ) -> Self {
        self.heap_trace = mapping.map(|mapping| (memory, mapping));
        self
    }

    /// The registered guest allocator table, for inspection. Entries are live
    /// guest pointers, never callable host pointers. The fixed startup pool
    /// requires no application-heap allocation; dynamic TLS is unsupported.
    pub fn application_heap_api(&self) -> Option<GuestVa> {
        self.application_heap
    }

    /// The memory services' state, for inspection.
    pub fn memory_services(&self) -> Option<&Vm> {
        self.vm.as_ref()
    }

    /// Installs the GPU provider the GPU submission and display services
    /// run on, with the binding's pixel-format words: each guest format
    /// word the attribute service accepts and the provider format it names.
    /// Without a provider, such a call stops the session
    /// (`UnsupportedProfile`); it never succeeds silently. Each call checks
    /// that the provider's canonical memory is the session's. A second
    /// install replaces nothing and is `Duplicate(0)`; a repeated format
    /// word is `Duplicate(i)` for its entry, and more than
    /// [`super::MAX_FORMATS`] words or a zero word is `Limits`.
    #[cfg(feature = "gpu")]
    pub fn install_gpu(
        &mut self,
        provider: nw_vulkan::provider::Provider,
        formats: &[(u64, nw_vulkan::provider::PixelFormat)],
    ) -> Result<(), DispatchError> {
        if self.gpu.is_some() {
            return Err(DispatchError::Duplicate(0));
        }
        self.gpu = Some(Box::new(super::gpu::Gpu::new(provider, formats)?));
        Ok(())
    }

    /// Progress host output on the owning thread, outside canonical epochs.
    pub(crate) fn host_progress(&mut self) -> Result<Option<std::time::Duration>, Error> {
        #[cfg(all(feature = "gpu", windows))]
        if let Some(gpu) = &mut self.gpu {
            match gpu.provider.poll_presentation().map_err(|_| Error::Host)? {
                Some(true) => return Err(Error::Cancelled),
                Some(false) => return Ok(Some(std::time::Duration::from_millis(10))),
                None => {}
            }
        }
        Ok(None)
    }

    /// Runs a GPU submission or display service over the installed
    /// provider (`super::gpu`).
    #[cfg(feature = "gpu")]
    fn gpu<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        service: Service,
        request: &Request,
    ) -> Result<Result<u64, Errno>, Error> {
        let gpu = self.gpu.as_deref_mut().ok_or(Error::UnsupportedProfile)?;
        super::gpu::serve(gpu, coordinator, sealed, service, request)
    }
    /// Whether `display` is open on the installed provider; without one the
    /// call stops the session, as every display service does. O(1).
    #[cfg(feature = "gpu")]
    fn display_open(&self, display: u32) -> Result<bool, Error> {
        let gpu = self.gpu.as_deref().ok_or(Error::UnsupportedProfile)?;
        Ok(gpu.provider.is_open(display))
    }
    /// Without the `gpu` feature no display can be open.
    #[cfg(not(feature = "gpu"))]
    fn display_open(&self, _: u32) -> Result<bool, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Without the `gpu` feature no provider can be installed.
    #[cfg(not(feature = "gpu"))]
    fn gpu<P: MemoryPort>(
        &mut self,
        _: &Coordinator<P>,
        _: &mut Sealed,
        _: Service,
        _: &Request,
    ) -> Result<Result<u64, Errno>, Error> {
        Err(Error::UnsupportedProfile)
    }

    /// Installs the durable host store the save-data memory services use
    /// (#135). Without one, a setup stops the session (`UnsupportedProfile`);
    /// no save ever succeeds without durable storage. A second install
    /// replaces nothing and is `Duplicate(0)`.
    pub fn install_save_store(&mut self, store: SaveStore) -> Result<(), DispatchError> {
        if self.save_data.install(store) {
            Ok(())
        } else {
            Err(DispatchError::Duplicate(0))
        }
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
                    // A hook is registered: this thread's end must run it.
                    if self.sync.threads.thread_hook().is_some() {
                        coordinator.call_at_exit(sealed, started.participant)?;
                    }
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
    /// Live offline network state: (connection callbacks, identity requests,
    /// authorization requests).
    pub fn network_live(&self) -> (usize, usize, usize) {
        self.network.live()
    }
    /// Save-data memory state (#135): (initialized, prepared live slots).
    pub fn save_data_live(&self) -> (bool, usize) {
        self.save_data.live()
    }
    /// Host bytes held by save-data memory slots.
    #[cfg(test)]
    pub(super) fn save_data_held(&self) -> usize {
        self.save_data.held()
    }
    /// Live account-state callback registrations, owed state deliveries of
    /// both callback libraries, and checks delivering now.
    pub fn network_callbacks(&self) -> (usize, usize, usize) {
        self.network.callbacks_live()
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
    /// Calls blocked until a queued submission has run.
    #[cfg(test)]
    pub(super) fn queued_waits(&self) -> usize {
        self.queued.waits()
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
            || self.queued.has_ready()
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
        tokens.extend(self.queued.drain());
        Ok(tokens)
    }

    /// Terminal session cleanup. No host reader can use a descriptor after
    /// its handle is closed. Each stage runs even when a prior stage failed.
    pub(super) fn shutdown(mut self) -> Result<(), Error> {
        let stopped = self.reads.stop();
        let drained = self.drain().map(drop);
        let closed = self.files.close_remaining();
        #[cfg(feature = "gpu")]
        let gpu = self
            .gpu
            .as_mut()
            .map_or(Ok(()), |gpu| gpu.provider.finish().map_err(|_| Error::Host));
        #[cfg(not(feature = "gpu"))]
        let gpu = Ok(());
        stopped.and(drained).and(closed).and(gpu)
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
        // A network check delivering on this thread is its innermost
        // callback sequence: its `Returned` comes first, and calls that
        // would start another sequence inside a network callback (thread or
        // process exit) are refused, their console behaviour there being
        // unverified. A nested check is refused by `Network::check`.
        if self.network.delivering(participant) {
            match call {
                Call::Returned { .. } => {
                    let next = self.network.returned(participant)?;
                    coordinator.respond(sealed, participant, next.reply)?;
                    self.network.commit(next);
                    return Ok(());
                }
                Call::Import(request)
                    if matches!(
                        self.service(request.import),
                        Some(Service::ThreadExit | Service::CxaExitFinalize)
                    ) =>
                {
                    return Err(Error::UnsupportedProfile);
                }
                // The coordinator posts no exit call inside a callback.
                Call::Exiting { .. } => return Err(Error::OutOfOrder),
                Call::Import(_) => {}
            }
        }
        if let Call::Import(request) = call
            && let Some(kind) = self
                .service(request.import)
                .and_then(Service::teardown_hook)
        {
            let machine = machine.ok_or(Error::UnsupportedProfile)?;
            machine.check_session(coordinator)?;
            return self.set_teardown_hook(
                coordinator,
                sealed,
                participant,
                machine,
                kind,
                GuestVa(request.args[0]),
            );
        }
        // Whether process exit runs a registered teardown hook (for the main
        // thread, or for module cleanup) is unproven: refuse before any
        // process callback runs.
        if let Call::Exiting { .. } = call
            && self.sync.threads.hooked_main(participant)?
        {
            return Err(Error::UnsupportedProfile);
        }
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

    /// Records the teardown hook `kind`. Only one non-null registration of
    /// admitted guest code per kind is supported: a null
    /// hook and any second registration (replacement, clearing or the same
    /// value) are `UnsupportedProfile`, because those rules are unproven.
    ///
    /// Registration arms threads ([`Threads::arm`](super::threads::Threads::arm)):
    /// the thread hook arms every live thread still in the roster, so the
    /// hook runs on its later end; a module cleanup hook, never called here,
    /// arms only the main thread. Either way the main thread's return is
    /// then refused before any process callback runs. O(P log T) for P
    /// participant slots.
    fn set_teardown_hook<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        machine: &Machine,
        kind: TeardownHook,
        hook: GuestVa,
    ) -> Result<(), Error> {
        if !kind.arms_workers()
            && self
                .process_exit
                .as_ref()
                .is_some_and(ProcessExit::main_return_started)
        {
            return Err(Error::UnsupportedProfile);
        }
        let threads = &mut self.sync.threads;
        threads.caller(participant)?;
        if hook.0 == 0 || threads.hooks[kind as usize].is_some() {
            return Err(Error::UnsupportedProfile);
        }
        machine.check_entry(hook)?;
        threads.arm(kind, |slot| coordinator.call_at_exit(sealed, slot))?;
        coordinator.respond(sealed, participant, STATUS.reply(0))?;
        threads.hooks[kind as usize] = Some(hook);
        Ok(())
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

    /// Only the dedicated Machine session names the root entry's argument
    /// block, once, before the root runs.
    pub(super) fn bind_arguments(&mut self, block: Option<GuestVa>) {
        self.arguments = block;
    }

    /// The start of the process parameter envelope the getter answers, for
    /// inspection. O(1).
    pub fn process_parameters(&self) -> Option<GuestVa> {
        self.process_parameters
            .as_ref()
            .map(|(_, _, range)| range.start())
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
    /// an unbound import or a diagnostic trap (`MissingImport`), an error
    /// of a service that [refuses errors](Service::refuses_errors)
    /// (`UnsupportedProfile`), a copy failure, contention or a kernel
    /// failure. O(1) dispatch, then the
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
        if service.is_memory() {
            let vm = self.vm.as_mut().ok_or(Error::UnsupportedProfile)?;
            let rax = vm_calls::serve(vm, coordinator, sealed, service, &request)?;
            return coordinator.respond(sealed, participant, signature.ret.reply(rax));
        }
        if service.queued() {
            let errno = GuestVa(self.sync.threads.errno(participant)?);
            let call = super::queued::Call {
                participant,
                service,
                request: &request,
                errno,
            };
            return self
                .queued
                .serve(&mut self.files, coordinator, sealed, call);
        }
        // A bridged file service runs its authored provider and answers
        // errors in its own convention; a POSIX caller's errno word outlives
        // a blocked call. The kernel sleep and queue calls answer in the POSIX
        // convention too.
        let (service, convention) = match service.file_bridge() {
            Some((file, Bridge::Posix)) => (
                file,
                Convention::Posix(GuestVa(self.sync.threads.errno(participant)?)),
            ),
            Some((file, Bridge::Status)) => (file, Convention::Status),
            None if service.posix() => (
                service,
                Convention::Posix(GuestVa(self.sync.threads.errno(participant)?)),
            ),
            None if service.posix_pthread() => (service, Convention::Positive),
            None if service.kernel_status() => (service, Convention::Status),
            None => (service, Convention::Negated),
        };
        let answer = match service {
            service if service.is_semaphore() => {
                match super::semaphore::serve(
                    &mut self.sync,
                    service,
                    coordinator,
                    sealed,
                    participant,
                    &request,
                )? {
                    Step::Blocked => return Ok(()),
                    Step::Answer(answer) => answer,
                }
            }
            // Owed state events run as guest callbacks on this thread; the
            // check answers 0 after the last (`Network::check`).
            Service::NetCallbackCheck | Service::NpCallbackCheck => {
                let next = self
                    .network
                    .check(participant, service, self.local.first_user())?;
                coordinator.respond(sealed, participant, next.reply)?;
                self.network.commit(next);
                return Ok(());
            }
            // Refused without entering guest access: no argument is read.
            Service::ImageLoadStart => {
                return Err(Error::ModuleLifecycle(self.modules.image(Image::LoadStart)));
            }
            Service::ImageStopUnload => {
                return Err(Error::ModuleLifecycle(
                    self.modules.image(Image::StopUnload),
                ));
            }
            // Itanium C++ ABI: it never returns. No argument is read.
            Service::PureVirtualCall => return Err(Error::PureVirtualCall),
            Service::KernelThreadAttrGetAffinity => {
                let topology = coordinator.cpu_topology();
                coordinator.service(sealed, |access| {
                    self.pthreads.thread_attribute_affinity(
                        access,
                        request.args[0],
                        request.args[1],
                        topology,
                    )
                })?
            }
            Service::KernelThreadAttrGet => {
                // Pool identity is checked before taking canonical service access:
                // thread admission takes the pool lock before canonical memory.
                match self.sync.threads.snapshot(request.args[0])? {
                    Err(errno) => Err(errno),
                    Ok(snapshot) => coordinator.service(sealed, |access| {
                        self.pthreads
                            .thread_attribute_get(access, request.args[1], snapshot)
                    })?,
                }
            }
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
            Service::PosixMutexLock | Service::KernelMutexLock | Service::KernelMutexTrylock => {
                let raw = coordinator.service(sealed, |access| {
                    self.pthreads
                        .mutex_handle(access, &mut self.sync, request.args[0])
                })?;
                match raw {
                    Err(errno) => Err(errno),
                    Ok(raw) => {
                        let timeout =
                            matches!(service, Service::KernelMutexLock | Service::PosixMutexLock)
                                .then_some(sync::INFINITE);
                        match self.sync.wait(
                            participant,
                            Kind::Mutex,
                            raw,
                            timeout,
                            service as u64,
                            || coordinator.block(sealed, participant),
                        )? {
                            Step::Blocked => return Ok(()),
                            Step::Answer(answer) => answer,
                        }
                    }
                }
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
                        let owner = Owner::Call { token, convention };
                        return self.reads.start(&mut self.files, call, owner);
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
                        return self.reads.start_seek(
                            &mut self.files,
                            file,
                            offset,
                            whence,
                            token,
                            convention,
                        );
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
            Service::SleepMicros => {
                // A 32-bit integer argument cannot fault.
                let args = coordinator
                    .service(sealed, |access| decode(access, &signature, &request))?
                    .map_err(|_| Error::Host)?;
                let micros = int(&args, 0)? as u32;
                let cookie = service as u64;
                match self.sync.sleep(participant, micros, cookie, || {
                    coordinator.block(sealed, participant)
                })? {
                    Step::Blocked => return Ok(()),
                    Step::Answer(answer) => answer,
                }
            }
            Service::EventQueueWait => {
                match coordinator.service(sealed, |access| decode(access, &signature, &request))? {
                    Err(fault) => Err(Errno::of_fault(fault, false)),
                    Ok(args) => {
                        let (raw, events, max) = (int(&args, 0)?, int(&args, 1)?, int(&args, 2)?);
                        // Only a non-null events array and a positive count
                        // are proven; any other shape stops the session.
                        if events == 0 || max < 1 {
                            return Err(Error::UnsupportedProfile);
                        }
                        let Some(Value::Pointer(Some(count))) = args.value(3) else {
                            return Err(Error::Host);
                        };
                        let timeout = match args.input(4) {
                            None => sync::INFINITE,
                            Some(word) => {
                                let word = word.try_into().map_err(|_| Error::Host)?;
                                u64::from(u32::from_le_bytes(word)) * 1_000
                            }
                        };
                        let cookie = equeue::cookie(service, count)?;
                        let step = self.sync.wait(
                            participant,
                            Kind::Queue,
                            raw as u64,
                            Some(timeout),
                            cookie,
                            || coordinator.block(sealed, participant),
                        )?;
                        match step {
                            Step::Blocked => return Ok(()),
                            Step::Answer(answer) => coordinator.service(sealed, |access| {
                                equeue::delivered(access, count, answer)
                            })?,
                        }
                    }
                }
            }
            Service::DisplayAddFlipEvent => {
                // Three integer arguments cannot fault.
                let args = coordinator
                    .service(sealed, |access| decode(access, &signature, &request))?
                    .map_err(|_| Error::Host)?;
                let (raw, display) = (int(&args, 0)? as u64, int(&args, 1)? as u32);
                // No event record is written, so user data could never come
                // back: only the proven 0 is accepted.
                if int(&args, 2)? != 0 {
                    return Err(Error::UnsupportedProfile);
                }
                // Without a provider it stops the session before any guest
                // error, as every display service does.
                let open = self.display_open(display)?;
                match self.sync.queue_handle(raw) {
                    Err(errno) => Err(errno),
                    Ok(_) if !open => Err(Errno::EBADF),
                    Ok(queue) if self.flips.add(queue, display) => Ok(0),
                    // A second source on one queue is not proven.
                    Ok(_) => return Err(Error::UnsupportedProfile),
                }
            }
            service if service.is_gpu() => {
                #[cfg(feature = "gpu")]
                let before = if service == Service::GpuSubmitDraw {
                    Some(
                        self.gpu
                            .as_deref_mut()
                            .ok_or(Error::UnsupportedProfile)?
                            .flip_counts()?,
                    )
                } else {
                    None
                };
                let result = self.gpu(coordinator, sealed, service, &request);
                // Built flips use the same event source as direct flips.
                // No guest runs in this sealed epoch; signal once per flip
                // so multiple queued waiters are woken, not just the first.
                #[cfg(feature = "gpu")]
                if let Some(before) = before {
                    let after = self.gpu.as_deref_mut().ok_or(Error::Host)?.flip_counts()?;
                    for (i, (before, after)) in before.into_iter().zip(after).enumerate() {
                        let flips = after.checked_sub(before).ok_or(Error::Host)?;
                        if flips != 0 {
                            self.flips
                                .flipped_many(i as u32 + 1, flips, &mut self.sync.waits)?;
                        }
                    }
                }
                // Accepted prefix flips remain observable even if a later
                // command refused; only then propagate the terminal error.
                let answer = result?;
                // The display handle, as the provider decoded it.
                let display = request.args[0] as u32;
                match service {
                    Service::DisplaySubmitFlip if answer.is_ok() => {
                        self.flips.flipped(display, &mut self.sync.waits)?;
                    }
                    Service::DisplayClose if answer.is_ok() => {
                        self.flips.remove_display(display, &mut self.sync.waits)?;
                    }
                    _ => {}
                }
                answer
            }
            service if service.is_command() => coordinator.service(sealed, |access| {
                super::commands::serve(access, service, &signature, &request)
            })?,
            _ => coordinator.service(sealed, |access| {
                self.call(access, service, &signature, &request, participant)
            })?,
        };
        if answer.is_err() && service.refuses_errors() {
            return Err(Error::UnsupportedProfile);
        }
        let rax = errno::answer(coordinator, sealed, convention, answer)?;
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
            // This profile has no sanitizer runtime and no installed replacement
            // allocator. A null table leaves the guest's own allocator selected.
            Service::SanitizerNewReplacements | Service::SanitizerMallocReplacements => Ok(Ok(0)),
            Service::HardwareEnhancedAvailable => Ok(Ok(0)),
            Service::KernelThreadAttrGetStack => self.pthreads.thread_attribute_stack(access, int(&args,0)? as u64, int(&args,1)? as u64, int(&args,2)? as u64),
            Service::KernelThreadAttrInit | Service::KernelThreadAttrDestroy => self.pthreads.thread_attribute(access, int(&args, 0)? as u64, service == Service::KernelThreadAttrInit),
            Service::KernelRwlockInit => self.pthreads.rwlock_init(access, int(&args, 0)? as u64, int(&args, 1)? as u64),
            Service::KernelRwlockDestroy => self.pthreads.rwlock_destroy(access, int(&args, 0)? as u64),
            Service::PosixCondBroadcast => self.pthreads.cond_broadcast(access, int(&args, 0)? as u64),
            Service::HeapTraceInfo => {
                let (memory, mapping) = self.heap_trace.as_ref().ok_or(Error::UnsupportedProfile)?;
                access.check_memory(memory)?;
                memory.protection(*mapping).map_err(crate::startup::mapping_error)?;
                let base = mapping.range().start();
                access.check(base, 8 + 64 * 8, true)?;
                let out = (int(&args, 0)? as u64).checked_add(12).ok_or(Error::Range)?;
                let mut record = [0; 20];
                record[4..12].copy_from_slice(&base.0.to_le_bytes());
                record[12..20].copy_from_slice(&(base.0 + 8).to_le_bytes());
                access.check(GuestVa(out), record.len(), true)?;
                access.write(GuestVa(out), &record)?;
                Ok(Ok(0))
            },
            Service::ApplicationHeapSet => {
                let table = int(&args, 0)? as u64;
                if table != 0 {
                    access.check(GuestVa(table), 10 * 8, false)?;
                }
                self.application_heap = (table != 0).then_some(GuestVa(table));
                Ok(Ok(0))
            },
            Service::ProcessParameters => {
                let (memory, mapping, range) = self.process_parameters.as_ref().ok_or(Error::UnsupportedProfile)?;
                access.check_memory(memory)?;
                memory.protection(*mapping).map_err(crate::startup::mapping_error)?;
                access.check(range.start(), range.len() as usize, false)?;
                Ok(Ok(range.start().0))
            }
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
            Service::KernelMutexAttrInit | Service::KernelMutexAttrDestroy | Service::KernelMutexAttrSetType | Service::KernelMutexAttrGetType => self.pthreads.attribute(access, service, int(&args, 0)? as u64, if matches!(service, Service::KernelMutexAttrSetType | Service::KernelMutexAttrGetType) { int(&args, 1)? as u64 } else { 0 }),
            Service::KernelMutexInit => self.pthreads.mutex_init(access, &mut self.sync, int(&args, 0)? as u64, int(&args, 1)? as u64),
            Service::KernelMutexDestroy => self.pthreads.mutex_destroy(access, &mut self.sync, int(&args, 0)? as u64),
            Service::KernelMutexUnlock | Service::PosixMutexUnlock => self.pthreads.mutex_unlock(access, &mut self.sync, participant, int(&args, 0)? as u64),
            Service::MutexCreate => {
                let created = self.sync.mutex()?;
                self.created(access, &args, created)
            }
            Service::EventSignal => self.sync.signal(int(&args, 0)? as u64),
            Service::EventClose => self.sync.close(int(&args, 0)? as u64, Kind::Event),
            Service::MutexClose => self.sync.close(int(&args, 0)? as u64, Kind::Mutex),
            Service::EventQueueCreate => {
                let created = self.sync.queue()?;
                self.created(access, &args, created)
            }
            Service::EventQueueDelete => {
                let raw = int(&args, 0)? as u64;
                let deleted = self.sync.close(raw, Kind::Queue)?;
                if let (Ok(_), Some(queue)) = (deleted, Handle::from_raw(raw)) {
                    self.flips.remove_queue(queue);
                }
                Ok(deleted)
            }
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
            Service::ProcessArgc => {
                let block = self.arguments.ok_or(Error::UnsupportedProfile)?;
                let mut count = [0; 4];
                access.read(block, &mut count)?;
                Ok(Ok(u64::from(u32::from_le_bytes(count))))
            }
            Service::ProcessArgv => {
                let block = self.arguments.ok_or(Error::UnsupportedProfile)?;
                Ok(Ok(block.0 + 8))
            }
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
            | Service::PosixMutexLock
            | Service::KernelMutexLock
            | Service::KernelMutexTrylock
            | Service::FileRead
            | Service::FileSeek
            | Service::FilePread
            | Service::ThreadCreate
            | Service::ThreadExit
            | Service::ThreadJoin
            | Service::KeySetValue
            | Service::StaticTlsGetAddr
            // `serve` runs these as their authored file services.
            | Service::PosixOpen
            | Service::PosixClose
            | Service::PosixRead
            | Service::PosixPread
            | Service::PosixLseek
            | Service::KernelOpen
            | Service::KernelClose
            | Service::KernelRead
            | Service::KernelPread
            | Service::KernelLseek
            // `serve` hands these to `queued`.
            | Service::QueuedResolve
            | Service::QueuedResolveEach
            | Service::QueuedStat
            | Service::QueuedSubmit
            | Service::QueuedSubmitResult
            | Service::QueuedWait
            | Service::CommandsCreate
            | Service::CommandsDestroy
            | Service::CommandsReset
            | Service::CommandsSetBuffer
            | Service::CommandsWriteLabel
            | Service::ReadCommandsCreate
            | Service::ReadCommandsDestroy
            | Service::ReadCommandsFile
            // `serve` runs these over the GPU provider.
            | Service::DisplayOpen
            | Service::DisplayClose
            | Service::DisplayOutputStatus
            | Service::DisplaySetBufferAttribute
            | Service::DisplayRegisterBuffers
            | Service::DisplayUnregisterBuffers
            | Service::DisplaySubmitFlip
            | Service::DisplayFlipStatus
            | Service::GpuSubmitDraw
            | Service::GpuSubmitCompute
            // `serve` runs these over the wait table.
            | Service::SleepMicros
            | Service::EventQueueWait
            | Service::DisplayAddFlipEvent
            // `serve` runs these through `super::commands`.
            | Service::GpuCommandFlip
            | Service::GpuCommandWaitSafe
            | Service::GpuCommandEvent
            | Service::GpuCommandNop
            | Service::GpuCommandStall
            | Service::GpuCommandSetNop
            | Service::GpuCommandComputeEvent
            | Service::GpuCommandComputeAcquire => Err(Error::Host),
            // A debug registration has no effect and reads no argument; the
            // title checks none of its answers (docs/GPU_PROVIDERS.md).
            Service::GpuDebugRegister => Ok(Ok(0)),
            Service::CxaExitRegister | Service::CxaExitFinalize | Service::ThreadExitHookSet | Service::ModuleCleanupQueryHookSet | Service::ModuleCleanupNoticeHookSet => {
                Err(Error::UnsupportedProfile)
            }
            // A 32-bit integer argument cannot fault.
            Service::SystemModuleLoad => self
                .modules
                .load(int(&args, 0)? as u32)
                .map(|()| Ok(0))
                .map_err(Error::ModuleLifecycle),
            Service::SystemModuleUnload => self
                .modules
                .unload(int(&args, 0)? as u32)
                .map(|()| Ok(0))
                .map_err(Error::ModuleLifecycle),
            // Refused in `serve` before decoding.
            Service::ImageLoadStart | Service::ImageStopUnload => Err(Error::Host),
            // Only a null parameter record is proven; any other is refused.
            Service::UserInitialize => match int(&args, 0)? {
                0 => Ok(self.local.user_init()),
                _ => Err(Error::UnsupportedProfile),
            },
            Service::SplashHide => Ok(Ok(0)),
            Service::UserInitial => match self.local.initial_user() {
                Ok(user) => deliver(access, &args, &user.to_le_bytes()),
                Err(errno) => Ok(Err(errno)),
            },
            Service::UserList => match self.local.user_list() {
                Ok(record) => deliver(access, &args, &record),
                Err(errno) => Ok(Err(errno)),
            },
            Service::InputInitialize => Ok(self.local.input_init()),
            // Only type 0, index 0 and a null parameter record are proven.
            Service::InputOpen => match (int(&args, 1)?, int(&args, 2)?, int(&args, 3)?) {
                (0, 0, 0) => Ok(self.local.open(int(&args, 0)? as u32)),
                _ => Err(Error::UnsupportedProfile),
            },
            // A negative 32-bit handle widens past every handle: EBADF.
            Service::InputClose => Ok(self.local.close(int(&args, 0)? as u64)),
            // The out pointer is a plain U64: it is never read or written.
            Service::InputInformation => Ok(Err(Errno::EOPNOTSUPP)),
            Service::InputRead => {
                match self.local.read(int(&args, 0)? as u64)? {
                    // Decode checked the record in this same service
                    // access; a recheck fault now would lose a consumed
                    // sample, so it ends the session instead.
                    Ok(record) => match deliver(access, &args, &record)? {
                        Ok(rax) => Ok(Ok(rax)),
                        Err(_) => Err(Error::Host),
                    },
                    Err(errno) => Ok(Err(errno)),
                }
            }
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
            // Served by `vm_calls::serve` before this point.
            Service::DirectAllocate
            | Service::DirectAllocateMain
            | Service::DirectRelease
            | Service::DirectSize
            | Service::VirtualReserve
            | Service::DirectMap
            | Service::DirectMapTyped
            | Service::FlexibleMap
            | Service::FlexibleMapNamed
            | Service::MemoryUnmap
            | Service::MemoryProtect
            | Service::MemoryTypeProtect
            | Service::VirtualQuery => Err(Error::Host),
            Service::NetStateGet
            | Service::NetInfoGet
            | Service::NetCallbackRegister
            | Service::NetCallbackUnregister
            | Service::NpStateGet
            | Service::NpOnlineIdGet
            | Service::NpAccountIdGet
            | Service::NpRequestCreate
            | Service::NpRequestDelete
            | Service::NpRequestPoll
            | Service::NpRequestAbort
            | Service::NpReachabilityCheck
            | Service::NpAccountAgeGet
            | Service::NpAuthRequestCreate
            | Service::NpAuthCodeGet
            | Service::NpAuthIdTokenGet
            | Service::NpAuthRequestPoll
            | Service::NpAuthRequestAbort
            | Service::NpAuthRequestDelete
            | Service::NpStateCallbackRegister
            | Service::NpStateCallbackUnregister
            | Service::NpAccountCountryGet => {
                // A console result code, not a negated errno.
                let code = self.network.call(access, service, &args, &self.local)?;
                Ok(Ok(u64::from(code)))
            }
            Service::SaveDataInitialize
            | Service::SaveDataTerminate
            | Service::SaveDataMemorySetup
            | Service::SaveDataMemoryGet
            | Service::SaveDataMemorySet => {
                // A console result code, not a negated errno.
                let code = self.save_data.call(access, service, &args)?;
                Ok(Ok(u64::from(code)))
            }
            // A raw C value; only strtoul touches errno, and only on overflow.
            Service::MemCopy
            | Service::MemFill
            | Service::StrLength
            | Service::StrCompare
            | Service::StrCompareBounded
            | Service::StrCopyBounded
            | Service::StrAppendBounded
            | Service::StrFind
            | Service::StrToUnsignedLong => {
                // Only strtoul writes errno, so only it needs the word.
                let errno = match service {
                    Service::StrToUnsignedLong => Some(self.sync.threads.errno(participant)?),
                    _ => None,
                };
                Ok(Ok(support::crt(access, service, &args, errno)?))
            }
            Service::RandomBytes
            | Service::RtcCurrentTick
            | Service::RtcCurrentClock
            | Service::RtcDateToUnix
            | Service::RtcUnixToDate => {
                let code = support::console(
                    access,
                    service,
                    &args,
                    &self.sync.clock,
                    self.entropy.as_deref_mut(),
                )?;
                Ok(Ok(u64::from(code)))
            }
            // Answered before decoding in `serve`.
            Service::KernelThreadAttrGetAffinity | Service::KernelThreadAttrGet | Service::KernelSemaphoreCreate | Service::KernelSemaphoreWait | Service::KernelSemaphorePoll
            | Service::KernelSemaphoreSignal | Service::KernelSemaphoreDelete
            | Service::NetCallbackCheck | Service::NpCallbackCheck | Service::PureVirtualCall => {
                Err(Error::Host)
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
        let Objects { waits, threads, .. } = &mut self.sync;
        let waits = waits.complete_ready(coordinator, sealed, |access, completion| {
            // Only a join ends with `Joined`; its cookie is the value
            // destination (0 for none), revalidated here.
            if let Outcome::Joined(value) = completion.outcome {
                let rax = joined(access, completion.cookie, value)?.unwrap_or_else(Errno::ret);
                return Ok(Service::ThreadJoin.signature().ret.reply(rax));
            }
            // Other cookies name the service (`equeue::cookie`); a queue
            // wait's also holds its count destination.
            let service = equeue::service(completion.cookie).ok_or(Error::Host)?;
            let mut answer = if service.is_semaphore() && completion.outcome == Outcome::Deleted {
                Err(Errno::EACCES)
            } else {
                finished(completion.outcome)?
            };
            if service == Service::EventQueueWait {
                answer = equeue::delivered(access, equeue::count(completion.cookie), answer)?;
            }
            let rax = match answer {
                Ok(value) => value,
                // The waiting thread is alive: it is blocked here.
                Err(errno) if service.posix() => {
                    errno::posix(access, threads.errno_of(completion.thread)?, errno)?
                }
                Err(errno) if service.posix_pthread() => errno.0 as u64,
                Err(errno) if service.kernel_status() => {
                    errno.status().ok_or(Error::UnsupportedProfile)?
                }
                Err(errno) => errno.ret(),
            };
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
        let reads = self
            .reads
            .pump(&mut self.files, coordinator, sealed)
            .map(|n| done + n)
            .map_err(|(n, error)| (done + n, error))?;
        self.queued
            .pump(
                &mut self.files,
                &mut self.reads,
                coordinator,
                sealed,
                &self.owner,
            )
            .map(|n| reads + n)
            .map_err(|(n, error)| (reads + n, error))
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
/// recorded values (`audio_context`), or declined with a guest error
/// (a non-main port record or a non-system user: EOPNOTSUPP; a port call
/// on a handle never issued: EBADF); anything else, a guest fault
/// included, stops the session (`UnsupportedProfile`), and a device that
/// cannot open the port stops it as `UnsupportedHost`. Record sizes are
/// bounded, and opening a port adds O(log P) for P open ports.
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
    let handle_out = |access: &ServiceAccess<'_, P>, i| {
        let address = GuestVa(int(args, i)? as u64);
        require(address.0 != 0 && checked(access.check(address, 4, true))?.is_ok())?;
        Ok::<_, Error>(address)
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
            let out = handle_out(access, 1)?;
            access.write(out, &USER.to_le_bytes())?;
            ctx.step(Stage::Attributed, Stage::User)?;
            Ok(Ok(0))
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
            let out = handle_out(access, 2)?;
            let port = audio
                .ports()
                .open(context::format()?)
                .map_err(|_| Error::UnsupportedHost)?;
            // A failed device open leaves the output untouched. A failed
            // copy after opening drops the new stream before returning.
            if let Err(error) = access.write(out, &PORT.to_le_bytes()) {
                audio.close(port).map_err(|_| Error::Host)?;
                return Err(error);
            }
            audio.context.step(Stage::User, Stage::Port(port))?;
            Ok(Ok(0))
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
pub(super) fn deliver<P: MemoryPort>(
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
#[path = "dispatch_gpu_tests.rs"]
mod gpu_tests;
#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
