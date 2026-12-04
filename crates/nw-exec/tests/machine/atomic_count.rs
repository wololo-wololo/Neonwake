use super::*;
fn code(width: usize, dec: bool) -> Vec<u8> {
    let mut code = vec![0xf0];
    if width == 2 {
        code.push(0x66);
    }
    if width == 8 {
        code.push(0x48);
    }
    code.extend([
        if width == 1 { 0xfe } else { 0xff },
        if dec { 0x0f } else { 7 },
    ]);
    code
}
#[test]
fn locked_increment_decrement_preserve_carry_and_update_other_arithmetic_flags() {
    for native in [false, true] {
        for width in [1, 2, 4, 8] {
            for dec in [false, true] {
                let code = code(width, dec);
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let at = s.base + 0x10000;
                let mask = u64::MAX >> (64 - width * 8);
                let sign = 1u64 << (width * 8 - 1);
                for old in [0, 1, 15, 16, sign - 1, sign, mask] {
                    for cf in [0, 1] {
                        p.write(GuestVa(at), &old.to_le_bytes()[..width]).unwrap();
                        let mut r = Registers {
                            rip: s.base,
                            flags: 0xcd6 | cf,
                            ..Default::default()
                        };
                        r.gpr[7] = at;
                        let mut expected = r;
                        let value = if dec {
                            old.wrapping_sub(1)
                        } else {
                            old.wrapping_add(1)
                        } & mask;
                        let flags = u64::from(value == 0) << 6
                            | u64::from(value & sign != 0) << 7
                            | u64::from((value as u8).count_ones().is_multiple_of(2)) << 2
                            | u64::from(if dec { old & 15 == 0 } else { old & 15 == 15 }) << 4
                            | u64::from(if dec { old == sign } else { old == sign - 1 }) << 11;
                        expected.flags = (r.flags & !0x8d4) | flags;
                        expected.rip += code.len() as u64;
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, expected);
                        let mut bytes = [0; 8];
                        p.read(GuestVa(at), &mut bytes[..width]).unwrap();
                        assert_eq!(u64::from_le_bytes(bytes), value);
                    }
                }
                p.exit();
                close(&s);
            }
        }
    }
}
#[test]
fn locked_counts_are_indivisible_across_participants_and_aliases() {
    for native in [false, true] {
        let s = setup(&code(4, false), native, &[]);
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for offset in [0x10000, 0x30000] {
                let s = &s;
                let ready = &ready;
                scope.spawn(move || {
                    let mut p = s.c.enter().unwrap();
                    let mut r = Registers {
                        rip: s.base,
                        ..Default::default()
                    };
                    r.gpr[7] = s.base + offset;
                    ready.wait();
                    for _ in 0..1000 {
                        r.rip = s.base;
                        s.machine.step(&mut p, &mut r).unwrap();
                    }
                    p.exit();
                });
            }
        });
        let mut p = s.c.enter().unwrap();
        let mut value = [0; 4];
        p.read(GuestVa(s.base + 0x10000), &mut value).unwrap();
        assert_eq!(u32::from_le_bytes(value), 2000);
        p.exit();
        close(&s);
    }
}
#[test]
fn locked_counts_refuse_register_destinations_and_fault_without_flag_changes() {
    for dec in [false, true] {
        let s = setup(&[0xf0, 0xff, if dec { 0xc8 } else { 0xc0 }], false, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = Registers {
            rip: s.base,
            flags: 0xcd7,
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
        let s = setup(&code(4, dec), false, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = Registers {
            rip: s.base,
            flags: 0xcd7,
            ..Default::default()
        };
        r.gpr[7] = s.base + 0x40000;
        let before = r;
        assert!(s.machine.step(&mut p, &mut r).is_err());
        assert_eq!(r, before);
        p.exit();
        close(&s);
    }
}
