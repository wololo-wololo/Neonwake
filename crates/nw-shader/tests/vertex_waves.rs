// SPDX-License-Identifier: GPL-2.0-only

//! Lane-wave vertex modules and passthrough NGG (#8 WP4a): each vertex is a
//! guest wave whose only lane is lane 0. Expected values are the triangle's
//! hand-written positions and attribute 0 from `graphics_programs`.

use nw_shader::interp::{ExportRecord, Machine};
use nw_shader::spirv::{Error, Module};
use nw_shader::ssa::{Function, Op, SystemValue};
use nw_shader::testing::asm::*;
use nw_shader::testing::compile_planned;
use nw_shader::testing::graphics_programs::{CODE_ADDRESS, PARAMS, POSITIONS};
use nw_shader::testing::vertex_waves as w;
use nw_shader::translate::{PassthroughLaunch, TranslateOptions};
use nw_shader::wave::WaveLowering;

/// The words each vertex exports to `target`, with its EXEC bit.
fn target(exports: &[ExportRecord], target: u8) -> Vec<([u32; 4], bool)> {
    let records: Vec<_> = exports.iter().filter(|e| e.attr.target == target).collect();
    assert_eq!(records.len(), 1, "one export to target {target}");
    records[0].lanes.clone()
}

/// The triangle's position and attribute 0 of each vertex, as exported.
fn triangle() -> [Vec<([u32; 4], bool)>; 2] {
    let lanes = |values: [[f32; 4]; 3]| {
        values
            .iter()
            .map(|v| (v.map(f32::to_bits), true))
            .collect::<Vec<_>>()
    };
    [lanes(POSITIONS), lanes(PARAMS)]
}

fn passthrough() -> Function {
    w::compile(&w::passthrough(), &w::passthrough_options()).unwrap()
}

#[test]
fn passthrough_vertices_are_one_lane_waves_that_draw_the_triangle() {
    let exports = w::run_lanes(&passthrough(), 3, |_| Vec::new()).unwrap();
    assert_eq!([target(&exports, 12), target(&exports, 32)], triangle());
    // The primitive export is the launch primitive, by every vertex.
    let primitive = target(&exports, 20);
    assert!(
        primitive
            .iter()
            .all(|&(words, exec)| words[0] == w::PRIMITIVE && exec)
    );
}

#[test]
fn optimisation_leaves_no_lane_operation_and_an_unconditional_primitive() {
    let f = passthrough();
    let live = |f: &Function| {
        f.values
            .iter()
            .filter(|d| d.block.is_some())
            .map(|d| d.op)
            .collect::<Vec<_>>()
    };
    for op in live(&f) {
        assert!(
            !matches!(
                op,
                Op::LaneId
                    | Op::Ballot
                    | Op::InverseBallot
                    | Op::ReadLane
                    | Op::Shuffle
                    | Op::SystemValue(SystemValue::Unprovided(_))
            ),
            "{op:?} left"
        );
    }
    let export = f
        .values
        .iter()
        .find(|d| d.block == Some(f.entry) && matches!(d.op, Op::Export(e) if e.target == 20))
        .expect("the primitive export in the entry block");
    assert_eq!(f.as_const(*export.args.last().unwrap()), Some(1));
}

/// The probes depend on how the guest packs vertices into waves: packed
/// three to a wave they are not 0, so attribute 0's x and y differ there,
/// while the position does not.
#[test]
fn packed_waves_change_only_the_probes() {
    let [positions, params] = triangle();
    let packed = w::run_packed(3).unwrap();
    assert_eq!(target(&packed, 12), positions);
    let packed = target(&packed, 32);
    assert_ne!(packed, params);
    for (got, want) in packed.iter().zip(&params) {
        assert_eq!(got.0[2..], want.0[2..]);
    }
}

#[test]
fn a_read_of_another_lane_is_zero_and_left_for_the_device() {
    let f = w::compile(&w::absent_lane(), &w::vertex_options(64)).unwrap();
    assert!(
        f.values
            .iter()
            .any(|d| d.block.is_some() && d.op == Op::ReadLane)
    );
    let exports = w::run_lanes(&f, 3, |_| Vec::new()).unwrap();
    assert_eq!([target(&exports, 12), target(&exports, 32)], triangle());
    w::module(&w::absent_lane(), &w::vertex_options(64)).unwrap();
}

/// The probes in a hardware vertex program, optimised (the lane operations
/// fold away) and not (they stay for the emitter), give the triangle.
#[test]
fn hardware_vertex_probes_are_zero_with_and_without_optimisation() {
    for wave in [32, 64] {
        for optimize in [true, false] {
            let options = w::probe_options(wave, optimize);
            let f = w::compile(&w::lane_probes(), &options).unwrap();
            let lane_ops = f
                .values
                .iter()
                .filter(|d| d.block.is_some())
                .filter(|d| {
                    matches!(
                        d.op,
                        Op::LaneId | Op::Ballot | Op::InverseBallot | Op::ReadLane
                    )
                })
                .count();
            assert_eq!(lane_ops == 0, optimize, "wave{wave} optimize {optimize}");
            let exports = w::run_lanes(&f, 3, |_| Vec::new()).unwrap();
            assert_eq!(
                [target(&exports, 12), target(&exports, 32)],
                triangle(),
                "wave{wave} optimize {optimize}"
            );
            w::module(&w::lane_probes(), &options).unwrap();
        }
    }
}

/// `OpCapability` operands and `OpExecutionMode` modes of a module.
fn capabilities_and_modes(module: &Module) -> (Vec<u32>, Vec<u32>) {
    let words = module.words();
    let (mut capabilities, mut modes) = (Vec::new(), Vec::new());
    let mut at = 5;
    while at < words.len() {
        let (count, opcode) = ((words[at] >> 16) as usize, words[at] & 0xFFFF);
        match opcode {
            17 => capabilities.push(words[at + 1]),
            16 => modes.push(words[at + 2]),
            _ => {}
        }
        at += count.max(1);
    }
    (capabilities, modes)
}

#[test]
fn vertex_modules_use_no_subgroup_operation() {
    let modules = [
        w::module(&w::passthrough(), &w::passthrough_options()).unwrap(),
        w::module(&w::absent_lane(), &w::vertex_options(64)).unwrap(),
        w::module(&w::absent_lane(), &w::vertex_options(32)).unwrap(),
        w::module(&w::lane_probes(), &w::probe_options(64, false)).unwrap(),
        w::module(&w::lane_probes(), &w::probe_options(32, false)).unwrap(),
    ];
    for module in modules {
        let interface = module.interface();
        assert_eq!(interface.wave_lowering, Some(WaveLowering::LaneWave));
        assert!(!interface.shuffle);
        let (capabilities, modes) = capabilities_and_modes(&module);
        // GroupNonUniform* are 61..=68; MaximallyReconvergesKHR is 6023.
        assert!(
            capabilities.iter().all(|c| !(61..=68).contains(c)),
            "{capabilities:?}"
        );
        assert!(!modes.contains(&6023));
    }
}

/// The passthrough program with `edit` applied to its code.
fn edited(edit: impl FnOnce(&mut Vec<u32>)) -> Result<Module, String> {
    let mut code = w::passthrough();
    edit(&mut code);
    w::module(&code, &w::passthrough_options())
}

/// Index of the primitive export in [`w::passthrough`].
fn primitive_export() -> usize {
    let code = w::passthrough();
    let prim = exp(20, 1, [0; 4], true, false);
    (0..code.len())
        .find(|&i| code[i..].starts_with(&prim))
        .unwrap()
}

fn passthrough_error(result: Result<Module, String>) -> String {
    let error = result.expect_err("refused");
    assert!(error.starts_with("Passthrough("), "{error}");
    error
}

#[test]
fn the_primitive_must_be_the_unmodified_launch_primitive() {
    let error = passthrough_error(edited(|code| {
        code.insert(0, vop2(0x1D, 0, inline_u32(1), 0)); // v_xor_b32 v0, 1, v0
    }));
    // The xor is the read the rule names.
    assert!(error.contains("other than by its export"), "{error}");
}

#[test]
fn the_primitive_export_must_export_the_launch_primitive() {
    let error = passthrough_error(edited(|code| {
        let at = primitive_export();
        code.insert(at, vop1(0x01, 0, inline_u32(7))); // v_mov_b32 v0, 7
    }));
    assert!(error.contains("unmodified"), "{error}");
}

#[test]
fn the_primitive_export_must_be_unconditional() {
    let error = passthrough_error(edited(|code| {
        let at = primitive_export();
        code.insert(at, vopc(0xD2, inline_u32(1), 5)); // v_cmpx_eq_u32 1, v5
    }));
    assert!(error.contains("unconditional"), "{error}");
}

/// A branch before the export puts it in a later block, with EXEC restored
/// to the launch value.
#[test]
fn the_primitive_export_must_be_in_the_entry_block() {
    let error = passthrough_error(edited(|code| {
        let at = primitive_export();
        let region = [
            sop1(0x04, 6, EXEC_LO),        // s_mov_b64 s[6:7], exec
            vopc(0xD2, inline_u32(1), 5),  // v_cmpx_eq_u32 1, v5
            branch(0x08, 1),               // s_cbranch_execz past the move
            vop1(0x01, 14, inline_u32(0)), // v_mov_b32 v14, 0
            sop1(0x04, EXEC_LO, 6),        // s_mov_b64 exec, s[6:7]
        ];
        code.splice(at..at, region);
    }));
    assert!(
        error.contains("unconditional in the entry block"),
        "{error}"
    );
}

#[test]
fn the_primitive_is_exported_once() {
    let error = passthrough_error(edited(|code| {
        let at = primitive_export();
        let prim = exp(20, 1, [0; 4], true, false);
        code.splice(at..at, prim);
    }));
    assert!(error.contains("more than once"), "{error}");
}

#[test]
fn the_primitive_is_read_only_by_its_export() {
    let error = passthrough_error(edited(|code| {
        let end = code.len() - 1;
        code.splice(end..end, exp(33, 0xF, [0; 4], false, false)); // exp param1 v0
    }));
    assert!(error.contains("other than"), "{error}");
}

#[test]
fn a_primitive_export_needs_the_launch_primitive() {
    let mut code = w::absent_lane();
    code.splice(0..0, exp(20, 1, [0; 4], true, false));
    let error = passthrough_error(w::module(&code, &w::vertex_options(64)));
    // v0 is the vertex index here, so the first rule refuses it.
    assert!(
        error.contains("not the launch primitive, unmodified"),
        "{error}"
    );
}

#[test]
fn unprovided_launch_registers_and_other_messages_are_refused() {
    // The primitive id (v2) is not a host vertex input.
    let read_v2 = edited(|code| {
        let end = code.len() - 1;
        code.insert(end - 4, vop2(0x1C, 14, vgpr(2), 14)); // v_or_b32 v14, v2, v14
    });
    let error = read_v2.unwrap_err();
    assert!(error.contains("Unprovided"), "{error}");
    // GS_ALLOC_REQ is the only message.
    let message = edited(|code| {
        let at = code.iter().position(|&word| word == sopp(0x10, 9)).unwrap();
        code[at] = sopp(0x10, 2);
    });
    assert!(message.unwrap_err().contains("Unsupported"));
}

#[test]
fn passthrough_errors_name_their_rule() {
    // `Error::Passthrough` carries the reason.
    let error = Error::Passthrough("the primitive is exported more than once");
    assert!(format!("{error:?}").contains("more than once"));
}

/// Index of `GS_ALLOC_REQ` (`s_sendmsg 9`) in [`w::passthrough`].
fn allocation() -> usize {
    w::passthrough()
        .iter()
        .position(|&word| word == sopp(0x10, 9))
        .unwrap()
}

#[test]
fn gs_alloc_req_is_sent_once_for_one_vertex_and_one_primitive() {
    let missing = passthrough_error(edited(|code| {
        code.remove(allocation());
    }));
    assert!(missing.contains("exactly one GS_ALLOC_REQ"), "{missing}");
    let twice = passthrough_error(edited(|code| {
        let at = allocation();
        code.insert(at, sopp(0x10, 9));
    }));
    assert!(twice.contains("exactly one GS_ALLOC_REQ"), "{twice}");
    // M0 asking for no vertex and no primitive.
    let empty = passthrough_error(edited(|code| {
        let at = allocation();
        code.insert(at, s_mov_b32(M0, inline_u32(0)));
    }));
    assert!(empty.contains("one vertex and one primitive"), "{empty}");
}

#[test]
fn gs_alloc_req_needs_the_launch_primitive() {
    let mut code = w::absent_lane();
    code.splice(0..0, [s_mov_b32(M0, LITERAL), 1 | 1 << 12, sopp(0x10, 9)]);
    let error = passthrough_error(w::module(&code, &w::vertex_options(64)));
    assert!(
        error.contains("GS_ALLOC_REQ without a passthrough launch primitive"),
        "{error}"
    );
}

#[test]
fn the_primitive_export_is_one_done_dword() {
    for (enable, done) in [(3, true), (1, false)] {
        let error = passthrough_error(edited(|code| {
            let at = primitive_export();
            let prim = exp(20, enable, [0; 4], done, false);
            code[at..at + 2].copy_from_slice(&prim);
        }));
        assert!(error.contains("one done dword"), "{error}");
    }
}

/// User data starts at s8 in a passthrough launch, and the resource plan
/// takes it from there.
#[test]
fn passthrough_user_data_starts_at_s8() {
    let mut code = w::passthrough();
    let at = w::prologue().len() + w::probes().len();
    code.insert(at, vop2(0x1C, 18, 9, 18)); // v_or_b32 v18, s9, v18
    let mut options = TranslateOptions::ngg_passthrough(PassthroughLaunch {
        user_sgprs: 2,
        ..w::LAUNCH
    })
    .unwrap();
    options.strict_mode_writes = true;
    let (f, plan) = compile_planned(&code, CODE_ADDRESS, &options).unwrap();
    assert!(
        f.values
            .iter()
            .any(|d| d.block.is_some() && d.op == Op::UserData(1))
    );
    assert_eq!((plan.user_data_base(), plan.user_data_count()), (8, 2));
    w::module(&code, &options).unwrap();
}

/// An optimised vertex function is a one-lane wave's: the interpreter
/// refuses to run it with more lanes.
#[test]
fn an_optimised_vertex_function_runs_only_as_a_one_lane_wave() {
    let f = passthrough();
    assert!(f.one_lane);
    let mut m = Machine::new(64, 3);
    let error = m.run(&f).unwrap_err().to_string();
    assert!(error.contains("one-lane"), "{error}");
    let mut options = w::passthrough_options();
    options.optimize = false;
    assert!(!w::compile(&w::passthrough(), &options).unwrap().one_lane);
}

/// `v_readlane` masks its lane to the wave, so lane 64 is lane 0: each
/// vertex adds its own index to the bits of attribute 0's x and y.
#[test]
fn a_lane_past_the_wave_is_masked_to_lane_zero() {
    for wave in [32, 64] {
        let f = w::compile(&w::read_lane(64), &w::vertex_options(wave)).unwrap();
        assert!(
            !f.values
                .iter()
                .any(|d| d.block.is_some() && d.op == Op::ReadLane)
        );
        let exports = w::run_lanes(&f, 3, |_| Vec::new()).unwrap();
        let [positions, params] = triangle();
        assert_eq!(target(&exports, 12), positions);
        for (vertex, (got, want)) in target(&exports, 32).iter().zip(&params).enumerate() {
            let raised = [want.0[0] + vertex as u32, want.0[1] + vertex as u32];
            assert_eq!(got.0[..2], raised, "wave{wave} vertex {vertex}");
            assert_eq!(got.0[2..], want.0[2..], "wave{wave} vertex {vertex}");
        }
    }
}

/// A branch before `GS_ALLOC_REQ` puts it, and the export after it, in a
/// later block: the message is checked first.
#[test]
fn gs_alloc_req_must_be_in_the_entry_block() {
    let error = passthrough_error(edited(|code| {
        let at = allocation();
        let region = [
            sop1(0x04, 6, EXEC_LO),        // s_mov_b64 s[6:7], exec
            vopc(0xD2, inline_u32(1), 5),  // v_cmpx_eq_u32 1, v5
            branch(0x08, 1),               // s_cbranch_execz past the move
            vop1(0x01, 14, inline_u32(0)), // v_mov_b32 v14, 0
            sop1(0x04, EXEC_LO, 6),        // s_mov_b64 exec, s[6:7]
        ];
        code.splice(at..at, region);
    }));
    assert!(error.contains("GS_ALLOC_REQ is not one vertex"), "{error}");
}

/// The most user data a passthrough launch can have, 63 words, ends at s70,
/// below VCC (s106); a larger count is refused.
#[test]
fn passthrough_user_data_stays_below_vcc() {
    let options = |user_sgprs| {
        TranslateOptions::ngg_passthrough(PassthroughLaunch {
            user_sgprs,
            ..w::LAUNCH
        })
    };
    let most = options(63).unwrap();
    let last = most.sgprs.iter().map(|&(register, _)| register).max();
    assert_eq!(last, Some(70));
    assert!(options(64).is_none());
}

/// The passthrough prologue's count-based EXEC (`s_lshr_b64 exec, -1, 64 -
/// n`) at both ends of 1 <= n <= 64 on the guest's packed wave: n = 1
/// enables lane 0 only, and n = 64 (a shift of 0) every lane. Every lane
/// below the primitive count exports the launch primitive unmodified, and
/// every lane below the vertex count its position.
#[test]
fn count_based_exec_covers_one_and_sixty_four() {
    for (vertices, primitives) in [(1, 1), (64, 64), (64, 1), (3, 64)] {
        let exports = w::run_counts(vertices, primitives).unwrap();
        let positions = target(&exports, 12);
        assert_eq!(positions.len(), vertices as usize);
        assert!(
            positions.iter().all(|&(_, exec)| exec),
            "{vertices}/{primitives}"
        );
        let primitive = target(&exports, 20);
        for (lane, &(words, exec)) in primitive.iter().enumerate() {
            assert_eq!(exec, (lane as u32) < primitives, "lane {lane}");
            assert_eq!(words[0], w::PRIMITIVE, "lane {lane}");
        }
    }
}
