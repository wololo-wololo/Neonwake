//! Authored dependency-coverage fixtures (#128): independent console module and
//! ELF namespaces, mixed guest/catalog claims and SONAME-less supplied modules.
//! Synthetic names only; no private identity.
use super::*;
use nw_loader::container::{
    linkage::LinkageReport,
    sparse::{
        Role, SparseProcessPlan,
        linked::{
            self,
            services::{Layout, summarize},
            tls,
        },
    },
    test_fixtures::*,
};
use nw_memory::GuestVa;
use std::{cell::Cell, rc::Rc};

const NEEDED: u64 = 1;
const SONAME: u64 = 14;
const NIDS: [&[u8]; 7] = [
    b"ABCDEFGHIJK",
    b"BCDEFGHIJKL",
    b"CDEFGHIJKLM",
    b"DEFGHIJKLMN",
    b"EFGHIJKLMNO",
    b"FGHIJKLMNOP",
    b"GHIJKLMNOPQ",
];
const MODULE: Coverage = Coverage {
    module: b"module",
    version: 0x102,
};
const OTHER: Coverage = Coverage {
    module: b"other",
    version: 1,
};

/// The complete file family in `module`/0x102 and a singleton clock family in
/// `other`/1, so either scope can be declared as coverage.
fn providers() -> (Vec<Provider>, Vec<(ProviderKey<'static>, Service)>) {
    let mut pairs: Vec<_> = Service::ALL[..7]
        .iter()
        .zip(NIDS)
        .map(|(&s, nid)| {
            (
                ProviderKey {
                    module: MODULE.module,
                    library: b"library",
                    nid,
                    module_version: MODULE.version,
                    library_version: 7,
                },
                s,
            )
        })
        .collect();
    pairs.push((
        ProviderKey {
            module: OTHER.module,
            library: b"library",
            nid: NIDS[0],
            module_version: OTHER.version,
            library_version: 7,
        },
        Service::PosixClockGettime,
    ));
    (pairs.iter().map(|(k, s)| s.provider(*k)).collect(), pairs)
}
fn build(
    coverage: &[Coverage],
    elf: &[ElfCoverage<'_>],
    guest: &[GuestNeeded],
) -> Result<Catalog, Error> {
    let (providers, pairs) = providers();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        coverage,
        elf,
        guest,
        1 << 20,
    )
}
fn spec(names: &[(u64, u16, u16, &[u8])]) -> Spec {
    Spec {
        names: names
            .iter()
            .map(|&(tag, id, version, name)| (tag, id, version, name.to_vec()))
            .collect(),
        symbols: vec![],
        relocs: vec![],
        attrs: vec![],
        tls: false,
    }
}
fn modules(specs: &[Spec]) -> Vec<Vec<u8>> {
    specs
        .iter()
        .enumerate()
        .map(|(i, s)| bytes(s, if i == 0 { Role::Main } else { Role::Shared }))
        .collect()
}
/// Records whether TLS preparation ran. The link gates precede it, and it
/// precedes every guest storage allocation, so `false` proves no storage.
struct Probe(Rc<Cell<bool>>);
impl tls::Resolver for Probe {
    fn prepare(&mut self, _: &SparseProcessPlan<'_>, _: usize) -> Result<usize, tls::Error> {
        self.0.set(true);
        Ok(0)
    }
    fn value(&self, _: tls::Request) -> Result<u64, tls::Error> {
        Err(tls::Error::Required)
    }
}
fn link(inputs: &[Vec<u8>], catalog: Catalog) -> Result<(), linked::Error> {
    let prepared = Rc::new(Cell::new(false));
    let result = checked(inputs).link_diagnostic_with_services(
        Default::default(),
        Probe(prepared.clone()),
        catalog,
        Layout::new(GuestVa(0x6000_0000), &[]).unwrap(),
    );
    match result {
        Ok(image) => {
            image.close().unwrap();
            Ok(())
        }
        Err(e) => {
            assert!(e.cleanup.is_none());
            if matches!(
                e.cause,
                linked::Error::MissingDependency | linked::Error::Services(_)
            ) {
                assert!(!prepared.get(), "refusal precedes preparation and storage");
            }
            Err(e.cause)
        }
    }
}
/// Per-dependency `(kind, supplied)` in report order, through the public trait.
fn decisions(inputs: &[Vec<u8>], catalog: &Catalog) -> Result<Vec<(DeclarationKind, bool)>, Error> {
    let plan = checked(inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let guests = catalog.check_guests(&report)?;
    let mut decided: Vec<_> = report
        .dependencies()
        .iter()
        .enumerate()
        .map(|(i, d)| {
            (
                report.declarations()[d.declaration_index].kind,
                catalog.supplies(&guests, &report, i),
            )
        })
        .collect();
    // The inspector groups records by tag; compare in a fixed kind order.
    decided.sort_unstable();
    Ok(decided)
}

#[test]
fn same_looking_elf_and_console_names_need_independent_coverage_both_ways() {
    // One importer declares DT_NEEDED "module" and a console import of
    // module/0x102: identical name bytes in disjoint namespaces.
    let inputs = modules(&[spec(&[
        (MOD_IN, 2, 0x102, b"module"),
        (NEEDED, 0, 0, b"module"),
    ])]);
    // Module coverage never covers the DT_NEEDED.
    let only_module = build(&[MODULE], &[], &[]).unwrap();
    assert_eq!(
        decisions(&inputs, &only_module).unwrap(),
        [
            (DeclarationKind::ModuleImport, true),
            (DeclarationKind::Needed, false)
        ]
    );
    assert_eq!(
        link(&inputs, only_module),
        Err(linked::Error::MissingDependency)
    );
    // ELF coverage "module" (standing for other/1) never covers module/0x102.
    let only_elf = build(
        &[OTHER],
        &[ElfCoverage {
            soname: b"module",
            modules: &[OTHER],
        }],
        &[],
    )
    .unwrap();
    assert_eq!(
        decisions(&inputs, &only_elf).unwrap(),
        [
            (DeclarationKind::ModuleImport, false),
            (DeclarationKind::Needed, true)
        ]
    );
    assert_eq!(
        link(&inputs, only_elf),
        Err(linked::Error::MissingDependency)
    );
    // Both explicit declarations together admit both records.
    let both = build(
        &[MODULE],
        &[ElfCoverage {
            soname: b"module",
            modules: &[MODULE],
        }],
        &[],
    )
    .unwrap();
    assert_eq!(link(&inputs, both), Ok(()));
}

#[test]
fn coverage_is_exact_bytes_and_versions_never_prefixes_or_suffixes() {
    let catalog = || {
        build(
            &[MODULE],
            &[ElfCoverage {
                soname: b"libmodule.so",
                modules: &[MODULE],
            }],
            &[],
        )
        .unwrap()
    };
    for (names, supplied) in [
        (&[(MOD_IN, 2, 0x103, b"module".as_slice())][..], false),
        (&[(MOD_IN, 2, 0x101, b"module")], false),
        (&[(MOD_IN, 2, 0x102, b"modul")], false),
        (&[(MOD_IN, 2, 0x102, b"module")], true),
        (&[(NEEDED, 0, 0, b"libmodule.so.1")], false),
        (&[(NEEDED, 0, 0, b"libmodule")], false),
        (&[(NEEDED, 0, 0, b"LIBMODULE.SO")], false),
        (&[(NEEDED, 0, 0, b"libmodule.so")], true),
    ] {
        let inputs = modules(&[spec(names)]);
        assert_eq!(decisions(&inputs, &catalog()).unwrap()[0].1, supplied);
        assert_eq!(
            link(&inputs, catalog()),
            if supplied {
                Ok(())
            } else {
                Err(linked::Error::MissingDependency)
            }
        );
    }
}

#[test]
fn guest_provided_dependencies_beside_catalog_coverage_conflict_before_storage() {
    let elf = [ElfCoverage {
        soname: b"libmodule.so",
        modules: &[MODULE],
    }];
    let importer = spec(&[
        (MOD_IN, 2, 0x102, b"module"),
        (NEEDED, 0, 0, b"libmodule.so"),
    ]);
    for (provider, extra) in [
        // Exact module export of the covered identity.
        (spec(&[(MOD_OUT, 2, 0x102, b"module")]), None),
        // Other-version module export of the covered name.
        (spec(&[(MOD_OUT, 2, 0x103, b"module")]), None),
        // Exact SONAME of the covered DT_NEEDED.
        (spec(&[(SONAME, 0, 0, b"libmodule.so")]), None),
        // Two SONAME declarations: ambiguous, still a guest claim.
        (
            spec(&[(SONAME, 0, 0, b"libmodule.so")]),
            Some(spec(&[(SONAME, 0, 0, b"libmodule.so")])),
        ),
    ] {
        let mut specs = vec![importer.clone(), provider];
        specs.extend(extra);
        let inputs = modules(&specs);
        let catalog = build(&[MODULE], &elf, &[]).unwrap();
        assert!(matches!(decisions(&inputs, &catalog), Err(Error::Conflict)));
        assert_eq!(
            link(&inputs, catalog),
            Err(linked::Error::Services(Error::Conflict))
        );
    }
    // The same guest set without catalog coverage of either name is not a
    // conflict: the exact SONAME and module candidates satisfy the gate alone.
    let inputs = modules(&[
        importer,
        spec(&[
            (MOD_OUT, 2, 0x102, b"module"),
            (SONAME, 0, 0, b"libmodule.so"),
        ]),
    ]);
    assert_eq!(link(&inputs, build(&[OTHER], &[], &[]).unwrap()), Ok(()));
}

#[test]
fn ambiguous_and_other_version_guests_never_fall_back_to_coverage() {
    // Without catalog coverage, ambiguity and version mismatch still refuse at
    // the dependency gate; coverage of them is a conflict (above), not a fix.
    for specs in [
        vec![
            spec(&[(NEEDED, 0, 0, b"libmodule.so")]),
            spec(&[(SONAME, 0, 0, b"libmodule.so")]),
            spec(&[(SONAME, 0, 0, b"libmodule.so")]),
        ],
        vec![
            spec(&[(MOD_IN, 2, 0x102, b"module")]),
            spec(&[(MOD_OUT, 2, 0x103, b"module")]),
        ],
    ] {
        let inputs = modules(&specs);
        assert_eq!(
            link(&inputs, build(&[OTHER], &[], &[]).unwrap()),
            Err(linked::Error::MissingDependency)
        );
    }
}

#[test]
fn elf_coverage_construction_refuses_inconsistent_associations_and_limits() {
    let other_name = [OTHER];
    let undeclared = [Coverage {
        module: b"module",
        version: 0x103,
    }];
    let doubled = [MODULE, MODULE];
    let long = [b'x'; super::super::MAX_NAME + 1];
    let long: &'static [u8] = Box::leak(Box::new(long));
    for (coverage, elf) in [
        // Empty association.
        (
            &[MODULE][..],
            vec![ElfCoverage {
                soname: b"a.so",
                modules: &[],
            }],
        ),
        // Associated module not declared as module coverage.
        (
            &[MODULE],
            vec![ElfCoverage {
                soname: b"a.so",
                modules: &other_name,
            }],
        ),
        // Associated version not declared.
        (
            &[MODULE],
            vec![ElfCoverage {
                soname: b"a.so",
                modules: &undeclared,
            }],
        ),
        // Duplicate SONAME, even with different associations.
        (
            &[MODULE, OTHER],
            vec![
                ElfCoverage {
                    soname: b"a.so",
                    modules: &[MODULE],
                },
                ElfCoverage {
                    soname: b"a.so",
                    modules: &[OTHER],
                },
            ],
        ),
        // Duplicate association inside one entry.
        (
            &[MODULE],
            vec![ElfCoverage {
                soname: b"a.so",
                modules: &doubled,
            }],
        ),
        // Empty and overlong SONAME.
        (
            &[MODULE],
            vec![ElfCoverage {
                soname: b"",
                modules: &[MODULE],
            }],
        ),
        (
            &[MODULE],
            vec![ElfCoverage {
                soname: long,
                modules: &[MODULE],
            }],
        ),
    ] {
        assert!(matches!(build(coverage, &elf, &[]), Err(Error::Identity)));
    }
    // A partial service family is refused whatever coverage is declared.
    let (providers, pairs) = providers();
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers[1..]).unwrap(),
            &pairs[1..],
            &[MODULE],
            &[ElfCoverage {
                soname: b"a.so",
                modules: &[MODULE],
            }],
            &[],
            1 << 20,
        ),
        Err(Error::Ownership)
    ));
    // Counts refuse before any per-entry validation or allocation: the entries
    // here are otherwise invalid, so Limit proves the order.
    let many = vec![
        ElfCoverage {
            soname: b"",
            modules: &[],
        };
        super::super::MAX_PROVIDERS + 1
    ];
    assert!(matches!(build(&[], &many, &[]), Err(Error::Limit)));
    let wide = vec![OTHER; super::super::MAX_PROVIDERS + 1];
    assert!(matches!(
        build(
            &[],
            &[ElfCoverage {
                soname: b"",
                modules: &wide,
            }],
            &[]
        ),
        Err(Error::Limit)
    ));
    let guests = vec![
        GuestNeeded {
            soname: b"",
            module: b"",
            version: 0,
        };
        super::super::MAX_PROVIDERS + 1
    ];
    assert!(matches!(build(&[], &[], &guests), Err(Error::Limit)));
}

#[test]
fn workspace_charge_includes_elf_and_guest_needed_capacity_exactly() {
    let elf = [ElfCoverage {
        soname: b"a.so",
        modules: &[MODULE, OTHER],
    }];
    let guest = [GuestNeeded {
        soname: b"b.so",
        module: b"companion",
        version: 1,
    }];
    let (providers, pairs) = providers();
    let make = |workspace| {
        Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs,
            &[MODULE, OTHER],
            &elf,
            &guest,
            workspace,
        )
    };
    let bound = make(1 << 20).unwrap().workspace_bound();
    let base = build(&[MODULE, OTHER], &[], &[]).unwrap().workspace_bound();
    assert!(bound > base);
    assert!(make(bound).is_ok());
    assert!(matches!(make(bound - 1), Err(Error::Limit)));
}

/// Main declares DT_NEEDED "libcomp.so" and imports companion/1; the
/// companion exports companion/1 and declares no SONAME.
fn companion_profile() -> (Spec, Spec) {
    (
        spec(&[(NEEDED, 0, 0, b"libcomp.so"), (MOD_IN, 2, 1, b"companion")]),
        spec(&[(MOD_OUT, 2, 1, b"companion")]),
    )
}
const COMPANION: GuestNeeded = GuestNeeded {
    soname: b"libcomp.so",
    module: b"companion",
    version: 1,
};
fn guest_catalog() -> Catalog {
    build(&[], &[], &[COMPANION]).unwrap()
}

#[test]
fn soname_less_supplied_module_satisfies_only_its_explicit_needed() {
    let (main, companion) = companion_profile();
    let inputs = modules(&[main.clone(), companion.clone()]);
    // Without the explicit entry the DT_NEEDED stays missing.
    assert_eq!(
        link(&inputs, build(&[], &[], &[]).unwrap()),
        Err(linked::Error::MissingDependency)
    );
    assert_eq!(
        decisions(&inputs, &guest_catalog()).unwrap(),
        [
            (DeclarationKind::ModuleImport, false),
            (DeclarationKind::Needed, true)
        ]
    );
    assert_eq!(link(&inputs, guest_catalog()), Ok(()));
    // Placement order does not matter: the companion may be any input.
    let mut swapped = main.clone();
    swapped.names.reverse();
    let inputs = modules(&[swapped, companion]);
    assert_eq!(link(&inputs, guest_catalog()), Ok(()));
}

#[test]
fn soname_less_rule_refuses_every_unproven_condition() {
    let (main, companion) = companion_profile();
    let mut with_soname = companion.clone();
    with_soname
        .names
        .push((SONAME, 0, 0, b"elsewhere.so".to_vec()));
    let mut no_import = main.clone();
    no_import.names.truncate(1);
    let mut other_version = main.clone();
    other_version.names[1].2 = 2;
    let cases: Vec<(&str, Vec<Spec>)> = vec![
        (
            "exporter declares a SONAME",
            vec![main.clone(), with_soname],
        ),
        (
            "two exporters",
            vec![main.clone(), companion.clone(), companion.clone()],
        ),
        (
            "importer lacks the module import",
            vec![no_import.clone(), companion.clone()],
        ),
        (
            "importer imports another version",
            vec![
                other_version,
                companion.clone(),
                spec(&[(MOD_OUT, 2, 2, b"companion")]),
            ],
        ),
        (
            // A different module imports the identity, not the declaring one.
            "import from another module",
            vec![
                no_import,
                companion.clone(),
                spec(&[(MOD_IN, 2, 1, b"companion")]),
            ],
        ),
        (
            // The importer's own import resolves to a different identity.
            "import resolves elsewhere",
            vec![
                spec(&[(NEEDED, 0, 0, b"libcomp.so"), (MOD_IN, 2, 1, b"elsewhere")]),
                companion.clone(),
                spec(&[(MOD_OUT, 2, 1, b"elsewhere")]),
            ],
        ),
        ("exporter absent", vec![main.clone()]),
    ];
    for (name, specs) in cases {
        let inputs = modules(&specs);
        let decided = decisions(&inputs, &guest_catalog()).unwrap();
        let needed = decided
            .iter()
            .find(|(kind, _)| *kind == DeclarationKind::Needed)
            .unwrap();
        assert!(!needed.1, "{name}");
        assert_eq!(
            link(&inputs, guest_catalog()),
            Err(linked::Error::MissingDependency),
            "{name}"
        );
    }
    // A supplied module declaring the SONAME itself is a guest claim: conflict.
    let mut named = companion;
    named.names.push((SONAME, 0, 0, b"libcomp.so".to_vec()));
    let inputs = modules(&[main, named]);
    assert_eq!(
        link(&inputs, guest_catalog()),
        Err(linked::Error::Services(Error::Conflict))
    );
}

#[test]
fn guest_needed_construction_refuses_overlapping_and_duplicate_claims() {
    let elf = [ElfCoverage {
        soname: b"libcomp.so",
        modules: &[MODULE],
    }];
    assert!(matches!(
        build(&[MODULE], &elf, &[COMPANION]),
        Err(Error::Conflict)
    ));
    // The module identity it names is catalog-covered: both claim one module.
    assert!(matches!(
        build(
            &[MODULE],
            &[],
            &[GuestNeeded {
                module: MODULE.module,
                version: MODULE.version,
                ..COMPANION
            }]
        ),
        Err(Error::Conflict)
    ));
    assert!(matches!(
        build(
            &[],
            &[],
            &[
                COMPANION,
                GuestNeeded {
                    module: b"else",
                    ..COMPANION
                }
            ]
        ),
        Err(Error::Identity)
    ));
    for bad in [
        GuestNeeded {
            soname: b"",
            ..COMPANION
        },
        GuestNeeded {
            module: b"",
            ..COMPANION
        },
    ] {
        assert!(matches!(build(&[], &[], &[bad]), Err(Error::Identity)));
    }
    // Two SONAMEs may name one identity; each still needs its own DT_NEEDED.
    let (main, companion) = companion_profile();
    let mut both = main;
    both.names.push((NEEDED, 0, 0, b"libcomp2.so".to_vec()));
    let inputs = modules(&[both, companion]);
    let pair = [
        COMPANION,
        GuestNeeded {
            soname: b"libcomp2.so",
            ..COMPANION
        },
    ];
    assert_eq!(link(&inputs, build(&[], &[], &pair).unwrap()), Ok(()));
    assert_eq!(
        link(&inputs, guest_catalog()),
        Err(linked::Error::MissingDependency)
    );
}

#[test]
fn facts_from_another_plan_never_supply() {
    let (main, companion) = companion_profile();
    let good = modules(&[main.clone(), companion]);
    let bad = modules(&[main]);
    let catalog = guest_catalog();
    let good_plan = checked(&good);
    let good_report = LinkageReport::new(&good_plan, Default::default()).unwrap();
    let facts = catalog.check_guests(&good_report).unwrap();
    assert!(catalog.supplies(&facts, &good_report, 0));
    let bad_plan = checked(&bad);
    let bad_report = LinkageReport::new(&bad_plan, Default::default()).unwrap();
    assert!(!catalog.supplies(&facts, &bad_report, 0));
    assert!(!catalog.supplies(&facts, &good_report, 99));
    // A second live report of the same plan is a different report too. (A
    // dropped report cannot be reused: facts borrow it; see the compile-fail
    // example on GuestFacts.)
    let again = LinkageReport::new(&good_plan, Default::default()).unwrap();
    assert!(!catalog.supplies(&facts, &again, 0));
    assert!(catalog.supplies(&catalog.check_guests(&again).unwrap(), &again, 0));
}

#[test]
fn facts_from_another_catalog_never_supply() {
    let (main, companion) = companion_profile();
    let inputs = modules(&[main, companion]);
    let plan = checked(&inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let first = guest_catalog();
    let facts = first.check_guests(&report).unwrap();
    assert!(first.supplies(&facts, &report, 0));
    // Identical content but another catalog: its generation differs.
    let same = guest_catalog();
    assert!(!same.supplies(&facts, &report, 0));
    // Another catalog whose fact index 0 names a different identity.
    let other = build(
        &[],
        &[],
        &[GuestNeeded {
            soname: COMPANION.soname,
            module: b"zzz",
            version: 9,
        }],
    )
    .unwrap();
    assert!(!other.supplies(&facts, &report, 0));
    assert!(!other.supplies(&other.check_guests(&report).unwrap(), &report, 0));
}

#[test]
fn catalog_coverage_of_a_name_a_supplied_guest_provides_conflicts() {
    let elf = [ElfCoverage {
        soname: b"libmodule.so",
        modules: &[MODULE],
    }];
    let needs = spec(&[(NEEDED, 0, 0, b"libmodule.so")]);
    let exporter = spec(&[(MOD_OUT, 2, 0x102, b"module")]);
    for (specs, coverage, elf, guest) in [
        // ELF coverage standing for a module a supplied guest exports, with no
        // import of it anywhere.
        (
            vec![needs.clone(), exporter.clone()],
            &[MODULE][..],
            &elf[..],
            &[][..],
        ),
        // Module coverage of an exported identity nothing imports.
        (vec![needs.clone(), exporter.clone()], &[MODULE], &[], &[]),
        // ELF coverage of a SONAME a supplied guest declares, unrequested.
        (
            vec![spec(&[]), spec(&[(SONAME, 0, 0, b"libmodule.so")])],
            &[MODULE],
            &elf,
            &[],
        ),
        // A guest-needed SONAME a supplied guest declares, unrequested.
        (
            vec![spec(&[]), spec(&[(SONAME, 0, 0, b"libcomp.so")])],
            &[],
            &[],
            &[COMPANION],
        ),
    ] {
        let inputs = modules(&specs);
        let catalog = build(coverage, elf, guest).unwrap();
        assert!(matches!(decisions(&inputs, &catalog), Err(Error::Conflict)));
        assert_eq!(
            link(&inputs, catalog),
            Err(linked::Error::Services(Error::Conflict))
        );
    }
    // Another version of the exported name is not the covered identity.
    let inputs = modules(&[needs, spec(&[(MOD_OUT, 2, 0x103, b"module")])]);
    let catalog = build(&[MODULE], &elf, &[]).unwrap();
    assert_eq!(link(&inputs, catalog), Ok(()));
}

#[test]
fn summary_counts_mirror_the_gate_and_service_binding() {
    // One covered import bound to the catalog, one unresolved strong import,
    // one weak import, one uncovered DT_NEEDED.
    let mut import = Spec::importer();
    import.attrs.clear();
    import.relocs.clear();
    import.names.push((NEEDED, 0, 0, b"libmissing.so".to_vec()));
    import.symbols.push(Sym {
        name: b"ZZZZZZZZZZZ#B#C".to_vec(),
        ..Sym::import()
    });
    import.symbols.push(Sym {
        name: b"YYYYYYYYYYY#B#C".to_vec(),
        binding: 2,
        ..Sym::import()
    });
    let inputs = modules(&[import]);
    let plan = checked(&inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let catalog = build(&[MODULE], &[], &[]).unwrap();
    let facts = catalog.check_guests(&report).unwrap();
    let summary = summarize(&report, &catalog, &facts);
    assert_eq!(summary.uncovered_dependencies, 1);
    assert_eq!(summary.resolver_symbols, 1);
    assert_eq!(summary.unresolved_symbols, 2);
    let none = summarize(&report, &linked::services::NoServices, &());
    assert_eq!(none.uncovered_dependencies, 2);
    assert_eq!(none.resolver_symbols, 0);
    assert_eq!(none.unresolved_symbols, 3);
    // An Err(VersionMismatch) lookup also stays unresolved rather than bound.
    let mut mismatch = Spec::importer();
    mismatch.attrs.clear();
    mismatch.relocs.clear();
    mismatch.names[0].2 = 0x103;
    let inputs = modules(&[mismatch]);
    let plan = checked(&inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    let facts = catalog.check_guests(&report).unwrap();
    let summary = summarize(&report, &catalog, &facts);
    assert_eq!(summary.resolver_symbols, 0);
    assert_eq!(summary.unresolved_symbols, 1);
}

#[test]
fn catalog_binds_implemented_weak_references_and_never_proves_absence() {
    // #129: a weak import without a guest candidate binds to an implemented
    // service; a catalog that lacks the identity leaves it refused, never zero.
    for (nid, bound) in [(b"ABCDEFGHIJK#B#C", true), (b"ZZZZZZZZZZZ#B#C", false)] {
        let mut import = Spec::importer();
        import.attrs.clear();
        import.symbols[0].binding = 2;
        import.symbols[0].name = nid.to_vec();
        let inputs = modules(&[import]);
        let plan = checked(&inputs);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        assert_eq!(report.symbols()[1].absence_scope, None);
        let catalog = build(&[MODULE], &[], &[]).unwrap();
        let facts = catalog.check_guests(&report).unwrap();
        let summary = summarize(&report, &catalog, &facts);
        assert_eq!(summary.resolver_symbols, usize::from(bound));
        assert_eq!(summary.weak_resolver_symbols, usize::from(bound));
        assert_eq!(summary.unresolved_symbols, usize::from(!bound));
        assert_eq!(summary.absent_weak_symbols, 0);
        let catalog = build(&[MODULE], &[], &[]).unwrap();
        let main = &plan.modules()[0];
        let target = main.layout().placement().bias + main.metadata().relocations()[0].target;
        let result = checked(&inputs).link_diagnostic_with_services(
            Default::default(),
            tls::NoTls,
            catalog,
            Layout::new(GuestVa(0x6000_0000), &[]).unwrap(),
        );
        if bound {
            let image = result.unwrap();
            let nw_loader::container::binding::Resolution::Service { entry, .. } =
                image.bindings()[1]
            else {
                panic!("{:?}", image.bindings()[1]);
            };
            // The weak reference's JUMP_SLOT holds the service entry.
            let mut word = [0; 8];
            image
                .memory()
                .read_exact(GuestVa(target), &mut word)
                .unwrap();
            assert_eq!(u64::from_le_bytes(word), entry.0);
            assert!(entry.0 >= 0x6000_0000);
            image.close().unwrap();
        } else {
            assert_eq!(
                result.err().unwrap().cause,
                linked::Error::Patches(nw_loader::container::patches::Error::UnresolvedSymbol)
            );
        }
    }
}

#[test]
fn catalog_implementing_a_guest_proven_absent_weak_identity_conflicts() {
    // #129: the supplied guest exports the exact module/library scope without
    // the weak function, while the catalog implements that identity.
    let mut import = Spec::importer();
    import.attrs.clear();
    import.symbols[0].binding = 2;
    let mut guest = Spec::provider();
    guest.symbols[0].name = b"ZZZZZZZZZZZ#B#C".to_vec();
    let inputs = modules(&[import, guest]);
    let plan = checked(&inputs);
    let report = LinkageReport::new(&plan, Default::default()).unwrap();
    assert_eq!(report.symbols()[1].absence_scope, Some(1));
    let catalog = build(&[], &[], &[]).unwrap();
    assert!(matches!(
        catalog.check_guests(&report),
        Err(Error::Conflict)
    ));
    assert_eq!(
        link(&inputs, build(&[], &[], &[]).unwrap()),
        Err(linked::Error::Services(Error::Conflict))
    );
}
