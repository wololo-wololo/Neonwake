use nw_exec::{Error, Function, audit, fixture};
use nw_memory::{ByteRange, GuestVa, Protection};

#[test]
fn source_and_import_aliases_stay_pinned_until_plan_is_released() {
    let (program, functions) = fixture::load(&[fixture::service_function(fixture::TEXT)]).unwrap();
    let memory = program.memory();
    let data = &program.modules()[0].segments()[1];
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
