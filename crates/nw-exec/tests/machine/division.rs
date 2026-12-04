use super::*;

fn code(width: usize, source: u8, memory: bool) -> Vec<u8> {
    let mut bytes = vec![];
    if width == 2 {
        bytes.push(0x66);
    }
    if width == 8 || source >= 8 {
        bytes.push(0x40 | if width == 8 { 8 } else { 0 } | if source >= 8 { 1 } else { 0 });
    }
    bytes.extend([
        if width == 1 { 0xf6 } else { 0xf7 },
        if memory {
            0x30 | source
        } else {
            0xf0 | (source & 7)
        },
    ]);
    bytes
}
fn expected(mut r: Registers, width: usize, len: usize, q: u64, rem: u64) -> Registers {
    if width == 1 {
        r.gpr[0] = (r.gpr[0] & !0xffff) | q | (rem << 8);
    } else if width == 2 {
        r.gpr[0] = (r.gpr[0] & !0xffff) | q;
        r.gpr[2] = (r.gpr[2] & !0xffff) | rem;
    } else {
        r.gpr[0] = q;
        r.gpr[2] = rem;
    }
    r.rip += len as u64;
    r
}
#[test]
fn division_widths_and_implicit_source_aliases() {
    for native in [false, true] {
        for width in [1, 2, 4, 8] {
            for source in 0..16u8 {
                let code = code(width, source, false);
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let mask = u64::MAX >> (64 - width * 8);
                for (low, high, divisor) in [
                    (0, 0, 1),
                    (255, 0, 7),
                    (mask, 0, 1),
                    (mask, 1, 7),
                    (mask, mask, mask),
                    (0, 0, 0),
                ] {
                    let mut r = Registers {
                        rip: s.base,
                        flags: 0xcd7,
                        ..Default::default()
                    };
                    r.gpr.fill(0xaabb_ccdd_eeee_0000);
                    r.gpr[0] |= low;
                    r.gpr[2] |= high;
                    let (index, shift) = if width == 1 && (4..8).contains(&source) {
                        ((source - 4) as usize, 8)
                    } else {
                        (source as usize, 0)
                    };
                    r.gpr[index] = (r.gpr[index] & !(mask << shift)) | (divisor << shift);
                    let before = r;
                    let dividend = if width == 1 {
                        u128::from(r.gpr[0] & 0xffff)
                    } else {
                        (u128::from(r.gpr[2] & mask) << (width * 8)) | u128::from(r.gpr[0] & mask)
                    };
                    let d = u128::from((r.gpr[index] >> shift) & mask);
                    let q = dividend.checked_div(d).filter(|q| *q <= u128::from(mask));
                    let result = s.machine.step(&mut p, &mut r);
                    if let Some(q) = q {
                        result.unwrap();
                        assert_eq!(
                            r,
                            expected(before, width, code.len(), q as u64, (dividend % d) as u64)
                        );
                    } else {
                        assert_eq!(result, Err(Error::DivideError));
                        assert_eq!(r, before);
                    }
                }
                p.exit();
                close(&s);
            }
        }
    }
}
#[test]
fn division_reads_exact_memory_width_and_faults_without_mutation() {
    for native in [false, true] {
        for width in [1, 2, 4, 8] {
            let code = code(width, 7, true);
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for at in [
                s.base + 0x10001,
                s.base + 0x11000 - 1,
                s.base + 0x20000 - width as u64,
            ] {
                p.write(GuestVa(at), &7u64.to_le_bytes()[..width]).unwrap();
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.gpr[0] = 100;
                r.gpr[7] = at;
                let before = r;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected(before, width, code.len(), 14, 2));
            }
            let mut r = Registers {
                rip: s.base,
                ..Default::default()
            };
            r.gpr[7] = s.base + 0x40000;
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
#[test]
fn division_lock_prefix_is_refused() {
    let s = setup(&[0xf0, 0x48, 0xf7, 0xf1], false, &[]);
    let mut p = s.c.enter().unwrap();
    let mut r = Registers {
        rip: s.base,
        ..Default::default()
    };
    let before = r;
    assert_eq!(
        s.machine.step(&mut p, &mut r),
        Err(Error::UnsupportedInstruction)
    );
    assert_eq!(r, before);
    p.exit();
    close(&s);
}
