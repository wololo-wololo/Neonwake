use crate::{
    linking::{StaticTls, TlsProfile},
    tls::{TlsCaps, TlsLayout},
};
use nw_loader::container::{
    sparse::{ModuleInput, ModulePlacement, Role, SparseProcessPlan},
    test_fixtures::{Spec, Sym, bytes, checked, get64, put32, put64},
};
use nw_memory::{Backend, GuestVa};

#[test]
fn initialized_tls_is_snapshotted_before_a_noaccess_load_is_sealed() {
    let mut spec = Spec::provider();
    spec.tls = true;
    spec.symbols[0].kind = 6;
    spec.symbols[0].value = 0;
    let mut input = bytes(&spec, Role::Main);
    let elf = 32 + usize::from(u16::from_le_bytes([input[24], input[25]])) * 32;
    put32(&mut input, elf + 64 + 56 + 4, 0); // data LOAD has no guest access.
    for backend in [Backend::Model, Backend::Host] {
        let process = SparseProcessPlan::new(
            &[ModuleInput {
                bytes: &input,
                placement: ModulePlacement {
                    ordinal: 17,
                    role: Role::Main,
                    bias: 0,
                },
            }],
            backend,
            Default::default(),
        )
        .unwrap();
        let image = process
            .link_diagnostic_with_tls(
                Default::default(),
                StaticTls::new(
                    TlsLayout::FREEBSD_AMD64,
                    TlsCaps::MAX,
                    TlsProfile::CommonSubset,
                ),
            )
            .unwrap();
        assert_eq!(image.tls_templates()[0].bytes(), &[0; 8]);
        assert!(
            image
                .memory()
                .read_exact(GuestVa(0x18000), &mut [0])
                .is_err()
        );
        image.close().unwrap();
    }
}

fn data_word(input: &mut [u8], address: u64, value: u64) {
    let physical = get64(input, 32 + 3 * 32 + 8) as usize;
    put64(input, physical + (address - 0x18000) as usize, value);
}

#[test]
fn independent_tls_values_and_ordinary_relocated_template_use_retained_owner() {
    let mut main = Spec::importer();
    main.attrs.clear();
    main.symbols[0].kind = 6;
    main.relocs = vec![(16, 1), (17, 1), (18, 1)];
    let mut first_tls = Spec::provider();
    first_tls.names.clear();
    first_tls.symbols.clear();
    first_tls.tls = true;
    let mut provider = Spec::provider();
    provider.tls = true;
    provider.symbols[0].kind = 6;
    provider.symbols[0].value = 5;
    provider.symbols.push(Sym {
        name: b"LMNOPQRSTUV#B#C".to_vec(),
        kind: 1,
        section: 0xfff1,
        value: 0x1234_5678_9abc_def0,
        ..Sym::export()
    });
    provider.relocs = vec![(1, 2)];
    let mut inputs = vec![
        bytes(&main, Role::Main),
        bytes(&first_tls, Role::Shared),
        bytes(&provider, Role::Shared),
    ];
    let source = checked(&inputs);
    let targets: Vec<_> = source.modules()[0]
        .metadata()
        .relocations()
        .iter()
        .map(|r| r.target)
        .collect();
    let template = source.modules()[2].metadata().relocations()[0].target;
    drop(source);
    data_word(&mut inputs[0], targets[2], u64::MAX);
    data_word(&mut inputs[0], targets[0] - 3 * 24 + 24 + 16, 3);
    data_word(
        &mut inputs[0],
        targets[0] - 3 * 24 + 2 * 24 + 16,
        (-2i64) as u64,
    );
    let last = &mut inputs[2];
    let elf = 32 + usize::from(u16::from_le_bytes([last[24], last[25]])) * 32;
    let tls = elf + 64 + 4 * 56;
    put64(last, tls + 8, 0x8000 + template - 0x18000);
    put64(last, tls + 16, template);
    for backend in [Backend::Model, Backend::Host] {
        let process = SparseProcessPlan::new(
            &inputs
                .iter()
                .enumerate()
                .map(|(i, b)| ModuleInput {
                    bytes: b,
                    placement: ModulePlacement {
                        ordinal: 1000 + i * 7,
                        role: if i == 0 { Role::Main } else { Role::Shared },
                        bias: (i as u64) << 32,
                    },
                })
                .collect::<Vec<_>>(),
            backend,
            Default::default(),
        )
        .unwrap();
        let image = process
            .link_diagnostic_with_tls(
                Default::default(),
                StaticTls::new(
                    TlsLayout::FREEBSD_AMD64,
                    TlsCaps::MAX,
                    TlsProfile::CommonSubset,
                ),
            )
            .unwrap();
        for (&target, expected) in targets.iter().zip([2, 8, (-125i64) as u64]) {
            let mut word = [0; 8];
            image
                .memory()
                .read_exact(GuestVa(target), &mut word)
                .unwrap();
            assert_eq!(u64::from_le_bytes(word), expected);
        }
        let resolver = image.tls_resolver();
        assert_eq!(resolver.module_id(0), None);
        assert_eq!(resolver.module_id(1).unwrap().index(), 1);
        assert_eq!(resolver.module_id(2).unwrap().index(), 2);
        assert_eq!(image.tls_templates()[1].module_index(), 2);
        assert_eq!(
            image.tls_templates()[1].bytes(),
            &0x1234_5678_9abc_def0u64.to_le_bytes()
        );
        image.close().unwrap();
    }
}
