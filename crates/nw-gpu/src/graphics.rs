//! Draw launch state from the registers a draw was reached with (#142).
//!
//! [`Ordered::graphics_launch`] gathers what one draw needs from the
//! per-command register view: the NGG program (passthrough, or a full one
//! with its decoded [`NggStage`], #88) and the pixel program (address,
//! RSRC words, user data, wave size), the pixel program's launch inputs,
//! the color target, the viewport, the scissor and
//! the cull state. It models one draw shape exactly, and refuses every other
//! value of a register it reads with the field that differs
//! ([`LaunchError::Unsupported`]); a register the draw needs but the
//! submission did not write before it is [`LaunchError::MissingState`],
//! never a guessed default. The modelled shape is in `docs/GPU_COMMANDS.md`
//! (Draws).
//!
//! Registers this module does not read are assumed not to change the
//! draw's output: binning, small-primitive filters, stereo
//! and the guard band. Those that would are listed as residuals there.
//!
//! Field positions follow Mesa's public gfx10.3 register database
//! (`src/amd/registers/gfx103.json`), as [`crate::waves`] does.

use crate::decode::{Draw, IndexType, Op, RegSpace};
use crate::ngg::{NggError, NggRegister, NggRegisters, NggStage};
use crate::ordered::{LaunchError, Ordered};
use nw_memory::GuestVa;

/// Register offsets in their spaces ([`RegSpace`]).
pub mod reg {
    // SH.
    pub const SPI_SHADER_PGM_LO_PS: u32 = 0x008;
    pub const SPI_SHADER_PGM_HI_PS: u32 = 0x009;
    pub const SPI_SHADER_PGM_RSRC1_PS: u32 = 0x00A;
    pub const SPI_SHADER_PGM_RSRC2_PS: u32 = 0x00B;
    pub const SPI_SHADER_USER_DATA_PS_0: u32 = 0x00C;
    pub const SPI_SHADER_PGM_RSRC1_GS: u32 = 0x08A;
    pub const SPI_SHADER_PGM_RSRC2_GS: u32 = 0x08B;
    pub const SPI_SHADER_USER_DATA_GS_0: u32 = 0x08C;
    pub const SPI_SHADER_PGM_LO_ES: u32 = 0x0C8;
    pub const SPI_SHADER_PGM_HI_ES: u32 = 0x0C9;
    // Context.
    pub const PA_SC_SCREEN_SCISSOR_TL: u32 = 0x00C;
    pub const PA_SC_SCREEN_SCISSOR_BR: u32 = 0x00D;
    pub const PA_SC_WINDOW_OFFSET: u32 = 0x080;
    pub const PA_SC_WINDOW_SCISSOR_TL: u32 = 0x081;
    pub const PA_SC_WINDOW_SCISSOR_BR: u32 = 0x082;
    pub const PA_SC_CLIPRECT_RULE: u32 = 0x083;
    pub const PA_SC_EDGERULE: u32 = 0x08C;
    pub const CB_TARGET_MASK: u32 = 0x08E;
    pub const CB_SHADER_MASK: u32 = 0x08F;
    pub const PA_SC_GENERIC_SCISSOR_TL: u32 = 0x090;
    pub const PA_SC_GENERIC_SCISSOR_BR: u32 = 0x091;
    pub const PA_SC_VPORT_SCISSOR_0_TL: u32 = 0x094;
    pub const PA_SC_VPORT_SCISSOR_0_BR: u32 = 0x095;
    /// XSCALE, XOFFSET, YSCALE, YOFFSET (f32 bits) from here.
    pub const PA_CL_VPORT_XSCALE: u32 = 0x10F;
    /// One per interpolant, up to 32.
    pub const SPI_PS_INPUT_CNTL_0: u32 = 0x191;
    pub const SPI_VS_OUT_CONFIG: u32 = 0x1B1;
    pub const SPI_PS_INPUT_ENA: u32 = 0x1B3;
    pub const SPI_PS_INPUT_ADDR: u32 = 0x1B4;
    pub const SPI_PS_IN_CONTROL: u32 = crate::waves::reg::SPI_PS_IN_CONTROL;
    pub const SPI_BARYC_CNTL: u32 = 0x1B8;
    pub const SPI_SHADER_IDX_FORMAT: u32 = 0x1C2;
    pub const SPI_SHADER_POS_FORMAT: u32 = 0x1C3;
    pub const SPI_SHADER_Z_FORMAT: u32 = 0x1C4;
    pub const SPI_SHADER_COL_FORMAT: u32 = 0x1C5;
    pub const CB_BLEND0_CONTROL: u32 = 0x1E0;
    pub const DB_DEPTH_CONTROL: u32 = 0x200;
    pub const CB_COLOR_CONTROL: u32 = 0x202;
    pub const DB_SHADER_CONTROL: u32 = 0x203;
    pub const PA_CL_CLIP_CNTL: u32 = 0x204;
    pub const PA_SU_SC_MODE_CNTL: u32 = 0x205;
    pub const PA_CL_VTE_CNTL: u32 = 0x206;
    pub const PA_CL_VS_OUT_CNTL: u32 = 0x207;
    pub const PA_CL_VRS_CNTL: u32 = 0x212;
    pub const PA_SC_MODE_CNTL_0: u32 = 0x292;
    pub const VGT_SHADER_STAGES_EN: u32 = crate::waves::reg::VGT_SHADER_STAGES_EN;
    pub const DB_ALPHA_TO_MASK: u32 = 0x2DC;
    pub const PA_SC_AA_CONFIG: u32 = 0x2F8;
    pub const PA_SU_VTX_CNTL: u32 = 0x2F9;
    pub const PA_SC_AA_MASK_X0Y0_X1Y0: u32 = 0x30E;
    pub const PA_SC_AA_MASK_X0Y1_X1Y1: u32 = 0x30F;
    pub const PA_SC_CONSERVATIVE_RASTERIZATION_CNTL: u32 = 0x313;
    pub const CB_COLOR0_BASE: u32 = 0x318;
    pub const CB_COLOR0_VIEW: u32 = 0x31B;
    pub const CB_COLOR0_INFO: u32 = 0x31C;
    pub const CB_COLOR0_ATTRIB: u32 = 0x31D;
    pub const CB_COLOR0_BASE_EXT: u32 = 0x390;
    pub const CB_COLOR0_ATTRIB2: u32 = 0x3B0;
    pub const CB_COLOR0_ATTRIB3: u32 = 0x3B8;
    // Uconfig.
    pub const VGT_PRIMITIVE_TYPE: u32 = 0x242;
    pub const GE_MIN_VTX_INDX: u32 = 0x249;
    pub const GE_INDX_OFFSET: u32 = 0x24A;
    pub const GE_MULTI_PRIM_IB_RESET_EN: u32 = 0x24B;
    pub const GE_MAX_VTX_INDX: u32 = 0x259;
}

/// User-data registers of a graphics stage (`SPI_SHADER_USER_DATA_*_0..31`).
pub const MAX_GRAPHICS_USER_DATA: usize = 32;

/// One graphics stage's program and launch words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageLaunch {
    pub shader: GuestVa,
    /// `SPI_SHADER_PGM_RSRC1_*`: the program's float mode.
    pub rsrc1: u32,
    pub wave32: bool,
    /// `SHARED_VGPR_CNT` of `SPI_SHADER_PGM_RSRC2_*`.
    pub shared_vgprs: u8,
    /// `USER_SGPR`: the words of `user_data` the program receives.
    pub user_sgprs: u8,
    pub user_data: [u32; MAX_GRAPHICS_USER_DATA],
}

impl StageLaunch {
    pub fn user_data(&self) -> &[u32] {
        &self.user_data[..usize::from(self.user_sgprs)]
    }
}

/// The pixel program's launch VGPRs, allocated in this order from v0:
/// perspective i, j; linear i, j; position x; position y.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelInputs {
    pub perspective: bool,
    pub linear: bool,
    pub x: bool,
    pub y: bool,
}

/// A linear `COLOR_8_8_8_8` UNORM target of `width` by `height` pixels with
/// a row pitch of `width` pixels: R, G, B, A in byte order, or B, G, R, A
/// with `bgra`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorTarget {
    pub base: GuestVa,
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
}

impl ColorTarget {
    pub fn bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }
}

/// The viewport in Vulkan's terms: framebuffer coordinates
/// `x + width / 2 * xd` and `y + height / 2 * yd`, equal to the guest's
/// `XOFFSET + XSCALE * xd` and `YOFFSET + YSCALE * yd` in exact arithmetic.
/// `height` is negative when `YSCALE` is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Pixels `x0..x1` by `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl Rect {
    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }
}

/// One draw's launch, as the registers stood when it was reached.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphicsLaunch {
    /// Index of the draw in [`crate::decode::Decoded::commands`].
    pub command: usize,
    pub draw: Draw,
    /// The NGG program (`SPI_SHADER_PGM_*_ES`, `*_GS`).
    pub vertex: StageLaunch,
    /// `None` for the passthrough program, which runs as a vertex shader.
    /// Otherwise (`PRIMGEN_PASSTHRU_EN` = 0) the NGG stage decoded by
    /// [`NggStage::decode`] from the registers as they stood at the draw,
    /// its LDS (`LDS_SIZE`) included: the program runs as a mesh shader
    /// (#88). A register `CLEAR_STATE` reset counts as unwritten, as for
    /// every other register here ([`Ordered::register`]).
    pub ngg: Option<NggStage>,
    /// `ES_VGPR_COMP_CNT` is 3: v8 holds the instance index.
    pub instance_index: bool,
    pub pixel: StageLaunch,
    pub inputs: PixelInputs,
    /// `NUM_INTERP`: attribute k reads the vertex program's param k.
    pub interpolants: u8,
    /// Params the vertex program exports (`VS_EXPORT_COUNT + 1`, or 0 with
    /// `NO_PC_EXPORT`).
    pub exports: u8,
    pub target: ColorTarget,
    pub viewport: Viewport,
    /// The intersection of every enabled scissor and the target: no pixel
    /// outside it is written. Inside the viewport, so the guard band never
    /// shows.
    pub scissor: Rect,
    pub cull_front: bool,
    pub cull_back: bool,
    /// `FACE`: clockwise triangles are front-facing.
    pub front_clockwise: bool,
}

/// Mask of the bits `lo..=hi`.
const fn bits(lo: u32, hi: u32) -> u32 {
    (u32::MAX >> (31 - hi)) & (u32::MAX << lo)
}

/// The register window of one stage's program.
struct Stage {
    lo: u32,
    hi: u32,
    rsrc1: u32,
    rsrc2: u32,
    user: u32,
    lo_name: &'static str,
    hi_name: &'static str,
    rsrc1_name: &'static str,
    rsrc2_name: &'static str,
    user_name: &'static str,
}

const VERTEX: Stage = Stage {
    lo: reg::SPI_SHADER_PGM_LO_ES,
    hi: reg::SPI_SHADER_PGM_HI_ES,
    rsrc1: reg::SPI_SHADER_PGM_RSRC1_GS,
    rsrc2: reg::SPI_SHADER_PGM_RSRC2_GS,
    user: reg::SPI_SHADER_USER_DATA_GS_0,
    lo_name: "SPI_SHADER_PGM_LO_ES",
    hi_name: "SPI_SHADER_PGM_HI_ES",
    rsrc1_name: "SPI_SHADER_PGM_RSRC1_GS",
    rsrc2_name: "SPI_SHADER_PGM_RSRC2_GS",
    user_name: "SPI_SHADER_USER_DATA_GS",
};

const PIXEL: Stage = Stage {
    lo: reg::SPI_SHADER_PGM_LO_PS,
    hi: reg::SPI_SHADER_PGM_HI_PS,
    rsrc1: reg::SPI_SHADER_PGM_RSRC1_PS,
    rsrc2: reg::SPI_SHADER_PGM_RSRC2_PS,
    user: reg::SPI_SHADER_USER_DATA_PS_0,
    lo_name: "SPI_SHADER_PGM_LO_PS",
    hi_name: "SPI_SHADER_PGM_HI_PS",
    rsrc1_name: "SPI_SHADER_PGM_RSRC1_PS",
    rsrc2_name: "SPI_SHADER_PGM_RSRC2_PS",
    user_name: "SPI_SHADER_USER_DATA_PS",
};

/// Fails with `field` unless `value` holds `expected` under `mask`.
fn expect(value: u32, mask: u32, expected: u32, field: &'static str) -> Result<(), LaunchError> {
    if value & mask == expected {
        Ok(())
    } else {
        Err(LaunchError::Unsupported { field })
    }
}

/// A scissor from its TL and BR registers: 15-bit (window, generic and
/// viewport scissors) or 16-bit (screen) coordinates; BR is exclusive.
fn scissor(tl: u32, br: u32, wide: bool) -> Rect {
    let mask = if wide { 0xFFFF } else { 0x7FFF };
    Rect {
        x0: tl & mask,
        y0: tl >> 16 & mask,
        x1: br & mask,
        y1: br >> 16 & mask,
    }
}

impl Ordered<'_> {
    /// The launch of the draw at `command`, from the registers as they
    /// stood there. Indirect draws are returned too; executing them is the
    /// caller's to refuse. O(R log V) for the R registers read.
    pub fn graphics_launch(&self, command: usize) -> Result<GraphicsLaunch, LaunchError> {
        let Some(Op::Draw(draw)) = self.decoded().commands.get(command).map(|c| &c.op) else {
            return Err(LaunchError::NotADraw);
        };
        let get = |space, offset, what| {
            self.register(command, space, offset)
                .ok_or(LaunchError::MissingState { what })
        };
        let cx = |offset, what| get(RegSpace::Context, offset, what);
        let uc = |offset, what| get(RegSpace::Uconfig, offset, what);
        let unsupported = |field| Err(LaunchError::Unsupported { field });

        // Stages: NGG with the passthrough primitive shader or a full one
        // (#88), no tessellation or geometry stage, no fast launch, the
        // allocation message sent.
        let stages = cx(reg::VGT_SHADER_STAGES_EN, "VGT_SHADER_STAGES_EN")?;
        expect(stages, bits(3, 4), 2 << 3, "ES_EN")?;
        expect(stages, 1 << 13, 1 << 13, "PRIMGEN_EN")?;
        let passthrough = stages & 1 << 25 != 0;
        // LS, HS, GS, VS, DYNAMIC_HS, DISPATCH_DRAW, VS_WAVE_ID,
        // ORDERED_ID_MODE, GS_FAST_LAUNCH, NGG_WAVE_ID, PASSTHRU_NO_MSG and
        // the reserved bits. MAX_PRIMGRP_IN_WAVE, DIS_DEALLOC_ACCUM and the
        // wave sizes of disabled stages only shape waves.
        let refused = bits(0, 2) | bits(5, 9) | 1 << 12 | 1 << 14 | bits(19, 20) | 1 << 24;
        expect(
            stages,
            refused | bits(26, 31),
            0,
            "VGT_SHADER_STAGES_EN stage or launch mode",
        )?;
        let waves = crate::waves::GraphicsWaves::from_registers(
            stages,
            cx(reg::SPI_PS_IN_CONTROL, "SPI_PS_IN_CONTROL")?,
        );

        let (vertex, vertex_rsrc2) = self.stage(command, &VERTEX)?;
        // RSRC1_GS: PRIV (20), bits 22 and 28 reserved.
        expect(
            vertex.rsrc1,
            1 << 20 | 1 << 22 | 1 << 28,
            0,
            "SPI_SHADER_PGM_RSRC1_GS",
        )?;
        // RSRC2_GS: SCRATCH_EN, TRAP_PRESENT, EXCP_EN, OC_LDS_EN, LDS_SIZE.
        expect(
            vertex_rsrc2,
            1 | bits(6, 15),
            0,
            "SPI_SHADER_PGM_RSRC2_GS trap or exceptions",
        )?;
        // A passthrough program runs as a vertex shader, which has no LDS.
        // A full NGG program's LDS is the decoded stage's.
        let ngg = if passthrough {
            expect(vertex_rsrc2, bits(18, 26), 0, "SPI_SHADER_PGM_RSRC2_GS LDS")?;
            None
        } else {
            Some(self.ngg_stage(command)?)
        };
        let vertex = StageLaunch {
            wave32: waves.geometry == crate::waves::WaveSize::Wave32,
            ..vertex
        };
        let instance_index = vertex_rsrc2 >> 16 & 3 == 3;

        let (pixel, pixel_rsrc2) = self.stage(command, &PIXEL)?;
        // RSRC1_PS: PRIV (20), LOAD_PROVOKING_VTX (27), reserved 22, 28, 30, 31.
        expect(
            pixel.rsrc1,
            1 << 20 | 1 << 22 | bits(27, 28) | bits(30, 31),
            0,
            "SPI_SHADER_PGM_RSRC1_PS",
        )?;
        // RSRC2_PS: SCRATCH_EN, TRAP_PRESENT, WAVE_CNT_EN, EXTRA_LDS_SIZE,
        // EXCP_EN and the collision loads.
        expect(pixel_rsrc2, 1 | bits(6, 26), 0, "SPI_SHADER_PGM_RSRC2_PS")?;
        let pixel = StageLaunch {
            wave32: waves.pixel == crate::waves::WaveSize::Wave32,
            ..pixel
        };

        // Pixel launch VGPRs: the centers' barycentrics and the position.
        let ena = cx(reg::SPI_PS_INPUT_ENA, "SPI_PS_INPUT_ENA")?;
        let addr = cx(reg::SPI_PS_INPUT_ADDR, "SPI_PS_INPUT_ADDR")?;
        if ena != addr {
            return unsupported("SPI_PS_INPUT_ADDR other than SPI_PS_INPUT_ENA");
        }
        expect(
            ena,
            !(1 << 1 | 1 << 5 | 1 << 8 | 1 << 9),
            0,
            "SPI_PS_INPUT_ENA input",
        )?;
        if ena & (1 << 1 | 1 << 5) == 0 {
            return unsupported("SPI_PS_INPUT_ENA without barycentrics");
        }
        let inputs = PixelInputs {
            perspective: ena >> 1 & 1 != 0,
            linear: ena >> 5 & 1 != 0,
            x: ena >> 8 & 1 != 0,
            y: ena >> 9 & 1 != 0,
        };
        expect(
            cx(reg::SPI_BARYC_CNTL, "SPI_BARYC_CNTL")?,
            u32::MAX,
            0,
            "SPI_BARYC_CNTL",
        )?;
        let ps_in = cx(reg::SPI_PS_IN_CONTROL, "SPI_PS_IN_CONTROL")?;
        // OFFCHIP_PARAM_EN, NUM_PRIM_INTERP and the reserved bits.
        expect(
            ps_in,
            1 << 6 | 1 << 7 | bits(9, 13) | bits(16, 31),
            0,
            "SPI_PS_IN_CONTROL",
        )?;
        let interpolants = (ps_in & 0x3F) as u8;
        if interpolants > 32 {
            return unsupported("NUM_INTERP");
        }
        let out = cx(reg::SPI_VS_OUT_CONFIG, "SPI_VS_OUT_CONFIG")?;
        // VS_HALF_PACK, PRIM_EXPORT_COUNT and the reserved bits.
        expect(out, 1 | 1 << 6 | bits(8, 31), 0, "SPI_VS_OUT_CONFIG")?;
        let exports = if out >> 7 & 1 != 0 {
            0
        } else {
            (out >> 1 & 0x1F) as u8 + 1
        };
        if interpolants > exports {
            return unsupported("NUM_INTERP beyond the exported params");
        }
        for k in 0..u32::from(interpolants) {
            // OFFSET k, no default value, flat shading, sprite or fp16 mode.
            let control = cx(reg::SPI_PS_INPUT_CNTL_0 + k, "SPI_PS_INPUT_CNTL")?;
            expect(control, u32::MAX, k, "SPI_PS_INPUT_CNTL")?;
        }
        let formats = [
            (reg::SPI_SHADER_IDX_FORMAT, "SPI_SHADER_IDX_FORMAT", 1),
            (reg::SPI_SHADER_POS_FORMAT, "SPI_SHADER_POS_FORMAT", 4),
            (reg::SPI_SHADER_Z_FORMAT, "SPI_SHADER_Z_FORMAT", 0),
            (reg::SPI_SHADER_COL_FORMAT, "SPI_SHADER_COL_FORMAT", 9),
        ];
        for (offset, name, value) in formats {
            expect(cx(offset, name)?, u32::MAX, value, name)?;
        }

        let target = self.target(command)?;
        // Output merger: one target written whole, without blending, ROP
        // other than copy, depth, stencil, alpha-to-coverage or MSAA.
        let exact = [
            (reg::CB_TARGET_MASK, "CB_TARGET_MASK", u32::MAX, 0xF),
            (reg::CB_SHADER_MASK, "CB_SHADER_MASK", u32::MAX, 0xF),
            // MODE normal, ROP3 copy; DISABLE_DUAL_QUAD only shapes work.
            (
                reg::CB_COLOR_CONTROL,
                "CB_COLOR_CONTROL",
                !1,
                1 << 4 | 0xCC << 16,
            ),
            (
                reg::CB_BLEND0_CONTROL,
                "CB_BLEND0_CONTROL ENABLE",
                1 << 30,
                0,
            ),
            // Stencil, Z, Z write, depth bounds, colour writes on depth pass.
            (
                reg::DB_DEPTH_CONTROL,
                "DB_DEPTH_CONTROL",
                bits(0, 3) | 1 << 31,
                0,
            ),
            // Z, stencil and mask exports, coverage to mask, POPS.
            (
                reg::DB_SHADER_CONTROL,
                "DB_SHADER_CONTROL",
                bits(0, 2) | bits(7, 8) | 1 << 16,
                0,
            ),
            (reg::DB_ALPHA_TO_MASK, "DB_ALPHA_TO_MASK", 1, 0),
            (
                reg::PA_SC_AA_CONFIG,
                "PA_SC_AA_CONFIG",
                bits(0, 2) | bits(20, 22),
                0,
            ),
            (
                reg::PA_SC_AA_MASK_X0Y0_X1Y0,
                "PA_SC_AA_MASK",
                u32::MAX,
                u32::MAX,
            ),
            (
                reg::PA_SC_AA_MASK_X0Y1_X1Y1,
                "PA_SC_AA_MASK",
                u32::MAX,
                u32::MAX,
            ),
            (
                reg::PA_SC_CONSERVATIVE_RASTERIZATION_CNTL,
                "PA_SC_CONSERVATIVE_RASTERIZATION_CNTL",
                1 | 1 << 5,
                0,
            ),
            (reg::PA_CL_VRS_CNTL, "PA_CL_VRS_CNTL", u32::MAX, 0),
            // Viewport transform on all axes, w not reciprocal, xy and z not
            // pre-divided; PERFCOUNTER_REF is a counter.
            (reg::PA_CL_VTE_CNTL, "PA_CL_VTE_CNTL", !(1 << 11), 0x43F),
            (reg::PA_CL_VS_OUT_CNTL, "PA_CL_VS_OUT_CNTL", u32::MAX, 0),
            // Pixel centers at .5, round to even, 1/256 subpixel steps.
            (reg::PA_SU_VTX_CNTL, "PA_SU_VTX_CNTL", u32::MAX, 0x2D),
            // ER_TRI L:R:T:B = 1010: the left/top convention used by
            // RADV. Other primitive edge fields do not affect triangles.
            (reg::PA_SC_EDGERULE, "PA_SC_EDGERULE ER_TRI", 0xF, 0xA),
            (reg::PA_SC_WINDOW_OFFSET, "PA_SC_WINDOW_OFFSET", u32::MAX, 0),
            (
                reg::PA_SC_CLIPRECT_RULE,
                "PA_SC_CLIPRECT_RULE",
                u32::MAX,
                0xFFFF,
            ),
        ];
        for (offset, name, mask, value) in exact {
            expect(cx(offset, name)?, mask, value, name)?;
        }
        let mode0 = cx(reg::PA_SC_MODE_CNTL_0, "PA_SC_MODE_CNTL_0")?;
        expect(mode0, 1, 0, "MSAA_ENABLE")?;
        // Clipping: D3D clip space with both z planes, no user planes,
        // rasterization on; linear attributes clipped as D3D requires.
        let clip = cx(reg::PA_CL_CLIP_CNTL, "PA_CL_CLIP_CNTL")?;
        expect(
            clip,
            1 << 19 | 1 << 24,
            1 << 19 | 1 << 24,
            "DX_CLIP_SPACE_DEF and DX_LINEAR_ATTR_CLIP_ENA",
        )?;
        expect(
            clip,
            bits(0, 5) | bits(13, 18) | 1 << 22 | bits(26, 28),
            0,
            "PA_CL_CLIP_CNTL",
        )?;
        let su = cx(reg::PA_SU_SC_MODE_CNTL, "PA_SU_SC_MODE_CNTL")?;
        // Polygon mode, polygon offset, perspective correction off,
        // MULTI_PRIM_IB_ENA and the quad shape bits.
        expect(
            su,
            bits(3, 4) | bits(11, 13) | bits(20, 23),
            0,
            "PA_SU_SC_MODE_CNTL",
        )?;

        // Primitive assembly and index processing.
        expect(
            uc(reg::VGT_PRIMITIVE_TYPE, "VGT_PRIMITIVE_TYPE")?,
            u32::MAX,
            4,
            "VGT_PRIMITIVE_TYPE",
        )?;
        expect(
            uc(reg::GE_MIN_VTX_INDX, "GE_MIN_VTX_INDX")?,
            u32::MAX,
            0,
            "GE_MIN_VTX_INDX",
        )?;
        expect(
            uc(reg::GE_MAX_VTX_INDX, "GE_MAX_VTX_INDX")?,
            u32::MAX,
            u32::MAX,
            "GE_MAX_VTX_INDX",
        )?;
        expect(
            uc(reg::GE_INDX_OFFSET, "GE_INDX_OFFSET")?,
            u32::MAX,
            0,
            "GE_INDX_OFFSET",
        )?;
        if let Draw::Indexed { index, .. } | Draw::IndexedIndirect { index, .. } = draw {
            let reset = uc(reg::GE_MULTI_PRIM_IB_RESET_EN, "GE_MULTI_PRIM_IB_RESET_EN")?;
            expect(reset, 1, 0, "GE_MULTI_PRIM_IB_RESET_EN")?;
            if *index == IndexType::U8 {
                return unsupported("8-bit indices");
            }
        }

        let viewport = self.viewport(command)?;
        let mut area = Rect {
            x0: 0,
            y0: 0,
            x1: target.width,
            y1: target.height,
        };
        let pairs = [
            (reg::PA_SC_SCREEN_SCISSOR_TL, "PA_SC_SCREEN_SCISSOR", true),
            (reg::PA_SC_WINDOW_SCISSOR_TL, "PA_SC_WINDOW_SCISSOR", false),
            (
                reg::PA_SC_GENERIC_SCISSOR_TL,
                "PA_SC_GENERIC_SCISSOR",
                false,
            ),
            (
                reg::PA_SC_VPORT_SCISSOR_0_TL,
                "PA_SC_VPORT_SCISSOR_0",
                false,
            ),
        ];
        for (tl, name, wide) in pairs {
            if tl == reg::PA_SC_VPORT_SCISSOR_0_TL && mode0 >> 1 & 1 == 0 {
                continue;
            }
            area = area.intersect(scissor(cx(tl, name)?, cx(tl + 1, name)?, wide));
        }
        // The hardware clips to its guard band, not the viewport: a pixel
        // outside the viewport could be written there and not on the host.
        let (left, right) = (viewport.x, viewport.x + viewport.width);
        let (top, bottom) = if viewport.height < 0.0 {
            (viewport.y + viewport.height, viewport.y)
        } else {
            (viewport.y, viewport.y + viewport.height)
        };
        let inside = area.is_empty()
            || (left <= area.x0 as f32
                && area.x1 as f32 <= right
                && top <= area.y0 as f32
                && area.y1 as f32 <= bottom);
        if !inside {
            return unsupported("scissor beyond the viewport");
        }
        Ok(GraphicsLaunch {
            command,
            draw: *draw,
            vertex,
            ngg,
            instance_index,
            pixel,
            inputs,
            interpolants,
            exports,
            target,
            viewport,
            scissor: area,
            cull_front: su & 1 != 0,
            cull_back: su >> 1 & 1 != 0,
            front_clockwise: su >> 2 & 1 != 0,
        })
    }

    /// The full NGG stage of the draw at `command`: every [`NggRegister`]
    /// as it stood there, decoded. A register reset by `CLEAR_STATE` is
    /// missing, as everywhere in this module. O(log V) for each of the
    /// twenty registers.
    fn ngg_stage(&self, command: usize) -> Result<NggStage, LaunchError> {
        let mut registers = NggRegisters::default();
        for register in NggRegister::ALL {
            let (space, offset) = register.location();
            let value = self
                .register(command, space, offset)
                .ok_or(LaunchError::MissingState {
                    what: register.name(),
                })?;
            registers.set(register, value);
        }
        NggStage::decode(&registers).map_err(|error| match error {
            NggError::Missing(register) => LaunchError::MissingState {
                what: register.name(),
            },
            NggError::Unsupported { field, .. } => LaunchError::Unsupported { field },
        })
    }

    /// A stage's program, RSRC1, user data and shared VGPRs (wave size
    /// unset), and its RSRC2.
    fn stage(&self, command: usize, s: &Stage) -> Result<(StageLaunch, u32), LaunchError> {
        let sh = |offset, what| {
            self.register(command, RegSpace::Sh, offset)
                .ok_or(LaunchError::MissingState { what })
        };
        let lo = sh(s.lo, s.lo_name)?;
        let hi = sh(s.hi, s.hi_name)?;
        expect(hi, !0xFF, 0, s.hi_name)?;
        let rsrc1 = sh(s.rsrc1, s.rsrc1_name)?;
        let rsrc2 = sh(s.rsrc2, s.rsrc2_name)?;
        // USER_SGPR with USER_SGPR_MSB.
        let user_sgprs = (rsrc2 >> 1 & 0x1F | (rsrc2 >> 27 & 1) << 5) as u8;
        if usize::from(user_sgprs) > MAX_GRAPHICS_USER_DATA {
            return Err(LaunchError::Unsupported {
                field: s.rsrc2_name,
            });
        }
        let mut user_data = [0; MAX_GRAPHICS_USER_DATA];
        for (i, word) in user_data
            .iter_mut()
            .enumerate()
            .take(usize::from(user_sgprs))
        {
            *word = sh(s.user + i as u32, s.user_name)?;
        }
        let launch = StageLaunch {
            shader: GuestVa(u64::from(lo) << 8 | u64::from(hi) << 40),
            rsrc1,
            wave32: false,
            shared_vgprs: (rsrc2 >> 28) as u8,
            user_sgprs,
            user_data,
        };
        Ok((launch, rsrc2))
    }

    /// Color target 0, refused unless it is the modelled linear UNORM8 one.
    fn target(&self, command: usize) -> Result<ColorTarget, LaunchError> {
        let cx = |offset, what| {
            self.register(command, RegSpace::Context, offset)
                .ok_or(LaunchError::MissingState { what })
        };
        let info = cx(reg::CB_COLOR0_INFO, "CB_COLOR0_INFO")?;
        expect(info, bits(2, 6), 10 << 2, "CB_COLOR0_INFO FORMAT")?;
        expect(info, bits(8, 10), 0, "CB_COLOR0_INFO NUMBER_TYPE")?;
        // ENDIAN, LINEAR_GENERAL, fast clear, compression, the blend
        // optimizations, FMASK, DCC, CMASK and NBC tiling. BLEND_CLAMP and
        // BLEND_BYPASS only act on blending, which is off.
        expect(
            info,
            bits(0, 1) | 1 << 7 | bits(13, 14) | bits(19, 31),
            0,
            "CB_COLOR0_INFO",
        )?;
        // ROUND_MODE 0 rounds a UNORM conversion to nearest, which the host
        // reproduces; 1 is the truncation Mesa selects only for float and
        // integer formats.
        expect(info, 1 << 18, 0, "CB_COLOR0_INFO ROUND_MODE")?;
        // SIMPLE_FLOAT 1 is the only value Mesa sets, for every target; what
        // 0 changes in the conversion is not documented, so it is refused.
        expect(info, 1 << 17, 1 << 17, "CB_COLOR0_INFO SIMPLE_FLOAT")?;
        let swap = info >> 11 & 3;
        if swap > 1 {
            return Err(LaunchError::Unsupported {
                field: "CB_COLOR0_INFO COMP_SWAP",
            });
        }
        let attrib = cx(reg::CB_COLOR0_ATTRIB, "CB_COLOR0_ATTRIB")?;
        expect(attrib, bits(12, 17), 0, "CB_COLOR0_ATTRIB samples")?;
        let attrib2 = cx(reg::CB_COLOR0_ATTRIB2, "CB_COLOR0_ATTRIB2")?;
        expect(attrib2, bits(28, 31), 0, "CB_COLOR0_ATTRIB2 MAX_MIP")?;
        let attrib3 = cx(reg::CB_COLOR0_ATTRIB3, "CB_COLOR0_ATTRIB3")?;
        // A 2D (RESOURCE_TYPE 1) gfx10 (RESOURCE_LEVEL 1) linear surface of
        // one slice, without VRS hints; the meta and FMASK fields are unused
        // without them.
        expect(
            attrib3,
            bits(0, 12) | bits(14, 18) | bits(24, 25) | bits(27, 29) | 1 << 31,
            1 << 24 | 1 << 27,
            "CB_COLOR0_ATTRIB3",
        )?;
        expect(
            cx(reg::CB_COLOR0_VIEW, "CB_COLOR0_VIEW")?,
            u32::MAX,
            0,
            "CB_COLOR0_VIEW",
        )?;
        let base = cx(reg::CB_COLOR0_BASE, "CB_COLOR0_BASE")?;
        let ext = cx(reg::CB_COLOR0_BASE_EXT, "CB_COLOR0_BASE_EXT")?;
        expect(ext, !0xFF, 0, "CB_COLOR0_BASE_EXT")?;
        let width = (attrib2 >> 14 & 0x3FFF) + 1;
        let height = (attrib2 & 0x3FFF) + 1;
        // A linear surface's pitch is the width aligned to at most 256
        // bytes, 64 pixels: equal to the width only at a multiple of it.
        if !width.is_multiple_of(64) {
            return Err(LaunchError::Unsupported {
                field: "CB_COLOR0 width not a multiple of 64",
            });
        }
        Ok(ColorTarget {
            base: GuestVa(u64::from(base) << 8 | u64::from(ext) << 40),
            width,
            height,
            bgra: swap == 1,
        })
    }

    /// Viewport 0 in Vulkan's terms, refused unless the conversion is exact.
    fn viewport(&self, command: usize) -> Result<Viewport, LaunchError> {
        let mut v = [0f32; 4];
        for (i, value) in v.iter_mut().enumerate() {
            let bits = self
                .register(
                    command,
                    RegSpace::Context,
                    reg::PA_CL_VPORT_XSCALE + i as u32,
                )
                .ok_or(LaunchError::MissingState {
                    what: "PA_CL_VPORT",
                })?;
            *value = f32::from_bits(bits);
        }
        let [x_scale, x_offset, y_scale, y_offset] = v;
        // Vulkan's width is positive; its height may be negative.
        let finite = v.iter().all(|f| f.is_finite());
        if !finite || x_scale <= 0.0 || y_scale == 0.0 {
            return Err(LaunchError::Unsupported {
                field: "PA_CL_VPORT scale",
            });
        }
        let (x, width) = (x_offset - x_scale, 2.0 * x_scale);
        let (y, height) = (y_offset - y_scale, 2.0 * y_scale);
        // The host recovers the guest's scale and offset as width / 2 and
        // x + width / 2: exact only if these sums and doublings were.
        let exact = |origin: f32, size: f32, scale: f32, offset: f32| {
            size.is_finite()
                && f64::from(size) == 2.0 * f64::from(scale)
                && f64::from(origin) + f64::from(scale) == f64::from(offset)
        };
        if !exact(x, width, x_scale, x_offset) || !exact(y, height, y_scale, y_offset) {
            return Err(LaunchError::Unsupported {
                field: "PA_CL_VPORT not exact in Vulkan's form",
            });
        }
        Ok(Viewport {
            x,
            y,
            width,
            height,
        })
    }
}

#[cfg(test)]
mod tests;
