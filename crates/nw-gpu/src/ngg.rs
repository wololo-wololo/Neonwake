//! The NGG primitive-shader stage of a draw, decoded from GFX10.3 register
//! values (#88): program address, wave size, LDS, float controls, launch
//! inputs, exports, subgroup limits, primitive types and provoking vertex.
//!
//! Offsets and fields follow Mesa's gfx10.3 register database
//! (`src/amd/registers/gfx103.json` at `mesa-25.2.0`). Field meanings follow
//! Mesa's NGG programming in radeonsi `si_state_shaders.cpp`
//! (`gfx10_shader_ngg`), radv `radv_cmd_buffer.c`
//! (`radv_emit_vgt_shader_config_gfx6`), radv `radv_shader.c` and
//! `ac_shader_util.{c,h}`; see `docs/NGG_CONTRACT.md` and
//! `docs/GPU_COMMANDS.md`, "NGG stage registers".
//!
//! This is a decoder: it rejects only encodings that are reserved, invalid,
//! or hardware state that nothing here models (the API geometry shader,
//! tessellation, scratch, traps). What the mesh lowering supports is a
//! separate policy, checked in `nw-shader` (`module_cache::check_mesh`), so
//! the policy can widen while the decode stays true to the hardware.
//!
//! The command decoder does not track graphics registers, so
//! [`NggRegisters`] folds its graphics-queue `SetRegisters` and `ClearState`
//! commands. `CLEAR_STATE` loads the clear-state values into the context
//! registers ([`NggRegister::clear_state`]), and drivers then skip writes of
//! equal values, so a cleared register decodes to its clear-state value and
//! the stage records it ([`NggStage::cleared`]). A register that was never
//! written nor cleared is missing: decoding fails rather than assuming a
//! value.

use crate::decode::{Op, RegSpace};

pub mod subgroup;

/// The registers an NGG stage is decoded from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NggRegister {
    SpiShaderPgmRsrc1Gs,
    SpiShaderPgmRsrc2Gs,
    SpiShaderPgmLoEs,
    SpiShaderPgmHiEs,
    VgtShaderStagesEn,
    GeCntl,
    GeNggSubgrpCntl,
    GeMaxOutputPerSubgroup,
    VgtGsOnchipCntl,
    VgtPrimitiveType,
    VgtGsOutPrimType,
    VgtPrimitiveidEn,
    PaClVteCntl,
    PaSuScModeCntl,
    PaScModeCntl0,
    PaClVsOutCntl,
    PaClNggCntl,
    SpiVsOutConfig,
    SpiShaderPosFormat,
    SpiShaderIdxFormat,
}

impl NggRegister {
    pub const ALL: [Self; 20] = [
        Self::SpiShaderPgmRsrc1Gs,
        Self::SpiShaderPgmRsrc2Gs,
        Self::SpiShaderPgmLoEs,
        Self::SpiShaderPgmHiEs,
        Self::VgtShaderStagesEn,
        Self::GeCntl,
        Self::GeNggSubgrpCntl,
        Self::GeMaxOutputPerSubgroup,
        Self::VgtGsOnchipCntl,
        Self::VgtPrimitiveType,
        Self::VgtGsOutPrimType,
        Self::VgtPrimitiveidEn,
        Self::PaClVteCntl,
        Self::PaSuScModeCntl,
        Self::PaScModeCntl0,
        Self::PaClVsOutCntl,
        Self::PaClNggCntl,
        Self::SpiVsOutConfig,
        Self::SpiShaderPosFormat,
        Self::SpiShaderIdxFormat,
    ];

    /// The register's name in gfx103.json.
    pub const fn name(self) -> &'static str {
        match self {
            Self::SpiShaderPgmRsrc1Gs => "SPI_SHADER_PGM_RSRC1_GS",
            Self::SpiShaderPgmRsrc2Gs => "SPI_SHADER_PGM_RSRC2_GS",
            Self::SpiShaderPgmLoEs => "SPI_SHADER_PGM_LO_ES",
            Self::SpiShaderPgmHiEs => "SPI_SHADER_PGM_HI_ES",
            Self::VgtShaderStagesEn => "VGT_SHADER_STAGES_EN",
            Self::GeCntl => "GE_CNTL",
            Self::GeNggSubgrpCntl => "GE_NGG_SUBGRP_CNTL",
            Self::GeMaxOutputPerSubgroup => "GE_MAX_OUTPUT_PER_SUBGROUP",
            Self::VgtGsOnchipCntl => "VGT_GS_ONCHIP_CNTL",
            Self::VgtPrimitiveType => "VGT_PRIMITIVE_TYPE",
            Self::VgtGsOutPrimType => "VGT_GS_OUT_PRIM_TYPE",
            Self::VgtPrimitiveidEn => "VGT_PRIMITIVEID_EN",
            Self::PaClVteCntl => "PA_CL_VTE_CNTL",
            Self::PaSuScModeCntl => "PA_SU_SC_MODE_CNTL",
            Self::PaScModeCntl0 => "PA_SC_MODE_CNTL_0",
            Self::PaClVsOutCntl => "PA_CL_VS_OUT_CNTL",
            Self::PaClNggCntl => "PA_CL_NGG_CNTL",
            Self::SpiVsOutConfig => "SPI_VS_OUT_CONFIG",
            Self::SpiShaderPosFormat => "SPI_SHADER_POS_FORMAT",
            Self::SpiShaderIdxFormat => "SPI_SHADER_IDX_FORMAT",
        }
    }

    /// The register's space and dword offset in it: gfx103.json's byte
    /// address minus the space base (SH 0xB000, context 0x28000, uconfig
    /// 0x30000), divided by 4.
    pub const fn location(self) -> (RegSpace, u32) {
        match self {
            Self::SpiShaderPgmRsrc1Gs => (RegSpace::Sh, 0x08A), // 0xB228
            Self::SpiShaderPgmRsrc2Gs => (RegSpace::Sh, 0x08B), // 0xB22C
            // The merged NGG program's address (contract §8).
            Self::SpiShaderPgmLoEs => (RegSpace::Sh, 0x0C8), // 0xB320
            Self::SpiShaderPgmHiEs => (RegSpace::Sh, 0x0C9), // 0xB324
            Self::VgtShaderStagesEn => (RegSpace::Context, 0x2D5), // 0x28B54
            Self::GeNggSubgrpCntl => (RegSpace::Context, 0x2D3), // 0x28B4C
            Self::GeMaxOutputPerSubgroup => (RegSpace::Context, 0x1FF), // 0x287FC
            Self::VgtGsOnchipCntl => (RegSpace::Context, 0x291), // 0x28A44
            Self::VgtGsOutPrimType => (RegSpace::Context, 0x29B), // 0x28A6C
            Self::VgtPrimitiveidEn => (RegSpace::Context, 0x2A1), // 0x28A84
            Self::PaSuScModeCntl => (RegSpace::Context, 0x205), // 0x28814
            Self::PaClVteCntl => (RegSpace::Context, 0x206), // 0x28818
            Self::PaClVsOutCntl => (RegSpace::Context, 0x207), // 0x2881C
            Self::PaClNggCntl => (RegSpace::Context, 0x20E), // 0x28838
            Self::PaScModeCntl0 => (RegSpace::Context, 0x292), // 0x28A48
            Self::SpiVsOutConfig => (RegSpace::Context, 0x1B1), // 0x286C4
            Self::SpiShaderIdxFormat => (RegSpace::Context, 0x1C2), // 0x28708
            Self::SpiShaderPosFormat => (RegSpace::Context, 0x1C3), // 0x2870C
            Self::GeCntl => (RegSpace::Uconfig, 0x25B),      // 0x3096C
            Self::VgtPrimitiveType => (RegSpace::Uconfig, 0x242), // 0x30908
        }
    }

    /// Bits gfx103.json defines no field for. Set bits are rejected: they
    /// mean the value was written for another register layout.
    /// `PA_SU_SC_MODE_CNTL` and `PA_SC_MODE_CNTL_0` are rasterizer state of
    /// which only a few fields are read here, so their other bits are not
    /// checked.
    const fn reserved(self) -> u32 {
        match self {
            Self::SpiShaderPgmRsrc1Gs => 1 << 22 | 1 << 28,
            Self::SpiShaderPgmHiEs => 0xFFFF_FF00,
            Self::VgtShaderStagesEn => 0xF800_0000,
            Self::GeCntl => 0xFFF0_0000,
            Self::GeNggSubgrpCntl => 0xFFFC_0000,
            Self::GeMaxOutputPerSubgroup => 0xFFFF_FC00,
            Self::VgtPrimitiveType => 0xFFFF_FFC0,
            Self::VgtGsOutPrimType => 3 << 6 | 3 << 14 | 7 << 28,
            Self::VgtPrimitiveidEn => 0xFFFF_FFF8,
            Self::PaClVteCntl => 3 << 6 | 0xFFFF_F000,
            Self::PaClVsOutCntl => 1 << 26 | 1 << 31,
            Self::PaClNggCntl => 0xFFFF_FC00,
            Self::SpiVsOutConfig => 1 | 0xFFFF_E000,
            Self::SpiShaderPosFormat => 0xFFF0_0000,
            Self::SpiShaderIdxFormat => 0xFFFF_FFF0,
            Self::SpiShaderPgmRsrc2Gs
            | Self::SpiShaderPgmLoEs
            | Self::VgtGsOnchipCntl
            | Self::PaSuScModeCntl
            | Self::PaScModeCntl0 => 0,
        }
    }

    /// The value `CLEAR_STATE` loads, for context registers; `None` for SH
    /// and uconfig registers, which it leaves alone.
    ///
    /// From the amdgpu kernel's GFX10 clear-state table
    /// (`drivers/gpu/drm/amd/amdgpu/clearstate_gfx10.h`, `gfx10_cs_data`,
    /// which `gfx_v10_0.c` uses for every GFX10 and GFX10.3 part), cross-
    /// checked against Mesa's `si_set_tracked_regs_to_clear_state`
    /// (`si_gfx_cs.c` at `mesa-25.2.0`): every register here is 0 except
    /// `PA_SU_SC_MODE_CNTL` = 0x4 (`FACE`). `GE_NGG_SUBGRP_CNTL` is a hole
    /// in the kernel table, written as 0; `SPI_SHADER_IDX_FORMAT` is not
    /// tracked by Mesa. The PS5's clear-state buffer is unverified until
    /// #19 captures it.
    pub const fn clear_state(self) -> Option<u32> {
        match self.location().0 {
            RegSpace::Context => Some(match self {
                Self::PaSuScModeCntl => 0x4,
                _ => 0,
            }),
            _ => None,
        }
    }
}

/// Fields that must be zero: each changes what the program does or how it
/// is launched, and none is modelled.
const UNSUPPORTED: [(NggRegister, u32, &str); 12] = [
    (NggRegister::SpiShaderPgmRsrc1Gs, 1 << 20, "PRIV"),
    // Refuses programs that spill to scratch.
    (NggRegister::SpiShaderPgmRsrc2Gs, 1, "SCRATCH_EN"),
    (NggRegister::SpiShaderPgmRsrc2Gs, 1 << 6, "TRAP_PRESENT"),
    (NggRegister::SpiShaderPgmRsrc2Gs, 0x1FF << 7, "EXCP_EN"),
    // Tessellation off-chip LDS (radv sets it only after a TES).
    (NggRegister::SpiShaderPgmRsrc2Gs, 1 << 18, "OC_LDS_EN"),
    (
        NggRegister::SpiShaderPgmRsrc2Gs,
        0xF << 28,
        "SHARED_VGPR_CNT",
    ),
    // Tessellation stages: NGG here is the vertex pipeline without them.
    (NggRegister::VgtShaderStagesEn, 3, "LS_EN"),
    (NggRegister::VgtShaderStagesEn, 1 << 2, "HS_EN"),
    // The hardware VS stage; radv leaves it 0 (VS_STAGE_REAL) under NGG.
    (NggRegister::VgtShaderStagesEn, 3 << 6, "VS_EN"),
    (NggRegister::VgtShaderStagesEn, 1 << 8, "DYNAMIC_HS"),
    (NggRegister::VgtShaderStagesEn, 1 << 9, "DISPATCH_DRAW_EN"),
    // Adds a wave-id SGPR for ordered streamout.
    (NggRegister::VgtShaderStagesEn, 1 << 24, "NGG_WAVE_ID_EN"),
];

/// One register's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Slot {
    /// Never written nor cleared.
    #[default]
    Missing,
    Written(u32),
    /// Loaded by `CLEAR_STATE` and not written since.
    Cleared,
}

/// The register values that have been written or cleared, by
/// [`NggRegister`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NggRegisters([Slot; NggRegister::ALL.len()]);

impl NggRegisters {
    /// The register's value: written, or its clear-state value after
    /// `CLEAR_STATE`. `None` if neither.
    pub fn get(&self, register: NggRegister) -> Option<u32> {
        match self.0[register as usize] {
            Slot::Missing => None,
            Slot::Written(value) => Some(value),
            Slot::Cleared => register.clear_state(),
        }
    }

    /// Whether the register's value comes from `CLEAR_STATE`.
    pub fn is_cleared(&self, register: NggRegister) -> bool {
        self.0[register as usize] == Slot::Cleared
    }

    pub fn set(&mut self, register: NggRegister, value: u32) {
        self.0[register as usize] = Slot::Written(value);
    }

    /// Records `values` written from `offset` in `space`. O(1): each of the
    /// twenty registers is checked once against the written range, whatever
    /// its length.
    pub fn write(&mut self, space: RegSpace, offset: u32, values: &[u32]) {
        for register in NggRegister::ALL {
            let (s, o) = register.location();
            if s == space
                && let Some(&value) = o.checked_sub(offset).and_then(|i| values.get(i as usize))
            {
                self.set(register, value);
            }
        }
    }

    /// Applies one decoded command of a **graphics-queue** submission:
    /// register writes, and `CLEAR_STATE`, which puts every context register
    /// in its cleared state ([`NggRegister::clear_state`]). SH and uconfig
    /// registers keep their values. Other
    /// commands change nothing. O(1). Compute-queue commands must not be
    /// folded: their SH writes belong to another pipe.
    ///
    /// # Panics
    ///
    /// If a `SetRegisters` range is outside `data`: `data` must be the
    /// [`crate::decode::Decoded::data`] the command came from.
    pub fn apply(&mut self, op: &Op, data: &[u32]) {
        match op {
            Op::SetRegisters {
                space,
                offset,
                values,
            } => self.write(*space, *offset, &data[values.clone()]),
            Op::ClearState => {
                for register in NggRegister::ALL {
                    if register.clear_state().is_some() {
                        self.0[register as usize] = Slot::Cleared;
                    }
                }
            }
            _ => {}
        }
    }
}

/// A guest wave's lane count, from `VGT_SHADER_STAGES_EN.GS_W32_EN`: #89's
/// type, re-exported so NGG callers need one import.
pub use crate::waves::WaveSize;

/// `PRIMGEN_PASSTHRU_EN` and `PRIMGEN_PASSTHRU_NO_MSG`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Passthrough {
    Off,
    /// Passthrough; the program still sends GS_ALLOC_REQ.
    On,
    /// Passthrough without the GS_ALLOC_REQ message.
    NoMessage,
}

/// `VGT_PRIMITIVE_TYPE.PRIM_TYPE` (gfx103.json `VGT_DI_PRIM_TYPE`). Every
/// named type except `DI_PT_NONE`, `DI_PT_PATCH` (tessellation) and
/// `DI_PT_TRI_WITH_WFLAGS` (edge flags); whether the former supports one is
/// its decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputPrimitive {
    PointList,
    LineList,
    LineStrip,
    TriList,
    TriFan,
    TriStrip,
    Rectangle2d,
    LineListAdjacency,
    LineStripAdjacency,
    TriListAdjacency,
    TriStripAdjacency,
    RectList,
    LineLoop,
    QuadList,
    QuadStrip,
    Polygon,
}

impl InputPrimitive {
    const fn from_field(value: u32) -> Option<Self> {
        Some(match value {
            1 => Self::PointList,
            2 => Self::LineList,
            3 => Self::LineStrip,
            4 => Self::TriList,
            5 => Self::TriFan,
            6 => Self::TriStrip,
            7 => Self::Rectangle2d,
            10 => Self::LineListAdjacency,
            11 => Self::LineStripAdjacency,
            12 => Self::TriListAdjacency,
            13 => Self::TriStripAdjacency,
            17 => Self::RectList,
            18 => Self::LineLoop,
            19 => Self::QuadList,
            20 => Self::QuadStrip,
            21 => Self::Polygon,
            _ => return None,
        })
    }
}

/// `VGT_GS_OUT_PRIM_TYPE.OUTPRIM_TYPE` (gfx103.json `VGT_GS_OUTPRIM_TYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OutputPrimitive {
    PointList,
    LineStrip,
    TriStrip,
    RectList,
}

/// `PA_SU_SC_MODE_CNTL.PROVOKING_VTX_LAST`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProvokingVertex {
    First,
    Last,
}

/// `PA_SU_SC_MODE_CNTL.POLYMODE_*_PTYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PolygonType {
    Points,
    Lines,
    Triangles,
}

/// `PA_SU_SC_MODE_CNTL.POLY_MODE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PolygonMode {
    /// `X_DISABLE_POLY_MODE`: polygons are filled.
    Disabled,
    /// `X_DUAL_MODE`: front and back faces drawn as these types.
    Dual {
        front: PolygonType,
        back: PolygonType,
    },
}

/// `SPI_SHADER_FORMAT` of a position or index export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    None = 0,
    OneComponent = 1,
    TwoComponents = 2,
    FourCompressed = 3,
    FourComponents = 4,
}

impl ExportFormat {
    const fn from_field(value: u32) -> Option<Self> {
        Some(match value {
            0 => Self::None,
            1 => Self::OneComponent,
            2 => Self::TwoComponents,
            3 => Self::FourCompressed,
            4 => Self::FourComponents,
            _ => return None,
        })
    }
}

/// The two `PA_CL_VTE_CNTL` shapes Mesa programs for NGG
/// (`gfx10_shader_ngg`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PositionSpace {
    /// `VTX_W0_FMT` and all six `VPORT_*_ENA`: the program exports clip
    /// coordinates; the viewport transform applies.
    Clip,
    /// `VTX_XY_FMT` and `VTX_Z_FMT` only: the program exports window
    /// coordinates.
    Window,
}

/// `PA_CL_VTE_CNTL` flags. `PERFCOUNTER_REF` only selects a performance
/// counter and is not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexTransform {
    /// `VPORT_X/Y/Z_SCALE_ENA`.
    pub scale: [bool; 3],
    /// `VPORT_X/Y/Z_OFFSET_ENA`.
    pub offset: [bool; 3],
    pub xy_fmt: bool,
    pub z_fmt: bool,
    pub w0_fmt: bool,
}

impl VertexTransform {
    /// The shape, if it is one Mesa programs.
    pub const fn position_space(self) -> Option<PositionSpace> {
        let viewport = [
            self.scale[0],
            self.scale[1],
            self.scale[2],
            self.offset[0],
            self.offset[1],
            self.offset[2],
        ];
        match (viewport, self.xy_fmt, self.z_fmt, self.w0_fmt) {
            ([true, true, true, true, true, true], false, false, true) => Some(PositionSpace::Clip),
            ([false, false, false, false, false, false], true, true, false) => {
                Some(PositionSpace::Window)
            }
            _ => None,
        }
    }
}

/// `PA_CL_VS_OUT_CNTL`: which vertex outputs the program writes and the
/// rasterizer uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VsOutControl {
    /// `CLIP_DIST_ENA_0..7`, bit per distance.
    pub clip_distances: u8,
    /// `CULL_DIST_ENA_0..7`.
    pub cull_distances: u8,
    pub point_size: bool,
    pub edge_flag: bool,
    pub render_target_index: bool,
    pub viewport_index: bool,
    pub kill_flag: bool,
    /// `VS_OUT_MISC_VEC_ENA`: the misc vector in pos1.
    pub misc_vector: bool,
    /// `VS_OUT_CCDIST0/1_VEC_ENA`.
    pub clip_cull_vectors: [bool; 2],
    pub misc_side_bus: bool,
    pub gs_cut_flag: bool,
    pub line_width: bool,
    pub vrs_rate: bool,
    pub bypass_vertex_rate_combiner: bool,
    pub bypass_primitive_rate_combiner: bool,
}

/// `SPI_VS_OUT_CONFIG`, `SPI_SHADER_POS_FORMAT` and `SPI_SHADER_IDX_FORMAT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExportConfig {
    /// `VS_EXPORT_COUNT`: parameter exports minus one.
    pub param_count_minus_one: u8,
    pub half_pack: bool,
    /// `NO_PC_EXPORT`: no parameter exports.
    pub no_param_export: bool,
    /// `PRIM_EXPORT_COUNT`: per-primitive parameters.
    pub primitive_params: u8,
    /// `POS0..4_EXPORT_FORMAT`.
    pub positions: [ExportFormat; 5],
    /// `IDX0_EXPORT_FORMAT`: the `exp prim` format.
    pub index: ExportFormat,
}

/// The float controls of `SPI_SHADER_PGM_RSRC1_GS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FloatControls {
    /// `FLOAT_MODE` [19:12].
    pub mode: u8,
    /// `DX10_CLAMP` [21].
    pub dx10_clamp: bool,
    /// `IEEE_MODE` [23].
    pub ieee: bool,
    /// `FP16_OVFL` [31].
    pub fp16_overflow: bool,
}

/// Subgroup limits, for the host's subgroup former. Every count is 1 to 256
/// (Mesa's NGG maximum workgroup size, `ac_ngg_compute_subgroup_info`)
/// unless noted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SubgroupLimits {
    /// `VGT_GS_ONCHIP_CNTL.ES_VERTS_PER_SUBGRP`: input vertices.
    pub vertices: u16,
    /// `VGT_GS_ONCHIP_CNTL.GS_PRIMS_PER_SUBGRP`: input primitives.
    pub primitives: u16,
    /// `VGT_GS_ONCHIP_CNTL.GS_INST_PRIMS_IN_SUBGRP`: primitives times GS
    /// instances; at least `primitives`.
    pub instanced_primitives: u16,
    /// `GE_MAX_OUTPUT_PER_SUBGROUP.MAX_VERTS_PER_SUBGROUP`.
    pub output_vertices: u16,
    /// `GE_NGG_SUBGRP_CNTL.PRIM_AMP_FACTOR`: output per input primitive.
    pub amplification: u16,
    /// `GE_NGG_SUBGRP_CNTL.THDS_PER_SUBGRP`, 0 to 256. Mesa leaves it 0;
    /// kept as written, 0 included.
    pub threads: u16,
    /// `GE_CNTL.PRIM_GRP_SIZE`.
    pub group_primitives: u16,
    /// `GE_CNTL.VERT_GRP_SIZE`.
    pub group_vertices: u16,
    /// `GE_CNTL.BREAK_WAVE_AT_EOI`: a subgroup ends at an instance's end.
    pub break_at_instance_end: bool,
}

/// What the generated module depends on (contract §9.12): the shader cache
/// keys on this part only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NggModule {
    /// `VGT_SHADER_STAGES_EN.GS_W32_EN`.
    pub wave: WaveSize,
    /// `VGT_SHADER_STAGES_EN.GS_FAST_LAUNCH` = 1, the only nonzero mode on
    /// GFX10.3 (radv's mesh programming; mode 2 is GFX11). Fast launch
    /// requires `GS_EN`.
    pub fast_launch: bool,
    pub passthrough: Passthrough,
    /// `RSRC2_GS.LDS_SIZE` × 512: the encoded size (Mesa's GFX7+ encode
    /// granularity, `ac_shader_encode_lds_size`), at most 64 KiB. GFX10.3
    /// rounds the allocation up to 1 KiB; the host's workgroup memory uses
    /// the encoded size, which the guest program cannot exceed.
    pub lds_bytes: u32,
    /// `RSRC2_GS.USER_SGPR | USER_SGPR_MSB << 5`, at most 32 (there are 32
    /// `SPI_SHADER_USER_DATA_GS_*` registers). The total SGPR count is not
    /// a register field on GFX10+: Mesa writes `RSRC1.SGPRS` only before
    /// GFX10, so that field is not read.
    pub user_sgprs: u8,
    /// `RSRC2_GS.ES_VGPR_COMP_CNT`, 0 to 3.
    pub es_vgpr_components: u8,
    /// `RSRC1_GS.GS_VGPR_COMP_CNT`, 0 to 3.
    pub gs_vgpr_components: u8,
    pub float: FloatControls,
    pub output: OutputPrimitive,
    pub provoking: ProvokingVertex,
    /// `VGT_PRIMITIVEID_EN.PRIMITIVEID_EN`: the program reads a primitive id.
    pub primitive_id: bool,
    /// `VGT_PRIMITIVEID_EN.NGG_DISABLE_PROVOK_REUSE`. Contract §9.12 keys on
    /// it; §7 lists it as former state (see `docs/GPU_COMMANDS.md`).
    pub provoking_reuse_disabled: bool,
    /// `PA_CL_NGG_CNTL.INDEX_BUF_EDGE_FLAG_ENA`: edge flags arrive with the
    /// vertex inputs.
    pub index_buffer_edge_flags: bool,
    pub outputs: VsOutControl,
    pub exports: ExportConfig,
    pub transform: VertexTransform,
    pub polygon_mode: PolygonMode,
    /// `PA_SC_MODE_CNTL_0.LINE_STIPPLE_ENABLE`.
    pub line_stipple: bool,
}

/// One draw's NGG stage: the module part, and what the subgroup former and
/// draw need besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NggStage {
    pub module: NggModule,
    /// `SPI_SHADER_PGM_LO/HI_ES`: the program's guest address (bits 47:8).
    pub program: u64,
    /// Allocated VGPRs: `(RSRC1_GS.VGPRS + 1)` × 8 in wave32, × 4 in wave64
    /// (`radv_postprocess_binary_config`), at most 256.
    pub vgprs: u16,
    pub limits: SubgroupLimits,
    pub input: InputPrimitive,
    /// `VGT_PRIMITIVEID_EN.DISABLE_RESET_ON_EOI`.
    pub primitive_id_no_reset: bool,
    /// `PA_CL_NGG_CNTL.VERTEX_REUSE_OFF`.
    pub vertex_reuse_off: bool,
    /// `PA_CL_NGG_CNTL.VERTEX_REUSE_DEPTH`.
    pub vertex_reuse_depth: u8,
    /// The registers whose values came from `CLEAR_STATE`, for diagnostics.
    pub cleared: ClearedRegisters,
}

/// A set of [`NggRegister`]s, one bit each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ClearedRegisters(u32);

impl ClearedRegisters {
    pub const fn contains(self, register: NggRegister) -> bool {
        self.0 >> register as u32 & 1 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn insert(&mut self, register: NggRegister) {
        self.0 |= 1 << register as u32;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NggError {
    /// Never written nor cleared by `CLEAR_STATE`.
    Missing(NggRegister),
    /// A reserved, invalid or unmodelled value; `value` is the field's
    /// value (the set bits for `reserved`).
    Unsupported {
        register: NggRegister,
        field: &'static str,
        value: u32,
    },
}

/// Bits `lo..=hi` of `value`.
const fn bits(value: u32, lo: u32, hi: u32) -> u32 {
    value >> lo & (u32::MAX >> (31 - (hi - lo)))
}

const fn flag(value: u32, bit: u32) -> bool {
    value >> bit & 1 != 0
}

impl NggStage {
    /// Decodes and validates the stage. O(1).
    pub fn decode(registers: &NggRegisters) -> Result<Self, NggError> {
        use NggRegister as R;
        let mut values = [0; NggRegister::ALL.len()];
        let mut cleared = ClearedRegisters::default();
        for register in NggRegister::ALL {
            let value = registers.get(register).ok_or(NggError::Missing(register))?;
            if registers.is_cleared(register) {
                cleared.insert(register);
            }
            if value & register.reserved() != 0 {
                return Err(NggError::Unsupported {
                    register,
                    field: "reserved",
                    value: value & register.reserved(),
                });
            }
            values[register as usize] = value;
        }
        let get = |register: R| values[register as usize];
        for (register, mask, field) in UNSUPPORTED {
            let value = get(register) & mask;
            if value != 0 {
                return Err(NggError::Unsupported {
                    register,
                    field,
                    value: value >> mask.trailing_zeros(),
                });
            }
        }
        let unsupported = |register: R, field: &'static str, value: u32| NggError::Unsupported {
            register,
            field,
            value,
        };
        // A field in `range`, or an error naming it.
        let within = |register: R, field, lo, hi, range: std::ops::RangeInclusive<u32>| {
            let value = bits(get(register), lo, hi);
            if range.contains(&value) {
                Ok(value as u16)
            } else {
                Err(unsupported(register, field, value))
            }
        };

        let stages = get(R::VgtShaderStagesEn);
        if !flag(stages, 13) {
            return Err(unsupported(R::VgtShaderStagesEn, "PRIMGEN_EN", 0));
        }
        let fast_launch = match bits(stages, 19, 20) {
            0 => false,
            1 => true,
            other => return Err(unsupported(R::VgtShaderStagesEn, "GS_FAST_LAUNCH", other)),
        };
        let es = bits(stages, 3, 4);
        let gs = flag(stages, 5);
        let passthrough = match bits(stages, 25, 26) {
            0 => Passthrough::Off,
            1 => Passthrough::On,
            3 => Passthrough::NoMessage,
            _ => {
                return Err(unsupported(
                    R::VgtShaderStagesEn,
                    "PRIMGEN_PASSTHRU_NO_MSG",
                    1,
                ));
            }
        };
        // radv: the NGG vertex pipeline sets ES_EN = ES_STAGE_REAL (2); its
        // fast-launch (mesh) programming sets GS_EN and leaves ES off.
        // ES_STAGE_DS (1) is tessellation; 3 is reserved.
        if es != if fast_launch { 0 } else { 2 } {
            return Err(unsupported(R::VgtShaderStagesEn, "ES_EN", es));
        }
        // GS_EN without fast launch is an API geometry shader merged in. Its
        // registers (VGT_GS_INSTANCE_CNT, VGT_GS_MAX_VERT_OUT,
        // VGT_ESGS_RING_ITEMSIZE) are not decoded, and the contract does not
        // cover it. Fast launch requires GS_EN.
        if gs != fast_launch {
            return Err(unsupported(R::VgtShaderStagesEn, "GS_EN", u32::from(gs)));
        }
        // radv never enables passthrough with fast launch.
        if passthrough != Passthrough::Off && fast_launch {
            return Err(unsupported(R::VgtShaderStagesEn, "PRIMGEN_PASSTHRU_EN", 1));
        }
        let wave = if flag(stages, 22) {
            WaveSize::Wave32
        } else {
            WaveSize::Wave64
        };

        let rsrc1 = get(R::SpiShaderPgmRsrc1Gs);
        let rsrc2 = get(R::SpiShaderPgmRsrc2Gs);
        let vgpr_blocks = bits(rsrc1, 0, 5);
        let vgprs = match wave {
            WaveSize::Wave32 if vgpr_blocks > 31 => {
                return Err(unsupported(R::SpiShaderPgmRsrc1Gs, "VGPRS", vgpr_blocks));
            }
            WaveSize::Wave32 => (vgpr_blocks + 1) * 8,
            WaveSize::Wave64 => (vgpr_blocks + 1) * 4,
        };
        let user_sgprs = bits(rsrc2, 1, 5) | bits(rsrc2, 27, 27) << 5;
        if user_sgprs > 32 {
            return Err(unsupported(R::SpiShaderPgmRsrc2Gs, "USER_SGPR", user_sgprs));
        }
        let lds_bytes = within(R::SpiShaderPgmRsrc2Gs, "LDS_SIZE", 19, 26, 0..=128)? as u32 * 512;

        // The lower bound of 1 for PRIM_AMP_FACTOR and MAX_VERTS_PER_SUBGROUP
        // holds because the API geometry shader, where a GS may emit no
        // vertices, is rejected above.
        let limit = 1..=256;
        let primitives = within(
            R::VgtGsOnchipCntl,
            "GS_PRIMS_PER_SUBGRP",
            11,
            21,
            limit.clone(),
        )?;
        let limits = SubgroupLimits {
            vertices: within(
                R::VgtGsOnchipCntl,
                "ES_VERTS_PER_SUBGRP",
                0,
                10,
                limit.clone(),
            )?,
            primitives,
            instanced_primitives: within(
                R::VgtGsOnchipCntl,
                "GS_INST_PRIMS_IN_SUBGRP",
                22,
                31,
                u32::from(primitives)..=256,
            )?,
            output_vertices: within(
                R::GeMaxOutputPerSubgroup,
                "MAX_VERTS_PER_SUBGROUP",
                0,
                9,
                limit.clone(),
            )?,
            amplification: within(R::GeNggSubgrpCntl, "PRIM_AMP_FACTOR", 0, 8, limit.clone())?,
            threads: within(R::GeNggSubgrpCntl, "THDS_PER_SUBGRP", 9, 17, 0..=256)?,
            group_primitives: within(R::GeCntl, "PRIM_GRP_SIZE", 0, 8, limit.clone())?,
            group_vertices: within(R::GeCntl, "VERT_GRP_SIZE", 9, 17, limit)?,
            break_at_instance_end: flag(get(R::GeCntl), 18),
        };

        let prim = bits(get(R::VgtPrimitiveType), 0, 5);
        let input = InputPrimitive::from_field(prim).ok_or(unsupported(
            R::VgtPrimitiveType,
            "PRIM_TYPE",
            prim,
        ))?;
        let out = get(R::VgtGsOutPrimType);
        if flag(out, 31) {
            return Err(unsupported(
                R::VgtGsOutPrimType,
                "UNIQUE_TYPE_PER_STREAM",
                1,
            ));
        }
        // Without UNIQUE_TYPE_PER_STREAM, OUTPRIM_TYPE applies to every
        // stream and OUTPRIM_TYPE_1..3 are unused.
        let output = match bits(out, 0, 5) {
            0 => OutputPrimitive::PointList,
            1 => OutputPrimitive::LineStrip,
            2 => OutputPrimitive::TriStrip,
            3 => OutputPrimitive::RectList,
            other => return Err(unsupported(R::VgtGsOutPrimType, "OUTPRIM_TYPE", other)),
        };

        let vte = get(R::PaClVteCntl);
        let transform = VertexTransform {
            scale: [flag(vte, 0), flag(vte, 2), flag(vte, 4)],
            offset: [flag(vte, 1), flag(vte, 3), flag(vte, 5)],
            xy_fmt: flag(vte, 8),
            z_fmt: flag(vte, 9),
            w0_fmt: flag(vte, 10),
        };

        let su = get(R::PaSuScModeCntl);
        let provoking = if flag(su, 19) {
            ProvokingVertex::Last
        } else {
            ProvokingVertex::First
        };
        let polygon_type = |field, lo, hi| match bits(su, lo, hi) {
            0 => Ok(PolygonType::Points),
            1 => Ok(PolygonType::Lines),
            2 => Ok(PolygonType::Triangles),
            other => Err(unsupported(R::PaSuScModeCntl, field, other)),
        };
        let polygon_mode = match bits(su, 3, 4) {
            0 => PolygonMode::Disabled,
            1 => PolygonMode::Dual {
                front: polygon_type("POLYMODE_FRONT_PTYPE", 5, 7)?,
                back: polygon_type("POLYMODE_BACK_PTYPE", 8, 10)?,
            },
            other => return Err(unsupported(R::PaSuScModeCntl, "POLY_MODE", other)),
        };

        let vs = get(R::PaClVsOutCntl);
        let outputs = VsOutControl {
            clip_distances: bits(vs, 0, 7) as u8,
            cull_distances: bits(vs, 8, 15) as u8,
            point_size: flag(vs, 16),
            edge_flag: flag(vs, 17),
            render_target_index: flag(vs, 18),
            viewport_index: flag(vs, 19),
            kill_flag: flag(vs, 20),
            misc_vector: flag(vs, 21),
            clip_cull_vectors: [flag(vs, 22), flag(vs, 23)],
            misc_side_bus: flag(vs, 24),
            gs_cut_flag: flag(vs, 25),
            line_width: flag(vs, 27),
            vrs_rate: flag(vs, 28),
            bypass_vertex_rate_combiner: flag(vs, 29),
            bypass_primitive_rate_combiner: flag(vs, 30),
        };

        let format = |register: R, field, lo| {
            let value = bits(get(register), lo, lo + 3);
            ExportFormat::from_field(value).ok_or(unsupported(register, field, value))
        };
        let config = get(R::SpiVsOutConfig);
        let exports = ExportConfig {
            param_count_minus_one: bits(config, 1, 5) as u8,
            half_pack: flag(config, 6),
            no_param_export: flag(config, 7),
            primitive_params: bits(config, 8, 12) as u8,
            positions: [
                format(R::SpiShaderPosFormat, "POS0_EXPORT_FORMAT", 0)?,
                format(R::SpiShaderPosFormat, "POS1_EXPORT_FORMAT", 4)?,
                format(R::SpiShaderPosFormat, "POS2_EXPORT_FORMAT", 8)?,
                format(R::SpiShaderPosFormat, "POS3_EXPORT_FORMAT", 12)?,
                format(R::SpiShaderPosFormat, "POS4_EXPORT_FORMAT", 16)?,
            ],
            index: format(R::SpiShaderIdxFormat, "IDX0_EXPORT_FORMAT", 0)?,
        };

        let primitive_id = get(R::VgtPrimitiveidEn);
        let ngg = get(R::PaClNggCntl);
        Ok(Self {
            module: NggModule {
                wave,
                fast_launch,
                passthrough,
                lds_bytes,
                user_sgprs: user_sgprs as u8,
                es_vgpr_components: bits(rsrc2, 16, 17) as u8,
                gs_vgpr_components: bits(rsrc1, 29, 30) as u8,
                float: FloatControls {
                    mode: bits(rsrc1, 12, 19) as u8,
                    dx10_clamp: flag(rsrc1, 21),
                    ieee: flag(rsrc1, 23),
                    fp16_overflow: flag(rsrc1, 31),
                },
                output,
                provoking,
                primitive_id: flag(primitive_id, 0),
                provoking_reuse_disabled: flag(primitive_id, 2),
                index_buffer_edge_flags: flag(ngg, 1),
                outputs,
                exports,
                transform,
                polygon_mode,
                line_stipple: flag(get(R::PaScModeCntl0), 2),
            },
            program: u64::from(get(R::SpiShaderPgmHiEs)) << 40
                | u64::from(get(R::SpiShaderPgmLoEs)) << 8,
            vgprs: vgprs as u16,
            limits,
            input,
            primitive_id_no_reset: flag(primitive_id, 1),
            vertex_reuse_off: flag(ngg, 0),
            vertex_reuse_depth: bits(ngg, 2, 9) as u8,
            cleared,
        })
    }
}

#[cfg(test)]
mod tests;
