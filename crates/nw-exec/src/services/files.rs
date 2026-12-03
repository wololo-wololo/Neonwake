//! Read-only file providers over nw-kernel capability mounts (#67 slice 7).
//!
//! Guest paths are normalized here and opened through
//! `nw_kernel::Services::open_file`, which only resolves files of an explicit
//! manifest of already-open host files: no host path is ever built from guest
//! input. Descriptors are small integers from a counter and never reused.
//! Reads copy into guest memory in `MAX_COPY` chunks through service access.
//! Flag, whence and error values follow FreeBSD (`sys/sys/fcntl.h`,
//! `sys/sys/unistd.h`, `sys/sys/errno.h`).
use super::errno::Errno;
use super::{Args, MAX_COPY};
use crate::Error;
use crate::coordinator::{MemoryPort, ServiceAccess};
use nw_kernel::{Error as KernelError, FileHandle, Services};
use nw_memory::GuestVa;
use std::collections::BTreeMap;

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

pub const O_ACCMODE: u32 = 0x3;
pub const O_RDONLY: u32 = 0x0;
pub const O_WRONLY: u32 = 0x1;
pub const O_RDWR: u32 = 0x2;
pub const O_NONBLOCK: u32 = 0x4;
pub const O_APPEND: u32 = 0x8;
pub const O_CREAT: u32 = 0x200;
pub const O_TRUNC: u32 = 0x400;
pub const O_EXCL: u32 = 0x800;
pub const O_DIRECTORY: u32 = 0x2_0000;
pub const O_CLOEXEC: u32 = 0x10_0000;
/// Flags with a defined effect on a read-only regular file. Any other bit
/// is EOPNOTSUPP, never ignored.
const KNOWN_FLAGS: u32 =
    O_ACCMODE | O_NONBLOCK | O_APPEND | O_CREAT | O_TRUNC | O_EXCL | O_DIRECTORY | O_CLOEXEC;

pub const SEEK_SET: i32 = 0;
pub const SEEK_CUR: i32 = 1;
pub const SEEK_END: i32 = 2;
pub const SEEK_DATA: i32 = 3;
pub const SEEK_HOLE: i32 = 4;

/// A guest result: a non-negative value or a guest error, inside a host
/// result.
pub(super) type Answer = Result<Result<u64, Errno>, Error>;

/// Normalizes an absolute guest path into the kernel's `/mount/path` form.
/// Empty and `.` components are dropped (`//`, `/./`); `..` is refused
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
    Ok(out)
}

struct OpenFile {
    handle: FileHandle,
    /// Snapshot at open: the mounted tree is read-only for the session.
    size: u64,
    offset: u64,
}

/// The guest descriptor table over one kernel's mounts.
pub(super) struct Files {
    services: Services,
    open: BTreeMap<i32, OpenFile>,
    next: i32,
    /// One MAX_COPY chunk, allocated once.
    scratch: Box<[u8]>,
    /// Chunks copied into guest memory so far: the cost evidence of reads.
    chunks: u64,
}

/// A kernel failure on a lookup or read the provider already validated is
/// a host failure: the guest never sees it.
fn host(_: KernelError) -> Error {
    Error::Host
}

/// The open file of a guest descriptor; EBADF if it is negative, unknown or
/// closed. O(log D).
fn descriptor(open: &mut BTreeMap<i32, OpenFile>, fd: i64) -> Result<&mut OpenFile, Errno> {
    i32::try_from(fd)
        .ok()
        .and_then(|fd| open.get_mut(&fd))
        .ok_or(Errno::EBADF)
}

/// The stat record of a file of `size` bytes.
fn stat_record(size: u64) -> [u8; STAT_LEN] {
    let mut record = [0; STAT_LEN];
    record[..8].copy_from_slice(&size.to_le_bytes());
    record[8..12].copy_from_slice(&MODE_FILE.to_le_bytes());
    record
}

impl Files {
    pub(super) fn new(services: Services) -> Self {
        Self {
            services,
            open: BTreeMap::new(),
            next: FIRST_FD,
            scratch: vec![0; MAX_COPY as usize].into_boxed_slice(),
            chunks: 0,
        }
    }

    /// Looks a normalized path up and returns the kernel handle and size,
    /// or ENOENT. O(len + log F) for F mounted files.
    fn lookup(&self, path: &[u8]) -> Result<Result<(FileHandle, u64), Errno>, Error> {
        let path = match normalize(path) {
            Ok(path) => path,
            Err(errno) => return Ok(Err(errno)),
        };
        let handle = match self.services.open_file(&path) {
            Ok(handle) => handle,
            Err(KernelError::InvalidPath) => return Ok(Err(Errno::ENOENT)),
            Err(error) => return Err(host(error)),
        };
        match self.services.file_len(handle) {
            Ok(size) if size <= i64::MAX as u64 => Ok(Ok((handle, size))),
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
    /// order: an invalid access mode, then the descriptor cap, then the
    /// lookup, then what the flags ask of the existing file. Write access,
    /// truncation and creation are EROFS. O(len + log F + log D) for D open
    /// descriptors.
    pub(super) fn open(&mut self, path: &[u8], flags: u32) -> Answer {
        if flags & O_ACCMODE == O_ACCMODE {
            return Ok(Err(Errno::EINVAL));
        }
        if flags & !KNOWN_FLAGS != 0 {
            return Ok(Err(Errno::EOPNOTSUPP));
        }
        if self.open.len() >= MAX_OPEN_FILES || self.next == i32::MAX {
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
        } else if flags & O_ACCMODE != O_RDONLY || flags & O_TRUNC != 0 {
            Some(Errno::EROFS)
        } else {
            None
        };
        if let Some(errno) = refused {
            self.services.close_file(handle).map_err(host)?;
            return Ok(Err(errno));
        }
        let fd = self.next;
        self.next += 1;
        self.open.insert(
            fd,
            OpenFile {
                handle,
                size,
                offset: 0,
            },
        );
        Ok(Ok(fd as u64))
    }

    /// `close(fd)`: the descriptor is invalid afterward and never reused.
    /// O(log D).
    pub(super) fn close(&mut self, fd: i64) -> Answer {
        let Some(file) = i32::try_from(fd).ok().and_then(|fd| self.open.remove(&fd)) else {
            return Ok(Err(Errno::EBADF));
        };
        self.services.close_file(file.handle).map_err(host)?;
        Ok(Ok(0))
    }

    fn file(&mut self, fd: i64) -> Result<&mut OpenFile, Errno> {
        descriptor(&mut self.open, fd)
    }

    /// `read(fd, buf, len)` at the descriptor offset (`at == None`), or
    /// `pread` at `at` without moving it. Argument 1 is the destination
    /// buffer and argument 2 its length. Copies min(len, size - offset)
    /// bytes, so a short read writes only that prefix and leaves the rest of
    /// the buffer unchanged; at or past the end it is 0. A null buffer with
    /// a nonzero length is EFAULT. The buffer is rechecked by
    /// [`Args::write`] before the first byte lands. A host read that ends
    /// before the snapshot size (the source changed under the session) is a
    /// host failure. O(log D + n) for n bytes, in n / MAX_COPY chunks.
    pub(super) fn read<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        args: &Args,
        fd: i64,
        at: Option<i64>,
    ) -> Answer {
        let Self {
            services,
            open,
            scratch,
            chunks,
            ..
        } = self;
        let file = match descriptor(open, fd) {
            Ok(file) => file,
            Err(errno) => return Ok(Err(errno)),
        };
        let offset = match at {
            Some(at) if at < 0 => return Ok(Err(Errno::EINVAL)),
            Some(at) => at as u64,
            None => file.offset,
        };
        let Some((address, len)) = args.buffer(1) else {
            return Ok(match args.value(2) {
                Some(super::Value::Unsigned(0)) => Ok(0),
                _ => Err(Errno::EFAULT),
            });
        };
        if let Err(fault) = args.write(access, &[])? {
            return Ok(Err(Errno::of_fault(fault)));
        }
        let want = (len as u64).min(file.size.saturating_sub(offset)) as usize;
        let mut done = 0;
        while done < want {
            let n = (want - done).min(scratch.len());
            let chunk = &mut scratch[..n];
            let got = services
                .read_at(file.handle, offset + done as u64, chunk)
                .map_err(host)?;
            if got == 0 {
                return Err(Error::Host);
            }
            access.write(GuestVa(address.0 + done as u64), &chunk[..got])?;
            *chunks += 1;
            done += got;
        }
        if at.is_none() {
            file.offset = offset + done as u64;
        }
        Ok(Ok(done as u64))
    }

    /// `lseek(fd, offset, whence)`: the new offset. Past the end is allowed
    /// (reads there return 0). A negative result is EINVAL, one that does
    /// not fit `off_t` is EOVERFLOW, an unknown whence is EINVAL, and
    /// SEEK_DATA and SEEK_HOLE are EOPNOTSUPP. O(log D).
    pub(super) fn seek(&mut self, fd: i64, offset: i64, whence: i64) -> Answer {
        let file = match self.file(fd) {
            Ok(file) => file,
            Err(errno) => return Ok(Err(errno)),
        };
        let base = match i32::try_from(whence) {
            Ok(SEEK_SET) => 0,
            Ok(SEEK_CUR) => file.offset as i64,
            Ok(SEEK_END) => file.size as i64,
            Ok(SEEK_DATA | SEEK_HOLE) => return Ok(Err(Errno::EOPNOTSUPP)),
            _ => return Ok(Err(Errno::EINVAL)),
        };
        let Some(new) = base.checked_add(offset) else {
            return Ok(Err(Errno::EOVERFLOW));
        };
        if new < 0 {
            return Ok(Err(Errno::EINVAL));
        }
        file.offset = new as u64;
        Ok(Ok(new as u64))
    }

    /// The stat record of an open descriptor. O(log D).
    pub(super) fn fstat(&mut self, fd: i64) -> Result<[u8; STAT_LEN], Errno> {
        self.file(fd).map(|file| stat_record(file.size))
    }

    /// The stat record of a path; no descriptor is consumed. O(len + log F).
    pub(super) fn stat(&mut self, path: &[u8]) -> Result<Result<[u8; STAT_LEN], Errno>, Error> {
        let (handle, size) = match self.lookup(path)? {
            Ok(found) => found,
            Err(errno) => return Ok(Err(errno)),
        };
        self.services.close_file(handle).map_err(host)?;
        Ok(Ok(stat_record(size)))
    }

    /// Open descriptors.
    pub(super) fn open_count(&self) -> usize {
        self.open.len()
    }
    /// Read chunks copied into guest memory since creation.
    pub(super) fn chunks(&self) -> u64 {
        self.chunks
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
