//! The NGG primitive-shader stage of a draw, decoded from GFX10.3 register
//! values (#88): wave size, LDS, launch inputs, subgroup limits, primitive
//! types and provoking vertex.
//!
//! Offsets and fields follow Mesa's gfx10.3 register database
//! (`src/amd/registers/gfx103.json`). Field meanings follow Mesa's NGG
//! programming in `src/gallium/drivers/radeonsi/gfx/si_state_shaders.cpp`
//! (`gfx10_shader_ngg`), `src/amd/vulkan/radv_cmd_buffer.c`
//! (`radv_emit_vgt_shader_config_gfx6`), `src/amd/vulkan/radv_shader.c` and
//! `src/amd/common/ac_shader_util.{c,h}`. See `docs/GPU_COMMANDS.md`,
//! "NGG stage registers".
//!
//! The command decoder does not track graphics registers, so
//! [`NggRegisters`] folds its `SetRegisters` and `ClearState` commands. A
//! register that was never written, or a context register after
//! `CLEAR_STATE` (whose defaults are driver-chosen), is missing: decoding
//! fails rather than assuming a value. Every value outside the supported
//! subset fails with the register and field named.

use crate::decode::{Op, RegSpace};

pub mod subgroup;

/// The registers an NGG stage is decoded from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NggRegister {
    SpiShaderPgmRsrc1Gs,
    SpiShaderPgmRsrc2Gs,
    VgtShaderStagesEn,
    GeCntl,
    GeNggSubgrpCntl,
    GeMaxOutputPerSubgroup,
    VgtGsOnchipCntl,
    VgtPrimitiveType,
    VgtGsOutPrimType,
    PaClVteCntl,
    PaSuScModeCntl,
}

impl NggRegister {
    pub const ALL: [Self; 11] = [
        Self::SpiShaderPgmRsrc1Gs,
        Self::SpiShaderPgmRsrc2Gs,
        Self::VgtShaderStagesEn,
        Self::GeCntl,
        Self::GeNggSubgrpCntl,
        Self::GeMaxOutputPerSubgroup,
        Self::VgtGsOnchipCntl,
        Self::VgtPrimitiveType,
        Self::VgtGsOutPrimType,
        Self::PaClVteCntl,
        Self::PaSuScModeCntl,
    ];

    /// The register's space and dword offset in it: gfx103.json's byte
    /// address minus the space base (SH 0xB000, context 0x28000, uconfig
    /// 0x30000), divided by 4.
    pub const fn location(self) -> (RegSpace, u32) {
        match self {
            Self::SpiShaderPgmRsrc1Gs => (RegSpace::Sh, 0x08A), // 0xB228
            Self::SpiShaderPgmRsrc2Gs => (RegSpace::Sh, 0x08B), // 0xB22C
            Self::VgtShaderStagesEn => (RegSpace::Context, 0x2D5), // 0x28B54
            Self::GeNggSubgrpCntl => (RegSpace::Context, 0x2D3), // 0x28B4C
            Self::GeMaxOutputPerSubgroup => (RegSpace::Context, 0x1FF), // 0x287FC
            Self::VgtGsOnchipCntl => (RegSpace::Context, 0x291), // 0x28A44
            Self::VgtGsOutPrimType => (RegSpace::Context, 0x29B), // 0x28A6C
            Self::PaSuScModeCntl => (RegSpace::Context, 0x205), // 0x28814
            Self::PaClVteCntl => (RegSpace::Context, 0x206),    // 0x28818
            Self::GeCntl => (RegSpace::Uconfig, 0x25B),         // 0x3096C
            Self::VgtPrimitiveType => (RegSpace::Uconfig, 0x242), // 0x30908
        }
    }

    /// Bits gfx103.json defines no field for. Set bits are rejected: they
    /// mean the value was written for another register layout.
    /// `PA_SU_SC_MODE_CNTL` is rasterizer state of which only the provoking
    /// vertex is read here, so its other bits are not checked.
    const fn reserved(self) -> u32 {
        match self {
            Self::SpiShaderPgmRsrc1Gs => 1 << 22 | 1 << 28,
            Self::VgtShaderStagesEn => 0xF800_0000,
            Self::GeCntl => 0xFFF0_0000,
            Self::GeNggSubgrpCntl => 0xFFFC_0000,
            Self::GeMaxOutputPerSubgroup => 0xFFFF_FC00,
            Self::VgtPrimitiveType => 0xFFFF_FFC0,
            Self::VgtGsOutPrimType => 3 << 6 | 3 << 14 | 7 << 28,
            Self::PaClVteCntl => 3 << 6 | 0xFFFF_F000,
            Self::SpiShaderPgmRsrc2Gs | Self::VgtGsOnchipCntl | Self::PaSuScModeCntl => 0,
        }
    }
}

/// Fields that must be zero: each changes what the program does or how it
/// is launched, and none is modelled.
const UNSUPPORTED: [(NggRegister, u32, &str); 12] = [
    (NggRegister::SpiShaderPgmRsrc1Gs, 1 << 20, "PRIV"),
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

/// The register values that have been written, by [`NggRegister`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NggRegisters([Option<u32>; NggRegister::ALL.len()]);

impl NggRegisters {
    pub fn get(&self, register: NggRegister) -> Option<u32> {
        self.0[register as usize]
    }

    pub fn set(&mut self, register: NggRegister, value: u32) {
        self.0[register as usize] = Some(value);
    }

    /// Records `values` written from `offset` in `space`. O(1): each of the
    /// eleven registers is checked once against the written range, whatever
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

    /// Applies one decoded command: register writes, and `CLEAR_STATE`,
    /// which makes every context register missing. SH and uconfig
    /// registers keep their values. Other commands change nothing. O(1).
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
                    if register.location().0 == RegSpace::Context {
                        self.0[register as usize] = None;
                    }
                }
            }
            _ => {}
        }
    }
}

/// A guest wave's lane count, from `VGT_SHADER_STAGES_EN.GS_W32_EN`.
///
/// Join point: #89 adds the same type as `crate::waves::WaveSize`; once it
/// merges, this one is replaced by a re-export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaveSize {
    Wave32,
    Wave64,
}

impl WaveSize {
    pub const fn lanes(self) -> u32 {
        match self {
            Self::Wave32 => 32,
            Self::Wave64 => 64,
        }
    }
}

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
/// `DI_PT_TRI_WITH_WFLAGS` (edge flags); whether a lowering supports one is
/// the lowering's decision.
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

/// Subgroup limits. Every count is 1 to 256 (Mesa's NGG maximum workgroup
/// size, `ac_ngg_compute_subgroup_info`) unless noted.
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

/// One draw's NGG stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NggStage {
    /// `VGT_SHADER_STAGES_EN.GS_W32_EN`.
    pub wave: WaveSize,
    /// `SPI_SHADER_PGM_RSRC2_GS.LDS_SIZE` × 512 (Mesa's GFX7+ encode
    /// granularity, `ac_shader_encode_lds_size`), at most 64 KiB.
    pub lds_bytes: u32,
    /// Allocated VGPRs: `(RSRC1_GS.VGPRS + 1)` × 8 in wave32, × 4 in wave64
    /// (`radv_postprocess_binary_config`), at most 256.
    pub vgprs: u16,
    /// `RSRC2_GS.USER_SGPR | USER_SGPR_MSB << 5`, at most 32 (there are 32
    /// `SPI_SHADER_USER_DATA_GS_*` registers). The total SGPR count is not
    /// a register field on GFX10+: Mesa writes `RSRC1.SGPRS` only before
    /// GFX10, so that field is not read.
    pub user_sgprs: u8,
    /// `RSRC2_GS.ES_VGPR_COMP_CNT`, 0 to 3.
    pub es_vgpr_components: u8,
    /// `RSRC1_GS.GS_VGPR_COMP_CNT`, 0 to 3.
    pub gs_vgpr_components: u8,
    /// `VGT_SHADER_STAGES_EN.GS_EN`: an API geometry shader is merged in.
    pub geometry_shader: bool,
    /// `VGT_SHADER_STAGES_EN.GS_FAST_LAUNCH` = 1, the only nonzero mode on
    /// GFX10.3 (radv's mesh programming; mode 2 is GFX11).
    pub fast_launch: bool,
    pub passthrough: Passthrough,
    pub limits: SubgroupLimits,
    pub input: InputPrimitive,
    pub output: OutputPrimitive,
    pub provoking: ProvokingVertex,
    pub position: PositionSpace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NggError {
    /// Never written, or a context register after `CLEAR_STATE`.
    Missing(NggRegister),
    /// A value outside the supported subset; `value` is the field's value
    /// (the set bits for `reserved`).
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

impl NggStage {
    /// Decodes and validates the stage. O(1).
    pub fn decode(registers: &NggRegisters) -> Result<Self, NggError> {
        use NggRegister as R;
        let mut values = [0; NggRegister::ALL.len()];
        for register in NggRegister::ALL {
            let value = registers.get(register).ok_or(NggError::Missing(register))?;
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
        let unsupported = |register, field, value| NggError::Unsupported {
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
        if bits(stages, 13, 13) == 0 {
            return Err(unsupported(R::VgtShaderStagesEn, "PRIMGEN_EN", 0));
        }
        let fast_launch = match bits(stages, 19, 20) {
            0 => false,
            1 => true,
            other => return Err(unsupported(R::VgtShaderStagesEn, "GS_FAST_LAUNCH", other)),
        };
        let es = bits(stages, 3, 4);
        let geometry_shader = bits(stages, 5, 5) != 0;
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
        if fast_launch && !geometry_shader {
            return Err(unsupported(R::VgtShaderStagesEn, "GS_EN", 0));
        }
        // radv enables passthrough only without a geometry shader, and
        // never with fast launch.
        if passthrough != Passthrough::Off && (geometry_shader || fast_launch) {
            return Err(unsupported(R::VgtShaderStagesEn, "PRIMGEN_PASSTHRU_EN", 1));
        }
        let wave = if bits(stages, 22, 22) != 0 {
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
            break_at_instance_end: bits(get(R::GeCntl), 18, 18) != 0,
        };

        let prim = bits(get(R::VgtPrimitiveType), 0, 5);
        let input = InputPrimitive::from_field(prim).ok_or(unsupported(
            R::VgtPrimitiveType,
            "PRIM_TYPE",
            prim,
        ))?;
        let out = get(R::VgtGsOutPrimType);
        if bits(out, 31, 31) != 0 {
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

        const CLIP: u32 = 0x3F | 1 << 10;
        const WINDOW: u32 = 1 << 8 | 1 << 9;
        // PERFCOUNTER_REF (bit 11) only selects a performance counter.
        let position = match get(R::PaClVteCntl) & !(1 << 11) {
            CLIP => PositionSpace::Clip,
            WINDOW => PositionSpace::Window,
            other => return Err(unsupported(R::PaClVteCntl, "viewport transform", other)),
        };
        let provoking = if bits(get(R::PaSuScModeCntl), 19, 19) != 0 {
            ProvokingVertex::Last
        } else {
            ProvokingVertex::First
        };

        Ok(Self {
            wave,
            lds_bytes,
            vgprs: vgprs as u16,
            user_sgprs: user_sgprs as u8,
            es_vgpr_components: bits(rsrc2, 16, 17) as u8,
            gs_vgpr_components: bits(rsrc1, 29, 30) as u8,
            geometry_shader,
            fast_launch,
            passthrough,
            limits,
            input,
            output,
            provoking,
            position,
        })
    }
}

#[cfg(test)]
mod tests;
