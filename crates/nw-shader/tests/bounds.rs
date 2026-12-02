use nw_shader::{
    Error, Instructions, MAX_CODE_BYTES, Opcode, Operand, code_words, decode_instruction,
};

#[test]
fn linear_walk_retains_offsets_and_literals() {
    let words = [0xbe80_03ff, 0x1234_5678, 0xbf81_0000, 0xbe81_0300];
    let instructions = Instructions::new(&words)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        instructions.iter().map(|i| i.pc).collect::<Vec<_>>(),
        [0, 8, 12]
    );
    assert_eq!(instructions[0].opcode, Opcode::SMovB32);
    assert_eq!(instructions[0].sources, [Operand::literal(0x1234_5678)]);
    assert_eq!(instructions[1].opcode, Opcode::SEndpgm);
    assert_eq!(instructions[2].destinations, [Operand::scalar(1)]);
}

#[test]
fn truncated_encodings_and_literals_fail_at_their_instruction() {
    for words in [
        vec![0xbe80_03ff],
        vec![0xd541_0007],
        vec![0xd541_0007, 0x007c_3aff],
        vec![0xf080_0f0a, 0x0082_0004],
    ] {
        assert!(decode_instruction(0, &words).is_err(), "{words:x?}");
    }
    let words = [0xbf81_0000, 0xbe80_03ff];
    let mut walk = Instructions::new(&words).unwrap();
    assert!(walk.next().unwrap().is_ok());
    assert!(matches!(
        walk.next(),
        Some(Err(Error::Instruction { pc: 4, .. }))
    ));
    assert!(walk.next().is_none());
    assert!(walk.next().is_none());
}

#[test]
fn unknown_raw_opcodes_are_not_successful_decodes() {
    assert!(matches!(
        decode_instruction(12, &[0xd5ff_0000, 0]),
        Err(Error::UnsupportedOpcode { pc: 12, .. })
    ));
    assert!(decode_instruction(0, &[]).is_err());
    assert!(decode_instruction(0, &[0xbfff_0000]).is_err());
    assert_eq!(
        decode_instruction(u32::MAX - 3, &[0xbf81_0000]),
        Err(Error::PcOverflow)
    );
}

#[test]
fn byte_order_and_input_limits_are_explicit() {
    assert_eq!(code_words(&[0, 0, 0x81, 0xbf]).unwrap(), [0xbf81_0000]);
    assert_eq!(code_words(&[]), Err(Error::Empty));
    assert_eq!(code_words(&[0; 3]), Err(Error::UnalignedBytes));
    assert_eq!(
        code_words(&vec![0; MAX_CODE_BYTES + 4]),
        Err(Error::TooLarge)
    );
    assert!(matches!(Instructions::new(&[]), Err(Error::Empty)));
    assert!(Instructions::new(&vec![0; MAX_CODE_BYTES / 4]).is_ok());
    assert!(matches!(
        Instructions::new(&vec![0; MAX_CODE_BYTES / 4 + 1]),
        Err(Error::TooLarge)
    ));
}

#[test]
fn arbitrary_words_and_truncations_never_panic() {
    // Deterministic adversarial sampling, not an exhaustive ISA proof or a fuzzer.
    let mut seed = 0x1234_5678u32;
    for _ in 0..20_000 {
        let words: [u32; 6] = std::array::from_fn(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        });
        for size in 0..=words.len() {
            if let Ok(instruction) = decode_instruction(0, &words[..size]) {
                assert!(!instruction.words.is_empty());
                assert!(instruction.words.len() <= size);
                assert!(!instruction.opcode.is_raw());
            }
        }
    }
}
