use super::*;

#[test]
fn undefined_local_hidden_internal_and_protected_symbols_do_not_bind_externally() {
    for (binding, visibility, expected) in [
        (0, 0, Outcome::Nonexportable),
        (1, 1, Outcome::Nonexportable),
        (1, 2, Outcome::Nonexportable),
        (2, 2, Outcome::Nonexportable),
        (1, 3, Outcome::UnsupportedImportPolicy),
    ] {
        let mut a = Spec::importer();
        a.symbols[0].binding = binding;
        a.symbols[0].visibility = visibility;
        let buffers = pair(&a, &Spec::provider());
        let plan = checked(&buffers);
        let r = LinkageReport::new(&plan, Default::default()).unwrap();
        assert_eq!(r.symbols()[1].outcome, expected);
        assert!(r.candidates(1).unwrap().is_empty());
    }
}

#[test]
fn distinct_symbols_in_unsorted_tables_match_by_key_not_position() {
    let mut a = Spec::importer();
    let mut b = Spec::provider();
    a.symbols = (b'A'..=b'Z')
        .rev()
        .map(|n| {
            let mut s = Sym::import();
            s.name[0] = n;
            s
        })
        .collect();
    b.symbols = (b'A'..=b'Z')
        .map(|n| {
            let mut s = Sym::export();
            s.name[0] = n;
            s
        })
        .collect();
    let buffers = pair(&a, &b);
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    for i in 1..=26 {
        assert_eq!(r.candidates(i).unwrap()[0].symbol_index, 27 - i);
    }
    let key = r.symbols()[1].identity.unwrap();
    let text = format!("{key:?} {:?}", r.candidates(1).unwrap());
    assert!(!text.contains("90, 66, 67"));
    assert!(!text.contains("109, 111, 100"));
}

#[test]
fn weak_and_duplicate_definitions_are_candidates_never_selected_bindings() {
    for (bindings, expected) in [
        (vec![1], Outcome::ExactCandidate),
        (vec![2], Outcome::ExactCandidate),
        (vec![1, 1], Outcome::AmbiguousCandidates),
        (vec![2, 2], Outcome::AmbiguousCandidates),
        (vec![1, 2], Outcome::AmbiguousCandidates),
    ] {
        let mut b = Spec::provider();
        b.symbols = bindings
            .iter()
            .map(|&binding| Sym {
                binding,
                ..Sym::export()
            })
            .collect();
        let buffers = pair(&Spec::importer(), &b);
        let plan = checked(&buffers);
        let r = LinkageReport::new(&plan, Default::default()).unwrap();
        assert_eq!(r.symbols()[1].outcome, expected);
        assert_eq!(r.candidates(1).unwrap().len(), bindings.len());
        assert_eq!(r.gates().binding_policy, Gate::PolicyUnverified);
    }
    let mut a = Spec::importer();
    a.symbols[0].binding = 2;
    let buffers = vec![bytes(&a, Role::Main)];
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    assert_eq!(r.symbols()[1].outcome, Outcome::UnresolvedWeakPolicy);
    assert!(r.candidates(1).unwrap().is_empty());
}

#[test]
fn visibility_and_binding_filter_cross_module_candidates() {
    for binding in 0..=2 {
        for visibility in 0..=3 {
            let mut b = Spec::provider();
            b.symbols[0].binding = binding;
            b.symbols[0].visibility = visibility;
            let buffers = pair(&Spec::importer(), &b);
            let plan = checked(&buffers);
            let r = LinkageReport::new(&plan, Default::default()).unwrap();
            let expected = if binding != 0 && matches!(visibility, 0 | 3) {
                Outcome::ExactCandidate
            } else {
                Outcome::Nonexportable
            };
            assert_eq!(
                r.symbols()[1].outcome,
                expected,
                "binding {binding} visibility {visibility}"
            );
            assert_eq!(r.gates().binding_policy, Gate::PolicyUnverified);
        }
    }
}

#[test]
fn zero_absolute_and_tls_values_are_not_rebased_or_treated_as_undefined() {
    for (kind, section, value, definition) in [
        (1, 0xfff1, 0, Definition::AbsoluteValue),
        (6, 1, 0, Definition::TlsOffset),
        (2, 1, 0x8000, Definition::GuestValue),
    ] {
        let mut b = Spec::provider();
        b.symbols[0].kind = kind;
        b.symbols[0].section = section;
        b.symbols[0].value = value;
        b.tls = kind == 6;
        let mut a = Spec::importer();
        a.symbols[0].kind = kind;
        a.relocs = if kind == 6 {
            vec![(16, 1), (16, 0)]
        } else {
            vec![(1, 1)]
        };
        let buffers = pair(&a, &b);
        let plan = checked(&buffers);
        let r = LinkageReport::new(&plan, Default::default()).unwrap();
        assert_eq!(r.symbols()[3].definition, definition);
        assert_eq!(r.symbols()[3].source.value, value);
        assert_eq!(r.symbols()[1].outcome, Outcome::ExactCandidate);
        if kind == 6 {
            assert_eq!(r.relocation_requirements().tls_current_module, 1);
            assert_eq!(r.relocation_requirements().tls_symbol_module, 1);
        }
    }
}

#[test]
fn all_admitted_relocation_kinds_are_distinct_and_lookup_is_per_symbol() {
    let mut a = Spec::importer();
    a.relocs = vec![(0, 0), (8, 0), (1, 1), (6, 1), (7, 1), (16, 0)];
    let buffers = pair(&a, &Spec::provider());
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    let rel = r.relocation_requirements();
    assert_eq!(
        (
            rel.none,
            rel.relative,
            rel.absolute,
            rel.global_data,
            rel.jump_slot,
            rel.tls_current_module
        ),
        (1, 1, 1, 1, 1, 1)
    );
    assert_eq!(r.symbols()[1].relocation_uses, 3);
    assert_eq!(r.usage().symbol_lookups, 1);
    assert_eq!(rel.unsupported, 0);
}

#[test]
fn strict_scoped_grammar_rejects_malformed_and_nonminimal_tokens() {
    for name in [
        b"ABCDEFGHIJK#AA#C".as_slice(),
        b"ABCDEFGHIJK#B#QA A",
        b"ABCDEFGHIJK#B#QAA",
        b"ABCDEFGHIJK#B#AAAA",
        b"ABCDEFGHIJK##C",
        b"ABCDEFGHIJK#B#C#D",
        b"ABCDEFGHIJ!#B#C",
        b"ABCDEFGHIJ#B#C",
        b"ABCDEFGHIJK#/#C",
        b"ABCDEFGHIJK#B#",
        b"unqualified",
    ] {
        let mut a = Spec::importer();
        a.symbols[0].name = name.to_vec();
        let buffers = pair(&a, &Spec::provider());
        let plan = checked(&buffers);
        let r = LinkageReport::new(&plan, Default::default()).unwrap();
        assert_eq!(
            r.symbols()[1].outcome,
            Outcome::UnsupportedIdentity,
            "{name:?}"
        );
    }
}

#[test]
fn legacy_namespaces_stay_explicitly_unsupported_and_mixed_families_reject_upstream() {
    let mut a = Spec::importer();
    a.names[0].0 = 0x6100_000f;
    a.names[1].0 = 0x6100_0015;
    let buffers = pair(&a, &Spec::provider());
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    assert_eq!(r.symbols()[1].outcome, Outcome::UnsupportedFamily);
    assert_eq!(r.dependencies()[0].outcome, Outcome::UnsupportedFamily);
    a.names.push((MOD_IN, 3, 1, b"newer".to_vec()));
    let b = bytes(&a, Role::Main);
    assert!(super::super::plan(&b, Backend::Model, Limits::default()).is_err());
}

#[test]
fn dependency_streams_keep_order_duplicates_and_exact_names() {
    let mut a = Spec::importer();
    a.names.extend([
        (1, 0, 0, b"second".to_vec()),
        (1, 0, 0, b"first".to_vec()),
        (1, 0, 0, b"second".to_vec()),
        (1, 0, 0, b"path/second".to_vec()),
    ]);
    let mut b = Spec::provider();
    b.names.push((14, 0, 0, b"second".to_vec()));
    let buffers = pair(&a, &b);
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    let names: Vec<_> = r
        .dependencies()
        .iter()
        .map(|d| r.declarations()[d.declaration_index].name)
        .collect();
    assert_eq!(
        names,
        vec![
            b"second".as_slice(),
            b"first",
            b"second",
            b"path/second",
            b"module"
        ]
    );
    assert_eq!(
        r.dependencies()
            .iter()
            .map(|d| d.outcome)
            .collect::<Vec<_>>(),
        vec![
            Outcome::ExactCandidate,
            Outcome::MissingProvider,
            Outcome::ExactCandidate,
            Outcome::MissingProvider,
            Outcome::ExactCandidate
        ]
    );
    assert_eq!(
        r.dependency_candidates(0)
            .unwrap()
            .next()
            .unwrap()
            .module_index,
        1
    );
}

#[test]
fn cycles_diamonds_ambiguous_and_disconnected_providers_do_not_expand_graphs() {
    let mut specs = [
        Spec::importer(),
        Spec::provider(),
        Spec::provider(),
        Spec::provider(),
    ];
    specs[0].names.push((14, 0, 0, b"root".to_vec()));
    specs[0].names.push((1, 0, 0, b"branch".to_vec()));
    for spec in &mut specs[1..3] {
        spec.names
            .extend([(14, 0, 0, b"branch".to_vec()), (1, 0, 0, b"root".to_vec())]);
    }
    specs[3].names.push((14, 0, 0, b"disconnected".to_vec()));
    let buffers: Vec<_> = specs
        .iter()
        .enumerate()
        .map(|(i, s)| bytes(s, if i == 0 { Role::Main } else { Role::Shared }))
        .collect();
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    assert_eq!(r.dependencies().len(), 4);
    assert_eq!(r.dependencies()[0].outcome, Outcome::AmbiguousCandidates);
    assert_eq!(r.dependency_candidates(0).unwrap().len(), 2);
    assert_eq!(r.dependencies()[2].outcome, Outcome::ExactCandidate);
    assert_eq!(r.gates().input_completeness, Gate::Unknown);
}

#[test]
fn preflight_cannot_change_existing_memory_permissions_bytes_or_versions() {
    let buffers = pair(&Spec::importer(), &Spec::provider());
    let plan = checked(&buffers);
    let image = plan.materialize().unwrap();
    let mapping = image.segments()[0].mapping;
    let version = image
        .memory()
        .lease_read(mapping)
        .unwrap()
        .backing_version()
        .unwrap();
    let stats = image.memory().stats().unwrap();
    let mut before = [0; 16];
    image
        .memory()
        .read_exact(GuestVa(0x8000), &mut before)
        .unwrap();
    let report = LinkageReport::new(image.plan(), Default::default()).unwrap();
    assert_eq!(report.symbols()[1].outcome, Outcome::ExactCandidate);
    drop(report);
    assert_eq!(
        LinkageReport::new(
            image.plan(),
            linkage::Limits {
                name_bytes: 0,
                ..Default::default()
            }
        )
        .unwrap_err(),
        linkage::Error::Limit
    );
    let mut after = [0; 16];
    image
        .memory()
        .read_exact(GuestVa(0x8000), &mut after)
        .unwrap();
    assert_eq!(before, after);
    assert_eq!(
        image
            .memory()
            .lease_read(mapping)
            .unwrap()
            .backing_version()
            .unwrap(),
        version
    );
    assert_eq!(image.memory().stats().unwrap(), stats);
    assert_eq!(
        image.memory().write_exact(GuestVa(0x8000), &[1]),
        Err(nw_memory::Error::Permission)
    );
    image.close().unwrap();
}
