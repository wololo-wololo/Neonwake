//! The one guest error code table of the startup providers (#67 slice 7).
//!
//! Source: FreeBSD `sys/sys/errno.h` (the guest's error numbering). Only the
//! codes a provider returns are listed. A provider answers a guest error as
//! the negated code in RAX (see [`Errno::ret`]); success is a non-negative
//! value. A bridge onto a provider answers in its own convention instead
//! (see [`answer`]). No host error is ever mapped here: host failures end
//! the session with `Coordinator::abort`.
use super::{ArgError, Fault};
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, Sealed, ServiceAccess};
use nw_memory::GuestVa;

/// How a bridge onto an authored service answers an error (see
/// `Service::file_bridge`); the authored services themselves answer the
/// negated code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bridge {
    /// FreeBSD libc: `-1`, with the code in the caller's errno word.
    Posix,
    /// Kernel API: the code's SCE status ([`Errno::status`]), no errno write.
    Status,
}

/// The error convention of one call, resolved when it arrives and kept with
/// it while it is blocked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Convention {
    /// POSIX pthread calls return the error itself without writing errno.
    Positive,
    /// The negated code ([`Errno::ret`]).
    Negated,
    /// `-1`, with the code written to this errno word ([`Bridge::Posix`]).
    Posix(GuestVa),
    /// The code's SCE status ([`Bridge::Status`]).
    Status,
}

/// The RAX value of a finished call: its value, or its error under
/// `convention`. Success never touches an errno word. A failed errno write is
/// a host failure, and an error with no confirmed SCE status refuses the
/// call (`UnsupportedProfile`) rather than invent one.
pub(super) fn answer<P: MemoryPort>(
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    convention: Convention,
    result: Result<u64, Errno>,
) -> Result<u64, Error> {
    let errno = match result {
        Ok(value) => return Ok(value),
        Err(errno) => errno,
    };
    match convention {
        Convention::Positive => Ok(errno.0 as u64),
        Convention::Negated => Ok(errno.ret()),
        Convention::Posix(at) => coordinator.service(sealed, |access| posix(access, at, errno)),
        Convention::Status => errno.status().ok_or(Error::UnsupportedProfile),
    }
}

/// Writes `errno` to the errno word at `at` and returns the POSIX failure
/// RAX, also for a blocked call answered in a later epoch. A failed write is
/// a host failure.
pub(super) fn posix<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: GuestVa,
    errno: Errno,
) -> Result<u64, Error> {
    access.write(at, &errno.0.to_le_bytes())?;
    Ok(u64::MAX) // -1, re-extended from the declared result width.
}

/// The SCE kernel error facility: a status is this base ORed with a FreeBSD
/// code, as a negative 32-bit `int`.
const SCE_KERNEL_ERROR: u32 = 0x8002_0000;
/// The last code whose SCE status is confirmed: up to ECAPMODE (94) the
/// FreeBSD numbering and the public SCE kernel error table name the same
/// error. From 95 they diverge (FreeBSD ENOTRECOVERABLE, SCE ENOBLK). A
/// file provider code above this would refuse kernel file calls: confirm its
/// status first, and add it to the file codes in the status test.
const LAST_STATUS: i32 = 94;

/// A guest-visible error number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub i32);

impl Errno {
    /// Operation not permitted: unlocking a mutex the caller does not own.
    pub const EPERM: Self = Self(1);
    /// No such file or directory.
    pub const ENOENT: Self = Self(2);
    /// No such process: a thread handle that names no live or joinable
    /// thread.
    pub const ESRCH: Self = Self(3);
    /// Input/output error: an audio output device failed or was lost.
    pub const EIO: Self = Self(5);
    /// Device not configured: a user or input call before its service was
    /// initialized.
    pub const ENXIO: Self = Self(6);
    /// Bad file descriptor: unknown, closed or negative.
    pub const EBADF: Self = Self(9);
    /// Resource deadlock avoided: relocking an owned error-checking mutex,
    /// or a thread joining itself.
    pub const EDEADLK: Self = Self(11);
    /// Cannot allocate memory: a thread's key value table.
    pub const ENOMEM: Self = Self(12);
    /// Permission denied: `O_EXEC` on a file without execute permission.
    pub const EACCES: Self = Self(13);
    /// Bad address: a null, unmapped, unwritable or wrapping guest pointer.
    pub const EFAULT: Self = Self(14);
    /// Device busy: closing an owned mutex, or a failed trylock.
    pub const EBUSY: Self = Self(16);
    /// File exists: `O_CREAT | O_EXCL` on an existing file.
    pub const EEXIST: Self = Self(17);
    /// No such device: an unavailable audio or display device.
    pub const ENODEV: Self = Self(19);
    /// Not a directory: `O_DIRECTORY` on a regular file.
    pub const ENOTDIR: Self = Self(20);
    /// Invalid argument: bad flags, whence, offsets, lengths or sync handles.
    pub const EINVAL: Self = Self(22);
    /// Too many open files: the descriptor table is full.
    pub const EMFILE: Self = Self(24);
    /// Read-only file system: any write access, truncation or creation.
    pub const EROFS: Self = Self(30);
    /// Resource temporarily unavailable: an object, waiter, key, thread
    /// slot or participant cap.
    pub const EAGAIN: Self = Self(35);
    /// Operation already in progress: a repeated user or input
    /// initialization.
    pub const EALREADY: Self = Self(37);
    /// Operation not supported: a request outside the implemented subset.
    pub const EOPNOTSUPP: Self = Self(45);
    /// Operation timed out: a sync wait reached its deadline.
    pub const ETIMEDOUT: Self = Self(60);
    /// File name too long: a path or component above PATH_MAX or NAME_MAX.
    pub const ENAMETOOLONG: Self = Self(63);
    /// Stale handle: a display buffer whose range was unmapped or remapped
    /// since it was registered.
    pub const ESTALE: Self = Self(70);
    /// Value too large: a file offset that would not fit in `off_t`.
    pub const EOVERFLOW: Self = Self(84);
    /// Operation canceled: the sync object was closed while waited on.
    pub const ECANCELED: Self = Self(85);
    /// Not capable: a `..` component that would leave the capability root.
    pub const ENOTCAPABLE: Self = Self(93);
    /// State not recoverable: the mutex owner exited while holding it.
    pub const ENOTRECOVERABLE: Self = Self(95);

    /// The RAX value of this error: the negated code as a 64-bit value.
    /// Narrower results are re-extended by `Ret::reply`.
    pub fn ret(self) -> u64 {
        (-i64::from(self.0)) as u64
    }

    /// The RAX value of this error as an SCE kernel status: `0x8002_0000 |
    /// code` as a negative `int`, sign-extended to 64 bits so an `int` and an
    /// `ssize_t`/`off_t` result carry the same value. `None` for a code
    /// without a confirmed status (outside `1..=94`). O(1).
    pub fn status(self) -> Option<u64> {
        (1..=LAST_STATUS)
            .contains(&self.0)
            .then(|| i64::from((SCE_KERNEL_ERROR | self.0 as u32) as i32) as u64)
    }

    /// The code of an argument the marshalling layer refused: a bad pointer
    /// is EFAULT and a length above a cap is EINVAL. A string without a NUL
    /// within its maximum is ENAMETOOLONG when it is a path (`path` names
    /// the faulting argument as one, as FreeBSD's `copyinstr` of a path
    /// reports), and EINVAL for any other string.
    pub fn of_fault(fault: Fault, path: bool) -> Self {
        match fault.error {
            ArgError::Null | ArgError::Fault => Self::EFAULT,
            ArgError::Unterminated if path => Self::ENAMETOOLONG,
            ArgError::Unterminated | ArgError::TooLarge => Self::EINVAL,
        }
    }
}
