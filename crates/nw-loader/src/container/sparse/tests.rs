use super::*;
use crate::container::test_fixtures::*;
use nw_memory::{GuestVa, Memory, Protection};

mod budgets;
mod headroom;
mod layout_cases;
mod linkage;

fn basic() -> Vec<P> {
    vec![
        load(0x4000, 0x8000, 512, 1024, 5),
        P {
            kind: 2,
            flags: 4,
            file: 0x4100,
            va: 0x8100,
            size: 16,
            mem: 16,
            align: 8,
        },
        load(0x8000, 0x18000, 13, 4097, 6),
    ]
}
fn elf(b: &[u8]) -> usize {
    32 + usize::from(u16::from_le_bytes([b[24], b[25]])) * 32
}
fn placement(role: Role, bias: u64) -> ModulePlacement {
    ModulePlacement {
        ordinal: usize::from(role == Role::Shared),
        role,
        bias,
    }
}
fn layout(b: &[u8], role: Role, bias: u64) -> Result<SparseModulePlan<'_>, Error> {
    SparseModulePlan::new(
        Container::parse(b)?.program_payloads()?,
        placement(role, bias),
    )
}
fn plan(b: &[u8], backend: Backend, limits: Limits) -> Result<SparseProcessPlan<'_>, Error> {
    SparseProcessPlan::new(
        &[ModuleInput {
            bytes: b,
            placement: placement(Role::Main, 0),
        }],
        backend,
        limits,
    )
}

#[test]
fn exact_bytes_bss_holes_permissions_versions_and_canonical_aliases() {
    let mut p = basic();
    p.extend([
        load(0xc000, 0x24000, 7, 9, 0),
        load(0x10000, 0x34000, 11, 16, 1),
        load(0, 0x44000, 0, 4096, 4),
    ]);
    let b = input(&p, Role::Main, 0x8000);
    let before = b.clone();
    for backend in [Backend::Model, Backend::Host] {
        let checked = plan(&b, backend, Limits::default()).unwrap();
        assert_eq!(checked.cost().mappings, 5);
        assert_eq!(checked.cost().copy_chunks, 4);
        let image = checked.materialize().unwrap();
        for (i, s) in image.segments().iter().enumerate() {
            let declared = &p[s.program_ordinal];
            assert_eq!(
                image.plan().modules()[0].layout().segments()[i].declared_flags(),
                declared.flags
            );
            let mut out = vec![0xff; declared.mem as usize];
            if declared.flags == 0 {
                assert_eq!(
                    image.memory().read_exact(GuestVa(declared.va), &mut out),
                    Err(nw_memory::Error::Permission)
                );
                assert_eq!(
                    image.memory().write_exact(GuestVa(declared.va), &[1]),
                    Err(nw_memory::Error::Permission)
                );
            } else {
                image
                    .memory()
                    .read_exact(GuestVa(declared.va), &mut out)
                    .unwrap();
                let mut expected = vec![0x31 + s.program_ordinal as u8; declared.size];
                if s.program_ordinal == 0 {
                    expected[0x100..0x110].fill(0);
                }
                assert_eq!(&out[..declared.size], expected);
                assert!(out[declared.size..].iter().all(|&b| b == 0));
                assert_eq!(
                    image
                        .memory()
                        .lease_read(s.mapping)
                        .unwrap()
                        .backing_version()
                        .unwrap(),
                    (s.backing, u64::from(declared.size != 0))
                );
                if declared.flags != 6 {
                    assert_eq!(
                        image.memory().write_exact(GuestVa(declared.va), &[1]),
                        Err(nw_memory::Error::Permission)
                    );
                }
            }
            let alias = image
                .memory()
                .map(
                    ByteRange::new(GuestVa(0x1000000), declared.mem).unwrap(),
                    s.backing,
                    0,
                    Protection::Read,
                )
                .unwrap();
            let mut initialized = vec![0; declared.size];
            if !initialized.is_empty() {
                image
                    .memory()
                    .read_exact(GuestVa(0x1000000), &mut initialized)
                    .unwrap();
                if declared.flags == 0 {
                    assert_eq!(
                        initialized,
                        vec![0x31 + s.program_ordinal as u8; declared.size]
                    );
                }
            }
            image.memory().unmap(alias).unwrap();
        }
        for hole in [0x8400, 0x10000, 0x19001, 0x24009] {
            assert!(image.memory().read_exact(GuestVa(hole), &mut [0]).is_err());
        }
        let data = &image.segments()[1];
        let alias = image
            .memory()
            .map(
                ByteRange::new(GuestVa(0x1000000), 8).unwrap(),
                data.backing,
                3,
                Protection::ReadWrite,
            )
            .unwrap();
        {
            let mut lease = image.memory().lease(alias).unwrap();
            assert_eq!(lease.backing_offset(), 3);
            lease.write(GuestVa(0x1000000), &[91]).unwrap();
            assert_eq!(lease.backing_version().unwrap(), (data.backing, 2));
        }
        let mut out = [0];
        image
            .memory()
            .read_exact(GuestVa(0x18003), &mut out)
            .unwrap();
        assert_eq!(out, [91]);
        // Explicit finalization includes aliases, without counter-based OS claims.
        image.close().unwrap();
    }
    assert_eq!(b, before);
}

#[test]
fn growth_does_not_depend_on_file_or_guest_holes() {
    for size in [4096, 1 << 20, 65 << 20] {
        let mut p = basic();
        p[2].size = size;
        p[2].mem = size as u64 + 17;
        p[2].va = 1 << 40;
        p[2].file = (256 << 20) - size as u64;
        p[2].va += p[2].file % LAYOUT_PAGE;
        let b = input(&p, Role::Main, 0x8000);
        for backend in [Backend::Model, Backend::Host] {
            let checked = plan(&b, backend, Limits::default()).unwrap();
            let cost = checked.cost();
            assert_eq!(cost.mappings, 2);
            assert_eq!(cost.logical_bytes, 1024 + size + 17);
            assert_eq!(cost.copy_chunks, 1 + size.div_ceil(COPY_CHUNK));
            assert_eq!(cost.initialized_bytes, size + 512);
            assert_eq!(cost.zero_bytes, 529);
            assert_eq!(
                checked.modules()[0].layout().reconstruction_status(),
                Err(super::super::Error::Limit)
            );
            let image = checked.materialize().unwrap();
            let s = &image.segments()[1];
            assert_eq!(
                image
                    .memory()
                    .lease_read(s.mapping)
                    .unwrap()
                    .backing_version()
                    .unwrap()
                    .1,
                size.div_ceil(COPY_CHUNK) as u64
            );
            let mut tail = [0xff; 18];
            image
                .memory()
                .read_exact(GuestVa(p[2].va + size as u64 - 1), &mut tail)
                .unwrap();
            assert_eq!(tail[0], 0x33);
            assert_eq!(&tail[1..], &[0; 17]);
            image.close().unwrap();
        }
    }
}

#[test]
fn failed_phase_never_publishes_any_module_and_preserves_existing_memory() {
    let mut p = basic();
    p[2].size = 2 * COPY_CHUNK + 3;
    p[2].mem = p[2].size as u64;
    let b = input(&p, Role::Main, 0x8000);
    let external = Memory::with_backend(1, Backend::Model);
    let id = external.allocate(1).unwrap();
    external
        .map(
            ByteRange::new(GuestVa(0x4000), 1).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    external.write_exact(GuestVa(0x4000), &[93]).unwrap();
    for backend in [Backend::Model, Backend::Host] {
        for (point, nth) in [
            ("reserve", 1),
            ("allocate", 2),
            ("map", 2),
            ("read", 4),
            ("write", 4),
            ("protect", 2),
            ("publish", 1),
        ] {
            let mut count = 0;
            let error = plan(&b, backend, Limits::default())
                .unwrap()
                .build(|p| {
                    if p == point {
                        count += 1;
                        if count == nth {
                            return Err(Error::Memory(nw_memory::Error::Host(-123)));
                        }
                    }
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(count, nth);
            assert_eq!(error.cause, Error::Memory(nw_memory::Error::Host(-123)));
            assert_eq!(error.cleanup, None);
            let mut out = [0];
            external.read_exact(GuestVa(0x4000), &mut out).unwrap();
            assert_eq!(out, [93]);
        }
    }
    external.close_private().unwrap();
}

#[test]
fn host_failures_release_ordinary_builds_and_report_actual_unreleased_cleanup() {
    use nw_host::fault_injection::with_fault;
    let b = input(&basic(), Role::Main, 0x8000);
    for (point, nth) in [("create", 2), ("map", 2), ("protect", 1)] {
        let (error, report) = with_fault(point, nth, || {
            plan(&b, Backend::Host, Limits::default())
                .unwrap()
                .materialize()
                .unwrap_err()
        });
        assert_eq!(error.cleanup, None);
        assert!(matches!(error.cause, Error::Memory(_)));
        assert_eq!((report.live_backings, report.live_views), (0, 0));
        assert_eq!((report.suppressed_closes, report.suppressed_unmaps), (0, 0));
        assert_eq!(report.matched_calls, nth);
    }
    for point in ["unmap", "close"] {
        let (error, report) = with_fault(point, 1, || {
            plan(&b, Backend::Host, Limits::default())
                .unwrap()
                .build(|phase| {
                    if phase == "publish" {
                        Err(Error::Layout)
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err()
        });
        assert_eq!(error.cause, Error::Layout);
        let cleanup = error.cleanup.expect("must report failed OS finalization");
        assert_eq!(cleanup.failed_views, usize::from(point == "unmap"));
        assert_eq!(cleanup.failed_backings, usize::from(point == "close"));
        assert_eq!(report.matched_calls, 2); // one attempt per owner, no retry
        assert_eq!(report.suppressed_closes, usize::from(point == "close"));
        assert_eq!(report.suppressed_unmaps, usize::from(point == "unmap"));
        // Logical counters hit zero despite one known unreleased kernel resource.
        assert_eq!((report.live_backings, report.live_views), (0, 0));
    }
}
