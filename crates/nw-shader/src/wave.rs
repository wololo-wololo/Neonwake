// SPDX-License-Identifier: GPL-2.0-only

//! How a guest wave is carried by host invocations, and which lowering a
//! device can run (NW-07; `docs/WAVE_LOWERING.md`).
//!
//! [`select`] is a pure function of the stage, the guest wave size, the
//! compute workgroup's thread count and the device's subgroup facts and
//! workgroup limits. It returns the lowering to emit, or a rejection
//! that names every constraint that failed. It never picks a lowering that
//! splits one guest wave across host subgroups, and it never falls back to
//! host-shaped behaviour.

use crate::ssa::Stage;

/// How guest lanes map onto host invocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaveLowering {
    /// One guest lane per invocation. The host subgroup, of `subgroup`
    /// lanes, is the guest wave.
    Native { subgroup: u32 },
    /// Guest wave64 on host subgroups of 32: invocation `j` carries guest
    /// lanes `j` and `j + 32`. Not implemented yet (WP3).
    Paired,
    /// Pixel: each 2x2 quad is one guest wave. Not implemented yet (WP4).
    QuadWave,
    /// Hardware vertex stage: each vertex is one guest wave of one lane. Not
    /// implemented yet (WP4).
    LaneWave,
}

impl WaveLowering {
    /// The subgroup size the pipeline must require, if the lowering needs
    /// one.
    pub const fn required_subgroup(self) -> Option<u32> {
        match self {
            Self::Native { subgroup } => Some(subgroup),
            Self::Paired => Some(32),
            Self::QuadWave | Self::LaneWave => None,
        }
    }

    /// Whether the emitter implements this lowering. Only `Native` compute
    /// is implemented; the others are design targets.
    pub const fn implemented(self) -> bool {
        matches!(self, Self::Native { .. })
    }

    /// Guest lanes each invocation carries: 2 for `Paired`, else 1.
    const fn lanes_per_invocation(self) -> u32 {
        match self {
            Self::Paired => 2,
            _ => 1,
        }
    }
}

/// Most threads a guest compute workgroup has.
pub const MAX_GROUP_THREADS: u32 = 1024;

/// The workgroup a compute pipeline dispatches for a guest workgroup of
/// `threads` threads in waves of `wave_size` lanes under `lowering`:
/// `[S, waves, 1]`, one host subgroup of S invocations per guest wave, so
/// that every lane of every wave exists (the last wave's lanes past
/// `threads` are absent lanes). `None` for a lowering without a required
/// subgroup size (graphics), for `threads` outside `1..=1024`, and for a
/// wave size other than 32 or 64.
///
/// O(1).
pub const fn host_local_size(
    lowering: WaveLowering,
    wave_size: u32,
    threads: u32,
) -> Option<[u32; 3]> {
    let Some(subgroup) = lowering.required_subgroup() else {
        return None;
    };
    if !matches!(wave_size, 32 | 64)
        || threads == 0
        || threads > MAX_GROUP_THREADS
        || subgroup * lowering.lanes_per_invocation() != wave_size
    {
        return None;
    }
    Some([subgroup, threads.div_ceil(wave_size), 1])
}

/// Raw `VkShaderStageFlags` bits.
pub mod stages {
    pub const VERTEX: u32 = 0x1;
    pub const FRAGMENT: u32 = 0x10;
    pub const COMPUTE: u32 = 0x20;
    /// `VK_SHADER_STAGE_MESH_BIT_EXT`.
    pub const MESH: u32 = 0x80;
}

/// Raw `VkSubgroupFeatureFlags` bits.
pub mod operations {
    pub const BASIC: u32 = 0x1;
    pub const BALLOT: u32 = 0x8;
    pub const SHUFFLE: u32 = 0x10;
    pub const QUAD: u32 = 0x80;
}

/// The device facts selection reads, independent of the graphics API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceWaves {
    pub min_subgroup_size: u32,
    pub max_subgroup_size: u32,
    /// [`stages`] bits with subgroup operations.
    pub subgroup_stages: u32,
    /// [`operations`] bits.
    pub subgroup_operations: u32,
    /// [`stages`] bits that can require a subgroup size.
    pub required_subgroup_stages: u32,
    pub subgroup_size_control: bool,
    pub compute_full_subgroups: bool,
    pub maximal_reconvergence: bool,
    pub quad_control: bool,
    pub demote_to_helper: bool,
    pub fragment_stores_and_atomics: bool,
    /// `maxComputeWorkGroupSize`.
    pub max_workgroup_size: [u32; 3],
    /// `maxComputeWorkGroupInvocations`.
    pub max_workgroup_invocations: u32,
    /// `maxComputeWorkgroupSubgroups`.
    pub max_workgroup_subgroups: u32,
}

/// A constraint a candidate lowering failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Constraint {
    /// The host subgroup size the candidate needs is outside the device's
    /// `[min, max]` range.
    SubgroupSize(u32),
    SubgroupSizeControl,
    ComputeFullSubgroups,
    /// The stage can't require a subgroup size.
    RequiredSizeStage,
    /// The stage has no subgroup operations.
    SubgroupStage,
    /// The [`operations`] bits the stage lacks.
    SubgroupOperations(u32),
    MaximalReconvergence,
    QuadControl,
    DemoteToHelper,
    FragmentStoresAndAtomics,
    /// The host workgroup ([`host_local_size`]) exceeds
    /// `maxComputeWorkGroupSize` in some dimension.
    WorkgroupSize([u32; 3]),
    /// The host workgroup has more invocations than
    /// `maxComputeWorkGroupInvocations` allows.
    WorkgroupInvocations(u32),
    /// The host workgroup has more subgroups than
    /// `maxComputeWorkgroupSubgroups` allows.
    WorkgroupSubgroups(u32),
    /// The emitter does not implement the candidate for this stage yet:
    /// `Paired` mesh modules (#8 WP3). Listed so that a rejection names
    /// both why `Native` failed and why `Paired` cannot stand in.
    NotImplemented,
}

/// Why no lowering was selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// The guest wave size is neither 32 nor 64.
    GuestWave(u32),
    /// A compute workgroup with no threads or more than
    /// [`MAX_GROUP_THREADS`].
    Threads(u32),
    /// No lowering is designed for this stage here: geometry (NGG, #88 for
    /// the mesh path), hull, domain and unknown stages.
    Stage(Stage),
    /// Every candidate, in the order tried, with every constraint it failed.
    Device(Vec<(WaveLowering, Vec<Constraint>)>),
}

/// The lowering for a `stage` program in guest waves of `wave_size` lanes on
/// `device`: the first candidate whose constraints all hold.
///
/// - Compute: `Native` with the guest's size, then, for wave64, `Paired`.
///   `threads` is the guest workgroup's thread count: each candidate's host
///   workgroup ([`host_local_size`]) must fit the device's compute limits.
/// - Pixel: `QuadWave`, whatever the fragment stage's subgroup size.
/// - Vertex (hardware VS): `LaneWave`, which needs nothing from subgroups.
///
/// Graphics stages ignore `threads`. `stage` is the guest *hardware* stage,
/// not the API stage. An NGG program runs in the guest's geometry stage
/// even when it shades vertices, so a caller passes [`Stage::Geometry`] for
/// it (rejected until #88 or the passthrough package), never
/// [`Stage::Vertex`]. `nw_gpu::waves` reads the wave size per hardware
/// stage. An invalid wave size is reported first, then an invalid compute
/// thread count, then the stage.
///
/// O(1) time and memory.
pub fn select(
    stage: Stage,
    wave_size: u32,
    threads: u32,
    device: &DeviceWaves,
) -> Result<WaveLowering, Rejection> {
    if !matches!(wave_size, 32 | 64) {
        return Err(Rejection::GuestWave(wave_size));
    }
    if stage == Stage::Compute && !(1..=MAX_GROUP_THREADS).contains(&threads) {
        return Err(Rejection::Threads(threads));
    }
    let candidates: &[WaveLowering] = match stage {
        Stage::Compute if wave_size == 64 => {
            &[WaveLowering::Native { subgroup: 64 }, WaveLowering::Paired]
        }
        Stage::Compute => &[WaveLowering::Native { subgroup: 32 }],
        Stage::Pixel => &[WaveLowering::QuadWave],
        Stage::Vertex => return Ok(WaveLowering::LaneWave),
        Stage::Geometry | Stage::Hull | Stage::Domain | Stage::Unknown => {
            return Err(Rejection::Stage(stage));
        }
    };
    let mut failed = Vec::with_capacity(candidates.len());
    for &candidate in candidates {
        let mut constraints = failures(candidate, device);
        if let Some(size) = host_local_size(candidate, wave_size, threads) {
            constraints.extend(workgroup_failures(size, device));
        }
        if constraints.is_empty() {
            return Ok(candidate);
        }
        failed.push((candidate, constraints));
    }
    Err(Rejection::Device(failed))
}

/// The lowering for an NGG program in guest waves of `wave_size` lanes
/// lowered to mesh workgroups (#88) on `device`: `Native` with the guest's
/// size, then, for wave64, `Paired`, each with the mesh stage's subgroup
/// constraints (mesh in `requiredSubgroupSizeStages` and the
/// subgroup-supported stages, `subgroupSizeControl`,
/// `computeFullSubgroups`, which Vulkan applies to mesh stages too, BASIC
/// and BALLOT, `shaderMaximalReconvergence`). `Paired` mesh emission is
/// not implemented, so it always fails with [`Constraint::NotImplemented`]:
/// a 32-lane-only device (RTX 5090) rejects a wave64 program, naming
/// `SubgroupSize(64)` for `Native`, instead of selecting a lowering the
/// emitter would refuse. The mesh limits (workgroup size, outputs, shared
/// and output memory) are not device facts here: the module's
/// [`crate::mesh::MeshRequirements`] carry them to the Vulkan gate.
///
/// O(1) time and memory.
pub fn select_mesh(wave_size: u32, device: &DeviceWaves) -> Result<WaveLowering, Rejection> {
    if !matches!(wave_size, 32 | 64) {
        return Err(Rejection::GuestWave(wave_size));
    }
    let candidates: &[WaveLowering] = if wave_size == 64 {
        &[WaveLowering::Native { subgroup: 64 }, WaveLowering::Paired]
    } else {
        &[WaveLowering::Native { subgroup: 32 }]
    };
    let mut failed = Vec::with_capacity(candidates.len());
    for &candidate in candidates {
        let mut constraints = stage_failures(candidate, stages::MESH, device);
        if candidate == WaveLowering::Paired {
            constraints.push(Constraint::NotImplemented);
        }
        if constraints.is_empty() {
            return Ok(candidate);
        }
        failed.push((candidate, constraints));
    }
    Err(Rejection::Device(failed))
}

/// The compute limits a host workgroup of `size` (`[S, waves, 1]`) exceeds.
fn workgroup_failures(size: [u32; 3], device: &DeviceWaves) -> Vec<Constraint> {
    let mut failed = Vec::new();
    if size
        .iter()
        .zip(device.max_workgroup_size)
        .any(|(&d, max)| d > max)
    {
        failed.push(Constraint::WorkgroupSize(size));
    }
    // S <= 64 and at most 32 waves, so the product fits.
    let invocations = size[0] * size[1] * size[2];
    if invocations > device.max_workgroup_invocations {
        failed.push(Constraint::WorkgroupInvocations(invocations));
    }
    // One subgroup per guest wave.
    if size[1] > device.max_workgroup_subgroups {
        failed.push(Constraint::WorkgroupSubgroups(size[1]));
    }
    failed
}

/// Every constraint `lowering` fails on `device`, apart from the workgroup
/// limits.
fn failures(lowering: WaveLowering, device: &DeviceWaves) -> Vec<Constraint> {
    stage_failures(lowering, stages::COMPUTE, device)
}

/// [`failures`] with `stage` ([`stages`]) as the stage a `Native` or
/// `Paired` lowering runs in: compute, or mesh for NGG programs.
fn stage_failures(lowering: WaveLowering, stage: u32, device: &DeviceWaves) -> Vec<Constraint> {
    let mut failed = Vec::new();
    let mut need = |ok: bool, constraint| {
        if !ok {
            failed.push(constraint);
        }
    };
    let (stage, operations) = match lowering {
        WaveLowering::Native { .. } | WaveLowering::Paired => {
            (stage, operations::BASIC | operations::BALLOT)
        }
        WaveLowering::QuadWave => (stages::FRAGMENT, operations::BASIC | operations::QUAD),
        WaveLowering::LaneWave => return failed,
    };
    if let Some(size) = lowering.required_subgroup() {
        need(
            (device.min_subgroup_size..=device.max_subgroup_size).contains(&size),
            Constraint::SubgroupSize(size),
        );
        need(
            device.subgroup_size_control,
            Constraint::SubgroupSizeControl,
        );
        need(
            device.compute_full_subgroups,
            Constraint::ComputeFullSubgroups,
        );
        need(
            device.required_subgroup_stages & stage != 0,
            Constraint::RequiredSizeStage,
        );
    }
    need(
        device.subgroup_stages & stage != 0,
        Constraint::SubgroupStage,
    );
    let missing = operations & !device.subgroup_operations;
    need(missing == 0, Constraint::SubgroupOperations(missing));
    need(
        device.maximal_reconvergence,
        Constraint::MaximalReconvergence,
    );
    if lowering == WaveLowering::QuadWave {
        need(device.quad_control, Constraint::QuadControl);
        need(device.demote_to_helper, Constraint::DemoteToHelper);
        need(
            device.fragment_stores_and_atomics,
            Constraint::FragmentStoresAndAtomics,
        );
    }
    failed
}

#[cfg(test)]
mod tests;
