use super::Protection;
use std::{io, ptr::NonNull};

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Memory::*,
            SystemInformation::{GetSystemInfo, SYSTEM_INFO},
        },
    };
    pub type Handle = HANDLE;
    pub fn page_size() -> usize {
        // SAFETY: SYSTEM_INFO is an output POD and the function initializes it.
        unsafe {
            let mut info: SYSTEM_INFO = std::mem::zeroed();
            GetSystemInfo(&mut info);
            info.dwPageSize as usize
        }
    }
    pub fn create(size: usize) -> io::Result<Handle> {
        // SAFETY: unnamed page-file object; null security/name pointers; checked size.
        let h = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                ((size as u64) >> 32) as u32,
                size as u32,
                std::ptr::null(),
            )
        };
        if h.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(h)
        }
    }
    pub fn map(h: Handle, size: usize) -> io::Result<NonNull<u8>> {
        // SAFETY: live mapping handle, zero aligned offset and validated extent.
        let p = unsafe { MapViewOfFile(h, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, size) };
        NonNull::new(p.Value.cast()).ok_or_else(io::Error::last_os_error)
    }
    pub fn protect(p: NonNull<u8>, size: usize, protection: Protection) -> io::Result<()> {
        let flags = match protection {
            Protection::None => PAGE_NOACCESS,
            Protection::Read => PAGE_READONLY,
            Protection::ReadWrite => PAGE_READWRITE,
        };
        let mut old = 0;
        // SAFETY: page-aligned live view, extent within its allocation; no active access.
        if unsafe { VirtualProtect(p.as_ptr().cast(), size, flags, &mut old) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub fn unmap(p: NonNull<u8>, _size: usize) -> io::Result<()> {
        // SAFETY: called exactly once for this owned live mapped view.
        if unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: p.as_ptr().cast(),
            })
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub fn close(h: Handle) -> io::Result<()> {
        // SAFETY: called exactly once after the final owner releases the handle.
        if unsafe { CloseHandle(h) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    pub type Handle = std::os::fd::RawFd;
    pub fn page_size() -> usize {
        // SAFETY: sysconf has no pointer arguments; _SC_PAGESIZE is supported on Linux.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(size > 0, "host page size unavailable");
        size as usize
    }
    pub fn create(size: usize) -> io::Result<Handle> {
        let length = libc::off_t::try_from(size)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: static nul-terminated name and documented flags.
        let fd = unsafe { libc::memfd_create(c"neonwake".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        if let Err(error) = crate::failure("resize") {
            let _ = close(fd);
            return Err(error);
        }
        // SAFETY: owned valid descriptor and representable nonnegative size.
        if unsafe { libc::ftruncate(fd, length) } != 0 {
            let error = io::Error::last_os_error();
            let _ = close(fd);
            return Err(error);
        }
        Ok(fd)
    }
    pub fn map(fd: Handle, size: usize) -> io::Result<NonNull<u8>> {
        // SAFETY: live descriptor sized to size, aligned zero offset; no fixed address.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        if let Some(ptr) = NonNull::new(p.cast()) {
            Ok(ptr)
        } else {
            // SAFETY: rare successful mapping at address zero must also be released.
            unsafe {
                libc::munmap(p, size);
            }
            Err(io::Error::other("null host mapping"))
        }
    }
    pub fn protect(p: NonNull<u8>, size: usize, protection: Protection) -> io::Result<()> {
        let flags = match protection {
            Protection::None => libc::PROT_NONE,
            Protection::Read => libc::PROT_READ,
            Protection::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
        };
        // SAFETY: live page-aligned mapping, valid extent, exclusive access.
        if unsafe { libc::mprotect(p.as_ptr().cast(), size, flags) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub fn unmap(p: NonNull<u8>, size: usize) -> io::Result<()> {
        // SAFETY: this mapping is owned and unmapped exactly once.
        if unsafe { libc::munmap(p.as_ptr().cast(), size) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub fn close(fd: Handle) -> io::Result<()> {
        // SAFETY: owned descriptor closed once; never retry close on EINTR.
        if unsafe { libc::close(fd) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
compile_error!("nw-host currently supports Windows and Linux only");
pub use imp::*;
