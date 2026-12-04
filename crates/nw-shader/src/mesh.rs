// SPDX-License-Identifier: GPL-2.0-only

//! The mesh lowering of guest NGG primitive shaders (#88): its key, the
//! launch records the host fills for it, and what its pipelines need from
//! the device.
//!
//! One guest subgroup runs as one mesh workgroup. Under
//! [`WaveLowering::Native`] the host subgroup is the guest wave: the
//! workgroup is `[W, waves, 1]`, one full subgroup per guest wave, and
//! guest thread `W * SubgroupId + SubgroupLocalInvocationId` (#8's WP2
//! model). Under [`WaveLowering::Paired`] (wave64 on a 32-lane device) the
//! workgroup is `[32, waves, 1]` and invocation `j` of subgroup `w` carries
//! guest threads `64w + j` and `64w + j + 32` (#8's WP3 model). The
//! workgroup reads its launch inputs (`gs_tg_info`,
//! `merged_wave_info` per wave, v0-v8 per thread) from the record at
//! `WorkgroupId.x` of a per-draw buffer ([`LaunchLayout`]), and writes
//! vertex and primitive slot `t` from thread `t`. `docs/SHADER_COMPILER.md`
//! ("Mesh lowering") records the design and its decisions;
//! `docs/NGG_CONTRACT.md` §9 the guest contract it implements.

use crate::wave::{
    DeviceWaves, Rejection, WaveLowering, stage_failures, stages, workgroup_candidates,
};
use nw_gpu::ngg::{NggModule, OutputPrimitive, Passthrough, ProvokingVertex};

/// `s_sendmsg` GS_ALLOC_REQ: message ID 9, with no operation or stream
/// bits (contract §3).
pub const GS_ALLOC_REQ: u16 = 9;

/// Most threads an NGG subgroup has (contract §6).
pub const MAX_THREADS: u32 = 256;

/// How an NGG program is lowered: the wave lowering, and the guest waves of
/// every subgroup the module runs. The cache keys on it (with the module
/// part of the stage), so it fixes the host subgroup size, the mesh local
/// size, the declared output limits and `T_max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MeshLowering {
    pub wave: WaveLowering,
    /// Guest waves per subgroup, 1 to `256 / W`. A subgroup of T threads
    /// has `ceil(T / W)` waves, so the draw path groups subgroups by wave
    /// count and runs each group with its own module.
    pub waves: u32,
}

impl MeshLowering {
    /// `T_max`: the most threads a subgroup of this module has, `waves * W`
    /// for guest waves of `wave_size` lanes. It is also the declared
    /// `OutputVertices` and `OutputPrimitivesEXT`: one thread exports at
    /// most one vertex and one primitive (contract §3), so an allocation
    /// larger than the subgroup's threads is invalid.
    pub const fn max_threads(self, wave_size: u32) -> u32 {
        self.waves * wave_size
    }

    /// The mesh workgroup: `[W, waves, 1]` for `Native { subgroup: W }`,
    /// and `[32, waves, 1]` for `Paired` with wave64 guests: one full host
    /// subgroup per guest wave either way. `None` for another lowering, or
    /// a wave count outside `1..=256 / wave_size`.
    pub const fn local_size(self, wave_size: u32) -> Option<[u32; 3]> {
        if self.waves < 1 || !matches!(wave_size, 32 | 64) || self.waves > MAX_THREADS / wave_size {
            return None;
        }
        match self.wave {
            WaveLowering::Native { subgroup } if subgroup == wave_size => {
                Some([subgroup, self.waves, 1])
            }
            WaveLowering::Paired if wave_size == 64 => Some([32, self.waves, 1]),
            _ => None,
        }
    }
}

/// The lowering for an NGG program in guest waves of `wave_size` lanes
/// lowered to mesh workgroups (#88) on `device`: the first candidate whose
/// mesh-stage subgroup constraints all hold (mesh in
/// `requiredSubgroupSizeStages` and the subgroup-supported stages,
/// `subgroupSizeControl`, `computeFullSubgroups`, which Vulkan applies to
/// mesh stages too, BASIC and BALLOT, `shaderMaximalReconvergence`). The
/// candidates are those of compute ([`crate::wave::select`]): `Native` with
/// the guest's size, then, for wave64, `Paired`, which a 32-lane-only
/// device (the NVIDIA GPUs available) selects. The mesh limits (workgroup
/// size, outputs, shared and output memory) are not device facts here:
/// [`MeshRequirements`] carry them to the Vulkan gate.
///
/// O(1) time and memory.
pub fn select_mesh(wave_size: u32, device: &DeviceWaves) -> Result<WaveLowering, Rejection> {
    if !matches!(wave_size, 32 | 64) {
        return Err(Rejection::GuestWave(wave_size));
    }
    let candidates = workgroup_candidates(wave_size);
    let mut failed = Vec::with_capacity(candidates.len());
    for &candidate in candidates {
        let constraints = stage_failures(candidate, stages::MESH, device);
        if constraints.is_empty() {
            return Ok(candidate);
        }
        failed.push((candidate, constraints));
    }
    Err(Rejection::Device(failed))
}

/// The primitive type a mesh module outputs (`VGT_GS_OUT_PRIM_TYPE`).
/// Points are refused in slice 1 (`module_cache::check_mesh`): a point's
/// size comes from `PA_SU_POINT_SIZE`, which is not decoded, and a mesh
/// point without a `PointSize` write has an undefined size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MeshPrimitive {
    Lines,
    Triangles,
}

impl MeshPrimitive {
    /// Vertex slots per primitive.
    pub const fn corners(self) -> u32 {
        match self {
            Self::Lines => 2,
            Self::Triangles => 3,
        }
    }
}

/// What the emitter needs to lower an NGG function to a mesh module: the
/// lowering and the module-key fields that shape the epilogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshShape {
    pub lowering: MeshLowering,
    pub primitive: MeshPrimitive,
    /// `PROVOKING_VTX_LAST`: each primitive's indices are rotated so its
    /// provoking vertex comes first (contract §9.10).
    pub provoking_last: bool,
    /// `PRIMGEN_PASSTHRU_NO_MSG`: a subgroup that sends no GS_ALLOC_REQ
    /// allocates its input counts from `gs_tg_info` (contract §9.4).
    pub implicit_allocation: bool,
    /// The guest's LDS allocation in bytes (`RSRC2_GS.LDS_SIZE`).
    pub lds_bytes: u32,
}

impl MeshShape {
    /// The shape of `ngg` under `lowering`, or `None` for a rectangle list,
    /// which has no mesh primitive, or a point list, which slice 1 does not
    /// lower (`check_mesh` rejects both first).
    pub const fn new(ngg: &NggModule, lowering: MeshLowering) -> Option<Self> {
        let primitive = match ngg.output {
            OutputPrimitive::LineStrip => MeshPrimitive::Lines,
            OutputPrimitive::TriStrip => MeshPrimitive::Triangles,
            OutputPrimitive::PointList | OutputPrimitive::RectList => return None,
        };
        Some(Self {
            lowering,
            primitive,
            provoking_last: matches!(ngg.provoking, ProvokingVertex::Last),
            implicit_allocation: matches!(ngg.passthrough, Passthrough::NoMessage),
            lds_bytes: ngg.lds_bytes,
        })
    }
}

/// The launch record of one mesh workgroup, in 32-bit words. Record `r`
/// starts at word `r * words()` of the launch buffer and is read by the
/// workgroup whose `WorkgroupId.x` is `r`:
///
/// | Word | Content |
/// |---|---|
/// | 0 | `gs_tg_info` (s2) |
/// | 1 | T, the subgroup's launched threads |
/// | `2 + w` | `merged_wave_info` (s3) of wave `w`, `w < waves` |
/// | `2 + waves + k * waves * W + t` | launch VGPR `vk` of thread `t`, `k < 9` |
///
/// The VGPRs are register-major so that a wave's loads of one register are
/// contiguous. The host copies the subgroup former's values
/// (`nw_gpu::ngg::subgroup`) verbatim; [`Self::record`] builds a record from
/// them. A thread at or past T is an absent lane: its launch values read 0
/// whatever the record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchLayout {
    pub wave_size: u32,
    pub waves: u32,
}

impl LaunchLayout {
    pub const GS_TG_INFO: u32 = 0;
    pub const THREADS: u32 = 1;

    /// The word of wave `wave`'s `merged_wave_info`.
    pub const fn merged_wave_info(self, wave: u32) -> u32 {
        2 + wave
    }

    /// The word of launch VGPR `k` of thread `thread`.
    pub const fn vgpr(self, k: u32, thread: u32) -> u32 {
        2 + self.waves + k * self.waves * self.wave_size + thread
    }

    /// Words per record.
    pub const fn words(self) -> u32 {
        self.vgpr(9, 0)
    }

    /// The most workgroups one dispatch may launch with these records: the
    /// module computes word indices `WorkgroupId.x * words() + offset` in 32
    /// bits, so every record must end at or below word `2^32 - 1`. The draw
    /// path splits dispatches against this, as it must against
    /// `maxMeshWorkGroupCount`.
    pub const fn max_workgroups_per_dispatch(self) -> u32 {
        u32::MAX / self.words()
    }

    /// One record from a subgroup's launch values: `gs_tg_info`, its
    /// `threads`, `merged_wave_info(w)` for each wave and `vgprs(t)` (v0-v8)
    /// for each thread below `threads`; threads at or past it hold 0. O(words).
    pub fn record(
        self,
        gs_tg_info: u32,
        threads: u32,
        merged_wave_info: impl Fn(u32) -> u32,
        vgprs: impl Fn(u32) -> [u32; 9],
    ) -> Vec<u32> {
        let mut words = Vec::new();
        self.record_into(&mut words, gs_tg_info, threads, merged_wave_info, vgprs);
        words
    }

    /// [`Self::record`] appended to `out`, so a run of records needs no
    /// allocation per record. O(words).
    pub fn record_into(
        self,
        out: &mut Vec<u32>,
        gs_tg_info: u32,
        threads: u32,
        merged_wave_info: impl Fn(u32) -> u32,
        vgprs: impl Fn(u32) -> [u32; 9],
    ) {
        let start = out.len();
        out.resize(start + self.words() as usize, 0);
        let words = &mut out[start..];
        words[Self::GS_TG_INFO as usize] = gs_tg_info;
        words[Self::THREADS as usize] = threads;
        for w in 0..self.waves {
            words[self.merged_wave_info(w) as usize] = merged_wave_info(w);
        }
        for t in 0..threads.min(self.waves * self.wave_size) {
            for (k, value) in vgprs(t).into_iter().enumerate() {
                words[self.vgpr(k as u32, t) as usize] = value;
            }
        }
    }
}

/// Raw `VkSubgroupFeatureFlags` bits (as `crate::wave::operations`).
pub use crate::wave::operations;

/// What a mesh pipeline of a module needs from the device: the fields of
/// `nw_vulkan::mesh::Requirements` (#92), which `nw_vulkan::mesh::check`
/// compares with the device profile. Task shaders are not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshRequirements {
    pub local_size: [u32; 3],
    /// `T_max`, declared as `OutputVertices`.
    pub output_vertices: u32,
    /// `T_max`, declared as `OutputPrimitivesEXT`.
    pub output_primitives: u32,
    /// Conservative component limit for `Position`, `CullPrimitiveEXT`
    /// and the span through the highest declared parameter location.
    /// See Vulkan's [Location and Component Assignment].
    ///
    /// [Location and Component Assignment]: https://docs.vulkan.org/spec/latest/chapters/interfaces.html#interfaces-iointerfaces-locations
    pub output_components: u32,
    /// Bytes of one output vertex: `Position` and the parameters, 16 bytes
    /// per location in Vulkan's mesh output memory formula.
    pub vertex_output_bytes: u32,
    /// Bytes of one output primitive: 16 bytes for `CullPrimitiveEXT`, its
    /// one location. The memory formula excludes primitive indices.
    pub primitive_output_bytes: u32,
    /// Workgroup memory: the guest LDS, the allocation words and the vertex
    /// usability words.
    pub shared_memory_bytes: u32,
    pub subgroup_size: Option<u32>,
    pub full_subgroups: bool,
    /// [`operations`] bits.
    pub subgroup_operations: u32,
    pub maximal_reconvergence: bool,
    /// `shaderZeroInitializeWorkgroupMemory`: always false. No workgroup
    /// variable of a mesh module has an initializer; the guest LDS is
    /// undefined at launch (contract §9.3) and the allocation words are
    /// zeroed by thread 0.
    pub zero_initialize_workgroup_memory: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_records_are_register_major_after_the_wave_words() {
        let layout = LaunchLayout {
            wave_size: 64,
            waves: 2,
        };
        assert_eq!(layout.merged_wave_info(1), 3);
        assert_eq!(layout.vgpr(0, 0), 4);
        assert_eq!(layout.vgpr(0, 127), 131);
        assert_eq!(layout.vgpr(1, 0), 132);
        assert_eq!(layout.vgpr(8, 127), 4 + 9 * 128 - 1);
        assert_eq!(layout.words(), 4 + 9 * 128);
        let record = layout.record(
            0xABC,
            70,
            |w| 0x100 + w,
            |t| std::array::from_fn(|k| t << 4 | k as u32),
        );
        assert_eq!(record[0], 0xABC);
        assert_eq!(record[1], 70);
        assert_eq!(&record[2..4], [0x100, 0x101]);
        assert_eq!(record[layout.vgpr(5, 69) as usize], 69 << 4 | 5);
        // Threads past T hold zeros.
        assert_eq!(record[layout.vgpr(5, 70) as usize], 0);
    }

    /// The last record of the largest dispatch ends within 32-bit word
    /// indices; one more workgroup would wrap.
    #[test]
    fn dispatches_stay_within_32_bit_record_indices() {
        for wave_size in [32, 64] {
            for waves in 1..=MAX_THREADS / wave_size {
                let layout = LaunchLayout { wave_size, waves };
                let n = u64::from(layout.max_workgroups_per_dispatch());
                let words = u64::from(layout.words());
                assert!(n * words - 1 <= u64::from(u32::MAX));
                assert!((n + 1) * words - 1 > u64::from(u32::MAX));
            }
        }
    }

    /// A device with every feature, subgroups of `min..=max` lanes, and
    /// `stages` with subgroup operations and required sizes.
    fn device(min: u32, max: u32, stages: u32) -> DeviceWaves {
        DeviceWaves {
            min_subgroup_size: min,
            max_subgroup_size: max,
            subgroup_stages: stages,
            subgroup_operations: operations::BASIC | operations::BALLOT,
            required_subgroup_stages: stages,
            subgroup_size_control: true,
            compute_full_subgroups: true,
            maximal_reconvergence: true,
            quad_control: true,
            demote_to_helper: true,
            fragment_stores_and_atomics: true,
            max_workgroup_size: [1024, 1024, 64],
            max_workgroup_invocations: 1024,
            max_workgroup_subgroups: 32,
        }
    }

    /// A 32-lane-only device selects Paired for a wave64 mesh program, a
    /// 32..=64 device Native; a device that can run neither names why for
    /// each candidate.
    #[test]
    fn mesh_selects_native_then_paired_or_names_why_not() {
        use crate::wave::Constraint::*;
        let nvidia = device(32, 32, stages::COMPUTE | stages::MESH);
        assert_eq!(select_mesh(64, &nvidia), Ok(WaveLowering::Paired));
        let wave16 = device(16, 16, stages::COMPUTE | stages::MESH);
        assert_eq!(
            select_mesh(64, &wave16),
            Err(Rejection::Device(vec![
                (
                    WaveLowering::Native { subgroup: 64 },
                    vec![SubgroupSize(64)]
                ),
                (WaveLowering::Paired, vec![SubgroupSize(32)]),
            ]))
        );
        assert_eq!(
            select_mesh(32, &nvidia),
            Ok(WaveLowering::Native { subgroup: 32 })
        );
        let amd = device(32, 64, stages::COMPUTE | stages::MESH);
        for wave in [32, 64] {
            assert_eq!(
                select_mesh(wave, &amd),
                Ok(WaveLowering::Native { subgroup: wave })
            );
        }
        assert_eq!(select_mesh(16, &amd), Err(Rejection::GuestWave(16)));
    }

    /// The mesh stage's own bits are checked, not compute's.
    #[test]
    fn mesh_needs_its_own_stage_bits_and_features() {
        use crate::wave::Constraint::{self, *};
        type Removal = (fn(&mut DeviceWaves), Constraint);
        let removals: [Removal; 5] = [
            (|d| d.subgroup_stages &= !stages::MESH, SubgroupStage),
            (
                |d| d.required_subgroup_stages &= !stages::MESH,
                RequiredSizeStage,
            ),
            (|d| d.subgroup_size_control = false, SubgroupSizeControl),
            (|d| d.compute_full_subgroups = false, ComputeFullSubgroups),
            (|d| d.maximal_reconvergence = false, MaximalReconvergence),
        ];
        for (remove, constraint) in removals {
            let mut d = device(32, 64, stages::COMPUTE | stages::MESH);
            remove(&mut d);
            assert_eq!(
                select_mesh(64, &d),
                Err(Rejection::Device(vec![
                    (WaveLowering::Native { subgroup: 64 }, vec![constraint]),
                    (WaveLowering::Paired, vec![constraint]),
                ]))
            );
        }
        assert!(select_mesh(64, &device(32, 64, stages::COMPUTE)).is_err());
    }

    #[test]
    fn local_size_is_one_host_subgroup_per_guest_wave() {
        let native = |waves| MeshLowering {
            wave: WaveLowering::Native { subgroup: 64 },
            waves,
        };
        assert_eq!(native(4).local_size(64), Some([64, 4, 1]));
        assert_eq!(native(4).max_threads(64), 256);
        assert_eq!(native(0).local_size(64), None);
        assert_eq!(native(5).local_size(64), None);
        assert_eq!(native(1).local_size(32), None);
        let paired = |waves| MeshLowering {
            wave: WaveLowering::Paired,
            waves,
        };
        assert_eq!(paired(2).local_size(64), Some([32, 2, 1]));
        assert_eq!(paired(4).max_threads(64), 256);
        assert_eq!(paired(0).local_size(64), None);
        assert_eq!(paired(5).local_size(64), None);
        // Paired pairs the lanes of a wave64 guest only.
        assert_eq!(paired(1).local_size(32), None);
        for other in [WaveLowering::QuadWave, WaveLowering::LaneWave] {
            let lowering = MeshLowering {
                wave: other,
                waves: 1,
            };
            assert_eq!(lowering.local_size(64), None);
        }
    }
}
