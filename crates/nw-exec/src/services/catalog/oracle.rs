use crate::services::{
    Provider, ProviderKey, Registry, Service,
    catalog::{Catalog, Coverage},
};
use nw_loader::container::{
    binding::Resolution,
    sparse::{
        Role,
        linked::{
            self,
            services::{Error, Layout, Resolver},
            tls::NoTls,
        },
    },
    test_fixtures::{Spec, bytes, checked, get64, put64},
};
use nw_memory::{ByteRange, GuestVa};

const NIDS: [&[u8]; 7] = [
    b"ABCDEFGHIJK",
    b"BCDEFGHIJKL",
    b"CDEFGHIJKLM",
    b"DEFGHIJKLMN",
    b"EFGHIJKLMNO",
    b"FGHIJKLMNOP",
    b"GHIJKLMNOPQ",
];
fn declarations(split: bool) -> (Vec<Provider>, Vec<(ProviderKey<'static>, Service)>) {
    let pairs: Vec<_> = Service::ALL[..7]
        .iter()
        .zip(NIDS)
        .enumerate()
        .map(|(i, (&service, nid))| {
            (
                ProviderKey {
                    module: b"module",
                    library: if split && i == 1 {
                        b"other"
                    } else {
                        b"library"
                    },
                    nid,
                    module_version: 0x102,
                    library_version: 7,
                },
                service,
            )
        })
        .collect();
    (
        pairs
            .iter()
            .map(|(key, service)| service.provider(*key))
            .collect(),
        pairs,
    )
}
fn catalog() -> Catalog {
    let (providers, pairs) = declarations(false);
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[Coverage {
            module: b"module",
            version: 0x102,
        }],
        &[],
        &[],
        1 << 20,
    )
    .unwrap()
}
fn inputs(kind: u32) -> Vec<Vec<u8>> {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.relocs = vec![(kind, 1)];
    vec![bytes(&spec, Role::Main)]
}
fn layout(base: u64) -> Layout {
    Layout::new(GuestVa(base), &[]).unwrap()
}

#[test]
fn service_addends_never_redirect_entry_slots_and_glob_dat_ignores_them() {
    for kind in [1, 6, 7] {
        for addend in [i64::MIN, -16, -1, 0, 1, 16, i64::MAX] {
            let mut input = inputs(kind);
            let target = checked(&input).modules()[0].metadata().relocations()[0].target;
            let physical = get64(&input[0], 32 + 3 * 32 + 8) as usize;
            put64(
                &mut input[0],
                physical + (target - 0x18000 - 24 + 16) as usize,
                addend as u64,
            );
            let result = checked(&input).link_diagnostic_with_services(
                Default::default(),
                NoTls,
                catalog(),
                layout(0x60000000),
            );
            if kind != 6 && addend != 0 {
                assert_eq!(
                    result.unwrap_err().cause,
                    linked::Error::Patches(nw_loader::container::patches::Error::ServiceAddend)
                );
            } else {
                let image = result.unwrap();
                let Resolution::Service { entry, .. } = image.bindings()[1] else {
                    panic!()
                };
                let mut actual = [0; 8];
                image
                    .memory()
                    .read_exact(GuestVa(target), &mut actual)
                    .unwrap();
                assert_eq!(u64::from_le_bytes(actual), entry.0);
                let owned = image.service_target(entry).unwrap();
                assert_eq!(
                    owned.catalog().handler(owned.token()),
                    Ok(Service::FileOpen)
                );
                image.close().unwrap();
            }
        }
    }
}

#[test]
fn family_completion_is_scoped_and_elf_needed_is_not_module_coverage() {
    let (providers, pairs) = declarations(true);
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs,
            &[],
            &[],
            &[],
            1 << 20
        ),
        Err(Error::Ownership)
    ));
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let before = vec![bytes(&spec, Role::Main)];
    checked(&before)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout(0x60000000))
        .unwrap()
        .close()
        .unwrap();
    spec.names.push((1, 0, 0, b"module".to_vec()));
    let after = vec![bytes(&spec, Role::Main)];
    assert_eq!(
        checked(&after)
            .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout(0x60000000))
            .unwrap_err()
            .cause,
        linked::Error::MissingDependency
    );
}

#[test]
fn service_layout_checks_page_padding_upper_limit_and_exact_reservation_edges() {
    let input = inputs(7);
    let width = 7 * 16;
    for (base, accepted) in [
        (0x9000, false),
        ((1u64 << 47) - width, true),
        ((1u64 << 47) - width + 16, false),
    ] {
        let result = checked(&input).link_diagnostic_with_services(
            Default::default(),
            NoTls,
            catalog(),
            layout(base),
        );
        if accepted {
            result.unwrap().close().unwrap();
        } else {
            assert_eq!(
                result.unwrap_err().cause,
                linked::Error::Services(Error::Layout)
            );
        }
    }
    for (start, accepted) in [(0x60000000 + width, true), (0x60000000 + width - 1, false)] {
        let reserved = Layout::new(
            GuestVa(0x60000000),
            &[ByteRange::new(GuestVa(start), 32).unwrap()],
        )
        .unwrap();
        let result = checked(&input).link_diagnostic_with_services(
            Default::default(),
            NoTls,
            catalog(),
            reserved,
        );
        if accepted {
            result.unwrap().close().unwrap();
        } else {
            assert_eq!(
                result.unwrap_err().cause,
                linked::Error::Services(Error::Layout)
            );
        }
    }
}

#[test]
fn catalog_and_preparation_charge_exact_owned_metadata() {
    let bound = catalog().workspace_bound();
    for (budget, accepted) in [(bound, true), (bound - 1, false)] {
        let (providers, pairs) = declarations(false);
        let result = Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs,
            &[Coverage {
                module: b"module",
                version: 0x102,
            }],
            &[],
            &[],
            budget,
        );
        assert_eq!(result.is_ok(), accepted);
    }
    let input = inputs(7);
    let image = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout(0x60000000))
        .unwrap();
    let workspace = image.usage().workspace_bound;
    image.close().unwrap();
    for (budget, accepted) in [(workspace, true), (workspace - 1, false)] {
        let result = checked(&input).link_diagnostic_with_services(
            linked::Limits {
                workspace: budget,
                ..Default::default()
            },
            NoTls,
            catalog(),
            layout(0x60000000),
        );
        if accepted {
            result.unwrap().close().unwrap();
        } else {
            assert_eq!(result.unwrap_err().cause, linked::Error::Limit);
        }
    }
}

#[test]
fn a_foreign_token_cannot_acquire_a_different_handler_at_the_same_slot() {
    let input = inputs(7);
    let first = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout(0x60000000))
        .unwrap();
    let Resolution::Service { entry, .. } = first.bindings()[1] else {
        panic!()
    };
    let token = first.service_target(entry).unwrap().token();
    let (_, mut pairs) = declarations(false);
    let first_service = pairs[0].1;
    pairs[0].1 = pairs[1].1;
    pairs[1].1 = first_service;
    let providers: Vec<_> = pairs
        .iter()
        .map(|(key, service)| service.provider(*key))
        .collect();
    let second_catalog = Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[Coverage {
            module: b"module",
            version: 0x102,
        }],
        &[],
        &[],
        1 << 20,
    )
    .unwrap();
    let second = checked(&input)
        .link_diagnostic_with_services(
            Default::default(),
            NoTls,
            second_catalog,
            layout(0x60000000),
        )
        .unwrap();
    let target = second.service_target(entry).unwrap();
    assert_eq!(
        target.catalog().handler(target.token()),
        Ok(Service::FileClose)
    );
    assert_eq!(target.catalog().handler(token), Err(Error::Stale));
    first.close().unwrap();
    assert_eq!(target.catalog().provider(token), Err(Error::Stale));
    second.close().unwrap();
}
