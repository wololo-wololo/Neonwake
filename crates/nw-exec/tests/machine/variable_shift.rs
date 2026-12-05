use super::*;
fn code(width: usize, kind: u8, dst: u8, src: u8, count: u8, memory: bool) -> [u8; 5] {
    [
        0xc4,
        0xe2 ^ if dst >= 8 { 0x80 } else { 0 } ^ if src >= 8 && !memory { 0x20 } else { 0 },
        if width == 8 { 0x80 } else { 0 } | ((!count & 15) << 3) | kind,
        0xf7,
        ((dst & 7) << 3) | if memory { 7 } else { 0xc0 | (src & 7) },
    ]
}
#[test]
fn variable_shifts_mask_counts_preserve_flags_and_read_aliased_sources() {
    for native in [false, true] {
        for width in [4, 8] {
            for kind in [1, 2, 3] {
                for (dst, src, cnt) in [
                    (0, 1, 2),
                    (15, 8, 9),
                    (0, 0, 1),
                    (8, 9, 8),
                    (3, 2, 2),
                    (15, 15, 15),
                ] {
                    let code = code(width, kind, dst, src, cnt, false);
                    let s = setup(&code, native, &[]);
                    let mut p = s.c.enter().unwrap();
                    for count in [0, 1, 31, 32, 63, 64, 127, u64::MAX] {
                        for source in [0, 1, 0x8000_0000, 0x8000_0000_0000_0001, u64::MAX] {
                            let mut r = Registers {
                                rip: s.base,
                                flags: 0xcd7,
                                ..Default::default()
                            };
                            r.gpr.fill(u64::MAX);
                            r.gpr[src as usize] = source;
                            r.gpr[cnt as usize] = count;
                            let before = r;
                            let bits = width * 8;
                            let mask = u64::MAX >> (64 - bits);
                            let source = before.gpr[src as usize] & mask;
                            let count = before.gpr[cnt as usize] & (bits as u64 - 1);
                            let value = match kind {
                                1 => source << count,
                                3 => source >> count,
                                _ => {
                                    if width == 4 {
                                        (source as u32 as i32 >> count) as u64
                                    } else {
                                        (source as i64 >> count) as u64
                                    }
                                }
                            } & mask;
                            let mut expected = before;
                            expected.gpr[dst as usize] = value;
                            expected.rip += 5;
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
}
#[test]
fn variable_shifts_memory_boundaries_and_faults() {
    for native in [false, true] {
        for width in [4, 8] {
            for kind in [1, 2, 3] {
                let code = code(width, kind, 8, 7, 9, true);
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                for address in [
                    s.base + 0x10001,
                    s.base + 0x11000 - 1,
                    s.base + 0x40000 - width as u64,
                ] {
                    p.write(GuestVa(address), &8u64.to_le_bytes()[..width])
                        .unwrap();
                    let mut r = Registers {
                        rip: s.base,
                        flags: 0xcd7,
                        ..Default::default()
                    };
                    r.gpr[7] = address;
                    r.gpr[9] = 1;
                    let mut expected = r;
                    expected.gpr[8] = if kind == 1 { 16 } else { 4 };
                    expected.rip += 5;
                    s.machine.step(&mut p, &mut r).unwrap();
                    assert_eq!(r, expected);
                }
                let mut r = Registers {
                    rip: s.base,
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
