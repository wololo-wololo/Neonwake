//! Owned shared mappings. All access to aliases is serialized by their backing.
use std::{
    io,
    ptr::NonNull,
    sync::{Arc, Mutex},
};

pub mod fault;
mod platform;
#[cfg(test)]
mod tests;

fn failure(point: &str) -> io::Result<()> {
    #[cfg(test)]
    if tests::FAIL.with(|f| f.get() == point) {
        return Err(io::Error::other("injected host failure"));
    }
    let _ = point;
    Ok(())
}
fn count(backings: isize, views: isize) {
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

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidInput)
}
fn poisoned() -> io::Error {
    io::Error::other("host backing lock poisoned")
}

struct Inner {
    handle: platform::Handle,
    closed: bool,
    lock: Mutex<()>,
    size: usize,
}

// SAFETY: the handle is owned, immutable until final drop, and aliases serialize
// memory access using lock. It is not a Rust reference to the mapped bytes.
unsafe impl Send for Inner {}
// SAFETY: same ownership and serialization invariant as Send.
unsafe impl Sync for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        if !self.closed {
            let _ = platform::close(self.handle);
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
            let _ = platform::close(handle);
            return Err(e);
        }
        count(1, 0);
        Ok(Self(Arc::new(Inner {
            handle,
            closed: false,
            lock: Mutex::new(()),
            size,
        })))
    }

    /// Maps the whole backing at a host-selected address. Logical subranges and
    /// biases are enforced by the memory service, so no unaligned OS offset occurs.
    pub fn view(&self, protection: Protection) -> io::Result<View> {
        failure("map")?;
        let ptr = platform::map(self.0.handle, self.0.size)?;
        count(0, 1);
        let mut view = View {
            owner: self.0.clone(),
            ptr,
            protection: Protection::ReadWrite,
            closed: false,
        };
        view.protect(protection)?;
        Ok(view)
    }
    /// Consumes this owner. Other clones/views must be released first.
    /// A failed OS close is reported and never retried (Linux fd reuse/EINTR).
    pub fn close(self) -> io::Result<()> {
        let mut inner =
            Arc::try_unwrap(self.0).map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        inner.closed = true;
        count(-1, 0);
        platform::close(inner.handle)
    }
    pub fn rounded_bytes(&self) -> usize {
        self.0.size.div_ceil(page_size()) * page_size()
    }
}

pub struct View {
    owner: Arc<Inner>,
    ptr: NonNull<u8>,
    protection: Protection,
    closed: bool,
}

// SAFETY: moving a view does not move its allocation; all alias access uses the
// shared backing lock, and protection changes require exclusive access to View.
unsafe impl Send for View {}
// SAFETY: shared methods serialize raw memory access across every alias.
unsafe impl Sync for View {}

impl View {
    fn check(&self, offset: usize, len: usize, write: bool) -> io::Result<()> {
        if offset
            .checked_add(len)
            .is_none_or(|end| end > self.owner.size)
        {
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
        let _guard = self.owner.lock.lock().map_err(|_| poisoned())?;
        // SAFETY: bounds/protection checked, live view owns backing, shared lock
        // excludes alias writers/native access. out cannot safely alias this mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr.as_ptr().add(offset),
                out.as_mut_ptr(),
                out.len(),
            );
        }
        Ok(())
    }

    pub fn write(&self, offset: usize, input: &[u8]) -> io::Result<()> {
        self.check(offset, input.len(), true)?;
        let _guard = self.owner.lock.lock().map_err(|_| poisoned())?;
        // SAFETY: checked writable extent; shared backing lock excludes every alias.
        unsafe {
            std::ptr::copy_nonoverlapping(
                input.as_ptr(),
                self.ptr.as_ptr().add(offset),
                input.len(),
            );
        }
        Ok(())
    }

    pub fn protect(&mut self, protection: Protection) -> io::Result<()> {
        let _guard = self.owner.lock.lock().map_err(|_| poisoned())?;
        failure("protect")?;
        platform::protect(self.ptr, self.owner.size, protection)?;
        self.protection = protection;
        Ok(())
    }
    /// Reports unmap failure; Drop retries a failed unmap once as best-effort cleanup.
    pub fn close(mut self) -> io::Result<()> {
        platform::unmap(self.ptr, self.owner.size)?;
        self.closed = true;
        count(0, -1);
        Ok(())
    }

    /// Run synchronous native access while excluding safe access through aliases.
    ///
    /// # Safety
    /// The callback must obey protection/bounds, not create conflicting Rust
    /// references, and stop all pointer use (including spawned workers) before it
    /// returns. It must not reenter any view of this backing. Pointer escape for
    /// later execution is forbidden, even if the pointer value is returned.
    pub unsafe fn with_pointer<R>(&self, f: impl FnOnce(*mut u8, usize) -> R) -> io::Result<R> {
        let _guard = self.owner.lock.lock().map_err(|_| poisoned())?;
        Ok(f(self.ptr.as_ptr(), self.owner.size))
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if !self.closed {
            let _ = platform::unmap(self.ptr, self.owner.size);
            count(0, -1);
        }
    }
}
