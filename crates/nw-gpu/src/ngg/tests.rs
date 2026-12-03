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
    r.set(R::SpiShaderPgmLoEs, 0x0012_3456);
    r.set(R::SpiShaderPgmHiEs, 0x12);
    r.set(R::VgtPrimitiveidEn, 0);
    r.set(R::PaScModeCntl0, 0);
    r.set(R::PaClVsOutCntl, 0);
    r.set(R::PaClNggCntl, 0);
    // Two parameter exports, pos0 as 4COMP, a one-component `exp prim`.
    r.set(R::SpiVsOutConfig, 1 << 1);
    r.set(R::SpiShaderPosFormat, 4);
    r.set(R::SpiShaderIdxFormat, 1);
    r
}

pub(super) fn expected() -> NggStage {
    NggStage {
        module: NggModule {
            wave: WaveSize::Wave64,
            fast_launch: false,
            passthrough: Passthrough::Off,
            lds_bytes: 16 * 512,
            user_sgprs: 8,
            es_vgpr_components: 3,
            gs_vgpr_components: 1,
            float: FloatControls {
                mode: 0xC0,
                dx10_clamp: true,
                ieee: false,
                fp16_overflow: false,
            },
            output: OutputPrimitive::TriStrip,
            provoking: ProvokingVertex::First,
            primitive_id: false,
            provoking_reuse_disabled: false,
            index_buffer_edge_flags: false,
            outputs: VsOutControl {
                clip_distances: 0,
                cull_distances: 0,
                point_size: false,
                edge_flag: false,
                render_target_index: false,
                viewport_index: false,
                kill_flag: false,
                misc_vector: false,
                clip_cull_vectors: [false; 2],
                misc_side_bus: false,
                gs_cut_flag: false,
                line_width: false,
                vrs_rate: false,
                bypass_vertex_rate_combiner: false,
                bypass_primitive_rate_combiner: false,
            },
            exports: ExportConfig {
                param_count_minus_one: 1,
                half_pack: false,
                no_param_export: false,
                primitive_params: 0,
                positions: [
                    ExportFormat::FourComponents,
                    ExportFormat::None,
                    ExportFormat::None,
                    ExportFormat::None,
                    ExportFormat::None,
                ],
                index: ExportFormat::OneComponent,
            },
            transform: VertexTransform {
                scale: [true; 3],
                offset: [true; 3],
                xy_fmt: false,
                z_fmt: false,
                w0_fmt: true,
            },
            polygon_mode: PolygonMode::Disabled,
            line_stipple: false,
        },
        program: 0x12 << 40 | 0x0012_3456 << 8,
        vgprs: 32,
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
        primitive_id_no_reset: false,
        vertex_reuse_off: false,
        vertex_reuse_depth: 0,
        cleared: ClearedRegisters::default(),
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
        r.0[register as usize] = Slot::Missing;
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
        (R::SpiShaderPgmHiEs, 8),
        (R::VgtPrimitiveidEn, 3),
        (R::PaClVsOutCntl, 26),
        (R::PaClVsOutCntl, 31),
        (R::PaClNggCntl, 10),
        (R::SpiVsOutConfig, 0),
        (R::SpiVsOutConfig, 13),
        (R::SpiShaderPosFormat, 20),
        (R::SpiShaderIdxFormat, 4),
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
        (w32.module.wave, w32.module.wave.lanes(), w32.vgprs),
        (WaveSize::Wave32, 32, 8)
    );
    assert_eq!(wave32(31).unwrap().vgprs, 256);
    assert_eq!(wave32(32), rejected(R::SpiShaderPgmRsrc1Gs, "VGPRS", 32));
    assert_eq!(wave32(63), rejected(R::SpiShaderPgmRsrc1Gs, "VGPRS", 63));
    // Wave64: granules of 4, so every encoding is at most 256.
    for (field, vgprs) in [(0, 4), (31, 128), (63, 256)] {
        let stage = with(R::SpiShaderPgmRsrc1Gs, field).unwrap();
        assert_eq!((stage.module.wave.lanes(), stage.vgprs), (64, vgprs));
    }
    // Only GS_W32_EN selects the NGG wave size, not HS_ or VS_W32_EN.
    assert_eq!(
        with(R::VgtShaderStagesEn, stages | 1 << 21 | 1 << 23)
            .unwrap()
            .module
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
    assert_eq!(user(0).unwrap().module.user_sgprs, 0);
    assert_eq!(user(31).unwrap().module.user_sgprs, 31);
    // USER_SGPR_MSB is bit 5 of the count.
    assert_eq!(user(32).unwrap().module.user_sgprs, 32);
    assert_eq!(user(33), rejected(R::SpiShaderPgmRsrc2Gs, "USER_SGPR", 33));
    assert_eq!(user(63), rejected(R::SpiShaderPgmRsrc2Gs, "USER_SGPR", 63));

    for (field, bytes) in [(0, 0), (1, 512), (128, 65536)] {
        assert_eq!(
            with_field(R::SpiShaderPgmRsrc2Gs, 19, 26, field)
                .unwrap()
                .module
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
        let es = with_field(R::SpiShaderPgmRsrc2Gs, 16, 17, count)
            .unwrap()
            .module;
        assert_eq!(
            (es.es_vgpr_components, es.gs_vgpr_components),
            (count as u8, 1)
        );
        let gs = with_field(R::SpiShaderPgmRsrc1Gs, 29, 30, count)
            .unwrap()
            .module;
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
    // An API geometry shader merged in: its registers are not decoded.
    assert_eq!(
        stages(ES_REAL | PRIMGEN_EN | GS_EN),
        rejected(R::VgtShaderStagesEn, "GS_EN", 1)
    );

    // Fast launch: GS on, ES off; modes 2 and 3 are not GFX10.3.
    assert!(
        stages(PRIMGEN_EN | GS_EN | FAST_LAUNCH)
            .unwrap()
            .module
            .fast_launch
    );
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
        stages(base | PASSTHRU_EN).unwrap().module.passthrough,
        Passthrough::On
    );
    assert_eq!(
        stages(base | PASSTHRU_EN | PASSTHRU_NO_MSG)
            .unwrap()
            .module
            .passthrough,
        Passthrough::NoMessage
    );
    assert_eq!(
        stages(base | PASSTHRU_NO_MSG),
        rejected(R::VgtShaderStagesEn, "PRIMGEN_PASSTHRU_NO_MSG", 1)
    );
    // Not with fast launch.
    assert_eq!(
        stages(PRIMGEN_EN | GS_EN | FAST_LAUNCH | PASSTHRU_EN),
        rejected(R::VgtShaderStagesEn, "PRIMGEN_PASSTHRU_EN", 1)
    );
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
            Some(&output) => assert_eq!(result.unwrap().module.output, output),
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
fn provoking_vertex_polygon_mode_and_line_stipple() {
    let su = |value| with(R::PaSuScModeCntl, value).map(|s| s.module);
    let rejected_su = |field, value| rejected(R::PaSuScModeCntl, field, value).map(|s| s.module);
    assert_eq!(su(1 << 19).unwrap().provoking, ProvokingVertex::Last);
    // Fields this decoder doesn't read leave the result alone.
    let others = 3 | 1 << 2 | 7 << 11 | 1 << 16 | 0x3F << 20;
    assert_eq!(su(others), Ok(expected().module));
    // Polygon types are only read in dual mode.
    assert_eq!(
        su(7 << 5 | 7 << 8).unwrap().polygon_mode,
        PolygonMode::Disabled
    );
    let types = [
        PolygonType::Points,
        PolygonType::Lines,
        PolygonType::Triangles,
    ];
    for (f, front) in types.into_iter().enumerate() {
        for (b, back) in types.into_iter().enumerate() {
            let value = 1 << 3 | (f as u32) << 5 | (b as u32) << 8;
            assert_eq!(
                su(value).unwrap().polygon_mode,
                PolygonMode::Dual { front, back }
            );
        }
    }
    for ptype in 3..8 {
        assert_eq!(
            su(1 << 3 | ptype << 5),
            rejected_su("POLYMODE_FRONT_PTYPE", ptype)
        );
        assert_eq!(
            su(1 << 3 | ptype << 8),
            rejected_su("POLYMODE_BACK_PTYPE", ptype)
        );
    }
    for mode in [2, 3] {
        assert_eq!(su(mode << 3), rejected_su("POLY_MODE", mode));
    }

    let sc = |value| with(R::PaScModeCntl0, value).unwrap().module.line_stipple;
    assert!(sc(1 << 2));
    assert!(!sc(!(1 << 2)));
}

#[test]
fn vertex_transform_flags_and_position_space() {
    let window = 1 << 8 | 1 << 9;
    let transform = |value| with(R::PaClVteCntl, value).unwrap().module.transform;
    assert_eq!(transform(CLIP).position_space(), Some(PositionSpace::Clip));
    assert_eq!(
        transform(window).position_space(),
        Some(PositionSpace::Window)
    );
    // PERFCOUNTER_REF is not kept.
    assert_eq!(transform(CLIP | 1 << 11), transform(CLIP));
    // Each of the nine bits sets its own flag, and every other combination
    // decodes but is no Mesa shape.
    for value in 0u32..1 << 9 {
        let value = value & 0x3F | (value >> 6) << 8;
        let t = transform(value);
        let b = |bit: u32| value >> bit & 1 != 0;
        assert_eq!(t.scale, [b(0), b(2), b(4)]);
        assert_eq!(t.offset, [b(1), b(3), b(5)]);
        assert_eq!((t.xy_fmt, t.z_fmt, t.w0_fmt), (b(8), b(9), b(10)));
        if value != CLIP && value != window {
            assert_eq!(t.position_space(), None, "{value:#x}");
        }
    }
}

#[test]
fn float_controls_and_program_address() {
    let float = |rsrc1| with(R::SpiShaderPgmRsrc1Gs, rsrc1).unwrap().module.float;
    assert_eq!(
        float(0xAB << 12),
        FloatControls {
            mode: 0xAB,
            dx10_clamp: false,
            ieee: false,
            fp16_overflow: false
        }
    );
    let all = float(0xFF << 12 | 1 << 21 | 1 << 23 | 1 << 31);
    assert_eq!(all.mode, 0xFF);
    assert!(all.dx10_clamp && all.ieee && all.fp16_overflow);
    // Neighbouring fields don't leak into the float controls.
    let neighbours = float(0x3F | 0xF << 6 | 0x7 << 24 | 3 << 29);
    assert_eq!(
        neighbours,
        FloatControls {
            mode: 0,
            dx10_clamp: false,
            ieee: false,
            fp16_overflow: false
        }
    );

    let program = |lo, hi| {
        let mut r = baseline();
        r.set(R::SpiShaderPgmLoEs, lo);
        r.set(R::SpiShaderPgmHiEs, hi);
        NggStage::decode(&r).map(|s| s.program)
    };
    assert_eq!(program(0, 0), Ok(0));
    assert_eq!(program(u32::MAX, 0xFF), Ok(0xFFFF_FFFF_FF00));
    assert_eq!(program(1, 0), Ok(0x100));
    assert_eq!(program(0, 1), Ok(1 << 40));
}

#[test]
fn vertex_outputs_and_exports() {
    let vs = |value| with(R::PaClVsOutCntl, value).unwrap().module.outputs;
    let all = vs(!(1 << 26 | 1 << 31));
    assert_eq!((all.clip_distances, all.cull_distances), (0xFF, 0xFF));
    assert_eq!(vs(0xA5).clip_distances, 0xA5);
    assert_eq!(vs(0x5A << 8).cull_distances, 0x5A);
    let flags = |o: VsOutControl| {
        [
            o.point_size,
            o.edge_flag,
            o.render_target_index,
            o.viewport_index,
            o.kill_flag,
            o.misc_vector,
            o.clip_cull_vectors[0],
            o.clip_cull_vectors[1],
            o.misc_side_bus,
            o.gs_cut_flag,
            o.line_width,
            o.vrs_rate,
            o.bypass_vertex_rate_combiner,
            o.bypass_primitive_rate_combiner,
        ]
    };
    let bits = [16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 27, 28, 29, 30];
    assert_eq!(flags(all), [true; 14]);
    for (i, bit) in bits.into_iter().enumerate() {
        let mut want = [false; 14];
        want[i] = true;
        assert_eq!(flags(vs(1 << bit)), want, "bit {bit}");
    }

    let config = |value| with(R::SpiVsOutConfig, value).unwrap().module.exports;
    let e = config(31 << 1 | 1 << 6 | 1 << 7 | 31 << 8);
    assert_eq!((e.param_count_minus_one, e.primitive_params), (31, 31));
    assert!(e.half_pack && e.no_param_export);
    let e = config(5 << 1 | 3 << 8);
    assert_eq!((e.param_count_minus_one, e.primitive_params), (5, 3));
    assert!(!e.half_pack && !e.no_param_export);
    // VS_HALF_PACK [6] and NO_PC_EXPORT [7] one at a time.
    let e = config(1 << 6);
    assert!(e.half_pack && !e.no_param_export);
    let e = config(1 << 7);
    assert!(!e.half_pack && e.no_param_export);

    let formats = [
        ExportFormat::None,
        ExportFormat::OneComponent,
        ExportFormat::TwoComponents,
        ExportFormat::FourCompressed,
        ExportFormat::FourComponents,
    ];
    let names = [
        "POS0_EXPORT_FORMAT",
        "POS1_EXPORT_FORMAT",
        "POS2_EXPORT_FORMAT",
        "POS3_EXPORT_FORMAT",
        "POS4_EXPORT_FORMAT",
    ];
    for (slot, name) in names.into_iter().enumerate() {
        let shift = 4 * slot as u32;
        for (value, format) in formats.into_iter().enumerate() {
            let module = with(R::SpiShaderPosFormat, (value as u32) << shift)
                .unwrap()
                .module;
            let mut want = [ExportFormat::None; 5];
            want[slot] = format;
            assert_eq!(module.exports.positions, want);
        }
        for value in 5..16 {
            assert_eq!(
                with(R::SpiShaderPosFormat, value << shift),
                rejected(R::SpiShaderPosFormat, name, value)
            );
        }
    }
    for (value, format) in formats.into_iter().enumerate() {
        let module = with(R::SpiShaderIdxFormat, value as u32).unwrap().module;
        assert_eq!(module.exports.index, format);
    }
    for value in 5..16 {
        assert_eq!(
            with(R::SpiShaderIdxFormat, value),
            rejected(R::SpiShaderIdxFormat, "IDX0_EXPORT_FORMAT", value)
        );
    }
}

#[test]
fn primitive_id_and_vertex_reuse() {
    for value in 0..8 {
        let s = with(R::VgtPrimitiveidEn, value).unwrap();
        assert_eq!(
            (
                s.module.primitive_id,
                s.primitive_id_no_reset,
                s.module.provoking_reuse_disabled
            ),
            (value & 1 != 0, value & 2 != 0, value & 4 != 0)
        );
    }
    let ngg = |value| with(R::PaClNggCntl, value).unwrap();
    let s = ngg(1 | 0xAB << 2);
    assert!(s.vertex_reuse_off && !s.module.index_buffer_edge_flags);
    assert_eq!(s.vertex_reuse_depth, 0xAB);
    let s = ngg(2 | 0xFF << 2);
    assert!(!s.vertex_reuse_off && s.module.index_buffer_edge_flags);
    assert_eq!(s.vertex_reuse_depth, 0xFF);
    // Vertex reuse is not part of the module.
    assert_eq!(ngg(1 | 0xFF << 2).module, expected().module);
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
    assert_eq!(r.get(R::PaSuScModeCntl), Some(113));

    // CLEAR_STATE: context registers take their clear-state values; SH and
    // uconfig stay.
    let before = r.clone();
    r.apply(&Op::ClearState, &[]);
    for register in NggRegister::ALL {
        let context = register.location().0 == RegSpace::Context;
        assert_eq!(r.is_cleared(register), context, "{register:?}");
        if context {
            assert_eq!(r.get(register), register.clear_state());
        } else {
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

/// The GFX10 clear-state values (`clearstate_gfx10.h`), as literals.
#[test]
fn clear_state_values() {
    let table = [
        (R::VgtShaderStagesEn, 0),
        (R::GeNggSubgrpCntl, 0),
        (R::GeMaxOutputPerSubgroup, 0),
        (R::VgtGsOnchipCntl, 0),
        (R::VgtGsOutPrimType, 0),
        (R::VgtPrimitiveidEn, 0),
        (R::PaClVteCntl, 0),
        (R::PaSuScModeCntl, 0x4),
        (R::PaScModeCntl0, 0),
        (R::PaClVsOutCntl, 0),
        (R::PaClNggCntl, 0),
        (R::SpiVsOutConfig, 0),
        (R::SpiShaderPosFormat, 0),
        (R::SpiShaderIdxFormat, 0),
    ];
    for register in NggRegister::ALL {
        let want = table.iter().find(|(r, _)| *r == register).map(|&(_, v)| v);
        assert_eq!(register.clear_state(), want, "{register:?}");
    }
}

/// Cleared registers decode to their clear-state values and are recorded;
/// a write after the clear overrides; never-written ones stay missing.
#[test]
fn cleared_registers_decode_to_clear_state() {
    let mut r = baseline();
    r.apply(&Op::ClearState, &[]);
    // The registers whose clear-state value isn't a valid NGG stage.
    let rewritten = [
        R::VgtShaderStagesEn,
        R::GeNggSubgrpCntl,
        R::GeMaxOutputPerSubgroup,
        R::VgtGsOnchipCntl,
        R::VgtGsOutPrimType,
        R::PaClVteCntl,
        R::SpiVsOutConfig,
        R::SpiShaderPosFormat,
        R::SpiShaderIdxFormat,
    ];
    let first = rewritten[0];
    assert_eq!(
        NggStage::decode(&r),
        rejected(first, "PRIMGEN_EN", 0),
        "the clear-state stage is the legacy pipeline"
    );
    let base = baseline();
    for register in rewritten {
        r.set(register, base.get(register).unwrap());
    }
    let stage = NggStage::decode(&r).unwrap();
    let mut want = expected();
    // PA_SU_SC_MODE_CNTL's clear value 0x4 is FACE, which isn't read.
    want.cleared = stage.cleared;
    assert_eq!(stage, want);
    for register in NggRegister::ALL {
        let cleared = register.clear_state().is_some() && !rewritten.contains(&register);
        assert_eq!(stage.cleared.contains(register), cleared, "{register:?}");
    }
    assert!(stage.cleared.contains(R::PaSuScModeCntl));
    assert_eq!(r.get(R::PaSuScModeCntl), Some(0x4));
    // A write after the clear overrides it.
    r.set(R::PaSuScModeCntl, 1 << 19);
    let stage = NggStage::decode(&r).unwrap();
    assert!(!stage.cleared.contains(R::PaSuScModeCntl));
    assert_eq!(stage.module.provoking, ProvokingVertex::Last);
    // A written stage records nothing.
    assert!(NggStage::decode(&baseline()).unwrap().cleared.is_empty());

    // Never written: CLEAR_STATE doesn't make SH or uconfig registers
    // present, nor context ones before it.
    let mut r = NggRegisters::default();
    assert_eq!(r.get(R::PaSuScModeCntl), None);
    r.apply(&Op::ClearState, &[]);
    assert_eq!(
        NggStage::decode(&r),
        Err(NggError::Missing(R::SpiShaderPgmRsrc1Gs))
    );
    for register in NggRegister::ALL {
        assert_eq!(r.get(register).is_some(), register.clear_state().is_some());
    }
}
