// SPDX-License-Identifier: GPL-2.0-only

//! How a guest wave is carried by host invocations, and which lowering a
//! device can run (NW-07; `docs/WAVE_LOWERING.md`).
//!
//! [`select`] is a pure function of the stage, the guest wave size and the
//! device's subgroup facts. It returns the lowering to emit, or a rejection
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
}

/// Raw `VkShaderStageFlags` bits.
pub mod stages {
    pub const VERTEX: u32 = 0x1;
    pub const FRAGMENT: u32 = 0x10;
    pub const COMPUTE: u32 = 0x20;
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
}

/// Why no lowering was selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// The guest wave size is neither 32 nor 64.
    GuestWave(u32),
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
/// - Pixel: `QuadWave`, whatever the fragment stage's subgroup size.
/// - Vertex (hardware VS): `LaneWave`, which needs nothing from subgroups.
///
/// `stage` is the guest *hardware* stage, not the API stage. An NGG program
/// runs in the guest's geometry stage even when it shades vertices, so a
/// caller passes [`Stage::Geometry`] for it (rejected until #88 or the
/// passthrough package), never [`Stage::Vertex`]. `nw_gpu::waves` reads the
/// wave size per hardware stage. An invalid wave size is reported before
/// the stage.
///
/// O(1) time and memory.
pub fn select(
    stage: Stage,
    wave_size: u32,
    device: &DeviceWaves,
) -> Result<WaveLowering, Rejection> {
    if !matches!(wave_size, 32 | 64) {
        return Err(Rejection::GuestWave(wave_size));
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
        let constraints = failures(candidate, device);
        if constraints.is_empty() {
            return Ok(candidate);
        }
        failed.push((candidate, constraints));
    }
    Err(Rejection::Device(failed))
}

/// Every constraint `lowering` fails on `device`.
fn failures(lowering: WaveLowering, device: &DeviceWaves) -> Vec<Constraint> {
    let mut failed = Vec::new();
    let mut need = |ok: bool, constraint| {
        if !ok {
            failed.push(constraint);
        }
    };
    let (stage, operations) = match lowering {
        WaveLowering::Native { .. } | WaveLowering::Paired => {
            (stages::COMPUTE, operations::BASIC | operations::BALLOT)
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
