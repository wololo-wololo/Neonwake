//! Owned shared mappings. Reads of a backing can overlap, through any alias.
//! Writes, protection changes and native access are exclusive. On Windows it
//! also owns executable memory (`exec`) and the fatal fault policy (`fault`).
use std::{
    io,
    ptr::NonNull,
    sync::{Arc, RwLock},
};

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod entropy;
#[cfg(windows)]
pub mod evidence;
#[cfg(windows)]
pub mod exec;
pub mod fault;
#[cfg(feature = "fault-injection")]
pub mod fault_injection;
pub mod native;
mod platform;
#[cfg(test)]
mod tests;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod worker;
#[cfg(windows)]
pub mod xinput;

fn failure(point: &str) -> io::Result<()> {
    #[cfg(feature = "fault-injection")]
    fault_injection::check(point)?;
    #[cfg(test)]
    if tests::FAIL.with(|f| f.get() == point) {
        return Err(io::Error::other("injected host failure"));
    }
    let _ = point;
    Ok(())
}
fn count(backings: isize, views: isize) {
    #[cfg(feature = "fault-injection")]
    fault_injection::count(backings, views);
    #[cfg(test)]
    tests::LIVE.with(|c| {
        let old = c.get();
        c.set((old.0 + backings, old.1 + views));
    });
    let _ = (backings, views);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    None,
    Read,
    ReadWrite,
}

pub fn page_size() -> usize {
    platform::page_size()
}
/// Whole host pages covering `bytes`. Backings and windows are at most
/// `isize::MAX` bytes, so rounding them cannot overflow; callers sizing a future
/// backing must apply the same bound first.
pub fn page_rounded(bytes: usize) -> usize {
    bytes.next_multiple_of(page_size())
}

/// Rounded host window for a future shared view. No mapping or allocation.
/// Includes the prefix required by the platform's mapping-offset granularity.
pub fn view_cost(offset: usize, len: usize) -> io::Result<usize> {
    if len == 0
        || offset
            .checked_add(len)
            .is_none_or(|end| end > isize::MAX as usize)
    {
        return Err(invalid());
    }
    Ok(page_rounded(offset % platform::granularity() + len))
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidInput)
}
fn poisoned() -> io::Error {
    io::Error::other("host backing lock poisoned")
}

struct Inner {
    // Safety invariant: if `closed` is false, this is a live handle from
    // `platform::create(size)` that is owned only by this value.
    handle: platform::Handle,
    closed: bool,
    lock: RwLock<()>,
    native: std::sync::atomic::AtomicBool,
    size: usize,
}

impl Inner {
    // Called while holding lock: native gate acquisition uses its write side.
    fn check_native(&self) -> io::Result<()> {
        if self.native.load(std::sync::atomic::Ordering::Acquire) {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }
}

// SAFETY: the handle is owned and immutable until final drop. Aliases share
// `lock` to read the memory, and hold it exclusively for anything else. It is
// not a Rust reference to the mapped bytes.
unsafe impl Send for Inner {}
// SAFETY: same ownership and locking invariant as Send.
unsafe impl Sync for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        if !self.closed {
            // SAFETY: by the field invariant, the handle is live and owned. This
            // is its last use, as `self` is being dropped.
            let _ = unsafe { platform::close(self.handle) };
            count(-1, 0);
        }
    }
}

#[derive(Clone)]
pub struct Backing(Arc<Inner>);

impl Backing {
    pub fn new(size: usize) -> io::Result<Self> {
        if size == 0 || size > isize::MAX as usize {
            return Err(invalid());
        }
        // Validate rounding even though the OS performs its own rounding.
        size.checked_add(page_size() - 1).ok_or_else(invalid)?;
        failure("create")?;
        let handle = platform::create(size)?;
        if let Err(e) = failure("after_create") {
            // SAFETY: the handle was just created, is owned only by this function
            // and is not used again.
            let _ = unsafe { platform::close(handle) };
            return Err(e);
        }
        count(1, 0);
        Ok(Self(Arc::new(Inner {
            handle,
            closed: false,
            lock: RwLock::new(()),
            native: std::sync::atomic::AtomicBool::new(false),
            size,
        })))
    }

    /// Maps `len` bytes of the backing from `offset` at a host-selected address.
    /// View offsets are relative to `offset`. Only the OS-aligned window that
    /// holds the range is mapped, so the cost doesn't grow with the backing.
    pub fn view(&self, offset: usize, len: usize, protection: Protection) -> io::Result<View> {
        if len == 0 || offset.checked_add(len).is_none_or(|end| end > self.0.size) {
            return Err(invalid());
        }
        let bias = offset % platform::granularity();
        let window = bias + len;
        failure("map")?;
        // SAFETY: `&self` keeps `Inner` alive, so `closed` is false and the handle
        // is live. `offset - bias` is a multiple of the granularity. `window` is not
        // zero, and the window ends at `offset + len`, which was checked above.
        let base = unsafe { platform::map(self.0.handle, offset - bias, window) }?;
        count(0, 1);
        let mut view = View {
            owner: self.0.clone(),
            base,
            window,
            bias,
            len,
            protection: Protection::ReadWrite,
            closed: false,
        };
        // `platform::map` guarantees a readable and writable mapping, which
        // the `protection` invariant needs. Setting that again would make the
        // OS go through every page.
        if protection != Protection::ReadWrite {
            view.protect(protection)?;
        }
        Ok(view)
    }
    /// Maps `len` bytes from `offset` for a device to import by address
    /// (`VK_EXT_external_memory_host`). The window is a separate mapping, so
    /// no alias's unmap or protection change can invalidate it, and safe code
    /// can neither change its protection nor write through it.
    ///
    /// The OS mapping is readable and writable: a driver may pin the pages for
    /// writing, and one measured driver rejects importing read-only pages (see
    /// `docs/HOST_MEMORY_IMPORT.md`). O(1) plus the OS mapping.
    pub fn host_window(&self, offset: usize, len: usize) -> io::Result<HostWindow> {
        failure("host_window")?;
        Ok(HostWindow(self.view(offset, len, Protection::ReadWrite)?))
    }
    /// Consumes this owner. Other clones/views must be released first.
    /// A failed OS close is reported and never retried (Linux fd reuse/EINTR).
    pub fn close(self) -> io::Result<()> {
        let mut inner =
            Arc::try_unwrap(self.0).map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        inner.closed = true;
        count(-1, 0);
        failure("close")?;
        // SAFETY: `try_unwrap` gave this function the only owner, so the handle
        // was live and owned. Setting `closed` stops `Drop` from using it again.
        unsafe { platform::close(inner.handle) }
    }
    pub fn rounded_bytes(&self) -> usize {
        page_rounded(self.0.size)
    }
}

pub struct View {
    owner: Arc<Inner>,
    // Safety invariant: if `closed` is false, `base` and `window` are exactly
    // those of a live mapping from `platform::map` that only this value owns.
    base: NonNull<u8>,
    window: usize,
    // Safety invariant: `bias + len == window`.
    bias: usize,
    len: usize,
    // Safety invariant: the mapping allows at least this access. It is `None`
    // when a failed change has left the real access unknown.
    protection: Protection,
    closed: bool,
}

// SAFETY: moving a view does not move its allocation; all alias access uses the
// lock that every view of the backing shares, and protection changes require
// exclusive access to View.
unsafe impl Send for View {}
// SAFETY: shared methods use the backing lock for raw memory access. Across
// every alias, only reads can overlap, and they don't conflict.
unsafe impl Sync for View {}

impl View {
    /// Size of the mapped window in host memory, in whole pages.
    pub fn mapped_bytes(&self) -> usize {
        page_rounded(self.window)
    }

    /// Points to `offset` in the view's range, without accessing it.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `offset` is at most `self.len`.
    ///
    /// The result points into the view's mapping, or one past its window.
    unsafe fn at(&self, offset: usize) -> *mut u8 {
        // SAFETY: `add` needs an in-bounds offset that fits in `isize`. `self` is
        // not closed, so `base` is the start of a live mapping of `window` bytes,
        // and `bias + offset <= bias + len == window`. `window` is at most the
        // backing size, which `Backing::new` limits to `isize::MAX`.
        unsafe { self.base.as_ptr().add(self.bias + offset) }
    }

    fn check(&self, offset: usize, len: usize, write: bool) -> io::Result<()> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(invalid());
        }
        if self.protection == Protection::None
            || (write && self.protection != Protection::ReadWrite)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub fn read(&self, offset: usize, out: &mut [u8]) -> io::Result<()> {
        self.check(offset, out.len(), false)?;
        let _guard = self.owner.lock.read().map_err(|_| poisoned())?;
        self.owner.check_native()?;
        // SAFETY: `check` proved that `offset` and the range are within `len`.
        let source = unsafe { self.at(offset) };
        // SAFETY: the source is live, in bounds and readable, as `check` proved.
        // Holding the backing lock, even shared, excludes writes, protection
        // changes and native access through every alias. Other reads don't
        // conflict. `out` is
        // exclusively borrowed and cannot overlap the mapping, as safe code never
        // gets references into it. `u8` needs no alignment.
        unsafe { std::ptr::copy_nonoverlapping(source, out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    pub fn write(&self, offset: usize, input: &[u8]) -> io::Result<()> {
        self.check(offset, input.len(), true)?;
        let _guard = self.owner.lock.write().map_err(|_| poisoned())?;
        self.owner.check_native()?;
        // SAFETY: `check` proved that `offset` and the range are within `len`.
        let target = unsafe { self.at(offset) };
        // SAFETY: as in `read`. `check` also proved that the target is writable,
        // and holding the lock exclusively excludes other access through every
        // alias.
        unsafe { std::ptr::copy_nonoverlapping(input.as_ptr(), target, input.len()) };
        Ok(())
    }

    /// If the OS call fails, some pages may already have changed. The view then
    /// allows no access until a later change succeeds.
    pub fn protect(&mut self, protection: Protection) -> io::Result<()> {
        let _guard = self.owner.lock.write().map_err(|_| poisoned())?;
        self.owner.check_native()?;
        failure("protect")?;
        self.protection = Protection::None;
        failure("protect_call")?;
        // SAFETY: by the field invariants, this is the whole live mapping.
        // `&mut self` and the exclusive backing lock exclude other access. Later
        // access is checked against `self.protection`, which is `None` unless
        // this succeeds.
        unsafe { platform::protect(self.base, self.window, protection) }?;
        self.protection = protection;
        Ok(())
    }
    /// The access this view allows, which is `None` after a failed change.
    pub fn protection(&self) -> Protection {
        self.protection
    }
    /// Unmaps the view and reports any failure. Either way, the mapping is never
    /// used or unmapped again. If unmapping fails, it is deliberately leaked.
    pub fn close(mut self) -> io::Result<()> {
        // SAFETY: this consumes `self`, and `Drop` only calls `unmap` again,
        // which then does nothing.
        unsafe { self.unmap() }
    }

    /// Unmaps the view. Does nothing if this was already called.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the view is never accessed again, even if
    /// this fails. Only dropping it or calling this again is allowed.
    unsafe fn unmap(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        count(0, -1);
        failure("unmap")?;
        // SAFETY: `closed` was false, so this value owned this live mapping, and
        // `&mut self` excludes other use now. This function's precondition
        // excludes later use. Setting `closed` first means that it is unmapped
        // at most once, even if this fails.
        unsafe { platform::unmap(self.base, self.window) }
    }

    /// Run synchronous native access while excluding safe access through aliases.
    ///
    /// # Safety
    /// The callback must obey protection/bounds, not create conflicting Rust
    /// references, and stop all pointer use (including spawned workers) before it
    /// returns. It must not reenter any view of this backing. Pointer escape for
    /// later execution is forbidden, even if the pointer value is returned.
    pub unsafe fn with_pointer<R>(&self, f: impl FnOnce(*mut u8, usize) -> R) -> io::Result<R> {
        let _guard = self.owner.lock.write().map_err(|_| poisoned())?;
        self.owner.check_native()?;
        // SAFETY: 0 is at most `len`.
        let start = unsafe { self.at(0) };
        Ok(f(start, self.len))
    }
}

/// A mapping of a backing range whose address a device imports.
///
/// This type never dereferences [`Self::address`] and offers no write. Its
/// holder must keep it alive until no imported device memory uses the address
/// any more, and must exclude writes through every alias while the device
/// reads. Dropping it unmaps it.
pub struct HostWindow(View);

impl HostWindow {
    /// The first byte of the window, readable for [`Self::len`] bytes while
    /// `self` lives. On Windows it is a multiple of the 64 KiB allocation
    /// granularity plus the offset's remainder modulo it; on Linux, of the page.
    pub fn address(&self) -> NonNull<u8> {
        // SAFETY: `at` needs an offset of at most `len`, and 0 is. Its result
        // points into the view's live mapping, which is never null.
        unsafe { NonNull::new_unchecked(self.0.at(0)) }
    }
    pub fn len(&self) -> usize {
        self.0.len
    }
    /// Never true: views are not empty.
    pub fn is_empty(&self) -> bool {
        false
    }
    /// Unmaps the window and reports any OS failure. It is leaked on failure.
    pub fn close(self) -> io::Result<()> {
        self.0.close()
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: `self` is being dropped, so it can't be accessed again.
        let _ = unsafe { self.unmap() };
    }
}
