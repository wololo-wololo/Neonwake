//! Authored catalog data objects (#130): owned guard and process-name storage
//! bound through a diagnostic link, explicit-value and identity refusals,
//! guest conflicts and token spaces. No private input.
use super::super::{Catalog, Coverage, Token};
use super::*;
use crate::services::{Registry, Service};
use nw_loader::container::{
    binding::Resolution,
    linkage::{Identity, LinkageReport},
    sparse::{
        Role,
        linked::{
            self, DiagnosticLinkedImage,
            services::{Layout, Resolver},
            tls::NoTls,
        },
    },
    test_fixtures::*,
};
use nw_memory::GuestVa;

const FILE_NIDS: [&[u8]; 7] = [
    b"ABCDEFGHIJK",
    b"BCDEFGHIJKL",
    b"CDEFGHIJKLM",
    b"DEFGHIJKLMN",
    b"EFGHIJKLMNO",
    b"FGHIJKLMNOP",
    b"GHIJKLMNOPQ",
];
const GUARD_NID: &[u8] = b"GUARDOBJECT";
const NAME_NID: &[u8] = b"PROGRAMNAME";
const OBJECTS: u64 = 0x7000_0000;
const WORKSPACE: usize = 1 << 20;
static GUARD: [u8; GUARD_BYTES] = {
    let mut g = [0; GUARD_BYTES];
    let mut i = 0;
    while i < GUARD_BYTES {
        g[i] = 0x5a ^ (i as u8).wrapping_mul(7);
        i += 1;
    }
    g
};

fn key(nid: &'static [u8]) -> ProviderKey<'static> {
    ProviderKey {
        module: b"module",
        library: b"library",
        nid,
        module_version: 0x102,
        library_version: 7,
    }
}
fn services_covering(coverage: &[Coverage]) -> Catalog {
    let pairs: Vec<_> = Service::ALL[..7]
        .iter()
        .zip(FILE_NIDS)
        .map(|(&s, nid)| (key(nid), s))
        .collect();
    let providers: Vec<_> = pairs.iter().map(|(k, s)| s.provider(*k)).collect();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        coverage,
        &[],
        &[],
        WORKSPACE,
    )
    .unwrap()
}
fn services() -> Catalog {
    services_covering(&[Coverage {
        module: b"module",
        version: 0x102,
    }])
}
fn entries() -> [(ProviderKey<'static>, DataObject); 2] {
    [
        (key(GUARD_NID), DataObject::StackGuard),
        (key(NAME_NID), DataObject::ProcessName),
    ]
}
fn values(argv0: &'static [u8]) -> ObjectValues<'static> {
    ObjectValues {
        guard: Some(&GUARD),
        argv0: Some(argv0),
    }
}
fn catalog() -> Catalog {
    services()
        .with_objects(&entries(), values(b"/app0/sub/run.bin"), WORKSPACE)
        .unwrap()
}
fn layout() -> Layout {
    Layout::new(GuestVa(0x6000_0000), &[])
        .unwrap()
        .with_objects(GuestVa(OBJECTS))
        .unwrap()
}
fn object(nid: &[u8]) -> Sym {
    Sym {
        name: [nid, b"#B#C"].concat(),
        kind: 1,
        ..Sym::import()
    }
}
/// A FileOpen call, two guard uses (GLOB_DAT, 64-bit) and a process-name use.
fn importer() -> Spec {
    let mut a = Spec::importer();
    a.attrs.clear();
    a.symbols.extend([object(GUARD_NID), object(NAME_NID)]);
    a.relocs.extend([(6, 2), (1, 2), (6, 3)]);
    a
}
fn link(
    inputs: &[Vec<u8>],
    catalog: Catalog,
) -> Result<DiagnosticLinkedImage<'_, NoTls, Catalog>, linked::BuildError> {
    checked(inputs).link_diagnostic_with_services(Default::default(), NoTls, catalog, layout())
}
fn word(image: &DiagnosticLinkedImage<'_, NoTls, Catalog>, at: u64) -> u64 {
    let mut b = [0; 8];
    image.memory().read_exact(GuestVa(at), &mut b).unwrap();
    u64::from_le_bytes(b)
}

#[test]
fn guard_and_process_name_bind_to_owned_canonical_storage() {
    let inputs = vec![bytes(&importer(), Role::Main)];
    let image = link(&inputs, catalog()).unwrap();
    let relocations = image.plan().modules()[0].metadata().relocations();
    let [call, guard_got, guard_abs, name_got] =
        [0, 1, 2, 3].map(|i| word(&image, relocations[i].target));
    assert!(image.service_target(GuestVa(call)).is_some());
    assert_eq!(guard_got, guard_abs);
    assert_eq!(
        guard_got, OBJECTS,
        "the guard is declaration 0 in key order"
    );
    let mut guard = [0; GUARD_BYTES];
    image
        .memory()
        .read_exact(GuestVa(guard_got), &mut guard)
        .unwrap();
    assert_eq!(guard, GUARD);
    // The process-name object holds the guest address of the owned basename.
    assert_eq!(name_got, OBJECTS + GUARD_BYTES as u64);
    let string = word(&image, name_got);
    assert_eq!(string, OBJECTS + GUARD_BYTES as u64 + 8);
    let mut name = [0xff; 8];
    image
        .memory()
        .read_exact(GuestVa(string), &mut name)
        .unwrap();
    assert_eq!(&name, b"run.bin\0");
    assert!(matches!(
        image.bindings()[2],
        Resolution::Object {
            slot: 0,
            size: 64,
            ..
        }
    ));
    assert!(matches!(
        image.bindings()[3],
        Resolution::Object {
            slot: 1,
            size: 8,
            ..
        }
    ));
    // Object and service tokens are separate spaces of one catalog.
    let target = image.object_target(GuestVa(guard_got)).unwrap();
    let catalog = target.catalog();
    assert_eq!(catalog.object(target.token()), Ok(DataObject::StackGuard));
    assert_eq!(catalog.handler(target.token()), Err(Error::Stale));
    let name_target = image.object_target(GuestVa(name_got)).unwrap();
    assert_eq!(
        catalog.object(name_target.token()),
        Ok(DataObject::ProcessName)
    );
    assert!(image.object_target(GuestVa(string)).is_none());
    let service = image.service_target(GuestVa(call)).unwrap();
    assert_eq!(catalog.object(service.token()), Err(Error::Stale));
    // A token from an identical catalog with another generation is stale.
    assert_eq!(self::catalog().object(target.token()), Err(Error::Stale));
    image.close().unwrap();
}

#[test]
fn process_name_is_the_basename_of_the_explicit_argv0() {
    for (argv0, expected) in [
        (&b"run.bin"[..], &b"run.bin\0"[..]),
        (b"/a/b/c", b"c\0"),
        (b"/a/b/", b"\0"),
        (b"", b"\0"),
        (b"a//b", b"b\0"),
    ] {
        let objects = Objects::new(&entries(), values(argv0)).unwrap();
        assert_eq!(objects.count(), 3);
        let decl = objects.decl(2).unwrap();
        assert_eq!(decl.init, ObjectInit::Bytes(expected), "{argv0:?}");
        assert_eq!(decl.size, expected.len() as u64);
    }
}

type Case<'a> = (
    &'static str,
    Vec<(ProviderKey<'static>, DataObject)>,
    ObjectValues<'a>,
    Error,
);
#[test]
fn missing_invented_or_ambiguous_objects_refuse() {
    let zero_word = {
        let mut g = GUARD;
        g[..8].fill(0);
        g
    };
    let long = vec![b'x'; MAX_ARGV0 + 1];
    let long: &'static [u8] = Box::leak(long.into_boxed_slice());
    let bad_nid = (
        ProviderKey {
            nid: b"short",
            ..key(GUARD_NID)
        },
        DataObject::StackGuard,
    );
    let empty_module = (
        ProviderKey {
            module: b"",
            ..key(GUARD_NID)
        },
        DataObject::StackGuard,
    );
    let guard_only = [(key(GUARD_NID), DataObject::StackGuard)];
    let name_only = [(key(NAME_NID), DataObject::ProcessName)];
    let cases: Vec<Case<'_>> = vec![
        (
            "no guard",
            guard_only.to_vec(),
            ObjectValues {
                guard: None,
                ..values(b"x")
            },
            Error::Unsupported,
        ),
        (
            "zero first word",
            guard_only.to_vec(),
            ObjectValues {
                guard: Some(&zero_word),
                ..values(b"x")
            },
            Error::Unsupported,
        ),
        (
            "no argv0",
            name_only.to_vec(),
            ObjectValues {
                argv0: None,
                ..values(b"x")
            },
            Error::Unsupported,
        ),
        (
            "NUL in argv0",
            name_only.to_vec(),
            values(b"a\0b"),
            Error::Unsupported,
        ),
        ("long argv0", name_only.to_vec(), values(long), Error::Limit),
        (
            "second guard",
            vec![guard_only[0], (key(NAME_NID), DataObject::StackGuard)],
            values(b"x"),
            Error::Identity,
        ),
        (
            "same key twice",
            vec![guard_only[0], (key(GUARD_NID), DataObject::ProcessName)],
            values(b"x"),
            Error::Identity,
        ),
        (
            "three entries",
            vec![guard_only[0], name_only[0], guard_only[0]],
            values(b"x"),
            Error::Limit,
        ),
        ("bad NID", vec![bad_nid], values(b"x"), Error::Identity),
        (
            "empty module",
            vec![empty_module],
            values(b"x"),
            Error::Identity,
        ),
        (
            "service key",
            vec![(key(FILE_NIDS[0]), DataObject::StackGuard)],
            values(b"x"),
            Error::Conflict,
        ),
    ];
    for (name, entries, values, expected) in cases {
        assert_eq!(
            services().with_objects(&entries, values, WORKSPACE).err(),
            Some(expected),
            "{name}"
        );
    }
    // A zero guard word is refused only where a guard is requested.
    let refused_value = ObjectValues {
        guard: Some(&zero_word),
        argv0: Some(b"x"),
    };
    services()
        .with_objects(&name_only, refused_value, WORKSPACE)
        .unwrap();
    // The objects' tables and name string count against the same cap as the
    // services: one byte less than the total refuses.
    let total = catalog().workspace_bound();
    let fits = services().with_objects(&entries(), values(b"/app0/sub/run.bin"), total);
    assert_eq!(fits.unwrap().workspace_bound(), total);
    assert_eq!(
        services()
            .with_objects(&entries(), values(b"/app0/sub/run.bin"), total - 1)
            .err(),
        Some(Error::Limit)
    );
}

#[test]
fn only_exact_object_identities_are_found() {
    let catalog = catalog();
    let inputs = vec![bytes(&importer(), Role::Main)];
    let plan = checked(&inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let identity = |row: usize| -> Identity<'_> { report.symbols()[row].identity.unwrap() };
    assert!(matches!(
        catalog.find_object(identity(2)),
        Ok(Some(Token { object: true, .. }))
    ));
    // A function identity is never offered to the object table.
    assert_eq!(catalog.find_object(identity(1)), Err(Error::Unsupported));
    assert_eq!(catalog.find(identity(2)), Err(Error::Unsupported));
    // Another version of a declared object is a mismatch, not an absence.
    let mut other = importer();
    other.names[1].2 = 8;
    let inputs = vec![bytes(&other, Role::Main)];
    assert_eq!(
        link(&inputs, catalog).unwrap_err().cause,
        linked::Error::Services(Error::VersionMismatch)
    );
}

#[test]
fn guest_definitions_of_a_claimed_object_conflict_before_storage() {
    // A supplied guest exporting the same identity is a second owner.
    let mut provider = Spec::provider();
    provider.symbols[0] = Sym {
        section: 1,
        value: 0x8000,
        ..object(GUARD_NID)
    };
    let mut a = importer();
    a.symbols.truncate(2);
    a.relocs.truncate(2);
    let inputs = pair(&a, &provider);
    // No module coverage here, so only the object claim can conflict.
    let with_object = services_covering(&[])
        .with_objects(&entries()[..1], values(b"x"), WORKSPACE)
        .unwrap();
    assert_eq!(
        link(&inputs, with_object).unwrap_err().cause,
        linked::Error::Services(Error::Conflict)
    );
    // Without the object entry, the guest definition binds normally.
    let image = link(&inputs, services_covering(&[])).unwrap();
    assert!(matches!(
        image.bindings()[2],
        Resolution::Definition { module: 1, .. }
    ));
    assert!(image.object_storage().is_none());
    image.close().unwrap();
}

#[test]
fn objects_without_a_region_or_unused_allocate_nothing() {
    let inputs = vec![bytes(&importer(), Role::Main)];
    let no_region = checked(&inputs).link_diagnostic_with_services(
        Default::default(),
        NoTls,
        catalog(),
        Layout::new(GuestVa(0x6000_0000), &[]).unwrap(),
    );
    assert_eq!(
        no_region.unwrap_err().cause,
        linked::Error::Services(Error::Layout)
    );
    let mut calls = importer();
    calls.symbols.truncate(1);
    calls.relocs.truncate(1);
    let inputs = vec![bytes(&calls, Role::Main)];
    let image = link(&inputs, catalog()).unwrap();
    assert!(image.object_storage().is_none());
    image.close().unwrap();
}
