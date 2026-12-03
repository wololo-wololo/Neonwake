use super::*;

#[test]
fn headroom_defaults_to_zero_and_materialization_allocates_only_loads() {
    let input = input(&basic(), Role::Main, 0x8000);
    for backend in [Backend::Model, Backend::Host] {
        let plan = plan(&input, backend, Limits::default()).unwrap();
        assert_eq!(plan.memory_headroom(), 0);
        let cost = plan.cost();
        let image = plan.materialize().unwrap();
        let stats = image.memory().stats().unwrap();
        assert_eq!(stats.logical_bytes, cost.logical_bytes);
        assert_eq!(image.memory().allocate(1), Err(nw_memory::Error::Capacity));
        assert_eq!(image.memory().stats().unwrap(), stats);
        image.close().unwrap();
    }
}

#[test]
fn headroom_growth_is_unallocated_capacity_with_exact_fill_and_cleanup() {
    let input = input(&basic(), Role::Main, 0x8000);
    for backend in [Backend::Model, Backend::Host] {
        for extra in [1, 16 << 10, 1 << 20] {
            let plan = plan(&input, backend, Limits::default()).unwrap();
            let cost = plan.cost();
            let image = plan
                .with_memory_headroom(extra)
                .unwrap()
                .materialize()
                .unwrap();
            assert_eq!(image.plan().memory_headroom(), extra);
            let before = image.memory().stats().unwrap();
            assert_eq!(before.logical_bytes, cost.logical_bytes);
            assert_eq!(before.rounded_backing_bytes, cost.rounded_backing_bytes);
            assert_eq!(before.mapped_view_bytes, cost.mapped_view_bytes);
            assert_eq!(before.backings, 2);
            assert_eq!(before.mappings, 2);
            assert_eq!(before.pending_allocations, 0);
            let backing = image.memory().allocate(extra).unwrap();
            let full = image.memory().stats().unwrap();
            let (rounded, _) = nw_memory::initial_storage_cost(backend, extra).unwrap();
            assert_eq!(full.logical_bytes, before.logical_bytes + extra);
            assert_eq!(
                full.rounded_backing_bytes,
                before.rounded_backing_bytes + rounded
            );
            assert_eq!(full.backings, before.backings + 1);
            assert_eq!(full.mappings, before.mappings);
            assert_eq!(image.memory().allocate(1), Err(nw_memory::Error::Capacity));
            assert_eq!(image.memory().stats().unwrap(), full);
            image.memory().free(backing).unwrap();
            assert_eq!(image.memory().stats().unwrap(), before);
            image.close().unwrap();
        }
    }
}

#[test]
fn headroom_retains_lowered_and_hard_logical_ceilings_and_checks_overflow() {
    let input = input(&basic(), Role::Main, 0x8000);
    let cost = plan(&input, Backend::Model, Limits::default())
        .unwrap()
        .cost();
    for logical in [cost.logical_bytes, cost.logical_bytes + 17, usize::MAX] {
        let limits = Limits {
            logical,
            ..Limits::default()
        };
        let ceiling = logical.min(Limits::default().logical);
        let extra = ceiling - cost.logical_bytes;
        let admitted = plan(&input, Backend::Model, limits)
            .unwrap()
            .with_memory_headroom(extra)
            .unwrap();
        assert_eq!(admitted.memory_headroom(), extra);
        assert_eq!(admitted.cost(), cost);
        for rejected in [extra + 1, usize::MAX] {
            assert_eq!(
                plan(&input, Backend::Model, limits)
                    .unwrap()
                    .with_memory_headroom(rejected)
                    .unwrap_err(),
                Error::Limit
            );
        }
    }
}

#[test]
fn headroom_reconfiguration_replaces_and_zero_restores_exact_load_capacity() {
    let input = input(&basic(), Role::Main, 0x8000);
    for extra in [0, 3] {
        let configured = plan(&input, Backend::Model, Limits::default())
            .unwrap()
            .with_memory_headroom(17)
            .unwrap()
            .with_memory_headroom(extra)
            .unwrap();
        assert_eq!(configured.memory_headroom(), extra);
        let image = configured.materialize().unwrap();
        assert_eq!(
            image.memory().allocate(extra + 1),
            Err(nw_memory::Error::Capacity)
        );
        if extra != 0 {
            let backing = image.memory().allocate(extra).unwrap();
            image.memory().free(backing).unwrap();
        }
        image.close().unwrap();
    }
}
