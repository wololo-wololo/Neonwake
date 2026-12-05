//! Checked CPU ownership independent of which alias is used.
use super::*;

/// Bound metadata before collecting mapping entries or backing reservations.
pub const MAX_CPU_EPOCH_MAPPINGS: usize = 4096;

struct Held {
    backing: Arc<Backing>,
    write: bool,
}

/// Inaccessible native aliases retained between CPU phases. No byte or pointer
/// access is exposed; only a fresh CpuEpoch of this same frozen table can attach.
pub struct NativeMappings {
    memory: Memory,
    snapshot: Arc<MappingSnapshot>,
    space: Option<Box<nw_host::native::NativeSpace>>,
}
pub struct CpuSeal {
    pub versions: Vec<(BackingId, u64)>,
    pub native: Option<NativeMappings>,
}
impl NativeMappings {
    pub fn counts(&self) -> Option<nw_host::native::Counts> {
        self.space.as_ref().map(|s| s.counts())
    }
    pub fn close(mut self) -> Result<(), Error> {
        if let Some(space) = self.space.take()
            && let Err(e) = (*space).close()
        {
            self.memory.close_admission();
            return Err(self.memory.record_native_failure(e));
        }
        Ok(())
    }
}
impl Drop for NativeMappings {
    fn drop(&mut self) {
        if let Some(space) = self.space.take()
            && let Err(e) = (*space).close()
        {
            self.memory.close_admission();
            self.memory.record_native_failure(e);
        }
    }
}

/// Exclusive checked CPU phase for writable backings, shared for read-only ones.
///
/// No pointer or reference into guest storage escapes. Writes modify canonical
/// bytes in place; `seal` publishes one version per writable backing. Dropping
/// without sealing closes the session before releasing ownership. Forgetting
/// this value retains ownership. This is not a native execution capability.
#[must_use = "an unsealed CPU epoch closes memory admission when dropped"]
pub struct CpuEpoch {
    memory: Memory,
    snapshot: Arc<MappingSnapshot>,
    identity: u64,
    entries: Vec<Arc<Entry>>,
    held: Vec<Held>,
    versions: Vec<(BackingId, u64)>,
    failed: bool,
    sealed: bool,
    native: Option<Box<nw_host::native::NativeSpace>>,
}

impl Memory {
    /// Reserve all accessible backings of this memory's frozen table, or none.
    /// Short metadata locks may contend; conflicting byte owners return Busy.
    /// O(M log M + B) time and O(M+B) metadata for M mappings / B backings.
    pub fn begin_cpu_epoch(&self, snapshot: &Arc<MappingSnapshot>) -> Result<CpuEpoch, Error> {
        if !Arc::ptr_eq(&self.0, &snapshot.memory().0) {
            return Err(Error::StaleMapping);
        }
        let count = snapshot.entries().len();
        if count > MAX_CPU_EPOCH_MAPPINGS {
            return Err(Error::Capacity);
        }
        let mut entries = Vec::new();
        let mut held = Vec::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| Error::Capacity)?;
        held.try_reserve_exact(count).map_err(|_| Error::Capacity)?;
        let identity = fresh()?;
        let space = lock(&self.0.space)?;
        if space.closing {
            return Err(Error::Shutdown);
        }
        for info in snapshot.entries() {
            let entry = Self::entry(&space, info.mapping)?;
            if info.protection != Protection::None {
                held.push(Held {
                    backing: entry.backing.clone(),
                    write: info.protection == Protection::ReadWrite,
                });
            }
            entries.push(entry);
        }
        held.sort_unstable_by_key(|h| h.backing.id);
        held.dedup_by(|later, first| {
            if later.backing.id != first.backing.id {
                return false;
            }
            first.write |= later.write;
            true
        });
        let mut versions = Vec::new();
        let mut guards = Vec::new();
        versions
            .try_reserve_exact(held.len())
            .map_err(|_| Error::Capacity)?;
        guards
            .try_reserve_exact(held.len())
            .map_err(|_| Error::Capacity)?;
        for h in &held {
            let a = lock(&h.backing.access)?;
            if a.blocks_reads() || (h.write && a.readers != 0) {
                return Err(Error::Busy);
            }
            if h.write {
                versions.push((
                    h.backing.id,
                    a.version.checked_add(1).ok_or(Error::Overflow)?,
                ));
            } else {
                a.readers.checked_add(1).ok_or(Error::Capacity)?;
            }
            guards.push(a);
        }
        // All fallible work precedes the first reservation.
        for (h, a) in held.iter().zip(&mut guards) {
            if h.write {
                a.writer = true;
            } else {
                a.readers += 1;
                h.backing.wake_next(a);
            }
        }
        drop(guards);
        drop(space);
        Ok(CpuEpoch {
            memory: self.clone(),
            snapshot: snapshot.clone(),
            identity,
            entries,
            held,
            versions,
            failed: false,
            sealed: false,
            native: None,
        })
    }
}

impl CpuEpoch {
    /// Run one verified native block while this epoch retains canonical CPU
    /// ownership. No backing handle or native pointer escapes to the caller.
    /// Remote mappings are NX; only the block owner's derived cache is RX.
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn run_native_block(
        &mut self,
        process: &mut nw_host::worker::native::BlockProcess,
        block: &nw_host::native::block::Block,
        registers: nw_host::worker::native::Registers,
        timeout: std::time::Duration,
    ) -> Result<nw_host::worker::native::Registers, Error> {
        if self.failed || self.memory.0.closing.load(Ordering::Acquire) {
            return Err(Error::Shutdown);
        }
        let mut regions = Vec::with_capacity(1);
        if let Some(access) = block
            .access(&registers.gpr)
            .map_err(|_| Error::InvalidOperation)?
        {
            let (entry, relative) =
                self.resolve(GuestVa(access.address), access.len, access.write)?;
            let Storage::Host(backing) = &entry.backing.storage else {
                return Err(Error::InvalidOperation);
            };
            // Only the one validated operand's pages are exposed, and only for
            // this block. Logical bounds above exclude OS page padding. This
            // avoids retaining freed views across any coordinator park path.
            let page = nw_host::page_size();
            let address = usize::try_from(access.address).map_err(|_| Error::Overflow)?;
            let offset = entry.offset.checked_add(relative).ok_or(Error::Overflow)?;
            if offset % page != address % page {
                return Err(Error::InvalidOperation);
            }
            let prefix = address % page;
            regions.push(nw_host::native::Region {
                address: address - prefix,
                len: (prefix + access.len).next_multiple_of(page),
                offset: offset - prefix,
                backing: backing.clone(),
                protection: if access.write {
                    nw_host::Protection::ReadWrite
                } else {
                    nw_host::Protection::Read
                },
            });
        }
        match process.run(self.snapshot.version(), &regions, block, registers, timeout) {
            Ok(registers) => Ok(registers),
            Err(error) => {
                self.fail();
                Err(host(error))
            }
        }
    }
    pub fn native_counts(&self) -> Option<nw_host::native::Counts> {
        self.native.as_ref().map(|s| s.counts())
    }
    pub fn attach_native(&mut self, mut mappings: NativeMappings) -> Result<(), Error> {
        if self.native.is_some()
            || !self.memory.same_address_space(&mappings.memory)
            || self.snapshot.version() != mappings.snapshot.version()
        {
            return Err(Error::StaleMapping);
        }
        self.native = mappings.space.take();
        if let Err(e) = self
            .native
            .as_mut()
            .ok_or(Error::InvalidOperation)?
            .set_active(true)
        {
            self.fail();
            return Err(self.memory.record_native_failure(e.into()));
        }
        Ok(())
    }

    /// Revoke aliases, retain their VA reservations, and publish the CPU epoch.
    /// Services and GPU phases cannot reuse these addresses; reattachment needs
    /// fresh canonical byte ownership. No pointer access exists while retained.
    pub fn seal_retaining_native(mut self) -> Result<CpuSeal, Error> {
        if self.failed {
            return Err(Error::Shutdown);
        }
        if let Some(space) = &mut self.native
            && let Err(e) = space.set_active(false)
        {
            self.fail();
            return Err(self.memory.record_native_failure(e.into()));
        }
        let native = self.native.take().map(|space| NativeMappings {
            memory: self.memory.clone(),
            snapshot: self.snapshot.clone(),
            space: Some(space),
        });
        let versions = self.seal()?;
        Ok(CpuSeal { versions, native })
    }
    /// Add exact fixed-address section aliases. CPU ownership is already held;
    /// all aliases activate before a native operation can be requested. Model
    /// storage and unrepresentable layouts reject. Failure closes this epoch.
    pub fn enable_native(&mut self) -> Result<(), Error> {
        if self.native.is_some() || self.failed {
            return Err(Error::InvalidOperation);
        }
        let plan =
            crate::native_plan::NativePagePlan::new(&self.snapshot, nw_host::page_size() as u64)
                .map_err(|_| Error::InvalidOperation)?;
        let mut regions = Vec::new();
        regions
            .try_reserve_exact(plan.regions().len())
            .map_err(|_| Error::Capacity)?;
        for region in plan.regions() {
            let h = self
                .held
                .binary_search_by_key(&region.backing, |h| h.backing.id)
                .map_err(|_| Error::UnknownBacking)?;
            let Storage::Host(backing) = &self.held[h].backing.storage else {
                return Err(Error::InvalidOperation);
            };
            regions.push(nw_host::native::Region {
                address: usize::try_from(region.range.start().0).map_err(|_| Error::Overflow)?,
                len: usize::try_from(region.range.len()).map_err(|_| Error::Overflow)?,
                offset: usize::try_from(region.offset).map_err(|_| Error::Overflow)?,
                backing: backing.clone(),
                protection: region.protection.host(),
            });
        }
        let space = match nw_host::native::NativeSpace::new(regions) {
            Ok(space) => space,
            Err(e) => {
                self.fail();
                return Err(self.memory.record_native_failure(e));
            }
        };
        self.native = Some(Box::new(space));
        if let Err(e) = self.native.as_mut().expect("installed").set_active(true) {
            self.fail();
            return Err(self.memory.record_native_failure(e.into()));
        }
        Ok(())
    }

    /// Borrow the concrete native capability of this epoch. Its pointer callback
    /// remains unsafe in nw-host, including no use after return/unwind. Safe
    /// callers only get checked synchronous copies. No capability survives a
    /// seal or remap. Forgetting the epoch retains its reservations and views.
    pub fn native_space(&mut self) -> Result<nw_host::native::Borrow<'_>, Error> {
        if self.failed || self.memory.0.closing.load(Ordering::Acquire) {
            return Err(Error::Shutdown);
        }
        self.native
            .as_mut()
            .map(|n| n.borrow())
            .ok_or(Error::InvalidOperation)
    }
    pub fn identity(&self) -> u64 {
        self.identity
    }
    pub fn mapping_epoch(&self) -> u64 {
        self.snapshot.version()
    }
    pub fn backing_count(&self) -> usize {
        self.held.len()
    }

    fn resolve(&self, address: GuestVa, len: usize, write: bool) -> Result<(&Entry, usize), Error> {
        if self.failed || self.memory.0.closing.load(Ordering::Acquire) {
            return Err(Error::Shutdown);
        }
        let range = ByteRange::new(address, u64::try_from(len).map_err(|_| Error::Overflow)?)?;
        let index = self
            .entries
            .partition_point(|e| e.mapping.range.start <= address);
        let e = index
            .checked_sub(1)
            .and_then(|i| self.entries.get(i))
            .ok_or(Error::OutOfBounds)?;
        if !e.mapping.range.contains(range) {
            return Err(Error::OutOfBounds);
        }
        let p = e.protection.load(Ordering::Acquire);
        if p == 0 || (write && p != Protection::ReadWrite as u8) {
            return Err(Error::Permission);
        }
        Ok((e, (address.0 - e.mapping.range.start.0) as usize))
    }

    /// Validate one complete mapping extent, without copying or allocating.
    /// Cross-mapping operations reject before any bytes are touched.
    pub fn check(&self, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        self.resolve(address, len, write).map(|_| ())
    }

    pub fn read(&mut self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        let (e, offset) = self.resolve(address, out.len(), false)?;
        let result = match &self.native {
            Some(native) => native.read(address.0 as usize, out).map_err(host),
            None => shared(&e.view).and_then(|view| view.read(offset, out)),
        };
        if result.is_err() {
            self.fail();
        }
        result
    }

    /// Copy to canonical storage. Its published version changes only on seal.
    pub fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        let (e, offset) = self.resolve(address, bytes.len(), true)?;
        let result = match &self.native {
            Some(native) => native.write(address.0 as usize, bytes).map_err(host),
            None => shared(&e.view).and_then(|view| view.write(offset, bytes)),
        };
        if result.is_err() {
            self.fail();
        }
        result
    }

    /// Publish once per writable backing and release ownership. A clean shutdown
    /// can drain an existing epoch; an epoch with a failed copy cannot seal.
    /// Consuming self proves checked copies have finished, not native quiescence.
    pub fn seal(mut self) -> Result<Vec<(BackingId, u64)>, Error> {
        if self.failed {
            return Err(Error::Shutdown);
        }
        // &mut/consuming authority and the host callback contract prove all raw
        // users stopped, including on unwind. Revoke every native alias before
        // releasing canonical ownership. Failed revocation quarantines on Drop.
        if let Some(native) = &mut self.native
            && let Err(e) = native.set_active(false)
        {
            self.fail();
            return Err(self.memory.record_native_failure(e.into()));
        }
        if let Some(native) = self.native.take()
            && let Err(e) = (*native).close()
        {
            self.fail();
            return Err(self.memory.record_native_failure(e));
        }
        let mut guards = Vec::new();
        guards
            .try_reserve_exact(self.held.len())
            .map_err(|_| Error::Capacity)?;
        let mut next = self.versions.iter();
        for h in &self.held {
            let a = lock(&h.backing.access)?;
            if h.write {
                let &(id, version) = next.next().ok_or(Error::InvalidOperation)?;
                if id != h.backing.id || !a.writer || a.version.checked_add(1) != Some(version) {
                    return Err(Error::Conflict);
                }
            }
            guards.push(a);
        }
        // All versions are checked before changing any, while every owner is held.
        let mut next = self.versions.iter();
        for (h, a) in self.held.iter().zip(&mut guards) {
            if h.write {
                a.version = next.next().expect("preflighted writable version").1;
                a.writer = false;
            } else {
                a.readers -= 1;
            }
        }
        for (h, a) in self.held.iter().zip(&mut guards) {
            h.backing.wake_next(a);
        }
        self.sealed = true;
        drop(guards);
        Ok(std::mem::take(&mut self.versions))
    }

    fn fail(&mut self) {
        self.failed = true;
        self.memory.close_admission();
    }
}
impl Drop for CpuEpoch {
    fn drop(&mut self) {
        if !self.sealed {
            self.memory.close_admission();
            if let Some(native) = self.native.take() {
                // Native failure is terminal. Retain views, topology and byte
                // reservations instead of claiming unknown alias masks retired.
                std::mem::forget(native);
                std::mem::forget(self.snapshot.clone());
                std::mem::forget(std::mem::take(&mut self.held));
                return;
            }
            for h in &self.held {
                let _ = h.backing.release(!h.write, false);
            }
        }
    }
}

#[cfg(test)]
mod tests;
