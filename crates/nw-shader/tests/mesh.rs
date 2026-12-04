// SPDX-License-Identifier: GPL-2.0-only

//! The mesh lowering of NGG primitive shaders (#88): `Native`, and
//! `Paired` for wave64 programs on 32-lane devices.
//!
//! Authored fixtures (`testing::ngg`) run in the interpreter against
//! expectations worked out from the subgroup alone; the emitted modules of
//! both lowerings are validated with `spirv-val` (ignored without the
//! Vulkan SDK) and executed by a small SPIR-V evaluator here, with the
//! host subgroup size each lowering requires (64 for `Native`, which no
//! device available runs: the NVIDIA devices have 32-lane subgroups only;
//! 32 for `Paired`).

#[path = "mesh/eval.rs"]
mod eval;
mod support;

use nw_gpu::ngg::{NggModule, OutputPrimitive, Passthrough, ProvokingVertex};
use nw_shader::{
    mesh::{MeshLowering, MeshPrimitive, MeshShape},
    spirv::{self, CONTROL_BINDING, Error, MAX_LDS_BYTES, Module, status},
    ssa::{Op, Stage},
    testing::{asm::*, compile_planned, ngg},
    wave::{WaveLowering, operations},
};

const NATIVE: WaveLowering = WaveLowering::Native { subgroup: 64 };

/// The lowerings of a wave64 program: the device picks one
/// (`mesh::select_mesh`).
const LOWERINGS: [WaveLowering; 2] = [NATIVE, WaveLowering::Paired];

fn native(waves: u32) -> MeshLowering {
    MeshLowering {
        wave: NATIVE,
        waves,
    }
}

fn lower_as(
    fixture: &ngg::Fixture,
    wave: WaveLowering,
    waves: u32,
) -> Result<Module, spirv::Error> {
    let (function, plan) =
        compile_planned(&fixture.code(), ngg::CODE_ADDRESS, &fixture.options()).unwrap();
    let shape = MeshShape::new(&fixture.module, MeshLowering { wave, waves }).unwrap();
    spirv::emit_mesh(&function, &plan, shape)
}

fn lower(fixture: &ngg::Fixture, waves: u32) -> Result<Module, spirv::Error> {
    lower_as(fixture, NATIVE, waves)
}

/// The host subgroup size a module's lowering requires.
fn subgroup(module: &Module) -> u32 {
    module
        .interface()
        .wave_lowering
        .and_then(WaveLowering::required_subgroup)
        .expect("a mesh module requires its subgroup size")
}

#[test]
fn fixtures_match_the_contract_in_the_interpreter() {
    for (fixture, waves) in ngg::all() {
        let function = fixture.compile().unwrap();
        let runs = ngg::run(&function, &fixture, waves).unwrap();
        assert!(!runs.absent_access, "{}", fixture.name);
        assert_eq!(
            ngg::finish(&fixture, &runs, waves),
            fixture.expected(waves),
            "{}",
            fixture.name
        );
    }
}

/// Runs `module` as the workgroup of `fixture`'s subgroup, its subgroups
/// in `order`, and reads back its mesh outputs.
fn evaluate(
    module: &Module,
    fixture: &ngg::Fixture,
    waves: u32,
    order: &[u32],
) -> Result<ngg::MeshOutput, String> {
    let mesh = module.interface().mesh.expect("a mesh module");
    let parsed = eval::Module::parse(module.words());
    let mut record = fixture.subgroup.record(waves);
    // Threads at or past T are absent lanes: their launch values read 0
    // whatever the record holds there.
    let layout = nw_shader::mesh::LaunchLayout {
        wave_size: ngg::WAVE,
        waves,
    };
    for k in 0..9 {
        for t in fixture.subgroup.threads()..waves * ngg::WAVE {
            record[layout.vgpr(k, t) as usize] = 0xBAD0_0000 | k << 12 | t;
        }
    }
    // The control buffer: the status word, then the user data the module
    // reads.
    let interface = module.interface();
    let user_data = fixture.knobs.user_data();
    let mut control = vec![0; interface.control_words() as usize];
    let read = interface.user_data_words as usize;
    for (i, &word) in user_data.iter().enumerate().take(read) {
        control[interface.user_data_word(i as u32) as usize] = word;
    }
    let host = subgroup(module);
    let run = eval::run(
        &parsed,
        host,
        waves,
        order,
        &[
            (mesh.launch_binding, &record[..]),
            (CONTROL_BINDING, &control[..]),
        ],
    )?;
    // Every subgroup passes the entry barrier, the program's s_barrier and
    // the final barrier.
    if run.barriers != 3 * waves {
        return Err(format!("{} workgroup barriers", run.barriers));
    }
    let (count, primitives) = run.mesh_outputs[0];
    let invocations = (waves * host) as usize;
    if run.mesh_outputs.len() != invocations
        || run.mesh_outputs.iter().any(|&o| o != (count, count))
        || primitives != count
    {
        return Err(format!("OpSetMeshOutputsEXT: {:?}", run.mesh_outputs));
    }
    let vector = |variable: Option<u32>, t: u32| -> Result<Option<[u32; 4]>, String> {
        let words: Vec<_> = (0..4)
            .map(|c| run.word(variable?, &[t, c]).map(|v| v as u32))
            .collect();
        match words.iter().flatten().count() {
            0 => Ok(None),
            4 => Ok(Some(std::array::from_fn(|c| words[c].unwrap()))),
            _ => Err(format!("slot {t} partially written")),
        }
    };
    let positions_variable = parsed.builtin_variable(0);
    let params_variable = parsed.location_variable(0);
    let (index_builtin, corners) = match mesh.shape.primitive {
        MeshPrimitive::Lines => (5295, 2),
        MeshPrimitive::Triangles => (5296, 3),
    };
    let indices = parsed.builtin_variable(index_builtin).ok_or("no indices")?;
    let cull = parsed.builtin_variable(5299).ok_or("no CullPrimitiveEXT")?;
    let mut output = ngg::MeshOutput {
        count,
        positions: Vec::new(),
        params: Vec::new(),
        primitives: Vec::new(),
        status: run
            .word(parsed.binding_variable(CONTROL_BINDING).unwrap(), &[0, 0])
            .unwrap_or(0) as u32,
    };
    for t in 0..count {
        output.positions.push(vector(positions_variable, t)?);
        output.params.push(vector(params_variable, t)?);
        let culled = run
            .word(cull, &[t])
            .ok_or(format!("primitive {t} unwritten"))?
            != 0;
        let mut c = [0; 3];
        for (k, corner) in c.iter_mut().enumerate().take(corners) {
            *corner = run
                .word(indices, &[t, k as u32])
                .ok_or(format!("primitive {t} unwritten"))? as u32;
        }
        if culled && c != [0; 3] {
            return Err(format!("culled primitive {t} names {c:?}"));
        }
        output.primitives.push((!culled).then_some(c));
    }
    Ok(output)
}

/// Panics with the first differing slots of two mesh outputs.
fn assert_same(name: &str, got: &ngg::MeshOutput, want: &ngg::MeshOutput) {
    if got == want {
        return;
    }
    let mut report = format!(
        "{name}: count {} / {}, status {:#x} / {:#x}",
        got.count, want.count, got.status, want.status
    );
    let slots = [
        ("position", &got.positions, &want.positions),
        ("param", &got.params, &want.params),
    ];
    for (what, a, b) in slots {
        for (t, (x, y)) in a
            .iter()
            .zip(b)
            .enumerate()
            .filter(|(_, (x, y))| x != y)
            .take(4)
        {
            report += &format!("\n{what} {t}: {x:?} / {y:?}");
        }
    }
    for (t, (x, y)) in got
        .primitives
        .iter()
        .zip(&want.primitives)
        .enumerate()
        .filter(|(_, (x, y))| x != y)
        .take(6)
    {
        report += &format!("\nprimitive {t}: {x:?} / {y:?}");
    }
    panic!("{report}");
}

/// The subgroups of a module in order, and in reverse: a value read
/// across subgroups without a barrier differs between them.
fn orders(waves: u32) -> [Vec<u32>; 2] {
    [(0..waves).collect(), (0..waves).rev().collect()]
}

/// Every fixture's emitted module, under each lowering, executed, produces
/// the interpreter's mesh outputs under the contract, whatever order its
/// subgroups run in.
#[test]
fn emitted_modules_produce_the_contracts_outputs() {
    for (fixture, waves) in ngg::all() {
        let function = fixture.compile().unwrap();
        let expected = ngg::finish(
            &fixture,
            &ngg::run(&function, &fixture, waves).unwrap(),
            waves,
        );
        for wave in LOWERINGS {
            let module = lower_as(&fixture, wave, waves)
                .unwrap_or_else(|e| panic!("{} {wave:?}: {e:?}", fixture.name));
            for order in orders(waves) {
                let name = format!("{} {wave:?} {order:?}", fixture.name);
                let output = evaluate(&module, &fixture, waves, &order)
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_same(&name, &output, &expected);
            }
        }
    }
}

/// `Paired` runs each guest wave's lanes 32-63 in slot 1: a module that
/// dropped slot 1's exports, or wrote them to slot 0's thread, would leave
/// the upper half of every wave unexported. The fixtures with more than 32
/// threads in a wave check that half; this checks they exist.
#[test]
fn paired_fixtures_reach_the_upper_half_of_a_wave() {
    let upper = ngg::all()
        .into_iter()
        .filter(|(f, _)| {
            let o = f.expected(f.subgroup.waves());
            o.positions
                .iter()
                .enumerate()
                .any(|(t, p)| t % 64 >= 32 && p.is_some())
        })
        .count();
    assert!(upper >= 10, "{upper} fixtures export from lanes 32-63");
}

/// No workgroup variable of a mesh module has an initializer: the guest
/// LDS is undefined at launch (contract §9.3), the module zeroes its own
/// state, and nothing needs `shaderZeroInitializeWorkgroupMemory`.
#[test]
fn mesh_workgroup_memory_has_no_initializer() {
    for (fixture, waves) in ngg::all() {
        for wave in LOWERINGS {
            workgroup_memory_has_no_initializer(
                &fixture,
                &lower_as(&fixture, wave, waves).unwrap(),
            );
        }
    }
}

fn workgroup_memory_has_no_initializer(fixture: &ngg::Fixture, module: &Module) {
    let words = module.words();
    let mut at = 5;
    let mut workgroup = 0;
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        // OpVariable with storage class Workgroup.
        if words[at] & 0xFFFF == 59 && words[at + 3] == 4 {
            workgroup += 1;
            assert_eq!(
                count, 4,
                "{}: an initialised workgroup variable",
                fixture.name
            );
        }
        at += count;
    }
    // LDS, the allocation words and the usability words.
    assert_eq!(workgroup, 3, "{}", fixture.name);
}

#[test]
#[ignore = "requires spirv-val from the Vulkan SDK"]
fn fixtures_validate_for_vulkan_1_3() {
    for (fixture, waves) in ngg::all() {
        for wave in LOWERINGS {
            let name = format!("{} {wave:?}", fixture.name);
            support::validate(&name, &lower_as(&fixture, wave, waves).unwrap());
        }
    }
}

/// The fixtures reach every case of the contract they are for: each
/// diagnostic, culled and kept primitives, partial and zero-count waves.
#[test]
fn fixtures_cover_the_contract() {
    let all = ngg::all();
    let output = |name: &str| {
        let (fixture, waves) = all
            .iter()
            .find(|(f, _)| f.name == name)
            .unwrap_or_else(|| panic!("{name}"));
        fixture.expected(*waves)
    };
    let kept = |o: &ngg::MeshOutput| o.primitives.iter().flatten().count();
    for name in [
        "two-requests",
        "no-request",
        "no-vertices",
        "requested-vertices-above-threads",
        "requested-primitives-above-threads",
        "export-before-request",
        "export-before-request-without-lane-0",
    ] {
        let o = output(name);
        assert_eq!(o.status, status::MESH_ALLOCATION, "{name}");
        assert_eq!(kept(&o), 0, "{name}");
    }
    for name in ["launch-mismatch", "launch-boundary"] {
        let o = output(name);
        assert_eq!(o.status, status::MESH_LAUNCH, "{name}");
        assert_eq!(kept(&o), 0, "{name}");
    }
    assert_eq!(output("fewer-vertices").status, status::MESH_INDEX);
    assert_eq!(output("unexported-parameter").status, status::UNDEFINED);
    for name in [
        "null-primitives",
        "nan-position",
        "fewer-primitives",
        "fewer-vertices",
    ] {
        let o = output(name);
        assert!(kept(&o) > 0 && kept(&o) < o.count as usize, "{name}");
    }
    for (name, count, primitives) in [
        ("lds-barrier-200v-256p", 256, 256),
        ("lds-barrier-65v-3p", 65, 3),
        ("zero-vertex-waves", 150, 150),
        ("passthrough-no-message", 60, 60),
        ("no-message-256", 256, 256),
        ("request-without-lane-0", 100, 100),
        ("request-from-wave-1", 100, 100),
        ("request-at-start-from-wave-1", 100, 100),
    ] {
        let o = output(name);
        assert_eq!((o.count, o.status), (count, 0), "{name}");
        assert_eq!(kept(&o), primitives, "{name}");
    }
    // Infinite positions are kept: every primitive the NaN culls is kept.
    let nan = output("nan-position");
    for name in ["infinite-position", "negative-infinite-position"] {
        let o = output(name);
        assert_eq!(o.status, 0, "{name}");
        assert!(kept(&o) > kept(&nan), "{name}");
        assert!(
            o.positions
                .iter()
                .flatten()
                .any(|p| p[0] >> 23 & 0xFF == 0xFF)
        );
    }
    // Absent lanes' launch values read 0: param0.z is v5 of each wave's
    // last lane.
    let partial = output("lds-barrier-65v-3p");
    assert_eq!(partial.params[64].unwrap()[2], 0);
    assert_ne!(partial.params[0].unwrap()[2], 0);
    // Provoking last rotates each primitive's corners.
    type Rotation = fn([u32; 3]) -> [u32; 3];
    let rotations: [(&str, Rotation); 2] = [
        ("LineStrip", |c| [c[1], c[0], 0]),
        ("TriStrip", |c| [c[2], c[0], c[1]]),
    ];
    for (output_type, rotated) in rotations {
        let last = format!("{output_type}-Last");
        let (a, b) = (output(&format!("{output_type}-First")), output(&last));
        assert!(kept(&a) > 0);
        for (x, y) in a.primitives.iter().zip(&b.primitives) {
            assert_eq!(x.map(rotated), *y, "{last}");
        }
    }
}

/// An explicit all-lane EXEC makes every operand of this export uniform.
/// Paired still writes the position of each present guest lane.
#[test]
fn paired_performs_uniform_exports_in_both_slots() {
    let fixture = ngg::Fixture {
        name: "uniform position export".into(),
        module: ngg::module(
            OutputPrimitive::TriStrip,
            ProvokingVertex::First,
            Passthrough::NoMessage,
        ),
        subgroup: ngg::list(64, 22, 3, true),
        knobs: ngg::Knobs::default(),
    };
    let mut code = vec![
        sopp(0x0A, 0),                      // s_barrier
        sop1(0x04, EXEC_LO, inline_neg(1)), // s_mov_b64 exec, -1
        vop1(OP_V_MOV_B32, 20, F_ONE),
    ];
    code.extend(exp(12, 0xF, [20, 20, 20, 20], true, false));
    code.push(S_ENDPGM);
    let (function, plan) = compile_planned(&code, ngg::CODE_ADDRESS, &fixture.options()).unwrap();
    let export = function
        .values
        .iter()
        .find(|value| matches!(value.op, Op::Export(attr) if attr.target == 12))
        .unwrap();
    let mut constants = vec![Some(u64::from(1f32.to_bits())); 4];
    constants.push(Some(1));
    assert_eq!(
        export
            .args
            .iter()
            .map(|&arg| function.as_const(arg))
            .collect::<Vec<_>>(),
        constants,
    );
    let waves = fixture.subgroup.waves();
    let count = fixture.subgroup.threads();
    assert_eq!((waves, count), (1, 64));
    let expected = ngg::MeshOutput {
        count,
        positions: vec![Some([1f32.to_bits(); 4]); count as usize],
        params: vec![None; count as usize],
        primitives: vec![None; count as usize],
        status: 0,
    };
    for wave in LOWERINGS {
        let shape = MeshShape::new(&fixture.module, MeshLowering { wave, waves }).unwrap();
        let module = spirv::emit_mesh(&function, &plan, shape).unwrap();
        let output = evaluate(&module, &fixture, waves, &[0]).unwrap();
        assert_same(&format!("{} {wave:?}", fixture.name), &output, &expected);
    }
}

/// The words of every `OpExecutionMode` of `module`: mode, then literals.
fn execution_modes(module: &Module) -> Vec<Vec<u32>> {
    let words = module.words();
    let mut at = 5;
    let mut modes = Vec::new();
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        if words[at] & 0xFFFF == 16 {
            modes.push(words[at + 2..at + count].to_vec());
        }
        at += count;
    }
    modes
}

/// A module declares the local size `[S, waves, 1]` for the lowering's host
/// subgroup S, `T_max = waves * W` vertices and primitives of the stage's
/// type, and requires what the Vulkan mesh gate checks.
#[test]
fn modules_declare_their_limits_and_requirements() {
    for (output, mode) in [
        (OutputPrimitive::LineStrip, 5269),
        (OutputPrimitive::TriStrip, 5298),
    ] {
        for (wave, waves) in LOWERINGS
            .into_iter()
            .flat_map(|w| (1..=4).map(move |n| (w, n)))
        {
            let host = wave.required_subgroup().unwrap();
            let fixture = ngg::Fixture {
                name: format!("{output:?}"),
                module: ngg::module(output, ProvokingVertex::First, Passthrough::Off),
                subgroup: ngg::list(10, 10, 3, false),
                knobs: ngg::Knobs::default(),
            };
            let module = lower_as(&fixture, wave, waves).unwrap();
            let t_max = 64 * waves;
            let modes = execution_modes(&module);
            for expected in [
                vec![17, host, waves, 1],
                vec![26, t_max],
                vec![5270, t_max],
                vec![mode],
            ] {
                assert!(modes.contains(&expected), "{expected:?} in {modes:?}");
            }
            let r = module.interface().mesh_requirements().unwrap();
            assert_eq!(r.local_size, [host, waves, 1]);
            assert_eq!((r.output_vertices, r.output_primitives), (t_max, t_max));
            // Position, one u32x4 parameter, and CullPrimitiveEXT.
            assert_eq!(r.output_components, 12);
            assert_eq!(r.vertex_output_bytes, 32);
            assert_eq!(r.primitive_output_bytes, 16);
            // LDS, the allocation words and one usability word per thread.
            assert_eq!(r.shared_memory_bytes, ngg::LDS_BYTES + 4 * (4 + t_max));
            assert_eq!(r.subgroup_size, Some(host));
            assert!(r.full_subgroups && r.maximal_reconvergence);
            assert!(!r.zero_initialize_workgroup_memory);
            let basic = operations::BASIC | operations::BALLOT;
            assert_eq!(r.subgroup_operations & basic, basic);
        }
    }
}

#[test]
fn sparse_mesh_parameter_spans_locations_without_charging_empty_outputs() {
    let mut stage = ngg::module(
        OutputPrimitive::TriStrip,
        ProvokingVertex::First,
        Passthrough::NoMessage,
    );
    stage.exports.param_count_minus_one = 31;
    for (param, components) in [(0, 12), (31, 136)] {
        let mut code = vec![vop1(OP_V_MOV_B32, 20, F_ONE)];
        code.extend(exp(32 + param, 0xF, [20; 4], false, false));
        code.extend(exp(12, 0xF, [20; 4], true, false));
        code.push(S_ENDPGM);
        let lowering = MeshLowering {
            wave: WaveLowering::Paired,
            waves: 1,
        };
        let module = lower_code_as(&code, &stage, lowering).unwrap();
        let interface = module.interface();
        assert_eq!(interface.params, 1 << param);
        let required = interface.mesh_requirements().unwrap();
        assert_eq!(required.output_components, components);
        assert_eq!(required.vertex_output_bytes, 32);
        assert_eq!(required.primitive_output_bytes, 16);
    }
}

/// `code` lowered as the fixtures' stage, `module`, with `waves` waves:
/// `Err` names the translation's or the emitter's refusal.
fn lower_code(code: &[u32], module: &NggModule, waves: u32) -> Result<Module, String> {
    lower_code_as(
        code,
        module,
        MeshLowering {
            wave: NATIVE,
            waves,
        },
    )
}

fn lower_code_as(
    code: &[u32],
    module: &NggModule,
    lowering: MeshLowering,
) -> Result<Module, String> {
    let options = nw_shader::translate::TranslateOptions::ngg(module);
    let (function, plan) = compile_planned(code, ngg::CODE_ADDRESS, &options)?;
    spirv::emit_mesh(&function, &plan, MeshShape::new(module, lowering).unwrap())
        .map_err(|e| format!("{e:?}"))
}

/// What slice 1 cannot lower is refused by name, never emitted.
#[test]
fn unsupported_programs_and_shapes_are_rejected() {
    let module = ngg::module(
        OutputPrimitive::TriStrip,
        ProvokingVertex::First,
        Passthrough::Off,
    );
    let refused = |code: &[u32], what: &str| match lower_code(code, &module, 1) {
        Err(e) => assert!(e.contains(what), "{what}: {e}"),
        Ok(_) => panic!("{what} lowered"),
    };
    // Messages other than GS_ALLOC_REQ: the plan refuses GS (2) and
    // GS_DONE (3), the emitter the rest.
    refused(&[sopp(0x10, 2), S_ENDPGM], "sendmsg 0x2");
    refused(&[sopp(0x10, 3), S_ENDPGM], "sendmsg 0x3");
    for message in [1, 0x109, 10] {
        refused(&[sopp(0x10, message), S_ENDPGM], "");
    }
    // Exports of other targets: pos1, mrt0, and a primitive without its
    // first component.
    let mut pos1 = exp(13, 0xF, [0, 1, 2, 3], true, false).to_vec();
    pos1.push(S_ENDPGM);
    refused(&pos1, "export target13 ");
    let mut mrt = exp(0, 0xF, [0, 1, 2, 3], true, false).to_vec();
    mrt.push(S_ENDPGM);
    refused(&mrt, "export target0 ");
    let mut prim = exp(20, 0x2, [0, 1, 0, 0], true, false).to_vec();
    prim.push(S_ENDPGM);
    refused(&prim, "export target20 ");
    // An exit an invocation can take before the barrier: the waves would
    // not all arrive.
    let early = [
        sopc(0x06, 8, inline_u32(0)), // s_cmp_eq_u32 s8, 0
        branch(SOPP_CBRANCH_SCC1, 1),
        sopp(0x0A, 0), // s_barrier
        S_ENDPGM,
    ];
    refused(&early, "SkippableBarrier");
    // More LDS than a workgroup has, and wave counts past 256 threads.
    let mut big = module;
    big.lds_bytes = MAX_LDS_BYTES + 512;
    assert_eq!(
        lower_code(&[S_ENDPGM], &big, 1).err(),
        Some(format!("{:?}", Error::LdsSize(MAX_LDS_BYTES + 512)))
    );
    for wave in LOWERINGS {
        for waves in [0, 5, 1 << 26, (1 << 26) + 1, u32::MAX] {
            assert_eq!(
                lower_code_as(&[S_ENDPGM], &module, MeshLowering { wave, waves }).err(),
                Some(format!("{:?}", Error::WaveLowering(wave)))
            );
        }
        assert!(lower_code_as(&[S_ENDPGM], &module, MeshLowering { wave, waves: 4 }).is_ok());
    }
    // Paired pairs the lanes of wave64 programs only, and the quad and
    // one-lane lowerings are not mesh lowerings.
    let mut wave32 = module;
    wave32.wave = nw_gpu::ngg::WaveSize::Wave32;
    for wave in [WaveLowering::Paired, WaveLowering::Native { subgroup: 64 }] {
        assert_eq!(
            lower_code_as(&[S_ENDPGM], &wave32, MeshLowering { wave, waves: 1 }).err(),
            Some(format!("{:?}", Error::WaveLowering(wave)))
        );
    }
    for wave in [WaveLowering::QuadWave, WaveLowering::LaneWave] {
        assert_eq!(
            lower_code_as(&[S_ENDPGM], &module, MeshLowering { wave, waves: 1 }).err(),
            Some(format!("{:?}", Error::WaveLowering(wave)))
        );
    }
    // A compute function is not a mesh stage.
    let options = nw_shader::translate::TranslateOptions::compute(64, 0);
    let (function, plan) = compile_planned(&[S_ENDPGM], ngg::CODE_ADDRESS, &options).unwrap();
    assert_eq!(
        spirv::emit_mesh(
            &function,
            &plan,
            MeshShape::new(&module, native(1)).unwrap()
        )
        .err(),
        Some(Error::Stage(Stage::Compute))
    );
    // No rectangle primitive in a mesh shader, and no points in slice 1.
    for output in [OutputPrimitive::RectList, OutputPrimitive::PointList] {
        let mut other = module;
        other.output = output;
        assert!(MeshShape::new(&other, native(1)).is_none());
    }
}

#[test]
fn allocation_requires_both_counts_to_be_zero_together() {
    for (vertices, primitives, want) in [
        (0, 0, 0),
        (0, 40, status::MESH_ALLOCATION),
        (40, 0, status::MESH_ALLOCATION),
        (40, 40, 0),
    ] {
        let fixture = ngg::Fixture {
            name: format!("allocation-{vertices}-{primitives}"),
            module: ngg::module(
                OutputPrimitive::TriStrip,
                ProvokingVertex::First,
                Passthrough::Off,
            ),
            subgroup: ngg::list(40, 40, 3, false),
            knobs: ngg::Knobs {
                requests: 1,
                vertex_delta: 40 - vertices,
                primitive_delta: 40 - primitives,
                ..ngg::Knobs::default()
            },
        };
        let module = lower(&fixture, 1).unwrap();
        let output = evaluate(&module, &fixture, 1, &[0]).unwrap();
        assert_eq!(output.status, want, "{}", fixture.name);
    }
}
