//! `startup-check` is admission only. `startup-run` is the separate, explicitly
//! selected deferred-stop diagnostic execution (docs/BOUNDED_STARTUP.md).
use std::{ffi::OsString, process::ExitCode};

#[cfg(all(windows, target_arch = "x86_64"))]
mod windows;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) use windows::{run, run::run as execute, run::worker as execute_worker, worker};

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub(super) fn run(_: &[OsString]) -> ExitCode {
    unavailable("unsupported-host")
}

/// Without the explicit policy selection the command is a usage error on
/// every host, as on Windows.
#[cfg(not(all(windows, target_arch = "x86_64")))]
pub(super) fn execute(args: &[OsString]) -> ExitCode {
    if args.first().is_none_or(|a| a != "--deferred-stops") {
        eprintln!("startup-run requires --deferred-stops first.");
        return ExitCode::from(2);
    }
    unavailable("unsupported-host")
}

fn unavailable(reason: &str) -> ExitCode {
    println!(
        r#"{{"startup":"untested","reason":"{reason}","execution":"not-attempted","guest_instructions":0}}"#
    );
    ExitCode::from(3)
}
