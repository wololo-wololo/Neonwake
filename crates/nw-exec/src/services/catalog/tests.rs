use super::*;
use nw_loader::container::{
    binding::Resolution,
    sparse::{
        Role,
        linked::{self, services::Layout, tls::NoTls},
    },
    test_fixtures::*,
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
fn declarations() -> (Vec<Provider>, Vec<(ProviderKey<'static>, Service)>) {
    let pairs: Vec<_> = Service::ALL[..7]
        .iter()
        .zip(NIDS)
        .map(|(&s, nid)| {
            (
                ProviderKey {
                    module: b"module",
                    library: b"library",
                    nid,
                    module_version: 0x102,
                    library_version: 7,
                },
                s,
            )
        })
        .collect();
    (pairs.iter().map(|(k, s)| s.provider(*k)).collect(), pairs)
}
fn catalog() -> Catalog {
    let (providers, pairs) = declarations();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[Coverage {
            module: b"module",
            version: 0x102,
        }],
        1 << 20,
    )
    .unwrap()
}
fn layout() -> Layout {
    Layout::new(GuestVa(0x60000000), &[]).unwrap()
}
fn inputs() -> Vec<Vec<u8>> {
    let mut import = Spec::importer();
    import.attrs.clear();
    import.relocs.push((1, 1));
    vec![bytes(&import, Role::Main)]
}
#[test]
fn exact_service_tokens_are_stable_retained_non_native_and_generation_checked() {
    let input = inputs();
    let image = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
        .unwrap();
    let Resolution::Service { entry, .. } = image.bindings()[1] else {
        panic!("expected service binding")
    };
    for r in image.plan().modules()[0].metadata().relocations() {
        let mut bytes = [0; 8];
        image
            .memory()
            .read_exact(GuestVa(r.target), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), entry.0);
    }
    assert!(image.memory().read_exact(entry, &mut [0]).is_err());
    let target = image.service_target(entry).unwrap();
    let token = target.token();
    assert_eq!(target.catalog().handler(token), Ok(Service::FileOpen));
    assert_eq!(target.catalog().provider(token).unwrap().key.nid, NIDS[0]);
    assert!(image.service_target(GuestVa(entry.0 + 1)).is_none());
    assert!(
        image.service_target(GuestVa(entry.0 + 16)).is_none(),
        "unused slots are not bound"
    );
    let second = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
        .unwrap();
    let other = second.service_target(entry).unwrap();
    assert_eq!(other.catalog().handler(token), Err(Error::Stale));
    image.close().unwrap();
    assert_eq!(other.catalog().handler(token), Err(Error::Stale));
    second.close().unwrap();
}
#[test]
fn provider_status_signature_handlers_family_and_manifest_are_separate_gates() {
    let (mut providers, pairs) = declarations();
    for status in [Status::DiagnosticTrap, Status::Unsupported] {
        providers[0].status = status;
        assert!(matches!(
            Catalog::new(Registry::new(&providers).unwrap(), &pairs, &[], 1 << 20),
            Err(Error::Unsupported)
        ));
    }
    providers[0].status = Status::Implemented;
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs[1..],
            &[],
            1 << 20
        ),
        Err(Error::Unhandled)
    ));
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers[..6]).unwrap(),
            &pairs[..6],
            &[],
            1 << 20
        ),
        Err(Error::Ownership)
    ));
    providers[0].signature = Service::FileClose.signature();
    assert!(matches!(
        Catalog::new(Registry::new(&providers).unwrap(), &pairs, &[], 1 << 20),
        Err(Error::Signature)
    ));
    let (providers, pairs) = declarations();
    let no_manifest =
        Catalog::new(Registry::new(&providers).unwrap(), &pairs, &[], 1 << 20).unwrap();
    assert_eq!(
        checked(&inputs())
            .link_diagnostic_with_services(Default::default(), NoTls, no_manifest, layout())
            .unwrap_err()
            .cause,
        linked::Error::MissingDependency
    );
}
#[test]
fn version_kind_guest_conflicts_and_layout_collisions_never_fall_back() {
    for case in 0..3 {
        let mut import = Spec::importer();
        import.attrs.clear();
        match case {
            0 => import.names[1].2 += 1,
            1 => import.symbols[0].kind = 1,
            _ => import.symbols[0].binding = 2,
        }
        let input = vec![bytes(&import, Role::Main)];
        assert!(
            checked(&input)
                .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
                .is_err()
        );
    }
    let mut import = Spec::importer();
    import.attrs.clear();
    let input = pair(&import, &Spec::provider());
    assert_eq!(
        checked(&input)
            .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
            .unwrap_err()
            .cause,
        linked::Error::Services(Error::Conflict)
    );
    for collision in [
        Layout::new(GuestVa(0x8000), &[]).unwrap(),
        Layout::new(
            GuestVa(0x60000000),
            &[ByteRange::new(GuestVa(0x60000010), 4096).unwrap()],
        )
        .unwrap(),
    ] {
        assert_eq!(
            checked(&inputs())
                .link_diagnostic_with_services(Default::default(), NoTls, catalog(), collision)
                .unwrap_err()
                .cause,
            linked::Error::Services(Error::Layout)
        );
    }
}
