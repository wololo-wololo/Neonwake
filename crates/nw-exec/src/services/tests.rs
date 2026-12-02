//! Authored, generic fixtures. No real service names, NIDs or signatures.
use super::preflight::{Import, check};
use super::*;
use nw_loader::container::linkage::Outcome;
use nw_memory::GuestVa;

const INT32: Arg = Arg::Int {
    width: Width::W32,
    signed: true,
};
const SIG: Signature = Signature {
    args: &[INT32],
    ret: Ret::Int {
        width: Width::W32,
        signed: true,
    },
};
const MODULE: &[u8] = b"svc-module";
const LIBRARY: &[u8] = b"svc-library";

fn provider(nid: &'static [u8], module_version: u16, status: Status) -> Provider {
    Provider {
        key: ProviderKey {
            module: MODULE,
            library: LIBRARY,
            nid,
            module_version,
            library_version: 1,
        },
        signature: SIG,
        status,
    }
}
fn import(nid: &'static [u8], module_version: u16, outcome: Outcome) -> Import<'static> {
    Import {
        defined: false,
        key: Some(ImportKey {
            module: MODULE,
            library: LIBRARY,
            nid,
            module_version,
            library_version: 1,
        }),
        kind: STT_FUNC,
        outcome,
    }
}
fn run(registry: &Registry, imports: &[Import<'static>]) -> Result<Box<[Bound]>, PreflightError> {
    check(registry, imports.iter().copied())
}
fn blocked(registry: &Registry, imports: &[Import<'static>]) -> Vec<(usize, Reason)> {
    match run(registry, imports) {
        Err(PreflightError::Blocked(b)) => b.iter().map(|b| (b.requirement, b.reason)).collect(),
        other => panic!("not blocked: {other:?}"),
    }
}
fn id(registry: &Registry, nid: &[u8], module_version: u16) -> ProviderId {
    (0..registry.len() as u32)
        .map(ProviderId)
        .find(|&i| {
            let k = registry.get(i).unwrap().key;
            k.nid == nid && k.module_version == module_version
        })
        .unwrap()
}

#[test]
fn required_imports_bind_only_to_implemented_providers() {
    let r = Registry::new(&[
        provider(b"nid-impl", 1, Status::Implemented),
        provider(b"nid-trap", 1, Status::DiagnosticTrap),
        provider(b"nid-unsup", 1, Status::Unsupported),
    ])
    .unwrap();
    let bound = run(&r, &[import(b"nid-impl", 1, Outcome::MissingProvider)]).unwrap();
    assert_eq!(
        &*bound,
        &[Bound {
            requirement: 0,
            provider: id(&r, b"nid-impl", 1)
        }]
    );
    assert_eq!(
        r.get(bound[0].provider).unwrap().status,
        Status::Implemented
    );
    assert_eq!(
        blocked(
            &r,
            &[
                import(b"nid-trap", 1, Outcome::MissingProvider),
                import(b"nid-unsup", 1, Outcome::MissingProvider),
                import(b"nid-absent", 1, Outcome::MissingProvider),
                import(b"nid-impl", 1, Outcome::MissingProvider),
            ]
        ),
        [
            (0, Reason::Trap),
            (1, Reason::Unsupported),
            (2, Reason::Missing)
        ]
    );
    // The blocked result carries no bindings that a caller could use partially.
    assert_eq!(
        run(&r, &[import(b"nid-absent", 1, Outcome::MissingProvider)]),
        Err(PreflightError::Blocked(Box::new([Blocked {
            requirement: 0,
            reason: Reason::Missing
        }])))
    );
}

#[test]
fn weak_imports_may_bind_a_trap_but_never_an_invented_null() {
    let r = Registry::new(&[
        provider(b"nid-impl", 1, Status::Implemented),
        provider(b"nid-trap", 1, Status::DiagnosticTrap),
        provider(b"nid-unsup", 1, Status::Unsupported),
    ])
    .unwrap();
    let weak = Outcome::UnresolvedWeakPolicy;
    let bound = run(
        &r,
        &[import(b"nid-impl", 1, weak), import(b"nid-trap", 1, weak)],
    )
    .unwrap();
    assert_eq!(bound.len(), 2);
    assert_eq!(
        r.get(bound[1].provider).unwrap().status,
        Status::DiagnosticTrap
    );
    assert_eq!(
        blocked(
            &r,
            &[
                import(b"nid-absent", 1, weak),
                import(b"nid-unsup", 1, weak),
                import(b"nid-impl", 2, weak),
            ]
        ),
        [
            (0, Reason::UnresolvedWeak),
            (1, Reason::Unsupported),
            (2, Reason::VersionMismatch)
        ]
    );
}

#[test]
fn versions_match_exactly_in_both_namespaces() {
    let mut library_v2 = provider(b"nid-a", 1, Status::Implemented);
    library_v2.key.library_version = 2;
    let r = Registry::new(&[
        provider(b"nid-a", 1, Status::Implemented),
        provider(b"nid-a", 3, Status::Implemented),
        library_v2,
    ])
    .unwrap();
    assert_eq!(r.len(), 3);
    let mut wanted_library_v2 = import(b"nid-a", 1, Outcome::MissingProvider);
    if let Some(k) = &mut wanted_library_v2.key {
        k.library_version = 2;
    }
    let mut wanted_library_v3 = wanted_library_v2;
    if let Some(k) = &mut wanted_library_v3.key {
        k.library_version = 3;
    }
    let bound = run(
        &r,
        &[
            import(b"nid-a", 3, Outcome::MissingProvider),
            import(b"nid-a", 1, Outcome::MissingProvider),
            wanted_library_v2,
        ],
    )
    .unwrap();
    let versions: Vec<_> = bound
        .iter()
        .map(|b| {
            let k = r.get(b.provider).unwrap().key;
            (k.module_version, k.library_version)
        })
        .collect();
    assert_eq!(versions, [(3, 1), (1, 1), (1, 2)]);
    assert_eq!(
        blocked(
            &r,
            &[
                import(b"nid-a", 2, Outcome::MissingProvider),
                wanted_library_v3,
                import(b"nid-b", 1, Outcome::MissingProvider),
            ]
        ),
        [
            (0, Reason::VersionMismatch),
            (1, Reason::VersionMismatch),
            (2, Reason::Missing)
        ]
    );
    // Other names never count as another version of the wanted key.
    for (module, library) in [
        (b"svc-modulf".as_slice(), LIBRARY),
        (MODULE, b"svc-librarz".as_slice()),
    ] {
        let mut other = import(b"nid-a", 2, Outcome::MissingProvider);
        other.key = other.key.map(|k| ImportKey {
            module,
            library,
            ..k
        });
        assert_eq!(blocked(&r, &[other]), [(0, Reason::Missing)]);
    }
}

#[test]
fn guest_supplied_definitions_and_linkage_failures_are_not_service_bindings() {
    let r = Registry::new(&[provider(b"nid-a", 1, Status::Implemented)]).unwrap();
    let mut defined = import(b"nid-a", 1, Outcome::UnsupportedIdentity);
    defined.defined = true;
    let mut data = import(b"nid-a", 1, Outcome::MissingProvider);
    data.kind = 1;
    let mut keyless = import(b"nid-a", 1, Outcome::MissingProvider);
    keyless.key = None;
    let imports = [
        import(b"nid-a", 1, Outcome::NullSymbol),
        defined,
        import(b"nid-a", 1, Outcome::ExactCandidate),
        import(b"nid-a", 1, Outcome::AmbiguousCandidates),
        import(b"nid-a", 1, Outcome::VersionMismatch),
        import(b"nid-a", 1, Outcome::Nonexportable),
        data,
        keyless,
        import(b"nid-a", 1, Outcome::MissingProvider),
    ];
    assert_eq!(
        blocked(&r, &imports),
        [
            (3, Reason::Linkage(Outcome::AmbiguousCandidates)),
            (4, Reason::Linkage(Outcome::VersionMismatch)),
            (5, Reason::Linkage(Outcome::Nonexportable)),
            (6, Reason::Kind),
            (7, Reason::Linkage(Outcome::MissingProvider)),
        ]
    );
    let ok = run(&r, &imports[..3]).unwrap();
    assert!(ok.is_empty());
    assert_eq!(run(&r, &imports[8..]).unwrap().len(), 1);
}

#[test]
fn output_order_and_ids_do_not_depend_on_registration_order() {
    let nids: [&'static [u8]; 6] = [b"n0", b"n1", b"n2", b"n3", b"n4", b"n5"];
    let statuses = [
        Status::Implemented,
        Status::DiagnosticTrap,
        Status::Unsupported,
    ];
    let base: Vec<_> = nids
        .iter()
        .enumerate()
        .map(|(i, nid)| provider(nid, 1, statuses[i % 3]))
        .collect();
    let imports: Vec<_> = nids
        .iter()
        .rev()
        .chain([b"zz".as_slice(), b"n0"].iter())
        .enumerate()
        .map(|(i, nid)| {
            let outcome = if i % 2 == 0 {
                Outcome::MissingProvider
            } else {
                Outcome::UnresolvedWeakPolicy
            };
            import(nid, 1, outcome)
        })
        .collect();
    let mut seen = None;
    let mut order = base.clone();
    for seed in 0..64u32 {
        // Deterministic permutations: a rotation and a swap per seed.
        let n = order.len();
        order.rotate_left(seed as usize % n);
        order.swap(seed as usize % 6, (seed as usize * 7 + 3) % 6);
        let r = Registry::new(&order).unwrap();
        let keys: Vec<_> = (0..r.len() as u32)
            .map(|i| r.get(ProviderId(i)).unwrap().key)
            .collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        let result = run(&r, &imports);
        let Err(PreflightError::Blocked(b)) = &result else {
            panic!("expected blocked");
        };
        assert!(b.windows(2).all(|w| w[0].requirement < w[1].requirement));
        match &seen {
            None => seen = Some(result),
            Some(first) => assert_eq!(first, &result, "seed {seed}"),
        }
    }
    let r = Registry::new(&base).unwrap();
    let bindable: Vec<_> = imports
        .iter()
        .copied()
        .filter(|i| {
            let k = i.key.unwrap();
            let status = base.iter().find(|p| p.key.nid == k.nid).map(|p| p.status);
            matches!(
                (status, i.outcome),
                (Some(Status::Implemented), _)
                    | (Some(Status::DiagnosticTrap), Outcome::UnresolvedWeakPolicy)
            )
        })
        .collect();
    let bound = run(&r, &bindable).unwrap();
    assert!(
        bound
            .windows(2)
            .all(|w| w[0].requirement < w[1].requirement)
    );
    assert_eq!(bound.len(), bindable.len());
}

#[test]
fn registry_rejects_duplicates_and_checks_caps_before_work() {
    let a = provider(b"nid-a", 1, Status::Implemented);
    let b = provider(b"nid-b", 1, Status::Implemented);
    let trap_a = provider(b"nid-a", 1, Status::DiagnosticTrap);
    assert_eq!(
        Registry::new(&[a, b, trap_a]).err(),
        Some(RegistryError::Duplicate(0, 2))
    );
    assert_eq!(
        Registry::new(&[trap_a, b, a]).err(),
        Some(RegistryError::Duplicate(0, 2))
    );
    // The count cap wins over every per-provider check.
    let mut bad = a;
    bad.key.nid = b"";
    assert_eq!(
        Registry::new(&vec![bad; MAX_PROVIDERS + 1]).err(),
        Some(RegistryError::TooManyProviders)
    );
    let many: Vec<_> = (0..MAX_PROVIDERS)
        .map(|i| {
            let nid: &'static [u8] = format!("nid-{i:05}").into_bytes().leak();
            provider(nid, 1, Status::Implemented)
        })
        .collect();
    assert_eq!(Registry::new(&many).unwrap().len(), MAX_PROVIDERS);
    let long: &'static [u8] = vec![b'x'; MAX_NAME + 1].leak();
    for (i, field) in [0, 1, 2].into_iter().enumerate() {
        for (name, ok) in [
            (&long[..MAX_NAME], true),
            (long, false),
            (&long[..0], false),
        ] {
            let mut p = provider(b"nid-c", 1, Status::Implemented);
            match field {
                0 => p.key.module = name,
                1 => p.key.library = name,
                _ => p.key.nid = name,
            }
            let result = Registry::new(&[a, p]);
            assert_eq!(result.is_ok(), ok, "field {i} len {}", name.len());
            if !ok {
                assert_eq!(result.err(), Some(RegistryError::Name(1)));
            }
        }
    }
    assert_eq!(Registry::new(&[]).unwrap().len(), 0);
    let codes = [
        RegistryError::TooManyProviders.code(),
        PreflightError::Limit.code(),
        PreflightError::Blocked(Box::new([])).code(),
    ];
    assert!(codes.iter().all(|c| !c.is_empty()));
}

#[test]
fn import_count_cap_is_checked_before_classification() {
    let r = Registry::new(&[]).unwrap();
    let defined = Import {
        defined: true,
        ..import(b"nid-a", 1, Outcome::Definition)
    };
    assert_eq!(
        check(&r, std::iter::repeat_n(defined, MAX_IMPORTS)).map(|b| b.len()),
        Ok(0)
    );
    assert_eq!(
        check(&r, std::iter::repeat_n(defined, MAX_IMPORTS + 1)),
        Err(PreflightError::Limit)
    );
}

#[test]
fn signatures_validate_lengths_strings_and_argument_counts() {
    const U32: Arg = Arg::Int {
        width: Width::W32,
        signed: false,
    };
    let fixed = |n| Arg::Out {
        len: Len::Fixed(n),
        null: Null::Rejected,
    };
    let by_arg = |i| Arg::In {
        len: Len::Arg(i),
        null: Null::Allowed,
    };
    let string = |max| Arg::Str {
        max,
        null: Null::Rejected,
    };
    let cases: Vec<(Vec<Arg>, bool)> = vec![
        (vec![fixed(1)], true),
        (vec![fixed(MAX_BUFFER)], true),
        (vec![fixed(0)], false),
        (vec![fixed(MAX_BUFFER + 1)], false),
        (vec![by_arg(1), U32], true),
        (vec![U32, by_arg(0)], true),
        (vec![by_arg(1), INT32], false),
        (vec![by_arg(1), fixed(4)], false),
        (vec![by_arg(2), U32], false),
        (vec![by_arg(0)], false),
        (vec![string(1)], true),
        (vec![string(MAX_STRING)], true),
        (vec![string(0)], false),
        (vec![string(MAX_STRING + 1)], false),
        (vec![U32; MAX_ARGS], true),
        (vec![U32; MAX_ARGS + 1], false),
    ];
    for (i, (args, ok)) in cases.into_iter().enumerate() {
        let mut p = provider(b"nid-a", 1, Status::Implemented);
        p.signature.args = args.leak();
        let result = Registry::new(&[p]);
        assert_eq!(result.is_ok(), ok, "case {i}");
        if !ok {
            assert_eq!(result.err(), Some(RegistryError::Signature(0)), "case {i}");
        }
    }
}

#[test]
fn narrow_integers_truncate_undefined_upper_bits_and_pointers_state_nullability() {
    let raw = 0xdead_beef_8000_00ff;
    let int = |width, signed| Arg::Int { width, signed }.decode(raw);
    assert_eq!(int(Width::W8, false), Ok(Value::Unsigned(0xff)));
    assert_eq!(int(Width::W8, true), Ok(Value::Signed(-1)));
    assert_eq!(int(Width::W16, false), Ok(Value::Unsigned(0xff)));
    assert_eq!(int(Width::W32, false), Ok(Value::Unsigned(0x8000_00ff)));
    assert_eq!(int(Width::W32, true), Ok(Value::Signed(-0x7fff_ff01)));
    assert_eq!(int(Width::W64, false), Ok(Value::Unsigned(raw)));
    assert_eq!(int(Width::W64, true), Ok(Value::Signed(raw as i64)));
    // Garbage above bit 31 never changes or rejects a 32-bit argument.
    for upper in [0, 1, 0xffff_ffff, 0x1234_5678] {
        let raw = (upper << 32) | 7;
        assert_eq!(
            Arg::Int {
                width: Width::W32,
                signed: true
            }
            .decode(raw),
            Ok(Value::Signed(7))
        );
    }
    let len = Len::Fixed(8);
    for (arg, nullable) in [
        (
            Arg::In {
                len,
                null: Null::Rejected,
            },
            false,
        ),
        (
            Arg::Out {
                len,
                null: Null::Allowed,
            },
            true,
        ),
        (
            Arg::Str {
                max: 8,
                null: Null::Rejected,
            },
            false,
        ),
        (
            Arg::Str {
                max: 8,
                null: Null::Allowed,
            },
            true,
        ),
    ] {
        let expected = if nullable {
            Ok(Value::Pointer(None))
        } else {
            Err(ArgError::Null)
        };
        assert_eq!(arg.decode(0), expected, "{arg:?}");
        // Pointers are full 64-bit guest addresses, never truncated.
        assert_eq!(arg.decode(raw), Ok(Value::Pointer(Some(GuestVa(raw)))));
    }
}

#[test]
fn diagnostics_are_redacted_to_indexes_and_reasons() {
    let r = Registry::new(&[]).unwrap();
    let text = format!(
        "{:?}",
        run(&r, &[import(b"private-nid", 1, Outcome::MissingProvider)])
    );
    assert!(
        !text.contains("private") && !text.contains("svc-"),
        "{text}"
    );
}
