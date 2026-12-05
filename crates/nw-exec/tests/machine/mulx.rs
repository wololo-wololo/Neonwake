use super::*;

fn code(width: usize, high: u8, low: u8, source: u8, memory: bool) -> [u8; 5] {
    [
        0xc4,
        0xe2 ^ if high >= 8 { 0x80 } else { 0 } ^ if source >= 8 { 0x20 } else { 0 },
        if width == 8 { 0x80 } else { 0 } | ((!low & 15) << 3) | 3,
        0xf6,
        ((high & 7) << 3) | (source & 7) | if memory { 0 } else { 0xc0 },
    ]
}

// Shift/add oracle independent of the executor's widening multiplication.
fn halves(width: usize, left: u64, right: u64) -> (u64, u64) {
    let left = if width == 4 {
        u64::from(left as u32)
    } else {
        left
    };
    let mut product = 0u128;
    for bit in 0..width * 8 {
        if right & (1 << bit) != 0 {
            product += u128::from(left) << bit;
        }
    }
    if width == 4 {
        (u64::from((product >> 32) as u32), u64::from(product as u32))
    } else {
        ((product >> 64) as u64, product as u64)
    }
}

fn expected(before: Registers, width: usize, high: u8, low: u8, source: u64) -> Registers {
    let (hi, lo) = halves(width, before.gpr[2], source);
    let mut after = before;
    for (index, value) in after.gpr.iter_mut().enumerate() {
        if index == usize::from(high) {
            *value = hi; // Equal destinations retain the high half.
        } else if index == usize::from(low) {
            *value = lo;
        }
    }
    after.rip += 5;
    after
}

#[test]
fn mulx_register_products_widths_aliases_and_flags() {
    let values = [
        0,
        1,
        2,
        u32::MAX.into(),
        1 << 32,
        1 << 63,
        u64::MAX,
        0xdead_beef_0123_4567,
    ];
    for native in [false, true] {
        for width in [4, 8] {
            for (high, low, source) in [
                (0, 1, 3),
                (8, 9, 15),
                (0, 0, 3),
                (0, 1, 0),
                (0, 1, 1),
                (2, 0, 3),
                (0, 2, 3),
                (2, 2, 2),
                (15, 15, 15),
                (0, 1, 2),
            ] {
                let s = setup(&code(width, high, low, source, false), native, &[]);
                let mut p = s.c.enter().unwrap();
                for left in values {
                    for right in values {
                        for flags in [2, 0x0020_0fd7] {
                            let mut r = Registers {
                                rip: s.base,
                                flags,
                                ..Default::default()
                            };
                            r.gpr.fill(0xface_b00c_dead_beef);
                            r.gpr[2] = left;
                            r.gpr[usize::from(source)] = right;
                            let want = expected(r, width, high, low, r.gpr[usize::from(source)]);
                            s.machine.step(&mut p, &mut r).unwrap();
                            assert_eq!(
                                r, want,
                                "width={width} high={high} low={low} source={source}"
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
fn mulx_memory_aliases_exact_reads_and_fault_atomicity() {
    for native in [false, true] {
        for width in [4, 8] {
            // Destinations alias the address base and the implicit source.
            for (high, low, base) in [(7, 2, 7), (2, 7, 7), (2, 2, 2)] {
                let s = setup(&code(width, high, low, base, true), native, &[]);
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
                        r.gpr.fill(u64::MAX);
                        r.gpr[usize::from(base)] = address;
                        let want = expected(r, width, high, low, source);
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, want);
                        let mut bytes = [0; 8];
                        p.read(GuestVa(address), &mut bytes[..width]).unwrap();
                        assert_eq!(&bytes[..width], &source.to_le_bytes()[..width]);
                    }
                }
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xfd7,
                    ..Default::default()
                };
                r.gpr[2] = u64::MAX;
                r.gpr[usize::from(base)] = s.base; // Readonly code is a valid source.
                let mut bytes = [0; 8];
                p.read(GuestVa(s.base), &mut bytes[..width]).unwrap();
                let want = expected(r, width, high, low, u64::from_le_bytes(bytes));
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, want);
                for address in [s.base + 0x40000 - 1, s.base + 0x40000, 1 << 48, u64::MAX] {
                    let mut r = Registers {
                        rip: s.base,
                        flags: 0x0020_0fd7,
                        ..Default::default()
                    };
                    r.gpr.fill(u64::MAX);
                    r.gpr[usize::from(base)] = address;
                    let before = r;
                    assert!(s.machine.step(&mut p, &mut r).is_err());
                    assert_eq!(r, before);
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn mulx_invalid_prefix_length_and_truncation_preserve_state() {
    for native in [false, true] {
        for width in [4, 8] {
            let full = code(width, 0, 1, 3, false);
            let mut long = full;
            long[2] |= 4; // VEX.L must be zero.
            let mut locked = vec![0xf0];
            locked.extend(full);
            let mut operand_size = vec![0x66];
            operand_size.extend(full);
            for bytes in [locked, operand_size, long.to_vec(), full[..4].to_vec()] {
                let s = setup(&bytes, native, &[]);
                let mut p = s.c.enter().unwrap();
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xfd7,
                    ..Default::default()
                };
                r.gpr.fill(u64::MAX);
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
