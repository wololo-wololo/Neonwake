//! Fixed canonical section aliases, with a CPU phase mask independent of guest
//! permissions. Safe copies are checked; raw use requires a scoped unsafe call.
use crate::{Backing, Inner, Protection, failure, invalid, platform, poisoned};
use std::{
    io,
    ptr::NonNull,
    sync::{Arc, atomic::Ordering},
};
pub mod block;
mod os;

pub const MAX_REGIONS: usize = 4096;

#[derive(Clone)]
pub struct Region {
    pub address: usize,
    pub len: usize,
    pub offset: usize,
    pub backing: Backing,
    pub protection: Protection,
}

#[derive(Debug)]
pub struct Failure {
    pub primary: io::Error,
    pub cleanup: Vec<io::Error>,
}
impl From<io::Error> for Failure {
    fn from(primary: io::Error) -> Self {
        Self {
            primary,
            cleanup: Vec::new(),
        }
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "native mapping: {}; {} cleanup failures",
            self.primary,
            self.cleanup.len()
        )
    }
}
impl std::error::Error for Failure {}

struct Piece {
    base: NonNull<u8>,
    len: usize,
    mapped: bool,
}
// SAFETY: Piece owns the VA interval; moving metadata does not move bytes.
// NativeSpace controls every access and cleanup, and never lends a reference.
unsafe impl Send for Piece {}

#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub reservations: usize,
    pub splits: usize,
    pub mappings: usize,
    pub protections: usize,
    pub virtual_bytes: usize,
}

/// Owned exact mappings, initially inaccessible. Guest permissions never imply
/// executable host access. Drop is best-effort; `close` retains cleanup errors.
pub struct NativeSpace {
    regions: Vec<Region>,
    pieces: Vec<Piece>,
    owners: Vec<Arc<Inner>>,
    active: bool,
    failed: bool,
    counts: Counts,
}

impl NativeSpace {
    /// O(M log M) validation/order and O(M) OS operations/metadata, M <= 4096.
    /// Rejects collisions; only reservations created here can be replaced.
    pub fn new(mut regions: Vec<Region>) -> Result<Self, Failure> {
        if regions.is_empty() || regions.len() > MAX_REGIONS {
            return Err(invalid().into());
        }
        let page = platform::page_size();
        let granularity = platform::granularity();
        regions.sort_unstable_by_key(|r| r.address);
        let mut previous = 0;
        for r in &regions {
            let end = r.address.checked_add(r.len).ok_or_else(invalid)?;
            if r.address == 0
                || r.address < previous
                || r.len == 0
                || r.len > isize::MAX as usize
                || !r.address.is_multiple_of(page)
                || !r.len.is_multiple_of(page)
                || !r.offset.is_multiple_of(page)
                || r.offset
                    .checked_add(r.len)
                    .is_none_or(|n| n > r.backing.0.size)
            {
                return Err(invalid().into());
            }
            end.checked_add(granularity - 1).ok_or_else(invalid)?;
            previous = end;
        }
        let mut owners: Vec<_> = regions.iter().map(|r| r.backing.0.clone()).collect();
        owners.sort_unstable_by_key(Arc::as_ptr);
        owners.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let mut space = Self {
            regions,
            pieces: Vec::new(),
            owners,
            active: false,
            failed: false,
            counts: Counts::default(),
        };
        space
            .pieces
            .try_reserve_exact(space.regions.len() * 3)
            .map_err(|_| io::Error::other("native metadata capacity"))?;
        if let Err(primary) = space.place(granularity) {
            return Err(Failure {
                primary,
                cleanup: space.cleanup(),
            });
        }
        Ok(space)
    }

    fn place(&mut self, granularity: usize) -> io::Result<()> {
        let mut first = 0;
        while first < self.regions.len() {
            let start = self.regions[first].address / granularity * granularity;
            let mut end = (self.regions[first].address + self.regions[first].len)
                .next_multiple_of(granularity);
            let mut last = first + 1;
            while last < self.regions.len() && self.regions[last].address < end {
                end = (self.regions[last].address + self.regions[last].len)
                    .next_multiple_of(granularity);
                last += 1;
            }
            failure("native_reserve")?;
            let base = os::reserve(start, end - start)?;
            self.pieces.push(Piece {
                base,
                len: end - start,
                mapped: false,
            });
            self.counts.reservations += 1;
            self.counts.virtual_bytes += end - start;
            for index in first..last {
                let (address, len, offset) = {
                    let r = &self.regions[index];
                    (r.address, r.len, r.offset)
                };
                if self.pieces.last().expect("owned tail").base.as_ptr() as usize != address {
                    self.split_tail(address)?;
                }
                if address + len < end {
                    self.split_tail(address + len)?;
                }
                let p = self
                    .pieces
                    .iter_mut()
                    .rev()
                    .find(|p| p.base.as_ptr() as usize == address)
                    .expect("owned piece");
                failure("native_map")?;
                // SAFETY: split_tail made exactly this owned placeholder. All
                // offsets/extents were checked before the first OS mutation.
                unsafe { os::map(self.regions[index].backing.0.handle, p.base, len, offset) }?;
                p.mapped = true;
                self.counts.mappings += 1;
                failure("native_initial_mask")?;
                // SAFETY: this newly mapped, unpublished view has no users.
                // Map with RW maximum access, then revoke; a Windows view
                // initially mapped NOACCESS cannot later be upgraded to RW.
                unsafe { platform::protect(p.base, len, Protection::None) }?;
                self.counts.protections += 1;
            }
            first = last;
        }
        Ok(())
    }

    fn split_tail(&mut self, at: usize) -> io::Result<()> {
        let tail = self.pieces.last_mut().expect("owned tail");
        let start = tail.base.as_ptr() as usize;
        let first = at - start;
        failure("native_split")?;
        // SAFETY: at is a checked page boundary strictly inside the current
        // owned, still-unmapped reservation tail.
        unsafe { os::split(tail.base, first) }?;
        let rest = tail.len - first;
        tail.len = first;
        // The reservation is an OS VA envelope, not a Rust allocation. This
        // integer names the independently owned second placeholder after split.
        self.pieces.push(Piece {
            base: NonNull::new(at as *mut u8).expect("nonzero page"),
            len: rest,
            mapped: false,
        });
        self.counts.splits += 1;
        Ok(())
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }
    /// Lends access without allowing the owner to be replaced or moved out.
    pub fn borrow(&mut self) -> Borrow<'_> {
        Borrow(self)
    }

    /// Apply every guest permission, or revoke every alias. No callback/pointer
    /// may be running: raw access borrows this object exclusively until return.
    /// Failure poisons the space; callers must retain ownership until cleanup.
    pub fn set_active(&mut self, active: bool) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("native space failed"));
        }
        self.active = false;
        for r in &self.regions {
            let _guard = r.backing.0.lock.write().map_err(|_| poisoned())?;
            r.backing.0.check_native()?;
            self.failed = true;
            failure("native_protect")?;
            let p = if active {
                r.protection
            } else {
                Protection::None
            };
            let base = NonNull::new(r.address as *mut u8).expect("validated VA");
            // SAFETY: this exact section view is owned in pieces. The backing
            // lock and native gate exclude other alias access; &mut self excludes
            // raw scopes, and no Rust references exist into these section bytes.
            unsafe { platform::protect(base, r.len, p) }?;
            self.counts.protections += 1;
            self.failed = false;
        }
        self.active = active;
        Ok(())
    }

    fn region(&self, address: usize, len: usize, write: bool) -> io::Result<&Region> {
        if !self.active || self.failed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let end = address.checked_add(len).ok_or_else(invalid)?;
        let i = self.regions.partition_point(|r| r.address <= address);
        let r = i
            .checked_sub(1)
            .and_then(|i| self.regions.get(i))
            .ok_or_else(invalid)?;
        if end > r.address + r.len {
            return Err(invalid());
        }
        if r.protection == Protection::None || write && r.protection != Protection::ReadWrite {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(r)
    }

    pub fn read(&self, address: usize, out: &mut [u8]) -> io::Result<()> {
        let r = self.region(address, out.len(), false)?;
        let _guard = r.backing.0.lock.read().map_err(|_| poisoned())?;
        r.backing.0.check_native()?;
        // SAFETY: region proves the initialized canonical section extent and
        // readable phase. Lock+gate exclude mutation through every alias. Safe
        // clients cannot borrow guest bytes as out; both byte pointers align.
        unsafe { std::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), out.len()) };
        Ok(())
    }
    pub fn write(&self, address: usize, bytes: &[u8]) -> io::Result<()> {
        let r = self.region(address, bytes.len(), true)?;
        let _guard = r.backing.0.lock.write().map_err(|_| poisoned())?;
        r.backing.0.check_native()?;
        // SAFETY: region proves the whole writable canonical extent; exclusive
        // lock+gate exclude all alias accesses. No references into it are lent.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len()) };
        Ok(())
    }

    /// Access exact native pointers without holding locks across the callback.
    ///
    /// # Safety
    /// The callback may use only validated pointer extents, obey their access
    /// permissions, initialization/alignment and Rust aliasing/race rules. It
    /// must stop/join every pointer user before returning OR unwinding, and never
    /// use a pointer afterwards. No guest code may escape these ranges, modify
    /// host state, or unwind across a non-unwind ABI. Raw atomics must not race
    /// non-atomic accesses. Safe alias APIs return WouldBlock while this runs.
    pub unsafe fn with_pointers<R>(&mut self, f: impl FnOnce(&Pointers<'_>) -> R) -> io::Result<R> {
        if !self.active || self.failed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut held = Gates(Vec::with_capacity(self.owners.len()));
        for owner in &self.owners {
            let _guard = owner.lock.write().map_err(|_| poisoned())?;
            owner.check_native()?;
            owner.native.store(true, Ordering::Release);
            held.0.push(owner.clone());
        }
        // Gates retain backing owners. No lock spans f; the unsafe contract
        // excludes conflicting raw accesses and guarantees stop even on unwind.
        let result = f(&Pointers(self));
        drop(held);
        Ok(result)
    }

    fn cleanup(&mut self) -> Vec<io::Error> {
        let mut errors = Vec::new();
        for p in self.pieces.drain(..).rev() {
            let result = failure("native_release").and_then(|()| {
                // SAFETY: each piece is a distinct owned reservation or exact
                // section view. &mut self excludes raw scopes; no use follows.
                unsafe { os::release(p.base, p.len, p.mapped) }
            });
            if let Err(e) = result {
                errors.push(e);
            }
        }
        errors
    }
    pub fn close(mut self) -> Result<(), Failure> {
        let mut cleanup = self.cleanup();
        if cleanup.is_empty() {
            Ok(())
        } else {
            Err(Failure {
                primary: cleanup.remove(0),
                cleanup,
            })
        }
    }
}
impl Drop for NativeSpace {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Borrowed only inside `with_pointers`. Returning a pointer value is harmless;
/// dereferencing it after the callback violates that method's unsafe contract.
pub struct Pointers<'a>(&'a NativeSpace);
impl Pointers<'_> {
    pub fn pointer(&self, address: usize, len: usize, write: bool) -> io::Result<*mut u8> {
        self.0.region(address, len, write)?;
        Ok(address as *mut u8)
    }
}
pub(crate) struct Gates(pub(crate) Vec<Arc<Inner>>);
#[cfg(all(windows, target_arch = "x86_64"))]
impl Gates {
    pub(crate) fn acquire(regions: &[Region]) -> io::Result<Self> {
        let mut owners: Vec<_> = regions.iter().map(|r| r.backing.0.clone()).collect();
        owners.sort_unstable_by_key(Arc::as_ptr);
        owners.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let mut held = Self(Vec::with_capacity(owners.len()));
        for owner in owners {
            {
                let _guard = owner.lock.write().map_err(|_| poisoned())?;
                owner.check_native()?;
                owner.native.store(true, Ordering::Release);
            }
            held.0.push(owner);
        }
        Ok(held)
    }
}
impl Drop for Gates {
    fn drop(&mut self) {
        for owner in &self.0 {
            let _guard = owner.lock.write().unwrap_or_else(|p| p.into_inner());
            owner.native.store(false, Ordering::Release);
        }
    }
}

/// A borrowed native phase; it cannot change phase, move the views or close them.
pub struct Borrow<'a>(&'a mut NativeSpace);
impl Borrow<'_> {
    pub fn read(&self, address: usize, out: &mut [u8]) -> io::Result<()> {
        self.0.read(address, out)
    }
    pub fn write(&self, address: usize, bytes: &[u8]) -> io::Result<()> {
        self.0.write(address, bytes)
    }
    pub fn counts(&self) -> Counts {
        self.0.counts()
    }
    /// # Safety
    /// Every obligation of [`NativeSpace::with_pointers`] applies: obey bounds,
    /// permissions, alignment and alias/race rules, and stop all pointer users
    /// before returning or unwinding. No pointer may be used afterwards.
    pub unsafe fn with_pointers<R>(&mut self, f: impl FnOnce(&Pointers<'_>) -> R) -> io::Result<R> {
        // SAFETY: this method requires exactly the delegated callback contract.
        unsafe { self.0.with_pointers(f) }
    }
}
