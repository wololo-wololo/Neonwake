//! Self-authored linking fixtures; guest instructions are never executed.
mod common;

use common::*;
use nw_loader::{Error, Image, MAX_MODULES, load_program};
use nw_loader::{Import, load_program_with_imports};
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};

const FILE: usize = 0x2000;
const DYNAMIC: usize = FILE + 0x100;
const HASH: usize = FILE + 0x200;
const STRINGS: usize = FILE + 0x240;
const SYMBOLS: usize = FILE + 0x280;
const RELA: usize = FILE + 0x300;
const TARGET: u64 = DATA + 0x20001; // deliberately unaligned, in zero-fill storage
const BIAS: u64 = 0x100000;
const BUDGET: usize = 64 << 20;

fn va(file: usize) -> u64 {
    DATA + (file - FILE) as u64
}
fn tag(bytes: &mut [u8], index: usize, key: u64, value: u64) {
    put64(bytes, DYNAMIC + index * 16, key);
    put64(bytes, DYNAMIC + index * 16 + 8, value);
}
fn module(definition: Option<u64>, relocations: &[(u32, u32, i64)]) -> Vec<u8> {
    let mut bytes = fixture(2);
    bytes.resize(RELA + 24 * relocations.len(), 0);
    put16(&mut bytes, 16, 3);
    put16(&mut bytes, 56, 3);
    let initialized = bytes.len() - FILE;
    put64(&mut bytes, ph(1) + 32, initialized as u64);
    put64(
        &mut bytes,
        ph(1) + 40,
        0x20010 + 8 * relocations.len() as u64,
    );
    put32(&mut bytes, ph(2), 2);
    put32(&mut bytes, ph(2) + 4, 6);
    put64(&mut bytes, ph(2) + 8, DYNAMIC as u64);
    put64(&mut bytes, ph(2) + 16, va(DYNAMIC));
    put64(&mut bytes, ph(2) + 32, 9 * 16);
    put64(&mut bytes, ph(2) + 40, 9 * 16);
    for (i, (key, value)) in [
        (4, va(HASH)),
        (5, va(STRINGS)),
        (6, va(SYMBOLS)),
        (10, 8),
        (11, 24),
        (7, va(RELA)),
        (8, (relocations.len() * 24) as u64),
        (9, 24),
        (0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        tag(&mut bytes, i, key, value);
    }
    put32(&mut bytes, HASH, 1);
    put32(&mut bytes, HASH + 4, 2);
    bytes[STRINGS..STRINGS + 8].copy_from_slice(b"\0shared\0");
    put32(&mut bytes, SYMBOLS + 24, 1);
    bytes[SYMBOLS + 28] = 0x11;
    if let Some(address) = definition {
        put16(&mut bytes, SYMBOLS + 30, 1);
        put64(&mut bytes, SYMBOLS + 32, address);
        put64(&mut bytes, SYMBOLS + 40, 8);
    }
    for (i, &(kind, symbol, addend)) in relocations.iter().enumerate() {
        put64(
            &mut bytes,
            RELA + i * 24,
            if kind == 0 { 0 } else { TARGET + i as u64 * 8 },
        );
        put64(
            &mut bytes,
            RELA + i * 24 + 8,
            (u64::from(symbol) << 32) | u64::from(kind),
        );
        put64(&mut bytes, RELA + i * 24 + 16, addend as u64);
    }
    bytes
}
fn read(memory: &Memory, address: u64) -> u64 {
    let mut value = [0; 8];
    memory.read_exact(GuestVa(address), &mut value).unwrap();
    u64::from_le_bytes(value)
}
fn parse_error(bytes: &[u8], error: Error) {
    assert_eq!(Image::parse_relocatable(bytes, BIAS).unwrap_err(), error);
}
fn load_error(bytes: &[u8], error: Error) {
    assert!(
        matches!(Image::parse_relocatable(bytes, BIAS).unwrap().load(Backend::Model, BUDGET), Err(e) if e == error)
    );
}

#[test]
fn exact_relocations_including_signed_addends_nop_and_unaligned_bss() {
    let bytes = module(
        Some(DATA),
        &[(8, 0, -16), (1, 1, -8), (6, 1, i64::MIN), (0, 0, 0)],
    );
    for backend in [Backend::Model, Backend::Host] {
        let loaded = Image::parse_relocatable(&bytes, BIAS)
            .unwrap()
            .load(backend, BUDGET)
            .unwrap();
        assert_eq!(loaded.entry(), GuestVa(TEXT + BIAS));
        for (i, value) in [BIAS - 16, DATA + BIAS - 8, DATA + BIAS, 0]
            .into_iter()
            .enumerate()
        {
            assert_eq!(read(loaded.memory(), TARGET + BIAS + i as u64 * 8), value);
        }
        assert!(
            loaded
                .memory()
                .write_exact(GuestVa(TEXT + BIAS), &[0])
                .is_err()
        );
    }
}

#[test]
fn imports_bind_across_modules_in_one_memory_and_aliases_observe_patches() {
    let producer = module(Some(DATA), &[]);
    let consumer = module(None, &[(1, 1, 3), (6, 1, -999)]);
    for backend in [Backend::Model, Backend::Host] {
        let program = load_program(
            vec![
                Image::parse_relocatable(&consumer, BIAS * 2).unwrap(),
                Image::parse_relocatable(&producer, BIAS).unwrap(),
            ],
            backend,
            BUDGET,
        )
        .unwrap();
        assert_eq!(program.modules().len(), 2);
        assert_eq!(program.modules()[0].entry(), GuestVa(TEXT + BIAS * 2));
        let memory = program.memory();
        assert_eq!(read(memory, TARGET + BIAS * 2), DATA + BIAS + 3);
        assert_eq!(read(memory, TARGET + BIAS * 2 + 8), DATA + BIAS);
        let segment = &program.modules()[0].segments()[1];
        let alias = memory
            .map(
                ByteRange::new(GuestVa(0x900000), 16).unwrap(),
                segment.backing(),
                TARGET - DATA,
                Protection::ReadWrite,
            )
            .unwrap();
        assert_eq!(read(memory, 0x900000), DATA + BIAS + 3);
        let version = memory.lease_read(alias).unwrap().backing_version().unwrap();
        assert_eq!(version, (segment.backing(), 3)); // initialization plus two patches
        memory
            .write_exact(GuestVa(0x900000), &42u64.to_le_bytes())
            .unwrap();
        assert_eq!(read(memory, TARGET + BIAS * 2), 42);
        assert_eq!(memory.stats().unwrap().backings, 4);
    }
}

#[test]
fn imports_fail_for_missing_duplicate_and_wrong_kind_even_without_relocations() {
    let undefined = module(None, &[]);
    load_error(&undefined, Error::MissingSymbol);
    let definition = module(Some(DATA), &[]);
    let pair = || {
        vec![
            Image::parse_relocatable(&definition, BIAS).unwrap(),
            Image::parse_relocatable(&definition, BIAS * 2).unwrap(),
        ]
    };
    assert!(matches!(
        load_program(pair(), Backend::Model, BUDGET),
        Err(Error::AmbiguousSymbol)
    ));
    let mut function_import = undefined.clone();
    function_import[SYMBOLS + 28] = 0x12;
    assert!(matches!(
        load_program(
            vec![
                Image::parse_relocatable(&function_import, BIAS).unwrap(),
                Image::parse_relocatable(&definition, BIAS * 2).unwrap()
            ],
            Backend::Model,
            BUDGET
        ),
        Err(Error::SymbolTypeMismatch)
    ));
}

#[test]
fn executable_symbols_require_initialized_code_and_link_to_guest_addresses() {
    let mut bytes = module(Some(TEXT), &[(1, 1, 0)]);
    bytes[SYMBOLS + 28] = 0x12;
    put64(&mut bytes, SYMBOLS + 40, 6);
    let loaded = Image::parse_relocatable(&bytes, BIAS)
        .unwrap()
        .load(Backend::Model, BUDGET)
        .unwrap();
    assert_eq!(read(loaded.memory(), TARGET + BIAS), TEXT + BIAS);
    put64(&mut bytes, SYMBOLS + 40, 7);
    parse_error(&bytes, Error::InvalidSymbol);
}

#[test]
fn rebasing_is_explicit_checked_and_preserves_alignment() {
    let bytes = module(Some(DATA), &[]);
    assert_eq!(Image::parse(&bytes).unwrap_err(), Error::UnsupportedType);
    assert_eq!(
        Image::parse_relocatable(&fixture(2), BIAS).unwrap_err(),
        Error::UnsupportedType
    );
    assert_eq!(
        Image::parse_relocatable(&bytes, 1).unwrap_err(),
        Error::InvalidAlignment
    );
    assert_eq!(
        Image::parse_relocatable(&bytes, u64::MAX - 4095).unwrap_err(),
        Error::Overflow
    );
    let mut aligned = bytes.clone();
    put64(&mut aligned, ph(0) + 48, 65536);
    assert_eq!(
        Image::parse_relocatable(&aligned, 4096).unwrap_err(),
        Error::InvalidAlignment
    );
    assert!(Image::parse_relocatable(&bytes, 1 << 47).is_err());
}

#[test]
fn dynamic_descriptor_must_agree_with_file_view_and_be_unique() {
    let bytes = module(Some(DATA), &[]);
    for (offset, value, error) in [
        (ph(2) + 8, (DYNAMIC + 16) as u64, Error::InvalidDynamic),
        (ph(2) + 16, DATA + 0x10000, Error::InvalidDynamic),
        (ph(2) + 32, 15, Error::InvalidDynamic),
        (ph(2) + 40, 1, Error::InvalidDynamic),
        (ph(2) + 32, 65 * 16, Error::LimitExceeded),
    ] {
        let mut bad = bytes.clone();
        put64(&mut bad, offset, value);
        parse_error(&bad, error);
    }
    let mut duplicate = bytes.clone();
    put16(&mut duplicate, 56, 4);
    duplicate.copy_within(ph(2)..ph(2) + 56, ph(3));
    parse_error(&duplicate, Error::InvalidDynamic);
}

#[test]
fn dynamic_tags_require_known_complete_unique_terminated_groups() {
    let bytes = module(Some(DATA), &[(8, 0, 0)]);
    for (index, key, value, error) in [
        (8, 1, 0, Error::UnsupportedDynamic),
        (0, 5, va(STRINGS), Error::InvalidDynamic),
        (4, 11, 16, Error::InvalidDynamic),
        (7, 9, 16, Error::InvalidDynamic),
        (6, 8, 23, Error::InvalidDynamic),
        (8, 0, 1, Error::InvalidDynamic),
        (0, 0, 0, Error::InvalidDynamic),
    ] {
        let mut bad = bytes.clone();
        tag(&mut bad, index, key, value);
        parse_error(&bad, error);
    }
    let mut missing = bytes.clone();
    tag(&mut missing, 7, 0, 0);
    parse_error(&missing, Error::InvalidDynamic);
    let mut no_end = bytes.clone();
    put64(&mut no_end, ph(2) + 32, 8 * 16);
    put64(&mut no_end, ph(2) + 40, 8 * 16);
    parse_error(&no_end, Error::InvalidDynamic);
}

#[test]
fn relocation_destinations_types_indices_and_overlaps_are_checked() {
    let bytes = module(Some(DATA), &[(8, 0, 0), (1, 1, 0)]);
    for (offset, value, error) in [
        (RELA, TEXT, Error::InvalidRelocation),
        (RELA, TARGET - 1 + 31, Error::InvalidSegment),
        (RELA + 8, 7, Error::UnsupportedRelocation),
        (RELA + 8, (1 << 32) | 8, Error::InvalidRelocation),
        (RELA + 8, 1, Error::InvalidRelocation),
        (RELA + 8, (2 << 32) | 1, Error::InvalidRelocation),
        (RELA + 24, TARGET + 7, Error::InvalidRelocation),
    ] {
        let mut bad = bytes.clone();
        put64(&mut bad, offset, value);
        parse_error(&bad, error);
    }
    let nop = module(Some(DATA), &[(0, 1, 0)]);
    parse_error(&nop, Error::InvalidRelocation);
}

#[test]
fn relocation_arithmetic_rejects_underflow_instead_of_wrapping() {
    for kind in [1, 8] {
        load_error(
            &module(Some(DATA), &[(kind, u32::from(kind == 1), i64::MIN)]),
            Error::Overflow,
        );
    }
}

#[test]
fn symbols_reject_unsupported_binding_visibility_names_and_extents() {
    let bytes = module(Some(DATA), &[]);
    for (offset, value) in [
        (SYMBOLS, 1),
        (SYMBOLS + 28, 0x21),
        (SYMBOLS + 28, 0x16),
        (SYMBOLS + 29, 1),
        (SYMBOLS + 24, 0),
        (SYMBOLS + 24, 255),
        (STRINGS + 7, 1),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        parse_error(&bad, Error::InvalidSymbol);
    }
    for (offset, value) in [(SYMBOLS + 32, DATA - 1), (SYMBOLS + 40, 0x40000)] {
        let mut bad = bytes.clone();
        put64(&mut bad, offset, value);
        assert!(Image::parse_relocatable(&bad, BIAS).is_err());
    }
    let mut special = bytes.clone();
    put16(&mut special, SYMBOLS + 30, 0xfff1);
    parse_error(&special, Error::InvalidSymbol);
    let mut undefined = module(None, &[]);
    put64(&mut undefined, SYMBOLS + 32, 1);
    parse_error(&undefined, Error::InvalidSymbol);
}

#[test]
fn table_counts_and_ranges_are_bounded_before_traversal() {
    let bytes = module(Some(DATA), &[]);
    for (index, key, value) in [(3, 10, 65537), (6, 8, 4097 * 24)] {
        let mut bad = bytes.clone();
        tag(&mut bad, index, key, value);
        parse_error(&bad, Error::LimitExceeded);
    }
    for offset in [HASH, HASH + 4] {
        let mut bad = bytes.clone();
        put32(&mut bad, offset, 4097);
        parse_error(&bad, Error::LimitExceeded);
    }
    let mut invalid_hash = bytes.clone();
    put32(&mut invalid_hash, HASH + 8, 2);
    parse_error(&invalid_hash, Error::InvalidSymbol);
    for (index, key) in [(0, 4), (1, 5), (2, 6)] {
        let mut bad = bytes.clone();
        tag(&mut bad, index, key, DATA + 0x10000);
        parse_error(&bad, Error::InvalidDynamic);
    }
}

#[test]
fn process_limits_overlap_and_late_failure_do_not_mutate_existing_memory() {
    let static_bytes = fixture(2);
    let existing = Image::parse(&static_bytes)
        .unwrap()
        .load(Backend::Model, 128)
        .unwrap();
    let before = existing.memory().stats().unwrap();
    let bytes = module(Some(DATA), &[]);
    assert!(matches!(
        load_program(vec![], Backend::Model, BUDGET),
        Err(Error::LimitExceeded)
    ));
    let images = (0..=MAX_MODULES)
        .map(|_| Image::parse_relocatable(&bytes, BIAS).unwrap())
        .collect();
    assert!(matches!(
        load_program(images, Backend::Model, BUDGET),
        Err(Error::LimitExceeded)
    ));
    assert!(matches!(
        load_program(
            vec![
                Image::parse_relocatable(&bytes, BIAS).unwrap(),
                Image::parse_relocatable(&bytes, BIAS).unwrap()
            ],
            Backend::Model,
            BUDGET
        ),
        Err(Error::OverlappingModules)
    ));
    let image = Image::parse_relocatable(&bytes, BIAS).unwrap();
    let too_small = image.memory_bytes() - 1;
    assert!(matches!(
        image.load(Backend::Model, too_small),
        Err(Error::LimitExceeded)
    ));
    load_error(&module(None, &[(1, 1, 0)]), Error::MissingSymbol);
    assert_eq!(existing.memory().stats().unwrap(), before);
    assert_eq!(read(existing.memory(), DATA), 0x0807060504030201);
}

#[test]
fn modules_may_touch_but_not_share_a_single_byte() {
    let mut second = fixture(1);
    put16(&mut second, 16, 3);
    for (extra, overlaps) in [(0, false), (1, true)] {
        // The first module's only segment ends `extra` bytes past the second's start.
        let mut first = fixture(1);
        put64(&mut first, ph(0) + 40, 4096 + extra);
        let result = load_program(
            vec![
                Image::parse(&first).unwrap(),
                Image::parse_relocatable(&second, 4096).unwrap(),
            ],
            Backend::Model,
            BUDGET,
        );
        if overlaps {
            assert!(matches!(result, Err(Error::OverlappingModules)));
        } else {
            assert_eq!(result.unwrap().modules()[1].entry(), GuestVa(TEXT + 4096));
        }
    }
}

#[test]
fn increasing_relocation_counts_have_exact_words_versions_and_storage() {
    for count in [16, 256, 4096] {
        let relocs: Vec<_> = (0..count).map(|i| (8, 0, i as i64 - 100)).collect();
        let bytes = module(Some(DATA), &relocs);
        for backend in [Backend::Model, Backend::Host] {
            let image = Image::parse_relocatable(&bytes, BIAS).unwrap();
            let size = image.memory_bytes();
            let loaded = image.load(backend, BUDGET).unwrap();
            for i in 0..count {
                assert_eq!(
                    read(loaded.memory(), TARGET + BIAS + i as u64 * 8),
                    BIAS + i as u64 - 100
                );
            }
            let stats = loaded.memory().stats().unwrap();
            assert_eq!(
                (stats.backings, stats.mappings, stats.logical_bytes),
                (2, 2, size)
            );
            assert_eq!(size, 64 + 0x20010 + count * 8);
            assert_eq!(
                loaded
                    .memory()
                    .lease_read(loaded.segments()[1].mapping())
                    .unwrap()
                    .backing_version()
                    .unwrap()
                    .1,
                count as u64 + 1
            );
        }
    }
}

#[test]
fn aggregate_relocation_limit_counts_nops_too() {
    let bytes = module(Some(DATA), &vec![(0, 0, 0); 4096]);
    let second = module(None, &[(0, 0, 0)]);
    assert!(matches!(
        load_program(
            vec![
                Image::parse_relocatable(&bytes, BIAS).unwrap(),
                Image::parse_relocatable(&second, BIAS * 2).unwrap()
            ],
            Backend::Model,
            BUDGET
        ),
        Err(Error::LimitExceeded)
    ));
}

#[test]
fn dynamic_mutations_are_deterministic_and_do_not_leak_names() {
    let original = module(Some(DATA), &[(8, 0, 0), (1, 1, 4)]);
    let mut state = 0x12345678u64;
    for _ in 0..10000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let mut bytes = original.clone();
        let offset = DYNAMIC + state as usize % (bytes.len() - DYNAMIC);
        bytes[offset] ^= (state >> 32) as u8 | 1;
        let result = || {
            Image::parse_relocatable(&bytes, BIAS)
                .map(|image| (image.memory_bytes(), image.entry()))
        };
        assert_eq!(result(), result());
        if let Ok(image) = Image::parse_relocatable(&bytes, BIAS) {
            assert!(!format!("{image:?}").contains("shared"));
            let _ = image.load(Backend::Model, BUDGET);
        }
    }
}

#[test]
fn every_truncated_dynamic_fixture_is_rejected() {
    let bytes = module(Some(DATA), &[(1, 1, 0)]);
    for end in 0..bytes.len() {
        assert!(
            Image::parse_relocatable(&bytes[..end], BIAS).is_err(),
            "prefix {end}"
        );
    }
}

#[test]
fn bounded_names_accept_exact_limit_and_reject_long_or_unterminated_names() {
    let mut bytes = module(Some(DATA), &[]);
    // Use the unused gap before the dynamic records for a longer string table.
    let start = FILE + 16;
    bytes[start + 1..start + 130].fill(b'x');
    bytes[start + 129] = 0;
    tag(&mut bytes, 1, 5, va(start));
    tag(&mut bytes, 3, 10, 130);
    assert!(Image::parse_relocatable(&bytes, BIAS).is_ok());
    bytes[start + 129] = b'x';
    bytes[start + 130] = 0;
    tag(&mut bytes, 3, 10, 131);
    parse_error(&bytes, Error::InvalidSymbol);
    bytes[start + 130] = b'x';
    parse_error(&bytes, Error::InvalidSymbol);
}

#[test]
fn increasing_module_counts_share_exact_backings_and_resolve_last_export() {
    for count in [2, 8, 64] {
        let definition = module(Some(DATA), &[]);
        let consumer = module(None, &[(6, 1, 0)]);
        let mut images: Vec<_> = (1..count)
            .map(|i| Image::parse_relocatable(&consumer, i as u64 * BIAS).unwrap())
            .collect();
        images.push(Image::parse_relocatable(&definition, count as u64 * BIAS).unwrap());
        let bytes: usize = images.iter().map(Image::memory_bytes).sum();
        let program = load_program(images, Backend::Model, BUDGET).unwrap();
        let stats = program.memory().stats().unwrap();
        assert_eq!(
            (stats.backings, stats.mappings, stats.logical_bytes),
            (count * 2, count * 2, bytes)
        );
        for i in 1..count {
            assert_eq!(
                read(program.memory(), TARGET + i as u64 * BIAS),
                DATA + count as u64 * BIAS
            );
        }
    }
}

#[test]
fn static_and_relocatable_modules_can_coexist_without_rebasing_static_entry() {
    let fixed = fixture(2);
    let dynamic = module(Some(DATA), &[(8, 0, 0)]);
    let program = load_program(
        vec![
            Image::parse(&fixed).unwrap(),
            Image::parse_relocatable(&dynamic, BIAS).unwrap(),
        ],
        Backend::Host,
        BUDGET,
    )
    .unwrap();
    assert_eq!(program.modules()[0].entry(), GuestVa(TEXT));
    assert_eq!(program.modules()[1].entry(), GuestVa(TEXT + BIAS));
    assert_eq!(read(program.memory(), TARGET + BIAS), BIAS);
}

/// A separate layout exercises large hash/symbol/string tables without relying
/// on the small fixture's convenient fixed offsets. Count includes STN_UNDEF.
fn many_symbols(count: usize) -> Vec<u8> {
    let mut bytes = module(Some(DATA), &[]);
    let hash = FILE + 0x1000;
    let strings = hash + (3 + count) * 4;
    let symbols = strings + 1 + (count - 1) * 6;
    bytes.resize(symbols + count * 24, 0);
    put32(&mut bytes, hash, 1);
    put32(&mut bytes, hash + 4, count as u32);
    for i in 1..count {
        let name = format!("s{:04}", i - 1);
        let name_offset = 1 + (i - 1) * 6;
        bytes[strings + name_offset..strings + name_offset + 5].copy_from_slice(name.as_bytes());
        put32(&mut bytes, symbols + i * 24, name_offset as u32);
        bytes[symbols + i * 24 + 4] = 0x11;
        put16(&mut bytes, symbols + i * 24 + 6, 1);
        put64(&mut bytes, symbols + i * 24 + 8, DATA);
        put64(&mut bytes, symbols + i * 24 + 16, 8);
    }
    tag(&mut bytes, 0, 4, va(hash));
    tag(&mut bytes, 1, 5, va(strings));
    tag(&mut bytes, 2, 6, va(symbols));
    tag(&mut bytes, 3, 10, (symbols - strings) as u64);
    let size = (bytes.len() - FILE) as u64;
    put64(&mut bytes, ph(1) + 32, size);
    put64(&mut bytes, ph(1) + 40, size + 64);
    bytes
}

#[test]
fn increasing_symbol_counts_resolve_distinct_names_with_bounded_storage() {
    for count in [16, 256, 4096] {
        let bytes = many_symbols(count);
        // Resolve the final export, forcing the entire index to be constructed.
        let mut consumer = module(None, &[(6, 1, 0)]);
        let name = format!("s{:04}", count - 2);
        consumer[STRINGS + 1..STRINGS + 6].copy_from_slice(name.as_bytes());
        consumer[STRINGS + 6] = 0;
        if count == 4096 {
            // The aggregate symbol cap includes each module's null symbol.
            assert!(matches!(
                load_program(
                    vec![
                        Image::parse_relocatable(&bytes, BIAS).unwrap(),
                        Image::parse_relocatable(&consumer, BIAS * 2).unwrap()
                    ],
                    Backend::Model,
                    BUDGET
                ),
                Err(Error::LimitExceeded)
            ));
        } else {
            let program = load_program(
                vec![
                    Image::parse_relocatable(&bytes, BIAS).unwrap(),
                    Image::parse_relocatable(&consumer, BIAS * 2).unwrap(),
                ],
                Backend::Model,
                BUDGET,
            )
            .unwrap();
            assert_eq!(read(program.memory(), TARGET + BIAS * 2), DATA + BIAS);
        }
        let image = Image::parse_relocatable(&bytes, BIAS).unwrap();
        let expected = 64 + bytes.len() - FILE + 64;
        let loaded = image.load(Backend::Model, BUDGET).unwrap();
        let stats = loaded.memory().stats().unwrap();
        assert_eq!(
            (stats.logical_bytes, stats.backings, stats.mappings),
            (expected, 2, 2)
        );
    }
}

#[test]
fn explicit_function_imports_resolve_tokens_and_reject_bad_registrations() {
    let mut bytes = module(None, &[(6, 1, 0)]);
    bytes[SYMBOLS + 28] = 0x12;
    let imports = [Import {
        name: b"shared",
        address: GuestVa(0x70000000),
    }];
    let loaded = load_program_with_imports(
        vec![Image::parse_relocatable(&bytes, BIAS).unwrap()],
        &imports,
        Backend::Host,
        BUDGET,
    )
    .unwrap();
    assert_eq!(read(loaded.memory(), TARGET + BIAS), 0x70000000);
    // The supplied process budget remains available for runtime/TLS allocations.
    let id = loaded.memory().allocate(64).unwrap();
    loaded.memory().free(id).unwrap();
    for (name, address, error) in [
        (&b""[..], 0x70000000, Error::InvalidSymbol),
        (&b"shared\0"[..], 0x70000000, Error::InvalidSymbol),
        (&b"shared"[..], 0, Error::InvalidSymbol),
        (&b"shared"[..], TEXT + BIAS, Error::OverlappingModules),
    ] {
        assert!(
            matches!(load_program_with_imports(vec![Image::parse_relocatable(&bytes,BIAS).unwrap()],
            &[Import{name,address:GuestVa(address)}],Backend::Model,BUDGET),Err(e) if e==error)
        );
    }
    for second in [b"shared".as_slice(), b"another".as_slice()] {
        assert!(matches!(
            load_program_with_imports(
                vec![Image::parse_relocatable(&bytes, BIAS).unwrap()],
                &[
                    Import {
                        name: b"shared",
                        address: GuestVa(0x70000000)
                    },
                    Import {
                        name: second,
                        address: GuestVa(0x70000000)
                    }
                ],
                Backend::Model,
                BUDGET
            ),
            Err(Error::AmbiguousSymbol)
        ));
    }
    bytes[SYMBOLS + 28] = 0x11;
    assert!(matches!(
        load_program_with_imports(
            vec![Image::parse_relocatable(&bytes, BIAS).unwrap()],
            &imports,
            Backend::Model,
            BUDGET
        ),
        Err(Error::SymbolTypeMismatch)
    ));
}
