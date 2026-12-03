//! Checked CPU ownership independent of which alias is used.
use super::*;

/// Bound metadata before collecting mapping entries or backing reservations.
pub const MAX_CPU_EPOCH_MAPPINGS: usize = 4096;

struct Held {
    backing: Arc<Backing>,
    write: bool,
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
        })
    }
}

impl CpuEpoch {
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
        let result = shared(&e.view).and_then(|view| view.read(offset, out));
        if result.is_err() {
            self.fail();
        }
        result
    }

    /// Copy to canonical storage. Its published version changes only on seal.
    pub fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        let (e, offset) = self.resolve(address, bytes.len(), true)?;
        let result = shared(&e.view).and_then(|view| view.write(offset, bytes));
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

    // Admission closure must wake every waiter even if an earlier mutex is
    // poisoned. Only closure flags/notifications are touched under poison; the
    // affected memory remains unusable. Call without backing/view guards.
    fn close_admission(&self) {
        let mut space = self
            .memory
            .0
            .space
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        space.closing = true;
        self.memory.0.closing.store(true, Ordering::Release);
        for b in space.backings.values() {
            let _guard = b.access.lock();
            b.wake_all();
        }
    }
    fn fail(&mut self) {
        self.failed = true;
        self.close_admission();
    }
}
impl Drop for CpuEpoch {
    fn drop(&mut self) {
        if !self.sealed {
            self.close_admission();
            for h in &self.held {
                let _ = h.backing.release(!h.write, false);
            }
        }
    }
}

#[cfg(test)]
mod tests;
