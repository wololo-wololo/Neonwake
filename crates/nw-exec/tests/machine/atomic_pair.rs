use super::*;

#[test]
fn cmpxchg16b_success_failure_alignment_and_permissions() {
    for native in [false, true] {
        for locked in [false, true] {
            let mut code = vec![];
            if locked {
                code.push(0xf0);
            }
            code.extend_from_slice(&[0x48, 0x0f, 0xc7, 0x0f]);
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let initial = 0x8765_4321_ffff_eeee_1234_5678_aaaa_bbbbu128;
            let replacement = 0x3344_5566_7788_9900_1122_3344_5566_7788u128;
            for mismatch in [0u128, 1, 1 << 64] {
                p.write(GuestVa(s.base + 0x10000), &initial.to_le_bytes())
                    .unwrap();
                let expected = initial ^ mismatch;
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.gpr[0] = expected as u64;
                r.gpr[2] = (expected >> 64) as u64;
                r.gpr[3] = replacement as u64;
                r.gpr[1] = (replacement >> 64) as u64;
                r.gpr[7] = s.base + 0x30000;
                let mut wanted = r;
                wanted.rip += code.len() as u64;
                wanted.flags = (wanted.flags & !0x40) | if mismatch == 0 { 0x40 } else { 0 };
                if mismatch != 0 {
                    wanted.gpr[0] = initial as u64;
                    wanted.gpr[2] = (initial >> 64) as u64;
                }
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, wanted);
                let mut actual = [0; 16];
                p.read(GuestVa(s.base + 0x10000), &mut actual).unwrap();
                assert_eq!(
                    u128::from_le_bytes(actual),
                    if mismatch == 0 { replacement } else { initial }
                );
            }
            for at in [s.base + 0x10001, s.base, s.base + 0x40000, (1 << 47) - 16] {
                let mut r = Registers {
                    rip: s.base,
                    flags: 0xcd7,
                    ..Default::default()
                };
                r.gpr[7] = at;
                let before = r;
                assert_ne!(
                    s.machine.step(&mut p, &mut r).unwrap_err(),
                    Error::UnsupportedInstruction
                );
                assert_eq!(r, before);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn cmpxchg16b_concurrent_aliases_publish_whole_pairs_once() {
    for native in [false, true] {
        let s = setup(&[0xf0, 0x48, 0x0f, 0xc7, 0x0f], native, &[]);
        let values = std::thread::scope(|scope| {
            let mut workers = vec![];
            for worker in 0..4 {
                let mut p = s.c.enter().unwrap();
                let machine = &s.machine;
                let base = s.base;
                workers.push(scope.spawn(move || {
                    let mut successes = vec![];
                    let mut expected = 0u64;
                    for _ in 0..64 {
                        let mut completed = false;
                        for _ in 0..10000 {
                            let mut r = Registers {
                                rip: base,
                                ..Default::default()
                            };
                            r.gpr[0] = expected;
                            r.gpr[2] = expected;
                            r.gpr[3] = expected + 1;
                            r.gpr[1] = expected + 1;
                            r.gpr[7] = base + if worker % 2 == 0 { 0x10000 } else { 0x30000 };
                            machine.step(&mut p, &mut r).unwrap();
                            if r.flags & 0x40 != 0 {
                                successes.push(expected);
                                expected += 1;
                                completed = true;
                                break;
                            }
                            assert_eq!(r.gpr[0], r.gpr[2], "torn pair");
                            expected = r.gpr[0];
                        }
                        assert!(completed, "bounded retry exhausted");
                    }
                    p.exit();
                    successes
                }));
            }
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut values = values;
        values.sort_unstable();
        assert_eq!(values, (0..256).collect::<Vec<_>>());
        close(&s);
        let mut pair = [0; 16];
        s.memory
            .read_exact(GuestVa(s.base + 0x10000), &mut pair)
            .unwrap();
        assert_eq!(u128::from_le_bytes(pair), (256u128 << 64) | 256);
    }
}
