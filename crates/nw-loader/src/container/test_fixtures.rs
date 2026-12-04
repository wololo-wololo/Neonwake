//! Authored, synthetic console-container builders shared by nw-loader's tests and,
//! behind the `test-fixtures` feature, other crates' tests. No private input.
use super::sparse::{Limits, ModuleInput, ModulePlacement, Role, SparseProcessPlan};
use nw_memory::Backend;

/// One authored program header.
#[derive(Clone, Copy)]
pub struct P {
    pub kind: u32,
    pub flags: u32,
    pub file: u64,
    pub va: u64,
    pub size: usize,
    pub mem: u64,
    pub align: u64,
}
pub fn load(file: u64, va: u64, size: usize, mem: u64, flags: u32) -> P {
    P {
        kind: 1,
        flags,
        file,
        va,
        size,
        mem,
        align: 1,
    }
}
pub fn put16(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_le_bytes());
}
pub fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
pub fn put64(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}
pub fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
/// Authored coordinate oracle: physical sources are compact, independent of file
/// endpoints and guest VAs. No private input or reconstructed dense image.
pub fn input(programs: &[P], role: Role, entry: u64) -> Vec<u8> {
    let loads: Vec<_> = programs
        .iter()
        .enumerate()
        .filter(|(_, p)| matches!(p.kind, 1 | 0x6100_0000 | 0x6100_0010 | 0x6fff_ff00))
        .collect();
    let records = loads.len() * 2;
    let base = 32 + records * 32;
    let header = (base + 64 + programs.len() * 56).next_multiple_of(16) + 112;
    let prefix = header + records * 80 + 336;
    let mut b = vec![0; prefix];
    b[..8].copy_from_slice(&[0x4f, 0x15, 0x3d, 0x1d, 0, 1, 1, 0x12]);
    put32(&mut b, 8, 0x101);
    put16(&mut b, 12, header as u16);
    put16(&mut b, 14, (prefix - header) as u16);
    put16(&mut b, 24, records as u16);
    put16(&mut b, 26, 0x22);
    b[base..base + 9].copy_from_slice(b"\x7fELF\x02\x01\x01\x09\x02");
    put16(
        &mut b,
        base + 16,
        if role == Role::Main { 0xfe10 } else { 0xfe18 },
    );
    put16(&mut b, base + 18, 62);
    put32(&mut b, base + 20, 1);
    put64(&mut b, base + 24, entry);
    put64(&mut b, base + 32, 64);
    put16(&mut b, base + 52, 64);
    put16(&mut b, base + 54, 56);
    put16(&mut b, base + 56, programs.len() as u16);
    for (i, p) in programs.iter().enumerate() {
        let at = base + 64 + i * 56;
        put32(&mut b, at, p.kind);
        put32(&mut b, at + 4, p.flags);
        put64(&mut b, at + 8, p.file);
        put64(&mut b, at + 16, p.va);
        put64(&mut b, at + 32, p.size as u64);
        put64(&mut b, at + 40, p.mem);
        put64(&mut b, at + 48, p.align);
    }
    for (j, &(i, p)) in loads.iter().enumerate() {
        let d = 32 + j * 64;
        let s = d + 32;
        let hashes = p.size.div_ceil(16384) * 32;
        put64(&mut b, d, 0x10004 | ((j * 2 + 1) as u64) << 20);
        let at = b.len();
        put64(&mut b, d + 8, at as u64);
        put64(&mut b, d + 16, hashes as u64);
        put64(&mut b, d + 24, hashes as u64);
        b.resize(at + hashes, 0);
        let at = b.len();
        put64(&mut b, s, 0x2804 | (i as u64) << 20);
        put64(&mut b, s + 8, at as u64);
        put64(&mut b, s + 16, p.size as u64);
        put64(&mut b, s + 24, p.size as u64);
        b.resize(at + p.size, 0x31 + i as u8);
        if p.file == 0 {
            let n = p.size.min(64 + programs.len() * 56);
            let header = b[base..base + n].to_vec();
            b[at..at + n].copy_from_slice(&header);
        }
        for descriptor in programs.iter().filter(|d| d.kind == 2) {
            if descriptor.file >= p.file
                && descriptor.file + descriptor.size as u64 <= p.file + p.size as u64
            {
                let offset = (descriptor.file - p.file) as usize;
                b[at + offset..at + offset + descriptor.size].fill(0);
            }
        }
        b.resize(b.len().next_multiple_of(16), 0);
    }
    let len = b.len();
    put64(&mut b, 16, len as u64);
    b
}
pub fn file_write(b: &mut [u8], p: &[P], file: u64, data: &[u8]) {
    let (ordinal, owner) = p
        .iter()
        .enumerate()
        .find(|(_, p)| {
            p.kind == 1 && p.file <= file && file + data.len() as u64 <= p.file + p.size as u64
        })
        .unwrap();
    let records = usize::from(u16::from_le_bytes([b[24], b[25]]));
    let row = (0..records)
        .find(|&i| get64(b, 32 + i * 32) == 0x2804 | (ordinal as u64) << 20)
        .unwrap();
    let at = get64(b, 32 + row * 32 + 8) as usize + (file - owner.file) as usize;
    b[at..at + data.len()].copy_from_slice(data);
}

pub const MOD_OUT: u64 = 0x6100_0043;
pub const MOD_IN: u64 = 0x6100_0045;
pub const LIB_OUT: u64 = 0x6100_0047;
pub const LIB_IN: u64 = 0x6100_0049;
pub const NID: &[u8] = b"ABCDEFGHIJK";
#[derive(Clone)]
pub struct Sym {
    pub name: Vec<u8>,
    pub binding: u8,
    pub kind: u8,
    pub visibility: u8,
    pub section: u16,
    pub value: u64,
    /// `st_size`; zero unless a test sets it.
    pub size: u64,
}
impl Sym {
    pub fn import() -> Self {
        Self {
            name: b"ABCDEFGHIJK#B#C".to_vec(),
            binding: 1,
            kind: 2,
            visibility: 0,
            section: 0,
            value: 0,
            size: 0,
        }
    }
    pub fn export() -> Self {
        Self {
            section: 1,
            value: 0x8000,
            ..Self::import()
        }
    }
}
#[derive(Clone)]
pub struct Spec {
    pub names: Vec<(u64, u16, u16, Vec<u8>)>,
    pub symbols: Vec<Sym>,
    pub relocs: Vec<(u32, u32)>,
    pub attrs: Vec<(u64, u64)>,
    pub tls: bool,
}
impl Spec {
    pub fn importer() -> Self {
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
    pub fn provider() -> Self {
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
pub fn bytes(spec: &Spec, role: Role) -> Vec<u8> {
    bytes_with_addends(spec, role, &[], 0)
}
/// As `bytes`, with explicit addends for the first relocation records, and
/// every byte of the relocation targets set to `fill`. A nonzero `fill`
/// shows whether a patch wrote a target, even when it writes zero.
pub fn bytes_with_addends(spec: &Spec, role: Role, addends: &[i64], fill: u8) -> Vec<u8> {
    bytes_with(
        spec,
        role,
        addends,
        &Extras {
            fill,
            ..Extras::default()
        },
    )
}
/// An authored parameter envelope placed immediately before the relocation
/// target slots: `[size word | head | the first `fields` target slots]`.
/// The size word is written by the builder.
#[derive(Clone)]
pub struct Envelope {
    /// Program header kind, for example `0x6100_0001`.
    pub kind: u32,
    /// Bytes after the size word; at least 16 for the authored prefix.
    pub head: Vec<u8>,
    /// How many of the first relocation target slots the envelope includes.
    pub fields: usize,
    /// Extra declared memory bytes beyond the envelope.
    pub extra: u64,
    /// Additional identical descriptors of the same envelope (normally 0).
    pub repeat: usize,
}
/// Optional authored additions to `bytes_with_addends`.
#[derive(Clone, Default)]
pub struct Extras {
    /// Executable LOAD contents (at least 16 bytes are always declared).
    pub code: Vec<u8>,
    /// Executable LOAD flags; 5 (read and execute) when `None`.
    pub code_flags: Option<u32>,
    pub envelope: Option<Envelope>,
    /// RELRO extends from the data LOAD start through the envelope end.
    pub seal_envelope: bool,
    /// Zero-filled memory bytes after the code and data LOADs' file bytes.
    pub code_tail: u64,
    pub data_tail: u64,
    /// An extra RELRO descriptor over `[start, end)` of the code LOAD's
    /// addresses (code VA 0x8000).
    pub code_relro: Option<(u64, u64)>,
    /// Fill byte for the relocation target slots.
    pub fill: u8,
}
/// As `bytes_with_addends`, with authored code, flags and a parameter envelope.
pub fn bytes_with(spec: &Spec, role: Role, addends: &[i64], extras: &Extras) -> Vec<u8> {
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
        put64(&mut syms, at + 16, s.size);
    }
    let mut payload = vec![0; 16];
    let str_at = payload.len();
    payload.extend_from_slice(&strings);
    payload.resize(payload.len().next_multiple_of(8), 0);
    let sym_at = payload.len();
    payload.extend_from_slice(&syms);
    let rel_at = payload.len();
    payload.resize(rel_at + spec.relocs.len() * 24, 0);
    let envelope_at = payload.len();
    if let Some(e) = &extras.envelope {
        payload.resize(envelope_at + 8, 0);
        payload.extend_from_slice(&e.head);
    }
    let targets = payload.len();
    payload.resize(targets + spec.relocs.len() * 8, extras.fill);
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
        if let Some(&addend) = addends.get(i) {
            put64(&mut payload, rel_at + i * 24 + 16, addend as u64);
        }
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
    let envelope_size = extras
        .envelope
        .as_ref()
        .map(|e| targets - envelope_at + e.fields * 8);
    if let Some(size) = envelope_size {
        put64(&mut payload, envelope_at, size as u64);
    }
    let code = extras.code.len().max(16);
    let mut p = vec![
        load(
            0x4000,
            0x8000,
            code,
            code as u64 + extras.code_tail,
            extras.code_flags.unwrap_or(5),
        ),
        load(
            0x8000,
            0x18000,
            payload.len(),
            payload.len() as u64 + extras.data_tail,
            6,
        ),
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
    if let (Some(e), Some(size)) = (&extras.envelope, envelope_size) {
        if extras.seal_envelope {
            p[3].size = envelope_at + size;
            p[3].mem = p[3].size as u64;
        }
        for _ in 0..=e.repeat {
            p.push(P {
                kind: e.kind,
                flags: 4,
                file: 0x8000 + envelope_at as u64,
                va: 0x18000 + envelope_at as u64,
                size,
                mem: size as u64 + e.extra,
                align: 1,
            });
        }
    }
    if let Some((start, end)) = extras.code_relro {
        p.push(P {
            kind: 0x6474_e552,
            flags: 4,
            file: 0x4000 + (start - 0x8000),
            va: start,
            size: (end - start) as usize,
            mem: end - start,
            align: 1,
        });
    }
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
    if !extras.code.is_empty() {
        file_write(&mut b, &p, 0x4000, &extras.code);
    }
    b
}
pub fn checked(buffers: &[Vec<u8>]) -> SparseProcessPlan<'_> {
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
pub fn pair(a: &Spec, b: &Spec) -> Vec<Vec<u8>> {
    vec![bytes(a, Role::Main), bytes(b, Role::Shared)]
}
