//! Contract, adversarial and canonical-memory integration tests; no execution.
mod common;

use common::*;
use nw_loader::{Error, Image, MAX_FILE_BYTES, MAX_MEMORY_BYTES, MAX_PROGRAM_HEADERS};
use nw_memory::{Backend, ByteRange, Error as MemoryError, GuestVa, MemoryStats, Protection};

fn rejected(bytes: &[u8], expected: Error) {
    assert_eq!(Image::parse(bytes).unwrap_err(), expected);
}
fn range(address: u64, size: u64) -> ByteRange {
    ByteRange::new(GuestVa(address), size).unwrap()
}

#[test]
fn authored_image_loads_exact_bytes_zero_tail_and_permissions_on_both_backends() {
    let bytes = fixture(2);
    for backend in [Backend::Model, Backend::Host] {
        let image = Image::parse(&bytes).unwrap();
        assert_eq!(image.entry(), GuestVa(TEXT));
        assert_eq!(image.memory_bytes(), 128);
        assert_eq!(image.segments().len(), 2);
        assert!(image.segments()[0].executable());
        assert!(!image.segments()[0].writable());
        assert_eq!(image.segments()[0].initialized_bytes(), 6);
        assert!(image.segments()[1].writable());
        assert!(!image.segments()[1].executable());
        let loaded = image.load(backend, 128).unwrap();
        assert_eq!(loaded.entry(), GuestVa(TEXT));
        assert_eq!(loaded.segments()[1].segment().range(), range(DATA, 64));
        let memory = loaded.memory();
        let mut text = [99; 64];
        memory.read_exact(GuestVa(TEXT), &mut text).unwrap();
        assert_eq!(text[..6], CODE);
        assert_eq!(text[6..], [0; 58]);
        let mut data = [99; 64];
        memory.read_exact(GuestVa(DATA), &mut data).unwrap();
        assert_eq!(data[..8], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(data[8..], [0; 56]);
        assert_eq!(
            memory.write_exact(GuestVa(TEXT), &[7]),
            Err(MemoryError::Permission)
        );
        memory.write_exact(GuestVa(DATA + 8), &[9]).unwrap();
        assert_eq!(
            memory.read_exact(GuestVa(TEXT + 64), &mut [0]),
            Err(MemoryError::OutOfBounds)
        );
        let stats = memory.stats().unwrap();
        assert_eq!(
            (stats.logical_bytes, stats.backings, stats.mappings),
            (128, 2, 2)
        );
        memory.shutdown().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn loaded_data_aliases_and_publication_share_one_backing_and_version() {
    let bytes = fixture(2);
    for backend in [Backend::Model, Backend::Host] {
        let loaded = Image::parse(&bytes).unwrap().load(backend, 128).unwrap();
        let memory = loaded.memory();
        let data = &loaded.segments()[1];
        let alias = memory
            .map(range(0x90000, 32), data.backing(), 4, Protection::ReadWrite)
            .unwrap();
        let version = |mapping| {
            memory
                .lease_read(mapping)
                .unwrap()
                .backing_version()
                .unwrap()
        };
        assert_eq!(version(data.mapping()), (data.backing(), 1));
        assert_eq!(version(alias), version(data.mapping()));
        memory.write_exact(GuestVa(0x90000), &[11, 12]).unwrap();
        let mut actual = [0; 8];
        memory.read_exact(GuestVa(DATA), &mut actual).unwrap();
        assert_eq!(actual, [1, 2, 3, 4, 11, 12, 7, 8]);
        assert_eq!(version(data.mapping()), (data.backing(), 2));
        assert!(matches!(
            memory.begin_publication(alias, range(0x90002, 2), 1),
            Err(MemoryError::Conflict)
        ));
        // CPU-side stand-in only: no Vulkan completion is asserted here.
        let mut completion = memory
            .begin_publication(alias, range(0x90002, 2), 2)
            .unwrap()
            .submit()
            .unwrap();
        assert!(matches!(
            memory.try_lease(data.mapping()),
            Err(MemoryError::Busy)
        ));
        assert_eq!(memory.unmap(data.mapping()), Err(MemoryError::Busy));
        assert_eq!(
            memory.protect(alias, Protection::Read),
            Err(MemoryError::Busy)
        );
        completion.publish(&[21, 22]).unwrap();
        memory.read_exact(GuestVa(DATA), &mut actual).unwrap();
        assert_eq!(actual, [1, 2, 3, 4, 11, 12, 21, 22]);
        assert_eq!(version(alias), (data.backing(), 3));
        assert_eq!(version(data.mapping()), version(alias));
        memory.shutdown().unwrap();
    }
}

#[test]
fn every_truncation_of_required_bytes_is_rejected() {
    let bytes = fixture(2);
    for end in 0..bytes.len() {
        assert!(Image::parse(&bytes[..end]).is_err(), "prefix {end}");
    }
    Image::parse(&bytes).unwrap();
}

#[test]
fn header_profile_is_explicit() {
    let cases: &[(usize, &[u8], Error)] = &[
        (0, b"NOPE", Error::NotElf),
        (4, &[1], Error::UnsupportedEncoding),
        (5, &[2], Error::UnsupportedEncoding),
        (6, &[2], Error::UnsupportedEncoding),
        (7, &[9], Error::UnsupportedAbi),
        (8, &[1], Error::UnsupportedAbi),
        (16, &[3, 0], Error::UnsupportedType),
        (16, &[0, 0xfe], Error::UnsupportedType),
        (18, &[3, 0], Error::UnsupportedMachine),
        (20, &[0, 0, 0, 0], Error::InvalidHeader),
        (48, &[1, 0, 0, 0], Error::InvalidHeader),
        (52, &[63, 0], Error::InvalidHeader),
        (54, &[55, 0], Error::InvalidHeader),
        (56, &[0, 0], Error::InvalidHeader),
        (40, &[1], Error::UnsupportedSections),
        (58, &[64, 0], Error::UnsupportedSections),
        (60, &[1, 0], Error::UnsupportedSections),
        (62, &[1, 0], Error::UnsupportedSections),
    ];
    for &(offset, value, error) in cases {
        let mut bytes = fixture(2);
        bytes[offset..offset + value.len()].copy_from_slice(value);
        rejected(&bytes, error);
    }
}

#[test]
fn program_table_bounds_and_count_are_checked_before_traversal() {
    for count in [129, u16::MAX] {
        let mut bytes = fixture(2);
        put16(&mut bytes, 56, count);
        rejected(&bytes, Error::LimitExceeded);
    }
    for (offset, error) in [
        (0, Error::InvalidHeader),
        (63, Error::InvalidHeader),
        (u64::MAX, Error::Overflow),
        (8192, Error::Truncated),
    ] {
        let mut bytes = fixture(2);
        put64(&mut bytes, 32, offset);
        rejected(&bytes, error);
    }
}

#[test]
fn unsupported_programs_never_silently_disappear() {
    for kind in [2, 3, 4, 5, 6, 7, 0x60000000, 0x6474e551, u32::MAX] {
        let mut bytes = fixture(2);
        put32(&mut bytes, ph(1), kind);
        rejected(&bytes, Error::UnsupportedProgram);
    }
    let mut bytes = fixture(2);
    bytes[ph(1)..ph(1) + 56].fill(0xff);
    put32(&mut bytes, ph(1), 0);
    let image = Image::parse(&bytes).unwrap();
    assert_eq!(image.segments().len(), 1); // Undefined PT_NULL fields ignored.
}

#[test]
fn segment_file_and_virtual_ranges_do_not_wrap_or_truncate() {
    let cases = [
        (ph(1) + 32, 65, Error::InvalidSegment),
        (ph(1) + 8, u64::MAX, Error::Overflow),
        (ph(1) + 8, 0x3000, Error::Truncated),
        (ph(1) + 16, 0, Error::InvalidSegment),
        (ph(1) + 16, 1 << 47, Error::InvalidSegment),
        (ph(1) + 16, 0xfffffffffffff000, Error::InvalidSegment),
        (ph(1) + 40, u64::MAX, Error::Overflow),
    ];
    for (field, value, error) in cases {
        let mut bytes = fixture(2);
        put64(&mut bytes, field, value);
        rejected(&bytes, error);
    }
}

#[test]
fn alignment_checks_power_of_two_and_both_congruences() {
    for alignment in [0, 1, 2, 4096] {
        let mut bytes = fixture(2);
        put64(&mut bytes, ph(1) + 48, alignment);
        Image::parse(&bytes).unwrap();
    }
    for alignment in [3, 4097, 8192, 1 << 63] {
        let mut bytes = fixture(2);
        put64(&mut bytes, ph(1) + 48, alignment);
        rejected(&bytes, Error::InvalidAlignment);
    }
    let mut bytes = fixture(2);
    put64(&mut bytes, ph(1) + 48, 1);
    put64(&mut bytes, ph(1) + 16, DATA + 1);
    rejected(&bytes, Error::InvalidAlignment); // 4 KiB rule still applies.
    put64(&mut bytes, ph(1) + 8, 4097);
    Image::parse(&bytes).unwrap(); // Unaligned but congruent segments are valid.
}

#[test]
fn overlap_order_and_sparse_addresses_are_handled_without_gap_allocations() {
    for address in [TEXT, TEXT - 4096] {
        let mut bytes = fixture(2);
        put64(&mut bytes, ph(1) + 16, address);
        rejected(&bytes, Error::OverlappingOrUnorderedLoads);
    }
    let mut bytes = fixture(2);
    put64(&mut bytes, ph(0) + 40, 4097);
    rejected(&bytes, Error::OverlappingOrUnorderedLoads);
    put64(&mut bytes, ph(0) + 40, 4096);
    Image::parse(&bytes).unwrap(); // Touching half-open intervals are valid.
    put64(&mut bytes, ph(1) + 16, (1 << 47) - 4096);
    let loaded = Image::parse(&bytes)
        .unwrap()
        .load(Backend::Model, 4160)
        .unwrap();
    assert_eq!(loaded.memory().allocated_bytes().unwrap(), 4160);
}

#[test]
fn only_read_readwrite_and_readexecute_are_supported() {
    for flags in [0, 1, 2, 3, 7, 8, 0x10000004, u32::MAX] {
        let mut bytes = fixture(2);
        put32(&mut bytes, ph(1) + 4, flags);
        rejected(&bytes, Error::UnsupportedPermissions);
    }
    for flags in [4, 5, 6] {
        let mut bytes = fixture(2);
        put32(&mut bytes, ph(1) + 4, flags);
        Image::parse(&bytes).unwrap();
    }
}

#[test]
fn entry_requires_initialized_executable_bytes() {
    for entry in [0, TEXT - 1, TEXT + 6, TEXT + 64, DATA, u64::MAX] {
        let mut bytes = fixture(2);
        put64(&mut bytes, 24, entry);
        rejected(&bytes, Error::InvalidEntry);
    }
    for entry in [TEXT, TEXT + 5] {
        let mut bytes = fixture(2);
        put64(&mut bytes, 24, entry);
        Image::parse(&bytes).unwrap();
    }
    let mut bytes = fixture(2);
    put32(&mut bytes, ph(0) + 4, 6);
    rejected(&bytes, Error::InvalidEntry);
}

#[test]
fn zero_file_bytes_initialize_bss_and_empty_loads_allocate_nothing() {
    let mut bytes = fixture(2);
    put64(&mut bytes, ph(1) + 32, 0);
    for backend in [Backend::Model, Backend::Host] {
        let loaded = Image::parse(&bytes).unwrap().load(backend, 128).unwrap();
        let mut data = [99; 64];
        loaded
            .memory()
            .read_exact(GuestVa(DATA), &mut data)
            .unwrap();
        assert_eq!(data, [0; 64]);
    }
    put64(&mut bytes, ph(1) + 40, 0);
    let image = Image::parse(&bytes).unwrap();
    assert_eq!(image.memory_bytes(), 64);
    assert_eq!(image.segments().len(), 1);
    put64(&mut bytes, ph(0) + 32, 0);
    rejected(&bytes, Error::InvalidEntry);
}

#[test]
fn exact_total_memory_and_file_limits_are_enforced() {
    let mut bytes = fixture(2);
    put64(&mut bytes, ph(1) + 40, (MAX_MEMORY_BYTES - 64) as u64);
    assert_eq!(
        Image::parse(&bytes).unwrap().memory_bytes(),
        MAX_MEMORY_BYTES
    );
    put64(&mut bytes, ph(1) + 40, (MAX_MEMORY_BYTES - 63) as u64);
    rejected(&bytes, Error::LimitExceeded);
    let mut bytes = fixture(1);
    bytes.resize(MAX_FILE_BYTES, 0);
    Image::parse(&bytes).unwrap();
    bytes.push(0);
    rejected(&bytes, Error::LimitExceeded);
}

#[test]
fn materialization_budget_is_independent_and_has_no_partial_result() {
    let bytes = fixture(2);
    for backend in [Backend::Model, Backend::Host] {
        assert!(matches!(
            Image::parse(&bytes).unwrap().load(backend, 127),
            Err(Error::LimitExceeded)
        ));
        let loaded = Image::parse(&bytes).unwrap().load(backend, 128).unwrap();
        assert_eq!(loaded.memory().allocated_bytes().unwrap(), 128);
    }
}

#[test]
fn input_storage_can_go_away_and_loaded_instances_do_not_alias() {
    let (a, b) = {
        let bytes = fixture(2);
        (
            Image::parse(&bytes)
                .unwrap()
                .load(Backend::Host, 128)
                .unwrap(),
            Image::parse(&bytes)
                .unwrap()
                .load(Backend::Host, 128)
                .unwrap(),
        )
    };
    assert_ne!(a.segments()[1].backing(), b.segments()[1].backing());
    a.memory().write_exact(GuestVa(DATA), &[99]).unwrap();
    let mut value = [0];
    b.memory().read_exact(GuestVa(DATA), &mut value).unwrap();
    assert_eq!(value, [1]);
    drop(a);
    b.memory().read_exact(GuestVa(TEXT), &mut value).unwrap();
    assert_eq!(value, [0xb8]);
}

#[test]
fn increasing_record_counts_have_exact_bounded_storage() {
    for count in [8, 32, MAX_PROGRAM_HEADERS] {
        let bytes = fixture(count);
        let image = Image::parse(&bytes).unwrap();
        assert_eq!(image.segments().len(), count);
        assert_eq!(image.memory_bytes(), count * 64);
        let loaded = image.load(Backend::Model, count * 64).unwrap();
        let stats = loaded.memory().stats().unwrap();
        assert_eq!(
            (stats.backings, stats.mappings, stats.logical_bytes),
            (count, count, count * 64)
        );
        println!(
            "records={count} backings={} mappings={} logical_bytes={}",
            stats.backings, stats.mappings, stats.logical_bytes
        );
    }
}

#[test]
fn increasing_payload_sizes_copy_every_byte_and_preserve_zero_tail() {
    for size in [4096, 65536, 1048576] {
        let mut bytes = fixture(2);
        let offset = payload_start(2) + 4096;
        bytes.resize(offset + size, 0xa5);
        bytes[offset..].fill(0xa5);
        put64(&mut bytes, ph(1) + 32, size as u64);
        put64(&mut bytes, ph(1) + 40, (size + 16) as u64);
        for backend in [Backend::Model, Backend::Host] {
            let loaded = Image::parse(&bytes)
                .unwrap()
                .load(backend, size + 80)
                .unwrap();
            let mut actual = vec![0; size + 16];
            loaded
                .memory()
                .read_exact(GuestVa(DATA), &mut actual)
                .unwrap();
            assert!(actual[..size].iter().all(|&b| b == 0xa5));
            assert_eq!(actual[size..], [0; 16]);
            let stats = loaded.memory().stats().unwrap();
            assert_eq!((stats.logical_bytes, stats.backings), (size + 80, 2));
            println!(
                "backend={backend:?} initialized_data={size} logical_bytes={} backings={}",
                stats.logical_bytes, stats.backings
            );
        }
    }
}

#[test]
fn debug_and_error_codes_never_echo_payload() {
    let mut bytes = fixture(2);
    let sentinel = b"private-payload-sentinel";
    bytes.extend_from_slice(sentinel);
    let image = Image::parse(&bytes).unwrap();
    let debug = format!("{image:?}");
    assert!(!debug.contains("private"));
    assert!(!debug.contains("bytes: ["));
    bytes[0] = 0;
    assert_eq!(Image::parse(&bytes).unwrap_err().code(), "not-elf");
}

#[test]
fn structured_mutations_are_deterministic_and_never_panic() {
    let original = fixture(2);
    let mut state = 0x6173736574u64;
    for _ in 0..10000 {
        let mut bytes = original.clone();
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let index = state as usize % 176; // Header and both program records.
        let byte = (state >> 32) as u8;
        bytes[index] = byte;
        if state & 15 == 0 {
            bytes.truncate(state as usize % bytes.len());
        }
        let summary = |bytes: &[u8]| {
            Image::parse(bytes).map(|p| (p.entry(), p.memory_bytes(), p.segments().len()))
        };
        assert_eq!(summary(&bytes), summary(&bytes));
    }
}
