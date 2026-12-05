use super::{vector::registers, *};

fn code(width: usize, dst: u8, src: u8, memory: bool) -> [u8; 5] {
    [
        0xc4,
        0xe2 ^ if dst >= 8 { 0x80 } else { 0 } ^ if src >= 8 { 0x20 } else { 0 },
        if width == 16 { 0x79 } else { 0x7d },
        0x78,
        ((dst & 7) << 3) | (src & 7) | if memory { 0 } else { 0xc0 },
    ]
}

fn expected(mut before: Registers, width: usize, dst: usize, value: u8) -> Registers {
    for (i, byte) in before.ymm[dst].iter_mut().enumerate() {
        *byte = if i < width { value } else { 0 };
    }
    before.rip += 5;
    before
}

#[test]
fn byte_broadcast_all_register_pairs_values_and_upper_clearing() {
    for native in [false, true] {
        for width in [16, 32] {
            let bytes: Vec<_> = (0..=255u8)
                .flat_map(|pair| code(width, pair >> 4, pair & 15, false))
                .collect();
            let s = setup(&bytes, native, &[]);
            let mut p = s.c.enter().unwrap();
            for pair in 0..256 {
                let (dst, src) = (pair >> 4, pair & 15);
                for value in 0..=255u8 {
                    let mut r = registers(&s);
                    r.rip += pair as u64 * 5;
                    r.gpr.fill(0xface_b00c_dead_beef);
                    r.flags = if value & 1 == 0 { 2 } else { 0x0020_0fd7 };
                    r.ymm[src][0] = value;
                    let want = expected(r, width, dst, value);
                    s.machine.step(&mut p, &mut r).unwrap();
                    assert_eq!(r, want, "width={width} dst={dst} src={src} value={value}");
                }
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn byte_broadcast_exact_memory_reads_aliases_readonly_and_faults() {
    for native in [false, true] {
        for width in [16, 32] {
            let s = setup(&code(width, 15, 7, true), native, &[]);
            let mut p = s.c.enter().unwrap();
            for at in [s.base + 0x10001, s.base + 0x1ffff] {
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    p.write(GuestVa(at), &[value]).unwrap();
                    for address in [at, at + 0x20000] {
                        let mut r = registers(&s);
                        r.gpr[7] = address;
                        let want = expected(r, width, 15, value);
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, want);
                        let mut byte = [0];
                        p.read(GuestVa(address), &mut byte).unwrap();
                        assert_eq!(byte, [value]);
                    }
                }
            }
            let mut r = registers(&s);
            r.gpr[7] = s.base;
            let want = expected(r, width, 15, 0xc4); // First byte of readonly code.
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, want);
            for address in [s.base - 1, s.base + 0x40000, 1 << 47, u64::MAX] {
                let mut r = registers(&s);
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
fn byte_broadcast_reserved_prefixes_truncation_and_evex_are_refused() {
    for native in [false, true] {
        for width in [16, 32] {
            let full = code(width, 0, 1, false);
            let mut vvvv = full;
            vvvv[2] &= !8;
            let mut wide = full;
            wide[2] |= 0x80;
            let mut locked = vec![0xf0];
            locked.extend(full);
            let mut legacy = vec![0x66];
            legacy.extend(full);
            for bytes in [
                vvvv.to_vec(),
                wide.to_vec(),
                locked,
                legacy,
                full[..4].to_vec(),
                vec![0x62, 0xf2, 0x7d, 0x08, 0x78, 0xc0], // EVEX vector source
                vec![0x62, 0xf2, 0x7d, 0x08, 0x7a, 0xc0], // EVEX GPR source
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
