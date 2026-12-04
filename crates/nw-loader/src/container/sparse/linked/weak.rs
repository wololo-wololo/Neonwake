//! Authored weak-policy matrix (#129): definitions, candidates, proven-absent and
//! unproven weak references, missing strong symbols and absent-weak patches.
use super::*;
use crate::container::{
    binding::{BindingPlan, Blocker, Resolution, WeakSummary},
    linkage::{LinkageReport, Outcome},
    patches,
    sparse::Role,
    test_fixtures::*,
};

const OTHER: &[u8] = b"ZBCDEFGHIJK#B#C";

fn importer(binding: u8, kind: u8, relocs: Vec<(u32, u32)>) -> Spec {
    let mut a = Spec::importer();
    a.attrs.clear();
    a.symbols[0].binding = binding;
    a.symbols[0].kind = kind;
    a.relocs = relocs;
    a
}
/// A provider exporting the importer's exact scope but a different NID.
fn scope_only() -> Spec {
    let mut b = Spec::provider();
    b.symbols[0].name = OTHER.to_vec();
    b
}
fn resolve(buffers: &[Vec<u8>], index: usize) -> (Resolution, Outcome, Option<usize>, WeakSummary) {
    let plan = checked(buffers);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
    let s = &report.symbols()[index];
    (
        bindings.resolutions()[index],
        s.outcome,
        s.absence_scope,
        bindings.weak_summary(),
    )
}

#[test]
fn weak_definitions_bind_only_without_default_visibility() {
    for binding in 0..=2u8 {
        for visibility in 0..=3u8 {
            let mut b = Spec::provider();
            b.symbols[0].binding = binding;
            b.symbols[0].visibility = visibility;
            // The importer uses a different NID, so only the definition row matters.
            let mut a = importer(1, 2, vec![]);
            a.symbols[0].name = OTHER.to_vec();
            let (resolution, ..) = resolve(&pair(&a, &b), 3);
            let summary = resolve(&pair(&a, &b), 3).3;
            if binding == 2 && visibility == 0 {
                assert_eq!(resolution, Resolution::Blocked(Blocker::WeakPolicy));
                assert_eq!(summary.blocked, 1);
            } else {
                assert_eq!(
                    resolution,
                    Resolution::Definition {
                        module: 1,
                        symbol: 1
                    }
                );
                assert_eq!(summary.definitions, usize::from(binding == 2));
                assert_eq!(summary.blocked, 0);
            }
        }
    }
}

#[test]
fn exact_candidates_bind_unless_the_candidate_is_a_preemptible_weak() {
    for reference in [1u8, 2] {
        for (binding, visibility) in [(1u8, 0u8), (1, 3), (2, 3), (2, 0)] {
            let a = importer(reference, 2, vec![(7, 1)]);
            let mut b = Spec::provider();
            b.symbols[0].binding = binding;
            b.symbols[0].visibility = visibility;
            let (resolution, outcome, absence, summary) = resolve(&pair(&a, &b), 1);
            assert_eq!(outcome, Outcome::ExactCandidate);
            assert_eq!(absence, None);
            if (binding, visibility) == (2, 0) {
                assert_eq!(resolution, Resolution::Blocked(Blocker::WeakPolicy));
            } else {
                assert_eq!(
                    resolution,
                    Resolution::Definition {
                        module: 1,
                        symbol: 1
                    }
                );
                assert_eq!(
                    summary.candidates,
                    usize::from(reference == 2 || binding == 2),
                    "{reference} {binding} {visibility}"
                );
            }
        }
    }
}

#[test]
fn weak_function_absence_needs_one_exact_supplied_scope() {
    // Proven: the only module exporting the exact module and library scope has
    // no such definition.
    let a = importer(2, 2, vec![(6, 1)]);
    let (resolution, outcome, absence, summary) = resolve(&pair(&a, &scope_only()), 1);
    assert_eq!(outcome, Outcome::UnresolvedWeakPolicy);
    assert_eq!(absence, Some(1));
    assert_eq!(resolution, Resolution::AbsentWeak);
    assert_eq!(summary.absent, 1);
    // The aggregate summary mirrors it: absent, not unresolved.
    {
        let buffers = pair(&a, &scope_only());
        let plan = checked(&buffers);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        let summary = services::summarize(&report, &services::NoServices, &());
        assert_eq!(summary.absent_weak_symbols, 1);
        assert_eq!(summary.unresolved_symbols, 0);
        assert_eq!(summary.weak_resolver_symbols, 0);
    }
    // A provider exporting the scope with no symbols at all proves it too.
    let mut empty = scope_only();
    empty.symbols.clear();
    assert_eq!(resolve(&pair(&a, &empty), 1).0, Resolution::AbsentWeak);
    // Object and untyped weak references stay refused even when proven absent.
    for kind in [0u8, 1] {
        let a = importer(2, kind, vec![(6, 1)]);
        let buffers = pair(&a, &scope_only());
        let (resolution, _, absence, summary) = resolve(&buffers, 1);
        assert_eq!(absence, Some(1));
        assert_eq!(
            resolution,
            Resolution::Blocked(Blocker::WeakPolicy),
            "{kind}"
        );
        assert_eq!(summary.blocked, 1);
        // The aggregate summary keeps them unresolved, not absent.
        let plan = checked(&buffers);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        let summary = services::summarize(&report, &services::NoServices, &());
        assert_eq!(
            (summary.absent_weak_symbols, summary.unresolved_symbols),
            (0, 1),
            "{kind}"
        );
    }
    // Unproven: no supplied scope, another module or library version, a
    // missing library scope, or two modules exporting the module scope.
    let unproven = |buffers: Vec<Vec<u8>>, what: &str| {
        let (resolution, outcome, absence, _) = resolve(&buffers, 1);
        assert_eq!(outcome, Outcome::UnresolvedWeakPolicy, "{what}");
        assert_eq!(absence, None, "{what}");
        assert_eq!(
            resolution,
            Resolution::Blocked(Blocker::WeakPolicy),
            "{what}"
        );
    };
    unproven(vec![bytes(&a, Role::Main)], "no provider");
    for (i, version) in [(0, 0x103u16), (1, 8)] {
        let mut b = scope_only();
        b.names[i].2 = version;
        unproven(pair(&a, &b), "version");
    }
    let mut b = scope_only();
    b.names[1].3 = b"other".to_vec();
    unproven(pair(&a, &b), "library scope");
    // The library scope exported twice by the module (two IDs) is not unique.
    let mut b = scope_only();
    b.names.push((LIB_OUT, 2, 7, b"library".to_vec()));
    unproven(pair(&a, &b), "library scope twice");
    unproven(
        vec![
            bytes(&a, Role::Main),
            bytes(&scope_only(), Role::Shared),
            bytes(&scope_only(), Role::Shared),
        ],
        "two module scopes",
    );
}

#[test]
fn missing_strong_and_hidden_definitions_are_never_absent_weak() {
    // A strong reference without a definition in a proven scope stays missing.
    let a = importer(1, 2, vec![(6, 1)]);
    let (resolution, outcome, absence, _) = resolve(&pair(&a, &scope_only()), 1);
    assert_eq!(outcome, Outcome::MissingProvider);
    assert_eq!(absence, None);
    assert_eq!(
        resolution,
        Resolution::Blocked(Blocker::Preflight(Outcome::MissingProvider))
    );
    // A hidden definition of the same identity is not absence evidence.
    let a = importer(2, 2, vec![(6, 1)]);
    let mut b = Spec::provider();
    b.symbols[0].visibility = 2;
    let (resolution, outcome, ..) = resolve(&pair(&a, &b), 1);
    assert_eq!(outcome, Outcome::Nonexportable);
    assert_eq!(
        resolution,
        Resolution::Blocked(Blocker::Preflight(Outcome::Nonexportable))
    );
}

/// Fills every relocation target before linking, so a target that no patch
/// wrote keeps this value instead of reading as zero.
const SENTINEL: u8 = 0x5c;

fn link(a: &Spec, addends: &[i64]) -> Result<(u64, usize, Resolution), Error> {
    let buffers = vec![
        bytes_with_addends(a, Role::Main, addends, SENTINEL),
        bytes(&scope_only(), Role::Shared),
    ];
    let plan = checked(&buffers);
    let targets: Vec<_> = plan.modules()[0]
        .metadata()
        .relocations()
        .iter()
        .map(|r| r.target)
        .collect();
    let image = plan
        .link_diagnostic(Limits::default())
        .map_err(|e| e.cause)?;
    let mut first = 0u64;
    for (i, target) in targets.into_iter().enumerate() {
        let mut word = [0xa5; 8];
        image
            .memory()
            .read_exact(GuestVa(target), &mut word)
            .unwrap();
        let value = u64::from_le_bytes(word);
        if i == 0 {
            first = value;
        } else {
            assert_eq!(value, 0, "relocation {i} must also be zeroed");
        }
    }
    let result = (first, image.usage().patches, image.bindings()[1]);
    image.close().unwrap();
    Ok(result)
}

#[test]
fn absent_weak_patches_write_zero_only_for_addend_zero_word_uses() {
    for kind in [1u32, 6, 7] {
        let a = importer(2, 2, vec![(kind, 1)]);
        assert_eq!(link(&a, &[]), Ok((0, 1, Resolution::AbsentWeak)), "{kind}");
        assert_eq!(
            link(&a, &[8]),
            Err(Error::Patches(patches::Error::AbsentWeakUse)),
            "{kind}"
        );
        assert_eq!(
            link(&a, &[-1]),
            Err(Error::Patches(patches::Error::AbsentWeakUse)),
            "{kind}"
        );
    }
    // The observed shape: one GLOB_DAT and one eager JUMP_SLOT of one symbol.
    let a = importer(2, 2, vec![(6, 1), (7, 1)]);
    assert_eq!(link(&a, &[]), Ok((0, 2, Resolution::AbsentWeak)));
    // Unproven weak and missing strong references still refuse the link.
    let mut strong = importer(1, 2, vec![(6, 1)]);
    assert_eq!(
        link(&strong, &[]),
        Err(Error::Patches(patches::Error::UnresolvedSymbol))
    );
    strong.symbols[0].kind = 1;
    strong.symbols[0].binding = 2;
    assert_eq!(
        link(&strong, &[]),
        Err(Error::Patches(patches::Error::UnresolvedSymbol))
    );
}

#[test]
fn admitted_attributes_link_and_are_retained() {
    let mut a = importer(1, 2, vec![(7, 1)]);
    a.attrs = vec![(0x6100_0019, 1 << 48 | 0x9)];
    let mut b = Spec::provider();
    b.attrs = vec![(0x6100_0017, 1 << 48 | 0x1)];
    let buffers = pair(&a, &b);
    let image = checked(&buffers)
        .link_diagnostic(Limits::default())
        .unwrap();
    assert_eq!(image.attributes().admitted().len(), 2);
    image.close().unwrap();
    b.attrs = vec![(0x6100_0017, 1 << 48 | 0x3)];
    let buffers = pair(&a, &b);
    assert_eq!(
        checked(&buffers)
            .link_diagnostic(Limits::default())
            .unwrap_err()
            .cause,
        Error::Attributes(crate::container::attributes::Refusal {
            module_index: 1,
            attribute_index: 0,
            error: crate::container::attributes::Error::UnsupportedFlags,
        })
    );
}

/// Implements every identity; a guest-proven absence beside it must conflict.
struct Everything;
impl services::Resolver for Everything {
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

#[test]
fn resolver_implementing_a_proven_absent_identity_conflicts() {
    let a = importer(2, 2, vec![(6, 1)]);
    let buffers = pair(&a, &scope_only());
    let result = checked(&buffers).link_diagnostic_with_services(
        Limits::default(),
        tls::NoTls,
        Everything,
        services::unused_layout(),
    );
    assert_eq!(
        result.err().unwrap().cause,
        Error::Services(services::Error::Conflict)
    );
}

/// The gate's absent-weak use check for `a` beside the scope-only provider.
fn absent_uses(a: &Spec, addends: &[i64]) -> Result<usize, patches::Error> {
    let buffers = vec![
        bytes_with_addends(a, Role::Main, addends, 0),
        bytes(&scope_only(), Role::Shared),
    ];
    let plan = checked(&buffers);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
    patches::check_absent_weak_uses(&bindings)
}

#[test]
fn absent_weak_use_check_matches_the_link_without_needing_other_rows_resolved() {
    // The same admission as the patch plan, for every admitted kind and addend
    // sign, and one use per relocation.
    for kind in [1u32, 6, 7] {
        let a = importer(2, 2, vec![(kind, 1)]);
        for addend in [0i64, 8, -1, i64::MIN, i64::MAX] {
            let check = absent_uses(&a, &[addend]);
            let linked = link(&a, &[addend]);
            match linked {
                Ok(_) => assert_eq!(check, Ok(1), "{kind} {addend}"),
                Err(Error::Patches(e)) => {
                    assert_eq!(e, patches::Error::AbsentWeakUse, "{kind} {addend}");
                    assert_eq!(check, Err(e), "{kind} {addend}");
                }
                Err(e) => panic!("{kind} {addend}: {e:?}"),
            }
        }
    }
    let a = importer(2, 2, vec![(6, 1), (7, 1)]);
    assert_eq!(absent_uses(&a, &[]), Ok(2));
    // The second use is refused even though the first is admitted.
    assert_eq!(absent_uses(&a, &[0, 8]), Err(patches::Error::AbsentWeakUse));
    // No absent row, no use: a strong or unproven weak reference is not checked
    // here; the patch plan refuses it as unresolved.
    assert_eq!(absent_uses(&importer(1, 2, vec![(6, 1)]), &[8]), Ok(0));
    assert_eq!(absent_uses(&importer(2, 1, vec![(6, 1)]), &[8]), Ok(0));
    // A missing strong reference beside the absent weak one stops the patch
    // plan before any absent-weak use is examined; the check still reports the
    // refused use, independently of that unresolved row.
    let mut a = importer(2, 2, vec![(6, 1), (6, 2)]);
    let mut strong = Sym::import();
    strong.name = b"YBCDEFGHIJK#B#C".to_vec();
    a.symbols.push(strong);
    assert_eq!(absent_uses(&a, &[8, 0]), Err(patches::Error::AbsentWeakUse));
    assert_eq!(absent_uses(&a, &[0, 8]), Ok(1));
    assert_eq!(
        link(&a, &[8, 0]),
        Err(Error::Patches(patches::Error::UnresolvedSymbol))
    );
    // A companion's uses are found through its own symbol offset, after a main
    // module whose symbol table is not empty and has no absent row.
    let user = importer(2, 2, vec![(6, 1), (7, 1)]);
    let mut main = scope_only();
    let mut other = Sym::export();
    other.name = b"XBCDEFGHIJK#B#C".to_vec();
    main.symbols.push(other);
    for (addends, expected) in [
        (&[0i64, 0][..], Ok(2)),
        (&[0, 8][..], Err(patches::Error::AbsentWeakUse)),
    ] {
        let buffers = vec![
            bytes(&main, Role::Main),
            bytes_with_addends(&user, Role::Shared, addends, 0),
        ];
        let plan = checked(&buffers);
        assert!(plan.modules()[0].metadata().symbols().len() > 1);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
        let first = plan.modules()[0].metadata().symbols().len();
        assert_eq!(bindings.resolutions()[first + 1], Resolution::AbsentWeak);
        assert_eq!(patches::check_absent_weak_uses(&bindings), expected);
    }
}

/// Links `a` (main) and `b` (companion) and returns the word written at the
/// first relocation target of `module`, which starts as a sentinel.
fn written(a: &Spec, b: &Spec, module: usize) -> u64 {
    let buffers = vec![
        bytes_with_addends(a, Role::Main, &[], SENTINEL),
        bytes_with_addends(b, Role::Shared, &[], SENTINEL),
    ];
    let plan = checked(&buffers);
    let m = &plan.modules()[module];
    let target = m.layout().placement().bias + m.metadata().relocations()[0].target;
    let image = plan.link_diagnostic(Limits::default()).unwrap();
    let mut word = [0; 8];
    image
        .memory()
        .read_exact(GuestVa(target), &mut word)
        .unwrap();
    image.close().unwrap();
    u64::from_le_bytes(word)
}

#[test]
fn bound_weak_rows_write_their_definition_address() {
    let provider_address = |b: &Spec| {
        let buffers = pair(&importer(1, 2, vec![]), b);
        let plan = checked(&buffers);
        plan.modules()[1].layout().placement().bias + b.symbols[0].value
    };
    // A strong or weak reference bound to a global or weak protected candidate
    // writes the candidate's biased address through GLOB_DAT and JUMP_SLOT.
    for reference in [1u8, 2] {
        for (binding, visibility) in [(1u8, 0u8), (2, 3)] {
            for kind in [6u32, 7] {
                let a = importer(reference, 2, vec![(kind, 1)]);
                let mut b = Spec::provider();
                b.symbols[0].binding = binding;
                b.symbols[0].visibility = visibility;
                assert_eq!(
                    written(&a, &b, 0),
                    provider_address(&b),
                    "{reference} {binding} {visibility} {kind}"
                );
            }
        }
    }
    // A module's own reference to its protected weak definition binds to it.
    let a = importer(1, 2, vec![]);
    let mut b = Spec::provider();
    b.symbols[0].binding = 2;
    b.symbols[0].visibility = 3;
    b.relocs = vec![(1, 1)];
    assert_eq!(written(&a, &b, 1), provider_address(&b));
}
