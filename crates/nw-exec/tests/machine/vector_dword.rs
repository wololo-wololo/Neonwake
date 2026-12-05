use super::*;
#[test]
fn dword_add_wraps_each_lane_and_shuffle_stays_within_128_bit_lanes() {
    for native in [false, true] {
        for width in [16, 32] {
            for shuffle in [false, true] {
                for alias in [false, true] {
                    for imm in 0..=255u8 {
                        if !shuffle && imm != 0 {
                            continue;
                        }
                        let mut code = vec![
                            0xc5,
                            if shuffle {
                                if width == 16 { 0xf9 } else { 0xfd }
                            } else if width == 16 {
                                0xf1
                            } else {
                                0xf5
                            },
                            if shuffle { 0x70 } else { 0xfe },
                            if alias { 0xc0 } else { 0xc2 },
                        ];
                        if shuffle {
                            code.push(imm);
                        }
                        let s = setup(&code, native, &[]);
                        let mut p = s.c.enter().unwrap();
                        let mut r = Registers {
                            rip: s.base,
                            flags: 0xcd7,
                            ..Default::default()
                        };
                        r.ymm.fill([0xa5; 32]);
                        for i in 0..8 {
                            for reg in [0, 1, 2] {
                                let n = if reg == 1 {
                                    u32::MAX - i as u32
                                } else {
                                    10 + reg as u32 * 100 + i as u32 * 17
                                };
                                r.ymm[reg][i * 4..i * 4 + 4].copy_from_slice(&n.to_le_bytes());
                            }
                        }
                        let before = r;
                        let src = before.ymm[if alias { 0 } else { 2 }];
                        let mut expected = before;
                        expected.ymm[0] = [0; 32];
                        for i in 0..width / 4 {
                            let value = if shuffle {
                                let j = i / 4 * 4 + usize::from((imm >> ((i % 4) * 2)) & 3);
                                u32::from_le_bytes(src[j * 4..j * 4 + 4].try_into().unwrap())
                            } else {
                                let a = u32::from_le_bytes(
                                    before.ymm[1][i * 4..i * 4 + 4].try_into().unwrap(),
                                );
                                let b =
                                    u32::from_le_bytes(src[i * 4..i * 4 + 4].try_into().unwrap());
                                (u64::from(a) + u64::from(b)) as u32
                            };
                            expected.ymm[0][i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
                        }
                        expected.rip += code.len() as u64;
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, expected);
                        p.exit();
                        close(&s);
                    }
                }
            }
        }
    }
}
#[test]
fn dword_move_zero_extends_gprs_and_stores_only_four_bytes() {
    for native in [false, true] {
        for memory in [false, true] {
            let code = [0xc5, 0xf9, 0x7e, if memory { 7 } else { 0xc1 }];
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.gpr[1] = u64::MAX;
            r.gpr[7] = s.base + 0x10001;
            r.ymm[0] = std::array::from_fn(|i| i as u8 + 1);
            p.write(GuestVa(r.gpr[7] - 1), &[0xa5; 6]).unwrap();
            let mut expected = r;
            if !memory {
                expected.gpr[1] = 0x04030201;
            }
            expected.rip += 4;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
            if memory {
                let mut data = [0; 6];
                p.read(GuestVa(r.gpr[7] - 1), &mut data).unwrap();
                assert_eq!(data, [0xa5, 1, 2, 3, 4, 0xa5]);
            }
            p.exit();
            close(&s);
        }
    }
}
#[test]
fn dword_memory_forms_do_not_commit_on_incomplete_access() {
    for native in [false, true] {
        for code in [
            &[0xc5, 0xf1, 0xfe, 7][..],
            &[0xc5, 0xf5, 0xfe, 7],
            &[0xc5, 0xf9, 0x70, 7, 0x1b],
            &[0xc5, 0xfd, 0x70, 7, 0x1b],
            &[0xc5, 0xf9, 0x7e, 7],
        ] {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.gpr[7] = s.base + 0x40000 - 1;
            r.ymm.fill([0xa5; 32]);
            let before = r;
            assert!(matches!(
                s.machine.step(&mut p, &mut r),
                Err(Error::Memory(_))
            ));
            assert_eq!(r, before);
            p.exit();
            close(&s);
        }
    }
}
