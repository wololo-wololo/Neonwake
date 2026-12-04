//! Builders for self-authored PM4 fixtures in the subset [`crate::decode`]
//! accepts. Shared by this crate's tests and the Vulkan executor's tests;
//! every packet here is written from the public AMD packet layouts the
//! decoder documents, not captured from a title.

use crate::decode::{RegSpace, reg};
use crate::ordered::reg as launch;
use crate::pm4::op;
use crate::type3_header;

/// `COMPUTE_SHADER_EN` and `FORCE_START_AT_000`.
pub const INITIATOR: u32 = 1 | 1 << 2;
/// `CS_W32_EN`.
pub const WAVE32: u32 = 1 << 15;
/// Bottom-of-pipe end-of-pipe release, event index 5.
pub const BOTTOM_OF_PIPE_EOP: u32 = 0x28 | 5 << 8;

pub fn packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let length = u32::try_from(payload.len() + 1).expect("authored packet length");
    let mut words = vec![type3_header(length, opcode, 0, false, false).expect("authored header")];
    words.extend_from_slice(payload);
    words
}

/// A packet with the header's shader-type bit set (compute).
pub fn compute_packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = packet(opcode, payload);
    words[0] |= 2;
    words
}

/// `SET_SH_REG` of consecutive registers from `offset`.
pub fn sh(offset: u32, values: &[u32]) -> Vec<u32> {
    let mut payload = vec![offset];
    payload.extend_from_slice(values);
    packet(op::SET_SH_REG, &payload)
}

/// `COMPUTE_PGM_RSRC2` with `user` user SGPRs, the workgroup-ID SGPRs
/// `ids` enabled, `tid` thread-ID VGPRs and `lds_blocks` 512-byte blocks.
pub const fn rsrc2(user: u32, ids: [bool; 3], tid: u32, lds_blocks: u32) -> u32 {
    user << 1
        | (ids[0] as u32) << 7
        | (ids[1] as u32) << 8
        | (ids[2] as u32) << 9
        | (tid - 1) << 11
        | lds_blocks << 15
}

/// The registers of one compute program: thread counts, its 256-byte
/// aligned address, RSRC1/2 and RSRC3 with no shared VGPRs.
pub fn compute_program(shader: u64, threads: [u32; 3], rsrc1: u32, rsrc2: u32) -> Vec<u32> {
    assert!(shader.is_multiple_of(256), "program address alignment");
    [
        sh(reg::COMPUTE_NUM_THREAD_X, &threads),
        sh(
            reg::COMPUTE_PGM_LO,
            &[(shader >> 8) as u32, (shader >> 40) as u32],
        ),
        sh(launch::COMPUTE_PGM_RSRC1, &[rsrc1, rsrc2]),
        sh(crate::waves::reg::COMPUTE_PGM_RSRC3, &[0]),
    ]
    .concat()
}

/// `COMPUTE_USER_DATA_*` from register 0.
pub fn user_data(words: &[u32]) -> Vec<u32> {
    sh(launch::COMPUTE_USER_DATA_0, words)
}

pub fn dispatch(groups: [u32; 3], wave32: bool) -> Vec<u32> {
    let initiator = INITIATOR | if wave32 { WAVE32 } else { 0 };
    packet(
        op::DISPATCH_DIRECT,
        &[groups[0], groups[1], groups[2], initiator],
    )
}

/// A compute-queue indirect dispatch reading three group counts at `args`.
pub fn dispatch_indirect(args: u64, wave32: bool) -> Vec<u32> {
    let initiator = INITIATOR | if wave32 { WAVE32 } else { 0 };
    compute_packet(
        op::DISPATCH_INDIRECT,
        &[args as u32, (args >> 32) as u32, initiator],
    )
}

/// `WRITE_DATA` of `words` to memory at `address`, incrementing.
pub fn write_data(address: u64, words: &[u32]) -> Vec<u32> {
    let mut payload = vec![5 << 8, address as u32, (address >> 32) as u32];
    payload.extend_from_slice(words);
    packet(op::WRITE_DATA, &payload)
}

/// `DMA_DATA` copying `bytes` from `src` to `dst`.
pub fn copy(src: u64, dst: u64, bytes: u32) -> Vec<u32> {
    packet(
        op::DMA_DATA,
        &[
            0,
            src as u32,
            (src >> 32) as u32,
            dst as u32,
            (dst >> 32) as u32,
            bytes,
        ],
    )
}

/// `DMA_DATA` filling `bytes` at `dst` with `value`.
pub fn fill(dst: u64, value: u32, bytes: u32) -> Vec<u32> {
    packet(
        op::DMA_DATA,
        &[2 << 29, value, 0, dst as u32, (dst >> 32) as u32, bytes],
    )
}

/// `RELEASE_MEM` writing the 32-bit `value` at `dst` after all prior work,
/// then interrupting.
pub fn release(dst: u64, value: u32) -> Vec<u32> {
    packet(
        op::RELEASE_MEM,
        &[
            BOTTOM_OF_PIPE_EOP,
            1 << 29 | 2 << 24,
            dst as u32,
            (dst >> 32) as u32,
            value,
            0,
            0,
        ],
    )
}

/// `WAIT_REG_MEM` until the dword at `address` equals `reference`.
pub fn wait_equal(address: u64, reference: u32) -> Vec<u32> {
    packet(
        op::WAIT_REG_MEM,
        &[
            1 << 4 | 3,
            address as u32,
            (address >> 32) as u32,
            reference,
            !0,
            10,
        ],
    )
}

/// A draw's register state in the shape [`crate::graphics`] models.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawSetup {
    /// The NGG passthrough vertex program, 256-byte aligned.
    pub vertex: u64,
    /// The pixel program, 256-byte aligned.
    pub pixel: u64,
    /// The linear `COLOR_8_8_8_8` UNORM target, 256-byte aligned.
    pub target: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
    /// Both stages run in wave32, else wave64.
    pub wave32: bool,
    /// `NUM_INTERP`; the vertex program exports this many params (at
    /// least one).
    pub interpolants: u32,
    /// `SPI_PS_INPUT_ENA` and `SPI_PS_INPUT_ADDR`.
    pub inputs: u32,
    pub vertex_user_data: Vec<u32>,
    pub pixel_user_data: Vec<u32>,
    /// `ES_VGPR_COMP_CNT` 3: the instance index in v8.
    pub instance_index: bool,
    /// `PA_SU_SC_MODE_CNTL`: cull and face bits.
    pub cull: u32,
    /// A full NGG program (`PRIMGEN_PASSTHRU_EN` 0, #88), with every NGG
    /// stage register ([`crate::ngg::NggRegister`]) written; `None`: the
    /// passthrough program.
    pub ngg: Option<NggSetup>,
}

/// The NGG stage of a [`DrawSetup`] with a full primitive shader: triangle
/// lists, `GS_VGPR_COMP_CNT` 1 (v1 holds the third corner), no primitive
/// ids, vertex reuse on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NggSetup {
    /// `LDS_SIZE`, in 512-byte blocks (at most 128).
    pub lds_blocks: u32,
    /// Every vertex and primitive limit of a subgroup (`ES_VERTS_PER_SUBGRP`,
    /// `GS_PRIMS_PER_SUBGRP`, the group sizes and `MAX_VERTS_PER_SUBGROUP`),
    /// 1 to 256.
    pub subgroup: u32,
}

impl DrawSetup {
    /// Every register [`DrawSetup`] writes, as (space, offset, value), in
    /// the order [`draw_state`] writes them. The viewport maps clip space
    /// onto the whole target with y down; every scissor is the target.
    pub fn registers(&self) -> Vec<(RegSpace, u32, u32)> {
        use crate::graphics::reg as g;
        let wave = |bit: u32| if self.wave32 { 1u32 << bit } else { 0 };
        let user = |n: usize| (n as u32 & 0x1F) << 1 | (n as u32 >> 5) << 27;
        let extent = self.width | self.height << 16;
        let half = |v: u32| (v as f32 / 2.0).to_bits();
        let mut r = vec![
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_LO_ES,
                (self.vertex >> 8) as u32,
            ),
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_HI_ES,
                (self.vertex >> 40) as u32,
            ),
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_RSRC1_GS,
                0xC0 << 12 | u32::from(self.ngg.is_some()) << 29,
            ),
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_RSRC2_GS,
                user(self.vertex_user_data.len())
                    | (u32::from(self.instance_index) * 3) << 16
                    | self.ngg.map_or(0, |n| n.lds_blocks << 19),
            ),
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_LO_PS,
                (self.pixel >> 8) as u32,
            ),
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_HI_PS,
                (self.pixel >> 40) as u32,
            ),
            (RegSpace::Sh, g::SPI_SHADER_PGM_RSRC1_PS, 0xC0 << 12),
            (
                RegSpace::Sh,
                g::SPI_SHADER_PGM_RSRC2_PS,
                user(self.pixel_user_data.len()),
            ),
        ];
        for (i, &w) in self.vertex_user_data.iter().enumerate() {
            r.push((RegSpace::Sh, g::SPI_SHADER_USER_DATA_GS_0 + i as u32, w));
        }
        for (i, &w) in self.pixel_user_data.iter().enumerate() {
            r.push((RegSpace::Sh, g::SPI_SHADER_USER_DATA_PS_0 + i as u32, w));
        }
        let context = [
            (
                g::VGT_SHADER_STAGES_EN,
                2 << 3 | 1 << 13 | u32::from(self.ngg.is_none()) << 25 | wave(22),
            ),
            (g::SPI_VS_OUT_CONFIG, (self.interpolants.max(1) - 1) << 1),
            (g::SPI_PS_INPUT_ENA, self.inputs),
            (g::SPI_PS_INPUT_ADDR, self.inputs),
            (g::SPI_PS_IN_CONTROL, self.interpolants | wave(15)),
            (g::SPI_BARYC_CNTL, 0),
            (g::SPI_SHADER_IDX_FORMAT, 1),
            (g::SPI_SHADER_POS_FORMAT, 4),
            (g::SPI_SHADER_Z_FORMAT, 0),
            (g::SPI_SHADER_COL_FORMAT, 9),
            (g::CB_TARGET_MASK, 0xF),
            (g::CB_SHADER_MASK, 0xF),
            (g::CB_COLOR_CONTROL, 1 << 4 | 0xCC << 16),
            (g::CB_BLEND0_CONTROL, 0),
            (g::CB_COLOR0_BASE, (self.target >> 8) as u32),
            (g::CB_COLOR0_BASE_EXT, (self.target >> 40) as u32),
            (g::CB_COLOR0_VIEW, 0),
            // FORMAT 8_8_8_8, COMP_SWAP and SIMPLE_FLOAT.
            (
                g::CB_COLOR0_INFO,
                10 << 2 | u32::from(self.bgra) << 11 | 1 << 17,
            ),
            (g::CB_COLOR0_ATTRIB, 0),
            (
                g::CB_COLOR0_ATTRIB2,
                (self.height - 1) | (self.width - 1) << 14,
            ),
            (g::CB_COLOR0_ATTRIB3, 1 << 24 | 1 << 27),
            (g::DB_DEPTH_CONTROL, 0),
            (g::DB_SHADER_CONTROL, 1 << 11),
            (g::DB_ALPHA_TO_MASK, 0),
            (g::PA_SC_AA_CONFIG, 0),
            (g::PA_SC_AA_MASK_X0Y0_X1Y0, u32::MAX),
            (g::PA_SC_AA_MASK_X0Y1_X1Y1, u32::MAX),
            (g::PA_SC_CONSERVATIVE_RASTERIZATION_CNTL, 0),
            (g::PA_CL_VRS_CNTL, 0),
            (g::PA_CL_VTE_CNTL, 0x43F),
            (g::PA_CL_VS_OUT_CNTL, 0),
            (g::PA_SU_VTX_CNTL, 0x2D),
            (g::PA_SC_WINDOW_OFFSET, 0),
            (g::PA_SC_CLIPRECT_RULE, 0xFFFF),
            (g::PA_SC_EDGERULE, 0xAAAA_AAAA),
            (g::PA_SC_MODE_CNTL_0, 1 << 1),
            (g::PA_CL_CLIP_CNTL, 1 << 19 | 1 << 21 | 1 << 24),
            (g::PA_SU_SC_MODE_CNTL, self.cull),
            (g::PA_CL_VPORT_XSCALE, half(self.width)),
            (g::PA_CL_VPORT_XSCALE + 1, half(self.width)),
            (
                g::PA_CL_VPORT_XSCALE + 2,
                (-(self.height as f32) / 2.0).to_bits(),
            ),
            (g::PA_CL_VPORT_XSCALE + 3, half(self.height)),
            (g::PA_SC_SCREEN_SCISSOR_TL, 0),
            (g::PA_SC_SCREEN_SCISSOR_BR, extent),
            (g::PA_SC_WINDOW_SCISSOR_TL, 1 << 31),
            (g::PA_SC_WINDOW_SCISSOR_BR, extent),
            (g::PA_SC_GENERIC_SCISSOR_TL, 1 << 31),
            (g::PA_SC_GENERIC_SCISSOR_BR, extent),
            (g::PA_SC_VPORT_SCISSOR_0_TL, 0),
            (g::PA_SC_VPORT_SCISSOR_0_BR, extent),
        ];
        r.extend(context.map(|(o, v)| (RegSpace::Context, o, v)));
        for k in 0..self.interpolants {
            r.push((RegSpace::Context, g::SPI_PS_INPUT_CNTL_0 + k, k));
        }
        let uconfig = [
            (g::VGT_PRIMITIVE_TYPE, 4),
            (g::GE_MIN_VTX_INDX, 0),
            (g::GE_MAX_VTX_INDX, u32::MAX),
            (g::GE_INDX_OFFSET, 0),
            (g::GE_MULTI_PRIM_IB_RESET_EN, 0),
        ];
        r.extend(uconfig.map(|(o, v)| (RegSpace::Uconfig, o, v)));
        if let Some(n) = self.ngg {
            use crate::ngg::NggRegister as N;
            let s = n.subgroup;
            for (register, value) in [
                // PRIM_GRP_SIZE and VERT_GRP_SIZE.
                (N::GeCntl, s | s << 9),
                // PRIM_AMP_FACTOR 1: an NGG vertex shader.
                (N::GeNggSubgrpCntl, 1),
                (N::GeMaxOutputPerSubgroup, s),
                // ES_VERTS_PER_SUBGRP, GS_PRIMS_PER_SUBGRP and
                // GS_INST_PRIMS_IN_SUBGRP.
                (N::VgtGsOnchipCntl, s | s << 11 | s << 22),
                // OUTPRIM_TYPE TRISTRIP: triangles.
                (N::VgtGsOutPrimType, 2),
                (N::VgtPrimitiveidEn, 0),
                (N::PaClNggCntl, 0),
            ] {
                let (space, offset) = register.location();
                r.push((space, offset, value));
            }
        }
        r
    }
}

/// One `SET_*_REG` packet per register of `registers`.
pub fn set_registers(registers: &[(RegSpace, u32, u32)]) -> Vec<u32> {
    registers
        .iter()
        .flat_map(|&(space, offset, value)| {
            let opcode = match space {
                RegSpace::Config => op::SET_CONFIG_REG,
                RegSpace::Sh => op::SET_SH_REG,
                RegSpace::Context => op::SET_CONTEXT_REG,
                RegSpace::Uconfig => op::SET_UCONFIG_REG,
            };
            packet(opcode, &[offset, value])
        })
        .collect()
}

/// The register state of `setup` ([`DrawSetup::registers`]).
pub fn draw_state(setup: &DrawSetup) -> Vec<u32> {
    set_registers(&setup.registers())
}

pub fn num_instances(instances: u32) -> Vec<u32> {
    packet(op::NUM_INSTANCES, &[instances])
}

/// `DRAW_INDEX_AUTO` of `vertices` vertices, auto-index source.
pub fn draw_auto(vertices: u32) -> Vec<u32> {
    packet(op::DRAW_INDEX_AUTO, &[vertices, 2])
}

/// `INDEX_TYPE`: 0 16-bit, 1 32-bit, 2 8-bit.
pub fn index_type(index: u32) -> Vec<u32> {
    packet(op::INDEX_TYPE, &[index])
}

/// `DRAW_INDEX_2` of `count` indices at `indices`, DMA source.
pub fn draw_indexed(indices: u64, count: u32) -> Vec<u32> {
    packet(
        op::DRAW_INDEX_2,
        &[count, indices as u32, (indices >> 32) as u32, count, 0],
    )
}
