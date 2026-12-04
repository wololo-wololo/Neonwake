use super::*;
use crate::authoring::DrawSetup;
use crate::decode::{Command, Decoded, Location};
use nw_memory::ByteRange;

fn setup() -> DrawSetup {
    DrawSetup {
        vertex: 0x12_3456_7800,
        pixel: 0x12_3456_9A00,
        target: 0x34_0000_0100,
        width: 128,
        height: 40,
        bgra: true,
        wave32: true,
        interpolants: 2,
        inputs: 1 << 1 | 1 << 8 | 1 << 9,
        vertex_user_data: vec![7, 8, 9],
        pixel_user_data: vec![0xAB; 33 - 2],
        instance_index: true,
        cull: 1 << 1 | 1 << 2,
        ngg: None,
    }
}

/// [`setup`] with a full wave64 NGG program of 3 LDS blocks and subgroups
/// of at most 96 vertices and primitives.
fn ngg_setup() -> DrawSetup {
    DrawSetup {
        wave32: false,
        ngg: Some(crate::authoring::NggSetup {
            lds_blocks: 3,
            subgroup: 96,
        }),
        ..setup()
    }
}

/// Without `PRIMGEN_PASSTHRU_EN` the launch carries the decoded NGG stage,
/// its LDS included, and the passthrough launch none; the stage's own
/// registers are read at the draw, and each missing one is named.
#[test]
fn a_full_ngg_program_launches_with_its_decoded_stage() {
    use crate::ngg::{NggRegister, OutputPrimitive, Passthrough, WaveSize};
    assert_eq!(launch(&setup().registers(), AUTO).unwrap().ngg, None);
    let registers = ngg_setup().registers();
    let l = launch(&registers, AUTO).unwrap();
    let stage = l.ngg.expect("a full NGG stage");
    assert_eq!(stage.module.passthrough, Passthrough::Off);
    assert_eq!(stage.module.lds_bytes, 3 * 512);
    assert_eq!(stage.module.wave, WaveSize::Wave64);
    assert_eq!(stage.module.output, OutputPrimitive::TriStrip);
    assert_eq!(stage.module.gs_vgpr_components, 1);
    assert_eq!(stage.module.user_sgprs, 3);
    assert_eq!(stage.program, 0x12_3456_7800);
    assert_eq!((stage.limits.vertices, stage.limits.primitives), (96, 96));
    assert_eq!(l.vertex.shader, GuestVa(stage.program));
    // LDS is refused for the passthrough program only.
    let lds = |r: Vec<_>| {
        with(
            r,
            RegSpace::Sh,
            reg::SPI_SHADER_PGM_RSRC2_GS,
            3 << 1 | 1 << 19,
        )
    };
    assert_eq!(
        launch(&lds(setup().registers()), AUTO),
        Err(LaunchError::Unsupported {
            field: "SPI_SHADER_PGM_RSRC2_GS LDS"
        })
    );
    assert_eq!(
        launch(&lds(registers.clone()), AUTO)
            .unwrap()
            .ngg
            .unwrap()
            .module
            .lds_bytes,
        512
    );
    for register in [
        NggRegister::GeCntl,
        NggRegister::GeNggSubgrpCntl,
        NggRegister::GeMaxOutputPerSubgroup,
        NggRegister::VgtGsOnchipCntl,
        NggRegister::VgtGsOutPrimType,
        NggRegister::VgtPrimitiveidEn,
        NggRegister::PaClNggCntl,
    ] {
        let (space, offset) = register.location();
        let mut fewer = registers.clone();
        fewer.retain(|&(s, o, _)| (s, o) != (space, offset));
        assert_eq!(
            launch(&fewer, AUTO),
            Err(LaunchError::MissingState {
                what: register.name()
            })
        );
    }
    // The decoder's refusals keep their field names.
    let (space, offset) = NggRegister::VgtGsOutPrimType.location();
    assert_eq!(
        launch(&with(registers, space, offset, 1 << 31), AUTO),
        Err(LaunchError::Unsupported {
            field: "UNIQUE_TYPE_PER_STREAM"
        })
    );
}

fn push(d: &mut Decoded, op: Op) {
    d.commands.push(Command {
        at: Location {
            buffer: 0,
            offset: 0,
        },
        op,
    });
}

fn set(d: &mut Decoded, space: RegSpace, offset: u32, value: u32) {
    let start = d.data.len();
    d.data.push(value);
    push(
        d,
        Op::SetRegisters {
            space,
            offset,
            values: start..start + 1,
        },
    );
}

const AUTO: Draw = Draw::Auto {
    vertices: 3,
    instances: 2,
};

/// The registers, then `draw`.
fn decoded(registers: &[(RegSpace, u32, u32)], draw: Draw) -> Decoded {
    let mut d = Decoded {
        buffers: Vec::new(),
        commands: Vec::new(),
        data: Vec::new(),
    };
    for &(space, offset, value) in registers {
        set(&mut d, space, offset, value);
    }
    push(&mut d, Op::Draw(draw));
    d
}

fn launch(registers: &[(RegSpace, u32, u32)], draw: Draw) -> Result<GraphicsLaunch, LaunchError> {
    let d = decoded(registers, draw);
    Ordered::new(&d)
        .unwrap()
        .graphics_launch(d.commands.len() - 1)
}

/// `registers` with `offset` of `space` set to `value`.
fn with(
    mut registers: Vec<(RegSpace, u32, u32)>,
    space: RegSpace,
    offset: u32,
    value: u32,
) -> Vec<(RegSpace, u32, u32)> {
    let entry = registers
        .iter_mut()
        .find(|(s, o, _)| *s == space && *o == offset)
        .expect("a register of the setup");
    entry.2 = value;
    registers
}

fn value(registers: &[(RegSpace, u32, u32)], space: RegSpace, offset: u32) -> u32 {
    registers
        .iter()
        .find(|(s, o, _)| *s == space && *o == offset)
        .expect("a register of the setup")
        .2
}

#[test]
fn a_draw_launches_with_the_modelled_state() {
    let s = setup();
    let l = launch(&s.registers(), AUTO).unwrap();
    assert_eq!(l.command, s.registers().len());
    assert_eq!(l.draw, AUTO);
    assert_eq!(l.vertex.shader, GuestVa(s.vertex));
    assert_eq!(l.vertex.user_data(), [7, 8, 9]);
    assert!(l.vertex.wave32 && l.pixel.wave32);
    assert_eq!(l.vertex.rsrc1, 0xC0 << 12);
    assert_eq!(l.pixel.shader, GuestVa(s.pixel));
    // 31 words: USER_SGPR_MSB is not needed below 32.
    assert_eq!(l.pixel.user_data(), [0xAB; 31]);
    assert!(l.instance_index);
    assert_eq!(
        l.inputs,
        PixelInputs {
            perspective: true,
            linear: false,
            x: true,
            y: true
        }
    );
    assert_eq!((l.interpolants, l.exports), (2, 2));
    assert_eq!(
        l.target,
        ColorTarget {
            base: GuestVa(s.target),
            width: 128,
            height: 40,
            bgra: true
        }
    );
    assert_eq!(l.target.bytes(), 128 * 40 * 4);
    assert_eq!(
        l.viewport,
        Viewport {
            x: 0.0,
            y: 40.0,
            width: 128.0,
            height: -40.0
        }
    );
    assert_eq!(
        l.scissor,
        Rect {
            x0: 0,
            y0: 0,
            x1: 128,
            y1: 40
        }
    );
    assert_eq!(
        (l.cull_front, l.cull_back, l.front_clockwise),
        (false, true, true)
    );
    // Wave64, RGBA and the 32nd user word through USER_SGPR_MSB.
    let mut wide = setup();
    wide.wave32 = false;
    wide.bgra = false;
    wide.vertex_user_data = (0..32).collect();
    let l = launch(&wide.registers(), AUTO).unwrap();
    assert!(!l.vertex.wave32 && !l.pixel.wave32 && !l.target.bgra);
    assert_eq!(l.vertex.user_data(), (0..32).collect::<Vec<_>>());
}

/// Every register the setup writes is one the draw needs: without it the
/// draw is refused as missing state, never launched with a default.
#[test]
fn every_register_read_must_have_been_written() {
    let registers = setup().registers();
    let indexed = Draw::Indexed {
        indices: Some(ByteRange::new(GuestVa(0x1000), 12).unwrap()),
        count: 6,
        index: IndexType::U16,
        instances: 1,
    };
    for skipped in 0..registers.len() {
        let mut fewer = registers.clone();
        let (space, offset, _) = fewer.remove(skipped);
        let result = launch(&fewer, indexed);
        assert!(
            matches!(result, Err(LaunchError::MissingState { .. })),
            "{space:?} {offset:#x}: {result:?}"
        );
        // Only indexed draws read the restart enable.
        if offset == reg::GE_MULTI_PRIM_IB_RESET_EN {
            assert!(launch(&fewer, AUTO).is_ok());
        }
    }
}

#[test]
fn later_writes_and_cleared_state_do_not_reach_the_draw() {
    let registers = setup().registers();
    let mut d = decoded(&registers, AUTO);
    let draw = d.commands.len() - 1;
    // Rewrites after the draw are not its state.
    set(&mut d, RegSpace::Context, reg::CB_COLOR0_INFO, 0);
    set(&mut d, RegSpace::Sh, reg::SPI_SHADER_PGM_LO_ES, 0);
    push(&mut d, Op::ClearState);
    push(&mut d, Op::Draw(AUTO));
    let ordered = Ordered::new(&d).unwrap();
    assert_eq!(ordered.graphics_launch(draw).unwrap().target.width, 128);
    // After CLEAR_STATE, context registers are unwritten again.
    assert_eq!(
        ordered.graphics_launch(d.commands.len() - 1),
        Err(LaunchError::MissingState {
            what: "VGT_SHADER_STAGES_EN"
        })
    );
    assert_eq!(ordered.graphics_launch(0), Err(LaunchError::NotADraw));
}

/// Each field outside the modelled shape is refused with its name.
#[test]
fn unmodelled_fields_are_refused_by_name() {
    use RegSpace::{Context as C, Sh as S, Uconfig as U};
    let base = setup().registers();
    let stages = value(&base, C, reg::VGT_SHADER_STAGES_EN);
    let info = value(&base, C, reg::CB_COLOR0_INFO);
    let clip = value(&base, C, reg::PA_CL_CLIP_CNTL);
    let cases: &[(RegSpace, u32, u32, &str)] = &[
        (C, reg::VGT_SHADER_STAGES_EN, stages & !(3 << 3), "ES_EN"),
        (
            C,
            reg::VGT_SHADER_STAGES_EN,
            stages & !(1 << 13),
            "PRIMGEN_EN",
        ),
        (
            C,
            reg::VGT_SHADER_STAGES_EN,
            stages | 1 << 5,
            "VGT_SHADER_STAGES_EN stage or launch mode",
        ),
        (
            C,
            reg::VGT_SHADER_STAGES_EN,
            stages | 1 << 26,
            "VGT_SHADER_STAGES_EN stage or launch mode",
        ),
        (
            C,
            reg::VGT_SHADER_STAGES_EN,
            stages | 1 << 19,
            "VGT_SHADER_STAGES_EN stage or launch mode",
        ),
        (
            S,
            reg::SPI_SHADER_PGM_RSRC1_GS,
            1 << 20,
            "SPI_SHADER_PGM_RSRC1_GS",
        ),
        (
            S,
            reg::SPI_SHADER_PGM_RSRC2_GS,
            6 | 1,
            "SPI_SHADER_PGM_RSRC2_GS trap or exceptions",
        ),
        (
            S,
            reg::SPI_SHADER_PGM_RSRC2_GS,
            6 | 1 << 19,
            "SPI_SHADER_PGM_RSRC2_GS LDS",
        ),
        (
            S,
            reg::SPI_SHADER_PGM_RSRC2_GS,
            6 | 1 << 27 | 1 << 1,
            "SPI_SHADER_PGM_RSRC2_GS",
        ),
        (S, reg::SPI_SHADER_PGM_HI_ES, 0x100, "SPI_SHADER_PGM_HI_ES"),
        (
            S,
            reg::SPI_SHADER_PGM_RSRC1_PS,
            1 << 27,
            "SPI_SHADER_PGM_RSRC1_PS",
        ),
        (
            S,
            reg::SPI_SHADER_PGM_RSRC2_PS,
            31 << 1 | 1 << 7,
            "SPI_SHADER_PGM_RSRC2_PS",
        ),
        (
            C,
            reg::SPI_PS_INPUT_ADDR,
            1 << 1,
            "SPI_PS_INPUT_ADDR other than SPI_PS_INPUT_ENA",
        ),
        (C, reg::SPI_BARYC_CNTL, 1, "SPI_BARYC_CNTL"),
        (
            C,
            reg::SPI_PS_IN_CONTROL,
            2 | 1 << 15 | 1 << 9,
            "SPI_PS_IN_CONTROL",
        ),
        (
            C,
            reg::SPI_PS_IN_CONTROL,
            3 | 1 << 15,
            "NUM_INTERP beyond the exported params",
        ),
        (
            C,
            reg::SPI_PS_INPUT_CNTL_0 + 1,
            1 | 1 << 10,
            "SPI_PS_INPUT_CNTL",
        ),
        (C, reg::SPI_PS_INPUT_CNTL_0, 1, "SPI_PS_INPUT_CNTL"),
        (C, reg::SPI_VS_OUT_CONFIG, 2 | 1 << 6, "SPI_VS_OUT_CONFIG"),
        (C, reg::SPI_SHADER_IDX_FORMAT, 2, "SPI_SHADER_IDX_FORMAT"),
        (C, reg::SPI_SHADER_POS_FORMAT, 0x44, "SPI_SHADER_POS_FORMAT"),
        (C, reg::SPI_SHADER_Z_FORMAT, 1, "SPI_SHADER_Z_FORMAT"),
        (C, reg::SPI_SHADER_COL_FORMAT, 4, "SPI_SHADER_COL_FORMAT"),
        (C, reg::SPI_SHADER_COL_FORMAT, 0x99, "SPI_SHADER_COL_FORMAT"),
        (C, reg::CB_TARGET_MASK, 0xFF, "CB_TARGET_MASK"),
        (C, reg::CB_SHADER_MASK, 0x7, "CB_SHADER_MASK"),
        (
            C,
            reg::CB_COLOR_CONTROL,
            1 << 4 | 0xC0 << 16,
            "CB_COLOR_CONTROL",
        ),
        (
            C,
            reg::CB_BLEND0_CONTROL,
            1 << 30,
            "CB_BLEND0_CONTROL ENABLE",
        ),
        (C, reg::DB_DEPTH_CONTROL, 1 << 1, "DB_DEPTH_CONTROL"),
        (C, reg::DB_SHADER_CONTROL, 1, "DB_SHADER_CONTROL"),
        (C, reg::DB_ALPHA_TO_MASK, 1, "DB_ALPHA_TO_MASK"),
        (C, reg::PA_SC_AA_CONFIG, 2, "PA_SC_AA_CONFIG"),
        (
            C,
            reg::PA_SC_AA_MASK_X0Y1_X1Y1,
            0xFFFF_FFFE,
            "PA_SC_AA_MASK",
        ),
        (
            C,
            reg::PA_SC_CONSERVATIVE_RASTERIZATION_CNTL,
            1,
            "PA_SC_CONSERVATIVE_RASTERIZATION_CNTL",
        ),
        (C, reg::PA_CL_VRS_CNTL, 1, "PA_CL_VRS_CNTL"),
        (C, reg::PA_CL_VTE_CNTL, 0x3F, "PA_CL_VTE_CNTL"),
        (C, reg::PA_CL_VS_OUT_CNTL, 1, "PA_CL_VS_OUT_CNTL"),
        (C, reg::PA_SU_VTX_CNTL, 0x2C, "PA_SU_VTX_CNTL"),
        (C, reg::PA_SC_WINDOW_OFFSET, 1, "PA_SC_WINDOW_OFFSET"),
        (C, reg::PA_SC_CLIPRECT_RULE, 0xFFFE, "PA_SC_CLIPRECT_RULE"),
        (C, reg::PA_SC_MODE_CNTL_0, 3, "MSAA_ENABLE"),
        (
            C,
            reg::PA_CL_CLIP_CNTL,
            clip & !(1 << 19),
            "DX_CLIP_SPACE_DEF and DX_LINEAR_ATTR_CLIP_ENA",
        ),
        (C, reg::PA_CL_CLIP_CNTL, clip | 1, "PA_CL_CLIP_CNTL"),
        (C, reg::PA_CL_CLIP_CNTL, clip | 1 << 22, "PA_CL_CLIP_CNTL"),
        (C, reg::PA_CL_CLIP_CNTL, clip | 1 << 26, "PA_CL_CLIP_CNTL"),
        (C, reg::PA_SU_SC_MODE_CNTL, 1 << 3, "PA_SU_SC_MODE_CNTL"),
        (C, reg::PA_SU_SC_MODE_CNTL, 1 << 20, "PA_SU_SC_MODE_CNTL"),
        (U, reg::VGT_PRIMITIVE_TYPE, 5, "VGT_PRIMITIVE_TYPE"),
        (U, reg::GE_MIN_VTX_INDX, 1, "GE_MIN_VTX_INDX"),
        (U, reg::GE_MAX_VTX_INDX, 0xFFFF, "GE_MAX_VTX_INDX"),
        (U, reg::GE_INDX_OFFSET, 1, "GE_INDX_OFFSET"),
        (
            C,
            reg::CB_COLOR0_INFO,
            info & !(1 << 3),
            "CB_COLOR0_INFO FORMAT",
        ),
        (
            C,
            reg::CB_COLOR0_INFO,
            info | 1 << 8,
            "CB_COLOR0_INFO NUMBER_TYPE",
        ),
        (C, reg::CB_COLOR0_INFO, info | 1 << 28, "CB_COLOR0_INFO"),
        (
            C,
            reg::CB_COLOR0_INFO,
            info | 1 << 18,
            "CB_COLOR0_INFO ROUND_MODE",
        ),
        (
            C,
            reg::CB_COLOR0_INFO,
            info & !(1 << 17),
            "CB_COLOR0_INFO SIMPLE_FLOAT",
        ),
        (
            C,
            reg::CB_COLOR0_INFO,
            info | 1 << 12,
            "CB_COLOR0_INFO COMP_SWAP",
        ),
        (
            C,
            reg::CB_COLOR0_ATTRIB,
            1 << 12,
            "CB_COLOR0_ATTRIB samples",
        ),
        (
            C,
            reg::CB_COLOR0_ATTRIB2,
            39 | 127 << 14 | 1 << 28,
            "CB_COLOR0_ATTRIB2 MAX_MIP",
        ),
        (
            C,
            reg::CB_COLOR0_ATTRIB2,
            39 | 99 << 14,
            "CB_COLOR0 width not a multiple of 64",
        ),
        (
            C,
            reg::CB_COLOR0_ATTRIB3,
            1 << 24 | 1 << 27 | 1 << 14,
            "CB_COLOR0_ATTRIB3",
        ),
        (
            C,
            reg::CB_COLOR0_ATTRIB3,
            2 << 24 | 1 << 27,
            "CB_COLOR0_ATTRIB3",
        ),
        (C, reg::CB_COLOR0_VIEW, 1 << 26, "CB_COLOR0_VIEW"),
        (C, reg::CB_COLOR0_BASE_EXT, 0x100, "CB_COLOR0_BASE_EXT"),
        (C, reg::PA_CL_VPORT_XSCALE, 0, "PA_CL_VPORT scale"),
        (
            C,
            reg::PA_CL_VPORT_XSCALE,
            f32::NAN.to_bits(),
            "PA_CL_VPORT scale",
        ),
        (C, reg::PA_CL_VPORT_XSCALE + 2, 0, "PA_CL_VPORT scale"),
        // 64 - 1e-6 rounds in f32: the offset doesn't come back exactly.
        (
            C,
            reg::PA_CL_VPORT_XSCALE,
            1.0e-6f32.to_bits(),
            "PA_CL_VPORT not exact in Vulkan's form",
        ),
        // A scissor wider than the viewport would show the guard band.
        (
            C,
            reg::PA_CL_VPORT_XSCALE,
            32f32.to_bits(),
            "scissor beyond the viewport",
        ),
    ];
    for &(space, offset, v, field) in cases {
        let result = launch(&with(base.clone(), space, offset, v), AUTO);
        assert_eq!(
            result,
            Err(LaunchError::Unsupported { field }),
            "{space:?} {offset:#x} = {v:#x}"
        );
    }
    // Barycentrics are required; centroid and sample inputs are not modelled.
    for inputs in [1 << 8, 1 << 2, 1 << 1 | 1 << 12] {
        let mut s = setup();
        s.inputs = inputs;
        assert!(
            matches!(
                launch(&s.registers(), AUTO),
                Err(LaunchError::Unsupported { .. })
            ),
            "{inputs:#x}"
        );
    }
    // Indexed draws: restart and 8-bit indices.
    let indexed = |index| Draw::Indexed {
        indices: Some(ByteRange::new(GuestVa(0x1000), 6).unwrap()),
        count: 6,
        index,
        instances: 1,
    };
    let restart = with(base.clone(), U, reg::GE_MULTI_PRIM_IB_RESET_EN, 1);
    assert_eq!(
        launch(&restart, indexed(IndexType::U16)),
        Err(LaunchError::Unsupported {
            field: "GE_MULTI_PRIM_IB_RESET_EN"
        })
    );
    assert_eq!(
        launch(&base, indexed(IndexType::U8)),
        Err(LaunchError::Unsupported {
            field: "8-bit indices"
        })
    );
    assert!(launch(&base, indexed(IndexType::U32)).is_ok());
}

/// Bits outside the read fields, or that only shape waves, do not change
/// the launch; each field the launch reports comes from its own bits.
#[test]
fn shaping_bits_leave_the_launch_unchanged() {
    use RegSpace::Context as C;
    let base = setup().registers();
    let expected = launch(&base, AUTO).unwrap();
    let stages = value(&base, C, reg::VGT_SHADER_STAGES_EN);
    let cases = [
        // MAX_PRIMGRP_IN_WAVE, DIS_DEALLOC_ACCUM, HS_W32_EN, VS_W32_EN.
        (
            C,
            reg::VGT_SHADER_STAGES_EN,
            stages | 0xF << 15 | 3 << 10 | 1 << 21 | 1 << 23,
        ),
        (C, reg::CB_COLOR_CONTROL, 1 | 1 << 4 | 0xCC << 16),
        (C, reg::CB_BLEND0_CONTROL, 0x1234_5678 & !(1 << 30)),
        (C, reg::PA_CL_VTE_CNTL, 0x43F | 1 << 11),
        (C, reg::PA_SC_MODE_CNTL_0, 1 << 1 | 1 << 3),
        // KILL_ENABLE and Z_ORDER without depth.
        (C, reg::DB_SHADER_CONTROL, 1 << 11 | 1 << 6 | 1 << 4),
    ];
    for (space, offset, v) in cases {
        assert_eq!(
            launch(&with(base.clone(), space, offset, v), AUTO),
            Ok(expected),
            "{offset:#x} = {v:#x}"
        );
    }
}

#[test]
fn the_scissor_is_every_enabled_scissor_and_the_target() {
    use RegSpace::Context as C;
    let base = setup().registers();
    let rect = |r: &[(RegSpace, u32, u32)]| launch(r, AUTO).map(|l| l.scissor);
    let s = with(
        base.clone(),
        C,
        reg::PA_SC_GENERIC_SCISSOR_TL,
        1 << 31 | 5 | 6 << 16,
    );
    let s = with(s, C, reg::PA_SC_WINDOW_SCISSOR_BR, 100 | 30 << 16);
    let s = with(s, C, reg::PA_SC_SCREEN_SCISSOR_TL, 7 | 2 << 16);
    assert_eq!(
        rect(&s),
        Ok(Rect {
            x0: 7,
            y0: 6,
            x1: 100,
            y1: 30
        })
    );
    // The viewport scissor counts only when it is enabled.
    let v = with(
        base.clone(),
        C,
        reg::PA_SC_VPORT_SCISSOR_0_BR,
        10 | 10 << 16,
    );
    assert_eq!(rect(&v).map(|r| (r.x1, r.y1)), Ok((10, 10)));
    let off = with(v, C, reg::PA_SC_MODE_CNTL_0, 0);
    assert_eq!(rect(&off).map(|r| (r.x1, r.y1)), Ok((128, 40)));
    // A larger screen scissor is cut to the target; an empty one is empty,
    // whatever the viewport.
    let big = with(base.clone(), C, reg::PA_SC_SCREEN_SCISSOR_BR, 0xFFFF_FFFF);
    assert_eq!(rect(&big).map(|r| (r.x1, r.y1)), Ok((128, 40)));
    let empty = with(base.clone(), C, reg::PA_SC_GENERIC_SCISSOR_BR, 0);
    let empty = with(empty, C, reg::PA_CL_VPORT_XSCALE, 8f32.to_bits());
    assert!(rect(&empty).unwrap().is_empty());
}

#[test]
fn triangle_edge_rule_is_explicit_and_checked_at_each_draw() {
    use RegSpace::Context as C;
    let base = setup().registers();
    let expected = launch(&base, AUTO).unwrap();
    for mask in 0..16 {
        // Point/line/rectangle edge fields cannot change triangle coverage.
        for other in [0, 0xFFFF_FFF0] {
            let registers = with(base.clone(), C, reg::PA_SC_EDGERULE, other | mask);
            let result = launch(&registers, AUTO);
            if mask == 0xA {
                assert_eq!(result, Ok(expected));
            } else {
                assert_eq!(
                    result,
                    Err(LaunchError::Unsupported {
                        field: "PA_SC_EDGERULE ER_TRI"
                    })
                );
            }
        }
    }
    let mut missing = base.clone();
    missing.retain(|&(space, offset, _)| space != C || offset != reg::PA_SC_EDGERULE);
    assert_eq!(
        launch(&missing, AUTO),
        Err(LaunchError::MissingState {
            what: "PA_SC_EDGERULE ER_TRI"
        })
    );
    let mut commands = decoded(&base, AUTO);
    let first = commands.commands.len() - 1;
    set(&mut commands, C, reg::PA_SC_EDGERULE, 0x5);
    push(&mut commands, Op::Draw(AUTO));
    let second = commands.commands.len() - 1;
    let ordered = Ordered::new(&commands).unwrap();
    assert!(ordered.graphics_launch(first).is_ok());
    assert_eq!(
        ordered.graphics_launch(second),
        Err(LaunchError::Unsupported {
            field: "PA_SC_EDGERULE ER_TRI"
        })
    );
}
