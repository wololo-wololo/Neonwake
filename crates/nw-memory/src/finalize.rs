//! Explicit finalization for an unpublished, uniquely owned memory space.
use super::*;

/// A failed finalization is not proof of released OS resources. Counts identify
/// failed explicit calls; `indeterminate` also covers outstanding owners/poisoning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanupFailure {
    pub failed_views: usize,
    pub failed_backings: usize,
    pub indeterminate: bool,
}
impl Memory {
    /// Consume an unpublished space and report errors from explicit OS cleanup.
    /// No other Memory clones, leases, snapshots or operations may remain.
    /// On failure no consumed OS handle is retried and no address is reused here.
    pub fn close_private(self) -> Result<(), CleanupFailure> {
        let indeterminate = || CleanupFailure {
            indeterminate: true,
            ..CleanupFailure::default()
        };
        let inner = Arc::try_unwrap(self.0).map_err(|_| indeterminate())?;
        let space = inner.space.into_inner().map_err(|_| indeterminate())?;
        if space.allocating != 0
            || space.table_pins != 0
            || !space.operations.is_empty()
            || space.views.values().any(|v| match v {
                Slot::Pending(_) => true,
                Slot::Ready(e) => Arc::strong_count(e) != 1,
            })
        {
            return Err(indeterminate());
        }
        let mut outcome = CleanupFailure::default();
        for (_, slot) in space.views {
            if let Slot::Ready(entry) = slot {
                match Arc::try_unwrap(entry) {
                    Ok(entry) => match entry.view.into_inner() {
                        Ok(view) => {
                            if view.close().is_err() {
                                outcome.failed_views += 1;
                            }
                        }
                        Err(_) => outcome.indeterminate = true,
                    },
                    Err(_) => outcome.indeterminate = true,
                }
            }
        }
        for (_, backing) in space.backings {
            match Arc::try_unwrap(backing) {
                Ok(backing) => {
                    if backing.storage.close().is_err() {
                        outcome.failed_backings += 1;
                    }
                }
                Err(_) => outcome.indeterminate = true,
            }
        }
        if outcome == CleanupFailure::default() {
            Ok(())
        } else {
            Err(outcome)
        }
    }
}

/// Cost of one whole-backing view at offset zero, as used by private loaders.
/// Not physical residency. Querying performs no allocation or mapping.
pub fn initial_storage_cost(backend: Backend, size: usize) -> Result<(usize, usize), Error> {
    if size == 0 {
        return Err(Error::EmptyRange);
    }
    if size > isize::MAX as usize {
        return Err(Error::Capacity);
    }
    match backend {
        Backend::Model => Ok((size, 0)),
        Backend::Host => {
            let rounded = nw_host::page_rounded(size);
            Ok((rounded, rounded))
        }
    }
}

/// Rounded mapped-window bytes for a bounded subview, including any OS offset
/// prefix. Does not allocate, include backing storage, or claim residency.
pub fn mapped_storage_cost(backend: Backend, offset: usize, size: usize) -> Result<usize, Error> {
    if size == 0 {
        return Err(Error::EmptyRange);
    }
    if offset
        .checked_add(size)
        .is_none_or(|end| end > isize::MAX as usize)
    {
        return Err(Error::Capacity);
    }
    match backend {
        Backend::Model => Ok(0),
        Backend::Host => nw_host::view_cost(offset, size).map_err(host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subview_cost_matches_actual_windows_at_page_and_granularity_edges() {
        for backend in [Backend::Model, Backend::Host] {
            let m = Memory::with_backend(1 << 20, backend);
            let backing = m.allocate(1 << 20).unwrap();
            let mut expected = 0;
            for (i, offset) in [0, 7, 4095, 4096, 65535, 65536, 65537]
                .into_iter()
                .enumerate()
            {
                for (j, size) in [1, 4097, 65537].into_iter().enumerate() {
                    expected += mapped_storage_cost(backend, offset, size).unwrap();
                    m.map(
                        ByteRange::new(
                            GuestVa(0x1000000 + ((i * 3 + j) << 20) as u64),
                            size as u64,
                        )
                        .unwrap(),
                        backing,
                        offset as u64,
                        Protection::Read,
                    )
                    .unwrap();
                    assert_eq!(m.stats().unwrap().mapped_view_bytes, expected);
                }
            }
            assert_eq!(
                mapped_storage_cost(backend, usize::MAX, 1),
                Err(Error::Capacity)
            );
            assert_eq!(mapped_storage_cost(backend, 0, 0), Err(Error::EmptyRange));
            m.close_private().unwrap();
        }
    }
    #[test]
    fn identity_exhaustion_precedes_storage_creation_and_refunds_admission() {
        for backend in [Backend::Model, Backend::Host] {
            let m = Memory::with_backend(4096, backend);
            let before = storage::ALLOCATION_ATTEMPTS.with(|n| n.get());
            storage::FAIL.with(|f| f.set("identity"));
            let result = m.allocate(4096);
            storage::FAIL.with(|f| f.set(""));
            assert_eq!(result, Err(Error::Overflow));
            assert_eq!(storage::ALLOCATION_ATTEMPTS.with(|n| n.get()), before);
            assert_eq!(m.stats().unwrap(), MemoryStats::default());
            m.close_private().unwrap();
        }
    }
    #[test]
    fn explicit_cleanup_and_cost_on_both_backends() {
        for backend in [Backend::Model, Backend::Host] {
            let m = Memory::with_backend(8192, backend);
            let b = m.allocate(4097).unwrap();
            m.map(
                ByteRange::new(GuestVa(0x4000), 4097).unwrap(),
                b,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
            let stats = m.stats().unwrap();
            assert_eq!(
                initial_storage_cost(backend, 4097).unwrap(),
                (stats.rounded_backing_bytes, stats.mapped_view_bytes)
            );
            m.close_private().unwrap();
        }
    }
    #[test]
    fn cleanup_reports_each_failed_phase_instead_of_claiming_zero_resources() {
        for point in ["close_view", "close_storage"] {
            let m = Memory::with_backend(4096, Backend::Host);
            let b = m.allocate(4096).unwrap();
            m.map(
                ByteRange::new(GuestVa(0x4000), 4096).unwrap(),
                b,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
            storage::FAIL.with(|f| f.set(point));
            let outcome = m.close_private().unwrap_err();
            storage::FAIL.with(|f| f.set(""));
            assert_eq!(outcome.failed_views, usize::from(point == "close_view"));
            assert_eq!(
                outcome.failed_backings,
                usize::from(point == "close_storage")
            );
        }
    }
    #[test]
    fn retained_owner_prevents_cleanup_success() {
        let m = Memory::with_backend(8, Backend::Model);
        let clone = m.clone();
        assert!(m.close_private().unwrap_err().indeterminate);
        clone.close_private().unwrap();
    }
}
