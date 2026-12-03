//! NGG stages decoded from authored PM4 streams through the command decoder:
//! register writes in all three spaces, multi-register packets, and state
//! that `CLEAR_STATE` resets to its clear-state values.

use nw_gpu::{
    decode::{Op, Queue, decode},
    ngg::{
        ExportFormat, InputPrimitive, NggError, NggRegister, NggRegisters, NggStage,
        OutputPrimitive, Passthrough, PositionSpace, ProvokingVertex, SubgroupLimits, WaveSize,
    },
    pm4::op,
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BASE: u64 = 0x10_0000;

fn packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = vec![type3_header(payload.len() as u32 + 1, opcode, 0, false, false).unwrap()];
    words.extend_from_slice(payload);
    words
}

fn set(opcode: u32, offset: u32, values: &[u32]) -> Vec<u32> {
    packet(opcode, &[&[offset], values].concat())
}

fn draw() -> Vec<u32> {
    [
        packet(op::NUM_INSTANCES, &[1]),
        packet(op::DRAW_INDEX_AUTO, &[3, 2]),
    ]
    .concat()
}

/// The NGG stage at every draw of `words`, decoded from the registers the
/// stream wrote before it.
fn stages(words: &[u32]) -> Vec<Result<NggStage, NggError>> {
    let size = 0x1_0000;
    let memory = Memory::new(size);
    let backing = memory.allocate(size).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(BASE), size as u64).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    memory.write_exact(GuestVa(BASE), &bytes).unwrap();
    let decoded = decode(&memory, Queue::Graphics, GuestVa(BASE), words.len() as u32).unwrap();
    let mut registers = NggRegisters::default();
    let mut stages = Vec::new();
    for command in &decoded.commands {
        if let Op::Draw(_) = command.op {
            stages.push(NggStage::decode(&registers));
        }
        registers.apply(&command.op, &decoded.data);
    }
    stages
}

/// Context registers of a wave64 triangle-list stage; `stages_en` and
/// `mode_cntl` vary.
fn context(stages_en: u32, mode_cntl: u32) -> Vec<u32> {
    [
        // SPI_VS_OUT_CONFIG: three parameters.
        set(op::SET_CONTEXT_REG, 0x1B1, &[2 << 1]),
        // SPI_SHADER_IDX_FORMAT and SPI_SHADER_POS_FORMAT (pos0 4COMP).
        set(op::SET_CONTEXT_REG, 0x1C2, &[1, 4]),
        // PA_SU_SC_MODE_CNTL, PA_CL_VTE_CNTL and PA_CL_VS_OUT_CNTL in one
        // packet, after an unrelated register.
        set(
            op::SET_CONTEXT_REG,
            0x204,
            &[0xFFFF_FFFF, mode_cntl, 0x43F, 0],
        ),
        set(op::SET_CONTEXT_REG, 0x20E, &[0]),
        set(op::SET_CONTEXT_REG, 0x1FF, &[96]),
        // VGT_GS_ONCHIP_CNTL and PA_SC_MODE_CNTL_0.
        set(op::SET_CONTEXT_REG, 0x291, &[96 | 32 << 11 | 64 << 22, 0]),
        set(op::SET_CONTEXT_REG, 0x29B, &[2]),
        // VGT_PRIMITIVEID_EN: primitive ids on.
        set(op::SET_CONTEXT_REG, 0x2A1, &[1]),
        // GE_NGG_SUBGRP_CNTL and VGT_SHADER_STAGES_EN, around an unrelated
        // register.
        set(
            op::SET_CONTEXT_REG,
            0x2D3,
            &[2 | 64 << 9, 0xFFFF_FFFF, stages_en],
        ),
    ]
    .concat()
}

fn stream() -> Vec<u32> {
    let ngg = 2 << 3 | 1 << 13;
    [
        // SPI_SHADER_PGM_RSRC1_GS and RSRC2_GS: 64 VGPRs in wave64,
        // GS_VGPR_COMP_CNT 2; 12 user SGPRs, ES_VGPR_COMP_CNT 1, 4 KiB LDS.
        set(
            op::SET_SH_REG,
            0x8A,
            &[15 | 2 << 29, 12 << 1 | 1 << 16 | 8 << 19],
        ),
        // SPI_SHADER_PGM_LO_ES and HI_ES.
        set(op::SET_SH_REG, 0xC8, &[0x0020_0000, 0x01]),
        set(op::SET_UCONFIG_REG, 0x242, &[6]),
        set(op::SET_UCONFIG_REG, 0x25B, &[32 | 96 << 9 | 1 << 18]),
        context(ngg, 0),
        draw(),
        packet(op::CLEAR_STATE, &[0]),
        draw(),
        // Wave32, passthrough without the allocation message, provoking
        // vertex last. SH and uconfig registers survived CLEAR_STATE.
        context(ngg | 1 << 22 | 3 << 25, 1 << 19),
        draw(),
    ]
    .concat()
}

#[test]
fn draws_see_the_registers_written_before_them() {
    let stages = stages(&stream());
    assert_eq!(stages.len(), 3);
    let first = stages[0].unwrap();
    let m = first.module;
    assert_eq!(
        (m.wave, m.lds_bytes, m.user_sgprs, first.vgprs),
        (WaveSize::Wave64, 4096, 12, 64)
    );
    assert_eq!((m.es_vgpr_components, m.gs_vgpr_components), (1, 2));
    assert_eq!(first.program, 1 << 40 | 0x0020_0000 << 8);
    assert_eq!(
        first.limits,
        SubgroupLimits {
            vertices: 96,
            primitives: 32,
            instanced_primitives: 64,
            output_vertices: 96,
            amplification: 2,
            threads: 64,
            group_primitives: 32,
            group_vertices: 96,
            break_at_instance_end: true,
        }
    );
    assert_eq!(
        (first.input, m.output, m.provoking, m.passthrough),
        (
            InputPrimitive::TriStrip,
            OutputPrimitive::TriStrip,
            ProvokingVertex::First,
            Passthrough::Off
        )
    );
    assert_eq!(m.transform.position_space(), Some(PositionSpace::Clip));
    assert_eq!(m.exports.param_count_minus_one, 2);
    assert_eq!(m.exports.positions[0], ExportFormat::FourComponents);
    assert_eq!(m.exports.index, ExportFormat::OneComponent);
    assert!(m.primitive_id);
    assert!(first.cleared.is_empty());

    // After CLEAR_STATE, VGT_SHADER_STAGES_EN holds its clear-state 0: the
    // legacy pipeline.
    assert_eq!(
        stages[1],
        Err(NggError::Unsupported {
            register: NggRegister::VgtShaderStagesEn,
            field: "PRIMGEN_EN",
            value: 0,
        })
    );

    let third = stages[2].unwrap();
    // RSRC1.VGPRS = 15 in wave32 granules of 8.
    assert_eq!((third.module.wave, third.vgprs), (WaveSize::Wave32, 128));
    assert_eq!(third.module.passthrough, Passthrough::NoMessage);
    assert_eq!(third.module.provoking, ProvokingVertex::Last);
    // Everything else matches the first draw.
    let mut same = third;
    same.module.wave = WaveSize::Wave64;
    same.vgprs = 64;
    same.module.passthrough = Passthrough::Off;
    same.module.provoking = ProvokingVertex::First;
    assert_eq!(same, first);
}

/// A stream that relies on the clear-state values, as drivers do when they
/// skip writes equal to them: after CLEAR_STATE, PA_SU_SC_MODE_CNTL,
/// PA_SC_MODE_CNTL_0, PA_CL_VS_OUT_CNTL, PA_CL_NGG_CNTL and
/// VGT_PRIMITIVEID_EN are not written again.
#[test]
fn draws_after_clear_state_see_the_clear_state_values() {
    let ngg = 2 << 3 | 1 << 13;
    let words = [
        set(op::SET_SH_REG, 0x8A, &[15, 12 << 1 | 8 << 19]),
        set(op::SET_SH_REG, 0xC8, &[0x0020_0000, 0x01]),
        set(op::SET_UCONFIG_REG, 0x242, &[6]),
        set(op::SET_UCONFIG_REG, 0x25B, &[32 | 96 << 9]),
        packet(op::CLEAR_STATE, &[0]),
        set(op::SET_CONTEXT_REG, 0x1B1, &[2 << 1]),
        set(op::SET_CONTEXT_REG, 0x1C2, &[1, 4]),
        set(op::SET_CONTEXT_REG, 0x206, &[0x43F]),
        set(op::SET_CONTEXT_REG, 0x1FF, &[96]),
        set(op::SET_CONTEXT_REG, 0x291, &[96 | 32 << 11 | 64 << 22]),
        set(op::SET_CONTEXT_REG, 0x29B, &[2]),
        set(op::SET_CONTEXT_REG, 0x2D3, &[2]),
        set(op::SET_CONTEXT_REG, 0x2D5, &[ngg]),
        draw(),
    ]
    .concat();
    let stage = stages(&words)[0].unwrap();
    let cleared: Vec<_> = NggRegister::ALL
        .into_iter()
        .filter(|&r| stage.cleared.contains(r))
        .collect();
    assert_eq!(
        cleared,
        [
            NggRegister::VgtPrimitiveidEn,
            NggRegister::PaSuScModeCntl,
            NggRegister::PaScModeCntl0,
            NggRegister::PaClVsOutCntl,
            NggRegister::PaClNggCntl,
        ]
    );
    assert_eq!(stage.module.provoking, ProvokingVertex::First);
    assert!(!stage.module.primitive_id && !stage.module.line_stipple);
}

#[test]
fn a_draw_without_ngg_registers_reports_the_first_missing_one() {
    let words = [set(op::SET_UCONFIG_REG, 0x25B, &[32 | 96 << 9]), draw()].concat();
    assert_eq!(
        stages(&words),
        [Err(NggError::Missing(NggRegister::SpiShaderPgmRsrc1Gs))]
    );
}

#[test]
fn unsupported_values_from_a_stream_name_their_field() {
    let mut words = stream();
    words.truncate(words.len() - draw().len());
    // Tessellation stages enabled, then an API geometry shader.
    words.extend(context(2 << 3 | 1 << 13 | 1 << 2, 0));
    words.extend(draw());
    words.extend(context(2 << 3 | 1 << 13 | 1 << 5, 0));
    words.extend(draw());
    let stages = stages(&words);
    let unsupported = |field| {
        Err(NggError::Unsupported {
            register: NggRegister::VgtShaderStagesEn,
            field,
            value: 1,
        })
    };
    assert_eq!(stages[2], unsupported("HS_EN"));
    assert_eq!(stages[3], unsupported("GS_EN"));
}
