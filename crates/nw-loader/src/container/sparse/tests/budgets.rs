use super::*;

#[test]
fn aggregate_storage_limits_admit_equality_and_reject_one_less() {
    let b = input(&basic(), Role::Main, 0x8000);
    for backend in [Backend::Model, Backend::Host] {
        let checked = plan(&b, backend, Limits::default()).unwrap();
        let cost = checked.cost();
        for field in 0..7 {
            let mut limits = Limits::default();
            let n = match field {
                0 => 1,
                1 => 3,
                2 => b.len(),
                3 => cost.logical_bytes,
                4 => 2,
                5 => cost.rounded_backing_bytes,
                _ => cost.mapped_view_bytes,
            };
            for value in [n, n.saturating_sub(1)] {
                match field {
                    0 => limits.modules = value,
                    1 => limits.headers = value,
                    2 => limits.inputs = value,
                    3 => limits.logical = value,
                    4 => limits.mappings = value,
                    5 => limits.rounded_backings = value,
                    _ => limits.mapped_views = value,
                }
                let result = plan(&b, backend, limits);
                assert_eq!(result.is_ok(), value == n, "field {field}");
            }
        }
    }
    // Input cap is checked before even trying to parse hostile bytes.
    let bad = [0xff; 64];
    let limits = Limits {
        inputs: 63,
        ..Limits::default()
    };
    assert_eq!(
        plan(&bad, Backend::Model, limits).unwrap_err(),
        Error::Limit
    );
    let limits = Limits {
        inspection: dynamic::InspectionLimits {
            workspace: 1,
            ..Default::default()
        },
        ..Limits::default()
    };
    assert_eq!(
        plan(&bad, Backend::Model, limits).unwrap_err(),
        Error::Dynamic(dynamic::Error::Limit)
    );
}

#[test]
fn aggregate_metadata_counts_reads_and_workspace_are_admitted_before_work() {
    let mut p = basic();
    p[0].size = 4096;
    p[0].mem = 4096;
    p[1].size = 11 * 16;
    p[1].mem = p[1].size as u64;
    let mut b = input(&p, Role::Main, 0x8000);
    let tags: [(u64, u64); 11] = [
        (5, 0x8400),
        (10, 4),
        (6, 0x8500),
        (11, 24),
        (0x6100003f, 48),
        (7, 0x8600),
        (8, 24),
        (9, 24),
        (25, 0x8700),
        (27, 16),
        (0, 0),
    ];
    for (i, (tag, value)) in tags.into_iter().enumerate() {
        file_write(&mut b, &p, 0x4100 + i as u64 * 16, &tag.to_le_bytes());
        file_write(&mut b, &p, 0x4108 + i as u64 * 16, &value.to_le_bytes());
    }
    file_write(&mut b, &p, 0x4400, b"\0a\0\0");
    file_write(&mut b, &p, 0x4500, &[0; 48]);
    let mut rela = [0; 24];
    put64(&mut rela, 0, 0x18000);
    put64(&mut rela, 8, 8);
    file_write(&mut b, &p, 0x4600, &rela);
    file_write(&mut b, &p, 0x4700, &[0xff; 16]);
    let usage = plan(&b, Backend::Model, Limits::default())
        .unwrap()
        .inspection_usage();
    assert_eq!(
        (
            usage.records,
            usage.symbols,
            usage.relocations,
            usage.strings,
            usage.arrays
        ),
        (11, 2, 1, 4, 2)
    );
    for field in 0..7 {
        let n = match field {
            0 => usage.records,
            1 => usage.symbols,
            2 => usage.relocations,
            3 => usage.strings,
            4 => usage.arrays,
            5 => usage.reads,
            _ => usage.workspace_peak,
        };
        for value in [n, n - 1] {
            let mut limits = Limits::default();
            let i = &mut limits.inspection;
            match field {
                0 => i.records = value,
                1 => i.symbols = value,
                2 => i.relocations = value,
                3 => i.strings = value,
                4 => i.arrays = value,
                5 => i.reads = value,
                _ => i.workspace = value,
            }
            assert_eq!(
                plan(&b, Backend::Model, limits).is_ok(),
                value == n,
                "field {field}"
            );
        }
    }
    // Each alone fits, the supplied pair exceeds the record cap.
    let mut shared = b.clone();
    let base = elf(&shared);
    put16(&mut shared, base + 16, 0xfe18);
    put64(&mut shared, base + 24, 0);
    let mut limits = Limits::default();
    limits.inspection.records = 21;
    assert_eq!(
        SparseProcessPlan::new(
            &[
                ModuleInput {
                    bytes: &b,
                    placement: placement(Role::Main, 0)
                },
                ModuleInput {
                    bytes: &shared,
                    placement: placement(Role::Shared, 0x100000)
                }
            ],
            Backend::Model,
            limits
        )
        .unwrap_err(),
        Error::Dynamic(dynamic::Error::Limit)
    );
}

#[test]
fn module_and_header_growth_counts_are_linear_and_aggregate_limits_do_not_reset() {
    for n in [2, 8, 64] {
        for headers in [8, 32, 128] {
            let mut p = basic();
            p.resize(
                headers,
                P {
                    kind: 0,
                    flags: 0,
                    file: 0,
                    va: 0,
                    size: 0,
                    mem: 0,
                    align: 0,
                },
            );
            let main = input(&p, Role::Main, 0x8000);
            let shared = input(&p, Role::Shared, 0);
            let inputs: Vec<_> = (0..n)
                .map(|i| ModuleInput {
                    bytes: if i == 0 { &main } else { &shared },
                    placement: ModulePlacement {
                        ordinal: i,
                        role: if i == 0 { Role::Main } else { Role::Shared },
                        bias: i as u64 * 0x100000,
                    },
                })
                .collect();
            let checked =
                SparseProcessPlan::new(&inputs, Backend::Model, Limits::default()).unwrap();
            let cost = checked.cost();
            assert_eq!(cost.mappings, 2 * n);
            assert_eq!(cost.logical_bytes, 5121 * n);
            assert_eq!(checked.inspection_usage().records, n);
            let image = checked.materialize().unwrap();
            assert_eq!(image.memory().stats().unwrap().backings, 2 * n);
            image.close().unwrap();
            let limits = Limits {
                logical: cost.logical_bytes - 1,
                ..Limits::default()
            };
            assert_eq!(
                SparseProcessPlan::new(&inputs, Backend::Model, limits).unwrap_err(),
                Error::Limit
            );
        }
    }
}
#[test]
fn independent_inspector_retains_capacity_and_refunds_late_failure() {
    use dynamic::budget::{Budget, Reservation};
    let mut budget = Budget::new(dynamic::InspectionLimits {
        workspace: 8192,
        ..Default::default()
    });
    let b = input(&basic(), Role::Main, 0x8000);
    let c = Container::parse(&b).unwrap();
    let source = c.program_payloads().unwrap();
    let metadata = dynamic::inspect_budgeted(&source, &mut budget).unwrap();
    let retained = 32 * size_of::<Reservation>()
        + size_of::<dynamic::NamedRecord>()
        + size_of::<dynamic::Attribute>()
        + size_of::<dynamic::Tls>()
        + 5 * size_of::<dynamic::Initialization>();
    assert!(budget.reserve(8192 - retained + 1).is_err());
    let remaining = budget.reserve(8192 - retained).unwrap();
    drop(remaining);
    drop(metadata);
    drop(budget.reserve(8192).unwrap());
    let previous_reads = budget.usage.reads;
    let mut p = basic();
    p[1].size = 32;
    p[1].mem = 32;
    let mut b = input(&p, Role::Main, 0x8000);
    file_write(&mut b, &p, 0x4100, &3u64.to_le_bytes());
    file_write(&mut b, &p, 0x4108, &0xdead0000u64.to_le_bytes());
    let c = Container::parse(&b).unwrap();
    let source = c.program_payloads().unwrap();
    assert_eq!(
        dynamic::inspect_budgeted(&source, &mut budget).unwrap_err(),
        dynamic::Error::Address
    );
    drop(budget.reserve(8192).unwrap());
    assert!(budget.usage.reads > previous_reads);
}
