use nw_exec::{Error, Function, audit, fixture};
use nw_memory::{ByteRange, GuestVa, Protection};

#[test]
fn source_and_import_aliases_stay_pinned_until_plan_is_released() {
    let (program, functions) = fixture::load(&[fixture::service_function(fixture::TEXT)]).unwrap();
    let memory = program.memory();
    let data = &program.modules()[0].segments()[1];
    let code = &program.modules()[0].segments()[0];
    let code_alias = memory
        .map(
            ByteRange::new(GuestVa(0x510000), code.segment().initialized_bytes() as u64).unwrap(),
            code.backing(),
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let alias = memory
        .map(
            ByteRange::new(GuestVa(0x500000), 8).unwrap(),
            data.backing(),
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let plan = audit(&program, &functions).unwrap();
    assert_eq!(
        memory.write_exact(code_alias.range().start(), &[0]),
        Err(nw_memory::Error::Busy)
    );
    assert_eq!(
        memory.write_exact(alias.range().start(), &[0]),
        Err(nw_memory::Error::Busy)
    );
    assert_eq!(memory.unmap(data.mapping()), Err(nw_memory::Error::Busy));
    drop(plan);
    memory.write_exact(alias.range().start(), &[1]).unwrap();
    assert!(matches!(
        audit(&program, &functions),
        Err(Error::MissingImport)
    ));
    memory
        .write_exact(alias.range().start(), &nw_exec::SERVICE.0.to_le_bytes())
        .unwrap();
    memory
        .write_exact(code_alias.range().start(), &[0])
        .unwrap();
    assert!(matches!(
        audit(&program, &functions),
        Err(Error::UnsupportedInstruction)
    ));
}

#[test]
fn tls_loads_have_checked_offsets_full_instructions_and_bounded_growth() {
    for offset in [0i32, -65, -7, i32::MIN, i32::MAX] {
        let mut code = fixture::tls_load();
        code[5..9].copy_from_slice(&offset.to_le_bytes());
        let (program, functions) = fixture::load(&[code]).unwrap();
        assert!(matches!(audit(&program, &functions), Err(Error::Range)));
    }
    for end in 1..10 {
        let (program, functions) = fixture::load(&[fixture::tls_load()[..end].to_vec()]).unwrap();
        assert!(audit(&program, &functions).is_err());
    }
    for count in [1, 16, 128] {
        let mut code = Vec::new();
        for _ in 0..count {
            code.extend_from_slice(&fixture::tls_load()[..9]);
        }
        code.push(0xc3);
        let (program, functions) = fixture::load(&[code]).unwrap();
        let plan = audit(&program, &functions).unwrap();
        assert_eq!(plan.translated_bytes(), count * 34 + 17);
    }
}

#[test]
fn a_competing_writer_rejects_audit_without_waiting_or_leaking_code_pins() {
    let (program, functions) = fixture::load(&[fixture::service_function(fixture::TEXT)]).unwrap();
    let memory = program.memory();
    let segments = program.modules()[0].segments();
    let writer = memory.lease(segments[1].mapping()).unwrap();
    assert!(matches!(
        audit(&program, &functions),
        Err(Error::Memory(nw_memory::Error::Busy))
    ));
    drop(writer);
    let first = memory.try_lease_read(segments[1].mapping()).unwrap();
    let second = memory.try_lease_read(segments[1].mapping()).unwrap();
    assert!(matches!(
        memory.try_lease(segments[1].mapping()),
        Err(nw_memory::Error::Busy)
    ));
    drop((first, second));
    memory.unmap(segments[0].mapping()).unwrap();
}

#[test]
fn all_function_bounds_and_unsupported_instructions_are_checked_before_native_code() {
    let (program, functions) = fixture::load(&[vec![0xb8, 42, 0, 0, 0, 0xc3]]).unwrap();
    for bad in [
        vec![],
        vec![Function {
            address: GuestVa(fixture::TEXT),
            bytes: 0,
        }],
        vec![Function {
            address: GuestVa(fixture::TEXT),
            bytes: 4097,
        }],
        vec![Function {
            address: GuestVa(fixture::TEXT + 1),
            bytes: 6,
        }],
        vec![Function {
            address: GuestVa(fixture::GOT),
            bytes: 6,
        }],
        vec![functions[0]; 2],
        vec![functions[0]; 65],
    ] {
        assert!(audit(&program, &bad).is_err());
    }
    for bytes in [
        vec![0x0f, 0x05, 0xc3],
        vec![0x64, 0x48, 0x8b, 0, 0xc3],
        vec![0xff, 0xe0],
        vec![0xeb, 0xfe],
        vec![0xc3, 0x90],
    ] {
        let (program, functions) = fixture::load(&[bytes]).unwrap();
        assert!(audit(&program, &functions).is_err());
    }
}

#[test]
fn every_truncation_and_10000_instruction_mutations_remain_bounded() {
    let original = fixture::service_function(fixture::TEXT);
    for end in 1..original.len() {
        let (program, functions) = fixture::load(&[original[..end].to_vec()]).unwrap();
        assert!(audit(&program, &functions).is_err());
    }
    let mut state = 0x9e3779b9u64;
    for _ in 0..10000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let mut bytes = original.clone();
        let index = state as usize % bytes.len();
        bytes[index] ^= (state >> 32) as u8 | 1;
        let (program, functions) = fixture::load(&[bytes]).unwrap();
        let first = audit(&program, &functions).map(|p| p.translated_bytes());
        let second = audit(&program, &functions).map(|p| p.translated_bytes());
        assert_eq!(first, second);
    }
}

#[test]
fn growing_code_and_function_counts_have_exact_translation_sizes() {
    for size in [16, 256, 4096] {
        let mut code = vec![0x90; size - 1];
        code.push(0xc3);
        let (program, functions) = fixture::load(&[code]).unwrap();
        let plan = audit(&program, &functions).unwrap();
        assert_eq!(plan.translated_bytes(), size + 16);
    }
    for count in [1, 8, 64] {
        let (program, functions) =
            fixture::load(&vec![vec![0xb8, 42, 0, 0, 0, 0xc3]; count]).unwrap();
        let plan = audit(&program, &functions).unwrap();
        assert_eq!(plan.functions(), count);
        assert_eq!(plan.translated_bytes(), 22 * count);
    }
}

fn audited(bytes: Vec<u8>) -> Result<usize, Error> {
    let (program, functions) = fixture::load(&[bytes]).unwrap();
    audit(&program, &functions).map(|plan| plan.translated_bytes())
}

#[test]
fn only_polled_backward_conditional_branches_to_same_depth_starts_are_admitted() {
    for near in [false, true] {
        for stack in [false, true] {
            assert!(audited(fixture::counted_loop(stack, near)).is_ok());
        }
    }
    assert!(audited(fixture::poll_preserves_flags()).is_ok());
    // Every condition code is admitted: the poll preserves the flags.
    for condition in 0x70..=0x7f {
        assert!(audited(vec![0xff, 0xcf, condition, 0xfc, 0xc3]).is_ok());
    }
    for (bytes, error) in [
        // Into the middle of `mov eax, 1`: not an instruction start.
        (
            vec![0xb8, 1, 0, 0, 0, 0xff, 0xcf, 0x75, 0xf9, 0xc3],
            Error::Range,
        ),
        // From stack depth 8 back to depth 0.
        (
            vec![
                0xff, 0xcf, 0x48, 0x83, 0xec, 8, 0x75, 0xf8, 0x48, 0x83, 0xc4, 8, 0xc3,
            ],
            Error::Stack,
        ),
        // Unconditional back-edges (short and near) are not admitted.
        (
            vec![0xff, 0xcf, 0xeb, 0xfc, 0xc3],
            Error::UnsupportedInstruction,
        ),
        (
            vec![0xff, 0xcf, 0xe9, 0xf9, 0xff, 0xff, 0xff, 0xc3],
            Error::UnsupportedInstruction,
        ),
        // Forward conditional branches stay rejected (short and near).
        (
            vec![0xff, 0xcf, 0x75, 1, 0x90, 0xc3],
            Error::UnsupportedInstruction,
        ),
        (
            vec![0xff, 0xcf, 0x0f, 0x85, 1, 0, 0, 0, 0x90, 0xc3],
            Error::UnsupportedInstruction,
        ),
        // A branch to itself, and one before the function's first byte.
        (
            vec![0xff, 0xcf, 0x75, 0xfe, 0xc3],
            Error::UnsupportedInstruction,
        ),
        (vec![0x75, 0x80, 0xc3], Error::UnsupportedInstruction),
        // Other loop instructions and DEC of a nonvolatile register or RSP.
        (vec![0xe2, 0xfe, 0xc3], Error::UnsupportedInstruction),
        (vec![0xe3, 0xfe, 0xc3], Error::UnsupportedInstruction),
        (vec![0xff, 0xcb, 0xc3], Error::UnsupportedInstruction),
        (vec![0x48, 0xff, 0xcc, 0xc3], Error::UnsupportedInstruction),
        // A truncated near branch.
        (
            vec![0xff, 0xcf, 0x0f, 0x85, 0xf8, 0xff],
            Error::UnsupportedInstruction,
        ),
    ] {
        assert_eq!(audited(bytes.clone()), Err(error), "{bytes:02x?}");
    }
}

#[test]
fn polled_loops_have_exact_bounded_translation_growth() {
    // Each `dec edi; jnz` (4 bytes) becomes 2 + 65 bytes at depth 0, and
    // 2 + 75 at depth 8; code without loops is unchanged (see above).
    for (count, expected) in [(1, 84), (16, 1089), (128, 8593)] {
        let mut code = Vec::new();
        for _ in 0..count {
            code.extend_from_slice(&[0xff, 0xcf, 0x75, 0xfc]);
        }
        code.push(0xc3);
        assert_eq!(audited(code), Ok(expected));
    }
    for (count, expected) in [(1, 102), (16, 1257), (128, 9881)] {
        let mut code = vec![0x48, 0x83, 0xec, 8];
        for _ in 0..count {
            code.extend_from_slice(&[0xff, 0xcf, 0x75, 0xfc]);
        }
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
        assert_eq!(audited(code), Ok(expected));
    }
    // The per-function cap still bounds the worst case: 4 KiB of polled
    // two-byte loops would need more than 32 KiB of translation.
    let mut code = Vec::new();
    for _ in 0..1023 {
        code.extend_from_slice(&[0xff, 0xcf, 0x75, 0xfc]);
    }
    code.push(0xc3);
    assert_eq!(audited(code), Err(Error::Limit));
}

#[test]
fn import_slots_get_ranked_ids_and_calls_have_exact_growth() {
    use fixture::{GOT, GOT2, TEXT, import_frame, service_function};
    use nw_exec::coordinator::ImportId;
    let (program, functions) = fixture::load(&[
        import_frame(TEXT, GOT2),
        import_frame(TEXT + 4096, GOT),
        service_function(TEXT + 2 * 4096),
    ])
    .unwrap();
    let plan = audit(&program, &functions).unwrap();
    // Ranked by slot address, not by first use; one id per slot.
    assert_eq!(plan.import_id(GuestVa(GOT)), Some(ImportId(0)));
    assert_eq!(plan.import_id(GuestVa(GOT2)), Some(ImportId(1)));
    assert_eq!(plan.import_id(GuestVa(GOT + 16)), None);
    drop(plan);
    // A plan that calls only the second slot ranks it 0.
    let only = audit(&program, &functions[..1]).unwrap();
    assert_eq!(only.import_id(GuestVa(GOT2)), Some(ImportId(0)));
    assert_eq!(only.import_id(GuestVa(GOT)), None);
    // Each import call (6 bytes) becomes 65: the site number in R10D (6),
    // the patched call (13) and the poll after it (46). Around them, the
    // prologue (8), SUB/ADD RSP (4 + 4) and the epilogue (9).
    for (count, expected) in [(1, 90), (16, 1065), (128, 8345)] {
        let mut code = vec![0x48, 0x83, 0xec, 8];
        for i in 0..count {
            let call = service_function(TEXT + 6 * i as u64);
            code.extend_from_slice(&call[4..10]);
        }
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
        assert_eq!(audited(code), Ok(expected));
    }
}
