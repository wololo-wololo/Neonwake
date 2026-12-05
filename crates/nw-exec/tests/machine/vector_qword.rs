//! VPADDQ, VMOVQ r64/m64 and VPEXTRQ r64/m64 (#214). Fixtures are authored
//! from the Intel SDM Vol. 2B instruction pages, not from target code.
use super::{vector::registers, *};

fn lanes(r: &Registers, index: usize) -> [u64; 2] {
    let lane = |at: usize| u64::from_le_bytes(r.ymm[index][at..at + 8].try_into().unwrap());
    [lane(0), lane(8)]
}

fn set_lanes(r: &mut Registers, index: usize, lanes: [u64; 2]) {
    r.ymm[index][..8].copy_from_slice(&lanes[0].to_le_bytes());
    r.ymm[index][8..16].copy_from_slice(&lanes[1].to_le_bytes());
}

/// VPADDQ xmm(dst), xmm(src1), xmm(src2): VEX.128.66.0F.WIG D4 /r. `w`
/// exercises the ignored VEX.W bit.
fn vpaddq(dst: usize, src1: usize, src2: usize, w: bool) -> [u8; 5] {
    [
        0xc4,
        (if dst < 8 { 0x80 } else { 0 }) | 0x40 | (if src2 < 8 { 0x20 } else { 0 }) | 0x01,
        (if w { 0x80 } else { 0 }) | (((!src1 & 15) << 3) as u8) | 0x01,
        0xd4,
        0xc0 | (((dst & 7) << 3) as u8) | (src2 & 7) as u8,
    ]
}

/// VMOVQ r64, xmm (VEX.128.66.0F.W1 7E /r) without `imm`, else VPEXTRQ
/// r64, xmm, imm8 (VEX.128.66.0F3A.W1 16 /r ib).
fn extract(gpr: usize, xmm: usize, imm: Option<u8>) -> Vec<u8> {
    let mut code = vec![
        0xc4,
        (if xmm < 8 { 0x80 } else { 0 })
            | 0x40
            | (if gpr < 8 { 0x20 } else { 0 })
            | if imm.is_some() { 3 } else { 1 },
        0xf9,
        if imm.is_some() { 0x16 } else { 0x7e },
        0xc0 | (((xmm & 7) << 3) as u8) | (gpr & 7) as u8,
    ];
    code.extend(imm);
    code
}

#[test]
fn vpaddq_lanes_wrap_without_carry_and_clear_upper_half_and_keep_flags() {
    // (src1, src2, expected) as [low, high] lanes, worked by hand.
    let cases: [([u64; 2], [u64; 2], [u64; 2]); 5] = [
        ([u64::MAX, 0], [1, 0], [0, 0]),
        ([u64::MAX, u64::MAX], [1, 1], [0, 0]),
        ([1 << 63, (1 << 63) - 1], [1 << 63, 1], [0, 1 << 63]),
        ([u64::MAX, 5], [u64::MAX, 7], [u64::MAX - 1, 12]),
        (
            [0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210],
            [0x1111_1111_1111_1111, 0x0123_4567_89ab_cdf0],
            [0x1234_5678_9abc_df00, 0],
        ),
    ];
    for native in [false, true] {
        let s = setup(&vpaddq(0, 1, 2, false), native, &[]);
        let mut p = s.c.enter().unwrap();
        for (lhs, rhs, sum) in cases {
            let mut r = registers(&s);
            set_lanes(&mut r, 1, lhs);
            set_lanes(&mut r, 2, rhs);
            let mut expected = r;
            set_lanes(&mut expected, 0, sum);
            expected.ymm[0][16..].fill(0);
            expected.rip += 5;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected, "{lhs:x?} + {rhs:x?}");
            assert_eq!(r.flags, 0xcd7);
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn vpaddq_full_alias_reads_old_value_once_per_source() {
    for native in [false, true] {
        // vpaddq xmm11, xmm11, xmm11
        let s = setup(&vpaddq(11, 11, 11, true), native, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = registers(&s);
        set_lanes(&mut r, 11, [u64::MAX, 0x4000_0000_0000_0001]);
        let mut expected = r;
        set_lanes(&mut expected, 11, [u64::MAX - 1, 0x8000_0000_0000_0002]);
        expected.ymm[11][16..].fill(0);
        expected.rip += 5;
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r, expected);
        p.exit();
        close(&s);
    }
}

#[test]
fn vpaddq_every_register_triple_including_aliases() {
    for native in [false, true] {
        let mut code = Vec::new();
        for n in 0..16 * 16 * 16 {
            code.extend(vpaddq(n >> 8, (n >> 4) & 15, n & 15, n & 1 != 0));
        }
        let s = setup(&code, native, &[]);
        let mut p = s.c.enter().unwrap();
        for n in 0..16 * 16 * 16 {
            let (dst, src1, src2) = (n >> 8, (n >> 4) & 15, n & 15);
            let mut r = registers(&s);
            r.rip += n as u64 * 5;
            let (a, b) = (lanes(&r, src1), lanes(&r, src2));
            let mut expected = r;
            set_lanes(
                &mut expected,
                dst,
                [a[0].wrapping_add(b[0]), a[1].wrapping_add(b[1])],
            );
            expected.ymm[dst][16..].fill(0);
            expected.rip += 5;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected, "dst={dst} src1={src1} src2={src2}");
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn vpaddq_unaligned_memory_source_reads_whole_operand_and_writes_nothing() {
    for native in [false, true] {
        // vpaddq xmm0, xmm1, [rdi]
        let s = setup(&[0xc5, 0xf1, 0xd4, 0x07], native, &[]);
        let mut p = s.c.enter().unwrap();
        for offset in [1, 0xff9, 0xfff0] {
            let at = s.base + 0x10000 + offset;
            let mut input = [0; 16];
            input[..8].copy_from_slice(&1u64.to_le_bytes());
            input[8..].copy_from_slice(&u64::MAX.to_le_bytes());
            p.write(GuestVa(at - 1), &[0xa5]).unwrap();
            p.write(GuestVa(at), &input).unwrap();
            let mut r = registers(&s);
            r.gpr[7] = at;
            set_lanes(&mut r, 1, [u64::MAX, 2]);
            let mut expected = r;
            set_lanes(&mut expected, 0, [0, 1]);
            expected.ymm[0][16..].fill(0);
            expected.rip += 4;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected, "offset={offset:x}");
            let mut actual = [0; 17];
            p.read(GuestVa(at - 1), &mut actual).unwrap();
            assert_eq!(actual[0], 0xa5);
            assert_eq!(actual[1..], input);
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn qword_extract_to_every_gpr_selects_lane_by_imm_bit_zero_only() {
    // (immediate, lane): None is VMOVQ. imm8[7:1] are ignored.
    let selections = [
        (None, 0),
        (Some(0x00), 0),
        (Some(0x01), 1),
        (Some(0x02), 0),
        (Some(0x03), 1),
        (Some(0x7e), 0),
        (Some(0x81), 1),
        (Some(0xfe), 0),
        (Some(0xff), 1),
    ];
    for native in [false, true] {
        for (imm, lane) in selections {
            let size = if imm.is_some() { 6 } else { 5 };
            let mut code = Vec::new();
            for n in 0..256 {
                code.extend(extract(n >> 4, n & 15, imm));
            }
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for n in 0..256 {
                let (gpr, xmm) = (n >> 4, n & 15);
                let mut r = registers(&s);
                r.rip += (n * size) as u64;
                r.gpr = std::array::from_fn(|i| 0x5a5a_0000_0000_0000 | i as u64);
                let mut expected = r;
                expected.gpr[gpr] =
                    u64::from_le_bytes(r.ymm[xmm][lane * 8..lane * 8 + 8].try_into().unwrap());
                expected.rip += size as u64;
                s.machine.step(&mut p, &mut r).unwrap();
                // Source vector, including its upper half, and flags are kept.
                assert_eq!(r, expected, "imm={imm:?} gpr={gpr} xmm={xmm}");
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn qword_extract_stores_exactly_eight_bytes_at_unaligned_addresses() {
    // vmovq [rdi], xmm9 and vpextrq [rdi], xmm9, imm8
    let forms: [(&[u8], usize); 4] = [
        (&[0xc4, 0x61, 0xf9, 0x7e, 0x0f], 0),
        (&[0xc4, 0x63, 0xf9, 0x16, 0x0f, 0x01], 1),
        (&[0xc4, 0x63, 0xf9, 0x16, 0x0f, 0xfe], 0),
        (&[0xc4, 0x63, 0xf9, 0x16, 0x0f, 0xff], 1),
    ];
    for native in [false, true] {
        for (code, lane) in forms {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for offset in [1, 0xffd, 0xfff7] {
                let at = s.base + 0x10000 + offset;
                p.write(GuestVa(at - 1), &[0xa5; 10]).unwrap();
                let mut r = registers(&s);
                r.gpr[7] = at;
                let mut expected = r;
                expected.rip += code.len() as u64;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected, "code={code:x?} offset={offset:x}");
                // Read back through the second mapping of the same backing.
                let mut actual = [0; 10];
                p.read(GuestVa(at + 0x20000 - 1), &mut actual).unwrap();
                assert_eq!(actual[0], 0xa5);
                assert_eq!(actual[9], 0xa5);
                assert_eq!(actual[1..9], r.ymm[9][lane * 8..lane * 8 + 8]);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn qword_faults_leave_registers_and_memory_unchanged() {
    // (code, operand bytes, stores)
    let forms: [(&[u8], u64, bool); 9] = [
        (&[0xc5, 0xfa, 0x7e, 0x07], 8, false), // vector VMOVQ memory load
        (&[0xc5, 0xf9, 0xd6, 0x07], 8, true),  // vector VMOVQ memory store
        (&[0xc4, 0xe3, 0xfd, 0x00, 0x07, 0x1b], 32, false), // vpermq ymm0,[rdi],reverse
        (&[0xc4, 0xe2, 0x79, 0x59, 0x07], 8, false), // vpbroadcastq xmm0,[rdi]
        (&[0xc4, 0xe2, 0x7d, 0x59, 0x07], 8, false), // vpbroadcastq ymm0,[rdi]
        (&[0xc4, 0xe1, 0xf9, 0x6e, 0x07], 8, false), // vmovq xmm0,[rdi]
        (&[0xc5, 0xf1, 0xd4, 0x07], 16, false), // vpaddq xmm0,xmm1,[rdi]
        (&[0xc4, 0xe1, 0xf9, 0x7e, 0x07], 8, true), // vmovq [rdi],xmm0
        (&[0xc4, 0xe3, 0xf9, 0x16, 0x07, 0xff], 8, true), // vpextrq [rdi],xmm0,0xff
    ];
    for native in [false, true] {
        for (code, width, stores) in forms {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            p.write(GuestVa(s.stack - 8), &[0x69; 8]).unwrap();
            p.write(GuestVa(s.stack), &[0x96; 8]).unwrap();
            let mut addresses = vec![
                s.stack - width / 2,          // spans the data and stack mappings
                s.base + 0x40000,             // unmapped hole
                s.base + 0x40000 - width / 2, // runs into the hole
                (1 << 47) - width / 2,        // leaves the canonical profile
                u64::MAX - 3,                 // wraps
            ];
            if stores {
                addresses.push(s.base + 1); // readonly code mapping
            }
            for address in addresses {
                let mut r = registers(&s);
                r.gpr[7] = address;
                let before = r;
                assert!(
                    s.machine.step(&mut p, &mut r).is_err(),
                    "code={code:x?} address={address:x}"
                );
                assert_eq!(r, before);
            }
            let mut around = [0; 16];
            p.read(GuestVa(s.stack - 8), &mut around[..8]).unwrap();
            p.read(GuestVa(s.stack), &mut around[8..]).unwrap();
            assert_eq!(around[..8], [0x69; 8]);
            assert_eq!(around[8..], [0x96; 8]);
            let mut fetched = vec![0; code.len()];
            p.read(GuestVa(s.base), &mut fetched).unwrap();
            assert_eq!(fetched, code);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn qword_unrelated_encodings_are_refused() {
    for native in [false, true] {
        for code in [
            &[0x66, 0x0f, 0xd4, 0xc1][..],               // legacy PADDQ
            &[0x66, 0x48, 0x0f, 0x7e, 0xc0],             // legacy MOVQ r64,xmm
            &[0x66, 0x48, 0x0f, 0x3a, 0x16, 0xc0, 0x01], // legacy PEXTRQ
            &[0xc5, 0xf5, 0xd4, 0xc2],                   // VEX.256 VPADDQ
            &[0xc4, 0xe1, 0xfd, 0x6e, 0xc0],             // scalar load VEX.L=1
            &[0xc4, 0xe1, 0xf1, 0x6e, 0xc0],             // scalar load reserved vvvv
            &[0xf0, 0xc4, 0xe1, 0xf9, 0x6e, 0x07],       // LOCK scalar load
            &[0xc4, 0xe1, 0xfd, 0x7e, 0xc0],             // VMOVQ VEX.L=1
            &[0xc4, 0xe3, 0xfd, 0x16, 0xc0, 0x01],       // VPEXTRQ VEX.L=1
            &[0xc4, 0xe1, 0xf1, 0x7e, 0xc0],             // VMOVQ vvvv != 1111b
            &[0xc4, 0xe3, 0xf1, 0x16, 0xc0, 0x01],       // VPEXTRQ vvvv != 1111b
            &[0xc4, 0xe3, 0x79, 0x16, 0xc0, 0x01],       // W0: VPEXTRD
            &[0x62, 0xf1, 0xf5, 0x08, 0xd4, 0xc2],       // EVEX.128 VPADDQ
            &[0x62, 0xf1, 0xfd, 0x08, 0x7e, 0xc0],       // EVEX.128 VMOVQ
            &[0x62, 0xf3, 0xfd, 0x08, 0x16, 0xc0, 0x01], // EVEX.128 VPEXTRQ
            &[0xf0, 0xc4, 0xe1, 0xf9, 0x7e, 0x07],       // LOCK VMOVQ
            &[0xc4, 0xe3, 0xf9, 0x16, 0xc0],             // VPEXTRQ without imm8
        ] {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = registers(&s);
            r.gpr[7] = s.base + 0x10000;
            let before = r;
            assert_eq!(
                s.machine.step(&mut p, &mut r),
                Err(Error::UnsupportedInstruction),
                "{code:x?}"
            );
            assert_eq!(r, before);
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn qword_load_from_every_gpr_clears_all_upper_vector_bytes_and_keeps_flags() {
    for native in [false, true] {
        let mut code = Vec::new();
        for xmm in 0..16 {
            for gpr in 0..16 {
                let mut instruction = extract(gpr, xmm, None);
                instruction[3] = 0x6e; // VEX.128.66.0F.W1: xmm <- r64/m64.
                code.extend(instruction);
            }
        }
        let s = setup(&code, native, &[]);
        let mut p = s.c.enter().unwrap();
        for xmm in 0..16 {
            for gpr in 0..16 {
                let mut r = registers(&s);
                r.rip += ((xmm * 16 + gpr) * 5) as u64;
                r.gpr = std::array::from_fn(|i| 0xfedc_ba98_7654_0000 | i as u64);
                let mut expected = r;
                expected.ymm[xmm] = [0; 32];
                expected.ymm[xmm][..8].copy_from_slice(&r.gpr[gpr].to_le_bytes());
                expected.rip += 5;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected, "xmm={xmm} gpr={gpr}");
            }
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn qword_load_reads_exactly_eight_bytes_even_at_the_mapping_end() {
    for native in [false, true] {
        let s = setup(&[0xc4, 0xe1, 0xf9, 0x6e, 0x07], native, &[]);
        let mut p = s.c.enter().unwrap();
        for at in [s.base + 0x10001, s.base + 0x10ffd, s.stack - 8] {
            let input = 0xfedc_ba98_7654_3210u64.to_le_bytes();
            p.write(GuestVa(at), &input).unwrap();
            let mut r = registers(&s);
            r.gpr[7] = at;
            let mut expected = r;
            expected.ymm[0] = [0; 32];
            expected.ymm[0][..8].copy_from_slice(&input);
            expected.rip += 5;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
            let mut after = [0; 8];
            p.read(GuestVa(at), &mut after).unwrap();
            assert_eq!(after, input);
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn qword_broadcast_register_pairs_repeat_only_low_lane_and_clear_upper_bytes() {
    for native in [false, true] {
        for width in [16, 32] {
            let code: Vec<_> = (0..=255u8)
                .flat_map(|n| {
                    let (dst, src) = (n >> 4, n & 15);
                    [
                        0xc4,
                        (if dst < 8 { 0x80 } else { 0 })
                            | 0x40
                            | (if src < 8 { 0x20 } else { 0 })
                            | 2,
                        if width == 16 { 0x79 } else { 0x7d },
                        0x59,
                        0xc0 | ((dst & 7) << 3) | (src & 7),
                    ]
                })
                .collect();
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for n in 0..256 {
                let (dst, src) = (n >> 4, n & 15);
                let mut r = registers(&s);
                r.rip += n as u64 * 5;
                let mut expected = r;
                expected.ymm[dst] = [0; 32];
                for i in 0..width {
                    expected.ymm[dst][i] = r.ymm[src][i % 8];
                }
                expected.rip += 5;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn qword_broadcast_reads_one_unaligned_or_boundary_quadword() {
    for native in [false, true] {
        for width in [16, 32] {
            let s = setup(
                &[
                    0xc4,
                    0xe2,
                    if width == 16 { 0x79 } else { 0x7d },
                    0x59,
                    0x07,
                ],
                native,
                &[],
            );
            let mut p = s.c.enter().unwrap();
            for at in [s.base + 0x10001, s.base + 0x10ffd, s.stack - 8] {
                let input = 0x8877_6655_4433_2211u64.to_le_bytes();
                p.write(GuestVa(at), &input).unwrap();
                let mut r = registers(&s);
                r.gpr[7] = at;
                let mut expected = r;
                expected.ymm[0] = [0; 32];
                for i in 0..width {
                    expected.ymm[0][i] = input[i % 8];
                }
                expected.rip += 5;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
            }
            p.exit();
            close(&s);
        }
    }
}

#[test]
fn qword_broadcast_reserved_encodings_are_refused() {
    for native in [false, true] {
        for code in [
            &[0xc4, 0xe2, 0x71, 0x59, 0xc0][..],   // reserved vvvv
            &[0xc4, 0xe2, 0xf9, 0x59, 0xc0],       // W1
            &[0xf0, 0xc4, 0xe2, 0x79, 0x59, 0x07], // LOCK
            &[0x62, 0xf2, 0xfd, 0x08, 0x59, 0xc0], // EVEX
        ] {
            let s = setup(code, native, &[]);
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

fn permute(dst: u8, src: u8, select: u8) -> [u8; 6] {
    [
        0xc4,
        (if dst < 8 { 0x80 } else { 0 }) | 0x40 | (if src < 8 { 0x20 } else { 0 }) | 3,
        0xfd,
        0,
        0xc0 | ((dst & 7) << 3) | (src & 7),
        select,
    ]
}

#[test]
fn qword_permute_all_selectors_and_register_pairs_use_the_old_full_source() {
    for native in [false, true] {
        // Every imm8 on distinct/aliased high and low registers; every pair
        // separately covers extended ModRM encodings with asymmetric selectors.
        let cases: Vec<_> = (0..=255u8)
            .flat_map(|imm| [(0, 1, imm), (11, 11, imm), (15, 0, imm)])
            .chain((0..=255u8).map(|pair| (pair >> 4, pair & 15, 0x1b)))
            .collect();
        let code: Vec<_> = cases
            .iter()
            .flat_map(|&(dst, src, imm)| permute(dst, src, imm))
            .collect();
        let s = setup(&code, native, &[]);
        let mut p = s.c.enter().unwrap();
        for (i, &(dst, src, imm)) in cases.iter().enumerate() {
            let mut r = registers(&s);
            r.rip += i as u64 * 6;
            let mut expected = r;
            for lane in 0..4 {
                let selected = ((imm >> (2 * lane)) & 3) as usize;
                expected.ymm[dst as usize][lane * 8..lane * 8 + 8]
                    .copy_from_slice(&r.ymm[src as usize][selected * 8..selected * 8 + 8]);
            }
            expected.rip += 6;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn qword_permute_memory_reads_exact_full_width_and_rejects_reserved_forms() {
    for native in [false, true] {
        let s = setup(&[0xc4, 0xe3, 0xfd, 0, 0x07, 0x1b], native, &[]);
        let mut p = s.c.enter().unwrap();
        for at in [s.base + 0x10001, s.base + 0x10ff1, s.stack - 32] {
            let input: [u8; 32] = std::array::from_fn(|i| i as u8);
            p.write(GuestVa(at), &input).unwrap();
            let mut r = registers(&s);
            r.gpr[7] = at;
            let mut expected = r;
            for lane in 0..4 {
                expected.ymm[0][lane * 8..lane * 8 + 8]
                    .copy_from_slice(&input[(3 - lane) * 8..(4 - lane) * 8]);
            }
            expected.rip += 6;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r, expected);
        }
        p.exit();
        close(&s);
        for code in [
            &[0xc4, 0xe3, 0xf9, 0, 0xc0, 0][..],   // VEX.L=0
            &[0xc4, 0xe3, 0xf5, 0, 0xc0, 0],       // reserved vvvv
            &[0xf0, 0xc4, 0xe3, 0xfd, 0, 0x07, 0], // LOCK
            &[0xc4, 0xe3, 0xfd, 0, 0xc0],          // missing immediate
        ] {
            let s = setup(code, native, &[]);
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

#[test]
fn qword_vector_moves_preserve_source_and_zero_high_lanes_for_all_pairs() {
    for native in [false, true] {
        for (opcode, prefix) in [(0x7e, 0x7a), (0xd6, 0x79)] {
            let code: Vec<_> = (0..=255u8)
                .flat_map(|n| {
                    let (reg, rm) = (n >> 4, n & 15);
                    [
                        0xc4,
                        (if reg < 8 { 0x80 } else { 0 })
                            | 0x40
                            | (if rm < 8 { 0x20 } else { 0 })
                            | 1,
                        prefix,
                        opcode,
                        0xc0 | ((reg & 7) << 3) | (rm & 7),
                    ]
                })
                .collect();
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            for n in 0..256 {
                let (reg, rm) = (n >> 4, n & 15);
                let (dst, src) = if opcode == 0x7e { (reg, rm) } else { (rm, reg) };
                let mut r = registers(&s);
                r.rip += n as u64 * 5;
                let mut expected = r;
                expected.ymm[dst] = [0; 32];
                expected.ymm[dst][..8].copy_from_slice(&r.ymm[src][..8]);
                expected.rip += 5;
                s.machine.step(&mut p, &mut r).unwrap();
                assert_eq!(r, expected);
            }
            p.exit();
            close(&s);
        }
        let s = setup(
            &[0xc5, 0xfa, 0x7e, 0x07, 0xc5, 0xf9, 0xd6, 0x06],
            native,
            &[],
        );
        let mut p = s.c.enter().unwrap();
        let at = s.stack - 8;
        let input = 0x8877_6655_4433_2211u64.to_le_bytes();
        p.write(GuestVa(at), &input).unwrap();
        let out = s.base + 0x10001;
        p.write(GuestVa(out - 1), &[0xa5; 10]).unwrap();
        let mut r = registers(&s);
        r.gpr[7] = at;
        r.gpr[6] = out;
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(&r.ymm[0][..8], &input);
        assert_eq!(&r.ymm[0][8..], &[0; 24]);
        let before = r;
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r.ymm, before.ymm);
        assert_eq!(r.flags, before.flags);
        let mut got = [0; 10];
        p.read(GuestVa(out - 1), &mut got).unwrap();
        assert_eq!(got[0], 0xa5);
        assert_eq!(got[9], 0xa5);
        assert_eq!(&got[1..9], &input);
        p.exit();
        close(&s);
    }
}
