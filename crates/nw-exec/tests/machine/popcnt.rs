use super::*;

fn encoding(width: usize, extended: bool, operand: u8) -> Vec<u8> {
    let mut code = vec![0xf3];
    if width == 2 {
        code.push(0x66);
    }
    if extended || width == 8 {
        code.push(0x40 | if extended { 5 } else { 0 } | if width == 8 { 8 } else { 0 });
    }
    code.extend_from_slice(&[0x0f, 0xb8, operand]);
    code
}

// Independent bit-by-bit oracle; source high bits must not contribute.
fn expected(before: Registers, width: usize, dst: usize, source: u64, length: usize) -> Registers {
    let count: u64 = (0..width * 8).map(|bit| (source >> bit) & 1).sum();
    let mut after = before;
    after.gpr[dst] = if width == 2 {
        (before.gpr[dst] & !0xffff) | count
    } else {
        count
    };
    after.flags = (before.flags & !0x8d5) | if count == 0 { 0x40 } else { 0 };
    after.rip += length as u64;
    after
}

#[test]
fn popcnt_register_widths_aliases_extended_registers_and_flags() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            for extended in [false, true] {
                for alias in [false, true] {
                    let code = encoding(width, extended, if alias { 0xc0 } else { 0xc1 });
                    let s = setup(&code, native, &[]);
                    let mut p = s.c.enter().unwrap();
                    let dst = if extended { 8 } else { 0 };
                    let src = dst + usize::from(!alias);
                    // Counts 0..64, each bit position, and mixed patterns.
                    let mut values =
                        vec![0, u64::MAX, 0xdead_beef_0123_4567, 0x5555_aaaa_5555_aaaa];
                    for bit in 0..64 {
                        values.extend([1u64 << bit, u64::MAX >> bit]);
                    }
                    for source in values {
                        for flags in [2, 0x0020_0fd7] {
                            let mut r = Registers {
                                rip: s.base,
                                flags,
                                ..Default::default()
                            };
                            r.gpr.fill(0xface_b00c_dead_beef);
                            r.gpr[src] = source;
                            let want = expected(r, width, dst, source, code.len());
                            s.machine.step(&mut p, &mut r).unwrap();
                            assert_eq!(
                                r, want,
                                "width={width} extended={extended} alias={alias} source={source:x}"
                            );
                        }
                    }
                    p.exit();
                    close(&s);
                }
            }
        }
    }
}

#[test]
fn popcnt_memory_aliases_exact_width_and_fault_atomicity() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            // rdi is both destination and address base: the source uses old rdi.
            let code = encoding(width, false, 0x3f);
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for offset in [1, 0x10000 - width] {
                let source = 0xfedc_ba98_7654_3210u64;
                let at = s.base + 0x10000 + offset as u64;
                p.write(GuestVa(at), &source.to_le_bytes()[..width])
                    .unwrap();
                for address in [at, at + 0x20000] {
                    let mut r = Registers {
                        rip: s.base,
                        flags: 0x0020_0fd7,
                        ..Default::default()
                    };
                    r.gpr.fill(0xfeed_face_cafe_beef);
                    r.gpr[7] = address;
                    let want = expected(r, width, 7, source, code.len());
                    s.machine.step(&mut p, &mut r).unwrap();
                    assert_eq!(r, want);
                    let mut bytes = [0; 8];
                    p.read(GuestVa(address), &mut bytes[..width]).unwrap();
                    assert_eq!(&bytes[..width], &source.to_le_bytes()[..width]);
                }
            }
            // Read-only code is a valid source.
            let mut r = Registers {
                rip: s.base,
                flags: 0xfd7,
                ..Default::default()
            };
            r.gpr[7] = s.base;
            let mut bytes = [0; 8];
            p.read(GuestVa(s.base), &mut bytes[..width]).unwrap();
            let want = expected(r, width, 7, u64::from_le_bytes(bytes), code.len());
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, want);
            for address in [s.base + 0x40000 - 1, s.base + 0x40000, 1 << 48, u64::MAX] {
                let mut r = Registers {
                    rip: s.base,
                    flags: 0x0020_0fd7,
                    ..Default::default()
                };
                r.gpr.fill(u64::MAX);
                r.gpr[7] = address;
                let before = r;
                assert!(s.machine.step(&mut p, &mut r).is_err());
                assert_eq!(r, before);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn popcnt_invalid_lock_and_truncated_encodings_preserve_state() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            let mut locked = vec![0xf0];
            locked.extend(encoding(width, false, 0xc1));
            let full = encoding(width, false, 0xc1);
            for code in [
                locked,
                full[..full.len() - 1].to_vec(),
                vec![0x0f, 0xb8, 0xc1],
            ] {
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xfd7,
                    ..Default::default()
                };
                r.gpr.fill(0xface_b00c_dead_beef);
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
