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
        max_workgroup_size: [1024, 1024, 64],
        max_workgroup_invocations: 1024,
        max_workgroup_subgroups: 1024 / min,
    }
}

/// The largest guest workgroup, which the device rows can all run.
const GROUP: u32 = MAX_GROUP_THREADS;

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
        select(Stage::Compute, 32, GROUP, device),
        select(Stage::Compute, 64, GROUP, device),
        select(Stage::Pixel, 32, 0, device),
        select(Stage::Pixel, 64, 0, device),
        select(Stage::Vertex, 64, 0, device),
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
        select(Stage::Compute, 32, GROUP, &device),
        // Its 16 subgroups would also hold only 512 threads in wave32.
        Err(Rejection::Device(vec![(
            Native { subgroup: 32 },
            vec![SubgroupSize(32), WorkgroupSubgroups(32)]
        )]))
    );
    assert_eq!(
        select(Stage::Compute, 64, GROUP, &device),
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
            select(Stage::Compute, 32, GROUP, &nvidia),
            Err(Rejection::Device(vec![(
                Native { subgroup: 32 },
                vec![constraint]
            )]))
        );
        // Wave64 tries Native first, then Paired; both reasons are kept.
        assert_eq!(
            select(Stage::Compute, 64, GROUP, &nvidia),
            Err(Rejection::Device(vec![
                (Native { subgroup: 64 }, vec![SubgroupSize(64), constraint]),
                (Paired, vec![constraint]),
            ]))
        );
        let mut amd = amd(false);
        remove(&mut amd);
        assert!(
            select(Stage::Compute, 64, GROUP, &amd).is_err(),
            "{constraint:?}"
        );
    }
}

#[test]
fn quad_wave_needs_its_fragment_features_but_no_subgroup_size() {
    // Neither the fragment subgroup size nor size control matters.
    let mut device = device(64, 64, 0);
    device.subgroup_size_control = false;
    device.compute_full_subgroups = false;
    assert_eq!(select(Stage::Pixel, 32, 0, &device), Ok(QuadWave));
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
                select(Stage::Pixel, wave, 0, &device),
                Err(Rejection::Device(vec![(QuadWave, vec![constraint])]))
            );
        }
    }
}

#[test]
fn a_device_without_anything_lists_every_failed_constraint() {
    let none = DeviceWaves::default();
    assert_eq!(
        select(Stage::Compute, 32, GROUP, &none),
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
                WorkgroupSize([32, 32, 1]),
                WorkgroupInvocations(1024),
                WorkgroupSubgroups(32),
            ]
        )]))
    );
    assert_eq!(
        select(Stage::Pixel, 64, 0, &none),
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
    assert_eq!(select(Stage::Vertex, 32, 0, &none), Ok(LaneWave));
}

#[test]
fn other_stages_and_wave_sizes_are_rejected() {
    for wave in [0, 1, 16, 31, 33, 63, 65, 128] {
        for stage in [Stage::Compute, Stage::Pixel, Stage::Vertex] {
            assert_eq!(
                select(stage, wave, GROUP, &nvidia()),
                Err(Rejection::GuestWave(wave))
            );
        }
    }
    for stage in [Stage::Geometry, Stage::Hull, Stage::Domain, Stage::Unknown] {
        assert_eq!(
            select(stage, 64, GROUP, &amd(true)),
            Err(Rejection::Stage(stage))
        );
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

#[test]
fn host_workgroups_have_one_full_subgroup_per_guest_wave() {
    let native32 = Native { subgroup: 32 };
    let native64 = Native { subgroup: 64 };
    for (threads, waves32, waves64) in [
        (1, 1, 1),
        (32, 1, 1),
        (33, 2, 1),
        (40, 2, 1),
        (64, 2, 1),
        (65, 3, 2),
        (100, 4, 2),
        (125, 4, 2),
        (1000, 32, 16),
        (1024, 32, 16),
    ] {
        assert_eq!(
            host_local_size(native32, 32, threads),
            Some([32, waves32, 1])
        );
        assert_eq!(
            host_local_size(native64, 64, threads),
            Some([64, waves64, 1])
        );
        // Paired carries two guest lanes per invocation: 32 invocations
        // per wave64.
        assert_eq!(host_local_size(Paired, 64, threads), Some([32, waves64, 1]));
    }
    for threads in [0, 1025, u32::MAX] {
        assert_eq!(host_local_size(native32, 32, threads), None);
    }
    // A lowering whose lanes don't make up the guest wave, or one without a
    // required subgroup size, has no host workgroup.
    for (lowering, wave) in [
        (native32, 64),
        (native64, 32),
        (Paired, 32),
        (native32, 16),
        (QuadWave, 32),
        (LaneWave, 64),
    ] {
        assert_eq!(host_local_size(lowering, wave, 64), None, "{lowering:?}");
    }
}

#[test]
fn each_candidate_is_checked_against_the_workgroup_limits() {
    // 16 subgroups: 512 threads of wave32, but 1024 of wave64, natively or
    // paired.
    let mut device = nvidia();
    device.max_workgroup_subgroups = 16;
    assert_eq!(
        select(Stage::Compute, 32, 512, &device),
        Ok(Native { subgroup: 32 })
    );
    assert_eq!(
        select(Stage::Compute, 32, 513, &device),
        Err(Rejection::Device(vec![(
            Native { subgroup: 32 },
            vec![WorkgroupSubgroups(17)]
        )]))
    );
    assert_eq!(select(Stage::Compute, 64, 1024, &device), Ok(Paired));

    // An AMD-like device limited to 512 invocations runs a 1024-thread wave64
    // group only paired: 16 waves of 32 invocations instead of 64.
    let mut device = amd(false);
    device.max_workgroup_invocations = 512;
    assert_eq!(select(Stage::Compute, 64, 1024, &device), Ok(Paired));
    assert_eq!(
        select(Stage::Compute, 64, 512, &device),
        Ok(Native { subgroup: 64 })
    );

    // The dimensions are checked too: X is the subgroup size, Y the waves.
    let mut device = nvidia();
    device.max_workgroup_size = [1024, 8, 1];
    assert_eq!(
        select(Stage::Compute, 32, 257, &device),
        Err(Rejection::Device(vec![(
            Native { subgroup: 32 },
            vec![WorkgroupSize([32, 9, 1])]
        )]))
    );
    device.max_workgroup_size = [16, 1024, 1];
    assert_eq!(
        select(Stage::Compute, 32, 1, &device),
        Err(Rejection::Device(vec![(
            Native { subgroup: 32 },
            vec![WorkgroupSize([32, 1, 1])]
        )]))
    );
}

#[test]
fn compute_needs_one_to_1024_threads_and_graphics_ignores_them() {
    for threads in [0, 1025] {
        for wave in [32, 64] {
            assert_eq!(
                select(Stage::Compute, wave, threads, &nvidia()),
                Err(Rejection::Threads(threads))
            );
        }
        assert_eq!(select(Stage::Pixel, 64, threads, &nvidia()), Ok(QuadWave));
        assert_eq!(select(Stage::Vertex, 64, threads, &nvidia()), Ok(LaneWave));
    }
    // The wave size is reported first.
    assert_eq!(
        select(Stage::Compute, 16, 0, &nvidia()),
        Err(Rejection::GuestWave(16))
    );
}

/// `device` with subgroup operations and required sizes in mesh shaders.
fn with_mesh(mut device: DeviceWaves) -> DeviceWaves {
    device.subgroup_stages |= stages::MESH;
    device.required_subgroup_stages |= stages::MESH;
    device
}

/// A 32-lane-only device rejects a wave64 mesh program by name, Native for
/// its subgroup size and Paired as not implemented; a 32..=64 device
/// selects Native.
#[test]
fn mesh_selects_native_or_names_why_not() {
    assert_eq!(
        select_mesh(64, &with_mesh(nvidia())),
        Err(Rejection::Device(vec![
            (Native { subgroup: 64 }, vec![SubgroupSize(64)]),
            (Paired, vec![NotImplemented]),
        ]))
    );
    assert_eq!(
        select_mesh(32, &with_mesh(nvidia())),
        Ok(Native { subgroup: 32 })
    );
    for wave in [32, 64] {
        assert_eq!(
            select_mesh(wave, &with_mesh(amd(false))),
            Ok(Native { subgroup: wave })
        );
    }
    assert_eq!(
        select_mesh(16, &with_mesh(amd(false))),
        Err(Rejection::GuestWave(16))
    );
}

/// The mesh stage's own bits are checked, not compute's: a device whose
/// mesh shaders lack subgroup operations or required sizes rejects Native.
#[test]
fn mesh_needs_its_own_stage_bits_and_features() {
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
        let mut device = with_mesh(amd(false));
        remove(&mut device);
        assert_eq!(
            select_mesh(64, &device),
            Err(Rejection::Device(vec![
                (Native { subgroup: 64 }, vec![constraint]),
                (Paired, vec![constraint, NotImplemented]),
            ]))
        );
    }
    // Compute's bits alone are not enough.
    assert!(select_mesh(64, &amd(false)).is_err());
}
