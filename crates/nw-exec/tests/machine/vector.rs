use super::*;

pub(super) fn registers(s: &Setup) -> Registers {
    let mut r = Registers {
        rip: s.base,
        flags: 0xcd7,
        ..Registers::default()
    };
    for (index, register) in r.ymm.iter_mut().enumerate() {
        for (byte, value) in register.iter_mut().enumerate() {
            *value = (index * 37 + byte * 13 + 19) as u8;
        }
    }
    r
}

fn vex(opcode: u8, destination: usize, lhs: usize, rhs: usize) -> [u8; 5] {
    [
        0xc4,
        (if destination < 8 { 0x80 } else { 0 }) | 0x40 | (if rhs < 8 { 0x20 } else { 0 }) | 1,
        // W is ignored for these codes. Exercise both settings, including
        // extended registers, without choosing a host vector instruction.
        (((!lhs & 15) << 3) | if destination & 1 != 0 { 0x80 } else { 0 }) as u8
            | match opcode {
                0xef => 1,
                0x6f | 0x7f => 2,
                _ => 0,
            },
        opcode,
        (0xc0 | ((destination & 7) << 3) | (rhs & 7)) as u8,
    ]
}

#[test]
fn vector_register_forms_read_old_sources_and_clear_only_destination_upper_half() {
    // All architectural registers, including aliases, and both MOVUPS encodings.
    for native in [false, true] {
        for opcode in [0x57, 0x10, 0x11, 0xef, 0x6f, 0x7f] {
            let mut code = Vec::new();
            for dest in 0..16 {
                for rhs in 0..16 {
                    code.extend(vex(
                        opcode,
                        dest,
                        if matches!(opcode, 0x57 | 0xef) {
                            rhs ^ 9
                        } else {
                            0
                        },
                        rhs,
                    ));
                }
            }
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for dest in 0..16 {
                for rhs in 0..16 {
                    let mut r = registers(&s);
                    r.rip += ((dest * 16 + rhs) * 5) as u64;
                    let mut expected = r;
                    let (destination, source) = if matches!(opcode, 0x11 | 0x7f) {
                        (rhs, dest)
                    } else {
                        (dest, rhs)
                    };
                    let right = u128::from_le_bytes(r.ymm[source][..16].try_into().unwrap());
                    let value = if matches!(opcode, 0x57 | 0xef) {
                        right ^ u128::from_le_bytes(r.ymm[rhs ^ 9][..16].try_into().unwrap())
                    } else {
                        right
                    };
                    expected.ymm[destination][..16].copy_from_slice(&value.to_le_bytes());
                    expected.ymm[destination][16..].fill(0);
                    expected.rip += 5;
                    s.machine.step(&mut p, &mut r).unwrap();
                    assert_eq!(r, expected, "opcode={opcode:x} dest={dest} rhs={rhs}");
                }
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_unaligned_memory_forms_preserve_neighbors_aliases_and_flags() {
    for native in [false, true] {
        for opcode in [0x10, 0x11, 0x57, 0xef, 0x6f, 0x7f] {
            // vmovups xmm0,[rdi] / vmovups [rdi],xmm0 / vxorps xmm0,xmm1,[rdi]
            let code = [
                0xc5,
                if matches!(opcode, 0x6f | 0x7f) {
                    0xfa
                } else if opcode == 0xef {
                    0xf1
                } else if opcode == 0x57 {
                    0xf0
                } else {
                    0xf8
                },
                opcode,
                7,
            ];
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for offset in [1, 0xff9, 0xffef] {
                let at = s.base + 0x10000 + offset;
                let input: [u8; 16] = std::array::from_fn(|i| (i * 17 + 3) as u8);
                p.write(GuestVa(at - 1), &[0xa5; 18]).unwrap();
                p.write(GuestVa(at), &input).unwrap();
                let mut r = registers(&s);
                r.gpr[7] = at;
                let before = r;
                s.machine.step(&mut p, &mut r).unwrap();
                let mut expected = before;
                expected.rip += 4;
                let bytes = if matches!(opcode, 0x11 | 0x7f) {
                    before.ymm[0][..16].try_into().unwrap()
                } else {
                    input
                };
                if !matches!(opcode, 0x11 | 0x7f) {
                    let value = u128::from_le_bytes(input)
                        ^ if matches!(opcode, 0x57 | 0xef) {
                            u128::from_le_bytes(before.ymm[1][..16].try_into().unwrap())
                        } else {
                            0
                        };
                    expected.ymm[0][..16].copy_from_slice(&value.to_le_bytes());
                    expected.ymm[0][16..].fill(0);
                }
                assert_eq!(r, expected);
                let mut actual = [0; 18];
                p.read(GuestVa(at + 0x20000 - 1), &mut actual).unwrap();
                assert_eq!(actual[0], 0xa5);
                assert_eq!(actual[17], 0xa5);
                assert_eq!(actual[1..17], bytes);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_faults_reject_before_register_or_partial_memory_commit() {
    for native in [false, true] {
        for opcode in [0x10, 0x11, 0x57, 0xef, 0x6f, 0x7f] {
            let s = setup(
                &[
                    0xc5,
                    if matches!(opcode, 0x6f | 0x7f) {
                        0xfa
                    } else if opcode == 0xef {
                        0xf1
                    } else if opcode == 0x57 {
                        0xf0
                    } else {
                        0xf8
                    },
                    opcode,
                    7,
                ],
                native,
                &[],
            );
            let mut p = s.c.enter().unwrap();
            // Adjacent data/stack mappings are individually readable/writable,
            // but the executor deliberately rejects an operand spanning both.
            p.write(GuestVa(s.stack - 8), &[0x69; 16]).unwrap_err();
            p.write(GuestVa(s.stack - 8), &[0x69; 8]).unwrap();
            p.write(GuestVa(s.stack), &[0x96; 8]).unwrap();
            for address in [s.stack - 8, s.base + 0x40000, (1 << 47) - 8, u64::MAX - 7] {
                let mut r = registers(&s);
                r.gpr[7] = address;
                let before = r;
                assert_ne!(
                    s.machine.step(&mut p, &mut r).unwrap_err(),
                    Error::UnsupportedInstruction
                );
                assert_eq!(r, before);
            }
            if matches!(opcode, 0x11 | 0x7f) {
                let mut r = registers(&s);
                r.gpr[7] = s.base;
                let before = r;
                assert_ne!(
                    s.machine.step(&mut p, &mut r).unwrap_err(),
                    Error::UnsupportedInstruction
                );
                assert_eq!(r, before);
            }
            let mut prefix = [0; 8];
            let mut suffix = [0; 8];
            p.read(GuestVa(s.stack - 8), &mut prefix).unwrap();
            p.read(GuestVa(s.stack), &mut suffix).unwrap();
            assert_eq!(prefix, [0x69; 8]);
            assert_eq!(suffix, [0x96; 8]);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_unsupported_encodings_are_not_admitted_by_mnemonic() {
    for code in [
        &[0x0f, 0x57, 0xc0][..],               // legacy XORPS
        &[0x0f, 0x10, 0xc0],                   // legacy MOVUPS
        &[0xc5, 0xfc, 0x57, 0xc0],             // VEX.256 VXORPS
        &[0x62, 0xf1, 0x7c, 0x08, 0x57, 0xc0], // EVEX.128 VXORPS
        &[0x62, 0xf1, 0x7c, 0x08, 0x10, 0xc0], // EVEX.128 VMOVUPS
        &[0xc5, 0xf0, 0x10, 0xc0],             // reserved VMOVUPS vvvv
        &[0xf0, 0xc5, 0xf8, 0x11, 0x07],       // LOCK
        &[0xc5, 0xf8, 0x28, 0xc0],             // VMOVAPS
        &[0xc5, 0xf8, 0x10],                   // truncated operand
    ] {
        let s = setup(code, false, &[]);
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

#[test]
fn scalar_instruction_exits_preserve_vector_and_segment_state() {
    for native in [false, true] {
        for code in [
            &[0x90][..],                  // NOP
            &[0x48, 0x01, 0xc8],          // ADD RAX,RCX
            &[0xc1, 0xe0, 0],             // SHL EAX,0 early return
            &[0xf0, 0x48, 0x83, 0x07, 1], // LOCK ADD [RDI],1 early return
        ] {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = registers(&s);
            r.gpr[7] = s.base + 0x10000;
            r.fs = s.base + 0x10000;
            r.gs = s.base + 0x30000;
            let before = r;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r.rip, s.base + code.len() as u64);
            assert_eq!(r.ymm, before.ymm);
            assert_eq!((r.fs, r.gs), (before.fs, before.gs));
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn vector_startup_zero_store_uses_rip_relative_canonical_data() {
    for native in [false, true] {
        // Independently authored zero/store/return, no target code or addresses.
        let mut code = vec![
            0xc5, 0xf8, 0x10, 0x3f, 0xc5, 0xc0, 0x57, 0xff, 0xc5, 0xf8, 0x11, 0x3d,
        ];
        code.extend_from_slice(&(0x10003i32 - 16).to_le_bytes());
        code.push(0xc3);
        let s = setup(&code, native, &[]);
        let mut p = s.c.enter().unwrap();
        p.write(GuestVa(s.base + 0x10002), &[0xa5; 18]).unwrap();
        let mut entry = s.entry;
        entry.args[0] = s.base + 0x10003;
        let outcome = s.machine.run(p, entry, 32).unwrap();
        assert_eq!(outcome.steps, 4);
        close(&s);
        let mut actual = [0; 18];
        s.memory
            .read_exact(GuestVa(s.base + 0x10002), &mut actual)
            .unwrap();
        assert_eq!(actual[0], 0xa5);
        assert_eq!(actual[17], 0xa5);
        assert_eq!(actual[1..17], [0; 16]);
    }
}

#[test]
fn vector_fs_sib_addressing_uses_logical_guest_base() {
    for native in [false, true] {
        let s = setup(&[0x64, 0xc5, 0xf8, 0x10, 0x44, 0xb7, 3], native, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = registers(&s);
        r.fs = s.base + 0x10000;
        r.gpr[7] = 24;
        r.gpr[6] = 5;
        p.write(GuestVa(r.fs + 47), &[0xc9; 16]).unwrap();
        let mut expected = r;
        expected.rip += 7;
        expected.ymm[0][..16].fill(0xc9);
        expected.ymm[0][16..].fill(0);
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r, expected);
        p.exit();
        close(&s);
    }
}

#[test]
fn vector_store_work_grows_with_admitted_instruction_count() {
    for native in [false, true] {
        for count in [1, 8, 64] {
            let mut code = vec![0xc5, 0xf8, 0x10, 7]; // load xmm0,[rdi]
            for index in 1..=count {
                code.extend_from_slice(&[0xc5, 0xf8, 0x11, 0x87]);
                code.extend_from_slice(&(index * 16i32).to_le_bytes());
            }
            code.push(0xc3);
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let at = s.base + 0x10001;
            let value: [u8; 16] = std::array::from_fn(|i| (i * 13 + 19) as u8);
            p.write(GuestVa(at), &value).unwrap();
            let mut entry = s.entry;
            entry.args[0] = at;
            let outcome = s.machine.run(p, entry, count as u64 + 4).unwrap();
            assert_eq!(outcome.steps, count as u64 + 2);
            close(&s);
            let mut bytes = vec![0; count as usize * 16 + 1];
            s.memory.read_exact(GuestVa(at + 16), &mut bytes).unwrap();
            for block in bytes[..count as usize * 16].as_chunks::<16>().0 {
                assert_eq!(block, &value);
            }
            assert_eq!(*bytes.last().unwrap(), 0);
        }
    }
}

#[test]
fn vector_256_moves_preserve_all_bits_in_every_register_pair() {
    for native in [false, true] {
        for (opcode, prefix) in [(0x10, 0xfc), (0x11, 0xfc), (0x6f, 0xfe), (0x7f, 0xfe)] {
            let mut code = Vec::new();
            for dest in 0..16 {
                for src in 0..16 {
                    let mut bytes = vex(opcode, dest, 0, src);
                    bytes[2] |= prefix & 7;
                    code.extend(bytes);
                }
            }
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for dest in 0..16 {
                for src in 0..16 {
                    let mut r = registers(&s);
                    r.rip += ((dest * 16 + src) * 5) as u64;
                    let mut expected = r;
                    let (to, from) = if matches!(opcode, 0x11 | 0x7f) {
                        (src, dest)
                    } else {
                        (dest, src)
                    };
                    expected.ymm[to] = r.ymm[from];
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

#[test]
fn vector_256_unaligned_moves_preserve_neighbors_and_refuse_partial_access() {
    for native in [false, true] {
        for (opcode, prefix) in [(0x10, 0xfc), (0x11, 0xfc), (0x6f, 0xfe), (0x7f, 0xfe)] {
            let s = setup(&[0xc5, prefix, opcode, 7], native, &[]);
            let mut p = s.c.enter().unwrap();
            for offset in [1, 0xff1, 0xffdf] {
                let at = s.base + 0x10000 + offset;
                let input: [u8; 32] = std::array::from_fn(|i| (i * 17 + 3) as u8);
                p.write(GuestVa(at - 1), &[0xa5; 34]).unwrap();
                p.write(GuestVa(at), &input).unwrap();
                let mut r = registers(&s);
                r.gpr[7] = at;
                let mut expected = r;
                expected.rip += 4;
                let bytes = if matches!(opcode, 0x11 | 0x7f) {
                    r.ymm[0]
                } else {
                    input
                };
                if matches!(opcode, 0x10 | 0x6f) {
                    expected.ymm[0] = input;
                }
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
                let mut actual = [0; 34];
                p.read(GuestVa(at + 0x20000 - 1), &mut actual).unwrap();
                assert_eq!(actual[0], 0xa5);
                assert_eq!(actual[33], 0xa5);
                assert_eq!(actual[1..33], bytes);
            }
            // Exactly 16 accessible bytes: a mistaken 128-bit access would pass.
            p.write(GuestVa(s.stack - 16), &[0x69; 16]).unwrap();
            p.write(GuestVa(s.stack), &[0x96; 16]).unwrap();
            for at in [
                s.stack - 16,
                s.base + 0x40000,
                (1 << 47) - 16,
                u64::MAX - 15,
            ] {
                let mut r = registers(&s);
                r.gpr[7] = at;
                let before = r;
                assert_ne!(
                    s.machine.step(&mut p, &mut r).unwrap_err(),
                    Error::UnsupportedInstruction
                );
                assert_eq!(r, before);
            }
            let mut bytes = [0; 16];
            p.read(GuestVa(s.stack - 16), &mut bytes).unwrap();
            assert_eq!(bytes, [0x69; 16]);
            p.read(GuestVa(s.stack), &mut bytes).unwrap();
            assert_eq!(bytes, [0x96; 16]);
            p.exit();
            close(&s);
        }
    }
}
