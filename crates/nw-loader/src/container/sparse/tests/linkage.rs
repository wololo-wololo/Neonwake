//! Authored public fixtures exercising the entire checked source -> sparse -> linkage path.
use super::*;
use crate::container::linkage::{self, Definition, Gate, LinkageReport, Outcome};

mod limits;
mod semantics;

#[test]
fn exact_candidate_keeps_policy_input_and_execution_gates_closed() {
    let buffers = pair(&Spec::importer(), &Spec::provider());
    let before = buffers.clone();
    let plan = checked(&buffers);
    let report = LinkageReport::new(&plan, linkage::Limits::default()).unwrap();
    assert_eq!(report.symbols()[1].outcome, Outcome::ExactCandidate);
    let candidate = &report.candidates(1).unwrap()[0];
    assert_eq!((candidate.module_index, candidate.symbol_index), (1, 1));
    assert_eq!(candidate.identity.nid, NID);
    assert_eq!(report.symbols()[1].relocation_uses, 1);
    assert_eq!(report.relocation_requirements().jump_slot, 1);
    assert_eq!(report.gates().binding_policy, Gate::PolicyUnverified);
    assert_eq!(report.gates().input_completeness, Gate::Unknown);
    assert_eq!(report.gates().execution, Gate::NotPerformed);
    assert_eq!(report.gates().linking, Gate::NotPerformed);
    assert_eq!(report.gates().tls, Gate::NotPerformed);
    assert!(std::ptr::eq(report.plan(), &plan));
    assert!(
        report.plan().modules()[0]
            .layout()
            .obligations()
            .contains(&Obligation::RelroAfterLink(3))
    );
    assert_eq!(
        report.plan().modules()[0].metadata().attributes()[0].value,
        0x1234
    );
    assert_eq!(report.plan().modules()[0].layout().placement().ordinal, 100);
    assert_eq!(buffers, before);
    assert!(report.candidates(usize::MAX).is_none());
    assert!(report.dependency_candidates(usize::MAX).is_none());
}

#[test]
fn local_ids_are_not_global_identities_or_wrong_direction_fallbacks() {
    let a = Spec::importer();
    let mut b = Spec::provider();
    b.names[0].1 = 4;
    b.names[1].1 = 3;
    b.symbols[0].name = b"ABCDEFGHIJK#D#E".to_vec();
    let buffers = pair(&a, &b);
    let plan = checked(&buffers);
    assert_eq!(
        LinkageReport::new(&plan, Default::default())
            .unwrap()
            .symbols()[1]
            .outcome,
        Outcome::ExactCandidate
    );
    let mut wrong = a.clone();
    wrong.names[0].0 = MOD_OUT;
    wrong.names[1].0 = LIB_OUT;
    let buffers = pair(&wrong, &b);
    let plan = checked(&buffers);
    assert_eq!(
        LinkageReport::new(&plan, Default::default())
            .unwrap()
            .symbols()[1]
            .outcome,
        Outcome::MissingDeclaration
    );
    b.names[0].3 = b"different-module".to_vec();
    let buffers = pair(&a, &b);
    let plan = checked(&buffers);
    assert_eq!(
        LinkageReport::new(&plan, Default::default())
            .unwrap()
            .symbols()[1]
            .outcome,
        Outcome::MissingProvider
    );
}

#[test]
fn qualified_identity_checks_every_namespace_version_and_kind_field() {
    for case in 0..6 {
        let mut b = Spec::provider();
        let expected = match case {
            0 => {
                b.names[0].3.push(b'x');
                Outcome::MissingProvider
            }
            1 => {
                b.names[1].3.push(b'x');
                Outcome::MissingProvider
            }
            2 => {
                b.names[0].2 += 1;
                Outcome::VersionMismatch
            }
            3 => {
                b.names[1].2 += 1;
                Outcome::VersionMismatch
            }
            4 => {
                b.symbols[0].kind = 0;
                Outcome::IncompatibleKind
            }
            _ => {
                b.symbols[0].name[0] = b'Z';
                Outcome::MissingProvider
            }
        };
        let buffers = pair(&Spec::importer(), &b);
        let plan = checked(&buffers);
        let r = LinkageReport::new(&plan, Default::default()).unwrap();
        assert_eq!(r.symbols()[1].outcome, expected, "case {case}");
        assert!(r.candidates(1).unwrap().is_empty());
    }
}

#[test]
fn names_and_sensitive_values_never_leak_through_debug_or_errors() {
    let mut a = Spec::importer();
    a.symbols[0].name = b"private/path/opaque-name".to_vec();
    a.names[0].3 = b"private-module".to_vec();
    let buffers = pair(&a, &Spec::provider());
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    let text = format!(
        "{r:?} {:?} {:?} {:?}",
        r.symbols(),
        r.declarations(),
        r.dependencies()
    );
    for hidden in ["private", "ABCDEFGHIJK", "module_version", "32768", "4660"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    assert_eq!(r.symbols()[1].outcome, Outcome::UnsupportedIdentity);
    for error in [
        linkage::Error::Limit,
        linkage::Error::Allocation,
        linkage::Error::MetadataInvariant,
    ] {
        assert!(!format!("{error} {error:?}").contains("private"));
    }
}
