//! Authored public fixtures exercising the entire checked source -> sparse -> linkage path.
use super::*;
use crate::container::linkage::{self, Definition, Gate, LinkageReport, Outcome};

mod limits;
mod semantics;

const MOD_OUT: u64 = 0x6100_0043;
const MOD_IN: u64 = 0x6100_0045;
const LIB_OUT: u64 = 0x6100_0047;
const LIB_IN: u64 = 0x6100_0049;
const NID: &[u8] = b"ABCDEFGHIJK";
#[derive(Clone)]
struct Sym {
    name: Vec<u8>,
    binding: u8,
    kind: u8,
    visibility: u8,
    section: u16,
    value: u64,
}
impl Sym {
    fn import() -> Self {
        Self {
            name: b"ABCDEFGHIJK#B#C".to_vec(),
            binding: 1,
            kind: 2,
            visibility: 0,
            section: 0,
            value: 0,
        }
    }
    fn export() -> Self {
        Self {
            section: 1,
            value: 0x8000,
            ..Self::import()
        }
    }
}
#[derive(Clone)]
struct Spec {
    names: Vec<(u64, u16, u16, Vec<u8>)>,
    symbols: Vec<Sym>,
    relocs: Vec<(u32, u32)>,
    attrs: Vec<(u64, u64)>,
    tls: bool,
}
impl Spec {
    fn importer() -> Self {
        Self {
            names: vec![
                (MOD_IN, 2, 0x102, b"module".to_vec()),
                (LIB_IN, 1, 7, b"library".to_vec()),
            ],
            symbols: vec![Sym::import()],
            relocs: vec![(7, 1)],
            attrs: vec![(0x6100_0019, 0x1234)],
            tls: false,
        }
    }
    fn provider() -> Self {
        Self {
            names: vec![
                (MOD_OUT, 2, 0x102, b"module".to_vec()),
                (LIB_OUT, 1, 7, b"library".to_vec()),
            ],
            symbols: vec![Sym::export()],
            relocs: vec![],
            attrs: vec![],
            tls: false,
        }
    }
}
fn append(strings: &mut Vec<u8>, name: &[u8]) -> u64 {
    let offset = strings.len();
    strings.extend_from_slice(name);
    strings.push(0);
    offset as u64
}
fn bytes(spec: &Spec, role: Role) -> Vec<u8> {
    let mut strings = vec![0];
    let mut tags = Vec::new();
    for (tag, id, version, name) in &spec.names {
        tags.push((
            *tag,
            append(&mut strings, name) | (u64::from(*version) << 32) | (u64::from(*id) << 48),
        ));
    }
    let mut syms = vec![0; 24 * (spec.symbols.len() + 1)];
    for (i, s) in spec.symbols.iter().enumerate() {
        let at = (i + 1) * 24;
        put32(&mut syms, at, append(&mut strings, &s.name) as u32);
        syms[at + 4] = (s.binding << 4) | s.kind;
        syms[at + 5] = s.visibility;
        put16(&mut syms, at + 6, s.section);
        put64(&mut syms, at + 8, s.value);
    }
    let mut payload = vec![0; 16];
    let str_at = payload.len();
    payload.extend_from_slice(&strings);
    payload.resize(payload.len().next_multiple_of(8), 0);
    let sym_at = payload.len();
    payload.extend_from_slice(&syms);
    let rel_at = payload.len();
    payload.resize(rel_at + spec.relocs.len() * 24, 0);
    let targets = payload.len();
    payload.resize(targets + spec.relocs.len() * 8, 0);
    for (i, &(kind, symbol)) in spec.relocs.iter().enumerate() {
        if kind != 0 {
            put64(
                &mut payload,
                rel_at + i * 24,
                0x18000 + (targets + i * 8) as u64,
            );
        }
        put64(
            &mut payload,
            rel_at + i * 24 + 8,
            u64::from(kind) | (u64::from(symbol) << 32),
        );
    }
    tags.extend([
        (5, 0x18000 + str_at as u64),
        (10, strings.len() as u64),
        (6, 0x18000 + sym_at as u64),
        (11, 24),
        (0x6100_003f, syms.len() as u64),
    ]);
    if !spec.relocs.is_empty() {
        tags.extend([
            (7, 0x18000 + rel_at as u64),
            (8, (spec.relocs.len() * 24) as u64),
            (9, 24),
        ]);
    }
    tags.extend_from_slice(&spec.attrs);
    tags.push((0, 0));
    let dynamic = payload.len();
    for (tag, value) in &tags {
        payload.extend_from_slice(&tag.to_le_bytes());
        payload.extend_from_slice(&value.to_le_bytes());
    }
    let mut p = vec![
        load(0x4000, 0x8000, 16, 16, 5),
        load(0x8000, 0x18000, payload.len(), payload.len() as u64, 6),
        P {
            kind: 2,
            flags: 4,
            file: 0x8000 + dynamic as u64,
            va: 0x18000 + dynamic as u64,
            size: tags.len() * 16,
            mem: (tags.len() * 16) as u64,
            align: 1,
        },
        P {
            kind: 0x6474_e552,
            flags: 4,
            file: 0x8000,
            va: 0x18000,
            size: 8,
            mem: 8,
            align: 1,
        },
    ];
    if spec.tls {
        p.push(P {
            kind: 7,
            flags: 4,
            file: 0x8000,
            va: 0x18000,
            size: 8,
            mem: 64,
            align: 1,
        });
    }
    let mut b = input(&p, role, if role == Role::Main { 0x8000 } else { 0 });
    file_write(&mut b, &p, 0x8000, &payload);
    b
}
fn checked(buffers: &[Vec<u8>]) -> SparseProcessPlan<'_> {
    let inputs: Vec<_> = buffers
        .iter()
        .enumerate()
        .map(|(i, b)| ModuleInput {
            bytes: b,
            placement: ModulePlacement {
                ordinal: 100 + i,
                role: if i == 0 { Role::Main } else { Role::Shared },
                bias: (i as u64) << 32,
            },
        })
        .collect();
    SparseProcessPlan::new(&inputs, Backend::Model, Limits::default()).unwrap()
}
fn pair(a: &Spec, b: &Spec) -> Vec<Vec<u8>> {
    vec![bytes(a, Role::Main), bytes(b, Role::Shared)]
}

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
