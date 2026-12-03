// SPDX-License-Identifier: GPL-2.0-only

//! Partial compute waves (issue #8, WP2): every lane of a guest wave exists,
//! the lanes past the workgroup's threads are absent and start with EXEC
//! clear, and guest lane identity comes from the subgroup built-ins. The
//! interpreter is checked against expectations worked out from the ISA, and
//! the emitted modules' shape is checked without a device.

use nw_shader::{
    decode_blob,
    resources::{ShaderResourcePlan, ShaderStage},
    spirv::{self, Error, Module},
    ssa::{Function, Op, Stage, SystemValue},
    testing::{IoTest, compile_code, partial_waves},
    translate::{InitialExec, TranslateOptions},
};

/// The function and plan of `test`'s program, translated as the test runs
/// it.
fn compile(test: &IoTest) -> (Function, ShaderResourcePlan) {
    let run = &test.run;
    let function = run.compile(true).unwrap();
    let bytes: Vec<u8> = run.code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let program = decode_blob(&bytes, run.code_address).unwrap();
    let user = run.user_data.len() as u32;
    let plan = ShaderResourcePlan::extract(
        program,
        ShaderStage::Compute,
        0,
        0,
        user,
        None,
        run.wave_size,
    )
    .unwrap();
    (function, plan)
}

fn module(program: &partial_waves::PartialProgram, wave: u32) -> Module {
    let (function, plan) = compile(&program.io_test(wave));
    spirv::emit_compute(&function, &plan, program.shape, program.lds_bytes).unwrap()
}

#[test]
fn partial_waves_match_their_expectations_in_the_interpreter() {
    for wave in [32, 64] {
        for program in partial_waves::all(wave) {
            let test = program.io_test(wave);
            let (words, absent) = test.run_reporting(&program.input).unwrap();
            let name = format!("{} {:?} wave{wave}", program.name, program.shape);
            assert_eq!(words, program.expected, "{name}");
            assert_eq!(absent, program.absent_access, "{name}");
        }
    }
}

#[test]
fn full_waves_start_with_all_of_exec_and_partial_ones_with_present_lanes() {
    for wave in [32, 64] {
        for threads in [wave, 2 * wave, 1024] {
            assert_eq!(InitialExec::compute(wave, threads), InitialExec::All);
        }
        for threads in [1, wave - 1, wave + 1, 1000] {
            assert_eq!(InitialExec::compute(wave, threads), InitialExec::Present);
        }
    }
    // Full waves keep EXEC the constant the optimizer folds; partial ones
    // read the lane-present value.
    let reads_present = |f: &Function| {
        f.values
            .iter()
            .any(|d| d.block.is_some() && d.op == Op::SystemValue(SystemValue::LanePresent))
    };
    let full = partial_waves::scan(32, 64).io_test(32);
    let partial = partial_waves::scan(32, 40).io_test(32);
    let (full, _) = compile(&full);
    let (partial, _) = compile(&partial);
    assert!(!full.partial_waves && !reads_present(&full));
    assert!(partial.partial_waves && reads_present(&partial));
}

#[test]
fn a_partial_wave_needs_a_translation_for_absent_lanes() {
    let program = partial_waves::scan(32, 40);
    let mut test = program.io_test(32);
    // Translated as if every wave were full: EXEC would start with the absent
    // lanes active, so the emitter refuses it rather than run them.
    test.run.threads = 64;
    let (function, plan) = compile(&test);
    assert!(!function.partial_waves);
    assert_eq!(
        spirv::emit_compute(&function, &plan, [40, 1, 1], 0).unwrap_err(),
        Error::PartialWave { threads: 40 }
    );
    // The same function is fine for a group of full waves.
    assert!(spirv::emit_compute(&function, &plan, [64, 1, 1], 0).is_ok());
    // Only compute has absent lanes.
    let mut options = TranslateOptions::with_user_data(32, Stage::Vertex, 0);
    options.initial_exec = InitialExec::Present;
    let err = compile_code(&[nw_shader::testing::asm::S_ENDPGM], 0x1000, &options).unwrap_err();
    assert!(err.contains("absent lanes"), "{err}");
}

/// The operands of every instruction with `opcode` in `module`.
fn instructions(module: &Module, opcode: u32) -> Vec<Vec<u32>> {
    let w = module.words();
    let mut at = 5;
    let mut found = Vec::new();
    while at < w.len() {
        let count = (w[at] >> 16) as usize;
        if w[at] & 0xFFFF == opcode {
            found.push(w[at + 1..at + count].to_vec());
        }
        at += count;
    }
    found
}

const OP_DECORATE: u32 = 71;
const OP_EXECUTION_MODE: u32 = 16;
const DECORATION_BUILT_IN: u32 = 11;
const EXECUTION_MODE_LOCAL_SIZE: u32 = 17;

#[test]
fn modules_take_lane_identity_from_full_subgroups_of_one_wave_each() {
    for wave in [32, 64] {
        for program in partial_waves::all(wave) {
            let module = module(&program, wave);
            let name = format!("{} {:?} wave{wave}", program.name, program.shape);
            let interface = module.interface();
            let waves = program.threads().div_ceil(wave);
            assert_eq!(interface.local_size, program.shape, "{name}");
            assert_eq!(interface.host_local_size, [wave, waves, 1], "{name}");
            let sizes: Vec<_> = instructions(&module, OP_EXECUTION_MODE)
                .into_iter()
                .filter(|o| o[1] == EXECUTION_MODE_LOCAL_SIZE)
                .collect();
            assert_eq!(sizes.len(), 1, "{name}");
            assert_eq!(sizes[0][2..], [wave, waves, 1], "{name}");
            let builtins: Vec<u32> = instructions(&module, OP_DECORATE)
                .into_iter()
                .filter(|o| o[1] == DECORATION_BUILT_IN)
                .map(|o| o[2])
                .collect();
            // WorkgroupId, SubgroupSize, SubgroupId,
            // SubgroupLocalInvocationId; never LocalInvocationId (27),
            // GlobalInvocationId (28) or LocalInvocationIndex (29).
            for builtin in [26, 36, 40, 41] {
                assert!(builtins.contains(&builtin), "{name}: {builtins:?}");
            }
            for builtin in [27, 28, 29] {
                assert!(!builtins.contains(&builtin), "{name}: {builtins:?}");
            }
        }
    }
}
