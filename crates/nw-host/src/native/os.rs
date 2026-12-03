//! Exact reservation operations. No operation replaces an unowned range.
use crate::{invalid, platform};
use std::{io, ptr::NonNull};

#[cfg(windows)]
use windows_sys::Win32::System::{Memory::*, Threading::GetCurrentProcess};

pub fn reserve(address: usize, len: usize) -> io::Result<NonNull<u8>> {
    #[cfg(windows)]
    // SAFETY: reservation does not overwrite existing mappings. The validated
    // nonzero granularity-aligned range is a request, never dereferenced here.
    let raw = unsafe {
        VirtualAlloc2(
            std::ptr::null_mut(),
            address as *const _,
            len,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        )
    };
    #[cfg(target_os = "linux")]
    // SAFETY: NOREPLACE does not overwrite a foreign mapping. No input pointer
    // is dereferenced. The caller preflights a nonzero page-aligned extent.
    let raw = unsafe {
        libc::mmap(
            address as *mut _,
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE,
            -1,
            0,
        )
    };
    #[cfg(target_os = "linux")]
    if raw == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let pointer = NonNull::new(raw.cast::<u8>()).ok_or_else(io::Error::last_os_error)?;
    // Older kernels may ignore NOREPLACE. Never accept a relocated result.
    if pointer.as_ptr() as usize != address {
        // SAFETY: this is exactly the fresh reservation just returned by the OS.
        unsafe { release(pointer, len, false) }?;
        return Err(invalid());
    }
    Ok(pointer)
}

/// # Safety
/// `base` owns an unmapped reservation and 0 < first < its size. Both extents
/// are whole pages. Success separates the first part from the remainder.
pub unsafe fn split(base: NonNull<u8>, first: usize) -> io::Result<()> {
    #[cfg(windows)]
    {
        // SAFETY: the caller owns this placeholder and supplies a page-aligned
        // strict prefix. PRESERVE_PLACEHOLDER splits it without releasing VAs.
        if unsafe {
            VirtualFree(
                base.as_ptr().cast(),
                first,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "linux")]
    let _ = (base, first); // munmap/mmap can operate on owned page subranges.
    Ok(())
}

/// # Safety
/// `base,len` is exactly one owned empty placeholder; `handle` stays live and
/// `offset..offset+len` is page-aligned within its backing. No concurrent access.
/// Success replaces that placeholder with the same section bytes, initially RW
/// and NX. Failure leaves the owned placeholder available for cleanup.
pub unsafe fn map(
    handle: platform::Handle,
    base: NonNull<u8>,
    len: usize,
    offset: usize,
) -> io::Result<()> {
    #[cfg(windows)]
    // SAFETY: the owned exact placeholder and checked backing range meet the
    // documented MEM_REPLACE_PLACEHOLDER contract, including page alignment.
    let raw = unsafe {
        MapViewOfFile3(
            handle,
            GetCurrentProcess(),
            base.as_ptr().cast(),
            offset as u64,
            len,
            MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            std::ptr::null_mut(),
            0,
        )
        .Value
    };
    #[cfg(target_os = "linux")]
    // SAFETY: MAP_FIXED replaces only this object's owned empty reservation,
    // never a foreign mapping. The live memfd range and offset were checked.
    let raw = unsafe {
        libc::mmap(
            base.as_ptr().cast(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED,
            handle,
            offset as libc::off_t,
        )
    };
    #[cfg(target_os = "linux")]
    if raw == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    debug_assert_eq!(raw.cast::<u8>(), base.as_ptr());
    Ok(())
}

/// # Safety
/// Own exactly `base,len` (mapped section if `mapped`, otherwise placeholder).
/// Nothing accesses it, and the caller relinquishes it even on failure.
pub unsafe fn release(base: NonNull<u8>, len: usize, mapped: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        if mapped {
            // SAFETY: the caller owns this exact section view with no users.
            // Restoring its placeholder retains ownership until VirtualFree.
            if unsafe {
                UnmapViewOfFile2(
                    GetCurrentProcess(),
                    MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: base.as_ptr().cast(),
                    },
                    MEM_PRESERVE_PLACEHOLDER,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: either the original or restored placeholder is owned here.
        if unsafe { VirtualFree(base.as_ptr().cast(), 0, MEM_RELEASE) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = len;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = mapped;
        // SAFETY: the exact owned page range is not accessed again.
        if unsafe { libc::munmap(base.as_ptr().cast(), len) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
