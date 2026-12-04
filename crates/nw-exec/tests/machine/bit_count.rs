use super::*;

#[test]
fn lzcnt_register_widths_aliases_counts_and_defined_flags() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            for alias in [false, true] {
                let mut code = vec![0xf3];
                if width == 2 {
                    code.push(0x66);
                }
                if width == 8 {
                    code.push(0x48);
                }
                code.extend_from_slice(&[0x0f, 0xbd, if alias { 0xc0 } else { 0xc1 }]);
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let bits = width * 8;
                for bit in 0..=bits {
                    let value = if bit == bits { 0 } else { 1u64 << bit };
                    for flags in [2, 0xcd7] {
                        let mut r = Registers {
                            rip: s.base,
                            flags,
                            ..Default::default()
                        };
                        r.gpr.fill(u64::MAX);
                        r.gpr[usize::from(!alias)] = value;
                        let before = r;
                        let count = if value == 0 { bits } else { bits - bit - 1 } as u64;
                        s.machine.step(&mut p, &mut r).unwrap();
                        let mut expected = before;
                        expected.gpr[0] = if width == 2 {
                            (before.gpr[0] & !0xffff) | count
                        } else {
                            count
                        };
                        expected.rip += code.len() as u64;
                        // OF/SF/AF/PF are undefined; the model deterministically preserves them.
                        expected.flags =
                            (flags & !0x41) | u64::from(value == 0) | (u64::from(count == 0) << 6);
                        assert_eq!(r, expected, "width={width} bit={bit} alias={alias}");
                    }
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn lzcnt_memory_source_fault_preserves_all_registers() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            let mut code = vec![0xf3];
            if width == 2 {
                code.push(0x66);
            }
            if width == 8 {
                code.push(0x48);
            }
            code.extend_from_slice(&[0x0f, 0xbd, 7]); // destination rax, source [rdi]
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.gpr[7] = s.base + 0x10001;
            p.write(GuestVa(r.gpr[7]), &1u64.to_le_bytes()).unwrap();
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r.gpr[0], width as u64 * 8 - 1);
            r.rip = s.base;
            r.gpr[7] = s.base + 0x40000 - 1; // source crosses into a hole
            let before = r;
            let error = s.machine.step(&mut p, &mut r).unwrap_err();
            assert_ne!(error, Error::UnsupportedInstruction);
            assert_eq!(r, before);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn bit_test_register_offsets_wrap_and_only_change_carry() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            for immediate in [false, true] {
                let prefix: Vec<u8> = if width == 2 {
                    vec![0x66]
                } else if width == 8 {
                    vec![0x48]
                } else {
                    vec![]
                };
                let mut code = prefix;
                code.extend_from_slice(if immediate {
                    &[0x0f, 0xba, 0xe6, 0xff]
                } else {
                    &[0x0f, 0xa3, 0xd6]
                });
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                for bit in 0..width * 8 {
                    for offset in 0..256u64 {
                        let mut r = Registers {
                            rip: s.base,
                            flags: 0xcd7,
                            ..Default::default()
                        };
                        r.gpr[6] = 1 << bit;
                        r.gpr[2] = offset;
                        let mut expected = r;
                        let selected = if immediate { 255 } else { offset } % (width as u64 * 8);
                        expected.flags = (r.flags & !1) | u64::from(selected == bit as u64);
                        expected.rip += code.len() as u64;
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, expected);
                    }
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn accumulator_and_dividend_sign_extension_preserve_other_state() {
    for native in [false, true] {
        for (code, from, to, high) in [
            (&[0x66, 0x98][..], 1, 2, false),
            (&[0x98][..], 2, 4, false),
            (&[0x48, 0x98][..], 4, 8, false),
            (&[0x66, 0x99][..], 2, 2, true),
            (&[0x99][..], 4, 4, true),
            (&[0x48, 0x99][..], 8, 8, true),
        ] {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let sign = 1u64 << (from * 8 - 1);
            let mask = u64::MAX >> (64 - from * 8);
            for low in [0, 1, sign - 1, sign, mask] {
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.gpr.fill(0xface_b00c_dead_beef);
                r.gpr[0] = (r.gpr[0] & !mask) | low;
                let mut expected = r;
                let extended = if low & sign != 0 { low | !mask } else { low };
                let value = if high {
                    if low & sign != 0 { u64::MAX } else { 0 }
                } else {
                    extended
                };
                let dst = if high { 2 } else { 0 };
                expected.gpr[dst] = match to {
                    2 => (r.gpr[dst] & !0xffff) | (value & 0xffff),
                    4 => value & 0xffff_ffff,
                    _ => value,
                };
                expected.rip += code.len() as u64;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
            }
            p.exit();
            close(&s);
        }
    }
}
