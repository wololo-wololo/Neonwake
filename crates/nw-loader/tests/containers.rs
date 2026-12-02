mod common;
#[path = "containers/dynamic.rs"]
mod dynamic;
#[path = "containers/ranges.rs"]
mod ranges;
use common::*;
use nw_loader::{
    Image,
    container::{Container, Error, Family, MAX_ENTRIES},
};
use nw_memory::{Backend, ByteRange, GuestVa, Protection};

fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn get16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn entry(i: usize) -> usize {
    32 + i * 32
}
fn elf(b: &[u8]) -> usize {
    32 + usize::from(get16(b, 24)) * 32
}

/// Authored plaintext records. Payload placement deliberately differs from ELF
/// offsets; digest rows precede data rows and refer to ENTRY ordinals.
fn wrap(image: &[u8]) -> Vec<u8> {
    let count = usize::from(get16(image, 56));
    let table = get64(image, 32) as usize;
    let selected: Vec<_> = (0..count)
        .filter(|&i| {
            u32::from_le_bytes(
                image[table + i * 56..table + i * 56 + 4]
                    .try_into()
                    .unwrap(),
            ) == 1
        })
        .collect();
    let n = selected.len() * 2;
    let base = 32 + n * 32;
    let header = (base + table + count * 56).next_multiple_of(16) + 112;
    let prefix = header + n * 80 + 336;
    let mut b = vec![0; prefix];
    b[..8].copy_from_slice(&[0x4f, 0x15, 0x3d, 0x1d, 0, 1, 1, 0x12]);
    put32(&mut b, 8, 0x101);
    put16(&mut b, 12, header as u16);
    put16(&mut b, 14, (prefix - header) as u16);
    put16(&mut b, 24, n as u16);
    put16(&mut b, 26, 0x22);
    b[base..base + 64].copy_from_slice(&image[..64]);
    b[base + table..base + table + count * 56].copy_from_slice(&image[table..table + count * 56]);
    for (j, &i) in selected.iter().enumerate() {
        let p = table + i * 56;
        let start = get64(image, p + 8) as usize;
        let len = get64(image, p + 32) as usize;
        let digests = len.div_ceil(16384) * 32;
        let d = entry(j * 2);
        let s = entry(j * 2 + 1);
        put64(&mut b, d, 0x10004 | ((j * 2 + 1) as u64) << 20);
        let at = b.len();
        put64(&mut b, d + 8, at as u64);
        put64(&mut b, d + 16, digests as u64);
        put64(&mut b, d + 24, digests as u64);
        b.resize(at + digests, 0);
        put64(&mut b, s, 0x2804 | (i as u64) << 20);
        let at = b.len();
        put64(&mut b, s + 8, at as u64);
        put64(&mut b, s + 16, len as u64);
        put64(&mut b, s + 24, len as u64);
        b.extend_from_slice(&image[start..start + len]);
        b.resize(b.len().next_multiple_of(16), 0);
    }
    let len = b.len();
    put64(&mut b, 16, len as u64);
    b
}
fn mapping_error(b: &[u8]) -> Error {
    Container::parse(b).unwrap().payloads().unwrap_err()
}

#[test]
fn real_payload_offsets_feed_existing_loader_and_canonical_aliases() {
    let original = fixture(2);
    let b = wrap(&original);
    let c = Container::parse(&b).unwrap();
    assert_eq!(c.family(), Family::Legacy);
    let p = c.payloads().unwrap();
    assert_eq!(p.reconstruct(), original);
    assert!(!format!("{c:?}{p:?}").contains(&format!("{CODE:?}")));
    for backend in [Backend::Model, Backend::Host] {
        let out = p.reconstruct();
        let loaded = Image::parse(&out).unwrap().load(backend, 128).unwrap();
        let m = loaded.memory();
        let data = loaded.segments()[1].mapping();
        let (backing, _) = m.lease_read(data).unwrap().backing_version().unwrap();
        let alias = m
            .map(
                ByteRange::new(GuestVa(0x90000), 64).unwrap(),
                backing,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        m.lease(alias)
            .unwrap()
            .write(GuestVa(0x90000), &[91])
            .unwrap();
        let mut bytes = [0; 64];
        m.read_exact(GuestVa(DATA), &mut bytes).unwrap();
        assert_eq!(bytes[0], 91);
        assert_eq!(&bytes[8..], &[0; 56]);
        let mut code = [0; 6];
        m.read_exact(GuestVa(TEXT), &mut code).unwrap();
        assert_eq!(code, CODE);
    }
}

#[test]
fn structural_inspection_does_not_guess_transformed_or_unknown_payloads() {
    let original = wrap(&fixture(1));
    for (field, value) in [(4, 1), (5, 2), (18, 183)] {
        let mut b = original.clone();
        let base = elf(&b);
        b[base + field] = value;
        assert_eq!(Container::parse(&b).unwrap_err(), Error::Encoding);
    }
    for (mask, error) in [
        (2, Error::Encrypted),
        (8, Error::Compressed),
        (1 << 17, Error::EntryFlags),
    ] {
        let mut b = original.clone();
        put64(&mut b, entry(1), 0x2804 | mask);
        assert_eq!(mapping_error(&b), error);
    }
    let mut b = original.clone();
    b[..4].copy_from_slice(&[0x54, 0x14, 0xf5, 0xee]);
    assert_eq!(Container::parse(&b).unwrap().family(), Family::Newer);
    assert_eq!(mapping_error(&b), Error::Profile);
    let mut b = original.clone();
    put32(&mut b, 8, 0x999);
    assert_eq!(mapping_error(&b), Error::Profile);
    for (field, value) in [
        (12, get16(&original, 12) - 16),
        (14, 0),
        (14, get16(&original, 14) - 16),
    ] {
        let mut b = original.clone();
        put16(&mut b, field, value);
        assert_eq!(mapping_error(&b), Error::Profile);
    }
    let mut b = original.clone();
    b.push(0);
    assert_eq!(mapping_error(&b), Error::Trailer);
    let mut b = original;
    let base = elf(&b);
    put64(&mut b, base + 40, 0x8000);
    assert_eq!(mapping_error(&b), Error::Sections);
}

#[test]
fn references_lengths_and_source_overlap_are_checked() {
    let original = wrap(&fixture(2));
    for (row, flags, error) in [
        (0, 0x10004 | (511 << 20), Error::DigestReference),
        (1, 0x2804 | (127 << 20), Error::ProgramReference),
        (3, 0x2804, Error::ProgramReference),
        (0, 0x10004 | (3 << 20), Error::DigestReference),
    ] {
        let mut b = original.clone();
        put64(&mut b, entry(row), flags);
        assert_eq!(mapping_error(&b), error);
    }
    let mut b = original.clone();
    put64(&mut b, entry(1) + 24, 7);
    assert_eq!(mapping_error(&b), Error::Length);
    let mut b = original.clone();
    let source = get64(&b, entry(1) + 8);
    put64(&mut b, entry(3) + 8, source);
    assert_eq!(mapping_error(&b), Error::PhysicalOverlap);
    let mut b = original.clone();
    put64(&mut b, entry(1) + 8, 32);
    assert_eq!(Container::parse(&b).unwrap_err(), Error::PayloadBounds);
    let mut b = original;
    let base = elf(&b);
    put64(&mut b, base + ph(1) + 8, 4096);
    assert_eq!(mapping_error(&b), Error::LogicalOverlap);
}

#[test]
fn wrapped_dynamic_program_reaches_existing_relocatable_linker() {
    let mut image = fixture(2);
    image.resize(8208, 0);
    image[8192..8208].fill(0); // One authored DT_NULL record.
    put16(&mut image, 16, 3);
    put16(&mut image, 56, 3);
    put64(&mut image, ph(1) + 32, 16);
    put32(&mut image, ph(2), 2);
    put32(&mut image, ph(2) + 4, 6);
    put64(&mut image, ph(2) + 8, 8192);
    put64(&mut image, ph(2) + 16, DATA);
    put64(&mut image, ph(2) + 32, 16);
    put64(&mut image, ph(2) + 40, 16);
    let mut b = wrap(&image);
    let reconstructed = Container::parse(&b)
        .unwrap()
        .payloads()
        .unwrap()
        .reconstruct();
    assert_eq!(reconstructed, image);
    let bias = 0x100000;
    for backend in [Backend::Model, Backend::Host] {
        let parsed = Image::parse_relocatable(&reconstructed, bias).unwrap();
        let loaded = nw_loader::load_program(vec![parsed], backend, 128).unwrap();
        assert_eq!(loaded.modules()[0].entry(), GuestVa(TEXT + bias));
        let mut bytes = [0xff; 16];
        loaded
            .memory()
            .read_exact(GuestVa(DATA + bias), &mut bytes)
            .unwrap();
        assert_eq!(bytes, [0; 16]);
    }
    let base = elf(&b);
    put64(&mut b, base + ph(2) + 8, 6000);
    assert_eq!(mapping_error(&b), Error::MissingSource);
}

#[test]
fn nonowners_need_complete_proven_bytes_and_owners_need_their_own_row() {
    let mut image = fixture(2);
    put32(&mut image, ph(1), 7);
    put64(&mut image, ph(1) + 8, 4096);
    put64(&mut image, ph(1) + 32, 4);
    let b = wrap(&image);
    Container::parse(&b).unwrap().payloads().unwrap();
    let base = elf(&b);
    let mut missing = b.clone();
    put64(&mut missing, base + ph(1) + 8, 6000);
    assert_eq!(mapping_error(&missing), Error::MissingSource);
    let mut owner = b;
    put32(&mut owner, base + ph(1), 1);
    assert_eq!(mapping_error(&owner), Error::MissingOwner);
}

#[test]
fn header_claims_must_agree_and_padding_is_not_payload() {
    let mut image = fixture(1);
    put64(&mut image, ph(0) + 8, 0);
    put64(&mut image, ph(0) + 32, 128);
    put64(&mut image, ph(0) + 40, 128);
    let mut b = wrap(&image);
    Container::parse(&b).unwrap().payloads().unwrap();
    let at = get64(&b, entry(1) + 8) as usize;
    b[at + 18] ^= 1;
    assert_eq!(mapping_error(&b), Error::HeaderConflict);
    // Move the packed program table away from the ELF header. The gap carries
    // no provenance, even when it physically contains zeroes in the container.
    let mut image = fixture(2);
    let table = image[64..64 + 112].to_vec();
    image[512..624].copy_from_slice(&table);
    put64(&mut image, 32, 512);
    put32(&mut image, 512 + 56, 7);
    put64(&mut image, 512 + 56 + 8, 128);
    put64(&mut image, 512 + 56 + 32, 8);
    assert_eq!(mapping_error(&wrap(&image)), Error::MissingSource);
}

#[test]
fn null_program_fields_are_ignored_and_entry_order_is_not_program_order() {
    let mut empty = fixture(2);
    put64(&mut empty, ph(1) + 32, 0);
    let mut b = wrap(&empty);
    let base = elf(&b);
    put64(&mut b, base + ph(1) + 8, u64::MAX);
    Container::parse(&b).unwrap().payloads().unwrap();
    let mut image = fixture(2);
    put32(&mut image, ph(1), 0);
    put64(&mut image, ph(1) + 8, u64::MAX);
    put64(&mut image, ph(1) + 32, u64::MAX);
    Container::parse(&wrap(&image)).unwrap().payloads().unwrap();
    let original = fixture(2);
    let mut b = wrap(&original);
    let row = b[entry(1)..entry(2)].to_vec();
    let other = b[entry(3)..entry(4)].to_vec();
    b[entry(1)..entry(2)].copy_from_slice(&other);
    b[entry(3)..entry(4)].copy_from_slice(&row);
    // Digest sizes agree for these small payloads, and their references are
    // entry-based; data rows independently select their program ordinals.
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .payloads()
            .unwrap()
            .reconstruct(),
        original
    );
}

#[test]
fn bounds_truncations_and_structured_mutations_never_panic() {
    let original = wrap(&fixture(2));
    for end in 0..original.len() {
        assert!(Container::parse(&original[..end]).is_err());
    }
    let mut b = original.clone();
    put16(&mut b, 24, (MAX_ENTRIES + 1) as u16);
    assert_eq!(Container::parse(&b).unwrap_err(), Error::Limit);
    let mut b = original.clone();
    put64(&mut b, entry(1) + 8, u64::MAX);
    put64(&mut b, entry(1) + 16, 8);
    assert_eq!(Container::parse(&b).unwrap_err(), Error::Overflow);
    let mut b = original.clone();
    let base = elf(&b);
    put64(&mut b, base + 32, u64::MAX);
    assert_eq!(Container::parse(&b).unwrap_err(), Error::Overflow);
    let mut seed = 0x9e3779b9u32;
    for _ in 0..10000 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let mut b = original.clone();
        let at = seed as usize % b.len();
        b[at] ^= (seed >> 24) as u8 | 1;
        let inspect = || Container::parse(&b).map(|c| c.payloads().map(|p| p.reconstruct()));
        assert_eq!(inspect(), inspect());
    }
}

#[test]
fn metadata_and_payload_growth_have_explicit_linear_counts() {
    for count in [8, 32, 128] {
        let original = fixture(count);
        let b = wrap(&original);
        let c = Container::parse(&b).unwrap();
        let p = c.payloads().unwrap();
        assert_eq!(c.entry_count(), count * 2);
        assert_eq!(c.program_count(), count);
        assert_eq!(p.source_spans(), count + 2);
        assert_eq!(p.reconstruct(), original);
        println!(
            "programs={count} entries={} spans={} output_bytes={}",
            c.entry_count(),
            p.source_spans(),
            p.file_bytes()
        );
    }
    for size in [4096, 65536, 1048576] {
        let mut original = fixture(1);
        original.resize(4096 + size, 0x5a);
        put64(&mut original, ph(0) + 32, size as u64);
        put64(&mut original, ph(0) + 40, size as u64);
        let b = wrap(&original);
        let c = Container::parse(&b).unwrap();
        let p = c.payloads().unwrap();
        assert_eq!(p.file_bytes(), 4096 + size);
        assert_eq!(p.reconstruct(), original);
    }
}

#[test]
fn exact_metadata_and_output_limits_are_enforced_before_work() {
    let original = wrap(&fixture(1));
    let mut b = original.clone();
    let base = elf(&b);
    put64(
        &mut b,
        base + ph(0) + 8,
        (nw_loader::MAX_FILE_BYTES - 6) as u64,
    );
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .payloads()
            .unwrap()
            .file_bytes(),
        nw_loader::MAX_FILE_BYTES
    );
    put64(
        &mut b,
        base + ph(0) + 8,
        (nw_loader::MAX_FILE_BYTES - 5) as u64,
    );
    assert_eq!(mapping_error(&b), Error::Limit);
    let mut b = original;
    put16(&mut b, base + 56, 129);
    assert_eq!(Container::parse(&b).unwrap_err(), Error::Limit);
    let base = 32 + MAX_ENTRIES * 32;
    let prefix = base + 120;
    let mut b = vec![0; prefix];
    b[..8].copy_from_slice(&[0x4f, 0x15, 0x3d, 0x1d, 0, 1, 1, 0x12]);
    put16(&mut b, 12, prefix as u16);
    put16(&mut b, 24, MAX_ENTRIES as u16);
    put64(&mut b, 16, prefix as u64);
    let image = fixture(1);
    b[base..base + 120].copy_from_slice(&image[..120]);
    for i in 0..MAX_ENTRIES {
        put64(&mut b, entry(i) + 8, prefix as u64);
    }
    assert_eq!(Container::parse(&b).unwrap().entry_count(), MAX_ENTRIES);
    put16(&mut b, 24, (MAX_ENTRIES + 1) as u16);
    assert_eq!(Container::parse(&b).unwrap_err(), Error::Limit);
    let oversized = vec![0; nw_loader::container::MAX_CONTAINER_BYTES + 1];
    assert_eq!(Container::parse(&oversized).unwrap_err(), Error::Limit);
}

#[test]
fn one_explicit_version_trailer_has_a_proven_source() {
    let mut image = fixture(2);
    put32(&mut image, ph(1), 0x6fff_ff01);
    let mut b = wrap(&image);
    b.extend_from_slice(&image[8192..8200]);
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .payloads()
            .unwrap()
            .reconstruct(),
        image
    );
    b.push(0);
    assert_eq!(mapping_error(&b), Error::Trailer);
    b.pop();
    let base = elf(&b);
    put64(&mut b, base + ph(1) + 8, 4096);
    assert_eq!(mapping_error(&b), Error::LogicalOverlap);
    let mut image = fixture(3);
    put32(&mut image, ph(1), 0x6fff_ff01);
    put32(&mut image, ph(2), 0x6fff_ff01);
    let mut b = wrap(&image);
    b.extend_from_slice(&[0; 16]);
    assert_eq!(mapping_error(&b), Error::Trailer);
    let mut image = fixture(2);
    put32(&mut image, ph(1), 0x6fff_ff01);
    put64(&mut image, ph(1) + 32, 0);
    Container::parse(&wrap(&image)).unwrap().payloads().unwrap();
}
