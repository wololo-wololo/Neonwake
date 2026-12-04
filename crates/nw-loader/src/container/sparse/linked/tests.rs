use super::*;
use crate::container::{
    sparse::{Backend, ModuleInput, ModulePlacement, Role},
    test_fixtures::*,
};

fn inputs() -> Vec<Vec<u8>> {
    let mut import = Spec::importer();
    import.attrs.clear();
    pair(&import, &Spec::provider())
}
#[test]
fn patch_crossing_relro_boundary_is_written_before_exact_byte_sealing() {
    let mut inputs = inputs();
    let target = process(&inputs, Backend::Model).modules()[0]
        .metadata()
        .relocations()[0]
        .target;
    let b = &mut inputs[0];
    let elf = 32 + usize::from(u16::from_le_bytes([b[24], b[25]])) * 32;
    let header = elf + 64 + 3 * 56;
    put64(b, header + 8, 0x8000 + target + 4 - 0x18000);
    put64(b, header + 16, target + 4);
    for backend in [Backend::Model, Backend::Host] {
        let image = process(&inputs, backend)
            .link_diagnostic(Limits::default())
            .unwrap();
        let mut bytes = [0; 8];
        image
            .memory()
            .read_exact(GuestVa(target), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), (1 << 32) + 0x8000);
        assert_eq!(
            image.memory().write_exact(GuestVa(target), &[0; 8]),
            Err(nw_memory::Error::Permission)
        );
        image
            .memory()
            .read_exact(GuestVa(target), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), (1 << 32) + 0x8000);
        image
            .memory()
            .write_exact(GuestVa(target), &[3; 4])
            .unwrap();
        image
            .memory()
            .write_exact(GuestVa(target + 12), &[4])
            .unwrap();
        image.close().unwrap();
    }
}
fn process(inputs: &[Vec<u8>], backend: Backend) -> SparseProcessPlan<'_> {
    SparseProcessPlan::new(
        &inputs
            .iter()
            .enumerate()
            .map(|(i, b)| ModuleInput {
                bytes: b,
                placement: ModulePlacement {
                    ordinal: 100 + i,
                    role: if i == 0 { Role::Main } else { Role::Shared },
                    bias: (i as u64) << 32,
                },
            })
            .collect::<Vec<_>>(),
        backend,
        Default::default(),
    )
    .unwrap()
}
#[test]
fn canonical_relocation_relro_permissions_and_versions_on_both_backends() {
    let inputs = inputs();
    let original = inputs.clone();
    for backend in [Backend::Model, Backend::Host] {
        let plan = process(&inputs, backend);
        let target = GuestVa(plan.modules()[0].metadata().relocations()[0].target);
        let image = plan.link_diagnostic(Limits::default()).unwrap();
        let mut bytes = [0; 8];
        image.memory().read_exact(target, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), (1 << 32) + 0x8000);
        assert_eq!(image.usage().patches, 1);
        assert_eq!(
            image.policy_gate(),
            binding::PolicyGate::ConsoleBindingPolicyUnverified
        );
        assert_eq!(image.segments().len(), 6);
        let pieces = &image.segments()[1..3];
        assert_eq!(pieces[0].backing, pieces[1].backing);
        assert_eq!(pieces[0].backing_offset, 0);
        assert_eq!(pieces[1].backing_offset, 8);
        assert_eq!(
            image.memory().write_exact(GuestVa(0x18000), &[3]),
            Err(nw_memory::Error::Permission)
        );
        assert_eq!(
            image.memory().write_exact(GuestVa(0x8000), &[3]),
            Err(nw_memory::Error::Permission)
        );
        let version = image
            .memory()
            .lease_read(pieces[0].mapping)
            .unwrap()
            .backing_version()
            .unwrap();
        assert_eq!(version, (pieces[0].backing, 3)); // two view copies, one patch
        let alias = image
            .memory()
            .map(
                ByteRange::new(GuestVa(0x200000), 8).unwrap(),
                pieces[0].backing,
                target.0 - 0x18000,
                Protection::Read,
            )
            .unwrap();
        image
            .memory()
            .read_exact(alias.range().start(), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), (1 << 32) + 0x8000);
        assert_eq!(
            image
                .memory()
                .lease_read(alias)
                .unwrap()
                .backing_version()
                .unwrap(),
            version
        );
        image.memory().unmap(alias).unwrap();
        assert_eq!(
            image.memory().stats().unwrap().mapped_view_bytes,
            image.usage().mapped_view_bytes
        );
        image.close().unwrap();
    }
    assert_eq!(inputs, original);
}
#[test]
fn dependency_attributes_and_preallocation_budgets_are_hard_gates() {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let missing = vec![bytes(&spec, Role::Main)];
    assert_eq!(
        process(&missing, Backend::Model)
            .link_diagnostic(Limits::default())
            .unwrap_err()
            .cause,
        Error::MissingDependency
    );
    let unknown = pair(&Spec::importer(), &Spec::provider());
    assert_eq!(
        process(&unknown, Backend::Model)
            .link_diagnostic(Limits::default())
            .unwrap_err()
            .cause,
        Error::Attributes(crate::container::attributes::Refusal {
            module_index: 0,
            attribute_index: 0,
            error: crate::container::attributes::Error::MissingLibrary,
        })
    );
    let inputs = inputs();
    for limits in [
        Limits {
            workspace: 0,
            ..Default::default()
        },
        Limits {
            mappings: 5,
            ..Default::default()
        },
        Limits {
            mapped_views: 1,
            ..Default::default()
        },
    ] {
        let mut calls = 0;
        let result = process(&inputs, Backend::Host).link_with(limits, |_| {
            calls += 1;
            Ok(())
        });
        assert_eq!(result.unwrap_err().cause, Error::Limit);
        assert_eq!(calls, 0, "admission precedes guest storage");
    }
}
#[test]
fn every_construction_write_seal_and_publication_failure_has_no_image() {
    let inputs = inputs();
    let mut phases = Vec::new();
    process(&inputs, Backend::Model)
        .link_with(Limits::default(), |p| {
            phases.push(p);
            Ok(())
        })
        .unwrap()
        .close()
        .unwrap();
    assert!(
        phases.iter().position(|p| *p == "relocate").unwrap()
            < phases.iter().position(|p| *p == "relro-protect").unwrap()
    );
    assert_eq!(phases.last(), Some(&"publish"));
    for backend in [Backend::Model, Backend::Host] {
        for (fail_at, phase) in phases.iter().enumerate() {
            let mut index = 0;
            let (result, counts) = nw_host::fault_injection::with_fault("unused", 1, || {
                process(&inputs, backend).link_with(Limits::default(), |_| {
                    let fail = index == fail_at;
                    index += 1;
                    if fail { Err(Error::Allocation) } else { Ok(()) }
                })
            });
            let error = result.unwrap_err();
            assert_eq!(error.cause, Error::Allocation);
            assert_eq!(error.cleanup, None);
            assert_eq!(
                (counts.live_backings, counts.live_views),
                (0, 0),
                "phase {}",
                phase
            );
        }
    }
}
#[test]
fn finalization_failure_keeps_primary_and_actual_cleanup_error() {
    let inputs = inputs();
    for point in ["unmap", "close"] {
        let (result, report) = nw_host::fault_injection::with_fault(point, 1, || {
            process(&inputs, Backend::Host).link_with(Limits::default(), |p| {
                if p == "publish" {
                    Err(Error::Allocation)
                } else {
                    Ok(())
                }
            })
        });
        let error = result.unwrap_err();
        assert_eq!(error.cause, Error::Allocation);
        let cleanup = error.cleanup.unwrap();
        assert_eq!(cleanup.failed_views, usize::from(point == "unmap"));
        assert_eq!(cleanup.failed_backings, usize::from(point == "close"));
        assert_eq!(report.suppressed_unmaps + report.suppressed_closes, 1);
    }
}
#[test]
fn tls_calculation_capture_and_publication_faults_never_escape_storage() {
    struct TestTls;
    impl tls::Resolver for TestTls {
        fn prepare(&mut self, _: &SparseProcessPlan<'_>, _: usize) -> Result<usize, tls::Error> {
            Ok(0)
        }
        fn value(&self, _: tls::Request) -> Result<u64, tls::Error> {
            Ok(1)
        }
    }
    let mut import = Spec::importer();
    import.attrs.clear();
    import.symbols[0].kind = 6;
    import.relocs = vec![(16, 1)];
    let mut provider = Spec::provider();
    provider.tls = true;
    provider.symbols[0].kind = 6;
    provider.symbols[0].value = 0;
    let inputs = pair(&import, &provider);
    for point in [
        "tls-resolve",
        "relocate",
        "tls-snapshot",
        "relro-protect",
        "publish",
    ] {
        let (result, counts) = nw_host::fault_injection::with_fault("unused", 1, || {
            process(&inputs, Backend::Host).link_tls_with(Default::default(), TestTls, |p| {
                if p == point {
                    Err(Error::Allocation)
                } else {
                    Ok(())
                }
            })
        });
        let error = result.unwrap_err();
        assert_eq!(error.cause, Error::Allocation);
        assert_eq!(error.cleanup, None);
        assert_eq!((counts.live_backings, counts.live_views), (0, 0));
    }
}

#[test]
fn headroom_preserves_relocated_bytes_relro_identity_and_policy_gates() {
    let inputs = inputs();
    let original = inputs.clone();
    for backend in [Backend::Model, Backend::Host] {
        let plan = process(&inputs, backend);
        let target = GuestVa(plan.modules()[0].metadata().relocations()[0].target);
        let image = plan
            .with_memory_headroom(16 << 10)
            .unwrap()
            .link_diagnostic(Limits::default())
            .unwrap();
        let before = image.memory().stats().unwrap();
        assert_eq!(image.plan().memory_headroom(), 16 << 10);
        assert_eq!(before.logical_bytes, image.plan().cost().logical_bytes);
        let piece = &image.segments()[1];
        let version = image
            .memory()
            .lease_read(piece.mapping)
            .unwrap()
            .backing_version()
            .unwrap();
        assert_eq!(version, (piece.backing, 3));
        let added = image.memory().allocate(16 << 10).unwrap();
        assert_eq!(image.memory().allocate(1), Err(nw_memory::Error::Capacity));
        let region = ByteRange::new(GuestVa(0x20_0000), 16 << 10).unwrap();
        let mapping = image
            .memory()
            .map(region, added, 0, Protection::ReadWrite)
            .unwrap();
        image
            .memory()
            .write_exact(region.start(), &[0x5a; 16])
            .unwrap();
        let mut bytes = [0; 8];
        image.memory().read_exact(target, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), (1 << 32) + 0x8000);
        assert_eq!(
            image.memory().write_exact(GuestVa(0x18000), &[0; 8]),
            Err(nw_memory::Error::Permission)
        );
        assert_eq!(
            image
                .memory()
                .lease_read(piece.mapping)
                .unwrap()
                .backing_version()
                .unwrap(),
            version
        );
        assert_eq!(
            image.policy_gate(),
            binding::PolicyGate::ConsoleBindingPolicyUnverified
        );
        assert_eq!(image.extension_gate(), tls::Gate::PolicyUnverified);
        image.memory().unmap(mapping).unwrap();
        image.memory().free(added).unwrap();
        assert_eq!(image.memory().stats().unwrap(), before);
        image.close().unwrap();
    }
    assert_eq!(inputs, original);
}
#[test]
fn resolver_sees_each_missing_dependency_index_and_refuses_before_storage() {
    use crate::container::linkage::{Identity, LinkageReport, Outcome};
    use std::{cell::RefCell, rc::Rc};
    struct Probe {
        refuse: bool,
        supply: bool,
        asked: Rc<RefCell<Vec<usize>>>,
    }
    impl services::Resolver for Probe {
        type Token = ();
        type Guests<'r> = u32;
        fn slots(&self) -> usize {
            0
        }
        fn workspace_bound(&self) -> usize {
            0
        }
        fn find(&self, _: Identity<'_>) -> Result<Option<()>, services::Error> {
            Ok(None)
        }
        fn index(&self, _: ()) -> Result<usize, services::Error> {
            Err(services::Error::Identity)
        }
        fn check_guests<'r>(&'r self, _: &'r LinkageReport<'r>) -> Result<u32, services::Error> {
            if self.refuse {
                Err(services::Error::Conflict)
            } else {
                Ok(7)
            }
        }
        fn supplies(&self, guests: &u32, report: &LinkageReport<'_>, dependency: usize) -> bool {
            assert_eq!(*guests, 7, "the gate passes this report's own facts");
            assert_eq!(
                report.dependencies()[dependency].outcome,
                Outcome::MissingProvider
            );
            self.asked.borrow_mut().push(dependency);
            self.supply
        }
    }
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    spec.names.push((1, 0, 0, b"lib.so".to_vec()));
    let inputs = vec![bytes(&spec, Role::Main)];
    for (refuse, supply, expected, asked) in [
        (
            true,
            true,
            Some(Error::Services(services::Error::Conflict)),
            vec![],
        ),
        (false, false, Some(Error::MissingDependency), vec![0]),
        (false, true, None, vec![0, 1]),
    ] {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut calls = 0;
        let result = process(&inputs, Backend::Model).link_adapters_with(
            Limits::default(),
            tls::NoTls,
            Probe {
                refuse,
                supply,
                asked: seen.clone(),
            },
            services::unused_layout(),
            |_| {
                calls += 1;
                Ok(())
            },
        );
        match expected {
            Some(cause) => {
                assert_eq!(result.unwrap_err().cause, cause);
                assert_eq!(calls, 0, "refusal precedes guest storage");
            }
            None => result.unwrap().close().unwrap(),
        }
        assert_eq!(*seen.borrow(), asked);
    }
}
