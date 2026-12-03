//! NGG stages decoded from authored PM4 streams through the command decoder:
//! register writes in all three spaces, multi-register packets, and state
//! that `CLEAR_STATE` makes missing.

use nw_gpu::{
    decode::{Op, Queue, decode},
    ngg::{
        InputPrimitive, NggError, NggRegister, NggRegisters, NggStage, OutputPrimitive,
        Passthrough, PositionSpace, ProvokingVertex, SubgroupLimits, WaveSize,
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
        // PA_SU_SC_MODE_CNTL and PA_CL_VTE_CNTL in one packet, after an
        // unrelated register.
        set(op::SET_CONTEXT_REG, 0x204, &[0xFFFF_FFFF, mode_cntl, 0x43F]),
        set(op::SET_CONTEXT_REG, 0x1FF, &[96]),
        set(op::SET_CONTEXT_REG, 0x291, &[96 | 32 << 11 | 64 << 22]),
        set(op::SET_CONTEXT_REG, 0x29B, &[2]),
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
    let first = NggStage {
        wave: WaveSize::Wave64,
        lds_bytes: 4096,
        vgprs: 64,
        user_sgprs: 12,
        es_vgpr_components: 1,
        gs_vgpr_components: 2,
        geometry_shader: false,
        fast_launch: false,
        passthrough: Passthrough::Off,
        limits: SubgroupLimits {
            vertices: 96,
            primitives: 32,
            instanced_primitives: 64,
            output_vertices: 96,
            amplification: 2,
            threads: 64,
            group_primitives: 32,
            group_vertices: 96,
            break_at_instance_end: true,
        },
        input: InputPrimitive::TriStrip,
        output: OutputPrimitive::TriStrip,
        provoking: ProvokingVertex::First,
        position: PositionSpace::Clip,
    };
    let third = NggStage {
        wave: WaveSize::Wave32,
        // RSRC1.VGPRS = 15 in wave32 granules of 8.
        vgprs: 128,
        passthrough: Passthrough::NoMessage,
        provoking: ProvokingVertex::Last,
        ..first
    };
    assert_eq!(
        stages(&stream()),
        [
            Ok(first),
            Err(NggError::Missing(NggRegister::VgtShaderStagesEn)),
            Ok(third),
        ]
    );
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
    // Tessellation stages enabled.
    let mut words = stream();
    words.truncate(words.len() - draw().len());
    words.extend(context(2 << 3 | 1 << 13 | 1 << 2, 0));
    words.extend(draw());
    assert_eq!(
        stages(&words)[2],
        Err(NggError::Unsupported {
            register: NggRegister::VgtShaderStagesEn,
            field: "HS_EN",
            value: 1,
        })
    );
}
