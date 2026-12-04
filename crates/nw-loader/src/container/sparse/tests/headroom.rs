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

#[test]
fn runtime_headroom_has_an_independent_cap_without_allocating_or_weakening_image_limits() {
    let input = input(&basic(), Role::Main, 0x8000);
    let loads = plan(&input, Backend::Model, Limits::default())
        .unwrap()
        .cost()
        .logical_bytes;
    let limits = Limits {
        logical: loads,
        ..Limits::default()
    };
    for backend in [Backend::Model, Backend::Host] {
        for extra in [0, 17, MAX_RUNTIME_HEADROOM] {
            let configured = plan(&input, backend, limits)
                .unwrap()
                .with_runtime_headroom(extra)
                .unwrap();
            assert_eq!(configured.memory_capacity, loads + extra);
            let image = configured.materialize().unwrap();
            assert_eq!(image.memory().stats().unwrap().logical_bytes, loads);
            assert_eq!(
                image.memory().allocate(extra + 1),
                Err(nw_memory::Error::Capacity)
            );
            if extra == 17 {
                let allocation = image.memory().allocate(extra).unwrap();
                assert_eq!(image.memory().allocate(1), Err(nw_memory::Error::Capacity));
                image.memory().free(allocation).unwrap();
            }
            image.close().unwrap();
        }
        for extra in [MAX_RUNTIME_HEADROOM + 1, usize::MAX] {
            assert_eq!(
                plan(&input, backend, limits)
                    .unwrap()
                    .with_runtime_headroom(extra)
                    .unwrap_err(),
                Error::Limit
            );
        }
        let reset = plan(&input, backend, limits)
            .unwrap()
            .with_runtime_headroom(MAX_RUNTIME_HEADROOM)
            .unwrap()
            .with_memory_headroom(0)
            .unwrap();
        assert_eq!(reset.memory_capacity, loads);
        assert_eq!(reset.runtime_headroom, 0);
        let reset = plan(&input, backend, limits)
            .unwrap()
            .with_runtime_headroom(17)
            .unwrap()
            .with_runtime_headroom(0)
            .unwrap();
        assert_eq!(reset.memory_capacity, loads);
        assert_eq!(reset.runtime_headroom, 0);
        let replaced = plan(&input, backend, Limits::default())
            .unwrap()
            .with_memory_headroom(31)
            .unwrap()
            .with_runtime_headroom(17)
            .unwrap();
        assert_eq!(replaced.memory_capacity, loads + 17);
        assert_eq!(replaced.runtime_headroom, 17);
        assert!(
            plan(&input, backend, limits)
                .unwrap()
                .with_runtime_headroom(17)
                .unwrap()
                .with_memory_headroom(1)
                .is_err()
        );
        assert!(
            plan(
                &input,
                backend,
                Limits {
                    logical: loads - 1,
                    ..limits
                }
            )
            .is_err()
        );
    }
}
