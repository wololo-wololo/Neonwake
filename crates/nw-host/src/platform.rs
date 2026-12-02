use super::Protection;
use std::{io, ptr::NonNull};

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::Debug::FlushInstructionCache,
            Memory::*,
            SystemInformation::{GetSystemInfo, SYSTEM_INFO},
            Threading::GetCurrentProcess,
        },
    };
    pub type Handle = HANDLE;
    fn system_info() -> SYSTEM_INFO {
        // SAFETY: every field of SYSTEM_INFO is an integer, a raw pointer or a
        // union of integers, so all-zero bytes are valid.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: GetSystemInfo needs a pointer valid for writes of SYSTEM_INFO,
        // which the exclusive reference provides.
        unsafe { GetSystemInfo(&mut info) };
        info
    }
    pub fn page_size() -> usize {
        system_info().dwPageSize as usize
    }
    /// Required alignment of mapping offsets, which is larger than a page.
    pub fn granularity() -> usize {
        system_info().dwAllocationGranularity as usize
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
    /// Maps `size` bytes at `offset` as readable and writable.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the handle is live and came from [`create`],
    /// that `offset` is a multiple of [`granularity`], and that `size` is not zero
    /// and `offset + size` is at most the size passed to `create`.
    ///
    /// If this succeeds, the caller owns a new readable and writable mapping of
    /// `size` bytes, rounded up to whole pages, which stays live until [`unmap`].
    pub unsafe fn map(h: Handle, offset: usize, size: usize) -> io::Result<NonNull<u8>> {
        // SAFETY: MapViewOfFile needs a live section handle that allows this
        // access, an offset aligned to the granularity and a range inside the
        // section. `create` makes the section readable and writable, and the
        // preconditions give the rest.
        let p = unsafe {
            MapViewOfFile(
                h,
                FILE_MAP_READ | FILE_MAP_WRITE,
                ((offset as u64) >> 32) as u32,
                offset as u32,
                size,
            )
        };
        NonNull::new(p.Value.cast()).ok_or_else(io::Error::last_os_error)
    }
    /// # Safety
    ///
    /// The caller must ensure that `p` and `size` are exactly those of a live
    /// mapping from [`map`], and that nothing accesses it during the call.
    /// If this succeeds, nothing may access it in a way that `protection`
    /// forbids. If it fails, the access to every page is unknown, so nothing may
    /// access the mapping until a later call succeeds.
    pub unsafe fn protect(p: NonNull<u8>, size: usize, protection: Protection) -> io::Result<()> {
        let flags = match protection {
            Protection::None => PAGE_NOACCESS,
            Protection::Read => PAGE_READONLY,
            Protection::ReadWrite => PAGE_READWRITE,
        };
        // SAFETY: `set_protection` has this function's preconditions, and a
        // mapping from `map` is one of the regions it accepts.
        unsafe { set_protection(p, size, flags) }
    }
    /// # Safety
    ///
    /// The caller must ensure that `p` and `size` are exactly those of a live
    /// mapping from [`map`] or allocation from [`allocate`], and that nothing
    /// accesses it during the call. Afterwards the [`protect`] rules apply.
    unsafe fn set_protection(
        p: NonNull<u8>,
        size: usize,
        flags: PAGE_PROTECTION_FLAGS,
    ) -> io::Result<()> {
        let mut old = 0;
        // SAFETY: VirtualProtect needs committed pages in one allocation and a
        // writable `old`. The preconditions give a whole live view or
        // allocation; pages of a page-file section, and pages that `allocate`
        // commits, are committed. The caller excludes other access.
        if unsafe { VirtualProtect(p.as_ptr().cast(), size, flags, &mut old) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    /// Commits `size` fresh private pages as readable and writable. If this
    /// succeeds, the caller owns the allocation until [`free`].
    pub fn allocate(size: usize) -> io::Result<NonNull<u8>> {
        // SAFETY: with a null address, VirtualAlloc picks pages that no other
        // memory uses, so it cannot change any existing memory.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        NonNull::new(p.cast()).ok_or_else(io::Error::last_os_error)
    }
    /// Makes an allocation read-execute only, then flushes the instruction
    /// cache for it.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `p` and `size` are exactly those of a live
    /// allocation from [`allocate`], and that nothing accesses it during the
    /// call. If this succeeds, nothing may write it. If it fails, the access
    /// to every page is unknown, so nothing may access it until it is freed.
    pub unsafe fn protect_executable(p: NonNull<u8>, size: usize) -> io::Result<()> {
        // SAFETY: the preconditions are `set_protection`'s, for an allocation.
        unsafe { set_protection(p, size, PAGE_EXECUTE_READ) }?;
        // SAFETY: FlushInstructionCache reads no memory. It needs a valid
        // process handle, and GetCurrentProcess returns a pseudo handle that is
        // always valid and is never closed.
        if unsafe { FlushInstructionCache(GetCurrentProcess(), p.as_ptr().cast(), size) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    /// # Safety
    ///
    /// The caller must own the live allocation that [`allocate`] returned as
    /// `p`. Nothing may use it during or after the call, and it must not be
    /// freed again, even if this fails.
    pub unsafe fn free(p: NonNull<u8>) -> io::Result<()> {
        // SAFETY: VirtualFree with MEM_RELEASE and size 0 needs the base
        // address of a live allocation that nothing still uses, which the
        // preconditions give.
        if unsafe { VirtualFree(p.as_ptr().cast(), 0, MEM_RELEASE) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    /// # Safety
    ///
    /// The caller must own the live mapping that [`map`] returned for `p` and
    /// `size`. Nothing may use it during or after the call, and it must not be
    /// unmapped again, even if this fails.
    pub unsafe fn unmap(p: NonNull<u8>, _size: usize) -> io::Result<()> {
        // SAFETY: UnmapViewOfFile needs the base address of a live view that
        // nothing still uses, which the preconditions give.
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
    /// # Safety
    ///
    /// The caller must own the live handle, which came from [`create`]. It must
    /// not be used or closed again, even if this fails. Existing mappings stay live.
    pub unsafe fn close(h: Handle) -> io::Result<()> {
        // SAFETY: CloseHandle needs an open handle that is not used again, which
        // the preconditions give.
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
    /// Required alignment of mapping offsets.
    pub fn granularity() -> usize {
        page_size()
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
            // SAFETY: this function owns the new descriptor and returns here.
            let _ = unsafe { close(fd) };
            return Err(error);
        }
        // SAFETY: owned valid descriptor and representable nonnegative size.
        if unsafe { libc::ftruncate(fd, length) } != 0 {
            let error = io::Error::last_os_error();
            // SAFETY: this function owns the new descriptor and returns here.
            let _ = unsafe { close(fd) };
            return Err(error);
        }
        Ok(fd)
    }
    /// Maps `size` bytes at `offset` as readable and writable.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the handle is live and came from [`create`],
    /// that `offset` is a multiple of [`granularity`], and that `size` is not zero
    /// and `offset + size` is at most the size passed to `create`.
    ///
    /// If this succeeds, the caller owns a new readable and writable mapping of
    /// `size` bytes, rounded up to whole pages, which stays live until [`unmap`].
    pub unsafe fn map(fd: Handle, offset: usize, size: usize) -> io::Result<NonNull<u8>> {
        let offset = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: mmap needs a live descriptor that allows this access, a non-zero
        // size and a page-aligned offset. memfd descriptors allow reads and writes,
        // and the preconditions give the rest and keep the range inside the file.
        // Without MAP_FIXED, no existing mapping is replaced.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset,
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
    /// # Safety
    ///
    /// The caller must ensure that `p` and `size` are exactly those of a live
    /// mapping from [`map`], and that nothing accesses it during the call.
    /// If this succeeds, nothing may access it in a way that `protection`
    /// forbids. If it fails, the access to every page is unknown, so nothing may
    /// access the mapping until a later call succeeds.
    pub unsafe fn protect(p: NonNull<u8>, size: usize, protection: Protection) -> io::Result<()> {
        let flags = match protection {
            Protection::None => libc::PROT_NONE,
            Protection::Read => libc::PROT_READ,
            Protection::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
        };
        // SAFETY: mprotect needs a page-aligned range of mapped pages. The
        // preconditions give a whole live mapping and exclude other access.
        if unsafe { libc::mprotect(p.as_ptr().cast(), size, flags) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    /// # Safety
    ///
    /// The caller must own the live mapping that [`map`] returned for `p` and
    /// `size`. Nothing may use it during or after the call, and it must not be
    /// unmapped again, even if this fails.
    pub unsafe fn unmap(p: NonNull<u8>, size: usize) -> io::Result<()> {
        // SAFETY: munmap needs a page-aligned range that nothing still uses. The
        // preconditions give the exact range of an owned mapping.
        if unsafe { libc::munmap(p.as_ptr().cast(), size) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    /// # Safety
    ///
    /// The caller must own the live handle, which came from [`create`]. It must
    /// not be used or closed again, even if this fails. Existing mappings stay live.
    pub unsafe fn close(fd: Handle) -> io::Result<()> {
        // SAFETY: close needs an owned descriptor that is not used again, which
        // the preconditions give. Even after EINTR, retrying could close a
        // reused descriptor.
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
