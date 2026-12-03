//! Admission only. A diagnostic linked image never becomes executable here.
use std::{ffi::OsString, process::ExitCode};

#[cfg(all(windows, target_arch = "x86_64"))]
mod windows;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) use windows::{run, worker};

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub(super) fn run(_: &[OsString]) -> ExitCode {
    unavailable("unsupported-host")
}

fn unavailable(reason: &str) -> ExitCode {
    println!(
        r#"{{"startup":"untested","reason":"{reason}","execution":"not-attempted","guest_instructions":0}}"#
    );
    ExitCode::from(3)
}
