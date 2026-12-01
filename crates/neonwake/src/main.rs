#![forbid(unsafe_code)]

use std::{env, ffi::OsStr, fs::File, io::Read, process::ExitCode};

use nw_replay::json::{list, optional, quote};
use nw_replay::{Fixture, Injection, MAX_FILE_BYTES, Report, Verdict, replay};
use nw_vulkan::{CheckResult, Details, Profile};

fn read_input(path: &OsStr) -> std::io::Result<Vec<u8>> {
    let mut input = Vec::new();
    // One byte over the limit is enough for the parser to reject the input.
    File::open(path)?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut input)?;
    Ok(input)
}

fn run_replay(path: &OsStr, injection: Option<Injection>) -> ExitCode {
    // I/O errors are reduced to a reason code because their text may name a path.
    let report = match read_input(path).map(|input| Fixture::parse(&input)) {
        Ok(Ok(fixture)) => replay(fixture, injection),
        Ok(Err(diagnostic)) => Report::rejected(diagnostic),
        Err(_) => Report::unavailable(),
    };
    println!("{}", report.to_json());
    match report.verdict {
        Verdict::Pass => ExitCode::SUCCESS,
        Verdict::Fail => ExitCode::from(1),
        Verdict::Untested => ExitCode::from(3),
    }
}

fn details_json(details: &Details) -> String {
    let features = list(&details.features, |(name, supported)| {
        format!(r#"{{"name":{},"supported":{supported}}}"#, quote(name))
    });
    let formats = list(&details.formats, |(name, bits)| {
        format!(r#"{{"name":{},"optimal_tiling_bits":{bits}}}"#, quote(name))
    });
    let subgroup = format!(
        r#"{{"size":{},"min_size":{},"max_size":{},"stage_bits":{},"operation_bits":{}}}"#,
        details.subgroup_size,
        details.min_subgroup_size,
        details.max_subgroup_size,
        details.subgroup_stages,
        details.subgroup_operations
    );
    let limits = format!(
        r#"{{"max_storage_buffer_range":{},"max_compute_shared_memory":{},"min_storage_buffer_alignment":{},"non_coherent_atom_size":{}}}"#,
        details.max_storage_buffer_range,
        details.max_compute_shared_memory,
        details.min_storage_buffer_alignment,
        details.non_coherent_atom_size
    );
    let missing = list(&details.missing, |name| quote(name));
    format!(
        r#"{{"missing":{missing},"features":{features},"subgroup":{subgroup},"limits":{limits},"formats":{formats}}}"#
    )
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

fn vulkan_unavailable(error: nw_vulkan::Error) -> ExitCode {
    eprintln!("Vulkan check is untested: {error:?}");
    ExitCode::from(3)
}

fn run_vulkan_info() -> ExitCode {
    let profiles = match nw_vulkan::discover() {
        Ok(profiles) => profiles,
        Err(error) => return vulkan_unavailable(error),
    };
    println!(r#"{{"devices":{}}}"#, list(&profiles, profile_json));
    if profiles.iter().any(Profile::is_supported) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    }
}

/// Fails if any supported device fails. Unsupported devices are not tested.
fn run_vulkan_check() -> ExitCode {
    let checks = match nw_vulkan::check_devices() {
        Ok(checks) => checks,
        Err(error) => return vulkan_unavailable(error),
    };
    let report = list(&checks, |check| {
        let verdict = match check.profile.is_supported() {
            true if check.passed() => Verdict::Pass,
            true => Verdict::Fail,
            false => Verdict::Untested,
        };
        format!(
            r#"{{"check":{},"verdict":{},"result":{},"validation_messages":{},"profile":{}}}"#,
            quote(check.name),
            quote(verdict.name()),
            quote(&format!("{:?}", check.result)),
            list(&check.messages, |message| quote(message)),
            profile_json(&check.profile)
        )
    });
    println!(r#"{{"checks":{report}}}"#);
    let mut supported = checks.iter().filter(|check| check.profile.is_supported());
    if supported.clone().next().is_none() {
        ExitCode::from(3)
    } else if supported.all(CheckResult::passed) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn unsupported_command() -> ExitCode {
    // Do not echo arguments: they may contain a private title name or local path.
    eprintln!("Unsupported command. Use --help. Guest execution is not implemented.");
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
             neonwake vulkan-info | vulkan-check\n\
             Exit codes: 0 pass, 1 fail, 2 usage error, 3 untested"
        ),
        ["--version"] => println!("neonwake {}", env!("CARGO_PKG_VERSION")),
        ["--status"] => println!(
            "Stage: Rust bootstrap\nSynthetic replay: implemented (CPU only)\nGuest execution: not implemented\nGraphics: Vulkan device discovery and host-authored offscreen checks only\nTarget-title compatibility: unverified"
        ),
        ["vulkan-info"] => return run_vulkan_info(),
        ["vulkan-check"] => return run_vulkan_check(),
        ["replay", _] => return run_replay(&args[1], None),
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
