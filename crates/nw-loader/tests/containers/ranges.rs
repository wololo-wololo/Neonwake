use super::*;
use nw_loader::container::MAX_PROGRAM_FILE_BYTES;

#[test]
fn missing_note_does_not_invent_bytes_or_prevent_exact_load_reads() {
    let mut image = fixture(2);
    put32(&mut image, ph(1), 4);
    put64(&mut image, ph(1) + 40, 0);
    let b = wrap(&image);
    let c = Container::parse(&b).unwrap();
    let view = c.program_payloads().unwrap();
    assert_eq!(view.programs().len(), 2);
    assert!(view.programs()[0].is_covered());
    assert!(!view.programs()[1].is_covered());
    assert_eq!(view.programs()[1].file_range(), 8192..8200);
    assert_eq!(view.reconstruction_status(), Err(Error::MissingSource));
    assert_eq!(c.payloads().unwrap_err(), Error::MissingSource);
    let mut bytes = [0; 6];
    view.read_exact(4096, &mut bytes).unwrap();
    assert_eq!(bytes, CODE);
    for (offset, len) in [(4096, 7), (4102, 1), (8192, 8), (0x10000, 6)] {
        let mut output = vec![0xac; len];
        assert_eq!(
            view.read_exact(offset, &mut output),
            Err(Error::MissingSource)
        );
        assert_eq!(output, vec![0xac; len]);
    }
    assert!(!format!("{view:?}").contains(&format!("{CODE:?}")));
}

#[test]
fn retained_section_fields_are_unresolved_not_absent() {
    for (field, value) in [(40, u64::MAX), (58, 64), (62, 0xffff)] {
        let mut b = wrap(&fixture(1));
        let base = elf(&b);
        if field == 40 {
            put64(&mut b, base + field, value);
        } else {
            put16(&mut b, base + field, value as u16);
        }
        let c = Container::parse(&b).unwrap();
        let view = c.program_payloads().unwrap();
        assert!(!view.sections_absent());
        assert_eq!(view.reconstruction_status(), Err(Error::Sections));
        assert_eq!(c.payloads().unwrap_err(), Error::Sections);
        let mut bytes = [0; 6];
        view.read_exact(4096, &mut bytes).unwrap();
        assert_eq!(bytes, CODE);
    }
    let mut b = wrap(&fixture(1));
    let base = elf(&b);
    put16(&mut b, base + 60, 1);
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap_err(),
        Error::Sections
    );
}

#[test]
fn gnu_relro_is_a_descriptor_and_never_extends_file_bytes_to_memory_size() {
    let mut image = fixture(2);
    put32(&mut image, ph(1), 0x6474_e552);
    put64(&mut image, ph(1) + 8, 4096);
    put64(&mut image, ph(1) + 32, 6);
    put64(&mut image, ph(1) + 40, 65536);
    let b = wrap(&image);
    let c = Container::parse(&b).unwrap();
    let view = c.program_payloads().unwrap();
    assert!(view.programs()[1].is_covered());
    assert_eq!(view.programs()[1].kind(), 0x6474_e552);
    assert_eq!(view.reconstruction_status(), Ok(4102));
    assert_eq!(c.payloads().unwrap().file_bytes(), 4102);
    let mut bytes = [0xee; 7];
    assert_eq!(view.read_exact(4096, &mut bytes), Err(Error::MissingSource));
    assert_eq!(bytes, [0xee; 7]);
    put64(&mut image, ph(1) + 8, 6000);
    let b = wrap(&image);
    assert!(
        !Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap()
            .programs()[1]
            .is_covered()
    );
}

#[test]
fn reads_cross_adjacent_sources_but_never_a_single_byte_hole() {
    let mut b = wrap(&fixture(2));
    let base = elf(&b);
    put64(&mut b, base + ph(1) + 8, 4102);
    let view = Container::parse(&b).unwrap().program_payloads().unwrap();
    let mut output = [0; 14];
    view.read_exact(4096, &mut output).unwrap();
    assert_eq!(output, [0xb8, 42, 0, 0, 0, 0xc3, 1, 2, 3, 4, 5, 6, 7, 8]);
    put64(&mut b, base + ph(1) + 8, 4103);
    let view = Container::parse(&b).unwrap().program_payloads().unwrap();
    let mut output = [0xdd; 15];
    assert_eq!(
        view.read_exact(4096, &mut output),
        Err(Error::MissingSource)
    );
    assert_eq!(output, [0xdd; 15]);
    assert_eq!(view.read_exact(u64::MAX, &mut [0]), Err(Error::Overflow));
}

#[test]
fn normalized_header_overlap_has_exact_bytes_and_no_source_ambiguity() {
    let mut image = fixture(1);
    put64(&mut image, ph(0) + 8, 0);
    put64(&mut image, ph(0) + 32, 128);
    put64(&mut image, ph(0) + 40, 128);
    let mut b = wrap(&image);
    let view = Container::parse(&b).unwrap().program_payloads().unwrap();
    let mut output = [0; 128];
    view.read_exact(0, &mut output).unwrap();
    assert_eq!(output, image[..128]);
    let at = get64(&b, entry(1) + 8) as usize;
    b[at + 18] ^= 1;
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap_err(),
        Error::HeaderConflict
    );
}

#[test]
fn inspection_cap_is_independent_of_dense_reconstruction_and_empty_reads() {
    let mut b = wrap(&fixture(1));
    let base = elf(&b);
    for limit in [nw_loader::MAX_FILE_BYTES, MAX_PROGRAM_FILE_BYTES] {
        put64(&mut b, base + ph(0) + 8, (limit - 6) as u64);
        let view = Container::parse(&b).unwrap().program_payloads().unwrap();
        let mut output = [0; 6];
        view.read_exact((limit - 6) as u64, &mut output).unwrap();
        assert_eq!(output, CODE);
        assert_eq!(
            view.reconstruction_status(),
            if limit > nw_loader::MAX_FILE_BYTES {
                Err(Error::Limit)
            } else {
                Ok(nw_loader::MAX_FILE_BYTES)
            }
        );
        assert_eq!(
            view.read_exact(limit as u64 - 1, &mut [0; 2]),
            Err(if limit == MAX_PROGRAM_FILE_BYTES {
                Error::Limit
            } else {
                Error::MissingSource
            })
        );
        view.read_exact(MAX_PROGRAM_FILE_BYTES as u64, &mut [])
            .unwrap();
        assert_eq!(
            view.read_exact(MAX_PROGRAM_FILE_BYTES as u64 + 1, &mut []),
            Err(Error::Limit)
        );
    }
    put64(
        &mut b,
        base + ph(0) + 8,
        (MAX_PROGRAM_FILE_BYTES - 5) as u64,
    );
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap_err(),
        Error::Limit
    );
}

#[test]
fn program_caps_precede_later_row_errors_and_cover_non_owners() {
    let cap = MAX_PROGRAM_FILE_BYTES as u64;
    let error = |b: &[u8]| Container::parse(b).unwrap().program_payloads().unwrap_err();
    // Owner cap: the second data row's length defect comes later.
    let mut b = wrap(&fixture(2));
    let base = elf(&b);
    put64(&mut b, base + ph(0) + 8, cap);
    b[entry(3) + 24] ^= 1;
    assert_eq!(error(&b), Error::Limit);
    // Version cap: it is checked before any data row.
    let mut image = fixture(2);
    put32(&mut image, ph(1), 0x6fff_ff01);
    let mut b = wrap(&image);
    b.extend_from_slice(&[0; 8]);
    let base = elf(&b);
    put64(&mut b, base + ph(1) + 8, cap);
    b[entry(1) + 24] ^= 1;
    assert_eq!(error(&b), Error::Limit);
    // A non-owner has no row, so only the program pass caps it.
    let mut image = fixture(2);
    put32(&mut image, ph(1), 2);
    put64(&mut image, ph(1) + 8, cap);
    assert_eq!(error(&wrap(&image)), Error::Limit);
}

#[test]
fn program_view_retains_common_provenance_refusals() {
    let original = wrap(&fixture(1));
    for (at, mask, error) in [
        (entry(1), 2, Error::Encrypted),
        (entry(1), 8, Error::Compressed),
        (entry(1) + 2, 2, Error::EntryFlags),
        (entry(1) + 24, 1, Error::Length),
    ] {
        let mut b = original.clone();
        b[at] ^= mask;
        assert_eq!(
            Container::parse(&b)
                .unwrap()
                .program_payloads()
                .unwrap_err(),
            error
        );
    }
    let mut image = fixture(2);
    put32(&mut image, ph(1), 4);
    put64(&mut image, ph(1) + 8, 4096);
    put64(&mut image, ph(1) + 32, 6);
    let mut b = wrap(&image);
    let base = elf(&b);
    put32(&mut b, base + ph(1), 1);
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap_err(),
        Error::MissingOwner
    );
    put32(&mut b, base + ph(1), 0x1234);
    assert_eq!(
        Container::parse(&b)
            .unwrap()
            .program_payloads()
            .unwrap_err(),
        Error::ProgramKind
    );
}

#[test]
fn program_range_growth_and_real_large_payload_use_exact_reads() {
    for count in [8, 32, 128] {
        let image = fixture(count);
        let b = wrap(&image);
        let view = Container::parse(&b).unwrap().program_payloads().unwrap();
        assert_eq!(view.source_spans(), count + 2);
        for program in view.programs() {
            let range = program.file_range();
            let mut output = vec![0; (range.end - range.start) as usize];
            view.read_exact(range.start, &mut output).unwrap();
            assert_eq!(output, image[range.start as usize..range.end as usize]);
        }
        println!("range programs={count} spans={}", view.source_spans());
    }
    for size in [4096, 65536, 1048576, (64 << 20) + 4096] {
        let mut image = fixture(1);
        image.resize(4096 + size, 0x5a);
        put64(&mut image, ph(0) + 32, size as u64);
        put64(&mut image, ph(0) + 40, size as u64);
        let b = wrap(&image);
        let view = Container::parse(&b).unwrap().program_payloads().unwrap();
        let mut output = vec![0; size];
        view.read_exact(4096, &mut output).unwrap();
        assert_eq!(output, image[4096..]);
        assert_eq!(view.source_spans(), 3);
        if size > nw_loader::MAX_FILE_BYTES {
            assert_eq!(view.reconstruction_status(), Err(Error::Limit));
        }
        println!("range payload={size} spans=3 copied={}", output.len());
    }
}

#[test]
fn independent_header_union_and_reads_match_byte_oracle() {
    let mut cases = 0;
    for start in [0usize, 1, 12, 32, 63, 64, 80, 119, 120, 128, 200, 231, 232] {
        for len in [0usize, 1, 2, 8, 63, 64, 65, 119, 120, 121, 232] {
            let mut image = fixture(1);
            put64(&mut image, ph(0) + 8, start as u64);
            put64(&mut image, ph(0) + 32, len as u64);
            let b = wrap(&image);
            let view = Container::parse(&b).unwrap().program_payloads().unwrap();
            for offset in 0..480 {
                for n in [0, 1, 2, 8, 16, 64] {
                    let mut out = vec![0xdb; n];
                    let covered =
                        (offset..offset + n).all(|p| p < 120 || (start..start + len).contains(&p));
                    let result = view.read_exact(offset as u64, &mut out);
                    if covered {
                        assert_eq!(
                            result,
                            Ok(()),
                            "start={start} len={len} offset={offset} n={n}"
                        );
                        assert_eq!(out, image[offset..offset + n]);
                    } else {
                        assert_eq!(result, Err(Error::MissingSource));
                        assert_eq!(out, vec![0xdb; n]);
                    }
                    cases += 1;
                }
            }
        }
    }
    println!("independent exact-read oracle cases={cases}");
}
