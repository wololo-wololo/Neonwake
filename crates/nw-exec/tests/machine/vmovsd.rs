use super::{vector::registers, *};

const VALUES: [u64; 8] = [
    0,
    1,
    1 << 63,
    0x7ff0_0000_0000_0000,
    0x7ff0_0000_0000_0001,
    0x7ff8_1234_5678_9abc,
    u64::MAX,
    0x0123_4567_89ab_cdef,
];

fn code(opcode: u8, reg: u8, rm: u8, upper: u8, controls: u8, memory: bool) -> [u8; 5] {
    [
        0xc4,
        0xe1 ^ if reg >= 8 { 0x80 } else { 0 } ^ if rm >= 8 { 0x20 } else { 0 },
        ((!upper & 15) << 3) | 3 | controls,
        opcode,
        ((reg & 7) << 3) | (rm & 7) | if memory { 0 } else { 0xc0 },
    ]
}

#[test]
fn vmovsd_register_merges_all_aliases_encodings_and_ignored_bits() {
    for native in [false, true] {
        for opcode in [0x10, 0x11] {
            for controls in [0, 4, 0x80, 0x84] {
                // LIG and WIG
                let mut bytes = Vec::new();
                for dst in 0..16 {
                    for upper in 0..16 {
                        for lower in 0..16 {
                            let (reg, rm) = if opcode == 0x10 {
                                (dst, lower)
                            } else {
                                (lower, dst)
                            };
                            bytes.extend(code(opcode, reg, rm, upper, controls, false));
                        }
                    }
                }
                let s = setup(&bytes, native, &[]);
                let mut p = s.c.enter().unwrap();
                for dst in 0..16 {
                    for upper in 0..16 {
                        for lower in 0..16 {
                            let mut r = registers(&s);
                            for (i, xmm) in r.ymm.iter_mut().enumerate() {
                                xmm[..8].copy_from_slice(&VALUES[i % 8].to_le_bytes());
                            }
                            r.gpr.fill(u64::MAX);
                            r.flags = if dst & 1 == 0 { 2 } else { 0x0020_0fd7 };
                            r.rip += ((dst * 256 + upper * 16 + lower) * 5) as u64;
                            let mut want = r;
                            want.ymm[dst] = std::array::from_fn(|i| match i {
                                0..8 => r.ymm[lower][i],
                                8..16 => r.ymm[upper][i],
                                _ => 0,
                            });
                            want.rip += 5;
                            s.machine.step(&mut p, &mut r).unwrap();
                            assert_eq!(
                                r, want,
                                "opcode={opcode:x} dst={dst} upper={upper} lower={lower}"
                            );
                        }
                    }
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn vmovsd_memory_transfers_exact_bits_and_eight_bytes() {
    for native in [false, true] {
        for opcode in [0x10, 0x11] {
            for controls in [0, 4, 0x80, 0x84] {
                let bytes: Vec<_> = (0..16)
                    .flat_map(|xmm| code(opcode, xmm, 7, 0, controls, true))
                    .collect();
                let s = setup(&bytes, native, &[]);
                let mut p = s.c.enter().unwrap();
                for xmm in 0..16 {
                    for at in [s.base + 0x10001, s.base + 0x10ffd, s.base + 0x3fff8] {
                        let value = VALUES[xmm % 8].to_le_bytes();
                        p.write(GuestVa(at - 1), &[0xa5; 9]).unwrap();
                        let has_after = at != s.base + 0x3fff8;
                        if has_after {
                            p.write(GuestVa(at + 8), &[0x69]).unwrap();
                        }
                        if opcode == 0x10 {
                            p.write(GuestVa(at), &value).unwrap();
                        }
                        let mut r = registers(&s);
                        r.rip += xmm as u64 * 5;
                        r.gpr[7] = at;
                        if opcode == 0x11 {
                            r.ymm[xmm][..8].copy_from_slice(&value);
                        }
                        let mut want = r;
                        if opcode == 0x10 {
                            want.ymm[xmm] = [0; 32];
                            want.ymm[xmm][..8].copy_from_slice(&value);
                        }
                        want.rip += 5;
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, want);
                        let alias = if has_after {
                            at + 0x20000
                        } else {
                            at - 0x20000
                        };
                        let mut actual = [0; 9];
                        p.read(GuestVa(alias - 1), &mut actual).unwrap();
                        assert_eq!(actual[0], 0xa5);
                        assert_eq!(actual[1..], value);
                        if has_after {
                            let mut after = [0];
                            p.read(GuestVa(alias + 8), &mut after).unwrap();
                            assert_eq!(after, [0x69]);
                        }
                    }
                }
                if opcode == 0x10 {
                    let mut r = registers(&s);
                    r.gpr[7] = s.base; // Readonly code is a valid source.
                    let mut want = r;
                    want.ymm[0] = [0; 32];
                    p.read(GuestVa(s.base), &mut want.ymm[0][..8]).unwrap();
                    want.rip += 5;
                    s.machine.step(&mut p, &mut r).unwrap();
                    assert_eq!(r, want);
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn vmovsd_failed_reads_and_writes_preserve_state_and_memory() {
    for native in [false, true] {
        for opcode in [0x10, 0x11] {
            let bytes = code(opcode, 9, 7, 0, 0, true);
            let s = setup(&bytes, native, &[]);
            let mut p = s.c.enter().unwrap();
            p.write(GuestVa(s.stack - 8), &[0xa5; 8]).unwrap();
            p.write(GuestVa(s.stack), &[0x96; 8]).unwrap();
            p.write(GuestVa(s.base + 0x3fff8), &[0xa5; 8]).unwrap();
            let mut addresses = vec![
                s.stack - 4,
                s.base + 0x40000,
                s.base + 0x3fffc,
                (1 << 47) - 4,
                u64::MAX - 3,
            ];
            if opcode == 0x11 {
                addresses.push(s.base);
            }
            for address in addresses {
                let mut r = registers(&s);
                r.gpr[7] = address;
                let before = r;
                assert!(s.machine.step(&mut p, &mut r).is_err());
                assert_eq!(r, before);
                for (at, value) in [
                    (s.stack - 8, 0xa5),
                    (s.stack, 0x96),
                    (s.base + 0x1fff8, 0xa5),
                ] {
                    let mut actual = [0; 8];
                    p.read(GuestVa(at), &mut actual).unwrap();
                    assert_eq!(actual, [value; 8]);
                }
                let mut actual = [0; 5];
                p.read(GuestVa(s.base), &mut actual).unwrap();
                assert_eq!(actual, bytes);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vmovsd_invalid_memory_vvvv_prefixes_truncation_and_unqualified_forms_refuse() {
    for native in [false, true] {
        for opcode in [0x10, 0x11] {
            let valid = code(opcode, 0, 7, 0, 0, true);
            let reserved = code(opcode, 0, 7, 1, 0, true);
            let mut locked = vec![0xf0];
            locked.extend(valid);
            let mut legacy_prefix = vec![0x66];
            legacy_prefix.extend(valid);
            for bytes in [
                reserved.to_vec(),
                locked,
                legacy_prefix,
                valid[..4].to_vec(),
                vec![0xf2, 0x0f, opcode, 0xc1], // Legacy SSE MOVSD stays unqualified.
                vec![0x62, 0xf1, 0xff, 0x08, opcode, 0xc1], // EVEX stays unqualified.
            ] {
                let s = setup(&bytes, native, &[]);
                let mut p = s.c.enter().unwrap();
                let mut r = registers(&s);
                let before = r;
                assert_eq!(
                    s.machine.step(&mut p, &mut r),
                    Err(Error::UnsupportedInstruction)
                );
                assert_eq!(r, before);
                p.exit();
                close(&s);
            }
        }
    }
}
