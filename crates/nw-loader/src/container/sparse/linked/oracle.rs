use crate::container::{
    sparse::{ModuleInput, ModulePlacement, Role, SparseProcessPlan, linked},
    test_fixtures::{P, input, load},
};
use nw_memory::{Backend, GuestVa};

fn authored(ranges: &[(u64, u64)]) -> Vec<u8> {
    let mut programs = vec![
        load(0x4000, 0x8000, 512, 512, 5),
        P {
            kind: 2,
            flags: 4,
            file: 0x4100,
            va: 0x8100,
            size: 16,
            mem: 16,
            align: 8,
        },
        load(0x8000, 0x18000, 33, 96, 6),
        load(0x8080, 0x18080, 9, 64, 6),
    ];
    programs.extend(ranges.iter().map(|&(start, end)| P {
        kind: 0x6474_e552,
        flags: 4,
        file: 0,
        va: 0x18000 + start,
        size: 0,
        mem: end - start,
        align: 1,
    }));
    input(&programs, Role::Main, 0x8000)
}
fn plan(bytes: &[u8], backend: Backend) -> SparseProcessPlan<'_> {
    SparseProcessPlan::new(
        &[ModuleInput {
            bytes,
            placement: ModulePlacement {
                ordinal: 91,
                role: Role::Main,
                bias: 0,
            },
        }],
        backend,
        Default::default(),
    )
    .unwrap()
}

#[test]
fn exact_union_oracle_covers_unsorted_nested_adjacent_empty_and_hole_ranges() {
    let cases: &[&[(u64, u64)]] = &[
        &[],
        &[(0, 192)],
        &[(31, 33)],
        &[(33, 129)],
        &[(96, 128)],
        &[(0, 0), (17, 17), (192, 192)],
        &[(30, 70), (10, 50), (25, 30)],
        &[(160, 192), (0, 20), (20, 33), (40, 50), (50, 64)],
        &[(200, 201), (90, 150), (4, 17), (1, 2), (3, 5)],
    ];
    for ranges in cases {
        let bytes = authored(ranges);
        let before = bytes.clone();
        for backend in [Backend::Model, Backend::Host] {
            let image = plan(&bytes, backend)
                .link_diagnostic(Default::default())
                .unwrap();
            for offset in 0..192 {
                let address = GuestVa(0x18000 + offset);
                let mut value = [255];
                if (96..128).contains(&offset) {
                    assert!(image.memory().read_exact(address, &mut value).is_err());
                    continue;
                }
                image.memory().read_exact(address, &mut value).unwrap();
                let expected = if offset < 33 {
                    0x33
                } else if (128..137).contains(&offset) {
                    0x34
                } else {
                    0
                };
                assert_eq!(value[0], expected, "before write at {offset}");
                let sealed = ranges
                    .iter()
                    .any(|&(start, end)| start <= offset && offset < end);
                let write = image.memory().write_exact(address, &[0x77]);
                assert_eq!(write.is_err(), sealed, "offset={offset}, ranges={ranges:?}");
            }
            let segments = image.segments();
            for program in [2, 3] {
                let pieces: Vec<_> = segments
                    .iter()
                    .filter(|s| s.program_ordinal == program)
                    .collect();
                assert!(!pieces.is_empty());
                assert!(pieces.iter().all(|s| s.backing == pieces[0].backing));
                let base = if program == 2 { 0x18000 } else { 0x18080 };
                for piece in pieces {
                    assert_eq!(
                        piece.backing_offset as u64,
                        piece.mapping.range().start().0 - base
                    );
                }
            }
            assert_eq!(image.memory().stats().unwrap().backings, 3);
            assert_eq!(
                image.memory().stats().unwrap().mapped_view_bytes,
                image.usage().mapped_view_bytes
            );
            image.close().unwrap();
        }
        assert_eq!(bytes, before);
    }
}

#[test]
fn exact_mapping_and_view_limits_admit_equality_and_reject_one_less() {
    let bytes = authored(&[(1, 17), (35, 40), (65, 135), (150, 151)]);
    let image = plan(&bytes, Backend::Host)
        .link_diagnostic(Default::default())
        .unwrap();
    let usage = image.usage();
    image.close().unwrap();
    plan(&bytes, Backend::Host)
        .link_diagnostic(linked::Limits {
            mappings: usage.mappings,
            mapped_views: usage.mapped_view_bytes,
            workspace: usage.workspace_bound,
        })
        .unwrap()
        .close()
        .unwrap();
    for limits in [
        linked::Limits {
            mappings: usage.mappings - 1,
            ..Default::default()
        },
        linked::Limits {
            mapped_views: usage.mapped_view_bytes - 1,
            ..Default::default()
        },
        linked::Limits {
            workspace: usage.workspace_bound - 1,
            ..Default::default()
        },
    ] {
        let (result, counters) = nw_host::fault_injection::with_fault("create", usize::MAX, || {
            plan(&bytes, Backend::Host).link_diagnostic(limits)
        });
        assert!(result.is_err());
        assert_eq!(counters.matched_calls, 0);
    }
}

#[test]
fn each_actual_host_create_map_and_protect_failure_returns_no_image_and_cleans() {
    let bytes = authored(&[(1, 17), (35, 40), (65, 135), (150, 151)]);
    for point in ["create", "after_create", "map", "protect", "protect_call"] {
        let (_, baseline) = nw_host::fault_injection::with_fault(point, usize::MAX, || {
            plan(&bytes, Backend::Host)
                .link_diagnostic(Default::default())
                .unwrap()
                .close()
                .unwrap()
        });
        assert!(baseline.matched_calls > 0);
        for nth in 1..=baseline.matched_calls {
            let (result, counters) = nw_host::fault_injection::with_fault(point, nth, || {
                plan(&bytes, Backend::Host).link_diagnostic(Default::default())
            });
            let error = result.unwrap_err();
            assert_eq!(error.cleanup, None, "{point}/{nth}");
            assert_eq!(
                (counters.live_backings, counters.live_views),
                (0, 0),
                "{point}/{nth}"
            );
        }
    }
}
