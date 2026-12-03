use super::*;
use NggRegister as R;

/// Field positions used below, from gfx103.json.
const PRIMGEN_EN: u32 = 1 << 13;
const ES_REAL: u32 = 2 << 3;
const GS_EN: u32 = 1 << 5;
const FAST_LAUNCH: u32 = 1 << 19;
const GS_W32_EN: u32 = 1 << 22;
const PASSTHRU_EN: u32 = 1 << 25;
const PASSTHRU_NO_MSG: u32 = 1 << 26;
const CLIP: u32 = 0x3F | 1 << 10;

/// A wave64 vertex-pipeline NGG stage as Mesa programs one, with fields
/// this decoder ignores (FLOAT_MODE, DX10_CLAMP, MAX_PRIMGRP_IN_WAVE) set.
fn baseline() -> NggRegisters {
    let mut r = NggRegisters::default();
    r.set(R::SpiShaderPgmRsrc1Gs, 7 | 0xC0 << 12 | 1 << 21 | 1 << 29);
    r.set(R::SpiShaderPgmRsrc2Gs, 8 << 1 | 3 << 16 | 16 << 19);
    r.set(R::VgtShaderStagesEn, ES_REAL | PRIMGEN_EN | 2 << 15);
    r.set(R::GeCntl, 128 | 256 << 9);
    r.set(R::GeNggSubgrpCntl, 1);
    r.set(R::GeMaxOutputPerSubgroup, 128);
    r.set(R::VgtGsOnchipCntl, 128 | 64 << 11 | 256 << 22);
    r.set(R::VgtPrimitiveType, 4);
    r.set(R::VgtGsOutPrimType, 2);
    r.set(R::PaClVteCntl, CLIP);
    r.set(R::PaSuScModeCntl, 0);
    r
}

fn expected() -> NggStage {
    NggStage {
        wave: WaveSize::Wave64,
        lds_bytes: 16 * 512,
        vgprs: 32,
        user_sgprs: 8,
        es_vgpr_components: 3,
        gs_vgpr_components: 1,
        geometry_shader: false,
        fast_launch: false,
        passthrough: Passthrough::Off,
        limits: SubgroupLimits {
            vertices: 128,
            primitives: 64,
            instanced_primitives: 256,
            output_vertices: 128,
            amplification: 1,
            threads: 0,
            group_primitives: 128,
            group_vertices: 256,
            break_at_instance_end: false,
        },
        input: InputPrimitive::TriList,
        output: OutputPrimitive::TriStrip,
        provoking: ProvokingVertex::First,
        position: PositionSpace::Clip,
    }
}

/// The baseline with `register` replaced by `value`.
fn with(register: NggRegister, value: u32) -> Result<NggStage, NggError> {
    let mut r = baseline();
    r.set(register, value);
    NggStage::decode(&r)
}

/// The baseline with `register`'s bits `lo..=hi` replaced by `field`.
fn with_field(register: NggRegister, lo: u32, hi: u32, field: u32) -> Result<NggStage, NggError> {
    let mask = (u32::MAX >> (31 - (hi - lo))) << lo;
    let value = baseline().get(register).unwrap() & !mask | field << lo;
    with(register, value)
}

fn rejected(register: NggRegister, field: &'static str, value: u32) -> Result<NggStage, NggError> {
    Err(NggError::Unsupported {
        register,
        field,
        value,
    })
}

#[test]
fn baseline_decodes_every_field() {
    assert_eq!(NggStage::decode(&baseline()), Ok(expected()));
}

#[test]
fn every_register_is_required() {
    for register in NggRegister::ALL {
        let mut r = baseline();
        r.0[register as usize] = None;
        assert_eq!(
            NggStage::decode(&r),
            Err(NggError::Missing(register)),
            "{register:?}"
        );
    }
    assert_eq!(
        NggStage::decode(&NggRegisters::default()),
        Err(NggError::Missing(R::SpiShaderPgmRsrc1Gs))
    );
}

#[test]
fn reserved_bits_are_rejected_one_at_a_time() {
    for register in NggRegister::ALL {
        for bit in 0..32 {
            let mask = 1 << bit;
            if register.reserved() & mask == 0 {
                continue;
            }
            let value = baseline().get(register).unwrap() | mask;
            assert_eq!(
                with(register, value),
                rejected(register, "reserved", mask),
                "{register:?} bit {bit}"
            );
        }
    }
    // Undefined bits worked out from gfx103.json independently of the masks.
    let undefined = [
        (R::SpiShaderPgmRsrc1Gs, 22),
        (R::SpiShaderPgmRsrc1Gs, 28),
        (R::VgtShaderStagesEn, 27),
        (R::VgtShaderStagesEn, 31),
        (R::GeCntl, 20),
        (R::GeNggSubgrpCntl, 18),
        (R::GeMaxOutputPerSubgroup, 10),
        (R::VgtPrimitiveType, 6),
        (R::VgtGsOutPrimType, 6),
        (R::VgtGsOutPrimType, 14),
        (R::VgtGsOutPrimType, 28),
        (R::PaClVteCntl, 6),
        (R::PaClVteCntl, 12),
    ];
    for (register, bit) in undefined {
        let value = baseline().get(register).unwrap() | 1 << bit;
        assert_eq!(
            with(register, value),
            rejected(register, "reserved", 1 << bit),
            "{register:?} bit {bit}"
        );
    }
    // The defined fields of each layout are not reserved.
    assert_eq!(R::SpiShaderPgmRsrc2Gs.reserved(), 0);
    assert_eq!(R::VgtGsOnchipCntl.reserved(), 0);
    assert_eq!(R::VgtShaderStagesEn.reserved().trailing_zeros(), 27);
    assert_eq!(R::GeCntl.reserved().trailing_zeros(), 20);
}

#[test]
fn unmodelled_fields_are_rejected_by_name() {
    for (register, mask, field) in UNSUPPORTED {
        // Lowest and highest bit of each field.
        for bit in [mask.trailing_zeros(), 31 - mask.leading_zeros()] {
            let value = baseline().get(register).unwrap() | 1 << bit;
            assert_eq!(
                with(register, value),
                rejected(register, field, 1 << (bit - mask.trailing_zeros())),
                "{field}"
            );
        }
    }
    // The table's bit ranges, worked out from gfx103.json independently.
    let fields = [
        (R::SpiShaderPgmRsrc1Gs, 20, 20, "PRIV"),
        (R::SpiShaderPgmRsrc2Gs, 0, 0, "SCRATCH_EN"),
        (R::SpiShaderPgmRsrc2Gs, 6, 6, "TRAP_PRESENT"),
        (R::SpiShaderPgmRsrc2Gs, 7, 15, "EXCP_EN"),
        (R::SpiShaderPgmRsrc2Gs, 18, 18, "OC_LDS_EN"),
        (R::SpiShaderPgmRsrc2Gs, 28, 31, "SHARED_VGPR_CNT"),
        (R::VgtShaderStagesEn, 0, 1, "LS_EN"),
        (R::VgtShaderStagesEn, 2, 2, "HS_EN"),
        (R::VgtShaderStagesEn, 6, 7, "VS_EN"),
        (R::VgtShaderStagesEn, 8, 8, "DYNAMIC_HS"),
        (R::VgtShaderStagesEn, 9, 9, "DISPATCH_DRAW_EN"),
        (R::VgtShaderStagesEn, 24, 24, "NGG_WAVE_ID_EN"),
    ];
    for (register, lo, hi, field) in fields {
        assert_eq!(
            with_field(register, lo, hi, 1),
            rejected(register, field, 1)
        );
        let all = u32::MAX >> (31 - (hi - lo));
        assert_eq!(
            with_field(register, lo, hi, all),
            rejected(register, field, all)
        );
    }
}

#[test]
fn wave_size_and_vgpr_count() {
    let stages = ES_REAL | PRIMGEN_EN;
    let wave32 = |vgprs| {
        let mut r = baseline();
        r.set(R::VgtShaderStagesEn, stages | GS_W32_EN);
        r.set(R::SpiShaderPgmRsrc1Gs, vgprs);
        NggStage::decode(&r)
    };
    let w32 = wave32(0).unwrap();
    assert_eq!(
        (w32.wave, w32.wave.lanes(), w32.vgprs),
        (WaveSize::Wave32, 32, 8)
    );
    assert_eq!(wave32(31).unwrap().vgprs, 256);
    assert_eq!(wave32(32), rejected(R::SpiShaderPgmRsrc1Gs, "VGPRS", 32));
    assert_eq!(wave32(63), rejected(R::SpiShaderPgmRsrc1Gs, "VGPRS", 63));
    // Wave64: granules of 4, so every encoding is at most 256.
    for (field, vgprs) in [(0, 4), (31, 128), (63, 256)] {
        let stage = with(R::SpiShaderPgmRsrc1Gs, field).unwrap();
        assert_eq!((stage.wave.lanes(), stage.vgprs), (64, vgprs));
    }
    // Only GS_W32_EN selects the NGG wave size, not HS_ or VS_W32_EN.
    assert_eq!(
        with(R::VgtShaderStagesEn, stages | 1 << 21 | 1 << 23)
            .unwrap()
            .wave,
        WaveSize::Wave64
    );
}

#[test]
fn user_sgprs_lds_and_vgpr_components() {
    let user = |count: u32| {
        let base = baseline().get(R::SpiShaderPgmRsrc2Gs).unwrap() & !(31 << 1 | 1 << 27);
        with(
            R::SpiShaderPgmRsrc2Gs,
            base | (count & 31) << 1 | (count >> 5) << 27,
        )
    };
    assert_eq!(user(0).unwrap().user_sgprs, 0);
    assert_eq!(user(31).unwrap().user_sgprs, 31);
    // USER_SGPR_MSB is bit 5 of the count.
    assert_eq!(user(32).unwrap().user_sgprs, 32);
    assert_eq!(user(33), rejected(R::SpiShaderPgmRsrc2Gs, "USER_SGPR", 33));
    assert_eq!(user(63), rejected(R::SpiShaderPgmRsrc2Gs, "USER_SGPR", 63));

    for (field, bytes) in [(0, 0), (1, 512), (128, 65536)] {
        assert_eq!(
            with_field(R::SpiShaderPgmRsrc2Gs, 19, 26, field)
                .unwrap()
                .lds_bytes,
            bytes
        );
    }
    for field in [129, 255] {
        assert_eq!(
            with_field(R::SpiShaderPgmRsrc2Gs, 19, 26, field),
            rejected(R::SpiShaderPgmRsrc2Gs, "LDS_SIZE", field)
        );
    }

    for count in 0..4 {
        let es = with_field(R::SpiShaderPgmRsrc2Gs, 16, 17, count).unwrap();
        assert_eq!(
            (es.es_vgpr_components, es.gs_vgpr_components),
            (count as u8, 1)
        );
        let gs = with_field(R::SpiShaderPgmRsrc1Gs, 29, 30, count).unwrap();
        assert_eq!(
            (gs.es_vgpr_components, gs.gs_vgpr_components),
            (3, count as u8)
        );
    }
}

#[test]
fn stage_combinations() {
    let stages = |value| with(R::VgtShaderStagesEn, value);
    // Not NGG: the legacy pipeline.
    assert_eq!(
        stages(ES_REAL),
        rejected(R::VgtShaderStagesEn, "PRIMGEN_EN", 0)
    );
    // ES_EN must be ES_STAGE_REAL without fast launch.
    for es in [0, 1, 3] {
        assert_eq!(
            stages(PRIMGEN_EN | es << 3),
            rejected(R::VgtShaderStagesEn, "ES_EN", es)
        );
    }
    // An API geometry shader merged in.
    let gs = stages(ES_REAL | PRIMGEN_EN | GS_EN).unwrap();
    assert!(gs.geometry_shader && !gs.fast_launch);

    // Fast launch: GS on, ES off; modes 2 and 3 are not GFX10.3.
    let fast = stages(PRIMGEN_EN | GS_EN | FAST_LAUNCH).unwrap();
    assert!(fast.fast_launch && fast.geometry_shader);
    assert_eq!(
        stages(PRIMGEN_EN | GS_EN | ES_REAL | FAST_LAUNCH),
        rejected(R::VgtShaderStagesEn, "ES_EN", 2)
    );
    assert_eq!(
        stages(PRIMGEN_EN | FAST_LAUNCH),
        rejected(R::VgtShaderStagesEn, "GS_EN", 0)
    );
    for mode in [2, 3] {
        assert_eq!(
            stages(PRIMGEN_EN | GS_EN | mode << 19),
            rejected(R::VgtShaderStagesEn, "GS_FAST_LAUNCH", mode)
        );
    }

    // Passthrough.
    let base = ES_REAL | PRIMGEN_EN;
    assert_eq!(
        stages(base | PASSTHRU_EN).unwrap().passthrough,
        Passthrough::On
    );
    assert_eq!(
        stages(base | PASSTHRU_EN | PASSTHRU_NO_MSG)
            .unwrap()
            .passthrough,
        Passthrough::NoMessage
    );
    assert_eq!(
        stages(base | PASSTHRU_NO_MSG),
        rejected(R::VgtShaderStagesEn, "PRIMGEN_PASSTHRU_NO_MSG", 1)
    );
    // Not with a geometry shader, and not with fast launch.
    for other in [ES_REAL, FAST_LAUNCH] {
        assert_eq!(
            stages(PRIMGEN_EN | GS_EN | other | PASSTHRU_EN),
            rejected(R::VgtShaderStagesEn, "PRIMGEN_PASSTHRU_EN", 1)
        );
    }
}

#[test]
fn subgroup_limits_at_their_boundaries() {
    // (register, field name, lo, hi, smallest valid, largest valid)
    let fields = [
        (R::VgtGsOnchipCntl, "ES_VERTS_PER_SUBGRP", 0, 10, 1, 256),
        (R::VgtGsOnchipCntl, "GS_PRIMS_PER_SUBGRP", 11, 21, 1, 256),
        (
            R::VgtGsOnchipCntl,
            "GS_INST_PRIMS_IN_SUBGRP",
            22,
            31,
            64,
            256,
        ),
        (
            R::GeMaxOutputPerSubgroup,
            "MAX_VERTS_PER_SUBGROUP",
            0,
            9,
            1,
            256,
        ),
        (R::GeNggSubgrpCntl, "PRIM_AMP_FACTOR", 0, 8, 1, 256),
        (R::GeNggSubgrpCntl, "THDS_PER_SUBGRP", 9, 17, 0, 256),
        (R::GeCntl, "PRIM_GRP_SIZE", 0, 8, 1, 256),
        (R::GeCntl, "VERT_GRP_SIZE", 9, 17, 1, 256),
    ];
    let read = |s: NggStage, field| -> u16 {
        let l = s.limits;
        match field {
            "ES_VERTS_PER_SUBGRP" => l.vertices,
            "GS_PRIMS_PER_SUBGRP" => l.primitives,
            "GS_INST_PRIMS_IN_SUBGRP" => l.instanced_primitives,
            "MAX_VERTS_PER_SUBGROUP" => l.output_vertices,
            "PRIM_AMP_FACTOR" => l.amplification,
            "THDS_PER_SUBGRP" => l.threads,
            "PRIM_GRP_SIZE" => l.group_primitives,
            _ => l.group_vertices,
        }
    };
    let field_max = |lo: u32, hi: u32| u32::MAX >> (31 - (hi - lo));
    for (register, field, lo, hi, min, max) in fields {
        for value in [min, max] {
            let stage = with_field(register, lo, hi, value).unwrap();
            assert_eq!(read(stage, field), value as u16, "{field} {value}");
        }
        let mut invalid = vec![max + 1, field_max(lo, hi)];
        if min > 0 {
            invalid.push(min - 1);
        }
        for value in invalid {
            assert_eq!(
                with_field(register, lo, hi, value),
                rejected(register, field, value),
                "{field} {value}"
            );
        }
    }
    // Instanced primitives may not be fewer than primitives: with one
    // primitive per subgroup, one instanced primitive is enough.
    let onchip = 128 | 1 << 11 | 1 << 22;
    assert_eq!(
        with(R::VgtGsOnchipCntl, onchip)
            .unwrap()
            .limits
            .instanced_primitives,
        1
    );
    assert!(
        with(R::GeCntl, 128 | 256 << 9 | 1 << 18)
            .unwrap()
            .limits
            .break_at_instance_end
    );
    // PACKET_TO_ONE_PA is a PA setting, not a subgroup limit.
    assert_eq!(with(R::GeCntl, 128 | 256 << 9 | 1 << 19), Ok(expected()));
}

#[test]
fn primitive_types() {
    let inputs = [
        (1, InputPrimitive::PointList),
        (2, InputPrimitive::LineList),
        (3, InputPrimitive::LineStrip),
        (4, InputPrimitive::TriList),
        (5, InputPrimitive::TriFan),
        (6, InputPrimitive::TriStrip),
        (7, InputPrimitive::Rectangle2d),
        (10, InputPrimitive::LineListAdjacency),
        (11, InputPrimitive::LineStripAdjacency),
        (12, InputPrimitive::TriListAdjacency),
        (13, InputPrimitive::TriStripAdjacency),
        (17, InputPrimitive::RectList),
        (18, InputPrimitive::LineLoop),
        (19, InputPrimitive::QuadList),
        (20, InputPrimitive::QuadStrip),
        (21, InputPrimitive::Polygon),
    ];
    for value in 0..64 {
        let result = with(R::VgtPrimitiveType, value);
        match inputs.iter().find(|&&(v, _)| v == value) {
            Some(&(_, input)) => assert_eq!(result.unwrap().input, input),
            // NONE, the unused codes, PATCH and TRI_WITH_WFLAGS.
            None => assert_eq!(result, rejected(R::VgtPrimitiveType, "PRIM_TYPE", value)),
        }
    }

    let outputs = [
        OutputPrimitive::PointList,
        OutputPrimitive::LineStrip,
        OutputPrimitive::TriStrip,
        OutputPrimitive::RectList,
    ];
    for value in 0..64 {
        let result = with(R::VgtGsOutPrimType, value);
        match outputs.get(value as usize) {
            Some(&output) => assert_eq!(result.unwrap().output, output),
            None => assert_eq!(result, rejected(R::VgtGsOutPrimType, "OUTPRIM_TYPE", value)),
        }
    }
    // The other streams' types are unused without UNIQUE_TYPE_PER_STREAM.
    let streams = 2 | 1 << 8 | 3 << 16 | 63 << 22;
    assert_eq!(with(R::VgtGsOutPrimType, streams), Ok(expected()));
    assert_eq!(
        with(R::VgtGsOutPrimType, 2 | 1 << 31),
        rejected(R::VgtGsOutPrimType, "UNIQUE_TYPE_PER_STREAM", 1)
    );
}

#[test]
fn provoking_vertex_and_position_space() {
    assert_eq!(
        with(R::PaSuScModeCntl, 1 << 19).unwrap().provoking,
        ProvokingVertex::Last
    );
    // Every other rasterizer field leaves the provoking vertex alone.
    assert_eq!(
        with(R::PaSuScModeCntl, !(1 << 19)).unwrap().provoking,
        ProvokingVertex::First
    );

    let window = 1 << 8 | 1 << 9;
    assert_eq!(
        with(R::PaClVteCntl, window).unwrap().position,
        PositionSpace::Window
    );
    assert_eq!(
        with(R::PaClVteCntl, CLIP | 1 << 11).unwrap().position,
        PositionSpace::Clip
    );
    // Any other combination of the nine defined format and viewport bits,
    // such as a partial viewport transform or a missing W0 format, is
    // rejected.
    for value in 0..1 << 9 {
        let value = value & 0x3F | (value >> 6) << 8;
        if value == CLIP || value == window {
            continue;
        }
        assert_eq!(
            with(R::PaClVteCntl, value),
            rejected(R::PaClVteCntl, "viewport transform", value),
            "{value:#x}"
        );
    }
}

#[test]
fn register_writes_follow_offsets_and_spaces() {
    let mut r = NggRegisters::default();
    // A range covering PA_SU_SC_MODE_CNTL (0x205) and PA_CL_VTE_CNTL (0x206).
    r.write(RegSpace::Context, 0x204, &[1, 2, 3, 4]);
    assert_eq!(r.get(R::PaSuScModeCntl), Some(2));
    assert_eq!(r.get(R::PaClVteCntl), Some(3));
    // Ending just before, starting just after, or in another space.
    r.write(RegSpace::Context, 0x203, &[9, 9]);
    r.write(RegSpace::Context, 0x207, &[9]);
    r.write(RegSpace::Sh, 0x205, &[9, 9]);
    r.write(RegSpace::Uconfig, 0x205, &[9, 9]);
    assert_eq!(r.get(R::PaSuScModeCntl), Some(2));
    assert_eq!(r.get(R::PaClVteCntl), Some(3));
    // Each register at its own offset.
    for (i, register) in NggRegister::ALL.into_iter().enumerate() {
        let (space, offset) = register.location();
        r.write(space, offset, &[i as u32 + 100]);
    }
    for (i, register) in NggRegister::ALL.into_iter().enumerate() {
        assert_eq!(r.get(register), Some(i as u32 + 100));
    }
    // An empty write, and one at the end of the offset range.
    r.write(RegSpace::Context, 0x205, &[]);
    r.write(RegSpace::Context, u32::MAX, &[0]);
    assert_eq!(r.get(R::PaSuScModeCntl), Some(110));

    // CLEAR_STATE: context registers become missing; SH and uconfig stay.
    let before = r.clone();
    r.apply(&Op::ClearState, &[]);
    for register in NggRegister::ALL {
        let kept = register.location().0 != RegSpace::Context;
        assert_eq!(r.get(register).is_some(), kept, "{register:?}");
        if kept {
            assert_eq!(r.get(register), before.get(register));
        }
    }
    let data = [5, 6, 7];
    r.apply(
        &Op::SetRegisters {
            space: RegSpace::Uconfig,
            offset: 0x25B,
            values: 1..2,
        },
        &data,
    );
    assert_eq!(r.get(R::GeCntl), Some(6));
    r.apply(&Op::Acquire, &data);
    assert_eq!(r.get(R::GeCntl), Some(6));
}
