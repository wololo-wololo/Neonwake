//! The first concrete providers and their dispatcher (#67 slice 7).
//!
//! [`Service`] names the repository's own abstract service identities, each
//! with one typed [`Signature`]. A registry entry implements a service when
//! the catalog given to [`Dispatcher::new`] says so and the signatures are
//! identical. The dispatcher maps each preflight binding (its position is
//! the [`ImportId`]) to a service once, so a call costs one O(1) index
//! before the provider's own work.
use super::audio_out::{self, Audio, Format, MAX_DEPTH, Sample, Sink};
use super::clock;
use super::errno::{self, Errno};
use super::files::{Files, PATH_MAX, Plan, STAT_LEN, SeekPlan};
use super::input::{Local, Profile, STATE_LEN, USER_LIST_LEN};
use super::marshal::checked;
use super::modules::{Image, SystemModules};
use super::network::Network;
use super::process_exit::ProcessExit;
use super::reads::{ReadPath, Reads};
use super::save_data::SaveMemory;
use super::save_store::SaveStore;
use super::support::{self, Entropy};
use super::sync::{Objects, Step, finished};
use super::threads::{ATTR_LEN, CREATE_DETACHED, CREATE_JOINABLE, Pending, Spawn, Started};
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
    /// under the POSIX error convention (see [`Self::posix_file`]).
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
    /// `() -> 0` (#136). Errors: [`Local::user_init`].
    UserInitialize,
    /// `(user id out, 4 bytes) -> 0`. Errors: [`Local::initial_user`].
    UserInitial,
    /// `(user list out, USER_LIST_LEN bytes) -> user count`. Errors:
    /// [`Local::user_list`].
    UserList,
    /// `() -> 0`. Errors: [`Local::input_init`].
    InputInitialize,
    /// `(user id) -> device handle`. Errors: [`Local::open`].
    InputOpen,
    /// `(handle) -> 0`. Errors: [`Local::close`].
    InputClose,
    /// `(handle, state out, STATE_LEN bytes) -> 0`. Errors: [`Local::read`].
    InputRead,
    /// `(channels, sample (0 S16, 1 F32), granule frames, rate) -> port
    /// handle`, over the installed audio sink (docs/AUDIO_OUTPUT.md).
    AudioOutOpen,
    /// `(handle, granule address or 0 to drain) -> 0`, blocking while the
    /// port holds its depth of unplayed granules (or until drained).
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
    // Offline network family (#138, `network.rs`): console result codes.
    /// `(state out) -> 0`, writing the disconnected state.
    NetStateGet,
    /// `(code, info out) -> not connected`; writes nothing.
    NetInfoGet,
    /// `(function, argument, id out) -> 0`, a connection-state callback slot.
    NetCallbackRegister,
    /// `(id) -> 0`.
    NetCallbackUnregister,
    /// `() -> 0`; no state change is ever owed offline.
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
/// A fixed-length output record that must not be null.
const fn out(len: u32) -> Arg {
    Arg::Out {
        len: Len::Fixed(len),
        null: Null::Rejected,
    }
}
const USER_OUT: Arg = out(4);
const USER_LIST_OUT: Arg = out(USER_LIST_LEN as u32);
const STATE_OUT: Arg = out(STATE_LEN as u32);
const fn signature(args: &'static [Arg], ret: Ret) -> Signature {
    Signature { args, ret }
}

impl Service {
    pub const ALL: [Self; 63] = [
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
    ];
    /// The offline network family (#138), kept apart from [`Self::ALL`] so
    /// tables indexed by core services stay unchanged.
    pub const NETWORK: [Self; 20] = [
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

    /// The authored file service a POSIX-convention file service runs, or
    /// `None`. Both share one provider: descriptors, cursors, read-only
    /// capabilities and canonical copy-out are the same. Only the error
    /// answer differs: `-1` in the declared result width, with the code in
    /// the calling thread's errno word (FreeBSD libc `__error()`), instead
    /// of the negated code. Success never touches errno. O(1).
    pub fn posix_file(self) -> Option<Self> {
        Some(match self {
            Self::PosixOpen => Self::FileOpen,
            Self::PosixClose => Self::FileClose,
            Self::PosixRead => Self::FileRead,
            Self::PosixPread => Self::FilePread,
            Self::PosixLseek => Self::FileSeek,
            _ => return None,
        })
    }

    /// The stable repository name a provider manifest selects this service by.
    /// It is the variant name, never a console identity. O(1).
    pub fn name(self) -> &'static str {
        match self {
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

    /// Whether argument `i` is a path, so that an unterminated string is
    /// ENAMETOOLONG rather than EINVAL.
    fn path_arg(self, i: usize) -> bool {
        matches!(self, Self::FileOpen | Self::PathStat) && i == 0
    }

    /// The declared System V signature. O(1).
    pub fn signature(self) -> Signature {
        match self {
            Self::FileOpen => signature(&[PATH, U32], STATUS),
            // C `int` flags; a mode in the variadic third register is never
            // consumed, since creation is EROFS on the read-only mounts.
            Self::PosixOpen => signature(&[PATH, I32], STATUS),
            Self::FileClose | Self::PosixClose => signature(&[I32], STATUS),
            Self::FileRead | Self::PosixRead => signature(&[I32, DESTINATION, U64], SIZE),
            Self::FilePread | Self::PosixPread => signature(&[I32, DESTINATION, U64, I64], SIZE),
            Self::FileSeek | Self::PosixLseek => signature(&[I32, I64, I32], SIZE),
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
            Self::ThreadExitHookSet => signature(&[U64], STATUS),
            Self::SystemModuleLoad | Self::SystemModuleUnload => signature(&[U32], STATUS),
            // Path or handle, argument count, argument vector, flags, options
            // and result pointer, as raw words: they are never decoded.
            Self::ImageLoadStart => signature(&[U64, U64, U64, U32, U64, U64], STATUS),
            Self::ImageStopUnload => signature(&[I32, U64, U64, U32, U64, U64], STATUS),
            Self::UserInitialize | Self::InputInitialize => signature(&[], STATUS),
            Self::UserInitial => signature(&[USER_OUT], STATUS),
            Self::UserList => signature(&[USER_LIST_OUT], STATUS),
            Self::InputOpen => signature(&[U32], SIZE),
            Self::InputClose => signature(&[U64], STATUS),
            Self::InputRead => signature(&[U64, STATE_OUT], STATUS),
            Self::AudioOutOpen => signature(&[U32, U32, U32, U32], SIZE),
            // The granule length comes from the port's format, so the
            // address is decoded as a number and checked when copied.
            Self::AudioOutOutput => signature(&[U64, U64], STATUS),
            Self::AudioOutClose => signature(&[U64], STATUS),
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
            | Self::NpAuthRequestPoll => signature(&[I32, U64], STATUS),
            Self::NetCallbackRegister => signature(&[U64, U64, U64], STATUS),
            Self::NetCallbackUnregister
            | Self::NpRequestDelete
            | Self::NpRequestAbort
            | Self::NpAuthRequestAbort
            | Self::NpAuthRequestDelete => signature(&[I32], STATUS),
            Self::NetCallbackCheck => signature(&[], STATUS),
            Self::NpReachabilityCheck => signature(&[I32, I32], STATUS),
            Self::NpAccountAgeGet => signature(&[I32, I32, U64], STATUS),
            Self::NpAuthCodeGet => signature(&[I32, U64, U64, U64], STATUS),
            Self::NpAuthIdTokenGet => signature(&[I32, U64, U64], STATUS),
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
    sync: Objects,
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

impl Dispatcher {
    pub(crate) fn check_start<P: MemoryPort>(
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
            sync: Objects::new(clock, limits),
            process_exit,
            modules: SystemModules::unissued(),
            local: Local::new(Profile::default(), None),
            audio: None,
            vm: None,
            network: Network::new(),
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
    /// there is no user (ENOENT) and no input source (ENODEV). Call it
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
    /// The memory services' state, for inspection.
    pub fn memory_services(&self) -> Option<&Vm> {
        self.vm.as_ref()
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
                    if self.sync.threads.hook.is_some() {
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
        match call {
            Call::Import(request)
                if self.service(request.import) == Some(Service::ThreadExitHookSet) =>
            {
                let machine = machine.ok_or(Error::UnsupportedProfile)?;
                machine.check_session(coordinator)?;
                return self.set_thread_hook(
                    coordinator,
                    sealed,
                    participant,
                    machine,
                    GuestVa(request.args[0]),
                );
            }
            // Whether process exit runs the hook for the main thread is
            // unproven: refuse before any process callback runs.
            Call::Exiting { .. } if self.sync.threads.hooked_main(participant)? => {
                return Err(Error::UnsupportedProfile);
            }
            _ => {}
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

    /// Records the thread teardown hook. Only one non-null registration of
    /// admitted guest code is supported: a null hook and any second
    /// registration (replacement, clearing or the same value) are
    /// `UnsupportedProfile`, because those rules are unproven. Every live
    /// thread still in the roster gets an exit call, so the hook runs on
    /// its later end (and the main thread's return is refused before any
    /// process callback runs); a thread whose end is already on its way
    /// ended before the hook existed. O(P log T) for P participant slots.
    fn set_thread_hook<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        machine: &Machine,
        hook: GuestVa,
    ) -> Result<(), Error> {
        let threads = &mut self.sync.threads;
        threads.caller(participant)?;
        if hook.0 == 0 || threads.hook.is_some() {
            return Err(Error::UnsupportedProfile);
        }
        machine.check_entry(hook)?;
        threads.arm(|slot| coordinator.call_at_exit(sealed, slot))?;
        let reply = Service::ThreadExitHookSet.signature().ret.reply(0);
        coordinator.respond(sealed, participant, reply)?;
        threads.hook = Some(hook);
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
        if service.is_memory() {
            let vm = self.vm.as_mut().ok_or(Error::UnsupportedProfile)?;
            let rax = vm_calls::serve(vm, coordinator, sealed, service, &request)?;
            return coordinator.respond(sealed, participant, signature.ret.reply(rax));
        }
        // A POSIX file service runs its authored provider and answers errors
        // through the caller's errno word, which outlives a blocked call.
        let (service, posix) = match service.posix_file() {
            Some(file) => (file, Some(GuestVa(self.sync.threads.errno(participant)?))),
            None => (service, None),
        };
        let answer = match service {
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
                    let (handle, at) = (int(&args, 0)? as u64, int(&args, 1)? as u64);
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
                        match ports
                            .output(handle, granule, || coordinator.block(sealed, participant))?
                        {
                            Ok(audio_out::Step::Blocked) => return Ok(()),
                            Ok(audio_out::Step::Done) => Ok(0),
                            Err(errno) => Err(errno),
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
                        return self.reads.start(&mut self.files, call, token, posix);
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
                            posix,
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
            _ => coordinator.service(sealed, |access| {
                self.call(access, service, &signature, &request, participant)
            })?,
        };
        let rax = errno::answer(coordinator, sealed, posix, answer)?;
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
            | Service::StaticTlsGetAddr
            // `serve` runs these as their authored file services.
            | Service::PosixOpen
            | Service::PosixClose
            | Service::PosixRead
            | Service::PosixPread
            | Service::PosixLseek => Err(Error::Host),
            Service::CxaExitRegister | Service::CxaExitFinalize | Service::ThreadExitHookSet => {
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
            Service::UserInitialize => Ok(self.local.user_init()),
            Service::UserInitial => match self.local.initial_user() {
                Ok(user) => deliver(access, &args, &user.to_le_bytes()),
                Err(errno) => Ok(Err(errno)),
            },
            Service::UserList => match self.local.user_list() {
                Ok((record, count)) => Ok(deliver(access, &args, &record)?.map(|_| count)),
                Err(errno) => Ok(Err(errno)),
            },
            Service::InputInitialize => Ok(self.local.input_init()),
            Service::InputOpen => Ok(self.local.open(int(&args, 0)? as u32)),
            Service::InputClose => Ok(self.local.close(int(&args, 0)? as u64)),
            Service::InputRead => {
                let clock = &self.sync.clock;
                let now = || {
                    clock
                        .read(nw_kernel::clock::Domain::Monotonic)
                        .map_err(|_| Error::Host)
                };
                match self.local.read(int(&args, 0)? as u64, now)? {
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
                let sample = match int(&args, 1)? {
                    0 => Sample::S16,
                    1 => Sample::F32,
                    _ => return Ok(Err(Errno::EINVAL)),
                };
                let [channels, granule, rate] = [0, 2, 3].map(|i| int(&args, i).map(|v| v as u32));
                Ok(Format::new(channels?, sample, granule?, rate?)
                    .and_then(|format| audio.ports().open(format)))
            }
            Service::AudioOutClose => {
                let audio = self.audio.as_mut().ok_or(Error::UnsupportedProfile)?;
                Ok(audio.close(int(&args, 0)? as u64))
            }
            Service::AudioOutOutput
            // Served by `vm_calls::serve` before this point.
            | Service::DirectAllocate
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
            | Service::NetCallbackCheck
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
            | Service::NpAuthRequestDelete => {
                // A console result code, not a negated errno.
                let code = self.network.call(access, service, &args)?;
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
            Service::PureVirtualCall => Err(Error::Host),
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
