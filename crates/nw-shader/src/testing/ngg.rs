// SPDX-License-Identifier: GPL-2.0-only

//! Authored NGG primitive-shader fixtures for the mesh lowering (#88), run
//! in the interpreter one subgroup at a time, with a reference of the
//! contract's mesh outputs (`docs/NGG_CONTRACT.md` §3-§4, §9.4-§9.10).
//! No title code: every program is written here from the contract.
//!
//! [`run`] runs a [`Fixture`]'s waves as a [`WaveGroup`] with the launch
//! values of [`Subgroup`], then [`finish`] applies the contract to their
//! exports and GS_ALLOC_REQ messages. [`Fixture::expected`] works the same
//! outputs out from the formation alone, without the compiler or the
//! interpreter.

use super::asm::*;
use super::compile_code;
use crate::interp::{ExportRecord, GroupMemory, Machine, WaveGroup};
use crate::mesh::{GS_ALLOC_REQ, LaunchLayout, MeshPrimitive};
use crate::ssa::{Function, SystemValue};
use crate::translate::TranslateOptions;
use nw_gpu::ngg::{
    ExportConfig, ExportFormat, FloatControls, NggModule, OutputPrimitive, Passthrough,
    PolygonMode, ProvokingVertex, VertexTransform, VsOutControl, WaveSize,
};

pub const WAVE: u32 = 64;
pub const CODE_ADDRESS: u64 = 0x10_0000_0000;
/// LDS the fixture stage allocates: word 0, then one word per thread.
pub const LDS_BYTES: u32 = 2048;
const ONE: u32 = 0x3F80_0000;

/// A wave64 NGG stage with ten user SGPRs, clip-space pos0, one parameter
/// and a one-component `exp prim`, outputting `output`.
pub fn module(
    output: OutputPrimitive,
    provoking: ProvokingVertex,
    passthrough: Passthrough,
) -> NggModule {
    NggModule {
        wave: WaveSize::Wave64,
        fast_launch: false,
        passthrough,
        lds_bytes: LDS_BYTES,
        user_sgprs: 10,
        es_vgpr_components: 0,
        gs_vgpr_components: 1,
        float: FloatControls {
            mode: 0xC0,
            dx10_clamp: true,
            ieee: false,
            fp16_overflow: false,
        },
        output,
        provoking,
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
            param_count_minus_one: 0,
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
    }
}

/// One subgroup as the former forms it: its vertices' ids and its
/// primitives' vertex slots (unused corners 0), with the launch values of
/// contract §1-§2 and §9.2 (non-passthrough v0 = vtx0 | vtx1 << 16, v1 =
/// vtx2; passthrough v0 = the `exp prim` value; v5 = vertex id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subgroup {
    pub vertices: Vec<u32>,
    pub primitives: Vec<[u32; 3]>,
    pub passthrough: bool,
}

impl Subgroup {
    pub fn threads(&self) -> u32 {
        self.vertices.len().max(self.primitives.len()) as u32
    }

    pub fn waves(&self) -> u32 {
        self.threads().div_ceil(WAVE)
    }

    pub fn gs_tg_info(&self) -> u32 {
        (self.vertices.len() as u32) << 12 | (self.primitives.len() as u32) << 22
    }

    pub fn merged_wave_info(&self, wave: u32) -> u32 {
        let count = |n: usize| (n as u32).saturating_sub(wave * WAVE).min(WAVE);
        count(self.vertices.len())
            | count(self.primitives.len()) << 8
            | wave << 24
            | self.waves() << 28
    }

    pub fn vgprs(&self, thread: u32) -> [u32; 9] {
        let mut v = [0; 9];
        if let Some(&[a, b, c]) = self.primitives.get(thread as usize) {
            if self.passthrough {
                v[0] = a | b << 10 | c << 20;
            } else {
                v[0] = a | b << 16;
                v[1] = c;
            }
        }
        if let Some(&id) = self.vertices.get(thread as usize) {
            v[5] = id;
        }
        v
    }

    /// The launch record of this subgroup for a module of `waves` waves.
    pub fn record(&self, waves: u32) -> Vec<u32> {
        LaunchLayout {
            wave_size: WAVE,
            waves,
        }
        .record(
            self.gs_tg_info(),
            self.threads(),
            |w| self.merged_wave_info(w),
            |t| self.vgprs(t),
        )
    }
}

/// Knobs of the authored program, read from user SGPRs s8-s17.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Knobs {
    /// s8: subtracted from the input primitive count in the request.
    pub primitive_delta: u32,
    /// s9: subtracted from the input vertex count in the request.
    pub vertex_delta: u32,
    /// s10: thread `t` exports a null primitive when `t & mask != 0`.
    pub null_mask: u32,
    /// s11: requests wave 0 sends (0, 1 or 2).
    pub requests: u32,
    /// s12: the thread whose pos0.x is `special_bits`.
    pub special_thread: u32,
    /// s13: the thread that exports no parameter.
    pub unexported_thread: u32,
    /// s14: where the requesting wave sends its requests: [`BEFORE_EXPORTS`],
    /// [`AFTER_EXPORTS`] or [`AT_START`].
    pub request_at: u32,
    /// s15: the bits of `special_thread`'s pos0.x.
    pub special_bits: u32,
    /// s16: bit 0: lane 0's EXEC bit is clear at the requests; bit 1: lane
    /// 0 of the requesting wave has EXEC clear at every export (modelled
    /// with [`AFTER_EXPORTS`] only, which culls everything).
    pub lane0_inactive: u32,
    /// s17: the wave that sends the requests.
    pub requesting_wave: u32,
}

impl Default for Knobs {
    /// No request, and every thread exports a number and its parameter.
    fn default() -> Self {
        Knobs {
            primitive_delta: 0,
            vertex_delta: 0,
            null_mask: 0,
            requests: 0,
            special_thread: u32::MAX,
            unexported_thread: u32::MAX,
            request_at: BEFORE_EXPORTS,
            special_bits: NAN,
            lane0_inactive: 0,
            requesting_wave: 0,
        }
    }
}

impl Knobs {
    pub fn user_data(self) -> Vec<u32> {
        vec![
            self.primitive_delta,
            self.vertex_delta,
            self.null_mask,
            self.requests,
            self.special_thread,
            self.unexported_thread,
            self.request_at,
            self.special_bits,
            self.lane0_inactive,
            self.requesting_wave,
        ]
    }
}

/// [`Knobs::request_at`]: after the LDS barrier, before the exports.
pub const BEFORE_EXPORTS: u32 = 0;
/// After the exports.
pub const AFTER_EXPORTS: u32 = 1;
/// At the start of the program, before any barrier, with M0 from s2.
pub const AT_START: u32 = 2;

/// A quiet NaN.
pub const NAN: u32 = 0x7FC0_0000;
/// +infinity and -infinity, which are not culled.
pub const INFINITY: u32 = 0x7F80_0000;
pub const NEG_INFINITY: u32 = 0xFF80_0000;

/// The program: workgroup thread ids from the wave index (s3[27:24]) × 64 +
/// `v_mbcnt`; wave 0 broadcasts `gs_tg_info` through LDS word 0 while each
/// vertex thread stores its vertex id at word `1 + t`; after `s_barrier`
/// every thread reads the counts back, and wave 0 sends GS_ALLOC_REQ with
/// `V - s9 | (P - s8) << 12` ([`requests`]). Vertex threads (the wave's
/// count, s3[7:0], as an EXEC mask built with `s_bfe_u64`, which is exact
/// for 0 and 64) export pos0 = (id, id of vertex `V - 1 - t` read from LDS,
/// t, 1.0), with x = s15 in thread s12, and param0 = (t, id, v5 of the
/// wave's last lane (`v_readlane`, 0 when absent), M0), except thread s13; primitive threads (s3[15:8]) export their
/// connectivity, null when `t & s10 != 0`. With `passthrough`, v0 is
/// exported as is.
pub fn program(passthrough: bool) -> Vec<u32> {
    let mut code = vec![
        sop2(0x27, 20, 3, LITERAL), // s_bfe_u32 s20, s3, (24, 4): wave index
        24 | 4 << 16,
    ];
    code.extend(vop3(0x365, 10, inline_neg(1), inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v10, -1, 0
    code.extend(vop3(0x366, 10, inline_neg(1), vgpr(10), 0)); // v_mbcnt_hi_u32_b32 v10, -1, v10
    code.push(sop2(0x1E, 21, 20, inline_u32(6))); // s_lshl_b32 s21, s20, 6
    code.push(vop2(0x25, 10, 21, 10)); // v_add_nc_u32 v10, s21, v10: thread id
    // s[42:43]: the export EXEC mask, without lane 0 in the requesting wave
    // when s16 bit 1 says so.
    code.extend([
        sopc(0x06, 20, 17),                           // s_cmp_eq_u32 s20, s17
        sop2(0x0A, 44, 16, inline_u32(0)),            // s_cselect_b32 s44, s16, 0
        sop2(0x0E, 44, 44, inline_u32(2)),            // s_and_b32 s44, s44, 2
        sopc(0x07, 44, inline_u32(0)),                // s_cmp_lg_u32 s44, 0
        sop2(0x0B, 42, inline_neg(2), inline_neg(1)), // s_cselect_b64 s[42:43], -2, -1
    ]);
    if !passthrough {
        code.extend(requests(AT_START));
    }
    // Wave 0 writes gs_tg_info to LDS word 0.
    let broadcast = {
        let mut c = vec![
            vop1(OP_V_MOV_B32, 11, 2),             // v_mov_b32 v11, s2
            vop1(OP_V_MOV_B32, 12, inline_u32(0)), // v_mov_b32 v12, 0
        ];
        c.extend(ds(0x0D, 0, 12, 11, 0, 0, 0)); // ds_write_b32 v12, v11
        c
    };
    code.push(sopc(0x06, 20, inline_u32(0))); // s_cmp_eq_u32 s20, 0
    code.push(branch(SOPP_CBRANCH_SCC0, broadcast.len() as i32));
    code.extend(broadcast);
    // EXEC = this wave's vertices; each stores its vertex id at word 1 + t.
    code.extend(wave_mask(0));
    code.push(vop2(0x1A, 13, inline_u32(2), 10)); // v_lshlrev_b32 v13, 2, v10
    code.extend(ds(0x0D, 0, 13, 5, 0, 4, 0)); // ds_write_b32 v13, v5 offset:4
    code.push(sop1(0x04, EXEC_LO, 26)); // s_mov_b64 exec, s[26:27]
    code.push(sopp(0x0A, 0)); // s_barrier
    code.push(vop1(OP_V_MOV_B32, 12, inline_u32(0)));
    code.extend(ds(0x36, 14, 12, 0, 0, 0, 0)); // ds_read_b32 v14, v12
    code.push(vop1(0x02, 28, vgpr(14))); // v_readfirstlane_b32 s28, v14
    code.extend([sop2(0x27, 33, 28, LITERAL), 12 | 9 << 16]); // s_bfe_u32 s33, s28, (12, 9): V
    code.extend([sop2(0x27, 34, 28, LITERAL), 22 | 9 << 16]); // s_bfe_u32 s34, s28, (22, 9): P
    code.push(sop2(0x01, 29, 33, 9)); // s_sub_u32 s29, s33, s9
    code.push(sop2(0x01, 30, 34, 8)); // s_sub_u32 s30, s34, s8
    code.push(sop2(0x1E, 31, 30, inline_u32(12))); // s_lshl_b32 s31, s30, 12
    code.push(sop2(0x10, M0, 29, 31)); // s_or_b32 m0, s29, s31
    if !passthrough {
        code.extend(requests(BEFORE_EXPORTS));
    }
    // Vertex exports.
    code.extend(wave_mask(0));
    code.push(sop2(0x01, 32, 33, inline_u32(1))); // s_sub_u32 s32, s33, 1
    code.push(vop2(0x26, 15, 32, 10)); // v_sub_nc_u32 v15, s32, v10
    code.push(vop2(0x1A, 15, inline_u32(2), 15)); // v_lshlrev_b32 v15, 2, v15
    code.extend(ds(0x36, 16, 15, 0, 0, 4, 0)); // ds_read_b32 v16, v15 offset:4
    code.push(vop1(OP_V_MOV_B32, 20, vgpr(5)));
    code.push(vop1(OP_V_MOV_B32, 21, vgpr(16)));
    code.push(vop1(OP_V_MOV_B32, 22, vgpr(10)));
    code.push(vop1(OP_V_MOV_B32, 23, F_ONE));
    code.push(vopc(0xC2, 12, 10)); // v_cmp_eq_u32 vcc, s12, v10
    code.push(vop1(OP_V_MOV_B32, 36, 15)); // v_mov_b32 v36, s15
    code.push(vop2(0x01, 20, vgpr(20), 36)); // v_cndmask_b32 v20, v20, v36, vcc
    code.push(sop2(0x0F, EXEC_LO, EXEC_LO, 42)); // s_and_b64 exec, exec, s[42:43]
    code.extend(exp(12, 0xF, [20, 21, 22, 23], true, false)); // exp pos0
    code.push(vop1(OP_V_MOV_B32, 24, vgpr(10)));
    code.push(vop1(OP_V_MOV_B32, 25, vgpr(5)));
    code.extend(vop3(0x360, 40, vgpr(5), inline_u32(63), 0)); // v_readlane_b32 s40, v5, 63
    code.push(vop1(OP_V_MOV_B32, 26, 40));
    code.push(vop1(OP_V_MOV_B32, 27, M0));
    code.push(vopc(0xC5, 13, 10)); // v_cmp_ne_u32 vcc, s13, v10
    code.push(sop1(0x24, 36, VCC_LO)); // s_and_saveexec_b64 s[36:37], vcc
    code.extend(exp(32, 0xF, [24, 25, 26, 27], false, false)); // exp param0
    code.push(sop1(0x04, EXEC_LO, 26)); // s_mov_b64 exec, s[26:27]
    // Primitive exports.
    code.extend(wave_mask(8));
    if passthrough {
        code.push(vop1(OP_V_MOV_B32, 30, vgpr(0)));
    } else {
        code.extend([vop2(0x1B, 30, LITERAL, 0), 0xFFFF]); // v_and_b32 v30, 0xffff, v0
        code.push(vop2(0x16, 31, inline_u32(16), 0)); // v_lshrrev_b32 v31, 16, v0
        code.push(vop2(0x1A, 31, inline_u32(10), 31)); // v_lshlrev_b32 v31, 10, v31
        code.push(vop2(0x1C, 30, vgpr(30), 31)); // v_or_b32 v30, v30, v31
        code.push(vop2(0x1A, 32, inline_u32(20), 1)); // v_lshlrev_b32 v32, 20, v1
        code.push(vop2(0x1C, 30, vgpr(30), 32)); // v_or_b32 v30, v30, v32
    }
    code.push(vop2(0x1B, 33, 10, 10)); // v_and_b32 v33, s10, v10
    code.push(vopc(0xC5, inline_u32(0), 33)); // v_cmp_ne_u32 vcc, 0, v33
    code.extend([vop1(OP_V_MOV_B32, 35, LITERAL), 0x8000_0000]);
    code.push(vop2(0x01, 34, inline_u32(0), 35)); // v_cndmask_b32 v34, 0, v35, vcc
    code.push(vop2(0x1C, 30, vgpr(30), 34)); // v_or_b32 v30, v30, v34
    code.push(sop2(0x0F, EXEC_LO, EXEC_LO, 42)); // s_and_b64 exec, exec, s[42:43]
    code.extend(exp(20, 0x1, [30, 0, 0, 0], true, false)); // exp prim
    code.push(sop1(0x04, EXEC_LO, 26));
    if !passthrough {
        code.extend(requests(AFTER_EXPORTS));
    }
    code.push(S_ENDPGM);
    code
}

/// Wave s17 sends GS_ALLOC_REQ s11 times (0, 1 or 2) when s14 is `at`,
/// with lane 0's EXEC bit clear when s16 bit 0 is set. [`AT_START`] works
/// M0 out from s2 itself.
fn requests(at: u32) -> Vec<u32> {
    let mut send = Vec::new();
    if at == AT_START {
        send.extend([
            sop2(0x27, 33, 2, LITERAL), // s_bfe_u32 s33, s2, (12, 9): V
            12 | 9 << 16,
            sop2(0x27, 34, 2, LITERAL), // s_bfe_u32 s34, s2, (22, 9): P
            22 | 9 << 16,
            sop2(0x01, 29, 33, 9),              // s_sub_u32 s29, s33, s9
            sop2(0x01, 30, 34, 8),              // s_sub_u32 s30, s34, s8
            sop2(0x1E, 31, 30, inline_u32(12)), // s_lshl_b32 s31, s30, 12
            sop2(0x10, M0, 29, 31),             // s_or_b32 m0, s29, s31
        ]);
    }
    send.extend([
        sop2(0x0E, 45, 16, inline_u32(1)),   // s_and_b32 s45, s16, 1
        vopc(0xC5, 21, 10),                  // v_cmp_ne_u32 vcc, s21, v10: not lane 0
        sopc(0x06, 45, inline_u32(0)),       // s_cmp_eq_u32 s45, 0
        sop2(0x0B, VCC_LO, EXEC_LO, VCC_LO), // s_cselect_b64 vcc, exec, vcc
        sop1(0x24, 38, VCC_LO),              // s_and_saveexec_b64 s[38:39], vcc
        sopc(0x07, 11, inline_u32(0)),       // s_cmp_lg_u32 s11, 0
        branch(SOPP_CBRANCH_SCC0, 1),
        sopp(0x10, u32::from(GS_ALLOC_REQ)), // s_sendmsg GS_ALLOC_REQ
        sopc(0x07, 11, inline_u32(2)),       // s_cmp_lg_u32 s11, 2
        branch(SOPP_CBRANCH_SCC1, 1),
        sopp(0x10, u32::from(GS_ALLOC_REQ)),
    ]);
    send.push(sop1(0x04, EXEC_LO, 38)); // s_mov_b64 exec, s[38:39]
    let mut code = vec![
        sopc(0x06, 20, 17), // s_cmp_eq_u32 s20, s17
        branch(SOPP_CBRANCH_SCC0, send.len() as i32 + 2),
        sopc(0x06, 14, inline_u32(at)), // s_cmp_eq_u32 s14, at
        branch(SOPP_CBRANCH_SCC0, send.len() as i32),
    ];
    code.extend(send);
    code
}

/// EXEC = the first n lanes for the count at bit `at` of s3, saving EXEC in
/// s[26:27]: `s_bfe_u64` with a 7-bit width is exact for n = 0 and n = 64
/// (contract §3).
fn wave_mask(at: u32) -> Vec<u32> {
    vec![
        sop2(0x27, 22, 3, LITERAL), // s_bfe_u32 s22, s3, (at, 8)
        at | 8 << 16,
        sop2(0x1E, 23, 22, inline_u32(16)), // s_lshl_b32 s23, s22, 16
        sop2(0x29, 24, inline_neg(1), 23),  // s_bfe_u64 s[24:25], -1, s23
        sop1(0x24, 26, 24),                 // s_and_saveexec_b64 s[26:27], s[24:25]
    ]
}

/// A subgroup's mesh outputs: what the device's mesh module must produce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeshOutput {
    /// `OpSetMeshOutputsEXT`'s count: min(T, T_max).
    pub count: u32,
    /// pos0 of each vertex slot below `count`, if exported.
    pub positions: Vec<Option<[u32; 4]>>,
    /// param0 of each vertex slot below `count`, if exported.
    pub params: Vec<Option<[u32; 4]>>,
    /// Each primitive slot below `count`: its indices (provoking vertex
    /// first; unused corners 0), or `None` if culled.
    pub primitives: Vec<Option<[u32; 3]>>,
    /// `spirv::status` bits.
    pub status: u32,
}

/// One fixture: a program, its stage, a subgroup and the knobs.
#[derive(Clone, Debug)]
pub struct Fixture {
    pub name: String,
    pub module: NggModule,
    pub subgroup: Subgroup,
    pub knobs: Knobs,
}

impl Fixture {
    pub fn code(&self) -> Vec<u32> {
        program(self.subgroup.passthrough)
    }

    pub fn options(&self) -> TranslateOptions {
        TranslateOptions::ngg(&self.module)
    }

    pub fn compile(&self) -> Result<Function, String> {
        compile_code(&self.code(), CODE_ADDRESS, &self.options())
    }

    pub fn primitive(&self) -> MeshPrimitive {
        match self.module.output {
            OutputPrimitive::LineStrip => MeshPrimitive::Lines,
            _ => MeshPrimitive::Triangles,
        }
    }

    /// The outputs worked out from the formation and the knobs alone.
    pub fn expected(&self, waves: u32) -> MeshOutput {
        let s = &self.subgroup;
        let k = self.knobs;
        assert!(
            k.lane0_inactive & 2 == 0 || k.request_at == AFTER_EXPORTS,
            "exports without lane 0 are modelled with a late request only"
        );
        let (vin, pin) = (s.vertices.len() as u32, s.primitives.len() as u32);
        let threads = s.threads();
        let max = waves * WAVE;
        let count = threads.min(max);
        let launch_bad = threads > max || threads <= max - WAVE;
        let (requests, vertices, primitives) = if s.passthrough || k.requesting_wave >= s.waves() {
            // No wave sends anything.
            (0, vin, pin)
        } else {
            (
                k.requests,
                vin.wrapping_sub(k.vertex_delta) & 0x7FF,
                pin.wrapping_sub(k.primitive_delta) & 0x7FF,
            )
        };
        let implicit = self.module.passthrough == Passthrough::NoMessage;
        // Every wave executes its export instructions, so a late request
        // follows them.
        let alloc_bad = requests > 1
            || requests > 0 && k.request_at == AFTER_EXPORTS
            || requests == 0 && !implicit
            || vertices > threads
            || primitives > threads
            || (vertices == 0) != (primitives == 0);
        let mut status = 0;
        if alloc_bad {
            status |= crate::spirv::status::MESH_ALLOCATION;
        }
        if launch_bad {
            status |= crate::spirv::status::MESH_LAUNCH;
        }
        let (vertices, primitives) = if alloc_bad || launch_bad {
            (0, 0)
        } else {
            (vertices, primitives)
        };
        let m0 = (vin.wrapping_sub(k.vertex_delta)) | (pin.wrapping_sub(k.primitive_delta)) << 12;
        let slot = |t: u32| -> (Option<[u32; 4]>, Option<[u32; 4]>) {
            if t >= vin {
                return (None, None);
            }
            let id = s.vertices[t as usize];
            let partner = s.vertices[(vin - 1 - t) as usize];
            if t == WAVE * k.requesting_wave && k.lane0_inactive & 2 != 0 {
                return (None, None);
            }
            let x = if t == k.special_thread {
                k.special_bits
            } else {
                id
            };
            let last = t - t % WAVE + WAVE - 1;
            let last_id = s.vertices.get(last as usize).copied().unwrap_or(0);
            (
                Some([x, partner, t, ONE]),
                (t != k.unexported_thread).then_some([t, id, last_id, m0]),
            )
        };
        let corners = self.primitive().corners() as usize;
        let rotate = self.module.provoking == ProvokingVertex::Last;
        if k.unexported_thread < vertices {
            status |= crate::spirv::status::UNDEFINED;
        }
        let mut primitives_out = Vec::new();
        for t in 0..count {
            let keep = t < primitives
                && t < pin
                && t & k.null_mask == 0
                && s.primitives[t as usize][..corners]
                    .iter()
                    .all(|&c| c < vertices && !(c == k.special_thread && is_nan(k.special_bits)));
            if t < primitives
                && t < pin
                && t & k.null_mask == 0
                && !s.primitives[t as usize][..corners]
                    .iter()
                    .all(|&c| c < vertices)
            {
                status |= crate::spirv::status::MESH_INDEX;
            }
            primitives_out.push(keep.then(|| {
                let mut c = [0; 3];
                c[..corners].copy_from_slice(&s.primitives[t as usize][..corners]);
                if rotate {
                    c[..corners].rotate_right(1);
                }
                c
            }));
        }
        let (positions, params) = (0..count).map(slot).unzip();
        MeshOutput {
            count,
            positions,
            params,
            primitives: primitives_out,
            status,
        }
    }
}

/// What the waves of one subgroup did in the interpreter.
pub struct WaveRuns {
    pub exports: Vec<Vec<ExportRecord>>,
    pub messages: Vec<Vec<(u16, u32)>>,
    /// Per wave and message: the export instructions executed before it.
    pub message_exports: Vec<Vec<usize>>,
    pub absent_access: bool,
    pub lds: Vec<u8>,
}

/// One wave's exports, messages, the exports before each message, and
/// whether it touched an absent lane.
type WaveRun = (Vec<ExportRecord>, Vec<(u16, u32)>, Vec<usize>, bool);

/// Runs `function` as the subgroup's waves (`waves` of them in the module,
/// at least the subgroup's own), each with its launch values and the
/// lanes past T absent, sharing LDS through a [`WaveGroup`].
pub fn run(function: &Function, fixture: &Fixture, waves: u32) -> Result<WaveRuns, String> {
    let s = &fixture.subgroup;
    let threads = s.threads();
    let record = s.record(waves);
    let layout = LaunchLayout {
        wave_size: WAVE,
        waves,
    };
    let running = s.waves();
    let shared = GroupMemory {
        lds: vec![0; LDS_BYTES as usize],
        ..GroupMemory::default()
    };
    let group = std::sync::Arc::new(WaveGroup::new(running, shared));
    let results: Vec<Result<WaveRun, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..running)
            .map(|w| {
                let group = group.clone();
                let record = &record;
                let knobs = fixture.knobs;
                scope.spawn(move || {
                    let present = threads.saturating_sub(w * WAVE).min(WAVE);
                    let mut m = Machine::new(WAVE, WAVE);
                    m.present = (present < WAVE).then_some(present);
                    m.user_data = knobs.user_data();
                    m.system
                        .insert(SystemValue::GsTgInfo, vec![record[0]; WAVE as usize]);
                    m.system.insert(
                        SystemValue::MergedWaveInfo,
                        vec![record[layout.merged_wave_info(w) as usize]; WAVE as usize],
                    );
                    for k in 0..9 {
                        m.system.insert(
                            SystemValue::NggVgpr(k),
                            (0..WAVE)
                                .map(|l| {
                                    let t = w * WAVE + l;
                                    if l < present {
                                        record[layout.vgpr(k.into(), t) as usize]
                                    } else {
                                        0
                                    }
                                })
                                .collect(),
                        );
                    }
                    m.group = Some(group);
                    m.run(function)
                        .map(|()| {
                            (
                                std::mem::take(&mut m.exports),
                                std::mem::take(&mut m.messages),
                                std::mem::take(&mut m.message_exports),
                                m.absent_access,
                            )
                        })
                        .map_err(|e| format!("wave {w}: {e}"))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("a wave panicked".into())))
            .collect()
    });
    let mut runs = WaveRuns {
        exports: Vec::new(),
        messages: Vec::new(),
        message_exports: Vec::new(),
        absent_access: false,
        lds: Vec::new(),
    };
    for result in results {
        let (exports, messages, before, absent) = result?;
        runs.exports.push(exports);
        runs.messages.push(messages);
        runs.message_exports.push(before);
        runs.absent_access |= absent;
    }
    let group = std::sync::Arc::into_inner(group).ok_or("a wave kept its group")?;
    runs.lds = group.into_memory().lds;
    Ok(runs)
}

/// The contract's mesh outputs of `runs` (§3-§4, §9.4-§9.10), for a module
/// of `waves` waves: the reference the emitted module implements.
pub fn finish(fixture: &Fixture, runs: &WaveRuns, waves: u32) -> MeshOutput {
    let s = &fixture.subgroup;
    let threads = s.threads();
    let max = waves * WAVE;
    let count = threads.min(max);
    let mut status = 0;
    let requests: Vec<u32> = runs
        .messages
        .iter()
        .flatten()
        .filter(|&&(id, _)| id == GS_ALLOC_REQ)
        .map(|&(_, m0)| m0)
        .collect();
    let implicit = fixture.module.passthrough == Passthrough::NoMessage;
    let (vertices, primitives) = match requests.last() {
        Some(&m0) => (m0 & 0x7FF, m0 >> 12 & 0x7FF),
        None if implicit => (s.gs_tg_info() >> 12 & 0x1FF, s.gs_tg_info() >> 22 & 0x1FF),
        None => (0, 0),
    };
    // A request after one of its own wave's exports (§9.4).
    let late = runs
        .messages
        .iter()
        .zip(&runs.message_exports)
        .any(|(messages, before)| {
            messages
                .iter()
                .zip(before)
                .any(|(&(id, _), &n)| id == GS_ALLOC_REQ && n > 0)
        });
    let alloc_bad = requests.len() > 1
        || late
        || requests.is_empty() && !implicit
        || vertices > threads
        || primitives > threads
        || (vertices == 0) != (primitives == 0);
    let launch_bad = threads > max || threads <= max - WAVE;
    if alloc_bad {
        status |= crate::spirv::status::MESH_ALLOCATION;
    }
    if launch_bad {
        status |= crate::spirv::status::MESH_LAUNCH;
    }
    let (vertices, primitives) = if alloc_bad || launch_bad {
        (0, 0)
    } else {
        (vertices, primitives)
    };
    if runs.absent_access {
        status |= crate::spirv::status::ABSENT_ACCESS;
    }
    // The last export of each target by each thread with EXEC set.
    let mut positions = vec![None; max as usize];
    let mut params = vec![None; max as usize];
    let mut prims = vec![None; max as usize];
    for (w, exports) in runs.exports.iter().enumerate() {
        for record in exports {
            for (l, &(words, exec)) in record.lanes.iter().enumerate() {
                let t = w * WAVE as usize + l;
                if !exec || t >= max as usize {
                    continue;
                }
                match record.attr.target {
                    12 => positions[t] = Some(words),
                    20 => prims[t] = Some(words[0]),
                    32 => params[t] = Some(words),
                    _ => {}
                }
            }
        }
    }
    let usable = |v: u32| {
        positions
            .get(v as usize)
            .copied()
            .flatten()
            .is_some_and(|p: [u32; 4]| p.iter().all(|&c| c & 0x7FFF_FFFF <= 0x7F80_0000))
    };
    for t in 0..vertices.min(max) as usize {
        if positions[t].is_none() || params[t].is_none() {
            status |= crate::spirv::status::UNDEFINED;
        }
    }
    let corners = fixture.primitive().corners() as usize;
    let rotate = fixture.module.provoking == ProvokingVertex::Last;
    let mut primitives_out = Vec::new();
    for t in 0..count {
        let out = prims[t as usize].and_then(|value| {
            let named = t < primitives && value >> 31 == 0;
            let mut c = [0; 3];
            for (k, corner) in c.iter_mut().enumerate().take(corners) {
                *corner = value >> (10 * k) & 0x1FF;
            }
            let in_range = c[..corners].iter().all(|&v| v < vertices);
            if named && !in_range {
                status |= crate::spirv::status::MESH_INDEX;
            }
            let keep = named && in_range && c[..corners].iter().all(|&v| usable(v));
            if rotate {
                c[..corners].rotate_right(1);
            }
            keep.then_some(c)
        });
        primitives_out.push(out);
    }
    positions.truncate(count as usize);
    params.truncate(count as usize);
    MeshOutput {
        count,
        positions,
        params,
        primitives: primitives_out,
        status,
    }
}

/// A list subgroup: `vertices` vertices with ids `1000 + 3 * i`, and
/// `primitives` primitives of `corners` slots spread over them.
pub fn list(vertices: u32, primitives: u32, corners: usize, passthrough: bool) -> Subgroup {
    Subgroup {
        vertices: (0..vertices).map(|i| 1000 + 3 * i).collect(),
        primitives: (0..primitives)
            .map(|p| {
                let mut c = [0; 3];
                for (k, slot) in c.iter_mut().enumerate().take(corners) {
                    *slot = (p * 7 + k as u32 * 5) % vertices.max(1);
                }
                c
            })
            .collect(),
        passthrough,
    }
}

/// Every fixture the tests run, with the waves of the module that runs it.
pub fn all() -> Vec<(Fixture, u32)> {
    let tri = || {
        module(
            OutputPrimitive::TriStrip,
            ProvokingVertex::First,
            Passthrough::Off,
        )
    };
    let fixture = |name: &str, module: NggModule, subgroup: Subgroup, knobs: Knobs| Fixture {
        name: name.into(),
        module,
        subgroup,
        knobs,
    };
    let one = Knobs {
        requests: 1,
        ..Knobs::default()
    };
    let mut all = Vec::new();
    // LDS, a barrier and v_mbcnt workgroup ids over full and partial waves.
    for (v, p) in [(64, 64), (128, 100), (200, 256), (1, 1), (65, 3)] {
        let f = fixture(
            &format!("lds-barrier-{v}v-{p}p"),
            tri(),
            list(v, p, 3, false),
            one,
        );
        let waves = f.subgroup.waves();
        all.push((f, waves));
    }
    // More primitives than vertices: later waves have 0 vertices.
    all.push((
        fixture("zero-vertex-waves", tri(), list(10, 150, 3, false), one),
        3,
    ));
    // Requests that differ from the launched counts.
    all.push((
        fixture(
            "fewer-primitives",
            tri(),
            list(100, 120, 3, false),
            Knobs {
                primitive_delta: 30,
                ..one
            },
        ),
        2,
    ));
    all.push((
        fixture(
            "fewer-vertices",
            tri(),
            list(100, 120, 3, false),
            Knobs {
                vertex_delta: 40,
                ..one
            },
        ),
        2,
    ));
    // Null primitives.
    all.push((
        fixture(
            "null-primitives",
            tri(),
            list(90, 90, 3, false),
            Knobs {
                null_mask: 0b101,
                ..one
            },
        ),
        2,
    ));
    // Each output primitive type, provoking first and last.
    for (output, corners) in [
        (OutputPrimitive::LineStrip, 2),
        (OutputPrimitive::TriStrip, 3),
    ] {
        for provoking in [ProvokingVertex::First, ProvokingVertex::Last] {
            all.push((
                fixture(
                    &format!("{output:?}-{provoking:?}"),
                    module(output, provoking, Passthrough::Off),
                    list(70, 80, corners, false),
                    one,
                ),
                2,
            ));
        }
    }
    // Invalid allocations: culled with a diagnostic.
    all.push((
        fixture(
            "two-requests",
            tri(),
            list(40, 40, 3, false),
            Knobs {
                requests: 2,
                ..Knobs::default()
            },
        ),
        1,
    ));
    all.push((
        fixture(
            "no-request",
            tri(),
            list(40, 40, 3, false),
            Knobs::default(),
        ),
        1,
    ));
    all.push((
        fixture(
            "no-vertices",
            tri(),
            list(40, 40, 3, false),
            Knobs {
                vertex_delta: 40,
                ..one
            },
        ),
        1,
    ));
    // Passthrough without the message: the input counts are allocated.
    all.push((
        fixture(
            "passthrough-no-message",
            module(
                OutputPrimitive::TriStrip,
                ProvokingVertex::First,
                Passthrough::NoMessage,
            ),
            list(50, 60, 3, true),
            Knobs::default(),
        ),
        1,
    ));
    // A NaN position culls the primitives that name its vertex; a missing
    // parameter is undefined.
    all.push((
        fixture(
            "nan-position",
            tri(),
            list(70, 80, 3, false),
            Knobs {
                special_thread: 5,
                ..one
            },
        ),
        2,
    ));
    // Infinite positions are not culled.
    for (name, bits) in [
        ("infinite-position", INFINITY),
        ("negative-infinite-position", NEG_INFINITY),
    ] {
        all.push((
            fixture(
                name,
                tri(),
                list(70, 80, 3, false),
                Knobs {
                    special_thread: 5,
                    special_bits: bits,
                    ..one
                },
            ),
            2,
        ));
    }
    all.push((
        fixture(
            "unexported-parameter",
            tri(),
            list(70, 80, 3, false),
            Knobs {
                unexported_thread: 66,
                ..one
            },
        ),
        2,
    ));
    // A record formed for another module's waves: T <= T_max - W, here at
    // the boundary too.
    all.push((
        fixture("launch-mismatch", tri(), list(40, 40, 3, false), one),
        2,
    ));
    all.push((
        fixture("launch-boundary", tri(), list(64, 64, 3, false), one),
        2,
    ));
    // Requested counts above T (the deltas wrap to -1).
    for (name, knobs) in [
        (
            "requested-vertices-above-threads",
            Knobs {
                vertex_delta: u32::MAX,
                ..one
            },
        ),
        (
            "requested-primitives-above-threads",
            Knobs {
                primitive_delta: u32::MAX,
                ..one
            },
        ),
    ] {
        all.push((fixture(name, tri(), list(40, 40, 3, false), knobs), 1));
    }
    // No message with 256 vertices and primitives: the 9-bit counts of s2.
    all.push((
        fixture(
            "no-message-256",
            module(
                OutputPrimitive::TriStrip,
                ProvokingVertex::First,
                Passthrough::NoMessage,
            ),
            list(256, 256, 3, true),
            Knobs::default(),
        ),
        4,
    ));
    // The request with lane 0's EXEC bit clear, and from wave 1: the
    // message is the wave's whatever EXEC holds.
    all.push((
        fixture(
            "request-without-lane-0",
            tri(),
            list(100, 100, 3, false),
            Knobs {
                lane0_inactive: 1,
                ..one
            },
        ),
        2,
    ));
    all.push((
        fixture(
            "request-from-wave-1",
            tri(),
            list(100, 100, 3, false),
            Knobs {
                requesting_wave: 1,
                ..one
            },
        ),
        2,
    ));
    // Wave 1 requests before any barrier (M0 from s2): the entry barrier
    // must have published the zeroed allocation words already.
    all.push((
        fixture(
            "request-at-start-from-wave-1",
            tri(),
            list(100, 100, 3, false),
            Knobs {
                request_at: AT_START,
                requesting_wave: 1,
                ..one
            },
        ),
        2,
    ));
    // A late request from a wave whose lane 0, the one that records it,
    // has EXEC clear at every export: the wave still exported.
    all.push((
        fixture(
            "export-before-request-without-lane-0",
            tri(),
            list(100, 100, 3, false),
            Knobs {
                request_at: AFTER_EXPORTS,
                requesting_wave: 1,
                lane0_inactive: 2,
                ..one
            },
        ),
        2,
    ));
    // A request after the same wave's exports: culled with a diagnostic.
    all.push((
        fixture(
            "export-before-request",
            tri(),
            list(100, 100, 3, false),
            Knobs {
                request_at: AFTER_EXPORTS,
                ..one
            },
        ),
        2,
    ));
    all
}

/// Whether `bits` is a NaN: an all-ones exponent with a nonzero mantissa.
fn is_nan(bits: u32) -> bool {
    bits & 0x7FFF_FFFF > 0x7F80_0000
}
