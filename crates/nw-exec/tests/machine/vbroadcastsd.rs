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

fn code(dst: u8, src: u8, memory: bool) -> [u8; 5] {
    [
        0xc4,
        0xe2 ^ if dst >= 8 { 0x80 } else { 0 } ^ if src >= 8 { 0x20 } else { 0 },
        0x7d,
        0x19,
        ((dst & 7) << 3) | (src & 7) | if memory { 0 } else { 0xc0 },
    ]
}

fn expected(mut before: Registers, dst: usize, value: u64) -> Registers {
    before.ymm[dst] = std::array::from_fn(|i| (value >> (8 * (i % 8))) as u8);
    before.rip += 5;
    before
}

#[test]
fn vbroadcastsd_all_register_pairs_copy_exact_low_quadword() {
    for native in [false, true] {
        let bytes: Vec<_> = (0..=255u8)
            .flat_map(|pair| code(pair >> 4, pair & 15, false))
            .collect();
        let s = setup(&bytes, native, &[]);
        let mut p = s.c.enter().unwrap();
        for pair in 0..256 {
            let (dst, src) = (pair >> 4, pair & 15);
            for value in VALUES {
                let mut r = registers(&s);
                r.rip += pair as u64 * 5;
                r.flags = if value & 1 == 0 { 2 } else { 0x0020_0fd7 };
                r.gpr.fill(u64::MAX);
                r.ymm[src][..8].copy_from_slice(&value.to_le_bytes());
                let want = expected(r, dst, value);
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, want, "dst={dst} src={src} value={value:x}");
            }
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn vbroadcastsd_exact_memory_reads_aliases_and_readonly_sources() {
    for native in [false, true] {
        let bytes: Vec<_> = (0..16).flat_map(|dst| code(dst, 7, true)).collect();
        let s = setup(&bytes, native, &[]);
        let mut p = s.c.enter().unwrap();
        for dst in 0..16 {
            for at in [s.base + 0x10001, s.base + 0x10ffd, s.base + 0x1fff8] {
                for value in VALUES {
                    p.write(GuestVa(at - 1), &[0xa5; 9]).unwrap();
                    p.write(GuestVa(at), &value.to_le_bytes()).unwrap();
                    for address in [at, at + 0x20000] {
                        let mut r = registers(&s);
                        r.rip += dst as u64 * 5;
                        r.gpr[7] = address;
                        let want = expected(r, dst, value);
                        s.machine.step(&mut p, &mut r).unwrap();
                        assert_eq!(r, want);
                        let mut actual = [0; 9];
                        p.read(GuestVa(address - 1), &mut actual).unwrap();
                        assert_eq!(actual[0], 0xa5);
                        assert_eq!(actual[1..], value.to_le_bytes());
                    }
                }
            }
        }
        let mut r = registers(&s);
        r.gpr[7] = s.base;
        let value = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let want = expected(r, 0, value);
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r, want);
        p.exit();
        close(&s);
    }
}

#[test]
fn vbroadcastsd_failed_reads_preserve_all_state() {
    for native in [false, true] {
        let s = setup(&code(15, 7, true), native, &[]);
        let mut p = s.c.enter().unwrap();
        p.write(GuestVa(s.stack - 8), &[0xa5; 8]).unwrap();
        p.write(GuestVa(s.stack), &[0x96; 8]).unwrap();
        for address in [
            s.stack - 4,
            s.base + 0x40000,
            s.base + 0x3fffc,
            (1 << 47) - 4,
            1 << 47,
            u64::MAX - 3,
        ] {
            let mut r = registers(&s);
            r.gpr[7] = address;
            let before = r;
            assert!(s.machine.step(&mut p, &mut r).is_err());
            assert_eq!(r, before);
            for (at, value) in [(s.stack - 8, 0xa5), (s.stack, 0x96)] {
                let mut actual = [0; 8];
                p.read(GuestVa(at), &mut actual).unwrap();
                assert_eq!(actual, [value; 8]);
            }
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn vbroadcastsd_reserved_bits_prefixes_truncation_and_evex_refuse() {
    for native in [false, true] {
        for memory in [false, true] {
            let valid = code(0, 7, memory);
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
            cases.push(valid[..4].to_vec());
            cases.push(vec![0x62, 0xf2, 0xfd, 0x28, 0x19, valid[4]]);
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
}
