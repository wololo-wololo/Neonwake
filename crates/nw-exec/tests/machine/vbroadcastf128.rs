use super::{vector::registers, *};

const VALUES: [u128; 4] = [
    0,
    u128::MAX,
    0x0123_4567_89ab_cdef_fedc_ba98_7654_3210,
    0x8000_0000_7f80_0001_7fc0_1234_0000_0001,
];

fn code(dst: u8, base: u8) -> [u8; 5] {
    [
        0xc4,
        0xe2 ^ if dst >= 8 { 0x80 } else { 0 } ^ if base >= 8 { 0x20 } else { 0 },
        0x7d,
        0x1a,
        ((dst & 7) << 3) | (base & 7),
    ]
}

fn expected(mut before: Registers, dst: usize, value: u128) -> Registers {
    before.ymm[dst] = std::array::from_fn(|i| (value >> (8 * (i % 16))) as u8);
    before.rip += 5;
    before
}

#[test]
fn vbroadcastf128_exact_memory_bits_all_destinations_aliases_and_readonly() {
    for native in [false, true] {
        for base in [7, 15] {
            let bytes: Vec<_> = (0..16).flat_map(|dst| code(dst, base)).collect();
            let s = setup(&bytes, native, &[]);
            let mut p = s.c.enter().unwrap();
            for dst in 0..16 {
                for at in [s.base + 0x10001, s.base + 0x10ff9, s.base + 0x1fff0] {
                    for value in VALUES {
                        p.write(GuestVa(at - 1), &[0xa5; 17]).unwrap();
                        p.write(GuestVa(at), &value.to_le_bytes()).unwrap();
                        for address in [at, at + 0x20000] {
                            let mut r = registers(&s);
                            r.rip += dst as u64 * 5;
                            r.flags = if value & 1 == 0 { 2 } else { 0x0020_0fd7 };
                            r.gpr[base as usize] = address;
                            let want = expected(r, dst, value);
                            s.machine.step(&mut p, &mut r).unwrap();
                            assert_eq!(r, want);
                            let mut actual = [0; 17];
                            p.read(GuestVa(address - 1), &mut actual).unwrap();
                            assert_eq!(actual[0], 0xa5);
                            assert_eq!(actual[1..], value.to_le_bytes());
                        }
                    }
                }
            }
            let mut r = registers(&s);
            r.gpr[base as usize] = s.base;
            let value = u128::from_le_bytes(bytes[..16].try_into().unwrap());
            let want = expected(r, 0, value);
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, want);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vbroadcastf128_failed_reads_preserve_registers_and_memory() {
    for native in [false, true] {
        let s = setup(&code(15, 7), native, &[]);
        let mut p = s.c.enter().unwrap();
        p.write(GuestVa(s.stack - 16), &[0xa5; 16]).unwrap();
        p.write(GuestVa(s.stack), &[0x96; 16]).unwrap();
        for address in [
            s.stack - 8,
            s.base + 0x40000,
            s.base + 0x3fff8,
            (1 << 47) - 8,
            1 << 47,
            u64::MAX - 7,
        ] {
            let mut r = registers(&s);
            r.gpr[7] = address;
            let before = r;
            assert!(s.machine.step(&mut p, &mut r).is_err());
            assert_eq!(r, before);
            for (at, value) in [(s.stack - 16, 0xa5), (s.stack, 0x96)] {
                let mut actual = [0; 16];
                p.read(GuestVa(at), &mut actual).unwrap();
                assert_eq!(actual, [value; 16]);
            }
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn vbroadcastf128_register_sources_reserved_bits_prefixes_and_evex_refuse() {
    for native in [false, true] {
        let valid = code(0, 7);
        let mut cases = Vec::new();
        for control in [0x79, 0xfd, 0x75] {
            // L=0, W=1, reserved vvvv
            let mut bytes = valid;
            bytes[2] = control;
            cases.push(bytes.to_vec());
        }
        for prefix in [0xf0, 0x66] {
            let mut bytes = vec![prefix];
            bytes.extend(valid);
            cases.push(bytes);
        }
        let mut register_source = valid;
        register_source[4] |= 0xc0;
        cases.push(register_source.to_vec());
        cases.push(valid[..4].to_vec());
        cases.push(vec![0x62, 0xf2, 0x7d, 0x28, 0x1a, valid[4]]);
        for bytes in cases {
            let s = setup(&bytes, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = registers(&s);
            r.gpr[7] = s.base + 0x10000;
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
