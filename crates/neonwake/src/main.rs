#![forbid(unsafe_code)]

use std::{env, ffi::OsStr, fs::File, io::Read, process::ExitCode};

use nw_replay::json::{list, optional, quote};
use nw_replay::{
    Fixture, Injection, MAX_FILE_BYTES, MAX_RESULTS_BYTES, Report, Results, Verdict, matrix_json,
    replay,
};
use nw_vulkan::{Details, Profile};

mod module;
mod startup;

/// Reads at most one byte over `limit`, so the caller can reject larger input.
fn read_input(path: &OsStr, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut input = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut input)?;
    Ok(input)
}

fn run_replay(path: &OsStr, injection: Option<Injection>) -> ExitCode {
    // I/O errors are reduced to a reason code because their text may name a path.
    let report = match read_input(path, MAX_FILE_BYTES).map(|input| Fixture::parse(&input)) {
        Ok(Ok(fixture)) => replay(fixture, injection),
        Ok(Err(diagnostic)) => Report::rejected(diagnostic),
        Err(_) => Report::unavailable(),
    };
    println!("{}", report.to_json());
    exit_code(report.verdict)
}

fn exit_code(verdict: Verdict) -> ExitCode {
    match verdict {
        Verdict::Pass => ExitCode::SUCCESS,
        Verdict::Fail => ExitCode::from(1),
        Verdict::Untested => ExitCode::from(3),
    }
}

fn run_gpu_replay(path: &OsStr, device: usize) -> ExitCode {
    let report = match read_input(path, MAX_FILE_BYTES).map(|input| Fixture::parse(&input)) {
        Ok(Ok(fixture)) => nw_replay::replay_gpu(fixture, device),
        Ok(Err(diagnostic)) => Report::rejected(diagnostic),
        Err(_) => Report::unavailable(),
    };
    println!("{}", report.to_json());
    exit_code(report.verdict)
}

fn run_matrix(path: &OsStr) -> ExitCode {
    // As for replay, I/O errors are reduced to a reason code.
    let unavailable = (None, nw_replay::Reason::InputUnavailable);
    let (json, verdict) = match read_input(path, MAX_RESULTS_BYTES) {
        Ok(input) => matrix_json(Results::parse(&input).as_ref().map_err(|&error| error)),
        Err(_) => matrix_json(Err(unavailable)),
    };
    println!("{json}");
    exit_code(verdict)
}

fn details_json(details: &Details) -> String {
    let features = list(&details.features, |(name, supported)| {
        format!(r#"{{"name":{},"supported":{supported}}}"#, quote(name))
    });
    let formats = list(&details.formats, |(name, bits)| {
        format!(r#"{{"name":{},"optimal_tiling_bits":{bits}}}"#, quote(name))
    });
    let subgroup = format!(
        r#"{{"size":{},"min_size":{},"max_size":{},"stage_bits":{},"operation_bits":{},"required_size_stage_bits":{}}}"#,
        details.subgroup_size,
        details.min_subgroup_size,
        details.max_subgroup_size,
        details.subgroup_stages,
        details.subgroup_operations,
        details.required_subgroup_stages
    );
    let limits = format!(
        r#"{{"max_storage_buffer_range":{},"max_compute_shared_memory":{},"max_compute_workgroup_size":{:?},"max_compute_workgroup_invocations":{},"min_storage_buffer_alignment":{},"non_coherent_atom_size":{}}}"#,
        details.max_storage_buffer_range,
        details.max_compute_shared_memory,
        details.max_workgroup_size,
        details.max_workgroup_invocations,
        details.min_storage_buffer_alignment,
        details.non_coherent_atom_size
    );
    let missing = list(&details.missing, |name| quote(name));
    let mesh = optional(details.mesh.as_ref(), mesh_json);
    format!(
        r#"{{"missing":{missing},"features":{features},"subgroup":{subgroup},"quad_operations_in_all_stages":{},"limits":{limits},"mesh":{mesh},"waves":{},"formats":{formats}}}"#,
        details.quad_operations_in_all_stages,
        waves_json(details)
    )
}

/// `VK_EXT_mesh_shader` features and limits, with their Vulkan names.
fn mesh_json(mesh: &nw_vulkan::mesh::MeshProfile) -> String {
    let size = |s: [u32; 3]| format!("[{},{},{}]", s[0], s[1], s[2]);
    format!(
        concat!(
            r#"{{"meshShader":{},"taskShader":{},"maxMeshWorkGroupTotalCount":{},"#,
            r#""maxMeshWorkGroupCount":{},"maxMeshWorkGroupInvocations":{},"#,
            r#""maxMeshWorkGroupSize":{},"maxMeshSharedMemorySize":{},"#,
            r#""maxMeshPayloadAndSharedMemorySize":{},"maxMeshOutputMemorySize":{},"#,
            r#""maxMeshPayloadAndOutputMemorySize":{},"maxMeshOutputComponents":{},"#,
            r#""maxMeshOutputVertices":{},"maxMeshOutputPrimitives":{},"maxMeshOutputLayers":{},"#,
            r#""meshOutputPerVertexGranularity":{},"meshOutputPerPrimitiveGranularity":{},"#,
            r#""maxPreferredMeshWorkGroupInvocations":{},"#,
            r#""prefersLocalInvocationVertexOutput":{},"prefersLocalInvocationPrimitiveOutput":{},"#,
            r#""prefersCompactVertexOutput":{},"prefersCompactPrimitiveOutput":{}}}"#
        ),
        mesh.mesh_shader,
        mesh.task_shader,
        mesh.max_mesh_work_group_total_count,
        size(mesh.max_mesh_work_group_count),
        mesh.max_mesh_work_group_invocations,
        size(mesh.max_mesh_work_group_size),
        mesh.max_mesh_shared_memory_size,
        mesh.max_mesh_payload_and_shared_memory_size,
        mesh.max_mesh_output_memory_size,
        mesh.max_mesh_payload_and_output_memory_size,
        mesh.max_mesh_output_components,
        mesh.max_mesh_output_vertices,
        mesh.max_mesh_output_primitives,
        mesh.max_mesh_output_layers,
        mesh.mesh_output_per_vertex_granularity,
        mesh.mesh_output_per_primitive_granularity,
        mesh.max_preferred_mesh_work_group_invocations,
        mesh.prefers_local_invocation_vertex_output,
        mesh.prefers_local_invocation_primitive_output,
        mesh.prefers_compact_vertex_output,
        mesh.prefers_compact_primitive_output,
    )
}

/// The device's row of the wave-lowering matrix (`docs/WAVE_LOWERING.md`):
/// per stage and guest wave size, the selected lowering and whether it is
/// implemented, or the rejection with every failed constraint. Compute rows
/// are for the largest guest workgroup, 1024 threads.
fn waves_json(details: &Details) -> String {
    use nw_shader::{ssa::Stage, wave};
    let device = details.waves();
    let rows = [
        (Stage::Compute, 32),
        (Stage::Compute, 64),
        (Stage::Pixel, 32),
        (Stage::Pixel, 64),
        (Stage::Vertex, 32),
        (Stage::Vertex, 64),
        (Stage::Geometry, 32),
        (Stage::Geometry, 64),
    ];
    list(&rows, |&(stage, size)| {
        let result = match wave::select(stage, size, wave::MAX_GROUP_THREADS, &device) {
            Ok(lowering) => format!(
                r#""lowering":{},"implemented":{}"#,
                quote(&format!("{lowering:?}")),
                lowering.implemented()
            ),
            Err(rejection) => format!(r#""rejected":{}"#, quote(&format!("{rejection:?}"))),
        };
        format!(
            r#"{{"stage":{},"wave":{size},{result}}}"#,
            quote(&format!("{stage:?}"))
        )
    })
}

fn profile_json(profile: &Profile) -> String {
    let [major, minor, patch] = profile.api;
    format!(
        r#"{{"vendor":{},"device":{},"driver":{},"api":"{major}.{minor}.{patch}","base_profile_supported":{},"details":{}}}"#,
        profile.vendor,
        profile.device,
        profile.driver,
        profile.is_supported(),
        optional(profile.details.as_ref(), details_json)
    )
}

fn run_vulkan_info() -> ExitCode {
    let profiles = match nw_vulkan::discover() {
        Ok(profiles) => profiles,
        Err(error) => {
            eprintln!("Vulkan discovery is unavailable: {error:?}");
            return ExitCode::from(3);
        }
    };
    println!(r#"{{"devices":{}}}"#, list(&profiles, profile_json));
    if profiles.iter().any(Profile::is_supported) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    }
}

/// A check's error. A mesh rejection is shown with its text, which names the
/// failing constraint, such as `maxMeshOutputVertices 128 < required 256`.
fn error_text(error: &nw_vulkan::Error) -> String {
    match error {
        nw_vulkan::Error::UnsupportedMesh(rejection) => format!("UnsupportedMesh: {rejection}"),
        error => format!("{error:?}"),
    }
}

fn result_text(result: &Result<bool, nw_vulkan::Error>) -> String {
    match result {
        Ok(matched) => format!("Ok({matched})"),
        Err(error) => format!("Err({})", error_text(error)),
    }
}

fn run_vulkan_check(run: nw_vulkan::CheckRun) -> ExitCode {
    let checks = list(&run.results, |check| {
        let verdict = match check.tested() {
            true if check.passed() => Verdict::Pass,
            true => Verdict::Fail,
            false => Verdict::Untested,
        };
        format!(
            r#"{{"check":{},"verdict":{},"result":{},"validation_messages":{},"profile":{}}}"#,
            quote(check.name),
            quote(verdict.name()),
            quote(&result_text(&check.result)),
            list(&check.messages, |message| quote(message)),
            profile_json(&check.profile)
        )
    });
    let error = optional(run.error, |error| quote(&error_text(&error)));
    println!(r#"{{"setup_error":{error},"checks":{checks}}}"#);
    match run.passed() {
        Some(true) => ExitCode::SUCCESS,
        Some(false) => ExitCode::from(1),
        None => ExitCode::from(3),
    }
}

fn inspect(path: &OsStr, shader: bool) -> Result<(), &'static str> {
    // The OS error isn't shown, as it can name a path.
    let bytes = read_input(path, nw_shader::MAX_CODE_BYTES).map_err(|_| "Cannot read input.")?;
    let words = nw_shader::code_words(&bytes)
        .map_err(|_| "Input must contain 1 to 1048576 bytes of complete little-endian dwords.")?;
    if shader {
        let instructions =
            nw_shader::Instructions::new(&words).map_err(|_| "Invalid code size.")?;
        let mut count = 0;
        for result in instructions {
            match result {
                Ok(_) => count += 1,
                Err(error) => {
                    let pc = match error {
                        nw_shader::Error::Instruction { pc, .. }
                        | nw_shader::Error::UnsupportedOpcode { pc, .. } => pc,
                        _ => 0,
                    };
                    eprintln!("Shader inspection stopped at byte offset {pc}.");
                    return Err("Unsupported or truncated instruction.");
                }
            }
        }
        println!(
            "RDNA snapshot: {count} named instructions, {} dwords.\nLinear decoding only; this command does not compile or execute.",
            words.len()
        );
    } else {
        let packets = nw_gpu::Packets::new(&words).map_err(|_| "Invalid stream size.")?;
        let mut count = 0;
        for result in packets {
            match result {
                Ok(_) => count += 1,
                Err(error) => {
                    let offset = match error {
                        nw_gpu::Error::UnsupportedType { offset, .. }
                        | nw_gpu::Error::Truncated { offset, .. } => offset,
                        _ => 0,
                    };
                    eprintln!("PM4 inspection stopped at dword offset {offset}.");
                    return Err("Unsupported packet type or truncated packet.");
                }
            }
        }
        println!(
            "PM4 snapshot: {count} packets, {} dwords.\nFraming only; opcode payload semantics and execution are not validated.",
            words.len()
        );
    }
    Ok(())
}

fn compile_file(path: &OsStr) -> Result<(), &'static str> {
    // The OS error isn't shown, as it can name a path.
    let bytes = read_input(path, nw_shader::MAX_CODE_BYTES).map_err(|_| "Cannot read input.")?;
    if bytes.is_empty()
        || !bytes.len().is_multiple_of(4)
        || bytes.len() / 4 > nw_shader::memory::MAX_COMPILE_INSTRUCTIONS
    {
        return Err("Compilation requires 1 to 65536 bytes of complete dwords.");
    }
    let memory = nw_memory::Memory::new(bytes.len());
    let backing = memory
        .allocate(bytes.len())
        .map_err(|_| "Cannot allocate code backing.")?;
    let range = nw_memory::ByteRange::new(nw_memory::GuestVa(0x1000), bytes.len() as u64)
        .map_err(|_| "Invalid code range.")?;
    let mapping = memory
        .map(range, backing, 0, nw_memory::Protection::ReadWrite)
        .map_err(|_| "Cannot map code backing.")?;
    memory
        .lease(mapping)
        .map_err(|_| "Cannot lease code backing.")?
        .write(range.start(), &bytes)
        .map_err(|_| "Cannot populate code backing.")?;
    let snapshot = nw_shader::memory::Snapshot::capture(&memory, mapping, range)
        .map_err(|_| "Cannot capture code.")?;
    let mut options = nw_shader::translate::TranslateOptions::compute(32, 0);
    options.strict_mode_writes = true;
    let shader = nw_shader::memory::compile(snapshot, &options)
        .map_err(|_| "Shader compilation refused: malformed, unsupported, or over budget.")?;
    println!(
        "Verified SSA: {} CFG blocks, {} IR instructions.\nSynthetic profile: compute, wave32, no user SGPRs, code base 0x1000.\nNo SPIR-V emission or GPU execution.",
        shader.compiled.stats.cfg_blocks, shader.compiled.stats.instructions
    );
    Ok(())
}

fn run_tool(result: Result<(), &'static str>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

fn unsupported_command() -> ExitCode {
    // Do not echo arguments: they may contain a private title name or local path.
    eprintln!("Unsupported command. Use --help. Target-title execution is not implemented.");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let text: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
    match text[..] {
        [] | ["--help" | "-h"] => println!(
            "Neonwake Rust bootstrap\n\
             Usage: neonwake [--status | --version | --help]\n       \
             neonwake replay <fixture> [--inject missing-backing | skipped-work]\n       \
             neonwake replay-gpu <fixture> --device <index>\n       \
             neonwake matrix <results>\n       \
             neonwake vulkan-info | vulkan-check | vulkan-present\n       \
             neonwake inspect-shader | inspect-pm4 | compile-shader <file>\n\
             neonwake inspect-module <file> (non-executing container inspection)\n\
             neonwake inspect-dynamic <file> (non-executing checked metadata subset)\n\
             neonwake startup-check [--providers <manifest>] <main> [companions...] (bounded admission; no guest execution)\n\
             neonwake startup-run --deferred-stops [--engine checked|native] [--providers <manifest>] [--main-init entry|loader] [--companion-preinit reject|delegate] [--budget <n>] [--evidence <new-file>] <main> [companions...] (contained diagnostic execution; never startup)\n\
             Exit codes: 0 pass, 1 fail, 2 usage error, 3 untested"
        ),
        ["--version"] => println!("neonwake {}", env!("CARGO_PKG_VERSION")),
        ["--status"] => println!(
            "Stage: Rust bootstrap\nSynthetic replay: CPU oracle and bounded canonical-memory Vulkan execution\nGuest execution: Windows x64 authored fixtures only (nw-exec-probe)\nGraphics: Vulkan scheduling and host-authored offscreen checks\nTarget-title compatibility: unverified"
        ),
        ["inspect-shader", _] => return run_tool(inspect(&args[1], true)),
        ["inspect-pm4", _] => return run_tool(inspect(&args[1], false)),
        ["compile-shader", _] => return run_tool(compile_file(&args[1])),
        ["inspect-module", _] => return module::inspect(&args[1], false),
        ["inspect-dynamic", _] => return module::inspect(&args[1], true),
        ["startup-check", ..] => return startup::run(&args[1..]),
        #[cfg(all(windows, target_arch = "x86_64"))]
        ["__startup-check-worker", ..] => return startup::worker(&args[1..]),
        ["startup-run", ..] => return startup::execute(&args[1..]),
        #[cfg(all(windows, target_arch = "x86_64"))]
        ["__startup-run-worker", ..] => return startup::execute_worker(&args[1..]),
        ["vulkan-info"] => return run_vulkan_info(),
        ["vulkan-check"] => return run_vulkan_check(nw_vulkan::check_devices()),
        #[cfg(windows)]
        ["vulkan-present"] => return run_vulkan_check(nw_vulkan::check_presentation()),
        #[cfg(not(windows))]
        ["vulkan-present"] => {
            eprintln!("The presentation check needs Windows.");
            return ExitCode::from(3);
        }
        ["replay", _] => return run_replay(&args[1], None),
        ["replay-gpu", _, "--device", index] => {
            return match index.parse::<usize>() {
                Ok(index) => run_gpu_replay(&args[1], index),
                Err(_) => unsupported_command(),
            };
        }
        ["matrix", _] => return run_matrix(&args[1]),
        ["replay", _, "--inject", fault] => {
            return match Injection::parse(fault) {
                Some(injection) => run_replay(&args[1], Some(injection)),
                None => unsupported_command(),
            };
        }
        _ => return unsupported_command(),
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_vulkan::Error;
    use nw_vulkan::mesh::Rejection;

    #[test]
    fn check_results_name_the_failing_mesh_constraint() {
        let limit = Rejection::Limit {
            name: "maxMeshOutputVertices",
            device: 128,
            required: 256,
        };
        assert_eq!(
            result_text(&Err(Error::UnsupportedMesh(limit))),
            "Err(UnsupportedMesh: maxMeshOutputVertices 128 < required 256)"
        );
        assert_eq!(
            error_text(&Error::UnsupportedMesh(Rejection::Feature("meshShader"))),
            "UnsupportedMesh: meshShader is not supported"
        );
        // Other results keep their previous text.
        assert_eq!(result_text(&Ok(true)), "Ok(true)");
        assert_eq!(result_text(&Err(Error::Validation)), "Err(Validation)");
    }
}
