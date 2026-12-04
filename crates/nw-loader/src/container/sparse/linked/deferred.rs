//! Authored deferred-stop policy fixtures (docs/BOUNDED_STARTUP.md). No
//! private input: every container is built by `test_fixtures`.
use super::*;
use crate::container::{
    binding::{DEFERRED_STRIDE, Resolution},
    linkage::{LinkageReport, Outcome},
    sparse::Role,
    test_fixtures::*,
};

const SERVICE: u64 = 0x4000_0000;
const STOPS: u64 = 0x8000_0000;

fn stops(reserved: &[ByteRange]) -> services::Layout {
    services::Layout::with_deferred_stops(GuestVa(SERVICE), reserved, GuestVa(STOPS)).unwrap()
}

fn lone(spec: &Spec, addends: &[i64]) -> Vec<Vec<u8>> {
    vec![bytes_with_addends(spec, Role::Main, addends, 0)]
}

fn importer() -> Spec {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec
}

fn link<'a>(
    inputs: &'a [Vec<u8>],
    layout: services::Layout,
) -> Result<DiagnosticLinkedImage<'a>, BuildError> {
    checked(inputs).link_diagnostic_with_services(
        Limits::default(),
        tls::NoTls,
        services::NoServices,
        layout,
    )
}

/// The biased relocation target of record `i` of module `m`.
fn target(image: &DiagnosticLinkedImage<'_>, m: usize, i: usize) -> GuestVa {
    let module = &image.plan().modules()[m];
    GuestVa(module.layout().placement().bias + module.metadata().relocations()[i].target)
}

fn word(image: &DiagnosticLinkedImage<'_>, at: GuestVa) -> u64 {
    let mut bytes = [0; 8];
    image.memory().read_exact(at, &mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}

#[test]
fn strict_linking_still_refuses_a_missing_provider() {
    let inputs = lone(&importer(), &[]);
    let layout = services::Layout::new(GuestVa(SERVICE), &[]).unwrap();
    assert_eq!(layout.deferred_stops(), None);
    assert_eq!(
        link(&inputs, layout).err().unwrap().cause,
        Error::MissingDependency
    );
}

#[test]
fn a_missing_function_binds_its_own_never_mapped_entry() {
    let inputs = lone(&importer(), &[]);
    let missing = {
        let plan = checked(&inputs);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        report
            .dependencies()
            .iter()
            .filter(|d| d.outcome == Outcome::MissingProvider)
            .count()
    };
    assert!(missing > 0);
    let image = link(&inputs, stops(&[])).unwrap();
    assert_eq!(image.usage().deferred_dependencies, missing);
    assert_eq!(image.usage().deferred_entries, 1);
    assert_eq!(
        image.bindings()[1],
        Resolution::Deferred {
            entry: GuestVa(STOPS)
        }
    );
    assert_eq!(word(&image, target(&image, 0, 0)), STOPS);
    assert_eq!(
        image.deferred_range(),
        Some(ByteRange::new(GuestVa(STOPS), DEFERRED_STRIDE).unwrap())
    );
    assert_eq!(image.deferred_rows(), &[1]);
    assert_eq!(image.deferred_row(GuestVa(STOPS)), Some(1));
    assert_eq!(image.deferred_row(GuestVa(STOPS + 8)), None);
    assert_eq!(image.deferred_row(GuestVa(STOPS + DEFERRED_STRIDE)), None);
    // The entry is never mapped: any access is a guest memory fault.
    let mut byte = [0];
    assert!(
        image
            .memory()
            .read_exact(GuestVa(STOPS), &mut byte)
            .is_err()
    );
    image.close().unwrap();
}

#[test]
fn each_object_function_and_weak_row_gets_a_distinct_entry_in_row_order() {
    let mut spec = importer();
    let mut object = Sym::import();
    object.name = b"BCDEFGHIJKL#B#C".to_vec();
    object.kind = 1;
    let mut weak = Sym::import();
    weak.name = b"CDEFGHIJKLM#B#C".to_vec();
    weak.binding = 2;
    spec.symbols.extend([object, weak]);
    // A second use of the function, a GLOB_DAT of the object and an absolute
    // word of the weak reference.
    spec.relocs = vec![(7, 1), (6, 1), (6, 2), (1, 3)];
    let inputs = lone(&spec, &[]);
    let image = link(&inputs, stops(&[])).unwrap();
    assert_eq!(image.usage().deferred_entries, 3);
    assert_eq!(image.deferred_rows(), &[1, 2, 3]);
    assert_eq!(image.row_symbol(0), Some((0, 0)));
    assert_eq!(image.row_symbol(3), Some((0, 3)));
    assert_eq!(image.row_symbol(4), None);
    for (row, slot) in [(1, 0), (2, 1), (3, 2)] {
        let entry = GuestVa(STOPS + slot * DEFERRED_STRIDE);
        assert_eq!(image.bindings()[row], Resolution::Deferred { entry });
        assert_eq!(image.deferred_row(entry), Some(row));
    }
    for (i, slot) in [(0, 0), (1, 0), (2, 1), (3, 2)] {
        assert_eq!(
            word(&image, target(&image, 0, i)),
            STOPS + slot * DEFERRED_STRIDE
        );
    }
    image.close().unwrap();
}

#[test]
fn tls_symbols_and_other_relocation_uses_are_never_deferred() {
    // A TLS symbol is never deferrable; the link refuses it.
    let mut spec = importer();
    spec.tls = true;
    spec.symbols[0].kind = 6;
    spec.relocs = vec![(18, 1)];
    let inputs = lone(&spec, &[]);
    let plan = checked(&inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let row = &report.symbols()[1];
    assert_eq!(row.outcome, Outcome::MissingProvider);
    assert!(!crate::container::binding::deferrable(
        row,
        Resolution::Blocked(crate::container::binding::Blocker::Preflight(
            Outcome::MissingProvider
        ))
    ));
    assert!(link(&inputs, stops(&[])).is_err());
    // A nonzero addend, and a kind other than 64-bit/GLOB_DAT/JUMP_SLOT.
    for (relocs, addends) in [(vec![(1, 1)], vec![8]), (vec![(7, 1)], vec![-1])] {
        let mut spec = importer();
        spec.relocs = relocs;
        let inputs = lone(&spec, &addends);
        assert_eq!(
            link(&inputs, stops(&[])).err().unwrap().cause,
            Error::Patches(patches::Error::DeferredUse)
        );
    }
}

#[test]
fn other_dependency_and_symbol_outcomes_still_refuse() {
    // A supplied provider at another version is not missing.
    let mut provider = Spec::provider();
    provider.names[0].2 += 1;
    let inputs = pair(&importer(), &provider);
    assert_eq!(
        link(&inputs, stops(&[])).err().unwrap().cause,
        Error::MissingDependency
    );
    // A supplied provider lacking the export: the preflight has no candidate
    // anywhere (`MissingProvider`), so the row is deferred while the
    // dependency itself is exact and not counted as deferred.
    let mut provider = Spec::provider();
    provider.symbols[0].name = b"ZZZZZZZZZZZ#B#C".to_vec();
    let inputs = pair(&importer(), &provider);
    let image = link(&inputs, stops(&[])).unwrap();
    assert_eq!(image.usage().deferred_dependencies, 0);
    assert_eq!(image.usage().deferred_entries, 1);
    image.close().unwrap();
    // An ambiguous or other-version symbol row is never deferred.
    let mut provider = Spec::provider();
    provider.symbols[0].visibility = 2;
    let inputs = pair(&importer(), &provider);
    assert!(link(&inputs, stops(&[])).is_err());
    // An exact provider binds by definition, never through a deferred entry.
    let inputs = pair(&importer(), &Spec::provider());
    let image = link(&inputs, stops(&[])).unwrap();
    assert_eq!(image.usage().deferred_entries, 0);
    assert_eq!(image.usage().deferred_dependencies, 0);
    assert_eq!(image.deferred_range(), None);
    assert!(matches!(image.bindings()[1], Resolution::Definition { .. }));
    image.close().unwrap();
}

#[test]
fn a_resolver_service_takes_precedence_over_a_deferred_entry() {
    struct One;
    impl services::Resolver for One {
        type Token = ();
        type Guests<'r> = ();
        fn slots(&self) -> usize {
            1
        }
        fn workspace_bound(&self) -> usize {
            0
        }
        fn find(
            &self,
            _: crate::container::linkage::Identity<'_>,
        ) -> Result<Option<()>, services::Error> {
            Ok(Some(()))
        }
        fn index(&self, _: ()) -> Result<usize, services::Error> {
            Ok(0)
        }
        fn check_guests<'r>(&'r self, _: &'r LinkageReport<'r>) -> Result<(), services::Error> {
            Ok(())
        }
        fn supplies(&self, _: &(), _: &LinkageReport<'_>, _: usize) -> bool {
            false
        }
    }
    let inputs = lone(&importer(), &[]);
    let image = checked(&inputs)
        .link_diagnostic_with_services(Limits::default(), tls::NoTls, One, stops(&[]))
        .unwrap();
    assert_eq!(
        image.bindings()[1],
        Resolution::Service {
            slot: 0,
            entry: GuestVa(SERVICE)
        }
    );
    assert_eq!(image.usage().deferred_entries, 0);
    assert!(image.usage().deferred_dependencies > 0);
    image.close().unwrap();
}

#[test]
fn the_region_must_be_aligned_and_overlap_nothing() {
    for bad in [0, STOPS + 8] {
        assert!(
            services::Layout::with_deferred_stops(GuestVa(SERVICE), &[], GuestVa(bad)).is_err()
        );
    }
    let inputs = lone(&importer(), &[]);
    // Inside a reservation, the service entries and the main module's pages.
    let reserved = ByteRange::new(GuestVa(STOPS), 1 << 20).unwrap();
    for layout in [
        stops(&[reserved]),
        services::Layout::with_deferred_stops(GuestVa(STOPS), &[], GuestVa(STOPS)).unwrap(),
        services::Layout::with_deferred_stops(GuestVa(SERVICE), &[], GuestVa(0x8000)).unwrap(),
        // Past the 2^47 user-address bound.
        services::Layout::with_deferred_stops(GuestVa(SERVICE), &[], GuestVa(1 << 47)).unwrap(),
    ] {
        let result = checked(&inputs).link_diagnostic_with_services(
            Limits::default(),
            tls::NoTls,
            // One service slot, so the service range exists.
            ServiceOnly,
            layout,
        );
        assert_eq!(
            result.err().unwrap().cause,
            Error::Services(services::Error::Layout)
        );
    }
}

/// One slot that implements nothing, so the service range exists while every
/// requirement stays missing.
struct ServiceOnly;
impl services::Resolver for ServiceOnly {
    type Token = ();
    type Guests<'r> = ();
    fn slots(&self) -> usize {
        1
    }
    fn workspace_bound(&self) -> usize {
        0
    }
    fn find(
        &self,
        _: crate::container::linkage::Identity<'_>,
    ) -> Result<Option<()>, services::Error> {
        Ok(None)
    }
    fn index(&self, _: ()) -> Result<usize, services::Error> {
        Ok(0)
    }
    fn check_guests<'r>(&'r self, _: &'r LinkageReport<'r>) -> Result<(), services::Error> {
        Ok(())
    }
    fn supplies(&self, _: &(), _: &LinkageReport<'_>, _: usize) -> bool {
        false
    }
}
