// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; extraction, API hardening and formatting.
// See RPS5E_PROVENANCE.json and docs/RPS5E_REUSE.md for source and changes.

//! Golden tests on hand-assembled encodings and synthetic programs.

use nw_shader::*;

fn one(words: &[u32]) -> Instruction {
    decode_instruction(0, words).unwrap()
}

#[test]
fn scalar_memory() {
    // s_load_dwordx2 s[24:25], s[14:15], null
    let i = one(&[0xF404_0607, 0xFA00_0000]);
    assert_eq!(
        (i.encoding, i.opcode),
        (Encoding::Smem, Opcode::SLoadDwordx2)
    );
    assert_eq!(i.sources, vec![Operand::scalar(14), Operand::encoded(125)]);
    assert_eq!(
        i.destinations,
        vec![Operand::scalar(24), Operand::scalar(25)]
    );
    match i.control {
        Some(Control::ScalarMemory(c)) => {
            assert_eq!(
                (
                    c.destination_count,
                    c.immediate_offset_bytes,
                    c.dynamic_offset_register
                ),
                (2, 0, None)
            )
        }
        c => panic!("{c:?}"),
    }
    // s_buffer_load_dwordx4 s[28:31], s[8:11], 0x10
    let i = one(&[0xF428_0704, 0xFA00_0010]);
    assert_eq!(i.opcode, Opcode::SBufferLoadDwordx4);
    assert!(matches!(
        i.control,
        Some(Control::ScalarMemory(ScalarMemoryControl {
            immediate_offset_bytes: 16,
            ..
        }))
    ));
}

#[test]
fn dpp_forms() {
    // v_mov_b32 v0, v1 dpp quad_perm / row_shr:1
    let i = one(&[0x7E00_02FA, 0xFF01_1101]);
    assert!(matches!(
        i.control,
        Some(Control::Dpp(DppControl {
            control: 0x111,
            row_mask: 0xF,
            bank_mask: 0xF,
            ..
        }))
    ));
    assert_eq!(i.sources, vec![Operand::vector(1)]);
    // DPP8 with fetch-inactive.
    let i = one(&[0x7E00_02EA, 0x0000_0001]);
    assert!(matches!(
        i.control,
        Some(Control::Dpp8(Dpp8Control {
            fetch_inactive: true,
            ..
        }))
    ));
}

#[test]
fn vop3p() {
    let i = one(&[0xCC0E_4005, 0x1C0E_0501]);
    assert_eq!((i.encoding, i.opcode), (Encoding::Vop3p, Opcode::VPkFmaF16));
    assert_eq!(
        i.sources,
        vec![Operand::vector(1), Operand::vector(2), Operand::vector(3)]
    );
    assert!(matches!(
        i.control,
        Some(Control::Vop3p(Vop3pControl {
            op_sel_hi_mask: 7,
            op_sel_mask: 0,
            ..
        }))
    ));
}
