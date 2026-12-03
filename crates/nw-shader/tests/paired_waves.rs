// SPDX-License-Identifier: GPL-2.0-only

//! Paired compute (issue #8, WP3): guest wave64 on 32-lane host subgroups,
//! each invocation carrying lanes `j` and `j + 32`. The fixtures that cross
//! the 32-lane halves are checked in the interpreter against expectations
//! worked out from the ISA, and the paired modules' shape and refusals are
//! checked without a device.

use nw_shader::{
    decode_blob,
    resources::{ShaderResourcePlan, ShaderStage},
    spirv::{self, Error, Module},
    ssa::{Function, ICmp, Op, Terminator, Type, Value},
    testing::{IoTest, int_programs, paired_waves, partial_waves},
    wave::WaveLowering,
};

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

/// Every wave64 compute fixture: (name, test, workgroup, LDS bytes).
fn wave64_fixtures() -> Vec<(String, IoTest, [u32; 3], u32)> {
    let mut all = Vec::new();
    for p in paired_waves::all()
        .into_iter()
        .chain(partial_waves::all(64))
    {
        let name = format!("{} {:?}", p.name, p.shape);
        all.push((name, p.io_test(64), p.shape, p.lds_bytes));
    }
    for p in int_programs::all(64) {
        let local = [p.lanes as u32, 1, 1];
        all.push((p.name.to_string(), p.io_test(64), local, p.lds_bytes));
    }
    all
}

#[test]
fn paired_fixtures_match_their_expectations_in_the_interpreter() {
    for program in paired_waves::all() {
        let test = program.io_test(64);
        let (words, absent) = test.run_reporting(&program.input).unwrap();
        assert_eq!(words, program.expected, "{}", program.name);
        assert!(!absent, "{}", program.name);
    }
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

const OP_EXECUTION_MODE: u32 = 16;
const EXECUTION_MODE_LOCAL_SIZE: u32 = 17;

#[test]
fn paired_modules_run_one_wave_per_32_lane_subgroup() {
    for (name, test, local, lds) in wave64_fixtures() {
        let (function, plan) = compile(&test);
        let module =
            spirv::emit_compute_lowered(&function, &plan, local, lds, WaveLowering::Paired)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let interface = module.interface();
        let waves = local.iter().product::<u32>().div_ceil(64);
        assert_eq!(
            interface.wave_lowering,
            Some(WaveLowering::Paired),
            "{name}"
        );
        assert_eq!(interface.wave_size, 64, "{name}");
        assert_eq!(interface.local_size, local, "{name}");
        assert_eq!(interface.host_local_size, [32, waves, 1], "{name}");
        let sizes: Vec<_> = instructions(&module, OP_EXECUTION_MODE)
            .into_iter()
            .filter(|o| o[1] == EXECUTION_MODE_LOCAL_SIZE)
            .collect();
        assert_eq!(sizes.len(), 1, "{name}");
        assert_eq!(sizes[0][2..], [32, waves, 1], "{name}");
        // The native module of the same function differs in shape only.
        let native = spirv::emit_compute(&function, &plan, local, lds).unwrap();
        assert_eq!(native.interface().host_local_size, [64, waves, 1], "{name}");
    }
}

#[test]
fn wave32_code_is_never_paired() {
    let program = paired_waves::ballots();
    let mut test = program.io_test(64);
    test.run.wave_size = 32;
    let (function, plan) = compile(&test);
    assert_eq!(
        spirv::emit_compute_lowered(&function, &plan, program.shape, 0, WaveLowering::Paired)
            .unwrap_err(),
        Error::WaveLowering(WaveLowering::Paired)
    );
}

/// Inserts a new value at the start of `block`.
fn insert_front(f: &mut Function, block: usize, op: Op, ty: Type, args: Vec<Value>) -> Value {
    let v = f.new_value(op, ty, args);
    let b = nw_shader::ssa::Block(block as u32);
    f.value_mut(v).block = Some(b);
    f.block_mut(b).insts.insert(0, v);
    v
}

/// The uniform-branch fixture at wave64, with its function edited by
/// `edit`, emitted under `Native` and `Paired`.
fn edited(edit: impl FnOnce(&mut Function)) -> [Result<Module, Error>; 2] {
    let program = int_programs::uniform_branch(64);
    let (mut function, plan) = compile(&program.io_test(64));
    edit(&mut function);
    let local = [program.lanes as u32, 1, 1];
    [
        spirv::emit_compute(&function, &plan, local, 0),
        spirv::emit_compute_lowered(&function, &plan, local, 0, WaveLowering::Paired),
    ]
}

#[test]
fn paired_emission_refuses_lane_varying_control_and_uniform_operands() {
    // The fixture as translated emits under both.
    let [native, paired] = edited(|_| {});
    assert!(native.is_ok() && paired.is_ok());
    // A branch on a lane-varying condition: one invocation would carry
    // lanes that go both ways.
    let [native, paired] = edited(|f| {
        let block = f
            .blocks
            .iter()
            .position(|b| matches!(b.term, Terminator::CondBranch { .. }))
            .unwrap();
        let lane = insert_front(f, block, Op::LaneId, Type::U32, vec![]);
        let three = f.constant(Type::U32, 3);
        let varying = f.new_value(Op::ICmp(ICmp::ULt), Type::BOOL, vec![lane, three]);
        let b = nw_shader::ssa::Block(block as u32);
        f.value_mut(varying).block = Some(b);
        f.block_mut(b).insts.insert(1, varying);
        if let Terminator::CondBranch { cond, .. } = &mut f.block_mut(b).term {
            *cond = varying;
        }
    });
    assert!(native.is_ok());
    assert!(
        matches!(&paired, Err(Error::Unsupported { op, .. }) if op.starts_with("icmp")),
        "{paired:?}"
    );
    // A wave-uniform lane read of a lane-varying lane index.
    let [native, paired] = edited(|f| {
        let read = (0..f.values.len() as u32)
            .map(Value)
            .find(|&v| f.value(v).block.is_some() && f.op(v) == Op::ReadLane)
            .unwrap();
        let block = f.value(read).block.unwrap().index();
        let lane = insert_front(f, block, Op::LaneId, Type::U32, vec![]);
        f.value_mut(read).args[1] = lane;
    });
    assert!(native.is_ok());
    assert!(
        matches!(&paired, Err(Error::Unsupported { op, .. }) if *op == Op::ReadLane.name()),
        "{paired:?}"
    );
}
