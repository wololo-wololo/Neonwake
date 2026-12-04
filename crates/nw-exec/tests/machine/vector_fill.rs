use super::*;

#[test]
fn vector_scalar_load_zeros_all_remaining_vector_bytes() {
    for native in [false, true] {
        for memory in [false, true] {
            let code = [0xc5, 0xf9, 0x6e, if memory { 7 } else { 0xc6 }];
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.ymm.fill([0xa5; 32]);
            r.gpr[6] = 0xdead_beef_9876_5432;
            r.gpr[7] = s.base + 0x10003;
            p.write(GuestVa(r.gpr[7]), &0x9876_5432u32.to_le_bytes())
                .unwrap();
            let mut expected = r;
            expected.ymm[0] = [0; 32];
            expected.ymm[0][..4].copy_from_slice(&0x9876_5432u32.to_le_bytes());
            expected.rip += 4;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
            if memory {
                r.rip = s.base;
                r.gpr[7] = s.base + 0x40000 - 4;
                p.write(GuestVa(r.gpr[7]), &0x1234_5678u32.to_le_bytes())
                    .unwrap();
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(&r.ymm[0][..4], &0x1234_5678u32.to_le_bytes());
                assert_eq!(&r.ymm[0][4..], &[0; 28]);
                r.rip = s.base;
                r.gpr[7] = s.base + 0x40000 - 3;
                let before = r;
                assert_ne!(
                    s.machine.step(&mut p, &mut r).unwrap_err(),
                    Error::UnsupportedInstruction
                );
                assert_eq!(r, before);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_byte_shuffle_masks_indices_zeroes_selected_bytes_and_reads_old_sources() {
    for native in [false, true] {
        for destination in [0, 1, 2] {
            for memory in [false, true] {
                let code = [
                    0xc4,
                    0xe2,
                    0x71,
                    0,
                    (destination << 3) | if memory { 7 } else { 0xc2 },
                ];
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.ymm.fill([0xa5; 32]);
                r.ymm[1][..16]
                    .copy_from_slice(&std::array::from_fn::<_, 16, _>(|i| i as u8 * 13 + 1));
                let control = [
                    0, 15, 0x10, 0x1f, 0x70, 0x7f, 0x80, 0xff, 8, 7, 6, 5, 4, 3, 2, 1,
                ];
                r.ymm[2][..16].copy_from_slice(&control);
                r.gpr[7] = s.base + 0x10003;
                p.write(GuestVa(r.gpr[7]), &control).unwrap();
                let mut expected = r;
                expected.ymm[destination as usize] = [0; 32];
                for (i, c) in control.iter().enumerate() {
                    expected.ymm[destination as usize][i] = if c & 0x80 != 0 {
                        0
                    } else {
                        r.ymm[1][(c & 15) as usize]
                    };
                }
                expected.rip += 5;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
                if memory {
                    r.rip = s.base;
                    r.gpr[7] = s.base + 0x40000 - 15;
                    let before = r;
                    assert_ne!(
                        s.machine.step(&mut p, &mut r).unwrap_err(),
                        Error::UnsupportedInstruction
                    );
                    assert_eq!(r, before);
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn vector_aligned_moves_reject_misalignment_before_any_change() {
    for native in [false, true] {
        for opcode in [0x6f, 0x7f] {
            let s = setup(&[0xc5, 0xf9, opcode, 7], native, &[]);
            let mut p = s.c.enter().unwrap();
            p.write(GuestVa(s.base + 0x10000), &[0x39; 64]).unwrap();
            for offset in 0..16 {
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.ymm.fill([0xa5; 32]);
                r.gpr[7] = s.base + 0x10010 + offset;
                let before = r;
                let result = s.machine.step(&mut p, &mut r);
                if offset == 0 {
                    result.unwrap();
                    let mut expected = before;
                    expected.rip += 4;
                    if opcode == 0x6f {
                        expected.ymm[0][..16].fill(0x39);
                        expected.ymm[0][16..].fill(0);
                    }
                    assert_eq!(r, expected);
                } else {
                    assert_eq!(result, Err(Error::Range));
                    assert_eq!(r, before);
                }
            }
            let mut bytes = [0; 64];
            p.read(GuestVa(s.base + 0x10000), &mut bytes).unwrap();
            let mut expected = [0x39; 64];
            if opcode == 0x7f {
                expected[16..32].fill(0xa5);
            }
            assert_eq!(bytes, expected);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_non_temporal_stores_are_exact_aligned_and_visible_before_sfence() {
    for native in [false, true] {
        for width in [16, 32] {
            for source in 0..16u8 {
                let code = [
                    0xc4,
                    if source < 8 { 0xe1 } else { 0x61 },
                    if width == 16 { 0x79 } else { 0x7d },
                    0xe7,
                    ((source & 7) << 3) | 7,
                    0x0f,
                    0xae,
                    0xf8,
                ];
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let at = s.base + 0x10100;
                p.write(GuestVa(at - 1), &[0xa5; 34]).unwrap();
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.gpr[7] = at;
                r.ymm[source as usize] =
                    std::array::from_fn(|i| (i as u8).wrapping_mul(13).wrapping_add(1));
                let before = r;
                s.machine.step(&mut p, &mut r).unwrap();
                let mut bytes = [0; 34];
                let mut observer = s.c.enter().unwrap();
                observer.read(GuestVa(at - 1), &mut bytes).unwrap();
                observer.exit();
                assert_eq!(&bytes[1..width + 1], &before.ymm[source as usize][..width]);
                assert_eq!(bytes[0], 0xa5);
                assert!(bytes[width + 1..].iter().all(|b| *b == 0xa5));
                s.machine.step(&mut p, &mut r).unwrap();
                let mut expected = before;
                expected.rip += code.len() as u64;
                assert_eq!(r, expected);
                for address in [at + 1, s.base + 0x40000] {
                    r = before;
                    r.gpr[7] = address;
                    let unchanged = r;
                    assert!(s.machine.step(&mut p, &mut r).is_err());
                    assert_eq!(r, unchanged);
                }
                p.exit();
                close(&s);
            }
        }
    }
}
