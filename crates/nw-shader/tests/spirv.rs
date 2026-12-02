// SPDX-License-Identifier: GPL-2.0-only

//! SPIR-V lowering: structure and rejection tests run everywhere; validation
//! with `spirv-val` is ignored by default because it needs the Vulkan SDK.

use nw_shader::{
    decode_blob,
    resources::{ShaderResourcePlan, ShaderStage},
    spirv::{self, Error, Module},
    ssa::{Function, Op, Type},
    testing::{IoTest, asm::*, int_programs},
};
use std::path::PathBuf;
use std::process::Command;

const LOCAL: [u32; 3] = [int_programs::LANES as u32, 1, 1];

fn compile(code: &[u32], wave: u32) -> (Function, ShaderResourcePlan) {
    let test = IoTest::with_wave(code, wave, wave, int_programs::LANES);
    let function = test.run.compile(true).unwrap();
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let program = decode_blob(&bytes, test.run.code_address).unwrap();
    let user = test.run.user_data.len() as u32;
    let plan =
        ShaderResourcePlan::extract(program, ShaderStage::Compute, 0, 0, user, None, wave).unwrap();
    (function, plan)
}

fn lower(code: &[u32], wave: u32) -> Result<Module, Error> {
    let (function, plan) = compile(code, wave);
    spirv::emit_compute(&function, &plan, LOCAL)
}

#[test]
fn fixtures_match_their_independent_expectations_in_the_interpreter() {
    // The interpreter models one wave, so it runs one full wave of lanes.
    for wave in [32, 64] {
        for program in int_programs::all(wave) {
            let test = IoTest::with_wave(&program.code, wave, wave, int_programs::LANES);
            let lanes = wave as usize;
            assert_eq!(
                test.run(&program.input).unwrap()[..lanes],
                program.expected[..lanes],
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
            let module = lower(&program.code, wave).unwrap();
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
            assert_eq!(i.user_data_words, 8);
            assert_eq!(i.buffers, 2);
            assert_eq!(i.control_words(), 1 + 8 + 4);
        }
    }
}

#[test]
fn floats_and_other_stages_are_rejected() {
    let mut code = int_programs::prologue();
    code.push(vop2(0x03, 3, F_ONE, 2)); // v_add_f32 v3, 1.0, v2
    code.extend(int_programs::store(3));
    code.push(S_ENDPGM);
    assert!(matches!(lower(&code, 32), Err(Error::Unsupported { .. })));

    let program = int_programs::if_else(32);
    let (mut function, plan) = compile(&program.code, 32);
    for local in [[0, 1, 1], [1025, 1, 1], [32, 32, 2], [u32::MAX, 2, 1]] {
        assert_eq!(
            spirv::emit_compute(&function, &plan, local).unwrap_err(),
            Error::LocalSize
        );
    }
    function.stage = nw_shader::ssa::Stage::Pixel;
    assert!(matches!(
        spirv::emit_compute(&function, &plan, LOCAL),
        Err(Error::Stage(_))
    ));
}

#[test]
fn accesses_without_a_dense_buffer_binding_are_rejected() {
    let program = int_programs::if_else(32);
    let (function, mut plan) = compile(&program.code, 32);
    plan.info.buffers.truncate(1);
    assert!(matches!(
        spirv::emit_compute(&function, &plan, LOCAL),
        Err(Error::Unplanned { .. })
    ));
}

/// `spirv-val` from `PATH`, else from the Vulkan SDK's `Bin` directory.
fn spirv_val() -> PathBuf {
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
            let module = lower(&program.code, wave).unwrap();
            validate(&format!("{}-wave{wave}", program.name), &module);
        }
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
        .map(|n| lower(&chain(n), 32).unwrap().words().len())
        .collect();
    // Each added instruction costs the same number of words.
    let (first, second) = (words[1] - words[0], words[2] - words[1]);
    assert_eq!(second, 2 * first, "{words:?}");
    assert!(first >= 1000, "{words:?}");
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
        let module = lower(&program.code, wave).unwrap();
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
        let result = spirv::emit_compute(&function, &plan, LOCAL);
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
            let result = spirv::emit_compute(&function, &plan, LOCAL);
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
        let result = spirv::emit_compute(&changed, &plan, LOCAL);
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
        let result = spirv::emit_compute(&changed, &plan, LOCAL);
        assert!(
            matches!(result, Err(Error::Unsupported { .. } | Error::Invalid(_))),
            "{name}: {result:?}"
        );
    }
    // Every case above is lowered when left unchanged.
    spirv::emit_compute(&function, &plan, LOCAL).unwrap();
}
