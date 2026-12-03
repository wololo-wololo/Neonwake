//! Non-executing native page representability. This never reserves host VAs.
use crate::{BackingId, ByteRange, MAX_CPU_EPOCH_MAPPINGS, MappingSnapshot, Protection};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidPageSize,
    Capacity,
    /// A native page would expose a hole/tail or incompatible mapping segment.
    PartialPage,
    /// Guest VA and canonical backing offset cannot name the same native page.
    OffsetAlignment,
    Overflow,
}

/// A complete run of equally protected pages with one canonical backing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Region {
    pub range: ByteRange,
    pub backing: BackingId,
    pub offset: u64,
    pub protection: Protection,
}

/// Frozen topology plus a proved page decomposition, not a native capability.
///
/// No host address collision check, reservation, pointer, executable permission
/// or phase protection is supplied. An OS placement layer must still prove all
/// of these before execution. Inaccessible mappings remain holes in this plan.
pub struct NativePagePlan {
    snapshot: Arc<MappingSnapshot>,
    regions: Vec<Region>,
    page_size: u64,
    mapped_bytes: u64,
}
impl NativePagePlan {
    /// O(M) time/metadata for sorted mappings; never enumerates individual pages.
    /// Rejects over 4096 mappings before allocating. Adjacent mapping segments
    /// combine only with the same backing, contiguous offset and permission.
    /// Every resulting accessible byte range must consist of complete pages.
    pub fn new(snapshot: &Arc<MappingSnapshot>, page_size: u64) -> Result<Self, Error> {
        if page_size < 4096 || !page_size.is_power_of_two() {
            return Err(Error::InvalidPageSize);
        }
        let entries = snapshot.entries();
        if entries.len() > MAX_CPU_EPOCH_MAPPINGS {
            return Err(Error::Capacity);
        }
        let mut regions: Vec<Region> = Vec::new();
        regions
            .try_reserve_exact(entries.len())
            .map_err(|_| Error::Capacity)?;
        let mut mapped_bytes = 0u64;
        for info in entries {
            if info.protection == Protection::None {
                continue;
            }
            let range = info.mapping.range();
            let offset = u64::try_from(info.offset).map_err(|_| Error::Overflow)?;
            mapped_bytes = mapped_bytes
                .checked_add(range.len())
                .ok_or(Error::Overflow)?;
            if let Some(last) = regions.last_mut()
                && last.range.start().0 + last.range.len() == range.start().0
                && last.backing == info.backing
                && last.offset.checked_add(last.range.len()) == Some(offset)
                && last.protection == info.protection
            {
                last.range = ByteRange::new(
                    last.range.start(),
                    last.range
                        .len()
                        .checked_add(range.len())
                        .ok_or(Error::Overflow)?,
                )
                .map_err(|_| Error::Overflow)?;
                continue;
            }
            regions.push(Region {
                range,
                backing: info.backing,
                offset,
                protection: info.protection,
            });
        }
        for region in &regions {
            if !region.range.start().0.is_multiple_of(page_size)
                || !region.range.len().is_multiple_of(page_size)
            {
                return Err(Error::PartialPage);
            }
            if !region.offset.is_multiple_of(page_size) {
                return Err(Error::OffsetAlignment);
            }
        }
        Ok(Self {
            snapshot: snapshot.clone(),
            regions,
            page_size,
            mapped_bytes,
        })
    }
    pub fn mapping_epoch(&self) -> u64 {
        self.snapshot.version()
    }
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }
    pub fn page_size(&self) -> u64 {
        self.page_size
    }
    /// Accessible virtual bytes including aliases; not physical residency.
    pub fn mapped_bytes(&self) -> u64 {
        self.mapped_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Backend, GuestVa, Memory};

    #[test]
    fn adjacent_segments_merge_only_with_exact_backing_offset_and_permissions() {
        for backend in [Backend::Model, Backend::Host] {
            for variant in 0..5 {
                let m = Memory::with_backend(16384, backend);
                let b = m.allocate(8192).unwrap();
                let other = m.allocate(8192).unwrap();
                m.map(
                    ByteRange::new(GuestVa(0x10000), 2048).unwrap(),
                    b,
                    0,
                    Protection::ReadWrite,
                )
                .unwrap();
                let (at, id, offset, p) = match variant {
                    0 => (0x10800, b, 2048, Protection::ReadWrite),
                    1 => (0x10800, other, 2048, Protection::ReadWrite),
                    2 => (0x10800, b, 4096, Protection::ReadWrite),
                    3 => (0x10800, b, 2048, Protection::Read),
                    _ => (0x10801, b, 2048, Protection::ReadWrite),
                };
                m.map(ByteRange::new(GuestVa(at), 2048).unwrap(), id, offset, p)
                    .unwrap();
                let snapshot = Arc::new(m.snapshot_mappings(4).unwrap());
                let result = NativePagePlan::new(&snapshot, 4096);
                if variant == 0 {
                    let plan = result.unwrap();
                    assert_eq!(plan.regions().len(), 1);
                    assert_eq!(plan.regions()[0].range.len(), 4096);
                } else {
                    assert!(matches!(result, Err(Error::PartialPage)));
                }
            }
        }
    }

    #[test]
    fn alignment_tails_and_readonly_aliases_are_never_rounded() {
        for (at, offset, len, expected) in [
            (0x10000, 0, 4095, Error::PartialPage),
            (0x10001, 1, 4096, Error::PartialPage),
            (0x10000, 1, 4096, Error::OffsetAlignment),
        ] {
            let m = Memory::with_backend(8192, Backend::Model);
            let b = m.allocate(8192).unwrap();
            m.map(
                ByteRange::new(GuestVa(at), len).unwrap(),
                b,
                offset,
                Protection::ReadWrite,
            )
            .unwrap();
            let snapshot = Arc::new(m.snapshot_mappings(4).unwrap());
            assert!(matches!(NativePagePlan::new(&snapshot, 4096), Err(e) if e == expected));
        }
        let m = Memory::with_backend(4096, Backend::Host);
        let b = m.allocate(4096).unwrap();
        for (at, protection) in [
            (0x10000, Protection::ReadWrite),
            (0x20000, Protection::Read),
            (0x30000, Protection::None),
        ] {
            m.map(ByteRange::new(GuestVa(at), 4096).unwrap(), b, 0, protection)
                .unwrap();
        }
        let snapshot = Arc::new(m.snapshot_mappings(4).unwrap());
        let plan = NativePagePlan::new(&snapshot, 4096).unwrap();
        assert_eq!(plan.regions().len(), 2);
        assert_eq!(plan.regions()[1].protection, Protection::Read);
        assert_eq!(plan.mapped_bytes(), 8192);
        assert_eq!(plan.mapping_epoch(), snapshot.version());
        assert!(matches!(
            NativePagePlan::new(&snapshot, 3),
            Err(Error::InvalidPageSize)
        ));
        drop(snapshot);
        assert_eq!(
            m.unmap(plan.snapshot.entries()[0].mapping),
            Err(crate::Error::Busy)
        );
    }

    #[test]
    fn planning_metadata_scales_with_aliases_not_page_count() {
        for aliases in [1, 8, 64] {
            for bytes in [4096, 65536, 1048576] {
                let m = Memory::with_backend(bytes, Backend::Model);
                let b = m.allocate(bytes).unwrap();
                for alias in 0..aliases {
                    m.map(
                        ByteRange::new(GuestVa(0x1000000 + alias * 0x200000), bytes as u64)
                            .unwrap(),
                        b,
                        0,
                        Protection::ReadWrite,
                    )
                    .unwrap();
                }
                let snapshot = Arc::new(m.snapshot_mappings(64).unwrap());
                let plan = NativePagePlan::new(&snapshot, 4096).unwrap();
                assert_eq!(plan.regions().len(), aliases as usize);
                assert_eq!(plan.mapped_bytes(), aliases * bytes as u64);
            }
        }
    }
}
