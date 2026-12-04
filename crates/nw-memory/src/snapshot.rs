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

    /// Whether two readable guest ranges share any canonical backing byte.
    /// Checks complete coverage first, including across adjacent mappings.
    /// O(log M) time and no allocation for two single-mapping ranges; otherwise
    /// O(log M + S log S) time and O(S) memory for S total mapping spans.
    /// This grants no byte ownership; the snapshot pins translation only.
    pub fn overlaps(&self, a: ByteRange, b: ByteRange) -> Result<bool, Error> {
        let mut a = self.canonical_spans(a)?.peekable();
        let mut b = self.canonical_spans(b)?.peekable();
        let first_a = a.next().ok_or(Error::OutOfBounds)?;
        let first_b = b.next().ok_or(Error::OutOfBounds)?;
        if a.peek().is_none() && b.peek().is_none() {
            let (a_backing, a_start, a_end) = first_a;
            let (b_backing, b_start, b_end) = first_b;
            return Ok(a_backing == b_backing && a_start < b_end && b_start < a_end);
        }
        let mut spans = Vec::new();
        for (side, intervals) in [
            std::iter::once(first_a).chain(a),
            std::iter::once(first_b).chain(b),
        ]
        .into_iter()
        .enumerate()
        {
            for (backing, start, end) in intervals {
                spans.try_reserve(1).map_err(|_| Error::Capacity)?;
                spans.push((backing, start, end, side));
            }
        }
        spans.sort_unstable_by_key(|&(backing, start, _, side)| (backing, start, side));
        let mut backing = None;
        let mut ends = [0; 2];
        for (id, start, end, side) in spans {
            if backing != Some(id) {
                backing = Some(id);
                ends = [0; 2];
            }
            if start < ends[1 - side] {
                return Ok(true);
            }
            ends[side] = ends[side].max(end);
        }
        Ok(false)
    }

    /// Whether distinct bytes in a readable guest range resolve to the same
    /// backing byte. O(log M) time and no allocation for one mapping; otherwise
    /// O(log M + S log S) time and O(S) memory for S spans. No byte ownership
    /// is granted.
    pub fn range_has_aliases(&self, range: ByteRange) -> Result<bool, Error> {
        let mut spans = self.canonical_spans(range)?.peekable();
        let first = spans.next().ok_or(Error::OutOfBounds)?;
        if spans.peek().is_none() {
            return Ok(false);
        }
        let mut intervals = Vec::new();
        for span in std::iter::once(first).chain(spans) {
            intervals.try_reserve(1).map_err(|_| Error::Capacity)?;
            intervals.push(span);
        }
        intervals.sort_unstable_by_key(|&(backing, start, _)| (backing, start));
        Ok(intervals.windows(2).any(|pair| {
            let (a, _, end) = pair[0];
            let (b, start, _) = pair[1];
            a == b && start < end
        }))
    }

    /// Direction for a chunked copy of two equal-length guest ranges. A
    /// single contiguous span on each backing gives a direction by offset.
    /// Disjoint canonical ranges may copy forward. For overlapping guest
    /// ranges that span mappings, an alias-free union also gives a direction.
    /// Returns `None` if those checks cannot prove a safe direction.
    ///
    /// O(log M) time and no allocation for two single-mapping ranges.
    /// Otherwise O(log M + S log S) time and O(S) metadata for S spans.
    /// This grants no byte ownership.
    pub fn copy_backwards(&self, src: ByteRange, dst: ByteRange) -> Result<Option<bool>, Error> {
        if src.len() != dst.len() {
            return Err(Error::OutOfBounds);
        }
        let s = self.linear_backing(src)?;
        let d = self.linear_backing(dst)?;
        if let (Some((sb, start, end)), Some((db, target, _))) = (s, d) {
            return Ok(Some(sb == db && start < target && target < end));
        }
        if !self.overlaps(src, dst)? {
            return Ok(Some(false));
        }
        let src_end = src.start().0 + src.len();
        let dst_end = dst.start().0 + dst.len();
        if src.start().0 < dst_end && dst.start().0 < src_end {
            let start = src.start().min(dst.start());
            let union = ByteRange::new(start, src_end.max(dst_end) - start.0)?;
            if !self.range_has_aliases(union)? {
                return Ok(Some(dst.start() > src.start()));
            }
        }
        Ok(None)
    }

    fn linear_backing(&self, range: ByteRange) -> Result<Option<(BackingId, u64, u64)>, Error> {
        let mut spans = self.canonical_spans(range)?;
        let (backing, start, mut end) = spans.next().ok_or(Error::OutOfBounds)?;
        for (next_backing, next_start, next_end) in spans {
            if next_backing != backing || next_start != end {
                return Ok(None);
            }
            end = next_end;
        }
        Ok(Some((backing, start, end)))
    }

    /// Project a fully checked readable range to its half-open backing
    /// intervals in guest address order.
    fn canonical_spans(
        &self,
        range: ByteRange,
    ) -> Result<impl Iterator<Item = (BackingId, u64, u64)> + '_, Error> {
        self.check_access(
            range.start(),
            usize::try_from(range.len()).map_err(|_| Error::Overflow)?,
            false,
        )?;
        let index = self
            .entries
            .partition_point(|e| e.mapping.range.start <= range.start)
            - 1; // Complete coverage was checked above.
        let end = range.start.0 + range.len();
        Ok(self.entries[index..]
            .iter()
            .take_while(move |info| info.mapping.range.start.0 < end)
            .map(move |info| {
                let mapping = info.mapping.range;
                let start = range.start.0.max(mapping.start.0);
                let stop = end.min(mapping.start.0 + mapping.len());
                let offset = info.offset as u64 + (start - mapping.start.0);
                (info.backing, offset, offset + (stop - start))
            }))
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
    fn canonical_overlap_checks_alias_offsets_and_fragmented_ranges() {
        let m = Memory::new(1024);
        let backing = m.allocate(128).unwrap();
        let other = m.allocate(128).unwrap();
        let range = |at, len| ByteRange::new(GuestVa(at), len).unwrap();
        for (at, len, id, offset) in [
            (0x1000, 32, backing, 0),
            (0x1020, 32, backing, 64),
            (0x2000, 64, backing, 16),
            (0x3000, 32, other, 0),
            (0x4000, 8, backing, 0),
            (0x4008, 8, backing, 0),
            (u64::MAX - 0xff, 32, backing, 0),
        ] {
            m.map(range(at, len), id, offset, Protection::ReadWrite)
                .unwrap();
        }
        let s = m.snapshot_mappings(7).unwrap();
        for (a, b, expected) in [
            (range(0x1000, 32), range(0x2000, 1), true),
            (range(0x1000, 16), range(0x2000, 16), false),
            (range(0x1000, 32), range(0x3000, 32), false),
            (range(0x1000, 64), range(0x2030, 1), true),
            (range(0x101f, 2), range(0x2010, 32), false),
            (range(0x101f, 2), range(0x202f, 2), true),
            (range(0x4000, 16), range(0x2000, 1), false),
            (range(0x4000, 16), range(0x1007, 1), true),
            (range(u64::MAX - 0xff, 32), range(0x4000, 16), true),
        ] {
            assert_eq!(s.overlaps(a, b), Ok(expected), "{a:?}, {b:?}");
            assert_eq!(s.overlaps(b, a), Ok(expected), "symmetric");
        }
        // Even an overlapping prefix cannot hide an unmapped suffix.
        assert_eq!(
            s.overlaps(range(0x1000, 65), range(0x1000, 1)),
            Err(Error::OutOfBounds)
        );
    }

    #[test]
    fn fragmented_overlap_matches_a_byte_identity_oracle_at_increasing_sizes() {
        for count in [8usize, 16, 32] {
            let m = Memory::new(4096);
            let b = m.allocate(1024).unwrap();
            let range = |at, len| ByteRange::new(GuestVa(at), len).unwrap();
            // Reverse canonical order on the second VA range. Each span
            // has a gap in canonical offsets, although its VA is adjacent.
            for i in 0..count {
                m.map(
                    range(0x1000 + i as u64 * 8, 8),
                    b,
                    i as u64 * 16,
                    Protection::Read,
                )
                .unwrap();
                m.map(
                    range(0x2000 + i as u64 * 8, 8),
                    b,
                    (count - i - 1) as u64 * 16,
                    Protection::Read,
                )
                .unwrap();
            }
            let s = m.snapshot_mappings(count * 2).unwrap();
            for n in [1, count / 2, count] {
                for k in [1, count / 2, count] {
                    // Expand independently authored byte identities, without
                    // consulting the translation metadata or overlap helper.
                    let left: std::collections::BTreeSet<_> =
                        (0..n).flat_map(|i| i * 16..i * 16 + 8).collect();
                    let right: std::collections::BTreeSet<_> = (0..k)
                        .flat_map(|i| (count - i - 1) * 16..(count - i - 1) * 16 + 8)
                        .collect();
                    let expected = left.intersection(&right).next().is_some();
                    assert_eq!(expected, n + k > count);
                    assert_eq!(
                        s.overlaps(range(0x1000, n as u64 * 8), range(0x2000, k as u64 * 8)),
                        Ok(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn one_range_detects_repeated_backing_bytes_but_allows_adjacency() {
        let m = Memory::new(1024);
        let backing = m.allocate(128).unwrap();
        let range = |at, len| ByteRange::new(GuestVa(at), len).unwrap();
        for (at, offset, protection) in [
            (0x1000, 0, Protection::ReadWrite),
            (0x1010, 16, Protection::ReadWrite),
            (0x1020, 24, Protection::ReadWrite),
            (0x1030, 40, Protection::None),
        ] {
            m.map(range(at, 16), backing, offset, protection).unwrap();
        }
        let snapshot = m.snapshot_mappings(4).unwrap();
        assert_eq!(snapshot.range_has_aliases(range(0x1000, 16)), Ok(false));
        assert_eq!(snapshot.range_has_aliases(range(0x1000, 32)), Ok(false));
        assert_eq!(snapshot.range_has_aliases(range(0x1000, 48)), Ok(true));
        // The clipped portions of these two mappings do not share bytes.
        assert_eq!(snapshot.range_has_aliases(range(0x101e, 4)), Ok(false));
        // A self-alias earlier in the range cannot mask a permission fault.
        assert_eq!(
            snapshot.range_has_aliases(range(0x1000, 49)),
            Err(Error::Permission)
        );
    }

    #[test]
    fn self_overlap_matches_a_byte_identity_oracle_at_increasing_sizes() {
        const BASE: u64 = 0x1000;
        const SPAN: u64 = 8;
        for count in [8, 16, 32] {
            for repeats in [false, true] {
                let m = Memory::new(1024);
                let backings = [m.allocate(256).unwrap(), m.allocate(256).unwrap()];
                let mut bytes = std::collections::BTreeSet::new();
                let mut expected = false;
                for i in 0..count {
                    let backing = backings[(i % 2) as usize];
                    let offset = if repeats && i == count - 1 {
                        // The last odd map shares the first odd map's offset.
                        (count - 2) * SPAN
                    } else {
                        (count - 1 - i) * SPAN
                    };
                    let range = ByteRange::new(GuestVa(BASE + i * SPAN), SPAN).unwrap();
                    m.map(range, backing, offset, Protection::Read).unwrap();
                    for byte in offset..offset + SPAN {
                        expected |= !bytes.insert((backing, byte));
                    }
                }
                let snapshot = m.snapshot_mappings(count as usize).unwrap();
                let whole = ByteRange::new(GuestVa(BASE), count * SPAN).unwrap();
                assert_eq!(expected, repeats);
                assert_eq!(snapshot.range_has_aliases(whole), Ok(expected));
            }
        }
    }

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
