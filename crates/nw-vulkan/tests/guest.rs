//! Guest compute programs lowered to SPIR-V and run on each Vulkan device,
//! compared with expected values computed without the compiler.

use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_shader::{
    decode_blob,
    memory::{self, Snapshot},
    resources::{ResourceSnapshot, ShaderResourcePlan, ShaderStage},
    spirv::{self, Module, status},
    ssa::{Function, Op, Stage, Type, Value},
    testing::{
        CONST_BASE, ComputeRun, INPUT_BASE, IoTest, OUTPUT_BASE, asm::*, buffer_descriptor,
        float_programs, int_programs, paired_waves, partial_waves,
    },
    wave::{self, DeviceWaves, WaveLowering},
};
use nw_vulkan::{
    Error,
    binding::{Dispatch, MAX_RECORDS, RingStats, run_compute_batch},
    guest::{GuestBuffer, GuestRun, ResolvedTable, run_compute},
};

const LANES: usize = int_programs::LANES;

struct Lowered {
    /// The `Native` module, or the already selected module of a measured run.
    module: Module,
    /// Wave64: the `Paired` module, or why the emitter refused it.
    paired: Option<Result<Module, spirv::Error>>,
    user_data: Vec<u32>,
    /// V# base of each buffer binding, from the canonical-memory boundary.
    bases: Vec<u64>,
    /// The flattened resource table, from the same boundary.
    table: ResolvedTable,
    /// The boundary's resources, for tests that change them.
    resources: ResourceSnapshot,
    /// Words at `CONST_BASE`, for its bindings.
    constants: Vec<u32>,
}

/// The harness for `code` at `wave` in a workgroup of `local`.
fn io_test(code: &[u32], wave: u32, local: [u32; 3]) -> IoTest {
    let mut test = IoTest::with_wave(code, wave, local.iter().product(), LANES);
    test.run.shape = local;
    test
}

fn lower(code: &[u32], wave: u32, local: [u32; 3], lds_bytes: u32) -> Lowered {
    lower_run(
        &io_test(code, wave, local).run,
        &[],
        local,
        lds_bytes,
        |_| {},
    )
}

/// Lowers a fixture at `wave` for a workgroup of `local`.
fn lower_program(program: &int_programs::IntProgram, wave: u32, local: [u32; 3]) -> Lowered {
    let test = program.io_test(wave);
    lower_run(&test.run, &test.constants, local, program.lds_bytes, |_| {})
}

/// Lowers `run`, with `constants` at `CONST_BASE` and `lds_bytes` of LDS,
/// after `edit` changes its compiled function.
fn lower_run(
    run: &ComputeRun,
    constants: &[u32],
    local: [u32; 3],
    lds_bytes: u32,
    edit: impl FnOnce(&mut Function),
) -> Lowered {
    let wave = run.wave_size;
    let mut function = run.compile(true).unwrap();
    edit(&mut function);
    let bytes: Vec<u8> = run.code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let program = decode_blob(&bytes, run.code_address).unwrap();
    let user_data = run.user_data.clone();
    let plan = ShaderResourcePlan::extract(
        program,
        ShaderStage::Compute,
        0,
        0,
        user_data.len() as u32,
        None,
        wave,
    )
    .unwrap();
    let module = spirv::emit_compute(&function, &plan, local, lds_bytes).unwrap();
    let paired = (wave == 64).then(|| {
        spirv::emit_compute_lowered(&function, &plan, local, lds_bytes, WaveLowering::Paired)
    });
    bind(module, paired, &plan, user_data, constants)
}

/// `module`, with `plan`'s resources materialized from `user_data` and
/// `constants` at `CONST_BASE`.
fn bind(
    module: Module,
    paired: Option<Result<Module, spirv::Error>>,
    plan: &ShaderResourcePlan,
    user_data: Vec<u32>,
    constants: &[u32],
) -> Lowered {
    // The boundary reads the scalar loads it performs from this snapshot,
    // which holds the constants.
    let mem = Memory::new(4096);
    let backing = mem.allocate(4096).unwrap();
    let range = ByteRange::new(GuestVa(CONST_BASE), 4096).unwrap();
    let mapping = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
    let bytes: Vec<u8> = constants.iter().flat_map(|w| w.to_le_bytes()).collect();
    if !bytes.is_empty() {
        mem.write_exact(GuestVa(CONST_BASE), &bytes).unwrap();
    }
    let snapshot = Snapshot::capture(&mem, mapping, range).unwrap();
    let (resources, _) = memory::materialize(plan, &user_data, &snapshot).unwrap();
    assert!(resources.deferred_table_reads.is_empty());
    let bases = resources
        .buffers
        .iter()
        .map(|v| {
            let v = v.as_slice();
            u64::from(v[0]) | (u64::from(v[1] & 0xFFFF) << 32)
        })
        .collect();
    Lowered {
        module,
        paired,
        user_data,
        bases,
        table: ResolvedTable::new(&resources).unwrap(),
        resources,
        constants: constants.to_vec(),
    }
}

/// The input and output bindings, filled as the interpreter tests fill them.
fn buffers(lowered: &Lowered, input: &[u32], words: usize) -> Vec<GuestBuffer> {
    lowered
        .bases
        .iter()
        .map(|&base| GuestBuffer {
            base,
            words: match base {
                INPUT_BASE => input.to_vec(),
                OUTPUT_BASE => vec![0xDEAD_BEEF; words],
                CONST_BASE => lowered.constants.clone(),
                other => panic!("unexpected buffer base {other:#x}"),
            },
        })
        .collect()
}

fn output(lowered: &Lowered, run: &GuestRun) -> Vec<u32> {
    let i = lowered
        .bases
        .iter()
        .position(|&b| b == OUTPUT_BASE)
        .unwrap();
    run.buffers[i].clone()
}

fn devices() -> usize {
    assert_eq!(nw_vulkan::check_devices().passed(), Some(true));
    nw_vulkan::discover().unwrap().len()
}

/// Each device's wave facts, `None` without Vulkan 1.3.
fn device_waves() -> &'static [Option<DeviceWaves>] {
    static WAVES: std::sync::OnceLock<Vec<Option<DeviceWaves>>> = std::sync::OnceLock::new();
    WAVES.get_or_init(|| {
        nw_vulkan::discover()
            .unwrap()
            .iter()
            .map(|p| p.details.as_ref().map(|d| d.waves()))
            .collect()
    })
}

/// The module for the lowering `device` selects: `Paired` where it selects
/// that for a wave64 module, which must then have been emitted, else the
/// `Native` one (which the device may refuse).
fn module_for(device: usize, lowered: &Lowered) -> &Module {
    let interface = lowered.module.interface();
    let threads = interface.local_size.iter().product();
    let selected = device_waves()[device].map(|waves| {
        wave::select(
            nw_shader::ssa::Stage::Compute,
            interface.wave_size,
            threads,
            &waves,
        )
    });
    match (selected, &lowered.paired) {
        (Some(Ok(WaveLowering::Paired)), Some(paired)) => paired
            .as_ref()
            .unwrap_or_else(|error| panic!("device {device}: paired emission: {error:?}")),
        _ => &lowered.module,
    }
}

/// Runs, or reports an explicit skip when the device cannot run the wave.
fn run(device: usize, lowered: &Lowered, buffers: &[GuestBuffer]) -> Option<GuestRun> {
    run_skipping(device, lowered, buffers, false)
}

/// [`run`] for a module computing with f32, which a device without the float
/// controls (`UnsupportedDevice`) can't make exact: skipped too.
fn run_float(device: usize, lowered: &Lowered, buffers: &[GuestBuffer]) -> Option<GuestRun> {
    run_skipping(device, lowered, buffers, true)
}

fn run_skipping(
    device: usize,
    lowered: &Lowered,
    buffers: &[GuestBuffer],
    float: bool,
) -> Option<GuestRun> {
    match run_compute(
        device,
        module_for(device, lowered),
        &lowered.user_data,
        &lowered.table,
        buffers,
        1,
    ) {
        Ok(run) => {
            assert!(run.messages.is_empty(), "{:?}", run.messages);
            Some(run)
        }
        Err(Error::UnsupportedWave) => None,
        Err(Error::UnsupportedDevice) if float => None,
        Err(error) => panic!("device {device}: {error:?}"),
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn guest_programs_match_independent_expectations() {
    // Integer fixtures run 64 invocations: one full wave64, or two wave32
    // waves. LDS fixtures run one wave32's lanes.
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            for program in int_programs::all(wave) {
                let local = [program.lanes as u32, 1, 1];
                let lowered = lower_program(&program, wave, local);
                let bound = buffers(&lowered, &program.input, program.lanes);
                let Some(run) = run(device, &lowered, &bound) else {
                    eprintln!("device {device}: {} wave{wave} skipped", program.name);
                    continue;
                };
                assert_eq!(run.status, 0, "{} wave{wave}", program.name);
                assert_eq!(
                    output(&lowered, &run),
                    program.expected,
                    "device {device}: {} wave{wave}",
                    program.name
                );
                eprintln!(
                    "device {device} {:?}: {} wave{wave} passed",
                    run.profile.api, program.name
                );
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran any guest program");
}

/// Wave64 programs whose lanes cross the 32-lane halves: on a 32-lane host
/// they run paired, each invocation carrying lanes `j` and `j + 32`; on a
/// 64-lane one natively. Either must match the ISA's expectations.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn paired_waves_match_independent_expectations() {
    let (mut ran, mut paired) = (0, 0);
    for device in 0..devices() {
        for program in paired_waves::all() {
            let test = program.io_test(64);
            let lowered = lower_run(&test.run, &[], program.shape, program.lds_bytes, |_| {});
            let bound = buffers(&lowered, &program.input, program.expected.len());
            let lowering = module_for(device, &lowered).interface().wave_lowering;
            let Some(run) = run(device, &lowered, &bound) else {
                // A device that selects `Paired` must run it.
                assert_ne!(
                    lowering,
                    Some(WaveLowering::Paired),
                    "device {device}: {}",
                    program.name
                );
                eprintln!("device {device}: {} wave64 skipped", program.name);
                continue;
            };
            paired += usize::from(lowering == Some(WaveLowering::Paired));
            assert_eq!(run.status, 0, "device {device}: {}", program.name);
            assert_eq!(
                output(&lowered, &run),
                program.expected,
                "device {device}: {} {lowering:?}",
                program.name
            );
            eprintln!(
                "device {device} {:?}: {} wave64 {lowering:?} passed",
                run.profile.api, program.name
            );
            ran += 1;
        }
    }
    assert!(ran > 0, "no device ran any paired-wave program");
    if paired == 0 {
        eprintln!("no device selected Paired: the paired lowering was not exercised");
    }
}

/// Partial compute waves: every lane of a wave exists, the absent ones start
/// with EXEC clear, and launch ids come from the subgroup built-ins. A store
/// an absent lane makes under forced EXEC isn't performed and is reported.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn partial_waves_match_independent_expectations() {
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            for program in partial_waves::all(wave) {
                let test = program.io_test(wave);
                let lowered = lower_run(&test.run, &[], program.shape, program.lds_bytes, |_| {});
                let bound = buffers(&lowered, &program.input, program.expected.len());
                let name = format!("{} {:?} wave{wave}", program.name, program.shape);
                let Some(run) = run(device, &lowered, &bound) else {
                    eprintln!("device {device}: {name} skipped");
                    continue;
                };
                let want = if program.absent_access {
                    status::ABSENT_ACCESS
                } else {
                    0
                };
                assert_eq!(run.status, want, "device {device}: {name}");
                assert_eq!(
                    output(&lowered, &run),
                    program.expected,
                    "device {device}: {name}"
                );
                ran += 1;
            }
            eprintln!("device {device}: wave{wave} partial waves done");
        }
    }
    assert!(ran > 0, "no device ran any partial wave");
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn unsupported_runs_report_status_instead_of_results() {
    let local = [LANES as u32, 1, 1];
    for device in 0..devices() {
        let program = int_programs::if_else(32);
        let lowered = lower(&program.code, 32, local, 0);

        // The output binding is too small for the accesses the V# allows.
        let mut short = buffers(&lowered, &program.input, LANES);
        let out = lowered
            .bases
            .iter()
            .position(|&b| b == OUTPUT_BASE)
            .unwrap();
        short[out].words.truncate(LANES / 2);
        if let Some(run) = run(device, &lowered, &short) {
            // Lanes inside the binding still store; the status is what marks
            // the whole run as not the guest program's result.
            assert_eq!(run.status, status::BINDING_RANGE);
            assert_eq!(output(&lowered, &run), program.expected[..LANES / 2]);
        }

        // The host bound a buffer at a different base than the V# names.
        let mut moved = buffers(&lowered, &program.input, LANES);
        moved[out].base += 0x1000;
        if let Some(run) = run(device, &lowered, &moved) {
            assert_eq!(run.status, status::BINDING_BASE);
            assert_eq!(output(&lowered, &run), vec![0xDEAD_BEEF; LANES]);
        }

        // Scalar buffer loads check their binding too: one moved away from
        // the V#'s base (in its high word), and one bound at a V# base that isn't dword aligned
        // (the guest reads from the aligned base below it).
        let program = int_programs::scalar_loads(32);
        let lowered = lower_program(&program, 32, local);
        let constants: Vec<usize> = (0..lowered.bases.len())
            .filter(|&i| lowered.bases[i] == CONST_BASE)
            .collect();
        assert_eq!(constants.len(), 3);
        let mut moved = buffers(&lowered, &program.input, LANES);
        for &i in &constants {
            moved[i].base += 1 << 32;
        }
        if let Some(run) = run(device, &lowered, &moved) {
            assert_eq!(run.status, status::BINDING_BASE);
        }
        let mut short = buffers(&lowered, &program.input, LANES);
        for &i in &constants {
            short[i].words.truncate(8);
        }
        if let Some(run) = run(device, &lowered, &short) {
            assert_eq!(run.status, status::BINDING_RANGE);
        }
        let mut unaligned = lowered;
        for word in [8, 14, 18] {
            unaligned.user_data[word] += 2;
        }
        let mut bound = buffers(&unaligned, &program.input, LANES);
        for &i in &constants {
            bound[i].base += 2;
        }
        if let Some(run) = run(device, &unaligned, &bound) {
            assert_eq!(run.status, status::BINDING_BASE);
        }

        // readlane(v2, 5) in a wave of four threads: lane 5 exists but is
        // absent, so it never loaded and its v2 is still 0. Inputs 3 and 9
        // are odd, so the four present lanes store 2 + 0, as the interpreter
        // does.
        let program = int_programs::lane_mask(32);
        let lowered = lower(&program.code, 32, [4, 1, 1], 0);
        let bound = buffers(&lowered, &program.input, LANES);
        if let Some(run) = run(device, &lowered, &bound) {
            let mut want = vec![0xDEAD_BEEF; LANES];
            want[..4].fill(2);
            let (interpreted, absent) = io_test(&program.code, 32, [4, 1, 1])
                .run_reporting(&program.input)
                .unwrap();
            assert_eq!((interpreted, absent), (want.clone(), false));
            assert_eq!(run.status, 0);
            assert_eq!(output(&lowered, &run), want);
        }

        // readlane past the wave, which the translator never emits: the lane
        // doesn't exist, so the result is undefined.
        for (wave, lane) in [(32, 37), (64, 69)] {
            let program = int_programs::lane_mask(wave);
            let test = IoTest::with_wave(&program.code, wave, wave, LANES);
            let lowered = lower_run(&test.run, &[], [wave, 1, 1], 0, |f| {
                let read = f
                    .values
                    .iter()
                    .position(|d| d.block.is_some() && d.op == Op::ReadLane);
                let index = f.values[read.expect("lane_mask reads a lane")].args[1].0 as usize;
                assert_eq!(f.values[index].op, Op::Const(5));
                f.values[index].op = Op::Const(lane);
            });
            let bound = buffers(&lowered, &program.input, LANES);
            if let Some(run) = run(device, &lowered, &bound) {
                assert_eq!(run.status, status::UNDEFINED, "wave{wave} lane {lane}");
            }
        }

        // A shift by a guest value, as no translated program has: lanes whose
        // amount is 32 or more get a result the interpreter stops at.
        let program = int_programs::int_ops(32);
        let test = IoTest::with_wave(&program.code, 32, 32, LANES);
        let lowered = lower_run(&test.run, &[], local, 0, |f| {
            let shift = f
                .values
                .iter_mut()
                .find(|d| d.block.is_some() && d.op == Op::LShr);
            let shift = shift.expect("int_ops has a v_lshrrev_b32");
            shift.args[1] = shift.args[0];
        });
        let bound = buffers(&lowered, &program.input, LANES);
        if let Some(run) = run(device, &lowered, &bound) {
            assert_eq!(run.status, status::UNDEFINED);
        }

        // A loop the program never leaves returns at the loop bound instead
        // of running until the device is lost. Its store is dead code, so only
        // the input is bound.
        let mut code = int_programs::prologue();
        code.push(branch(SOPP_BRANCH, -1));
        code.extend(int_programs::store(2));
        code.push(S_ENDPGM);
        let lowered = lower(&code, 32, local, 0);
        let bound = buffers(&lowered, &program.input, LANES);
        if let Some(run) = run(device, &lowered, &bound) {
            assert_eq!(run.status, status::LOOP_LIMIT);
        }
    }
}

#[test]
fn inputs_that_do_not_match_the_interface_are_rejected() {
    let program = int_programs::if_else(32);
    let lowered = lower(&program.code, 32, [LANES as u32, 1, 1], 0);
    let bound = buffers(&lowered, &program.input, LANES);
    let fail = |user: &[u32], buffers: &[GuestBuffer], groups| {
        run_compute(
            0,
            &lowered.module,
            user,
            &ResolvedTable::empty(),
            buffers,
            groups,
        )
        .unwrap_err()
    };
    assert_eq!(
        fail(&lowered.user_data[..7], &bound, 1),
        Error::GuestInterface
    );
    assert_eq!(
        fail(&lowered.user_data, &bound[..1], 1),
        Error::GuestInterface
    );
    let mut empty = bound.clone();
    empty[0].words.clear();
    assert_eq!(fail(&lowered.user_data, &empty, 1), Error::GuestInterface);
    assert_eq!(fail(&lowered.user_data, &bound, 0), Error::GuestInterface);
    assert_eq!(
        fail(&lowered.user_data, &bound, 65536),
        Error::GuestInterface
    );
    // A program whose scalar loads read the flattened table needs its words.
    let program = int_programs::scalar_loads(32);
    let lowered = lower_program(&program, 32, [LANES as u32, 1, 1]);
    let bound = buffers(&lowered, &program.input, LANES);
    let mut short = lowered.resources.clone();
    short.flattened_resource_table.pop();
    let short = ResolvedTable::new(&short).unwrap();
    assert_eq!(
        run_compute(0, &lowered.module, &lowered.user_data, &short, &bound, 1).unwrap_err(),
        Error::GuestInterface
    );
}

/// The host supplies a deferred slot's word, and the shader reads it.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn supplied_deferred_words_reach_the_shader() {
    let program = int_programs::scalar_loads(32);
    let mut lowered = lower_program(&program, 32, [LANES as u32, 1, 1]);
    let words = lowered.resources.flattened_resource_table.clone();
    assert!(!words.is_empty(), "scalar_loads reads the flattened table");
    // As if earlier GPU work still produced every table word.
    let mut deferred = lowered.resources.clone();
    deferred.deferred_table_reads = (0..words.len() as u32)
        .map(|slot| (slot, CONST_BASE + 4 * u64::from(slot)))
        .collect();
    deferred.flattened_resource_table = vec![0; words.len()];
    assert_eq!(ResolvedTable::new(&deferred), Err(Error::GuestInterface));
    lowered.table = ResolvedTable::with_deferred(&deferred, &words).unwrap();
    let mut ran = 0;
    for device in 0..devices() {
        let bound = buffers(&lowered, &program.input, LANES);
        let Some(run) = run(device, &lowered, &bound) else {
            continue;
        };
        assert_eq!(run.status, 0);
        assert_eq!(output(&lowered, &run), program.expected);
        ran += 1;
    }
    assert!(ran > 0, "no device ran the program");
}

/// A slot whose word earlier GPU work still produces is zero in the snapshot,
/// so it can't become a table until the host supplies the word.
#[test]
fn deferred_table_reads_need_their_words() {
    let mut deferred = ResourceSnapshot {
        flattened_resource_table: vec![7, 0, 9],
        deferred_table_reads: vec![(1, 0x2000)],
        ..ResourceSnapshot::default()
    };
    assert_eq!(ResolvedTable::new(&deferred), Err(Error::GuestInterface));
    assert_eq!(
        ResolvedTable::with_deferred(&deferred, &[]),
        Err(Error::GuestInterface)
    );
    assert_eq!(
        ResolvedTable::with_deferred(&deferred, &[8, 8]),
        Err(Error::GuestInterface)
    );
    let table = ResolvedTable::with_deferred(&deferred, &[8]).unwrap();
    assert_eq!(table.words(), [7, 8, 9]);
    deferred.deferred_table_reads = vec![(3, 0x2000)];
    assert_eq!(
        ResolvedTable::with_deferred(&deferred, &[8]),
        Err(Error::GuestInterface)
    );
}

#[test]
fn partially_overlapping_bindings_are_rejected() {
    let program = int_programs::if_else(32);
    let lowered = lower(&program.code, 32, [LANES as u32, 1, 1], 0);
    let bound = buffers(&lowered, &program.input, LANES);
    let fail = |buffers: &[GuestBuffer]| {
        run_compute(
            0,
            &lowered.module,
            &lowered.user_data,
            &lowered.table,
            buffers,
            1,
        )
        .unwrap_err()
    };
    // Two host copies of one guest range would diverge after a store.
    let mut overlapping = bound.clone();
    overlapping[1].base = overlapping[0].base + 4;
    assert_eq!(fail(&overlapping), Error::GuestInterface);
    // The same range with different contents is not one guest memory either.
    let mut same_range = bound.clone();
    same_range[1].base = same_range[0].base;
    same_range[1].words = vec![7; same_range[0].words.len()];
    assert_eq!(fail(&same_range), Error::GuestInterface);
}

/// The load and store descriptors name the same guest buffer: the store must
/// land in the one canonical copy both bindings read back.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn aliased_bindings_share_one_buffer() {
    let program = int_programs::if_else(32);
    let v = buffer_descriptor(INPUT_BASE, 4, LANES as u32, 0x1101_6FAC);
    let user = [v, v].concat();
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let guest = ComputeRun::new(program.code.clone(), wave, wave, user.clone());
            let reference = guest
                .run_with(true, &|m| m.memory.write_words(INPUT_BASE, &program.input))
                .unwrap()
                .memory
                .read_words(INPUT_BASE, LANES);
            let lowered = lower_run(&guest, &[], [wave, 1, 1], 0, |_| {});
            assert_eq!(lowered.bases, [INPUT_BASE, INPUT_BASE]);
            let bound = buffers(&lowered, &program.input, LANES);
            let Some(result) = run(device, &lowered, &bound) else {
                eprintln!("device {device}: aliased wave{wave} skipped");
                continue;
            };
            assert_eq!(result.status, 0, "wave{wave}");
            assert_eq!(result.buffers[0], reference, "wave{wave}");
            assert_eq!(result.buffers[1], reference, "wave{wave}");
            assert_ne!(reference, program.input, "the program stored nothing");
            ran += 1;
        }
    }
    assert!(ran > 0, "no device ran the aliased bindings");
}

/// Words of each binding in the buffer-mode matrix: enough for every byte the
/// variants below allow.
const MATRIX_WORDS: usize = 16384;
/// DST_SEL and format bits of the raw descriptors in `nw_shader::testing`.
const FORMAT: u32 = 0x0001_6FAC;

/// buffer_load_dwordx4 v[4:7], v[1:2], s[0:3], s8 idxen offen offset:4, with
/// index v1 = tid and byte offset v2 = 5 * tid, then buffer_store_dwordx4
/// v[4:7], v[9:10], s[4:7], s9 idxen offen, with v9 = tid and
/// v10 = 64 * tid + 1. Both offsets are unaligned. Lanes' loads overlap, but their stores
/// never reach the same dword in any variant: SPIR-V leaves the order of two
/// invocations' writes to one address in one instruction undefined.
fn matrix_program() -> Vec<u32> {
    let mut code = vec![
        vop1(OP_V_MOV_B32, 1, vgpr(0)),
        vop2(0x1A, 3, inline_u32(2), 0),   // v_lshlrev_b32 v3, 2, v0
        vop2(0x25, 2, vgpr(3), 0),         // v_add_nc_u32 v2, v3, v0
        vop1(OP_V_MOV_B32, 9, vgpr(0)),    // v_mov_b32 v9, v0
        vop2(0x1A, 10, inline_u32(6), 0),  // v_lshlrev_b32 v10, 6, v0
        vop2(0x25, 10, inline_u32(1), 10), // v_add_nc_u32 v10, 1, v10
    ];
    code.extend(mubuf(0x0E, 4, 1, 0, 8, 4, true, true, false));
    code.extend(mubuf(0x1E, 4, 9, 1, 9, 0, true, true, false));
    code.push(S_ENDPGM);
    code
}

/// V# variants: name, stride, records, dword1 flags, dword3 flags.
type Variant = (&'static str, u32, u32, u32, u32);
const VARIANTS: [Variant; 8] = [
    ("raw", 0, 150, 0, 3 << 28),
    ("raw, soffset past records", 0, 3, 0, 3 << 28),
    ("structured with offset", 12, 20, 0, 0),
    ("structured", 16, 10, 0, 1 << 28),
    ("records only", 0, 5, 0, 2 << 28),
    ("records zero", 0, 0, 0, 2 << 28),
    ("swizzled", 8, 200, 1 << 31, (3 << 28) | (1 << 21)),
    ("add tid", 16, 40, 0, (1 << 28) | (1 << 23)),
];

fn descriptor(base: u64, (_, stride, records, word1, word3): Variant) -> [u32; 4] {
    let mut v = buffer_descriptor(base, stride, records, FORMAT | word3);
    v[1] |= word1;
    v
}

/// The raw full-size descriptor on the side a variant is not applied to.
fn whole(base: u64) -> [u32; 4] {
    buffer_descriptor(base, 0, MATRIX_WORDS as u32 * 4, FORMAT | (3 << 28))
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn buffer_modes_match_the_interpreter() {
    let input: Vec<u32> = (0..MATRIX_WORDS as u32).map(|i| 0x1000_0000 + i).collect();
    let mut ran = 0;
    for device in 0..devices() {
        for variant in VARIANTS {
            for on_store in [false, true] {
                for wave in [32, 64] {
                    let (load, store) = if on_store {
                        (whole(INPUT_BASE), descriptor(OUTPUT_BASE, variant))
                    } else {
                        (descriptor(INPUT_BASE, variant), whole(OUTPUT_BASE))
                    };
                    let mut user = load.to_vec();
                    user.extend(store);
                    user.extend([4, 8]); // s8: load soffset, s9: store soffset
                    // One full wave: `run_with` runs a single wave.
                    let guest = ComputeRun::new(matrix_program(), wave, wave, user);
                    let reference = guest
                        .run_with(true, &|m| {
                            m.memory.write_words(INPUT_BASE, &input);
                            m.memory
                                .write_words(OUTPUT_BASE, &[0xDEAD_BEEF; MATRIX_WORDS]);
                        })
                        .unwrap()
                        .memory
                        .read_words(OUTPUT_BASE, MATRIX_WORDS);
                    let lowered = lower_run(&guest, &[], [wave, 1, 1], 0, |_| {});
                    let bound = buffers(&lowered, &input, MATRIX_WORDS);
                    let side = if on_store { "store" } else { "load" };
                    let name = format!("{} on {side}, wave{wave}", variant.0);
                    let Some(result) = run(device, &lowered, &bound) else {
                        eprintln!("device {device}: {name} skipped");
                        continue;
                    };
                    assert_eq!(result.status, 0, "{name}");
                    let got = output(&lowered, &result);
                    if let Some(i) = (0..MATRIX_WORDS).find(|&i| got[i] != reference[i]) {
                        panic!(
                            "device {device}: {name}: word {i} is {:#x}, the interpreter's is {:#x}",
                            got[i], reference[i]
                        );
                    }
                    // The whole-range store always writes, so a load-side run
                    // that changed nothing would test nothing. Store-side
                    // variants may drop every store.
                    assert!(
                        on_store || reference.iter().any(|&w| w != 0xDEAD_BEEF),
                        "{name} stored nothing"
                    );
                    ran += 1;
                }
            }
        }
    }
    assert!(ran > 0, "no device ran the matrix");
}

/// A wave64 store whose operands are all wave-uniform (a constant from an
/// SGPR, constant EXEC) through an ADD_TID V#: every lane writes its own
/// word, so a paired module must make it in both slots. With 40 threads and
/// EXEC forced on, the absent lanes 40-63 write nothing and are reported.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn uniform_stores_are_made_by_every_lane() {
    const WORDS: usize = 128;
    const VALUE: u32 = 0x1234_5678;
    let add_tid = buffer_descriptor(OUTPUT_BASE, 4, WORDS as u32, FORMAT | (1 << 28) | (1 << 23));
    let mut ran = 0;
    for device in 0..devices() {
        for threads in [64u32, 40] {
            let force = threads != 64;
            let mut code = Vec::new();
            if force {
                code.push(sop1(0x25, 10, inline_neg(1))); // s_or_saveexec_b64 s[10:11], -1
            }
            code.extend([s_mov_b32(12, LITERAL), VALUE]);
            code.push(vop1(OP_V_MOV_B32, 1, 12));
            code.extend(mubuf(
                OP_BUFFER_STORE_DWORD,
                1,
                0,
                1,
                inline_u32(0),
                0,
                false,
                false,
                false,
            ));
            code.push(S_ENDPGM);
            let mut user = whole(INPUT_BASE).to_vec();
            user.extend(add_tid);
            let guest = ComputeRun::new(code, 64, threads, user);
            let mut uniform_store = false;
            let lowered = lower_run(&guest, &[], [threads, 1, 1], 0, |f| {
                let uniform = nw_shader::opt::uniform::uniform_values(f);
                uniform_store = f.values.iter().zip(&uniform).any(|(d, &u)| {
                    d.block.is_some() && matches!(d.op, Op::BufferStore { .. }) && u
                });
            });
            // The case under test: the IR sees one wave-uniform store.
            assert!(uniform_store, "{threads} threads");
            let bound = buffers(&lowered, &[], WORDS);
            let name = format!("uniform store, {threads} threads");
            let Some(result) = run(device, &lowered, &bound) else {
                eprintln!("device {device}: {name} wave64 skipped");
                continue;
            };
            let mut expected = vec![0xDEAD_BEEF; WORDS];
            expected[..threads as usize].fill(VALUE);
            let status = if force { status::ABSENT_ACCESS } else { 0 };
            assert_eq!(result.status, status, "device {device}: {name}");
            assert_eq!(
                output(&lowered, &result),
                expected,
                "device {device}: {name}"
            );
            ran += 1;
        }
    }
    assert!(ran > 0, "no device ran the uniform stores");
}

/// Two wave32 waves (and one wave64) of one workgroup exchange values through
/// LDS across `s_barrier`, matching expectations computed without the
/// compiler. Repeated, since a missing barrier would show only as a race.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn lds_is_shared_across_the_waves_of_a_workgroup() {
    let program = int_programs::lds_across_waves();
    let lanes = int_programs::GROUP_LANES;
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let lowered = lower_program(&program, wave, [lanes as u32, 1, 1]);
            for _ in 0..20 {
                let bound = buffers(&lowered, &program.input, lanes);
                let Some(run) = run(device, &lowered, &bound) else {
                    println!("device {device}: wave{wave} skipped");
                    break;
                };
                assert_eq!(run.status, 0, "device {device} wave{wave}");
                assert_eq!(
                    output(&lowered, &run),
                    program.expected,
                    "device {device} wave{wave}"
                );
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the workgroup");
}

/// Every lane stores a different byte (tid + 1) to LDS byte 0 in one
/// `ds_write_b8`, then reads it. SPIR-V doesn't order the lanes' stores, but
/// the byte must be one lane's, the same for every lane, never a mix.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn sub_dword_lds_stores_to_one_byte_leave_one_lanes_value() {
    let mut code = int_programs::prologue();
    code.push(vop2(0x25, 3, inline_u32(1), 0)); // v_add_nc_u32 v3, 1, v0
    code.push(vop1(OP_V_MOV_B32, 4, inline_u32(0)));
    code.extend(ds(0x1E, 0, 4, 3, 0, 0, 0)); // ds_write_b8 v4, v3
    code.extend(ds(0x3A, 3, 4, 0, 0, 0, 0)); // ds_read_u8 v3, v4
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    // One wave32's lanes: a second wave would race on the byte without a barrier.
    const LANES: usize = int_programs::ONE_WAVE;
    let input = vec![0; LANES];
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let test = IoTest::with_wave(&code, wave, LANES as u32, LANES);
            let lowered = lower_run(&test.run, &[], [LANES as u32, 1, 1], 4, |_| {});
            for _ in 0..20 {
                let bound = buffers(&lowered, &input, LANES);
                let Some(run) = run(device, &lowered, &bound) else {
                    println!("device {device}: wave{wave} skipped");
                    break;
                };
                assert_eq!(run.status, 0);
                let out = output(&lowered, &run);
                assert!(
                    (1..=LANES as u32).contains(&out[0]) && out.iter().all(|&x| x == out[0]),
                    "device {device} wave{wave}: {out:?}"
                );
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the program");
}

/// Each float instruction over the edge-case pairs, compared word for word
/// with the interpreter, NaN payloads included: the translator quiets NaN
/// results explicitly.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn float_programs_match_the_interpreter() {
    let input = float_programs::inputs();
    let mut ran = 0;
    for device in 0..devices() {
        for (name, code) in float_programs::all() {
            let cases = [32, 64]
                .into_iter()
                .flat_map(|wave| float_programs::modes().map(|mode| (wave, mode)));
            for (wave, (mode_name, mode)) in cases {
                let name = format!("{name}-{mode_name}");
                let test = IoTest::with_wave(
                    &code,
                    wave,
                    float_programs::LANES as u32,
                    float_programs::WORDS,
                )
                .with_float_mode(mode);
                let expected = test.run(&input).unwrap();
                let lowered = lower_run(
                    &test.run,
                    &[],
                    [float_programs::LANES as u32, 1, 1],
                    float_programs::LDS_BYTES,
                    |_| {},
                );
                let bound = buffers(&lowered, &input, float_programs::WORDS);
                let Some(run) = run_float(device, &lowered, &bound) else {
                    eprintln!("device {device}: {name} wave{wave} skipped");
                    continue;
                };
                assert_eq!(run.status, 0, "device {device}: {name} wave{wave}");
                let out = output(&lowered, &run);
                for (t, (&got, &want)) in out.iter().zip(&expected).enumerate() {
                    assert!(
                        got == want,
                        "device {device}: {name} wave{wave} lane {t}: \
                         ({:#010x}, {:#010x}) gave {got:#010x}, expected {want:#010x}",
                        input[2 * t],
                        input[2 * t + 1],
                    );
                }
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the float programs");
}

/// A separate native-CPU arithmetic oracle over all edge pairs, every finite
/// exponent near cancellation/rounding distances, and full-bit random inputs.
/// UnsupportedDevice is a failure: this portable path must run without the
/// optional f32 denormal feature. UnsupportedWave remains explicit (wave64 is
/// unavailable on some devices). Guest NaN payload/quiet rules are checked too.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn portable_float_arithmetic_matches_native_oracle() {
    let pairs = float_programs::arithmetic_inputs();
    let mode = float_programs::mode("ieee");
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let mut wave_ran = 0;
            for (name, code) in float_programs::all()
                .into_iter()
                .filter(|(name, _)| matches!(*name, "v_add_f32" | "v_sub_f32" | "v_mul_f32"))
            {
                // Reuse one emitted module for fixed 1024-lane
                // batches; the last is padded, and every live result checked.
                const N: usize = 1024;
                let test = IoTest::with_wave(&code, wave, N as u32, 2 * N).with_float_mode(mode);
                let lowered = lower_run(&test.run, &[], [N as u32, 1, 1], 0, |_| {});
                assert!(!lowered.module.interface().denorm_preserve32);
                let mut checked = 0;
                for batch in pairs.chunks(2 * N) {
                    let mut input = batch.to_vec();
                    input.resize(2 * N, 0);
                    let bound = buffers(&lowered, &input, 2 * N);
                    let Some(run) = run(device, &lowered, &bound) else {
                        eprintln!("device {device}: {name} wave{wave} unsupported wave");
                        break;
                    };
                    assert_eq!(run.status, 0, "{name} wave{wave}");
                    let out = output(&lowered, &run);
                    for (lane, pair) in batch.as_chunks::<2>().0.iter().enumerate() {
                        let [a, mut b] = [pair[0], pair[1]];
                        if name == "v_sub_f32" {
                            b ^= 0x8000_0000;
                        }
                        let af = f32::from_bits(a);
                        let bf = f32::from_bits(b);
                        let native = if name == "v_mul_f32" {
                            af * bf
                        } else {
                            af + bf
                        };
                        let want = if af.is_nan() {
                            a | 0x0040_0000
                        } else if bf.is_nan() {
                            b | 0x0040_0000
                        } else if native.is_nan() {
                            0xFFC0_0000
                        } else {
                            native.to_bits()
                        };
                        assert_eq!(
                            out[lane],
                            want,
                            "device {device} {name} wave{wave} pair {} ({a:#010x}, {b:#010x})",
                            checked + lane
                        );
                    }
                    checked += batch.len() / 2;
                }
                if checked != 0 {
                    assert_eq!(checked, pairs.len() / 2);
                    eprintln!("device {device}: {name} wave{wave} checked {checked} pairs");
                    wave_ran += 1;
                }
            }
            assert!(
                wave_ran == 0 || wave_ran == 3,
                "partial arithmetic coverage"
            );
            ran += wave_ran;
        }
    }
    assert!(ran >= 3, "no device ran all portable arithmetic operations");
}

/// `FNeg` and `FAbs` flip and clear the sign bit, keeping NaN payloads.
/// The translator folds its negations and absolutes into integer
/// operations, so the IEEE-mode `v_trunc_f32` has its `FTrunc` replaced;
/// the program then quiets a NaN input, as it would have the truncation's.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn sign_operations_change_only_the_sign_bit() {
    let input = float_programs::inputs();
    let (_, code) = float_programs::all()
        .into_iter()
        .find(|(name, _)| *name == "v_trunc_f32")
        .unwrap();
    let mode = float_programs::mode("ieee");
    let test = IoTest::with_wave(
        &code,
        32,
        float_programs::LANES as u32,
        float_programs::WORDS,
    )
    .with_float_mode(mode);
    let mut ran = 0;
    for device in 0..devices() {
        for (op, flip, clear) in [(Op::FNeg, 0x8000_0000, 0), (Op::FAbs, 0, 0x8000_0000)] {
            let lowered = lower_run(
                &test.run,
                &[],
                [float_programs::LANES as u32, 1, 1],
                0,
                |f| {
                    let trunc = f
                        .values
                        .iter_mut()
                        .find(|d| d.block.is_some() && d.op == Op::FTrunc);
                    trunc.expect("v_trunc_f32 truncates").op = op;
                },
            );
            let bound = buffers(&lowered, &input, float_programs::WORDS);
            let Some(run) = run_float(device, &lowered, &bound) else {
                continue;
            };
            assert_eq!(run.status, 0, "device {device}: {op:?}");
            let out = output(&lowered, &run);
            for (t, &got) in out.iter().take(float_programs::LANES).enumerate() {
                let a = input[2 * t];
                let want = if f32::from_bits(a).is_nan() {
                    a | 0x0040_0000
                } else {
                    (a ^ flip) & !clear
                };
                assert_eq!(got, want, "device {device}: {op:?} of {a:#010x}");
            }
            ran += 1;
        }
    }
    assert!(ran > 0, "no device ran the sign operations");
}

/// Float-to-integer conversions of NaN or of values outside 32 bits, as no
/// translated program has (the translator clamps first), set `UNDEFINED`;
/// those of every other value don't. Made by pointing the conversion at the
/// raw input, each edge case runs alone, in every lane, so that the status
/// is its own.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn out_of_range_float_conversions_set_undefined() {
    let mut ran = 0;
    for device in 0..devices() {
        for (name, code) in float_programs::all() {
            let (convert, lo, hi) = match name {
                "v_cvt_i32_f32" => (Op::FToS, -(2f64.powi(31)), 2f64.powi(31)),
                "v_cvt_u32_f32" => (Op::FToU, 0.0, 2f64.powi(32)),
                _ => continue,
            };
            let test = IoTest::with_wave(
                &code,
                32,
                float_programs::LANES as u32,
                float_programs::WORDS,
            );
            let lowered = lower_run(
                &test.run,
                &[],
                [float_programs::LANES as u32, 1, 1],
                0,
                |f| {
                    let raw = f
                        .values
                        .iter()
                        .position(|d| d.block.is_some() && d.op == Op::Bitcast && d.ty == Type::F32)
                        .expect("the input is bitcast to f32");
                    let conversion = f
                        .values
                        .iter_mut()
                        .find(|d| d.block.is_some() && d.op == convert)
                        .expect("the program converts");
                    conversion.args[0] = Value(raw as u32);
                },
            );
            for edge in float_programs::EDGES {
                let input = vec![edge; float_programs::WORDS];
                let bound = buffers(&lowered, &input, float_programs::WORDS);
                let Some(run) = run_float(device, &lowered, &bound) else {
                    break;
                };
                let x = f64::from(f32::from_bits(edge)).trunc();
                let fits = x >= lo && x < hi;
                let want = if fits { 0 } else { status::UNDEFINED };
                assert_eq!(run.status, want, "device {device}: {name} of {edge:#010x}");
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the conversions");
}

/// Eight wave32 waves (or four wave64 ones) of a workgroup add 1 with
/// `ds_add_rtn_u32` to LDS dword 0 (lanes whose bit 5 is clear) or 1, then
/// read it after `s_barrier`. A wave's update of a dword is one atomic step,
/// as on the device and in the interpreter: each run of 32 lanes gets a
/// contiguous run of old values, in lane order, the runs of a dword in some
/// order, and nothing is lost. A wave64 updates both dwords, the second for
/// a group led by lane 32. Repeated, since a lost or interleaved update would
/// show only as a race.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn lds_atomics_are_one_step_per_wave() {
    const GROUP: usize = 256;
    let mut code = vec![
        vop2(0x16, 4, inline_u32(3), 0), // v_lshrrev_b32 v4, 3, v0
        vop2(0x1B, 4, inline_u32(4), 4), // v_and_b32 v4, 4, v4
        vop1(OP_V_MOV_B32, 5, inline_u32(1)),
    ];
    code.extend(ds(0x20, 3, 4, 5, 0, 0, 0)); // ds_add_rtn_u32 v3, v4, v5
    code.push(sopp(0x0A, 0)); // s_barrier
    code.extend(ds(0x36, 6, 4, 0, 0, 0, 0)); // ds_read_b32 v6, v4
    code.push(vop2(0x1A, 6, inline_u32(16), 6)); // v_lshlrev_b32 v6, 16, v6
    code.push(vop2(0x1C, 3, vgpr(3), 6)); // v_or_b32 v3, v3, v6
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let test = IoTest::with_wave(&code, wave, GROUP as u32, GROUP);
            let lowered = lower_run(&test.run, &[], [GROUP as u32, 1, 1], 8, |_| {});
            for _ in 0..20 {
                let bound = buffers(&lowered, &[], GROUP);
                let Some(run) = run(device, &lowered, &bound) else {
                    println!("device {device}: wave{wave} skipped");
                    break;
                };
                assert_eq!(run.status, 0, "device {device} wave{wave}");
                let out = &output(&lowered, &run)[..GROUP];
                let half = GROUP as u32 / 2;
                assert!(out.iter().all(|&w| w >> 16 == half), "{out:x?}");
                let mut bases = [Vec::new(), Vec::new()];
                for (k, lanes) in out.chunks(32).enumerate() {
                    let base = lanes[0] & 0xFFFF;
                    for (t, &w) in lanes.iter().enumerate() {
                        assert_eq!(w & 0xFFFF, base + t as u32, "device {device} wave{wave}");
                    }
                    bases[k % 2].push(base);
                }
                for mut dword in bases {
                    dword.sort_unstable();
                    let runs: Vec<u32> = (0..half).step_by(32).collect();
                    assert_eq!(dword, runs, "device {device} wave{wave}");
                }
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the workgroup");
}

/// A DS instruction is a wavefront-wide LDS operation in one global order.
/// Every wave adds the same amount to each of two dwords, so the number of
/// preceding waves must agree at both, even when their lane-address orders
/// differ. Independent per-dword atomicity alone does not preserve this.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn lds_atomic_address_groups_preserve_one_wave_order() {
    const GROUP: usize = 256;
    let mut code = int_programs::prologue();
    code.push(vop1(OP_V_MOV_B32, 5, inline_u32(1)));
    code.extend(ds(0x20, 3, 2, 5, 0, 0, 0)); // ds_add_rtn_u32 v3, v2, v5
    code.push(sopp(0x0A, 0)); // s_barrier
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    let check = |out: &[u32], wave: usize| {
        for (i, lanes) in out[..GROUP].chunks(wave).enumerate() {
            let half = wave / 2;
            assert_eq!(
                lanes[0], lanes[half],
                "wave {i}: different predecessor counts across addresses: {lanes:?}"
            );
            for group in lanes.chunks(half) {
                for (lane, &old) in group.iter().enumerate() {
                    assert_eq!(old, group[0] + lane as u32);
                }
            }
        }
    };
    let mut ran = 0;
    for wave in [32, 64] {
        let input: Vec<u32> = (0..GROUP)
            .map(|t| 4 * (((t % wave >= wave / 2) as u32) ^ ((t / wave % 2) as u32)))
            .collect();
        let test = IoTest::with_wave(&code, wave as u32, GROUP as u32, GROUP);
        check(&test.run_workgroup(&input).unwrap(), wave);
        let lowered = lower_run(&test.run, &[], [GROUP as u32, 1, 1], 8, |_| {});
        for device in 0..devices() {
            for _ in 0..20 {
                let bound = buffers(&lowered, &input, GROUP);
                let Some(run) = run(device, &lowered, &bound) else {
                    println!("device {device}: wave{wave} skipped");
                    break;
                };
                assert_eq!(run.status, 0, "device {device} wave{wave}");
                check(&output(&lowered, &run), wave);
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the workgroup");
}

/// Each ordered phase retains the result of its own wave's turn: append
/// consumes one wave's active-lane count, then consume returns that space.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn ordered_lds_appends_keep_each_waves_result() {
    const GROUP: usize = 256;
    let mut code = vec![];
    code.extend(ds(0x3E, 3, 0, 0, 0, 0, 0)); // ds_append v3, counter0
    code.extend(ds(0x3D, 4, 0, 0, 0, 0, 0)); // ds_consume v4, counter0
    code.push(vop2(0x1A, 4, inline_u32(16), 4));
    code.push(vop2(0x1C, 3, vgpr(3), 4));
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    let mut ran = 0;
    for wave in [32, 64] {
        let test = IoTest::with_wave(&code, wave, GROUP as u32, GROUP);
        let lowered = lower_run(&test.run, &[], [GROUP as u32, 1, 1], 4, |_| {});
        let expected: Vec<u32> = (0..GROUP as u32)
            .map(|t| {
                let earlier = t / wave * wave;
                earlier | ((GROUP as u32 - earlier) << 16)
            })
            .collect();
        for device in 0..devices() {
            let bound = buffers(&lowered, &[], GROUP);
            let Some(run) = run(device, &lowered, &bound) else {
                println!("device {device}: wave{wave} skipped");
                continue;
            };
            assert_eq!(run.status, 0, "device {device} wave{wave}");
            assert_eq!(output(&lowered, &run), expected);
            ran += 1;
        }
    }
    assert!(ran > 0, "no device ran the workgroup");
}

/// The guest vertex and pixel pair draws a triangle on the device, and each
/// pixel it writes matches the interpreter run with the barycentrics and
/// fragment coordinate the device gave that pixel: the perspective and linear
/// interpolations, raw attribute parameters, barycentrics and coordinate,
/// bit for bit. Coverage and kills are checked against the triangle and the
/// kill boundary, computed on the CPU, with a margin around both edges.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn guest_triangles_match_the_interpreter() {
    use nw_shader::ssa::Stage;
    use nw_shader::testing::graphics_programs as g;
    use nw_vulkan::guest::{TARGET_EXTENT, run_graphics};

    let clear = [0xDEAD_BEEF; 4];
    let extent = TARGET_EXTENT as usize;
    // Window coordinates and 1/w of each vertex: the viewport maps NDC
    // [-1, 1] onto [0, extent] on both axes.
    let window = g::POSITIONS.map(|[x, y, _, w]| {
        let half = extent as f64 / 2.0;
        let (x, y, w) = (f64::from(x), f64::from(y), f64::from(w));
        ((x / w + 1.0) * half, (y / w + 1.0) * half, 1.0 / w)
    });
    // Screen-space barycentrics of a point, and the perspective i and j.
    let barycentrics = |px: f64, py: f64| {
        let [(x0, y0, _), (x1, y1, _), (x2, y2, _)] = window;
        let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
        let b1 = ((px - x0) * (y2 - y0) - (x2 - x0) * (py - y0)) / area;
        let b2 = ((x1 - x0) * (py - y0) - (px - x0) * (y1 - y0)) / area;
        let b = [1.0 - b1 - b2, b1, b2];
        let weighted: Vec<f64> = (0..3).map(|k| b[k] * window[k].2).collect();
        let sum: f64 = weighted.iter().sum();
        (b, [weighted[1] / sum, weighted[2] / sum])
    };
    let margin = 0.03;
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let vertex = g::module(wave, Stage::Vertex).unwrap();
            let pixel = g::module(wave, Stage::Pixel).unwrap();
            let run = match run_graphics(device, &vertex, &pixel, clear) {
                Ok(run) => run,
                Err(Error::UnsupportedWave | Error::UnsupportedDevice) => {
                    eprintln!("device {device}: wave{wave} skipped");
                    continue;
                }
                Err(error) => panic!("device {device}: {error:?}"),
            };
            assert!(run.messages.is_empty(), "{:?}", run.messages);
            // Each quad is a guest wave, whatever subgroup size the driver
            // picks.
            assert_eq!(run.status, [0, 0], "device {device} wave{wave}");
            let f = g::compile(wave, Stage::Vertex).unwrap();
            let params = g::run_vertex(&f).unwrap()[1]
                .lanes
                .iter()
                .map(|&(words, _)| words)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let [colors, coordinates, rest] = &run.targets[..] else {
                panic!("three targets");
            };
            let mut written = Vec::new();
            let (mut inside, mut killed) = (0, 0);
            for y in 0..extent {
                for x in 0..extent {
                    let at = y * extent + x;
                    let wrote = rest[at] != clear;
                    let (b, [i, j]) = barycentrics(x as f64 + 0.5, y as f64 + 0.5);
                    let min = b.iter().copied().fold(f64::INFINITY, f64::min);
                    let clearly_in = min > margin && i < f64::from(g::KILL_I) - margin;
                    let clearly_out = min < -margin || i > f64::from(g::KILL_I) + margin;
                    assert!(
                        !(clearly_in && !wrote),
                        "device {device} wave{wave}: ({x}, {y}) not written"
                    );
                    assert!(
                        !(clearly_out && wrote),
                        "device {device} wave{wave}: ({x}, {y}) written"
                    );
                    inside += usize::from(min > margin);
                    killed += usize::from(min > margin && !wrote);
                    if !wrote {
                        assert_eq!([colors[at], coordinates[at]], [clear; 2], "({x}, {y})");
                    } else {
                        // The device's perspective and linear i and j are that
                        // pixel's.
                        let cpu = [i, j, b[1], b[2]];
                        for (k, &expected) in cpu.iter().enumerate() {
                            let got = f64::from(f32::from_bits(coordinates[at][k]));
                            assert!(
                                (got - expected).abs() < 0.01,
                                "({x}, {y}): barycentric {k} {got} vs {expected}"
                            );
                        }
                        assert_eq!(
                            rest[at][..2],
                            [x as f32 + 0.5, y as f32 + 0.5].map(f32::to_bits),
                            "({x}, {y}): fragment coordinate"
                        );
                        written.push(at);
                    }
                }
            }
            assert!(!written.is_empty() && killed > 0 && killed < inside);
            let f = g::compile(wave, Stage::Pixel).unwrap();
            for lanes in written.chunks(wave as usize) {
                let launch: Vec<g::PixelLaunch> = lanes
                    .iter()
                    .map(|&at| {
                        let [i, j, li, lj] = coordinates[at];
                        [i, j, li, lj, rest[at][0], rest[at][1]]
                    })
                    .collect();
                let exports = g::run_pixel(&f, params, &launch).unwrap();
                for (lane, &at) in lanes.iter().enumerate() {
                    let got = [colors[at], coordinates[at], rest[at]];
                    let expected = g::written(&exports, lane);
                    for (k, (got, expected)) in got.into_iter().zip(expected).enumerate() {
                        assert_eq!(
                            Some(got),
                            expected,
                            "device {device} wave{wave} pixel {at} mrt{k}"
                        );
                    }
                }
            }
            ran += 1;
        }
    }
    assert!(ran > 0, "no device drew the guest triangle");
}

/// Whether pixel `(x, y)`'s centre is clearly inside (`Some(true)`) or
/// clearly outside (`Some(false)`) the triangle of
/// `nw_shader::testing::graphics_programs`, `None` near an edge.
fn triangle_coverage(x: u32, y: u32) -> Option<bool> {
    use nw_shader::testing::graphics_programs::POSITIONS;
    let half = f64::from(nw_vulkan::guest::TARGET_EXTENT) / 2.0;
    let window = POSITIONS.map(|[x, y, _, w]| {
        let (x, y, w) = (f64::from(x), f64::from(y), f64::from(w));
        ((x / w + 1.0) * half, (y / w + 1.0) * half)
    });
    let [(x0, y0), (x1, y1), (x2, y2)] = window;
    let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
    let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
    let b1 = ((px - x0) * (y2 - y0) - (x2 - x0) * (py - y0)) / area;
    let b2 = ((x1 - x0) * (py - y0) - (px - x0) * (y1 - y0)) / area;
    let min = (1.0 - b1 - b2).min(b1).min(b2);
    let margin = 0.03;
    if min > margin {
        Some(true)
    } else if min < -margin {
        Some(false)
    } else {
        None
    }
}

/// Quad-wave pixel modules (#8 WP4b) draw the triangle: each 2x2 quad is a
/// guest wave of four lanes, helpers included. For every quad the device
/// launched, its live pixels are the ones it wrote (checked against the
/// triangle away from its edges), and each written pixel matches the
/// interpreter's four-lane run of that quad, with the others as helpers,
/// word for word: whole-quad mode and quad reads, ballots and their
/// counts, lane reads, a quad-divergent branch and loop, a waterfall loop
/// and a spill. The read of lane 5 gives the interpreter's 0 with
/// `ABSENT_LANE` in the pixel status; every other run reports status 0.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn quad_waves_match_the_interpreter_per_quad() {
    use nw_shader::ssa::Stage;
    use nw_shader::testing::{graphics_programs as g, quad_waves as q};
    use nw_vulkan::guest::{TARGET_EXTENT, run_graphics};

    let clear = [0xDEAD_BEEF; 4];
    let extent = TARGET_EXTENT;
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let vertex = g::module(wave, Stage::Vertex).unwrap();
            for program in q::all() {
                let name = format!("device {device} {} wave{wave}", program.name);
                let pixel = q::module(&program, wave).unwrap();
                let run = match run_graphics(device, &vertex, &pixel, clear) {
                    Ok(run) => run,
                    Err(Error::UnsupportedWave | Error::UnsupportedDevice) => {
                        eprintln!("{name}: skipped");
                        continue;
                    }
                    Err(error) => panic!("{name}: {error:?}"),
                };
                assert!(run.messages.is_empty(), "{name}: {:?}", run.messages);
                assert_eq!(run.status, [0, program.status], "{name}");
                let f = q::compile(&program, wave).unwrap();
                let target = &run.targets[0];
                let at = |x: u32, y: u32| (y * extent + x) as usize;
                let written = |x: u32, y: u32| target[at(x, y)] != clear;
                let killed = |x: u32, y: u32| program.killed & 1 << ((x & 1) + 2 * (y & 1)) != 0;
                for y in 0..extent {
                    for x in 0..extent {
                        if let Some(inside) = triangle_coverage(x, y) {
                            let writes = inside && !killed(x, y);
                            assert_eq!(written(x, y), writes, "{name}: ({x}, {y})");
                        }
                    }
                }
                let (mut quads, mut partial) = (0, 0);
                for y in (0..extent).step_by(2) {
                    for x in (0..extent).step_by(2) {
                        // A killed pixel computes as a helper does: its live
                        // bit is cleared before any result depends on it.
                        let helpers: [bool; 4] = std::array::from_fn(|k| {
                            let (px, py) = q::pixel(x, y, k as u32);
                            !written(px, py) || killed(px, py)
                        });
                        if helpers.iter().all(|&h| h) {
                            continue;
                        }
                        quads += 1;
                        partial += usize::from(helpers.iter().any(|&h| h));
                        let expected = q::run_quad(&f, x, y, helpers)
                            .unwrap_or_else(|e| panic!("{name}: quad ({x}, {y}): {e}"));
                        for (k, expected) in expected.iter().enumerate() {
                            let (px, py) = q::pixel(x, y, k as u32);
                            let got = written(px, py).then(|| target[at(px, py)]);
                            assert_eq!(
                                got, *expected,
                                "{name}: quad ({x}, {y}) helpers {helpers:?} lane {k}"
                            );
                        }
                    }
                }
                assert!(
                    quads > 100 && partial > 10,
                    "{name}: {quads} quads, {partial} partial"
                );
                eprintln!("{name}: {quads} quads, {partial} with helpers");
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the quad programs");
}

/// Lane-wave vertex modules (#8 WP4a) draw the plain triangle: the
/// passthrough NGG program and the probes (optimised, and unoptimised so the
/// emitter lowers the lane operations itself) give the plain vertex
/// program's targets word for word with status 0. The read of a lane the
/// wave does not have gives them too, with `ABSENT_LANE` in the vertex
/// status only. A read of lane 64 is masked to the wave, as on the guest, so
/// it reads lane 0, the vertex's own index: the targets differ and the
/// status is 0. None of them needs vertex-stage subgroup support.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn vertex_waves_draw_the_plain_triangle() {
    use nw_shader::spirv::status;
    use nw_shader::ssa::Stage;
    use nw_shader::testing::{graphics_programs as g, vertex_waves as w};
    use nw_vulkan::guest::run_graphics;

    let clear = [0xDEAD_BEEF; 4];
    let pixel = g::module(64, Stage::Pixel).unwrap();
    let plain = g::module(64, Stage::Vertex).unwrap();
    // (name, vertex module, vertex status, whether the targets are the
    // plain program's).
    let mut cases = vec![(
        "ngg-passthrough".to_string(),
        w::module(&w::passthrough(), &w::passthrough_options()).unwrap(),
        0,
        true,
    )];
    for wave in [32, 64] {
        for optimize in [true, false] {
            let module = w::module(&w::lane_probes(), &w::probe_options(wave, optimize)).unwrap();
            cases.push((format!("probes-wave{wave}-{optimize}"), module, 0, true));
        }
        let module = w::module(&w::absent_lane(), &w::vertex_options(wave)).unwrap();
        cases.push((
            format!("absent-lane-wave{wave}"),
            module,
            status::ABSENT_LANE,
            true,
        ));
        let module = w::module(&w::read_lane(64), &w::vertex_options(wave)).unwrap();
        cases.push((format!("lane-64-masked-wave{wave}"), module, 0, false));
    }
    let mut ran = 0;
    for device in 0..devices() {
        let reference = match run_graphics(device, &plain, &pixel, clear) {
            Ok(run) => run,
            Err(Error::UnsupportedWave | Error::UnsupportedDevice) => {
                eprintln!("device {device}: skipped");
                continue;
            }
            Err(error) => panic!("device {device}: {error:?}"),
        };
        assert!(reference.messages.is_empty(), "{:?}", reference.messages);
        assert_eq!(reference.status, [0, 0], "device {device}");
        for (name, vertex, vertex_status, same) in &cases {
            let run = run_graphics(device, vertex, &pixel, clear)
                .unwrap_or_else(|error| panic!("device {device} {name}: {error:?}"));
            assert!(run.messages.is_empty(), "{name}: {:?}", run.messages);
            assert_eq!(run.status, [*vertex_status, 0], "device {device} {name}");
            assert_eq!(
                run.targets == reference.targets,
                *same,
                "device {device} {name}: targets compared with the plain vertex program's"
            );
        }
        ran += 1;
    }
    assert!(ran > 0, "no device drew the triangle");
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn guest_pixel_paths_with_invalid_export_completion_report_failure() {
    use nw_shader::{
        ssa::{ExportAttr, ICmp, Merge, Stage, SystemValue, Terminator},
        testing::{compile_planned, graphics_programs},
        translate::TranslateOptions,
    };
    use nw_vulkan::guest::{TARGET_EXTENT, run_graphics};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Path {
        MissingVm,
        MissingDone,
        EarlyDone,
    }

    let mut ran = 0;
    for wave in [32, 64] {
        let vertex = graphics_programs::module(wave, Stage::Vertex).unwrap();
        let address = graphics_programs::CODE_ADDRESS;
        let options = TranslateOptions::with_user_data(wave, Stage::Pixel, 0);
        let (_, plan) = compile_planned(&[S_ENDPGM], address, &options).unwrap();
        for path in [Path::MissingVm, Path::MissingDone, Path::EarlyDone] {
            let mut f = Function::new(wave, Stage::Pixel, address);
            // Built by hand with EXEC constant; it has no lane operation, and
            // helpers export nothing, so its helpers are never observed.
            f.live_pixel_exec = true;
            let entry = f.new_block();
            let send = f.new_block();
            let finish = f.new_block();
            f.order = vec![entry, send, finish];
            let color = f.const_u32(1);
            let exec = f.const_bool(true);
            let export = |f: &mut Function, block, target, done, valid_mask| {
                f.append(
                    block,
                    Op::Export(ExportAttr {
                        target,
                        enable: if target == 0 { 0xF } else { 0 },
                        compressed: false,
                        done,
                        valid_mask,
                    }),
                    Type::VOID,
                    vec![color, color, color, color, exec],
                );
            };
            export(
                &mut f,
                entry,
                0,
                path == Path::EarlyDone,
                path != Path::MissingVm,
            );

            // FragCoord.x is positive here, so comparing its f32 encoding
            // splits the triangle at the viewport midpoint.
            let x = f.append(
                entry,
                Op::SystemValue(SystemValue::FragCoord(0)),
                Type::U32,
                vec![],
            );
            let midpoint = f.const_u32((TARGET_EXTENT as f32 * 0.5).to_bits());
            let send_export = f.append(entry, Op::ICmp(ICmp::ULt), Type::BOOL, vec![x, midpoint]);
            f.block_mut(entry).merge = Merge::Selection { merge: finish };
            f.block_mut(entry).term = Terminator::CondBranch {
                cond: send_export,
                then_block: send,
                else_block: finish,
            };

            export(
                &mut f,
                send,
                9,
                path == Path::MissingDone,
                path == Path::MissingVm,
            );
            f.block_mut(send).term = Terminator::Branch(finish);
            if path == Path::MissingVm {
                export(&mut f, finish, 9, true, false);
            }
            f.block_mut(finish).term = Terminator::Return;
            let preds = f.compute_preds();
            for (block, preds) in f.blocks.iter_mut().zip(preds) {
                block.preds = preds;
            }
            let pixel = spirv::emit_pixel(&f, &plan).unwrap();
            for device in 0..devices() {
                let run = match run_graphics(device, &vertex, &pixel, [0; 4]) {
                    Ok(run) => run,
                    Err(Error::UnsupportedWave | Error::UnsupportedDevice) => continue,
                    Err(error) => panic!("device {device}: {error:?}"),
                };
                assert!(run.messages.is_empty(), "{:?}", run.messages);
                if run.status.iter().any(|&s| s & status::WAVE_LAYOUT != 0) {
                    continue;
                }
                assert_eq!(
                    run.status,
                    [0, status::UNDEFINED],
                    "device {device} wave{wave}: {path:?}"
                );
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device drew the guest triangle");
}

/// `v_fma_f32` over `float_programs::fma_inputs` in IEEE mode, against the
/// interpreter bit for bit, NaN payloads included (the translator's guest NaN
/// rules), and against the CPU's correctly rounded `f32::mul_add` wherever no
/// operand is a NaN. `UnsupportedDevice` fails; only an unsupported wave skips.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn fused_multiply_add_matches_native_oracle() {
    const N: usize = 1024;
    let triples = float_programs::fma_inputs();
    let mode = float_programs::mode("ieee");
    let test = |wave| {
        IoTest::with_wave(&float_programs::fma_program(), wave, N as u32, 3 * N)
            .with_float_mode(mode)
    };
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            let test = test(wave);
            let lowered = lower_run(&test.run, &[], [N as u32, 1, 1], 0, |_| {});
            let mut checked = 0;
            for batch in triples.chunks(3 * N) {
                let mut input = batch.to_vec();
                input.resize(3 * N, 0);
                let bound = buffers(&lowered, &input, 3 * N);
                let Some(run) = run(device, &lowered, &bound) else {
                    eprintln!("device {device}: v_fma_f32 wave{wave} unsupported wave");
                    break;
                };
                assert_eq!(run.status, 0, "wave{wave}");
                let out = output(&lowered, &run);
                let expected = test.run_workgroup(&input).unwrap();
                for (lane, &[a, b, c]) in batch.as_chunks::<3>().0.iter().enumerate() {
                    let [af, bf, cf] = [a, b, c].map(f32::from_bits);
                    let native = af.mul_add(bf, cf);
                    let want = expected[lane];
                    if !(af.is_nan() || bf.is_nan() || cf.is_nan()) {
                        let interp = f32::from_bits(want);
                        assert!(
                            if native.is_nan() {
                                interp.is_nan()
                            } else {
                                want == native.to_bits()
                            },
                            "interpreter ({a:#010x}, {b:#010x}, {c:#010x}): {want:#010x}"
                        );
                    }
                    assert_eq!(
                        out[lane],
                        want,
                        "device {device} wave{wave} triple {} ({a:#010x}, {b:#010x}, {c:#010x})",
                        checked + lane
                    );
                }
                checked += batch.len() / 3;
            }
            if checked != 0 {
                assert_eq!(checked, triples.len() / 3);
                eprintln!("device {device}: v_fma_f32 wave{wave} checked {checked} triples");
                ran += 1;
            }
        }
    }
    assert!(ran > 0, "no device ran the fma oracle");
}

/// Wave64 workgroups of 96 threads (a full wave and a half-present one),
/// dispatched three times: each thread stores `1000 * WorkgroupId + tid +
/// (s_bcnt1(EXEC) << 20)` at `96 * WorkgroupId + tid`, so the launch values
/// of every group, not only group 0, must be right under the selected
/// lowering (`Paired` on a 32-lane host).
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn wave64_groups_past_the_first_have_their_workgroup_id() {
    const THREADS: u32 = 96;
    const GROUPS: u32 = 3;
    let code = {
        let mut c = vec![sop2(0x26, 20, 8, LITERAL), THREADS]; // s_mul_i32 s20, s8, 96
        c.push(vop2(0x25, 3, 20, 0)); // v_add_nc_u32 v3, s20, v0
        c.extend([sop2(0x26, 21, 8, LITERAL), 1000]); // s_mul_i32 s21, s8, 1000
        c.push(vop2(0x25, 4, 21, 0)); // v_add_nc_u32 v4, s21, v0
        c.push(sop1(0x10, 23, EXEC_LO)); // s_bcnt1_i32_b64 s23, exec
        c.push(sop2(0x1E, 23, 23, inline_u32(20))); // s_lshl_b32 s23, s23, 20
        c.push(vop2(0x25, 4, 23, 4)); // v_add_nc_u32 v4, s23, v4
        c.extend(mubuf(
            OP_BUFFER_STORE_DWORD,
            4,
            3,
            1,
            inline_u32(0),
            0,
            true,
            false,
            false,
        ));
        c.push(S_ENDPGM);
        c
    };
    let words = (GROUPS * THREADS) as usize;
    let mut test = IoTest::with_wave(&code, 64, THREADS, words);
    test.run.workgroup_id_sgprs = 1;
    let lowered = lower_run(&test.run, &[], [THREADS, 1, 1], 0, |_| {});
    let expected: Vec<u32> = (0..GROUPS)
        .flat_map(|g| {
            (0..THREADS).map(move |t| {
                let present = if t < 64 { 64 } else { THREADS - 64 };
                1000 * g + t + (present << 20)
            })
        })
        .collect();
    let mut ran = 0;
    for device in 0..devices() {
        let module = module_for(device, &lowered);
        let lowering = module.interface().wave_lowering;
        let bound = buffers(&lowered, &[], words);
        match run_compute(
            device,
            module,
            &lowered.user_data,
            &lowered.table,
            &bound,
            GROUPS,
        ) {
            Ok(run) => {
                assert!(run.messages.is_empty(), "{:?}", run.messages);
                assert_eq!(run.status, 0, "device {device}");
                assert_eq!(
                    output(&lowered, &run),
                    expected,
                    "device {device} {lowering:?}"
                );
                eprintln!("device {device}: {GROUPS} groups {lowering:?} passed");
                ran += 1;
            }
            Err(Error::UnsupportedWave) => eprintln!("device {device}: wave64 skipped"),
            Err(error) => panic!("device {device}: {error:?}"),
        }
    }
    assert!(ran > 0, "no device ran the wave64 groups");
}

/// Compiles each authored compute and graphics fixture through the module
/// cache, cold (an empty cache) and warm (a hit), then creates and runs its
/// pipeline twice on each device: the compile stages and the driver's
/// pipeline creation time, first and repeated. Each device starts with an
/// empty application Vulkan pipeline cache. The driver's own cache may
/// affect subsequent timings. The
/// compute results must still match the independent expectations. Run with
/// `cargo test -p nw-vulkan --release --locked --test guest -- --ignored
/// --nocapture compile_and_pipeline_creation_report`.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn compile_and_pipeline_creation_report() {
    use nw_shader::module_cache::{Lowered as Cached, Lowering, Measurement, ModuleCache, Served};
    use nw_shader::spirv::status;
    use nw_shader::ssa::Stage;
    use nw_shader::testing::graphics_programs as g;
    use nw_shader::translate::TranslateOptions;
    use nw_vulkan::guest::run_graphics;
    use std::sync::Arc;
    use std::time::Duration;

    /// Cold and warm lookups of `code` at `address`.
    fn compile(
        code: &[u32],
        address: u64,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> (Arc<Cached>, Measurement, Measurement) {
        let size = code.len() as u64 * 4;
        let mem = Memory::new(size as usize);
        let backing = mem.allocate(size as usize).unwrap();
        let range = ByteRange::new(GuestVa(address), size).unwrap();
        let mapping = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
        let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
        mem.write_exact(GuestVa(address), &bytes).unwrap();
        let mut cache = ModuleCache::new();
        let (lowered, cold) = cache
            .module_measured(&mem, mapping, range, options, lowering)
            .unwrap();
        let (_, warm) = cache
            .module_measured(&mem, mapping, range, options, lowering)
            .unwrap();
        assert_eq!((cold.served, warm.served), (Served::Compiled, Served::Hit));
        (lowered, cold, warm)
    }
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let line = |device: usize,
                name: &str,
                cold: &Measurement,
                warm: &Measurement,
                driver: &[Duration]| {
        let words = cold.stages.map_or(0, |s| s.spirv_words);
        eprintln!(
            "device {device} {name:<28} cold {:>8.1} us, warm {:>5.2} us, {words:>6} words, driver {:>9.1} us, repeat {:>9.1} us",
            us(cold.total),
            us(warm.total),
            us(driver[0]),
            us(driver[1]),
        );
    };

    // Like every GPU test, this needs proven validation and fails without a
    // device; a device that can't run a fixture is a typed skip below.
    let mut ran = 0;
    for device in 0..devices() {
        for wave in [32, 64] {
            for program in int_programs::all(wave) {
                let test = program.io_test(wave).run;
                let name = format!("{} wave{wave}", program.name);
                let Some(mode) = device_waves()[device].as_ref().and_then(|profile| {
                    wave::select(Stage::Compute, wave, program.lanes as u32, profile).ok()
                }) else {
                    eprintln!(
                        "device {device}: {name} skipped: {:?}",
                        Error::UnsupportedWave
                    );
                    continue;
                };
                let lowering = Lowering::Compute {
                    local_size: [program.lanes as u32, 1, 1],
                    lds_bytes: program.lds_bytes,
                    wave: mode,
                };
                let (cached, cold, warm) =
                    compile(&test.code, test.code_address, &test.options(true), lowering);
                let lowered = bind(
                    cached.module.clone(),
                    None,
                    &cached.plan,
                    test.user_data.clone(),
                    &program.constants,
                );
                let bound = buffers(&lowered, &program.input, program.lanes);
                let driver: Result<Vec<Duration>, Error> = (0..2)
                    .map(|_| {
                        run_compute(
                            device,
                            &lowered.module,
                            &lowered.user_data,
                            &lowered.table,
                            &bound,
                            1,
                        )
                        .map(|run| {
                            assert!(run.messages.is_empty(), "{:?}", run.messages);
                            assert_eq!(run.status, 0, "{name}");
                            assert_eq!(output(&lowered, &run), program.expected, "{name}");
                            assert!(run.pipeline > Duration::ZERO, "{name}");
                            run.pipeline
                        })
                    })
                    .collect();
                let driver = match driver {
                    Ok(driver) => driver,
                    Err(error @ Error::UnsupportedWave) => {
                        eprintln!("device {device}: {name} skipped: {error:?}");
                        continue;
                    }
                    Err(error) => panic!("device {device}: {name}: {error:?}"),
                };
                line(device, &format!("{name} {mode:?}"), &cold, &warm, &driver);
                ran += 1;
            }
            let modules: Vec<_> = [
                (Stage::Vertex, Lowering::Vertex),
                (Stage::Pixel, Lowering::Pixel),
            ]
            .into_iter()
            .map(|(stage, lowering)| {
                let options = g::options(wave, stage);
                compile(&g::code(wave, stage), g::CODE_ADDRESS, &options, lowering)
            })
            .collect();
            let name = format!("graphics wave{wave}");
            let driver: Result<Vec<Duration>, Error> = (0..2)
                .map(|_| {
                    run_graphics(device, &modules[0].0.module, &modules[1].0.module, [0; 4]).map(
                        |run| {
                            assert!(run.messages.is_empty(), "{:?}", run.messages);
                            assert!(run.status.iter().all(|&s| s & !status::WAVE_LAYOUT == 0));
                            assert!(run.pipeline > Duration::ZERO, "{name}");
                            run.pipeline
                        },
                    )
                })
                .collect();
            let driver = match driver {
                Ok(driver) => driver,
                Err(error @ (Error::UnsupportedWave | Error::UnsupportedDevice)) => {
                    eprintln!("device {device}: {name} skipped: {error:?}");
                    continue;
                }
                Err(error) => panic!("device {device}: {error:?}"),
            };
            for ((_, cold, warm), stage) in modules.iter().zip(["vertex", "pixel"]) {
                line(device, &format!("{name} {stage}"), cold, warm, &driver);
            }
            ran += 1;
        }
    }
    assert!(ran > 0, "no device created a pipeline");
}

/// `DISPATCHES` dispatches of one lowered program, each with its own input,
/// output and control record, and the interpreter's output for each.
fn batch(wave: u32, dispatches: usize) -> (Lowered, Vec<Dispatch>, Vec<Vec<u32>>) {
    let program = int_programs::int_ops(wave);
    let lowered = lower_program(&program, wave, [program.lanes as u32, 1, 1]);
    let test = program.io_test(wave);
    let mut seed = 0x2545_F491u32;
    let mut expected = Vec::with_capacity(dispatches);
    let list = (0..dispatches)
        .map(|_| {
            let input: Vec<u32> = (0..program.input.len())
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed
                })
                .collect();
            expected.push(test.run_workgroup(&input).unwrap());
            Dispatch {
                user_data: lowered.user_data.clone(),
                table: lowered.table.clone(),
                buffers: buffers(&lowered, &input, program.lanes),
            }
        })
        .collect();
    (lowered, list, expected)
}

#[test]
fn batch_inputs_are_checked_before_any_device_work() {
    // Each rejection happens before a Vulkan loader or device is touched, so
    // this runs without one.
    let (lowered, list, _) = batch(32, 2);
    let reject = |dispatches: &[Dispatch], groups, records, per_submit| {
        run_compute_batch(0, &lowered.module, dispatches, groups, records, per_submit).unwrap_err()
    };
    assert_eq!(reject(&[], 1, 4, 1), Error::GuestInterface);
    assert_eq!(reject(&list, 0, 4, 1), Error::GuestInterface);
    assert_eq!(reject(&list, 1, 0, 1), Error::GuestInterface);
    assert_eq!(reject(&list, 1, MAX_RECORDS + 1, 1), Error::GuestInterface);
    assert_eq!(reject(&list, 1, 4, 0), Error::GuestInterface);
    // A submission's records must all fit the ring at once.
    assert_eq!(reject(&list, 1, 4, 5), Error::GuestInterface);
    // Bindings of one dispatch may not alias: each is a separate range.
    let mut aliased = list.clone();
    let input = aliased[0].buffers[0].clone();
    aliased[0].buffers[1] = input;
    assert_eq!(reject(&aliased, 1, 4, 1), Error::GuestInterface);

    let vertex = nw_shader::testing::graphics_programs::module(32, Stage::Vertex).unwrap();
    assert_eq!(
        run_compute(usize::MAX, &vertex, &[], &ResolvedTable::empty(), &[], 1).unwrap_err(),
        Error::GuestInterface,
    );
    let empty = Dispatch {
        user_data: Vec::new(),
        table: ResolvedTable::empty(),
        buffers: Vec::new(),
    };
    assert_eq!(
        run_compute_batch(usize::MAX, &vertex, &[empty], 1, 1, 1).unwrap_err(),
        Error::GuestInterface,
    );
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn batched_dispatches_rebind_through_the_descriptor_ring() {
    // 16 records for 256 dispatches, 4 per submission: every record is
    // reused 15 times, each only after the submission that used it retired.
    // Every third dispatch binds its output 4 KiB away from the base its V#
    // names, so its status must be `BINDING_BASE` and its output untouched:
    // a status read from the wrong record, or before it retired, differs.
    const DISPATCHES: usize = 256;
    const RECORDS: usize = 16;
    const PER_SUBMIT: usize = 4;
    let (mut ran, mut paired) = (0, 0);
    for (device, wave) in (0..devices()).flat_map(|device| [32, 64].map(|wave| (device, wave))) {
        let (lowered, mut list, expected) = batch(wave, DISPATCHES);
        let module = module_for(device, &lowered);
        let mode = module.interface().wave_lowering;
        let out = lowered
            .bases
            .iter()
            .position(|&b| b == OUTPUT_BASE)
            .unwrap();
        let moved = |k: usize| k % 3 == 1;
        for (k, dispatch) in list.iter_mut().enumerate() {
            if moved(k) {
                dispatch.buffers[out].base += 0x1000;
            }
        }
        let run = match run_compute_batch(device, module, &list, 1, RECORDS, PER_SUBMIT) {
            Ok(run) => run,
            Err(Error::UnsupportedWave) => {
                assert_ne!(mode, Some(WaveLowering::Paired), "device {device}");
                eprintln!("device {device}: skipped, cannot run wave{wave}");
                continue;
            }
            Err(Error::UnsupportedBinding(rejection)) => {
                eprintln!("device {device}: wave{wave} skipped, {rejection}");
                continue;
            }
            Err(error) => panic!("device {device}: {error:?}"),
        };
        assert!(run.messages.is_empty(), "{:?}", run.messages);
        for (k, expected) in expected.iter().enumerate() {
            let (status, expected) = if moved(k) {
                (status::BINDING_BASE, &list[k].buffers[out].words)
            } else {
                (0, expected)
            };
            assert_eq!(run.status[k], status, "device {device}: dispatch {k}");
            assert_eq!(
                &run.buffers[k][out], expected,
                "device {device}: dispatch {k}"
            );
        }
        let bindings = 1 + lowered.bases.len() as u64;
        assert_eq!(
            RingStats {
                waits: 0,
                ..run.stats
            },
            RingStats {
                records: RECORDS,
                submissions: (DISPATCHES / PER_SUBMIT) as u64,
                waits: 0,
                reused: (DISPATCHES - RECORDS) as u64,
                descriptor_writes: DISPATCHES as u64 * bindings,
            }
        );
        // The ring only frees records by waiting, so a full ring waited.
        assert!(run.stats.waits > 0);
        eprintln!(
            "device {device} wave{wave} {mode:?} {:?}: {:?}",
            run.profile.api, run.stats
        );
        ran += 1;
        paired += usize::from(mode == Some(WaveLowering::Paired));
    }
    assert!(ran > 0, "no device ran the batch");
    if paired == 0 {
        eprintln!("no descriptor-buffer device selected Paired");
    }
}
