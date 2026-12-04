//! Read-only file providers over nw-kernel capability mounts (#67 slice 7).
//!
//! Guest paths are normalized here and opened through
//! `nw_kernel::Services::open_file`, which only resolves files of an explicit
//! manifest of already-open host files: no host path is ever built from guest
//! input. Descriptors are small integers from a counter and never reused.
//! Small reads copy into guest memory in the sealed epoch; larger ones run
//! on the host reader pool (`reads`). Flag, whence and error values follow
//! FreeBSD (`sys/sys/fcntl.h`, `sys/sys/unistd.h`, `sys/sys/errno.h`).
use super::errno::Errno;
use super::marshal::checked;
use crate::Error;
use crate::coordinator::{MemoryPort, ServiceAccess};
use nw_kernel::{Error as KernelError, FileHandle, Services};
use nw_memory::GuestVa;
use std::collections::{BTreeMap, VecDeque};

/// FreeBSD PATH_MAX: the longest path, terminator included.
pub const PATH_MAX: u32 = 1024;
/// FreeBSD NAME_MAX: the longest path component.
pub const NAME_MAX: usize = 255;
/// Open descriptors at once; the next open is EMFILE.
pub const MAX_OPEN_FILES: usize = 256;
/// The first descriptor. 0, 1 and 2 (standard streams) are not provided.
pub const FIRST_FD: i32 = 3;
/// Bytes of a stat record: size (u64), mode (u32), reserved zero (u32).
pub const STAT_LEN: usize = 16;
/// The mode of every file: a regular file (`S_IFREG`), read-only (0444).
pub const MODE_FILE: u32 = 0o100_444;
/// FreeBSD IOSIZE_MAX: the largest read length; above it is EINVAL.
pub const IOSIZE_MAX: u64 = i64::MAX as u64;
/// Host bytes the synchronous read path stages at a time.
const SCRATCH: usize = 64 << 10;

pub const O_ACCMODE: u32 = 0x3;
pub const O_RDONLY: u32 = 0x0;
pub const O_WRONLY: u32 = 0x1;
pub const O_RDWR: u32 = 0x2;
pub const O_NONBLOCK: u32 = 0x4;
pub const O_APPEND: u32 = 0x8;
pub const O_SHLOCK: u32 = 0x10;
pub const O_EXLOCK: u32 = 0x20;
pub const O_ASYNC: u32 = 0x40;
pub const O_FSYNC: u32 = 0x80;
pub const O_SYNC: u32 = O_FSYNC;
pub const O_NOFOLLOW: u32 = 0x100;
pub const O_CREAT: u32 = 0x200;
pub const O_TRUNC: u32 = 0x400;
pub const O_EXCL: u32 = 0x800;
pub const O_NOCTTY: u32 = 0x8000;
pub const O_DIRECT: u32 = 0x1_0000;
pub const O_DIRECTORY: u32 = 0x2_0000;
pub const O_EXEC: u32 = 0x4_0000;
pub const O_TTY_INIT: u32 = 0x8_0000;
pub const O_CLOEXEC: u32 = 0x10_0000;
pub const O_VERIFY: u32 = 0x20_0000;
pub const O_PATH: u32 = 0x40_0000;
pub const O_RESOLVE_BENEATH: u32 = 0x80_0000;
pub const O_DSYNC: u32 = 0x100_0000;
pub const O_EMPTY_PATH: u32 = 0x200_0000;
pub const O_NAMEDATTR: u32 = 0x400_0000;
pub const O_CLOFORK: u32 = 0x800_0000;
/// FreeBSD `FUSERALLOWED`: any other bit is EINVAL, as in `openflags()`.
const FUSERALLOWED: u32 = O_ACCMODE
    | O_NONBLOCK
    | O_APPEND
    | O_SHLOCK
    | O_EXLOCK
    | O_ASYNC
    | O_SYNC
    | O_NOFOLLOW
    | O_CREAT
    | O_TRUNC
    | O_EXCL
    | O_NOCTTY
    | O_DIRECT
    | O_DIRECTORY
    | O_EXEC
    | O_TTY_INIT
    | O_CLOEXEC
    | O_VERIFY
    | O_PATH
    | O_RESOLVE_BENEATH
    | O_DSYNC
    | O_EMPTY_PATH
    | O_NAMEDATTR
    | O_CLOFORK;
/// Defined flags whose effect cannot be provided: a path-only descriptor,
/// verified execution, named attributes and advisory locks. EOPNOTSUPP,
/// never ignored: separate opens in one process can conflict on a lock.
const UNSUPPORTED_FLAGS: u32 = O_PATH | O_VERIFY | O_NAMEDATTR | O_SHLOCK | O_EXLOCK;

pub const SEEK_SET: i32 = 0;
pub const SEEK_CUR: i32 = 1;
pub const SEEK_END: i32 = 2;
pub const SEEK_DATA: i32 = 3;
pub const SEEK_HOLE: i32 = 4;

/// A guest result: a non-negative value or a guest error, inside a host
/// result.
pub(super) type Answer = Result<Result<u64, Errno>, Error>;

/// Normalizes an absolute guest path into the kernel's `/mount/path` form.
/// Empty and `.` components are dropped (`//`, `/./`), with a trailing slash
/// retained when the final component requires a directory; `..` is refused
/// whole (ENOTCAPABLE), never resolved; a relative path is EOPNOTSUPP (no
/// working directory is modelled); an empty path is ENOENT; a component
/// above NAME_MAX is ENAMETOOLONG. A component that no manifest entry can
/// name (not UTF-8, or holding `\` or `:`) is ENOENT, so host drive,
/// stream and UNC forms never reach a lookup. Bytes after the first NUL
/// never arrive here: the string ends at its terminator. O(len).
pub fn normalize(path: &[u8]) -> Result<String, Errno> {
    let Some(rest) = path.strip_prefix(b"/") else {
        return Err(if path.is_empty() {
            Errno::ENOENT
        } else {
            Errno::EOPNOTSUPP
        });
    };
    let mut out = String::new();
    out.try_reserve_exact(path.len())
        .map_err(|_| Errno::ENAMETOOLONG)?;
    let mut missing = false;
    for component in rest.split(|&b| b == b'/') {
        match component {
            b"" | b"." => continue,
            b".." => return Err(Errno::ENOTCAPABLE),
            _ if component.len() > NAME_MAX => return Err(Errno::ENAMETOOLONG),
            _ => {}
        }
        match std::str::from_utf8(component) {
            Ok(name) if !name.contains(['\\', ':']) => {
                out.push('/');
                out.push_str(name);
            }
            // Keep scanning: a later `..` or overlong component still wins.
            _ => missing = true,
        }
    }
    if missing || out.is_empty() {
        return Err(Errno::ENOENT);
    }
    if path.ends_with(b"/") || path.ends_with(b"/.") {
        out.push('/');
    }
    Ok(out)
}

pub(super) struct OpenFile {
    pub(super) handle: FileHandle,
    /// Snapshot at open: the mounted tree is read-only for the session.
    pub(super) size: u64,
    offset: u64,
    /// Reads started on this file and not finished, waiting ones included.
    /// The kernel handle stays open while any remain, as FreeBSD keeps a
    /// file referenced for the duration of a read.
    inflight: usize,
    /// No descriptor names this file any more.
    closed: bool,
    /// A read at the descriptor offset is running: later reads and seeks
    /// wait in `waiting`, like FreeBSD's `foffset_lock`.
    offset_busy: bool,
    waiting: VecDeque<Waiter>,
}

/// A call queued behind the descriptor-offset lock, by its id in `Reads`.
enum Waiter {
    Read(u64),
    Seek { id: u64, offset: i64, whence: i64 },
}

/// What a seek call does.
pub(super) enum SeekPlan {
    Answer(Result<u64, Errno>),
    /// A read holds the offset: block, and seek when it ends.
    Later(u64),
}

/// What a read call does after validation.
pub(super) enum Plan {
    /// Answered now: an error, or 0 bytes.
    Answer(Result<u64, Errno>),
    /// Copied now, in this sealed epoch.
    Now(ReadCall),
    /// Blocks the caller and runs on the host reader pool.
    Later(ReadCall),
}
/// A validated read.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReadCall {
    pub(super) file: u64,
    pub(super) address: u64,
    pub(super) len: u64,
    /// `pread` offset; `None` reads at (and advances) the descriptor offset.
    pub(super) at: Option<u64>,
}

/// The guest descriptor table over one kernel's mounts.
pub(super) struct Files {
    pub(super) services: Services,
    fds: BTreeMap<i32, u64>,
    pub(super) files: BTreeMap<u64, OpenFile>,
    next_fd: i32,
    next_file: u64,
    /// One SCRATCH chunk for synchronous reads, allocated once.
    scratch: Box<[u8]>,
    /// Queued seeks done by `finish`, by id, for `Reads` to answer.
    pub(super) seeks_done: VecDeque<(u64, Result<u64, Errno>)>,
}

/// Moves `file`'s offset: past the end is allowed (reads there return 0).
/// A negative result is EINVAL, one that does not fit `off_t` is
/// EOVERFLOW, an unknown whence is EINVAL, and SEEK_DATA and SEEK_HOLE are
/// EOPNOTSUPP. O(1).
fn seek_at(file: &mut OpenFile, offset: i64, whence: i64) -> Result<u64, Errno> {
    let base = match i32::try_from(whence) {
        Ok(SEEK_SET) => 0,
        Ok(SEEK_CUR) => file.offset as i64,
        Ok(SEEK_END) => file.size as i64,
        Ok(SEEK_DATA | SEEK_HOLE) => return Err(Errno::EOPNOTSUPP),
        _ => return Err(Errno::EINVAL),
    };
    let new = base.checked_add(offset).ok_or(Errno::EOVERFLOW)?;
    if new < 0 {
        return Err(Errno::EINVAL);
    }
    file.offset = new as u64;
    Ok(new as u64)
}

/// A kernel failure on a lookup or read the provider already validated is
/// a host failure: the guest never sees it.
fn host(_: KernelError) -> Error {
    Error::Host
}

/// The stat record of a file of `size` bytes.
fn stat_record(size: u64) -> [u8; STAT_LEN] {
    let mut record = [0; STAT_LEN];
    record[..8].copy_from_slice(&size.to_le_bytes());
    record[8..12].copy_from_slice(&MODE_FILE.to_le_bytes());
    record
}

/// Fills `buffer` from `offset` of a kernel file, in reads of at most the
/// kernel's 1 MiB. A read that ends early means the read-only source
/// changed under the session: a host failure, never a short read.
pub(super) fn fill(
    services: &Services,
    handle: FileHandle,
    offset: u64,
    buffer: &mut [u8],
) -> Result<(), Error> {
    let mut filled = 0;
    while filled < buffer.len() {
        let n = (buffer.len() - filled).min(1 << 20);
        let at = offset + filled as u64;
        match services.read_at(handle, at, &mut buffer[filled..filled + n]) {
            Ok(0) | Err(_) => return Err(Error::Host),
            Ok(got) => filled += got,
        }
    }
    Ok(())
}

/// Copies `bytes` to guest `address + done` with FreeBSD prefix semantics:
/// the longest writable prefix is written and its length returned, so a
/// fault part way leaves the earlier bytes and nothing after them. Every
/// write follows a passed check. O(len) bytes and O(log len) checks.
pub(super) fn copy_prefix<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    address: u64,
    done: u64,
    bytes: &[u8],
) -> Result<usize, Error> {
    let Some(at) = address.checked_add(done) else {
        return Ok(0);
    };
    let at = GuestVa(at);
    let writable = |access: &ServiceAccess<'_, P>, n: usize| -> Result<bool, Error> {
        Ok(n == 0 || checked(access.check(at, n, true))?.is_ok())
    };
    let n = if writable(access, bytes.len())? {
        bytes.len()
    } else {
        // Largest n with [at, at + n) writable; writability shrinks with n.
        let (mut lo, mut hi) = (0, bytes.len());
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if writable(access, mid)? {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    };
    if n > 0 {
        access.write(at, &bytes[..n])?;
    }
    Ok(n)
}

impl Files {
    pub(super) fn new(services: Services) -> Self {
        Self {
            services,
            fds: BTreeMap::new(),
            files: BTreeMap::new(),
            next_fd: FIRST_FD,
            next_file: 0,
            scratch: vec![0; SCRATCH].into_boxed_slice(),
            seeks_done: VecDeque::new(),
        }
    }

    /// Normalizes a guest path and looks it up: the kernel handle and size,
    /// or a guest error. O(len log F) for F mounted files.
    fn lookup(&self, path: &[u8]) -> Result<Result<(FileHandle, u64), Errno>, Error> {
        match normalize(path) {
            Ok(path) => self.lookup_normalized(&path),
            Err(errno) => Ok(Err(errno)),
        }
    }
    /// [`Self::lookup`] of a path [`normalize`] returned.
    fn lookup_normalized(&self, path: &str) -> Result<Result<(FileHandle, u64), Errno>, Error> {
        let directory = path.ends_with('/');
        let lookup = path.strip_suffix('/').unwrap_or(path);
        let handle = match self.services.open_file(lookup) {
            Ok(handle) => handle,
            Err(KernelError::InvalidPath) => return Ok(Err(Errno::ENOENT)),
            Err(error) => return Err(host(error)),
        };
        if directory {
            self.services.close_file(handle).map_err(host)?;
            return Ok(Err(Errno::ENOTDIR));
        }
        match self.services.file_len(handle) {
            Ok(size) if size <= IOSIZE_MAX => Ok(Ok((handle, size))),
            other => {
                self.services.close_file(handle).map_err(host)?;
                match other {
                    Ok(_) => Ok(Err(Errno::EOVERFLOW)),
                    Err(error) => Err(host(error)),
                }
            }
        }
    }

    /// `open(path, flags)`: a new descriptor or a guest error, in FreeBSD's
    /// order. `openflags()`: a bit outside FUSERALLOWED, O_EXEC with an
    /// access mode, or access mode 3 is EINVAL. Then (ours) a flag whose
    /// effect cannot be provided is EOPNOTSUPP, then the descriptor cap,
    /// the lookup, and what the flags ask of the existing file. Write
    /// access, truncation and creation are EROFS; O_EXEC on a 0444 file is
    /// EACCES. The other defined flags are accepted: on one process's
    /// read-only regular files they change nothing. O(len log F + log D).
    pub(super) fn open(&mut self, path: &[u8], flags: u32) -> Answer {
        // openflags(): O_PATH ignores every access mode but O_EXEC.
        let access = if flags & O_PATH != 0 {
            O_RDONLY
        } else {
            flags & O_ACCMODE
        };
        if flags & !FUSERALLOWED != 0
            || (flags & (O_EXEC | O_PATH) == O_EXEC && access != O_RDONLY)
            || access == O_ACCMODE
        {
            return Ok(Err(Errno::EINVAL));
        }
        if flags & UNSUPPORTED_FLAGS != 0 {
            return Ok(Err(Errno::EOPNOTSUPP));
        }
        if self.fds.len() >= MAX_OPEN_FILES || self.next_fd == i32::MAX {
            return Ok(Err(Errno::EMFILE));
        }
        let (handle, size) = match self.lookup(path)? {
            Ok(found) => found,
            Err(Errno::ENOENT) if flags & O_CREAT != 0 => return Ok(Err(Errno::EROFS)),
            Err(errno) => return Ok(Err(errno)),
        };
        let refused = if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            Some(Errno::EEXIST)
        } else if flags & O_DIRECTORY != 0 {
            Some(Errno::ENOTDIR)
        } else if matches!(access, O_WRONLY | O_RDWR) || flags & O_TRUNC != 0 {
            Some(Errno::EROFS)
        } else if flags & O_EXEC != 0 {
            Some(Errno::EACCES)
        } else {
            None
        };
        if let Some(errno) = refused {
            self.services.close_file(handle).map_err(host)?;
            return Ok(Err(errno));
        }
        let fd = self.next_fd;
        self.next_fd += 1;
        let file = self.insert(handle, size);
        self.fds.insert(fd, file);
        Ok(Ok(fd as u64))
    }
    /// Records an open kernel file under a new file key. O(log D).
    fn insert(&mut self, handle: FileHandle, size: u64) -> u64 {
        let file = self.next_file;
        self.next_file += 1;
        self.files.insert(
            file,
            OpenFile {
                handle,
                size,
                offset: 0,
                inflight: 0,
                closed: false,
                offset_busy: false,
                waiting: VecDeque::new(),
            },
        );
        file
    }

    /// Opens a normalized path for the rest of the session with no
    /// descriptor (queued reads name it by their own id) and returns its
    /// file key and size. It is never reaped: only session end closes its
    /// kernel handle. O(len log F + log D).
    pub(super) fn pin(&mut self, path: &str) -> Result<Result<(u64, u64), Errno>, Error> {
        Ok(self
            .lookup_normalized(path)?
            .map(|(handle, size)| (self.insert(handle, size), size)))
    }

    /// The file a descriptor names; EBADF if it is negative, unknown or
    /// closed. O(log D).
    fn file_of(&self, fd: i64) -> Result<u64, Errno> {
        i32::try_from(fd)
            .ok()
            .and_then(|fd| self.fds.get(&fd).copied())
            .ok_or(Errno::EBADF)
    }
    fn descriptor(&mut self, fd: i64) -> Result<&mut OpenFile, Errno> {
        let file = self.file_of(fd)?;
        self.files.get_mut(&file).ok_or(Errno::EBADF)
    }

    /// `close(fd)`: the descriptor is invalid at once and never reused. The
    /// kernel handle closes now, or when the last read in flight on it
    /// finishes. O(log D).
    pub(super) fn close(&mut self, fd: i64) -> Answer {
        let Some(file) = i32::try_from(fd).ok().and_then(|fd| self.fds.remove(&fd)) else {
            return Ok(Err(Errno::EBADF));
        };
        if let Some(open) = self.files.get_mut(&file) {
            open.closed = true;
        }
        self.reap(file)?;
        Ok(Ok(0))
    }
    /// Closes the kernel handle of a closed file with no read left.
    fn reap(&mut self, file: u64) -> Result<(), Error> {
        if self
            .files
            .get(&file)
            .is_some_and(|f| f.closed && f.inflight == 0)
            && let Some(open) = self.files.remove(&file)
        {
            self.services.close_file(open.handle).map_err(host)?;
        }
        Ok(())
    }

    /// Validates `read(fd, address, len)` (`at == None`) or `pread` at
    /// `at`, in FreeBSD's order: a length above IOSIZE_MAX is EINVAL, then
    /// the descriptor (EBADF), then a negative pread offset (EINVAL). The
    /// guest range is not checked here: like FreeBSD, only the bytes
    /// actually copied must be writable. A read with nothing to copy is 0
    /// at once; at most `sync_max` bytes with the offset free are copied
    /// now; anything else blocks the caller for the reader pool. O(log D).
    pub(super) fn plan(
        &self,
        fd: i64,
        address: u64,
        len: u64,
        at: Option<i64>,
        sync_max: u64,
    ) -> Plan {
        if len > IOSIZE_MAX {
            return Plan::Answer(Err(Errno::EINVAL));
        }
        let file = match self.file_of(fd) {
            Ok(file) => file,
            Err(errno) => return Plan::Answer(Err(errno)),
        };
        let at = match at {
            Some(at) if at < 0 => return Plan::Answer(Err(Errno::EINVAL)),
            Some(at) => Some(at as u64),
            None => None,
        };
        let call = ReadCall {
            file,
            address,
            len,
            at,
        };
        let open = &self.files[&file];
        if at.is_none() && open.offset_busy {
            return Plan::Later(call);
        }
        match self.span(call) {
            0 => Plan::Answer(Ok(0)),
            n if n <= sync_max => Plan::Now(call),
            _ => Plan::Later(call),
        }
    }
    /// The bytes a read copies from its start: min(len, size - offset).
    pub(super) fn span(&self, call: ReadCall) -> u64 {
        let open = &self.files[&call.file];
        let start = call.at.unwrap_or(open.offset);
        call.len.min(open.size.saturating_sub(start))
    }

    /// Runs a planned synchronous read in this service call: SCRATCH-byte
    /// host reads, each copied with prefix semantics. Returns the bytes
    /// copied, or EFAULT if none could be. O(n) bytes for n copied.
    pub(super) fn read_now<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        call: ReadCall,
    ) -> Answer {
        let total = self.span(call);
        let open = &self.files[&call.file];
        let (handle, start) = (open.handle, call.at.unwrap_or(open.offset));
        let mut done = 0;
        while done < total {
            let n = (total - done).min(SCRATCH as u64) as usize;
            let chunk = &mut self.scratch[..n];
            fill(&self.services, handle, start + done, chunk)?;
            let copied = copy_prefix(access, call.address, done, chunk)?;
            done += copied as u64;
            if copied < n {
                break;
            }
        }
        // The prefix stays written and the offset moves past it, but a
        // fault is EFAULT however much was copied: FreeBSD's dofileread
        // keeps EFAULT (it clears only ERESTART, EINTR and EWOULDBLOCK).
        if call.at.is_none() {
            self.files.get_mut(&call.file).ok_or(Error::Host)?.offset = start + done;
        }
        Ok(if done < total {
            Err(Errno::EFAULT)
        } else {
            Ok(done)
        })
    }

    /// Registers read `id` on its file. Returns the offset it starts at, or
    /// `None` if it waits for an earlier read at the descriptor offset.
    /// A file planned in this epoch is always present: a missing one is a
    /// provider bug, a host failure.
    pub(super) fn begin(&mut self, id: u64, call: ReadCall) -> Result<Option<u64>, Error> {
        let open = self.files.get_mut(&call.file).ok_or(Error::Host)?;
        open.inflight += 1;
        Ok(match call.at {
            Some(at) => Some(at),
            None if open.offset_busy => {
                open.waiting.push_back(Waiter::Read(id));
                None
            }
            None => {
                open.offset_busy = true;
                Some(open.offset)
            }
        })
    }
    /// Queues seek `id` behind the read holding the file's offset.
    pub(super) fn queue_seek(
        &mut self,
        file: u64,
        id: u64,
        offset: i64,
        whence: i64,
    ) -> Result<(), Error> {
        let open = self.files.get_mut(&file).ok_or(Error::Host)?;
        open.waiting.push_back(Waiter::Seek { id, offset, whence });
        Ok(())
    }
    /// Finishes a read that copied up to `end`. A descriptor-offset read
    /// moves the offset there and hands it on in arrival order: queued
    /// seeks run now (into `seeks_done`), and the next waiting read is
    /// returned with its start offset. The kernel handle of a closed file
    /// closes with its last read. O(log D + seeks run).
    pub(super) fn finish(&mut self, call: ReadCall, end: u64) -> Result<Option<(u64, u64)>, Error> {
        let Some(open) = self.files.get_mut(&call.file) else {
            return Err(Error::Host);
        };
        open.inflight -= 1;
        let mut next = None;
        if call.at.is_none() {
            open.offset = end;
            open.offset_busy = false;
            while let Some(waiter) = open.waiting.pop_front() {
                match waiter {
                    Waiter::Seek { id, offset, whence } => {
                        let result = seek_at(open, offset, whence);
                        self.seeks_done.push_back((id, result));
                    }
                    Waiter::Read(id) => {
                        open.offset_busy = true;
                        next = Some((id, open.offset));
                        break;
                    }
                }
            }
        }
        self.reap(call.file)?;
        Ok(next)
    }
    /// Forgets every read in flight (after cancellation or close of the
    /// session) and closes the kernel handles of closed files.
    pub(super) fn abandon_reads(&mut self) -> Result<(), Error> {
        let mut closed = Vec::new();
        self.seeks_done.clear();
        for (&file, open) in &mut self.files {
            open.inflight = 0;
            open.offset_busy = false;
            open.waiting.clear();
            if open.closed {
                closed.push(file);
            }
        }
        for file in closed {
            self.reap(file)?;
        }
        Ok(())
    }

    /// `lseek(fd, offset, whence)`, as FreeBSD `vn_seek`: `SEEK_CUR` with
    /// 0 reads the offset without the lock; any other seek waits for a read
    /// that holds the offset (`Later`) and then runs in order. O(log D).
    pub(super) fn seek(&mut self, fd: i64, offset: i64, whence: i64) -> SeekPlan {
        let Some((id, file)) = self
            .file_of(fd)
            .ok()
            .and_then(|id| Some((id, self.files.get_mut(&id)?)))
        else {
            return SeekPlan::Answer(Err(Errno::EBADF));
        };
        if whence == i64::from(SEEK_CUR) && offset == 0 {
            return SeekPlan::Answer(Ok(file.offset));
        }
        if file.offset_busy {
            return SeekPlan::Later(id);
        }
        SeekPlan::Answer(seek_at(file, offset, whence))
    }

    /// The stat record of an open descriptor. O(log D).
    pub(super) fn fstat(&mut self, fd: i64) -> Result<[u8; STAT_LEN], Errno> {
        self.descriptor(fd).map(|file| stat_record(file.size))
    }

    /// The stat record of a path; no descriptor is consumed. O(len log F).
    pub(super) fn stat(&mut self, path: &[u8]) -> Result<Result<[u8; STAT_LEN], Errno>, Error> {
        let (handle, size) = match self.lookup(path)? {
            Ok(found) => found,
            Err(errno) => return Ok(Err(errno)),
        };
        self.services.close_file(handle).map_err(host)?;
        Ok(Ok(stat_record(size)))
    }

    /// Closes all handles owned by this table after the readers have stopped.
    pub(super) fn close_remaining(&mut self) -> Result<(), Error> {
        self.fds.clear();
        let mut result = Ok(());
        for open in std::mem::take(&mut self.files).into_values() {
            result = result.and(self.services.close_file(open.handle).map_err(host));
        }
        result
    }

    /// Open descriptors.
    pub(super) fn open_count(&self) -> usize {
        self.fds.len()
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = self.close_remaining();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_keeps_lookups_inside_the_manifest() {
        for (path, expected) in [
            (&b"/app/data.bin"[..], Ok("/app/data.bin")),
            (b"//app///sub/./x", Ok("/app/sub/x")),
            (b"/app/.hidden", Ok("/app/.hidden")),
            (b"/app/data.bin/", Ok("/app/data.bin/")),
            (b"/app/data.bin/.", Ok("/app/data.bin/")),
            (b"/app/data.bin//./", Ok("/app/data.bin/")),
            (b"/app/...", Ok("/app/...")),
            (b"", Err(Errno::ENOENT)),
            (b"/", Err(Errno::ENOENT)),
            (b"/./", Err(Errno::ENOENT)),
            (b"app/data.bin", Err(Errno::EOPNOTSUPP)),
            (b"./app", Err(Errno::EOPNOTSUPP)),
            (b"C:/app", Err(Errno::EOPNOTSUPP)),
            (b"C:\\app\\x", Err(Errno::EOPNOTSUPP)),
            (b"\\\\host\\share", Err(Errno::EOPNOTSUPP)),
            (b"/..", Err(Errno::ENOTCAPABLE)),
            (b"/app/../app/data.bin", Err(Errno::ENOTCAPABLE)),
            (b"/app/sub/..", Err(Errno::ENOTCAPABLE)),
            // A refused `..` wins over an earlier name that cannot exist.
            (b"/C:/../app", Err(Errno::ENOTCAPABLE)),
            (b"/C:/Windows", Err(Errno::ENOENT)),
            (b"/app/data:stream", Err(Errno::ENOENT)),
            (b"/app\\..\\x", Err(Errno::ENOENT)),
            (b"/app/\xff", Err(Errno::ENOENT)),
        ] {
            assert_eq!(
                normalize(path).as_deref().map_err(|e| *e),
                expected,
                "{path:?}"
            );
        }
        let long = [b'a'; NAME_MAX + 1];
        let mut path = b"/app/".to_vec();
        path.extend_from_slice(&long[..NAME_MAX]);
        assert!(normalize(&path).is_ok());
        path.push(b'a');
        assert_eq!(normalize(&path), Err(Errno::ENAMETOOLONG));
    }
}
