// SPDX-License-Identifier: GPL-2.0-only

//! SPIR-V lowering: structure and rejection tests run everywhere; validation
//! with `spirv-val` is ignored by default because it needs the Vulkan SDK.

use nw_shader::{
    decode_blob,
    interp::Machine,
    resources::{ShaderResourcePlan, ShaderStage},
    spirv::{self, Error, Module},
    ssa::{Function, Op, Stage, Type},
    testing::{
        INPUT_BASE, IoTest, OUTPUT_BASE,
        asm::*,
        compile_planned, float_programs, graphics_programs,
        int_programs::{self, IntProgram},
        paired_waves, partial_waves,
    },
    translate::TranslateOptions,
    wave::WaveLowering,
};
use std::path::PathBuf;
use std::process::Command;

const LOCAL: [u32; 3] = [int_programs::LANES as u32, 1, 1];

fn compile(code: &[u32], wave: u32) -> (Function, ShaderResourcePlan) {
    compile_test(&IoTest::with_wave(code, wave, wave, int_programs::LANES))
}

/// The function and resource plan of `test`'s program.
fn compile_test(test: &IoTest) -> (Function, ShaderResourcePlan) {
    let wave = test.run.wave_size;
    let function = test.run.compile(true).unwrap();
    let bytes: Vec<u8> = test.run.code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let program = decode_blob(&bytes, test.run.code_address).unwrap();
    let user = test.run.user_data.len() as u32;
    let plan =
        ShaderResourcePlan::extract(program, ShaderStage::Compute, 0, 0, user, None, wave).unwrap();
    (function, plan)
}

fn lower(code: &[u32], wave: u32, lds_bytes: u32) -> Result<Module, Error> {
    let (function, plan) = compile(code, wave);
    spirv::emit_compute(&function, &plan, LOCAL, lds_bytes)
}

/// Lowers a fixture at `wave`, with a workgroup of its invocations.
fn lower_program(program: &IntProgram, wave: u32) -> Module {
    let (function, plan) = compile_test(&program.io_test(wave));
    let local = [program.lanes as u32, 1, 1];
    spirv::emit_compute(&function, &plan, local, program.lds_bytes).unwrap()
}

#[test]
fn fixtures_match_their_independent_expectations_in_the_interpreter() {
    // A device runs each program's lanes as one workgroup: one wave, or two
    // wave32 waves, which the interpreter runs as a group sharing memory.
    for wave in [32, 64] {
        for program in int_programs::all(wave) {
            assert_eq!(
                program.io_test(wave).run_workgroup(&program.input).unwrap(),
                program.expected,
                "{} wave{wave}",
                program.name
            );
        }
    }
}

#[test]
fn modules_have_a_valid_header_and_interface() {
    for wave in [32, 64] {
        for program in int_programs::all(wave) {
            let module = lower_program(&program, wave);
            let w = module.words();
            assert_eq!(w[0], 0x0723_0203);
            assert_eq!(w[1], 0x0001_0600);
            assert!(w[3] > 1, "id bound");
            // Every instruction's word count stays inside the module.
            let mut at = 5;
            while at < w.len() {
                let count = (w[at] >> 16) as usize;
                assert!(count > 0, "{} wave{wave}", program.name);
                at += count;
            }
            assert_eq!(at, w.len());
            let i = module.interface();
            assert_eq!(i.wave_size, wave);
            let user = program.io_test(wave).run.user_data.len() as u32;
            assert_eq!(i.user_data_words, user, "{}", program.name);
            // Input and output, plus the constants' three V#s.
            let constants = !program.constants.is_empty();
            assert_eq!(i.buffers, if constants { 5 } else { 2 }, "{}", program.name);
            // Only scalar loads the host performs read the table.
            assert_eq!(i.table_words > 0, constants, "{}", program.name);
            let words = 1 + user + 2 * i.buffers + i.table_words;
            assert_eq!(i.control_words(), words);
        }
    }
}

#[test]
fn inexact_floats_and_other_stages_are_rejected() {
    // Vulkan rounds these within some ULPs, not exactly as `interp` does.
    for op in [0x25, 0x2A, 0x33] {
        // v_exp_f32, v_rcp_f32, v_sqrt_f32 v3, v2
        let mut code = int_programs::prologue();
        code.push(vop1(op, 3, vgpr(2)));
        code.extend(int_programs::store(3));
        code.push(S_ENDPGM);
        assert!(matches!(
            lower(&code, 32, 0),
            Err(Error::Unsupported { .. })
        ));
    }

    let program = int_programs::if_else(32);
    let (mut function, plan) = compile(&program.code, 32);
    for local in [[0, 1, 1], [1025, 1, 1], [32, 32, 2], [u32::MAX, 2, 1]] {
        assert_eq!(
            spirv::emit_compute(&function, &plan, local, 0).unwrap_err(),
            Error::LocalSize
        );
    }
    function.stage = nw_shader::ssa::Stage::Pixel;
    assert!(matches!(
        spirv::emit_compute(&function, &plan, LOCAL, 0),
        Err(Error::Stage(_))
    ));
}

#[test]
fn accesses_without_a_dense_buffer_binding_are_rejected() {
    let program = int_programs::if_else(32);
    let (function, mut plan) = compile(&program.code, 32);
    plan.info.buffers.truncate(1);
    assert!(matches!(
        spirv::emit_compute(&function, &plan, LOCAL, 0),
        Err(Error::Unplanned { .. })
    ));
}

const S_BARRIER: u32 = 0x0A;

/// s20 counts to 3 in a uniform loop.
fn counted_loop(code: &mut Vec<u32>) {
    code.push(s_mov_b32(20, inline_u32(0)));
    let start = code.len();
    code.push(sop2(0x00, 20, 20, inline_u32(1))); // s_add_u32 s20, s20, 1
    code.push(sopc(0x0A, 20, inline_u32(3))); // s_cmp_lt_u32 s20, 3
    let delta = start as i32 - (code.len() as i32 + 1);
    code.push(branch(SOPP_CBRANCH_SCC1, delta));
}

/// Vulkan leaves a barrier that some invocations never reach undefined, so a
/// barrier an invocation could skip by leaving first is rejected.
#[test]
fn barriers_an_invocation_could_skip_are_rejected() {
    let finish = |mut code: Vec<u32>| {
        code.extend(int_programs::store(2));
        code.push(S_ENDPGM);
        code
    };
    // A loop before the barrier: its iteration bound can end an invocation.
    let mut before = int_programs::prologue();
    counted_loop(&mut before);
    before.push(sopp(S_BARRIER, 0));
    // A barrier inside a loop.
    let mut inside = int_programs::prologue();
    inside.push(s_mov_b32(20, inline_u32(0)));
    let start = inside.len();
    inside.push(sopp(S_BARRIER, 0));
    inside.push(sop2(0x00, 20, 20, inline_u32(1))); // s_add_u32 s20, s20, 1
    inside.push(sopc(0x0A, 20, inline_u32(3))); // s_cmp_lt_u32 s20, 3
    let delta = start as i32 - (inside.len() as i32 + 1);
    inside.push(branch(SOPP_CBRANCH_SCC1, delta));
    // A guest return in an arm before the barrier: one wave may end while
    // another waits.
    let mut early = int_programs::prologue();
    early.push(sopc(0x06, 0, inline_u32(0))); // s_cmp_eq_u32 s0, 0
    early.push(branch(SOPP_CBRANCH_SCC0, 1));
    early.push(S_ENDPGM);
    early.push(sopp(S_BARRIER, 0));
    for (name, code) in [
        ("loop before", before),
        ("inside a loop", inside),
        ("early return", early),
    ] {
        let result = lower(&finish(code), 32, 0);
        assert!(
            matches!(result, Err(Error::SkippableBarrier { .. })),
            "{name}: {result:?}"
        );
    }
    // A barrier every invocation passes before a loop is lowered.
    let mut after = int_programs::prologue();
    after.push(sopp(S_BARRIER, 0));
    counted_loop(&mut after);
    lower(&finish(after), 32, 0).unwrap();
}

/// A loop on another branch cannot reach the barrier, but its injected
/// iteration-limit return can still leave another wave waiting there.
#[test]
fn barrier_bypassed_by_an_endless_loop_is_rejected() {
    let mut code = int_programs::prologue();
    code.push(vop1(0x02, 20, vgpr(0))); // v_readfirstlane_b32 s20, v0
    code.push(sopc(0x06, 20, inline_u32(0))); // s_cmp_eq_u32 s20, 0
    code.push(branch(SOPP_CBRANCH_SCC0, 1));
    code.push(branch(SOPP_BRANCH, -1)); // first wave never reaches the barrier
    code.push(sopp(S_BARRIER, 0)); // second wave waits here
    code.extend(int_programs::store(2));
    code.push(S_ENDPGM);
    let (function, plan) = compile(&code, 32);
    let result = spirv::emit_compute(&function, &plan, [64, 1, 1], 0);
    assert!(matches!(result, Err(Error::SkippableBarrier { .. })));
}

/// Ordered multiwave atomics have workgroup barriers, so they require the
/// same convergence proof. A single wave needs no additional restriction.
#[test]
fn skippable_multiwave_atomic_sites_are_rejected() {
    for (name, site) in [
        ("add", ds(0x20, 3, 2, 2, 0, 0, 0)),
        ("append", ds(0x3E, 3, 0, 0, 0, 0, 0)),
        ("consume", ds(0x3D, 3, 0, 0, 0, 0, 0)),
    ] {
        let finish = |mut code: Vec<u32>| {
            code.extend(int_programs::store(3));
            code.push(S_ENDPGM);
            code
        };
        let mut optional = int_programs::prologue();
        optional.push(vop1(0x02, 20, vgpr(0))); // first invocation of this wave
        optional.push(sopc(0x06, 20, inline_u32(0)));
        optional.push(branch(SOPP_CBRANCH_SCC0, site.len() as i32));
        optional.extend(&site);
        let mut early = int_programs::prologue();
        early.push(sopc(0x06, 0, inline_u32(0)));
        early.push(branch(SOPP_CBRANCH_SCC0, 1));
        early.push(S_ENDPGM);
        early.extend(&site);
        let mut before = int_programs::prologue();
        counted_loop(&mut before);
        before.extend(&site);
        let mut inside = int_programs::prologue();
        inside.extend(&site);
        inside.push(branch(SOPP_BRANCH, -(site.len() as i32 + 1)));
        let mut alternate_loop = int_programs::prologue();
        alternate_loop.push(vop1(0x02, 20, vgpr(0)));
        alternate_loop.push(sopc(0x06, 20, inline_u32(0)));
        alternate_loop.push(branch(SOPP_CBRANCH_SCC0, 1));
        alternate_loop.push(branch(SOPP_BRANCH, -1));
        alternate_loop.extend(&site);
        for (case, code) in [
            ("optional", optional),
            ("early return", early),
            ("earlier loop", before),
            ("inside loop", inside),
            ("alternate loop", alternate_loop),
        ] {
            let (function, plan) = compile(&finish(code), 32);
            let result = spirv::emit_compute(&function, &plan, [64, 1, 1], 8);
            assert!(
                matches!(result, Err(Error::SkippableAtomic { .. })),
                "{name} {case}: {result:?}"
            );
            spirv::emit_compute(&function, &plan, [32, 1, 1], 8).unwrap();
        }
    }
}

/// The ordering loop has constant source size across increasing workgroup
/// sizes and two workgroup barriers: before the phase and after each turn.
#[test]
fn multiwave_atomic_synchronization_is_bounded() {
    for site in [ds(0x20, 3, 2, 2, 0, 0, 0), ds(0x3E, 3, 0, 0, 0, 0, 0)] {
        let mut code = int_programs::prologue();
        code.extend(site);
        code.extend(int_programs::store(3));
        code.push(S_ENDPGM);
        for wave in [32, 64] {
            let (function, plan) = compile(&code, wave);
            let mut sizes = Vec::new();
            for waves in [1, 2, 4, 8] {
                let module =
                    spirv::emit_compute(&function, &plan, [wave * waves, 1, 1], 8).unwrap();
                let mut constants = std::collections::BTreeMap::new();
                let mut barriers = 0;
                let mut at = 5;
                while at < module.words().len() {
                    let words = &module.words()[at..];
                    match words[0] & 0xFFFF {
                        43 if words[0] >> 16 == 4 => {
                            constants.insert(words[2], words[3]);
                        }
                        224 if constants.get(&words[1]) == Some(&2) => barriers += 1,
                        _ => {}
                    }
                    at += (words[0] >> 16) as usize;
                }
                assert_eq!(barriers, if waves == 1 { 0 } else { 2 });
                if waves > 1 {
                    eprintln!(
                        "wave{wave}, {waves} subgroups: {} words, {barriers} workgroup barrier sites",
                        module.words().len()
                    );
                    sizes.push(module.words().len());
                }
            }
            // Only literal constants can be shared differently at these sizes.
            assert!(sizes.iter().max().unwrap() - sizes.iter().min().unwrap() <= 8);
        }
    }
}

#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn ordered_multiwave_atomics_validate_for_vulkan_1_3() {
    for wave in [32, 64] {
        let program = int_programs::lds_atomics(wave);
        let (function, plan) = compile_test(&program.io_test(wave));
        let module = spirv::emit_compute(&function, &plan, [256, 1, 1], program.lds_bytes).unwrap();
        validate(&format!("ordered-atomics-wave{wave}"), &module);
    }
}

/// The reviewed SPIRV-Tools builds (Vulkan SDK 1.4.363.0 and 1.4.363.1),
/// the first line of `spirv-val --version`. Moving these pins means
/// running every validation test with the new build and updating
/// docs/DEPENDENCIES.md.
const SPIRV_TOOLS: [&str; 2] = [
    "SPIRV-Tools v2026.4 v2026.4.rc2-0-gef96ed76",
    "SPIRV-Tools v2026.4 v2026.4-0-gef96ed76",
];

/// `spirv-val` from `PATH`, else from the Vulkan SDK's `Bin` directory,
/// checked to be the pinned [`SPIRV_TOOLS`] build.
fn spirv_val() -> PathBuf {
    static CHECKED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CHECKED
        .get_or_init(|| {
            let path = find_spirv_val();
            let output = Command::new(&path).arg("--version").output().unwrap();
            let version = String::from_utf8_lossy(&output.stdout);
            let first = version.lines().next().unwrap_or_default().trim();
            assert!(
                output.status.success() && SPIRV_TOOLS.contains(&first),
                "{} is not the pinned SPIRV-Tools build",
                path.display()
            );
            path
        })
        .clone()
}

fn find_spirv_val() -> PathBuf {
    let name = if cfg!(windows) {
        "spirv-val.exe"
    } else {
        "spirv-val"
    };
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file());
    on_path
        .or_else(|| {
            let sdk = PathBuf::from(std::env::var_os("VULKAN_SDK")?);
            ["Bin", "bin"]
                .into_iter()
                .map(|dir| sdk.join(dir).join(name))
                .find(|path| path.is_file())
        })
        .expect("spirv-val was not found on PATH or in the Vulkan SDK")
}

pub fn validate(name: &str, module: &Module) {
    let path = std::env::temp_dir().join(format!("nw-spirv-{}-{name}.spv", std::process::id()));
    std::fs::write(&path, module.bytes()).unwrap();
    let output = Command::new(spirv_val())
        .args(["--target-env", "vulkan1.3"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(
        output.status.success(),
        "{name}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn every_fixture_validates_for_vulkan_1_3() {
    for wave in [32, 64] {
        for program in int_programs::all(wave) {
            let module = lower_program(&program, wave);
            validate(&format!("{}-wave{wave}", program.name), &module);
        }
    }
}

#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn partial_wave_fixtures_validate_for_vulkan_1_3() {
    for wave in [32, 64] {
        for program in partial_waves::all(wave) {
            let (function, plan) = compile_test(&program.io_test(wave));
            let module =
                spirv::emit_compute(&function, &plan, program.shape, program.lds_bytes).unwrap();
            let [x, y, z] = program.shape;
            validate(&format!("{}-{x}x{y}x{z}-wave{wave}", program.name), &module);
        }
    }
}

/// The Lane-wave vertex modules (#8 WP4a): the passthrough NGG program, the
/// probes with and without optimisation (the emitter's own lane operations)
/// and the read of a lane the wave does not have.
#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn vertex_wave_fixtures_validate_for_vulkan_1_3() {
    use nw_shader::testing::vertex_waves as w;
    validate(
        "ngg-passthrough",
        &w::module(&w::passthrough(), &w::passthrough_options()).unwrap(),
    );
    for wave in [32, 64] {
        for optimize in [true, false] {
            let module = w::module(&w::lane_probes(), &w::probe_options(wave, optimize)).unwrap();
            validate(&format!("lane-probes-wave{wave}-{optimize}"), &module);
        }
        let module = w::module(&w::absent_lane(), &w::vertex_options(wave)).unwrap();
        validate(&format!("absent-lane-wave{wave}"), &module);
        let module = w::module(&w::read_lane(64), &w::vertex_options(wave)).unwrap();
        validate(&format!("lane-64-wave{wave}"), &module);
    }
}

/// Every wave64 fixture lowered for 32-lane hosts, and the fixtures that
/// cross the 32-lane halves under both lowerings.
#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn paired_fixtures_validate_for_vulkan_1_3() {
    let paired = |test: &IoTest, local, lds| {
        let (function, plan) = compile_test(test);
        spirv::emit_compute_lowered(&function, &plan, local, lds, WaveLowering::Paired).unwrap()
    };
    for program in int_programs::all(64) {
        let local = [program.lanes as u32, 1, 1];
        let module = paired(&program.io_test(64), local, program.lds_bytes);
        validate(&format!("{}-paired", program.name), &module);
    }
    for program in partial_waves::all(64) {
        let module = paired(&program.io_test(64), program.shape, program.lds_bytes);
        let [x, y, z] = program.shape;
        validate(&format!("{}-{x}x{y}x{z}-paired", program.name), &module);
    }
    for program in paired_waves::all() {
        let test = program.io_test(64);
        let module = paired(&test, program.shape, program.lds_bytes);
        validate(&format!("{}-paired", program.name), &module);
        let (function, plan) = compile_test(&test);
        let native =
            spirv::emit_compute(&function, &plan, program.shape, program.lds_bytes).unwrap();
        validate(&format!("{}-wave64", program.name), &native);
    }
}

/// A dependent chain of `n` alternating adds and xors between the prologue's
/// load and the store, so no pass can fold it away.
fn chain(n: usize) -> Vec<u32> {
    let mut code = int_programs::prologue();
    code.push(vop1(OP_V_MOV_B32, 3, vgpr(2)));
    for i in 0..n {
        let op = if i % 2 == 0 { 0x25 } else { 0x1D }; // v_add_nc_u32 / v_xor_b32
        code.push(vop2(op, 3, vgpr(2), 3));
    }
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    code
}

#[test]
fn module_size_grows_linearly_with_the_program() {
    let words: Vec<usize> = [1000, 2000, 4000]
        .into_iter()
        .map(|n| lower(&chain(n), 32, 0).unwrap().words().len())
        .collect();
    // Each added instruction costs the same number of words.
    let (first, second) = (words[1] - words[0], words[2] - words[1]);
    assert_eq!(second, 2 * first, "{words:?}");
    assert!(first >= 1000, "{words:?}");
}

/// Software arithmetic has a fixed instruction cost per SSA operation, with
/// no native f32 arithmetic or optional denormal mode. Runs in ordinary CI.
#[test]
fn portable_arithmetic_has_fixed_cost_and_no_native_float_operations() {
    let (_, plan) = compile(&[S_ENDPGM], 32);
    for operation in [Op::FAdd, Op::FSub, Op::FMul, Op::FFma] {
        let sizes: Vec<_> = [1, 10, 100]
            .into_iter()
            .map(|n| {
                let mut function = Function::new(32, nw_shader::ssa::Stage::Compute, 0);
                let block = function.new_block();
                function.order.push(block);
                let a = function.const_f32(1.0);
                let b = function.const_f32(f32::from_bits(1));
                let mut value = a;
                for _ in 0..n {
                    let mut args = vec![value, b];
                    if operation == Op::FFma {
                        args.push(b);
                    }
                    value = function.append(block, operation, Type::F32, args);
                }
                function.block_mut(block).term = nw_shader::ssa::Terminator::Return;
                let module = spirv::emit_compute(&function, &plan, [32, 1, 1], 0).unwrap();
                assert!(!module.interface().denorm_preserve32);
                assert_eq!(
                    module.interface().int64,
                    matches!(operation, Op::FMul | Op::FFma)
                );
                let words = module.words();
                let mut at = 5;
                while at < words.len() {
                    let opcode = words[at] & 0xFFFF;
                    assert!(!matches!(opcode, 129 | 131 | 133));
                    assert!(!(opcode == 17 && words[at + 1] == 4464));
                    at += (words[at] >> 16) as usize;
                }
                words.len()
            })
            .collect();
        assert_eq!(
            sizes[2] - sizes[1],
            10 * (sizes[1] - sizes[0]),
            "{operation:?}: {sizes:?}"
        );
        eprintln!("{operation:?}: {sizes:?} SPIR-V words for 1, 10, 100 operations");
    }
}

#[test]
fn lane_reads_require_shuffle_without_dynamic_broadcast() {
    for wave in [32, 64] {
        let program = int_programs::lane_mask(wave);
        let (function, _) = compile(&program.code, wave);
        assert!(
            function
                .values
                .iter()
                .any(|v| v.block.is_some() && v.op == Op::ReadLane)
        );
        assert!(
            !function
                .values
                .iter()
                .any(|v| v.block.is_some() && v.op == Op::Shuffle)
        );
        let module = lower(&program.code, wave, 0).unwrap();
        assert!(module.interface().shuffle);
        let mut at = 5;
        let mut shuffles = 0;
        while at < module.words().len() {
            let header = module.words()[at];
            let opcode = header & 0xFFFF;
            assert_ne!(
                opcode, 337,
                "broadcast requires an unenabled device feature"
            );
            shuffles += usize::from(opcode == 345);
            at += (header >> 16) as usize;
        }
        assert!(shuffles > 0);
    }
}

#[test]
fn lane_id_requires_the_builtin_u32_type() {
    let (_, plan) = compile(&int_programs::if_else(32).code, 32);
    for ty in [Type::U64, Type::F32, Type::U32X2, Type::BOOL, Type::U32] {
        let mut function = Function::new(32, nw_shader::ssa::Stage::Compute, 0);
        let block = function.new_block();
        function.entry = block;
        function.order.push(block);
        function.append(block, Op::LaneId, ty, vec![]);
        function.block_mut(block).term = nw_shader::ssa::Terminator::Return;
        let result = spirv::emit_compute(&function, &plan, LOCAL, 0);
        if ty == Type::U32 {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(Error::Unsupported { .. } | Error::Invalid(_))),
                "{ty:?}: {result:?}"
            );
        }
    }
}

#[test]
fn arithmetic_operand_counts_are_checked_before_ssa_verification() {
    let (_, plan) = compile(&int_programs::if_else(32).code, 32);
    for (op, required) in [
        (Op::INeg, 1),
        (Op::Not, 1),
        (Op::BitReverse, 1),
        (Op::IAdd, 2),
        (Op::UDiv, 2),
        (Op::And, 2),
        (Op::Shl, 2),
    ] {
        for count in 0..=3 {
            let mut function = Function::new(32, nw_shader::ssa::Stage::Compute, 0);
            let block = function.new_block();
            function.entry = block;
            function.order.push(block);
            let operand = function.const_u32(1);
            function.append(block, op, Type::U32, vec![operand; count]);
            function.block_mut(block).term = nw_shader::ssa::Terminator::Return;
            let result = spirv::emit_compute(&function, &plan, LOCAL, 0);
            if count == required {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(Error::Unsupported { .. } | Error::Invalid(_))),
                    "{op:?} with {count} operands: {result:?}"
                );
            }
        }
    }
}

/// Values the interpreter reads differently from SPIR-V, or that need device
/// features the runner does not enable, are rejected rather than lowered.
#[test]
fn operand_shapes_without_the_interpreters_meaning_are_rejected() {
    let (function, plan) = compile(&int_programs::int_ops(32).code, 32);
    let placed = |op: Op| {
        function
            .values
            .iter()
            .position(|d| d.block.is_some() && d.op == op)
            .unwrap_or_else(|| panic!("no placed {}", op.name()))
    };
    let add = placed(Op::IAdd);
    let shuffle = placed(Op::Shuffle);
    let cases: [(&str, usize, Type); 4] = [
        // The interpreter computes only the first component.
        ("vector add", add, Type::U32X2),
        // `shaderInt16` is never enabled.
        ("16-bit add", add, Type::U16),
        // Would need `shaderSubgroupExtendedTypes`.
        ("64-bit shuffle", shuffle, Type::U64),
        ("vector shuffle", shuffle, Type::U32X4),
    ];
    for (name, index, ty) in cases {
        let mut changed = function.clone();
        changed.values[index].ty = ty;
        let result = spirv::emit_compute(&changed, &plan, LOCAL, 0);
        assert!(
            matches!(result, Err(Error::Unsupported { .. } | Error::Invalid(_))),
            "{name}: {result:?}"
        );
    }
    // Operands the emitter would otherwise pass to the driver as invalid
    // SPIR-V: a buffer store's exec that is not a bool, and a 64-bit index.
    let store = function
        .values
        .iter()
        .position(|d| d.block.is_some() && matches!(d.op, Op::BufferStore { .. }))
        .expect("int_ops stores");
    let exec = function.values[store].args.last().unwrap().0 as usize;
    let index = function.values[shuffle].args[1].0 as usize;
    for (name, value, ty) in [
        ("u32 exec", exec, Type::U32),
        ("u64 index", index, Type::U64),
    ] {
        let mut changed = function.clone();
        changed.values[value].ty = ty;
        let result = spirv::emit_compute(&changed, &plan, LOCAL, 0);
        assert!(
            matches!(result, Err(Error::Unsupported { .. } | Error::Invalid(_))),
            "{name}: {result:?}"
        );
    }
    // Every case above is lowered when left unchanged.
    spirv::emit_compute(&function, &plan, LOCAL, 0).unwrap();
}

/// `lds_across_waves` with the interpreter running its two wave32 waves as a
/// workgroup that meets at each barrier, and as one wave64.
#[test]
fn lds_across_waves_matches_its_expectation_in_the_interpreter() {
    let program = int_programs::lds_across_waves();
    let lanes = int_programs::GROUP_LANES;
    for wave in [32, 64] {
        let test = program.io_test(wave);
        let function = test.run.compile(true).unwrap();
        let setup = |m: &mut Machine| {
            m.lds.resize(program.lds_bytes as usize, 0);
            m.memory.write_words(INPUT_BASE, &program.input);
            m.memory.write_words(OUTPUT_BASE, &vec![0xDEAD_BEEF; lanes]);
        };
        let shared = test.run.run_group(&function, &setup).unwrap();
        assert_eq!(
            shared.memory.read_words(OUTPUT_BASE, lanes),
            program.expected,
            "wave{wave}"
        );
    }
}

#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn lds_across_waves_validates_for_vulkan_1_3() {
    let program = int_programs::lds_across_waves();
    for wave in [32, 64] {
        let module = lower_program(&program, wave);
        assert_eq!(module.interface().lds_bytes, program.lds_bytes);
        validate(&format!("{}-wave{wave}", program.name), &module);
    }
}

/// A scalar load from an address the host cannot evaluate needs the device
/// address table, which modules don't bind yet.
#[test]
fn scalar_loads_from_device_addresses_are_rejected() {
    let mut code = int_programs::prologue();
    code.push(vop1(0x02, 44, 256 + 2)); // v_readfirstlane_b32 s44, v2
    code.push(sop1(0x03, 45, inline_u32(0))); // s_mov_b32 s45, 0
    code.extend(smem(0x00, 40, 22, 0, NULL)); // s_load_dword s40, s[44:45]
    code.push(vop1(OP_V_MOV_B32, 3, 40));
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    assert!(matches!(lower(&code, 32, 0), Err(Error::Unplanned { .. })));
}

/// Float programs declare the float controls that make f32 exact, and
/// validate: integer arithmetic needs no denormal preservation. The interpreter runs each on
/// the edge-case inputs.
#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn float_programs_declare_their_controls_and_validate() {
    let input = float_programs::inputs();
    let lanes = float_programs::LANES as u32;
    for (name, code) in float_programs::all() {
        let cases = [32, 64]
            .into_iter()
            .flat_map(|wave| float_programs::modes().map(|mode| (wave, mode)));
        for (wave, (mode_name, mode)) in cases {
            let name = format!("{name}-{mode_name}");
            let test =
                IoTest::with_wave(&code, wave, lanes, float_programs::WORDS).with_float_mode(mode);
            test.run(&input).unwrap();
            let (function, plan) = compile_test(&test);
            let module =
                spirv::emit_compute(&function, &plan, [lanes, 1, 1], float_programs::LDS_BYTES)
                    .unwrap();
            // The float LDS atomics compute on the bits alone.
            let float = !name.starts_with("ds_");
            assert_eq!(module.interface().float32, float, "{name}");
            let words = module.words();
            // OpExecutionMode %main <mode> 32
            let declares = |mode| {
                words
                    .windows(4)
                    .any(|w| w[0] == (4 << 16) | 16 && w[2] == mode && w[3] == 32)
            };
            for mode in [4461, 4462] {
                assert_eq!(declares(mode), float, "{name}: mode {mode}");
            }
            // Arithmetic is entirely integer: native floating operations would
            // silently reintroduce a dependency on optional denormal controls.
            let mut at = 5;
            let mut arithmetic = Vec::new();
            while at < words.len() {
                let w = &words[at..at + (words[at] >> 16) as usize];
                match w[0] & 0xFFFF {
                    129 | 131 | 133 => arithmetic.push(w[2]),
                    _ => {}
                }
                at += w.len();
            }
            assert!(
                arithmetic.is_empty(),
                "{name}: native arithmetic {arithmetic:?}"
            );
            assert!(!declares(4459), "{name}: DenormPreserve");
            assert!(!module.interface().denorm_preserve32, "{name}");
            // OpCapability DenormPreserve
            assert!(
                !words.windows(2).any(|w| w == [(2 << 16) | 17, 4464]),
                "{name}: capability"
            );
            validate(&format!("{name}-wave{wave}"), &module);
        }
    }
}

/// 64-bit LDS atomics, which would need LDS aliased as 64-bit words, are
/// rejected rather than lowered as 32-bit ones.
#[test]
fn wide_lds_atomics_are_rejected() {
    // ds_add_u64, ds_add_rtn_u64, ds_wrxchg_rtn_b64, ds_cmpst_rtn_b64
    for op in [0x40, 0x60, 0x6D, 0x70] {
        let mut code = int_programs::prologue();
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0)));
        code.extend(ds(op, 4, 1, 2, 3, 0, 0));
        code.extend(int_programs::store(4));
        code.push(S_ENDPGM);
        assert!(
            matches!(lower(&code, 32, 256), Err(Error::Unsupported { .. })),
            "opcode {op:#x}"
        );
    }
}

/// `code` translated for `stage` (no launch values) and its resource plan.
fn compile_stage(code: &[u32], wave: u32, stage: Stage) -> (Function, ShaderResourcePlan) {
    let options = TranslateOptions::with_user_data(wave, stage, 0);
    compile_planned(code, graphics_programs::CODE_ADDRESS, &options).unwrap()
}

#[test]
fn graphics_programs_lower_with_their_interfaces() {
    for wave in [32, 64] {
        let vertex = graphics_programs::module(wave, Stage::Vertex).unwrap();
        let i = vertex.interface();
        assert_eq!((i.stage, i.params, i.targets), (Stage::Vertex, 1, 0));
        assert!(!i.barycentric);
        assert_eq!(i.descriptor_set(), 0);
        let pixel = graphics_programs::module(wave, Stage::Pixel).unwrap();
        let i = pixel.interface();
        assert_eq!((i.stage, i.params, i.targets), (Stage::Pixel, 1, 0b111));
        assert!(i.barycentric);
        assert_eq!(i.descriptor_set(), 1);
        // The subgroup lane, HelperInvocation, FragCoord, and both
        // barycentric triples.
        assert_eq!(i.pixel_builtin_components, 12);
        // The interpreter runs both: the vertices get their positions.
        let f = graphics_programs::compile(wave, Stage::Vertex).unwrap();
        let exports = graphics_programs::run_vertex(&f).unwrap();
        assert_eq!(exports.len(), 2);
        for (v, &(words, exec)) in exports[0].lanes.iter().enumerate() {
            assert!(exec);
            assert_eq!(words, graphics_programs::POSITIONS[v].map(f32::to_bits));
        }
        for (v, &(words, _)) in exports[1].lanes.iter().enumerate() {
            assert_eq!(words, graphics_programs::PARAMS[v].map(f32::to_bits));
        }
    }
}

#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn graphics_programs_validate() {
    for wave in [32, 64] {
        for stage in [Stage::Vertex, Stage::Pixel] {
            validate(
                &format!("{stage:?}-wave{wave}"),
                &graphics_programs::module(wave, stage).unwrap(),
            );
        }
        for program in nw_shader::testing::quad_waves::all() {
            validate(
                &format!("quad-{}-wave{wave}", program.name),
                &nw_shader::testing::quad_waves::module(&program, wave).unwrap(),
            );
        }
    }
}

/// Each stage rejects what another stage owns, and exports it can't lower.
#[test]
fn stages_reject_operations_of_other_stages() {
    let exp_to = |target, compressed: bool| {
        let mut word = exp(target, 0xF, [0, 0, 0, 0], true, true);
        word[0] |= u32::from(compressed) << 10;
        let mut code = word.to_vec();
        code.push(S_ENDPGM);
        code
    };
    let unsupported = |code: &[u32], stage| {
        let (function, plan) = compile_stage(code, 32, stage);
        let result = match stage {
            Stage::Vertex => spirv::emit_vertex(&function, &plan),
            Stage::Pixel => spirv::emit_pixel(&function, &plan),
            _ => spirv::emit_compute(&function, &plan, [32, 1, 1], 0),
        };
        assert!(
            matches!(result, Err(Error::Unsupported { .. })),
            "{stage:?}: {result:?}"
        );
    };
    // A color export in a vertex module, a param export in a pixel module,
    // an export in a compute module, and depth or compressed exports.
    unsupported(&exp_to(0, false), Stage::Vertex);
    unsupported(&exp_to(32, false), Stage::Pixel);
    unsupported(&exp_to(12, false), Stage::Compute);
    unsupported(&exp_to(8, false), Stage::Pixel);
    unsupported(&exp_to(0, true), Stage::Pixel);
    // A partly enabled export: exp pos0 v0, v0, v0 (w left undefined).
    let mut partial = exp(12, 0x7, [0, 0, 0, 0], true, false).to_vec();
    partial.push(S_ENDPGM);
    unsupported(&partial, Stage::Vertex);
    // Attribute 40, past the vertex module's param locations.
    let mut far = vec![v_interp_mov(1, 2, 40, 0)];
    far.extend(exp(0, 0xF, [1, 1, 1, 1], true, true));
    far.push(S_ENDPGM);
    unsupported(&far, Stage::Pixel);
    // LDS in a pixel module other than per-lane slots: ds_read_b32 v1, v0,
    // exported. Pixel LDS is only `addtid` offload (`quad_waves`).
    let mut code = ds(0x36, 1, 0, 0, 0, 0, 0);
    code.extend(exp(0, 0xF, [1, 1, 1, 1], true, true));
    code.push(S_ENDPGM);
    let (function, plan) = compile_stage(&code, 32, Stage::Pixel);
    let result = spirv::emit_pixel(&function, &plan);
    assert!(matches!(result, Err(Error::LaneSlots(_))), "{result:?}");
    // LDS in a vertex module.
    let mut code = ds(0x36, 1, 0, 0, 0, 0, 0);
    code.extend(exp(12, 0xF, [1, 1, 1, 1], true, false));
    code.push(S_ENDPGM);
    unsupported(&code, Stage::Vertex);
    // A compute module from a vertex function, and the reverse.
    let (function, plan) = compile_stage(&graphics_programs::vertex(), 32, Stage::Vertex);
    assert!(matches!(
        spirv::emit_compute(&function, &plan, [32, 1, 1], 0),
        Err(Error::Stage(Stage::Vertex))
    ));
    assert!(matches!(
        spirv::emit_pixel(&function, &plan),
        Err(Error::Stage(Stage::Vertex))
    ));
}

#[test]
fn graphics_reject_missing_required_exports() {
    let (function, plan) = compile_stage(&[S_ENDPGM], 32, Stage::Vertex);
    assert!(matches!(
        spirv::emit_vertex(&function, &plan),
        Err(Error::Invalid(_))
    ));
    let mut position = exp(12, 0xF, [0; 4], false, false).to_vec();
    position.push(S_ENDPGM);
    let (function, plan) = compile_stage(&position, 32, Stage::Vertex);
    assert!(matches!(
        spirv::emit_vertex(&function, &plan),
        Err(Error::Invalid(_))
    ));
    for (done, vm) in [(true, false), (false, true)] {
        let mut color = exp(0, 0xF, [0; 4], done, vm).to_vec();
        color.push(S_ENDPGM);
        let (function, plan) = compile_stage(&color, 32, Stage::Pixel);
        assert!(matches!(
            spirv::emit_pixel(&function, &plan),
            Err(Error::Invalid(_))
        ));
    }
}

/// What observes wave packing is defined by the stage's lowering: a pixel
/// module runs each quad as a wave (`QuadWave`), so its EXEC high word is
/// read as a ballot of the quad; a vertex module runs each vertex as a
/// one-lane wave (`LaneWave`), so its lane-0 read is its own value.
#[test]
fn wave_packing_follows_the_stage_lowering() {
    let mut exec_hi = vec![vop1(OP_V_MOV_B32, 0, EXEC_HI)];
    exec_hi.extend(exp(0, 0xF, [0; 4], true, true));
    exec_hi.push(S_ENDPGM);
    let (function, plan) = compile_stage(&exec_hi, 64, Stage::Pixel);
    let module = spirv::emit_pixel(&function, &plan).unwrap();
    assert_eq!(
        module.interface().wave_lowering,
        Some(nw_shader::wave::WaveLowering::QuadWave)
    );

    let mut vertex = vop3(0x360, 0, vgpr(0), inline_u32(0), 0).to_vec(); // v_readlane_b32
    vertex.push(vop1(OP_V_MOV_B32, 0, 0));
    vertex.extend(exp(12, 0xF, [0; 4], true, false));
    vertex.push(S_ENDPGM);
    let mut options = TranslateOptions::with_user_data(32, Stage::Vertex, 0);
    options.vgprs = vec![(
        0,
        nw_shader::translate::InputValue::System(nw_shader::ssa::SystemValue::VertexIndex),
    )];
    let (function, plan) =
        compile_planned(&vertex, graphics_programs::CODE_ADDRESS, &options).unwrap();
    // The read of lane 0 is the value itself, so no lane read is left.
    assert!(
        !function
            .values
            .iter()
            .any(|v| v.block.is_some() && v.op == Op::ReadLane)
    );
    let module = spirv::emit_vertex(&function, &plan).unwrap();
    assert_eq!(
        module.interface().wave_lowering,
        Some(nw_shader::wave::WaveLowering::LaneWave)
    );
}

/// The pixel program on the interpreter: what each lane writes, against values
/// computed here from the fixture's attributes.
#[test]
fn graphics_pixel_program_writes_kills_and_overwrites() {
    use graphics_programs::{KILL_I, NARROW_J, PARAMS, run_pixel, written};
    let params = PARAMS.map(|p| p.map(f32::to_bits));
    let p0 = |c: usize| PARAMS[0][c];
    let p10 = |c: usize| PARAMS[1][c] - PARAMS[0][c];
    let p20 = |c: usize| PARAMS[2][c] - PARAMS[0][c];
    // (i, j, linear i, linear j): kept; kept with the second export; killed.
    let lanes = [
        [0.25f32, 0.5, 0.375, 0.25],
        [0.25, 0.125, 0.5, 0.0625],
        [0.75, 0.125, 0.5, 0.25],
    ];
    assert!(lanes[1][1] < NARROW_J && lanes[0][1] >= NARROW_J && lanes[2][0] >= KILL_I);
    let launch: Vec<_> = lanes
        .iter()
        .enumerate()
        .map(|(k, l)| {
            let [i, j, li, lj] = l.map(f32::to_bits);
            [i, j, li, lj, (k as f32 + 0.5).to_bits(), 0.5f32.to_bits()]
        })
        .collect();
    for wave in [32, 64] {
        let f = graphics_programs::compile(wave, Stage::Pixel).unwrap();
        let exports = run_pixel(&f, params, &launch).unwrap();
        let completion = exports.last().unwrap();
        assert!(completion.attr.done && !completion.attr.valid_mask);
        assert!(completion.lanes.iter().all(|&(_, exec)| !exec));
        for (k, &[i, j, li, lj]) in lanes.iter().enumerate() {
            let got = written(&exports, k);
            if k == 2 {
                assert_eq!(got, [None; 3], "a killed pixel writes nothing");
                continue;
            }
            let x = j.mul_add(p20(0), i.mul_add(p10(0), p0(0)));
            let y = lj.mul_add(p20(1), li.mul_add(p10(1), p0(1)));
            let first = if k == 1 {
                [p10(0), p10(1), p0(2), j]
            } else {
                [x, y, p0(0), p20(0)]
            };
            let fragment = [k as f32 + 0.5, 0.5, p10(2), p20(3)];
            let expected = [first, [i, j, li, lj], fragment].map(|t| Some(t.map(f32::to_bits)));
            assert_eq!(got, expected, "wave{wave} lane {k}");
        }
    }
}
