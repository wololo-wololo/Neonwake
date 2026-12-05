use super::*;
#[test]
fn vector_byte_compare_and_ptest_cover_flags_aliases_and_both_widths() {
    for native in [false, true] {
        for width in [16, 32] {
            for test in [false, true] {
                for alias in [false, true] {
                    let code = if test {
                        vec![
                            0xc4,
                            0xe2,
                            if width == 16 { 0x79 } else { 0x7d },
                            0x17,
                            if alias { 0xc0 } else { 0xc1 },
                        ]
                    } else {
                        vec![
                            0xc5,
                            if width == 16 { 0xe9 } else { 0xed },
                            0x74,
                            if alias { 0xc0 } else { 0xc1 },
                        ]
                    };
                    let s = setup(&code, native, &[]);
                    let mut p = s.c.enter().unwrap();
                    for (left, right) in [
                        (0, 0),
                        (0, 255),
                        (255, 0),
                        (255, 255),
                        (0x55, 0xaa),
                        (0x0f, 0x33),
                    ] {
                        let mut r = Registers {
                            rip: s.base,
                            flags: 0xcd7,
                            ..Default::default()
                        };
                        r.ymm.fill([0xa5; 32]);
                        r.ymm[0][..width].fill(left);
                        r.ymm[1][..width].fill(right);
                        r.ymm[2][..width].fill(left);
                        let before = r;
                        let second = before.ymm[usize::from(!alias)];
                        let mut expected = before;
                        if test {
                            let mut and = 0;
                            let mut and_not = 0;
                            for (i, &byte) in second.iter().enumerate().take(width) {
                                and |= before.ymm[0][i] & byte;
                                and_not |= !before.ymm[0][i] & byte;
                            }
                            expected.flags = (before.flags & !0x8d5)
                                | u64::from(and_not == 0)
                                | (u64::from(and == 0) << 6);
                        } else {
                            expected.ymm[0] = [0; 32];
                            for (i, &byte) in second.iter().enumerate().take(width) {
                                expected.ymm[0][i] = if before.ymm[2][i] == byte { 255 } else { 0 };
                            }
                        }
                        expected.rip += code.len() as u64;
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, expected);
                    }
                    p.exit();
                    close(&s);
                }
            }
        }
    }
}
#[test]
fn vector_compare_test_memory_faults_preserve_flags_and_registers() {
    for native in [false, true] {
        for width in [16, 32] {
            for test in [false, true] {
                let code = if test {
                    vec![0xc4, 0xe2, if width == 16 { 0x79 } else { 0x7d }, 0x17, 7]
                } else {
                    vec![0xc5, if width == 16 { 0xe9 } else { 0xed }, 0x74, 7]
                };
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                for at in [
                    s.base + 0x10001,
                    s.base + 0x11000 - 1,
                    s.base + 0x40000 - width as u64,
                ] {
                    p.write(GuestVa(at), &[0x55; 32][..width]).unwrap();
                    let mut r = Registers {
                        rip: s.base,
                        flags: 0xcd7,
                        ..Default::default()
                    };
                    r.ymm.fill([0x55; 32]);
                    r.gpr[7] = at;
                    let mut expected = r;
                    if test {
                        expected.flags = (r.flags & !0x8d5) | 1;
                    } else {
                        expected.ymm[0] = [0; 32];
                        expected.ymm[0][..width].fill(255);
                    }
                    expected.rip += code.len() as u64;
                    s.machine.step(&mut p, &mut r).unwrap();
                    assert_eq!(r, expected);
                }
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.gpr[7] = s.base + 0x40000 - 1;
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
}

#[test]
fn vector_comparison_uses_each_lane_and_ptest_includes_last_byte() {
    for native in [false, true] {
        let code = [0xc5, 0xed, 0x74, 0xc1];
        let s = setup(&code, native, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = Registers {
            rip: s.base,
            ..Default::default()
        };
        r.ymm[1] = std::array::from_fn(|i| i as u8 + 1);
        r.ymm[2] = r.ymm[1];
        for i in (0..32).step_by(2) {
            r.ymm[2][i] ^= 255;
        }
        let mut expected = r;
        expected.ymm[0] = std::array::from_fn(|i| if i % 2 == 1 { 255 } else { 0 });
        expected.rip += 4;
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r, expected);
        p.exit();
        close(&s);
        let s = setup(&[0xc4, 0xe2, 0x7d, 0x17, 0xc1], native, &[]);
        let mut p = s.c.enter().unwrap();
        for (a, b, flags) in [(0, 1, 0x40), (1, 1, 1), (1, 0, 0x41)] {
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.ymm[0][31] = a;
            r.ymm[1][31] = b;
            let mut expected = r;
            expected.flags = (r.flags & !0x8d5) | flags;
            expected.rip += 5;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
        }
        p.exit();
        close(&s);
    }
}
#[test]
fn vector_string_index_implicit_termination_polarity_and_scan_direction() {
    for native in [false, true] {
        // Equal-each, masked negative: self comparison locates its first null.
        for len in 0..=16 {
            for high in [false, true] {
                let code = [
                    0xc4,
                    0xe3,
                    0x79,
                    0x63,
                    0xc0,
                    0x38 | if high { 64 } else { 0 },
                ];
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.ymm[0].fill(0xa5);
                r.ymm[0][len..16].fill(0);
                r.gpr[1] = u64::MAX;
                let mut expected = r;
                expected.gpr[1] = if len == 16 {
                    16
                } else if high {
                    15
                } else {
                    len as u64
                };
                expected.flags = (r.flags & !0x8d5)
                    | if len < 16 { 0xc1 } else { 0 }
                    | if len == 0 { 0x800 } else { 0 };
                expected.rip += 6;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
                p.exit();
                close(&s);
            }
        }
        // Equal-any: matches positions 1 and 3, with input terminators at 2/4.
        for control in [0u8, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80] {
            let code = [0xc4, 0xe3, 0x79, 0x63, 0xc1, control];
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.ymm[0][..2].copy_from_slice(b"ab");
            r.ymm[1][..4].copy_from_slice(b"xayb");
            let mut expected = r;
            let mask = match control & 0x30 {
                0x10 => 0xfff5u16,
                0x30 => 5,
                _ => 10,
            };
            expected.gpr[1] = if control & 64 != 0 {
                u64::from(15 - mask.leading_zeros())
            } else {
                u64::from(mask.trailing_zeros())
            };
            expected.flags = (r.flags & !0x8d5) | 0xc1 | if mask & 1 != 0 { 0x800 } else { 0 };
            expected.rip += 6;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
            p.exit();
            close(&s);
        }
    }
}
#[test]
fn vector_string_index_exact_memory_and_refused_modes_leave_state_intact() {
    for native in [false, true] {
        let code = [0xc4, 0xe3, 0x79, 0x63, 7, 0];
        let s = setup(&code, native, &[]);
        let mut p = s.c.enter().unwrap();
        for address in [s.base + 0x10001, s.base + 0x40000 - 16] {
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.ymm[0][0] = b'z';
            r.gpr[7] = address;
            r.gpr[1] = u64::MAX;
            let mut data = [b'a'; 16];
            data[15] = b'z';
            p.write(GuestVa(address), &data).unwrap();
            let mut expected = r;
            expected.rip += 6;
            expected.gpr[1] = 15;
            expected.flags = (r.flags & !0x8d5) | 0x81;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
        }
        let mut r = Registers {
            rip: s.base,
            flags: 0xcd7,
            ..Default::default()
        };
        r.gpr[7] = s.base + 0x40000 - 15;
        let before = r;
        assert!(matches!(
            s.machine.step(&mut p, &mut r),
            Err(Error::Memory(_))
        ));
        assert_eq!(r, before);
        p.exit();
        close(&s);
        for control in [1, 2, 4, 12] {
            let s = setup(&[0xc4, 0xe3, 0x79, 0x63, 7, control], native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            let before = r;
            assert_eq!(
                s.machine.step(&mut p, &mut r),
                Err(Error::UnsupportedProfile)
            );
            assert_eq!(r, before);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_string_index_masks_by_second_length_and_ignores_bytes_after_null() {
    for native in [false, true] {
        for high in [false, true] {
            let code = [0xc4, 0xe3, 0x79, 0x63, 0xc1, if high { 0x78 } else { 0x38 }];
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.ymm[0].fill(b'Q');
            r.ymm[0][..2].copy_from_slice(b"a\0");
            r.ymm[1].fill(b'P');
            r.ymm[1][..4].copy_from_slice(b"aQQ\0");
            r.gpr[1] = u64::MAX;
            let mut expected = r;
            // Equal-each before polarity: bit 0 and bits 3..15; XOR bits 0..2.
            expected.gpr[1] = if high { 15 } else { 1 };
            expected.flags = (r.flags & !0x8d5) | 0xc1;
            expected.rip += 6;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
            p.exit();
            close(&s);
        }
    }
}
