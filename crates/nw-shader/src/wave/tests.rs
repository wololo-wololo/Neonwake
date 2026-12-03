// SPDX-License-Identifier: GPL-2.0-only

use super::*;
use Constraint::*;
use WaveLowering::{LaneWave, Native, Paired, QuadWave};

const ALL_STAGES: u32 = stages::VERTEX | stages::FRAGMENT | stages::COMPUTE;
const ALL_OPERATIONS: u32 =
    operations::BASIC | operations::BALLOT | operations::SHUFFLE | operations::QUAD;

/// A device with every feature, subgroups of `min..=max` lanes and these
/// required-size stages.
fn device(min: u32, max: u32, required: u32) -> DeviceWaves {
    DeviceWaves {
        min_subgroup_size: min,
        max_subgroup_size: max,
        subgroup_stages: ALL_STAGES,
        subgroup_operations: ALL_OPERATIONS,
        required_subgroup_stages: required,
        subgroup_size_control: true,
        compute_full_subgroups: true,
        maximal_reconvergence: true,
        quad_control: true,
        demote_to_helper: true,
        fragment_stores_and_atomics: true,
    }
}

/// Shaped like the device rows of #8 part 2.
fn nvidia() -> DeviceWaves {
    device(32, 32, stages::COMPUTE)
}

fn amd(fragment_required: bool) -> DeviceWaves {
    let fragment = if fragment_required {
        stages::FRAGMENT
    } else {
        0
    };
    device(32, 64, stages::COMPUTE | fragment)
}

fn intel() -> DeviceWaves {
    device(8, 32, stages::COMPUTE)
}

/// Removes one feature from a device, and the constraint that then fails.
type Removal = (fn(&mut DeviceWaves), Constraint);

fn select_all(device: &DeviceWaves) -> [Result<WaveLowering, Rejection>; 5] {
    [
        select(Stage::Compute, 32, device),
        select(Stage::Compute, 64, device),
        select(Stage::Pixel, 32, device),
        select(Stage::Pixel, 64, device),
        select(Stage::Vertex, 64, device),
    ]
}

#[test]
fn device_rows_select_the_designed_lowering() {
    let native = |subgroup| Ok(Native { subgroup });
    let rows = [
        (nvidia(), [native(32), Ok(Paired)]),
        (amd(false), [native(32), native(64)]),
        (amd(true), [native(32), native(64)]),
        (intel(), [native(32), Ok(Paired)]),
    ];
    for (device, [compute32, compute64]) in rows {
        assert_eq!(
            select_all(&device),
            [
                compute32,
                compute64,
                Ok(QuadWave),
                Ok(QuadWave),
                Ok(LaneWave)
            ],
            "{device:?}"
        );
    }
}

#[test]
fn a_device_without_32_lane_subgroups_rejects_wave32_compute() {
    let device = device(64, 64, stages::COMPUTE);
    assert_eq!(
        select(Stage::Compute, 32, &device),
        Err(Rejection::Device(vec![(
            Native { subgroup: 32 },
            vec![SubgroupSize(32)]
        )]))
    );
    assert_eq!(
        select(Stage::Compute, 64, &device),
        Ok(Native { subgroup: 64 })
    );
}

#[test]
fn each_missing_compute_requirement_is_named_for_every_candidate() {
    let cases: [Removal; 6] = [
        (|d| d.subgroup_size_control = false, SubgroupSizeControl),
        (|d| d.compute_full_subgroups = false, ComputeFullSubgroups),
        (|d| d.required_subgroup_stages = 0, RequiredSizeStage),
        (|d| d.subgroup_stages &= !stages::COMPUTE, SubgroupStage),
        (
            |d| d.subgroup_operations &= !operations::BALLOT,
            SubgroupOperations(operations::BALLOT),
        ),
        (|d| d.maximal_reconvergence = false, MaximalReconvergence),
    ];
    for (remove, constraint) in cases {
        let mut nvidia = nvidia();
        remove(&mut nvidia);
        assert_eq!(
            select(Stage::Compute, 32, &nvidia),
            Err(Rejection::Device(vec![(
                Native { subgroup: 32 },
                vec![constraint]
            )]))
        );
        // Wave64 tries Native first, then Paired; both reasons are kept.
        assert_eq!(
            select(Stage::Compute, 64, &nvidia),
            Err(Rejection::Device(vec![
                (Native { subgroup: 64 }, vec![SubgroupSize(64), constraint]),
                (Paired, vec![constraint]),
            ]))
        );
        let mut amd = amd(false);
        remove(&mut amd);
        assert!(select(Stage::Compute, 64, &amd).is_err(), "{constraint:?}");
    }
}

#[test]
fn quad_wave_needs_its_fragment_features_but_no_subgroup_size() {
    // Neither the fragment subgroup size nor size control matters.
    let mut device = device(64, 64, 0);
    device.subgroup_size_control = false;
    device.compute_full_subgroups = false;
    assert_eq!(select(Stage::Pixel, 32, &device), Ok(QuadWave));
    let cases: [Removal; 6] = [
        (|d| d.subgroup_stages &= !stages::FRAGMENT, SubgroupStage),
        (
            |d| d.subgroup_operations &= !operations::QUAD,
            SubgroupOperations(operations::QUAD),
        ),
        (|d| d.maximal_reconvergence = false, MaximalReconvergence),
        (|d| d.quad_control = false, QuadControl),
        (|d| d.demote_to_helper = false, DemoteToHelper),
        (
            |d| d.fragment_stores_and_atomics = false,
            FragmentStoresAndAtomics,
        ),
    ];
    for (remove, constraint) in cases {
        let mut device = nvidia();
        remove(&mut device);
        for wave in [32, 64] {
            assert_eq!(
                select(Stage::Pixel, wave, &device),
                Err(Rejection::Device(vec![(QuadWave, vec![constraint])]))
            );
        }
    }
}

#[test]
fn a_device_without_anything_lists_every_failed_constraint() {
    let none = DeviceWaves::default();
    assert_eq!(
        select(Stage::Compute, 32, &none),
        Err(Rejection::Device(vec![(
            Native { subgroup: 32 },
            vec![
                SubgroupSize(32),
                SubgroupSizeControl,
                ComputeFullSubgroups,
                RequiredSizeStage,
                SubgroupStage,
                SubgroupOperations(operations::BASIC | operations::BALLOT),
                MaximalReconvergence,
            ]
        )]))
    );
    assert_eq!(
        select(Stage::Pixel, 64, &none),
        Err(Rejection::Device(vec![(
            QuadWave,
            vec![
                SubgroupStage,
                SubgroupOperations(operations::BASIC | operations::QUAD),
                MaximalReconvergence,
                QuadControl,
                DemoteToHelper,
                FragmentStoresAndAtomics,
            ]
        )]))
    );
    // The hardware vertex stage needs nothing from subgroups.
    assert_eq!(select(Stage::Vertex, 32, &none), Ok(LaneWave));
}

#[test]
fn other_stages_and_wave_sizes_are_rejected() {
    for wave in [0, 1, 16, 31, 33, 63, 65, 128] {
        for stage in [Stage::Compute, Stage::Pixel, Stage::Vertex] {
            assert_eq!(
                select(stage, wave, &nvidia()),
                Err(Rejection::GuestWave(wave))
            );
        }
    }
    for stage in [Stage::Geometry, Stage::Hull, Stage::Domain, Stage::Unknown] {
        assert_eq!(select(stage, 64, &amd(true)), Err(Rejection::Stage(stage)));
    }
}

#[test]
fn only_native_is_implemented_and_sizes_follow_the_lowering() {
    assert_eq!(Native { subgroup: 64 }.required_subgroup(), Some(64));
    assert_eq!(Paired.required_subgroup(), Some(32));
    assert_eq!(QuadWave.required_subgroup(), None);
    assert_eq!(LaneWave.required_subgroup(), None);
    assert!(Native { subgroup: 32 }.implemented());
    assert!(![Paired, QuadWave, LaneWave].iter().any(|l| l.implemented()));
}
