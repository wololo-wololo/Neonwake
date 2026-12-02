use super::*;

#[test]
fn maximum_relocation_count_is_linear_and_does_not_repeat_symbol_lookup() {
    let mut a = Spec::importer();
    a.relocs = vec![(7, 1); 1_000_000];
    let buffers = pair(&a, &Spec::provider());
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    assert_eq!(r.relocation_requirements().jump_slot, 1_000_000);
    assert_eq!(r.symbols()[1].relocation_uses, 1_000_000);
    assert_eq!(r.usage().symbol_lookups, 1);
    assert!(r.usage().workspace_peak < 2000);
}

#[test]
fn every_process_limit_accepts_equality_and_denies_one_less() {
    let buffers = pair(&Spec::importer(), &Spec::provider());
    let plan = checked(&buffers);
    linkage::assert_budget_lifetimes(&plan);
    let usage = LinkageReport::new(&plan, Default::default())
        .unwrap()
        .usage();
    for field in 0..5 {
        let value = match field {
            0 => usage.declarations,
            1 => usage.symbols,
            2 => usage.relocations,
            3 => usage.workspace_peak,
            _ => usage.name_bytes,
        };
        assert!(value > 0);
        for (limit, pass) in [(value, true), (value - 1, false)] {
            let mut l = linkage::Limits::default();
            match field {
                0 => l.declarations = limit,
                1 => l.symbols = limit,
                2 => l.relocations = limit,
                3 => l.workspace = limit,
                _ => l.name_bytes = limit,
            }
            let result = LinkageReport::new(&plan, l);
            assert_eq!(result.is_ok(), pass, "field {field}");
            if !pass {
                assert_eq!(result.unwrap_err(), linkage::Error::Limit);
            }
        }
    }
}

#[test]
fn many_small_modules_share_one_admission_allowance() {
    let mut specs = vec![Spec::importer(); 8];
    for s in &mut specs {
        s.relocs.clear();
    }
    let buffers: Vec<_> = specs
        .iter()
        .enumerate()
        .map(|(i, s)| bytes(s, if i == 0 { Role::Main } else { Role::Shared }))
        .collect();
    let plan = checked(&buffers);
    for l in [
        linkage::Limits {
            symbols: 15,
            ..Default::default()
        },
        linkage::Limits {
            declarations: 23,
            ..Default::default()
        },
    ] {
        assert_eq!(
            LinkageReport::new(&plan, l).unwrap_err(),
            linkage::Error::Limit
        );
    }
}

#[test]
fn lookup_growth_is_indexed_and_relocations_do_not_repeat_searches() {
    let mut previous = 0;
    for (modules, count) in [(2, 8), (8, 128), (64, 4095)] {
        let mut importer = Spec::importer();
        importer.symbols = vec![Sym::import(); count];
        importer.relocs = vec![(7, 1); count * 2];
        let mut provider = Spec::provider();
        provider.symbols = vec![Sym::export(); count];
        let buffers: Vec<_> = (0..modules)
            .map(|i| {
                bytes(
                    if i == 0 { &importer } else { &provider },
                    if i == 0 { Role::Main } else { Role::Shared },
                )
            })
            .collect();
        let plan = checked(&buffers);
        let r = LinkageReport::new(&plan, Default::default()).unwrap();
        let u = r.usage();
        assert_eq!(u.symbol_lookups, count);
        assert_eq!(u.relocations, count * 2);
        assert_eq!(r.candidates(1).unwrap().len(), (modules - 1) * count);
        let n = modules * (count + 1);
        let log = (usize::BITS - n.leading_zeros()) as usize;
        assert!(u.string_comparisons < 16 * n * log, "{u:?}");
        assert!(u.workspace_peak < 64 << 20);
        assert!(u.workspace_peak > previous);
        previous = u.workspace_peak;
        println!(
            "modules={modules} symbols={n} relocations={} lookups={} string_comparisons={} name_bytes={} workspace_peak={} allocations={}",
            u.relocations,
            u.symbol_lookups,
            u.string_comparisons,
            u.name_bytes,
            u.workspace_peak,
            u.allocations
        );
    }
}

#[test]
fn long_common_prefixes_and_non_utf8_names_are_bounded_exact_bytes() {
    let mut a = Spec::importer();
    let mut b = Spec::provider();
    for index in 0..2 {
        a.names[index].3 = vec![0xfe; 4095];
        b.names[index].3 = a.names[index].3.clone();
    }
    let buffers = pair(&a, &b);
    let plan = checked(&buffers);
    let r = LinkageReport::new(&plan, Default::default()).unwrap();
    assert_eq!(r.symbols()[1].outcome, Outcome::ExactCandidate);
    assert!(r.usage().name_bytes > 16000);
    assert_eq!(
        LinkageReport::new(
            &plan,
            linkage::Limits {
                name_bytes: 16000,
                ..Default::default()
            }
        )
        .unwrap_err(),
        linkage::Error::Limit
    );
}
