use super::*;

/// Immutable translation metadata. This does not grant access to backing bytes.
#[derive(Clone, Copy, Debug)]
pub struct MappingInfo {
    pub mapping: Mapping,
    pub backing: BackingId,
    pub offset: usize,
    pub protection: Protection,
}

/// Pins the complete address table, including holes and permissions. Byte access
/// still requires leases/publications. No metadata lock is retained across calls.
pub struct MappingSnapshot {
    memory: Memory,
    version: u64,
    entries: Vec<MappingInfo>,
}
impl MappingSnapshot {
    pub(super) fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn version(&self) -> u64 {
        self.version
    }
    pub fn entries(&self) -> &[MappingInfo] {
        &self.entries
    }

    /// Resolve the mapping containing one guest byte. This grants no byte access.
    pub fn mapping_at(&self, address: GuestVa) -> Result<&MappingInfo, Error> {
        let index = self
            .entries
            .partition_point(|e| e.mapping.range.start <= address);
        let info = index
            .checked_sub(1)
            .and_then(|i| self.entries.get(i))
            .ok_or(Error::OutOfBounds)?;
        if address.0 - info.mapping.range.start.0 >= info.mapping.range.len() {
            return Err(Error::OutOfBounds);
        }
        Ok(info)
    }

    /// Validate complete coverage and permissions, including adjacent mappings.
    /// O(log M + K) for M mappings and K crossed intervals. No byte ownership is
    /// granted; callers still acquire leases or an epoch before copying.
    pub fn check_access(&self, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        let range = ByteRange::new(address, u64::try_from(len).map_err(|_| Error::Overflow)?)?;
        let end = address.0 + range.len();
        let start = self
            .entries
            .partition_point(|e| e.mapping.range.start <= address)
            .checked_sub(1)
            .ok_or(Error::OutOfBounds)?;
        let mut cursor = address.0;
        for info in &self.entries[start..] {
            let mapping = info.mapping.range;
            if mapping.start.0 > cursor || cursor >= mapping.start.0 + mapping.len() {
                return Err(Error::OutOfBounds);
            }
            if info.protection == Protection::None
                || (write && info.protection != Protection::ReadWrite)
            {
                return Err(Error::Permission);
            }
            cursor = mapping.start.0 + mapping.len();
            if cursor >= end {
                return Ok(());
            }
        }
        Err(Error::OutOfBounds)
    }
}
impl Drop for MappingSnapshot {
    fn drop(&mut self) {
        if let Ok(mut space) = self.memory.0.space.lock() {
            space.table_pins -= 1;
        }
    }
}
impl Memory {
    /// O(M) time/storage, bounded by the caller's `limit` before enumeration,
    /// which is the only cap on M. Concurrent map construction
    /// or protection edits cause Busy; callers do not wait while retaining leases.
    pub fn snapshot_mappings(&self, limit: usize) -> Result<MappingSnapshot, Error> {
        let mut s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        if limit == 0 || s.views.len() > limit {
            return Err(Error::Capacity);
        }
        let mut entries = Vec::with_capacity(s.views.len());
        for slot in s.views.values() {
            let Slot::Ready(e) = slot else {
                return Err(Error::Busy);
            };
            let access = lock(&e.backing.access)?;
            if access.editing {
                return Err(Error::Busy);
            }
            let protection = match e.protection.load(Ordering::Acquire) {
                0 => Protection::None,
                1 => Protection::Read,
                _ => Protection::ReadWrite,
            };
            entries.push(MappingInfo {
                mapping: e.mapping,
                backing: e.backing.id,
                offset: e.offset,
                protection,
            });
        }
        let version = fresh()?;
        s.table_pins = s.table_pins.checked_add(1).ok_or(Error::Capacity)?;
        Ok(MappingSnapshot {
            memory: self.clone(),
            version,
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn table_is_frozen_until_last_snapshot_but_bytes_use_separate_ownership() {
        for backend in [Backend::Model, Backend::Host] {
            let m = Memory::with_backend(64, backend);
            let b = m.allocate(64).unwrap();
            let r = ByteRange::new(GuestVa(0x1000), 64).unwrap();
            let map = m.map(r, b, 0, Protection::ReadWrite).unwrap();
            let a = m.snapshot_mappings(2).unwrap();
            let c = m.snapshot_mappings(2).unwrap();
            assert_ne!(a.version(), c.version());
            assert_eq!(a.entries()[0].backing, b);
            assert_eq!(m.unmap(map), Err(Error::Busy));
            assert_eq!(m.protect(map, Protection::Read), Err(Error::Busy));
            assert_eq!(
                m.map(
                    ByteRange::new(GuestVa(0x2000), 64).unwrap(),
                    b,
                    0,
                    Protection::Read
                ),
                Err(Error::Busy)
            );
            m.write_exact(GuestVa(0x1000), &[7]).unwrap();
            drop(a);
            assert_eq!(m.unmap(map), Err(Error::Busy));
            drop(c);
            m.unmap(map).unwrap();
            let new = m.map(r, b, 0, Protection::Read).unwrap();
            assert_ne!(new.generation(), map.generation());
            let snapshot = m.snapshot_mappings(1).unwrap();
            assert_eq!(m.shutdown(), Err(Error::Busy));
            assert_eq!(m.stats().unwrap().mappings, 1);
            drop(snapshot);
            m.shutdown().unwrap();
            assert_eq!(m.stats().unwrap().mappings, 0);
        }
    }
    #[test]
    fn snapshot_bounds_and_protected_views_are_explicit() {
        let m = Memory::with_backend(16, Backend::Model);
        let b = m.allocate(16).unwrap();
        m.map(
            ByteRange::new(GuestVa(0), 16).unwrap(),
            b,
            0,
            Protection::None,
        )
        .unwrap();
        m.map(
            ByteRange::new(GuestVa(16), 16).unwrap(),
            b,
            0,
            Protection::Read,
        )
        .unwrap();
        // The caller's limit is the only cap: below the mapping count fails,
        // anything at or above it succeeds.
        assert!(matches!(m.snapshot_mappings(0), Err(Error::Capacity)));
        assert!(matches!(m.snapshot_mappings(1), Err(Error::Capacity)));
        drop(m.snapshot_mappings(usize::MAX).unwrap());
        let s = m.snapshot_mappings(2).unwrap();
        assert_eq!(s.entries()[0].protection, Protection::None);
        drop(s);
        m.shutdown().unwrap();
        assert!(matches!(m.snapshot_mappings(1), Err(Error::Shutdown)));
    }
}
