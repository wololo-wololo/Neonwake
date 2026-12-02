use super::{common::*, wrap};
use nw_loader::container::{
    Container,
    dynamic::{
        Error, MAX_DYNAMIC_RECORDS, MAX_RELOCATIONS, MAX_STRING_BYTES, MAX_SYMBOLS, Metadata,
    },
};

const FILE: usize = 0x1000;
const VA: u64 = 0x4000;
const DYN: usize = FILE + 0x100;
const STR: usize = FILE + 0x600;
const SYM: usize = FILE + 0x800;
const SECRET: &[u8] = b"PRIVATE_SYMBOL_SENTINEL";
fn va(file: usize) -> u64 {
    VA + (file - FILE) as u64
}

struct Fixture {
    bytes: Vec<u8>,
    hash: usize,
    rela: usize,
    plt: usize,
    target: usize,
    init: usize,
}
impl Fixture {
    fn new(symbols: usize, relatives: usize) -> Self {
        assert!(symbols >= 4);
        let hash = (SYM + symbols * 24).next_multiple_of(16);
        let hash_size = (3 + symbols) * 4;
        let rela = (hash + hash_size).next_multiple_of(16);
        let plt = rela + (relatives + 2) * 24;
        let init = plt + 24;
        let target = (init + 8).next_multiple_of(16);
        let end = target + (relatives + 5) * 8;
        let mut bytes = vec![0; end];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        put16(&mut bytes, 16, 3);
        put16(&mut bytes, 18, 62);
        put32(&mut bytes, 20, 1);
        put64(&mut bytes, 24, VA);
        put64(&mut bytes, 32, 64);
        put16(&mut bytes, 52, 64);
        put16(&mut bytes, 54, 56);
        put16(&mut bytes, 56, 3);
        put32(&mut bytes, ph(0), 1);
        put32(&mut bytes, ph(0) + 4, 7);
        put64(&mut bytes, ph(0) + 8, FILE as u64);
        put64(&mut bytes, ph(0) + 16, VA);
        put64(&mut bytes, ph(0) + 32, (end - FILE) as u64);
        put64(&mut bytes, ph(0) + 40, (end - FILE + 64) as u64);
        put64(&mut bytes, ph(0) + 48, 4096);
        bytes[FILE..FILE + 6].copy_from_slice(&CODE);
        let strings = b"\0PRIVATE_SYMBOL_SENTINEL\0dep\0self\0library\0";
        bytes[STR..STR + strings.len()].copy_from_slice(strings);
        let dep = 2 + SECRET.len() as u64;
        let own = dep + 4;
        let lib = own + 5;
        for i in 1..symbols {
            let at = SYM + i * 24;
            put32(&mut bytes, at, 1);
            bytes[at + 4] = if i == 3 {
                0x16
            } else if i == 1 {
                0x12
            } else {
                0x22
            };
            if i != 1 {
                put16(&mut bytes, at + 6, 1);
                put64(&mut bytes, at + 8, if i == 3 { 0 } else { VA });
                put64(&mut bytes, at + 16, if i == 3 { 8 } else { 6 });
            }
        }
        put32(&mut bytes, hash, 1);
        put32(&mut bytes, hash + 4, symbols as u32);
        // All hash links end at STN_UNDEF; no chain traversal is needed.
        for i in 0..relatives + 3 {
            let at = if i == relatives + 2 {
                plt
            } else {
                rela + i * 24
            };
            let (kind, sym) = if i < relatives {
                (8, 0)
            } else if i == relatives {
                (6, 1)
            } else if i == relatives + 1 {
                (16, 3)
            } else {
                (7, 1)
            };
            put64(&mut bytes, at, va(target + i * 8));
            put64(&mut bytes, at + 8, kind | (sym << 32));
            if kind == 8 {
                put64(&mut bytes, at + 16, VA);
            }
        }
        put64(&mut bytes, init, u64::MAX); // Recorded before relocation; never followed.
        let tags = [
            (1, dep),
            (14, own),
            (5, va(STR)),
            (10, strings.len() as u64),
            (6, va(SYM)),
            (11, 24),
            (4, va(hash)),
            (0x6100003f, (symbols * 24) as u64),
            (0x6100003d, hash_size as u64),
            (7, va(rela)),
            (8, ((relatives + 2) * 24) as u64),
            (9, 24),
            (23, va(plt)),
            (2, 24),
            (20, 7),
            (0x6ffffff9, relatives as u64),
            (3, va(target + (relatives + 4) * 8)),
            (12, VA),
            (13, VA),
            (25, va(init)),
            (27, 8),
            (26, u64::MAX),
            (28, 0),
            (32, u64::MAX),
            (33, 0),
            (0x61000045, (1 << 48) | dep),
            (0x61000049, (2 << 48) | lib),
            (0x61000019, (2 << 48) | 9),
            (30, 8),
        ];
        for (i, (tag, value)) in tags.into_iter().enumerate() {
            put64(&mut bytes, DYN + i * 16, tag);
            put64(&mut bytes, DYN + i * 16 + 8, value);
        }
        put32(&mut bytes, ph(1), 2);
        put64(&mut bytes, ph(1) + 8, DYN as u64);
        put64(&mut bytes, ph(1) + 16, va(DYN));
        put64(&mut bytes, ph(1) + 32, ((tags.len() + 1) * 16) as u64);
        put64(&mut bytes, ph(1) + 40, ((tags.len() + 1) * 16) as u64);
        put32(&mut bytes, ph(2), 7);
        put64(&mut bytes, ph(2) + 8, FILE as u64);
        put64(&mut bytes, ph(2) + 16, VA);
        put64(&mut bytes, ph(2) + 32, 8);
        put64(&mut bytes, ph(2) + 40, 16);
        put64(&mut bytes, ph(2) + 48, 16);
        Self {
            bytes,
            hash,
            rela,
            plt,
            target,
            init,
        }
    }
    fn tag_at(&self, tag: u64) -> usize {
        (DYN..STR)
            .step_by(16)
            .find(|&at| super::get64(&self.bytes, at) == tag)
            .unwrap()
    }
    fn set(&mut self, tag: u64, value: u64) {
        let at = self.tag_at(tag);
        put64(&mut self.bytes, at + 8, value);
    }
    fn inspect(&self) -> Result<Metadata, Error> {
        let b = wrap(&self.bytes);
        Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap()
            .inspect_dynamic()
    }
}

#[test]
fn exact_authored_metadata_and_redacted_debug() {
    let f = Fixture::new(4, 1);
    let m = f.inspect().unwrap();
    assert_eq!(m.symbols().len(), 4);
    assert_eq!(m.relocations().len(), 4);
    assert_eq!(m.symbol_name(1), Some(SECRET));
    assert_eq!(m.symbol_name(100), None);
    assert_eq!(m.symbols()[2].binding, 2);
    assert_eq!(m.symbols()[3].kind, 6);
    assert_eq!(m.tls()[0].initialized_bytes, 8);
    assert_eq!(m.tls()[0].memory_bytes, 16);
    assert_eq!(
        m.names().iter().map(|n| n.tag).collect::<Vec<_>>(),
        [1, 14, 0x61000045, 0x61000049]
    );
    assert_eq!(m.record_name(0), Some(b"dep".as_slice()));
    assert_eq!(m.record_name(1), Some(b"self".as_slice()));
    assert_eq!(
        m.relocations().iter().map(|r| r.kind).collect::<Vec<_>>(),
        [8, 6, 16, 7]
    );
    assert_eq!(m.relocations()[0].addend, VA as i64);
    assert!(m.relocations()[3].plt);
    assert_eq!(m.entry_address(), Some(VA));
    assert!(m.got_address().is_some());
    assert_eq!(
        m.initialization()
            .iter()
            .find(|i| i.tag == 25)
            .unwrap()
            .values,
        [u64::MAX]
    );
    assert_eq!(m.unresolved_programs(), 0);
    let debug = format!(
        "{m:?}{:?}{:?}{:?}{:?}{:?}{:?}",
        m.symbols(),
        m.names(),
        m.attributes(),
        m.relocations(),
        m.tls(),
        m.initialization()
    );
    assert!(!debug.contains("PRIVATE_SYMBOL_SENTINEL"));
    assert!(!debug.contains(&VA.to_string()));
}

#[test]
fn dynamic_tags_are_bounded_terminated_and_not_guessed() {
    for (tag, value, error) in [
        (11, 8, Error::Symbols),
        (9, 8, Error::Relocations),
        (20, 17, Error::Relocations),
        (8, 25, Error::Relocations),
        (27, 9, Error::Dynamic),
        (0x6ffffff9, 4, Error::Relocations),
        (14, u64::MAX, Error::Strings),
        (3, u64::MAX, Error::Overflow),
        (10, MAX_STRING_BYTES as u64 + 1, Error::Limit),
        (0x6100003f, 25, Error::Symbols),
    ] {
        let mut f = Fixture::new(4, 1);
        f.set(tag, value);
        assert_eq!(f.inspect().unwrap_err(), error, "tag {tag}");
    }
    for tag in [0x61000035, 0x6100002f, 0x61000007, 0xffff, 22] {
        let mut f = Fixture::new(4, 1);
        let at = f.tag_at(30);
        put64(&mut f.bytes, at, tag);
        assert_eq!(f.inspect().unwrap_err(), Error::UnsupportedTag);
    }
    let mut f = Fixture::new(4, 1);
    let at = f.tag_at(30);
    put64(&mut f.bytes, at, 5);
    assert_eq!(f.inspect().unwrap_err(), Error::Dynamic);
    let mut f = Fixture::new(4, 1);
    let at = f.tag_at(30);
    put64(&mut f.bytes, at, 1);
    put64(&mut f.bytes, at + 8, 2 + SECRET.len() as u64);
    assert_eq!(
        f.inspect()
            .unwrap()
            .names()
            .iter()
            .filter(|n| n.tag == 1)
            .count(),
        2
    );
    let mut f = Fixture::new(4, 1);
    let len = super::get64(&f.bytes, ph(1) + 32);
    put64(&mut f.bytes, ph(1) + 32, len - 16);
    put64(&mut f.bytes, ph(1) + 40, len - 16);
    assert_eq!(f.inspect().unwrap_err(), Error::Dynamic);
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, DYN + 29 * 16 + 8, 1);
    assert_eq!(f.inspect().unwrap_err(), Error::Dynamic);
    // Records after DT_NULL are uncounted zero padding; any nonzero word rejects.
    for (offset, word, expected) in [
        (0, 0, Ok(30)),
        (0, 5, Err(Error::Dynamic)),
        (8, 1, Err(Error::Dynamic)),
    ] {
        let mut f = Fixture::new(4, 1);
        let len = super::get64(&f.bytes, ph(1) + 32);
        assert_eq!(len, 30 * 16);
        put64(&mut f.bytes, ph(1) + 32, len + 16);
        put64(&mut f.bytes, ph(1) + 40, len + 16);
        put64(&mut f.bytes, DYN + len as usize + offset, word);
        assert_eq!(f.inspect().map(|m| m.dynamic_records()), expected);
    }
    let mut f = Fixture::new(4, 1);
    put64(
        &mut f.bytes,
        ph(1) + 32,
        (MAX_DYNAMIC_RECORDS as u64 + 1) * 16,
    );
    put64(
        &mut f.bytes,
        ph(1) + 40,
        (MAX_DYNAMIC_RECORDS as u64 + 1) * 16,
    );
    // Container source construction permits missing non-owner bytes; inspector checks count first.
    assert_eq!(f.inspect().unwrap_err(), Error::Limit);
}

#[test]
fn virtual_addresses_cannot_be_file_offsets_bss_or_cross_a_load() {
    for tag in [4, 5, 6, 7, 23, 25, 12, 3] {
        let mut f = Fixture::new(4, 1);
        f.set(tag, STR as u64);
        assert_eq!(f.inspect().unwrap_err(), Error::Address, "tag {tag}");
    }
    let mut f = Fixture::new(4, 1);
    f.set(5, va(f.bytes.len()));
    assert_eq!(f.inspect().unwrap_err(), Error::Address);
    let mut f = Fixture::new(4, 1);
    let at = ph(1) + 16;
    put64(&mut f.bytes, at, va(DYN + 16));
    assert_eq!(f.inspect().unwrap_err(), Error::Program);
    let mut f = Fixture::new(4, 1);
    put32(&mut f.bytes, ph(0) + 4, 6);
    assert_eq!(f.inspect().unwrap_err(), Error::Symbols);
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, ph(0) + 16, u64::MAX - 10);
    assert_eq!(f.inspect().unwrap_err(), Error::Overflow);
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, ph(0) + 48, 3);
    assert_eq!(f.inspect().unwrap_err(), Error::Program);
}

#[test]
fn symbol_hash_strings_and_tls_bounds() {
    for (at, value, error) in [(SYM + 24, 999u32, Error::Strings), (SYM, 1, Error::Symbols)] {
        let mut f = Fixture::new(4, 1);
        put32(&mut f.bytes, at, value);
        assert_eq!(f.inspect().unwrap_err(), error);
    }
    let mut f = Fixture::new(4, 1);
    let h = f.hash;
    put32(&mut f.bytes, h + 4, 5);
    assert_eq!(f.inspect().unwrap_err(), Error::Symbols);
    let mut f = Fixture::new(4, 1);
    let h = f.hash;
    put32(&mut f.bytes, h + 8, 4);
    assert_eq!(f.inspect().unwrap_err(), Error::Symbols);
    let mut f = Fixture::new(4, 1);
    f.set(0x6100003d, 12);
    assert_eq!(f.inspect().unwrap_err(), Error::Symbols);
    let mut f = Fixture::new(4, 1);
    f.set(0x6100003f, 5 * 24); // Hash size/count stay valid; only explicit count disagrees.
    assert_eq!(f.inspect().unwrap_err(), Error::Symbols);
    let mut f = Fixture::new(4, 1);
    let len = super::get64(&f.bytes, f.tag_at(10) + 8) as usize;
    f.bytes[STR + len - 1] = 1;
    assert_eq!(f.inspect().unwrap_err(), Error::Strings);
    for at in [SYM + 24 + 4, SYM + 24 + 5] {
        let mut f = Fixture::new(4, 1);
        f.bytes[at] = 255;
        assert_eq!(f.inspect().unwrap_err(), Error::UnsupportedSymbol);
    }
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, SYM + 3 * 24 + 16, 17);
    assert_eq!(f.inspect().unwrap_err(), Error::Tls);
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, ph(2) + 40, 7);
    assert_eq!(f.inspect().unwrap_err(), Error::Tls);
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, ph(2) + 16, VA + 8);
    assert_eq!(f.inspect().unwrap_err(), Error::Tls);
    let mut f = Fixture::new(4, 1);
    let h = f.hash;
    put32(&mut f.bytes, h + 4, MAX_SYMBOLS as u32 + 1);
    assert_eq!(f.inspect().unwrap_err(), Error::Limit);
}

#[test]
fn relocation_indexes_types_destinations_and_overlap() {
    let mut f = Fixture::new(4, 1);
    put32(&mut f.bytes, ph(0) + 4, 5); // RX symbols remain valid; relocation writes do not.
    assert_eq!(f.inspect().unwrap_err(), Error::Relocations);
    let mut f = Fixture::new(4, 1);
    let at = f.rela + 8;
    put64(&mut f.bytes, at, 1u64 << 32 | 6); // Otherwise valid, but not a RELATIVE prefix.
    assert_eq!(f.inspect().unwrap_err(), Error::Relocations);
    for (slot, info, error) in [
        (0, 1u64 << 32 | 8, Error::Relocations),
        (1, 99u64 << 32 | 6, Error::Relocations),
        (1, 6, Error::Relocations),
        (1, 3u64 << 32 | 6, Error::Relocations),
        (2, 1u64 << 32 | 16, Error::Relocations),
        (0, 999, Error::UnsupportedRelocation),
    ] {
        let mut f = Fixture::new(4, 1);
        let at = f.rela + slot * 24 + 8;
        put64(&mut f.bytes, at, info);
        assert_eq!(f.inspect().unwrap_err(), error);
    }
    for displacement in [0, 1, 7] {
        let mut f = Fixture::new(4, 1);
        let at = f.plt;
        let address = va(f.target) + displacement;
        put64(&mut f.bytes, at, address);
        assert_eq!(f.inspect().unwrap_err(), Error::Relocations);
    }
    let mut f = Fixture::new(4, 1);
    let at = f.rela;
    put64(&mut f.bytes, at, VA - 1);
    assert_eq!(f.inspect().unwrap_err(), Error::Address);
    let mut f = Fixture::new(4, 1);
    f.set(8, MAX_RELOCATIONS as u64 * 24);
    assert_eq!(f.inspect().unwrap_err(), Error::Limit); // PLT charged in same budget.
}

#[test]
fn alternate_symbol_counts_and_relocation_forms_remain_checked() {
    for remove in [&[4, 0x6100003d][..], &[0x6100003f, 0x6100003d][..]] {
        let mut f = Fixture::new(4, 1);
        for &tag in remove {
            let at = f.tag_at(tag);
            put64(&mut f.bytes, at, 1);
            put64(&mut f.bytes, at + 8, 1);
        }
        assert_eq!(f.inspect().unwrap().symbols().len(), 4);
    }
    let mut f = Fixture::new(4, 1);
    let at = f.rela + 24;
    put64(&mut f.bytes, at + 8, 1u64 << 32 | 1);
    put64(&mut f.bytes, at + 16, u64::MAX);
    let m = f.inspect().unwrap();
    assert_eq!(m.relocations()[1].kind, 1);
    assert_eq!(m.relocations()[1].addend, -1);
    let at = f.plt;
    f.bytes[at..at + 24].fill(0);
    assert_eq!(f.inspect().unwrap().relocations()[3].kind, 0);
    put64(&mut f.bytes, at + 16, 1);
    assert_eq!(f.inspect().unwrap_err(), Error::Relocations);
}

#[test]
fn growth_counts_exact_metadata_without_executing_or_dense_reconstruction() {
    let mut previous = 0;
    for n in [8, 128, 4096] {
        let mut f = Fixture::new(n, n);
        // Unresolved sections remain a reconstruction error even when metadata checks pass.
        put64(&mut f.bytes, 40, u64::MAX);
        let b = wrap(&f.bytes);
        let c = Container::parse(&b).unwrap();
        let view = c.program_payloads().unwrap();
        assert_eq!(
            view.reconstruction_status(),
            Err(nw_loader::container::Error::Sections)
        );
        let m = view.inspect_dynamic().unwrap();
        assert_eq!(m.symbols().len(), n);
        assert_eq!(m.relocations().len(), n + 3);
        assert!(m.read_bytes() > previous);
        assert!(m.read_bytes() < n * 80 + 4096);
        previous = m.read_bytes();
        for (i, rel) in m.relocations().iter().take(n).enumerate() {
            assert_eq!(rel.target, va(f.target + i * 8));
            assert_eq!(rel.kind, 8);
            assert_eq!(rel.addend, VA as i64);
        }
        assert_eq!(
            m.initialization()
                .iter()
                .find(|r| r.tag == 25)
                .unwrap()
                .values,
            [super::get64(&f.bytes, f.init)]
        );
    }
}

#[test]
fn incomplete_groups_and_conflicting_namespaces_reject() {
    for tag in [5, 10, 6, 11, 7, 8, 9, 23, 2, 20, 25, 27, 26, 28, 32, 33] {
        let mut f = Fixture::new(4, 1);
        let at = f.tag_at(tag);
        // Replace a required companion with a harmless repeated dependency.
        put64(&mut f.bytes, at, 1);
        put64(&mut f.bytes, at + 8, 1);
        assert_eq!(f.inspect().unwrap_err(), Error::Dynamic, "tag {tag}");
    }
    for tag in [0x6100000f, 0x61000045] {
        let mut f = Fixture::new(4, 1);
        let at = f.tag_at(30);
        let existing = super::get64(&f.bytes, f.tag_at(0x61000045) + 8);
        put64(&mut f.bytes, at, tag);
        put64(&mut f.bytes, at + 8, existing);
        assert_eq!(f.inspect().unwrap_err(), Error::Dynamic);
    }
    let mut f = Fixture::new(4, 1);
    let at = f.tag_at(30);
    put64(&mut f.bytes, at, 24);
    assert_eq!(f.inspect().unwrap_err(), Error::Dynamic);
    // Unknown programs stay unresolved even when they have no required bytes.
    let mut f = Fixture::new(4, 1);
    put16(&mut f.bytes, 56, 4);
    put32(&mut f.bytes, ph(3), 0x6474e552);
    assert_eq!(f.inspect().unwrap().unresolved_programs(), 1);
}

#[test]
fn empty_loads_do_not_hide_owners_and_overlapping_loads_reject() {
    let mut f = Fixture::new(4, 1);
    put16(&mut f.bytes, 56, 4);
    put32(&mut f.bytes, ph(3), 1);
    put64(&mut f.bytes, ph(3) + 16, VA + 16);
    assert_eq!(f.inspect().unwrap().symbols().len(), 4);
    put64(&mut f.bytes, ph(3) + 40, 1);
    assert_eq!(f.inspect().unwrap_err(), Error::Program);
    let mut f = Fixture::new(4, 1);
    put16(&mut f.bytes, 56, 4);
    put32(&mut f.bytes, ph(3), 2);
    assert_eq!(f.inspect().unwrap_err(), Error::Program);
}

#[test]
fn symbol_values_tls_and_bss_destinations_have_distinct_rules() {
    let mut f = Fixture::new(4, 1);
    put16(&mut f.bytes, SYM + 2 * 24 + 6, 0xfff1);
    put64(&mut f.bytes, SYM + 2 * 24 + 8, u64::MAX);
    assert_eq!(f.inspect().unwrap().symbols()[2].value, u64::MAX);
    for section in [0xff00, 0xfff1, 0xfff2, 0xffff] {
        let mut f = Fixture::new(4, 1);
        put16(&mut f.bytes, SYM + 3 * 24 + 6, section);
        assert_eq!(f.inspect().unwrap_err(), Error::UnsupportedSymbol);
    }
    let mut f = Fixture::new(4, 1);
    let end = va(f.bytes.len());
    let rela = f.rela;
    put64(&mut f.bytes, rela, end);
    assert_eq!(f.inspect().unwrap().relocations()[0].target, end); // A later write may target BSS.
    f.set(7, end);
    assert_eq!(f.inspect().unwrap_err(), Error::Address); // Metadata may not.
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, ph(2) + 48, 3);
    assert_eq!(f.inspect().unwrap_err(), Error::Tls);
    let mut f = Fixture::new(4, 1);
    put64(&mut f.bytes, SYM + 3 * 24 + 8, u64::MAX);
    assert_eq!(f.inspect().unwrap_err(), Error::Overflow);
}

#[test]
fn name_limits_and_empty_tables_do_not_imply_address_availability() {
    for n in [4096, 4097] {
        let mut f = Fixture::new(4, 1);
        let start = f.bytes.len();
        f.bytes.extend_from_slice(&[0]);
        f.bytes.resize(start + n + 1, b'x');
        f.bytes.push(0);
        let size = (f.bytes.len() - FILE) as u64;
        put64(&mut f.bytes, ph(0) + 32, size);
        put64(&mut f.bytes, ph(0) + 40, size);
        f.set(5, va(start));
        f.set(10, (n + 2) as u64);
        // Use the entire string for one symbol; suffix string offsets are legal.
        if n == 4096 {
            assert_eq!(f.inspect().unwrap().symbol_name(1).unwrap().len(), 4096);
        } else {
            assert_eq!(f.inspect().unwrap_err(), Error::Limit);
        }
    }
    let mut f = Fixture::new(4, 1);
    f.set(7, u64::MAX);
    f.set(8, 0);
    f.set(0x6ffffff9, 0);
    assert_eq!(f.inspect().unwrap().relocations().len(), 1);
}

#[test]
fn tls_template_cannot_use_an_unproven_memory_tail() {
    let mut f = Fixture::new(4, 1);
    // A logical memory tail cannot stand in for initialized template bytes.
    put64(
        &mut f.bytes,
        ph(2) + 32,
        (nw_loader::container::dynamic::MAX_READ_BYTES + 1) as u64,
    );
    put64(
        &mut f.bytes,
        ph(2) + 40,
        (nw_loader::container::dynamic::MAX_READ_BYTES + 1) as u64,
    );
    assert_eq!(f.inspect().unwrap_err(), Error::Address);
}

#[test]
fn cumulative_budget_charges_prior_reads_before_template_allocation() {
    let mut f = Fixture::new(4, 1);
    let size = nw_loader::container::dynamic::MAX_READ_BYTES;
    f.bytes.resize(FILE + size, 0);
    for (p, offset) in [(0, 32), (0, 40), (2, 32), (2, 40)] {
        put64(&mut f.bytes, ph(p) + offset, size as u64);
    }
    // The entire TLS range has proven initialized source. Its size alone fits,
    // but earlier dynamic/string reads must also count toward the same budget.
    assert_eq!(f.inspect().unwrap_err(), Error::Limit);
}
