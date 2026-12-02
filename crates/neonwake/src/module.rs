use nw_loader::container::{Container, Family, MAX_CONTAINER_BYTES};
use std::{ffi::OsStr, process::ExitCode};

pub(super) fn inspect(path: &OsStr) -> ExitCode {
    let bytes = match super::read_input(path, MAX_CONTAINER_BYTES) {
        Ok(bytes) => bytes,
        Err(_) => {
            println!(
                r#"{{"structure":"untested","payload_mapping":"not-attempted","reason":"input-unavailable","logical_file_bytes":null,"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"}}"#
            );
            return ExitCode::from(3);
        }
    };
    let container = match Container::parse(&bytes) {
        Ok(container) => container,
        Err(error) => {
            let state = if error.unsupported() {
                "unsupported"
            } else {
                "rejected"
            };
            println!(
                r#"{{"structure":"{state}","payload_mapping":"not-attempted","reason":"{}","logical_file_bytes":null,"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"}}"#,
                error.code()
            );
            return ExitCode::from(if error.unsupported() { 3 } else { 1 });
        }
    };
    let family = match container.family() {
        Family::Legacy => "legacy",
        Family::Newer => "newer",
    };
    let (state, reason, output, exit) = match container.payloads() {
        Ok(payloads) => (
            "mapped",
            "none",
            payloads.file_bytes().to_string(),
            ExitCode::SUCCESS,
        ),
        Err(error) if error.unsupported() => (
            "unavailable",
            error.code(),
            "null".into(),
            ExitCode::from(3),
        ),
        Err(error) => ("rejected", error.code(), "null".into(), ExitCode::from(1)),
    };
    println!(
        r#"{{"structure":"valid","family":"{family}","entries":{},"programs":{},"payload_mapping":"{state}","reason":"{reason}","logical_file_bytes":{output},"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"}}"#,
        container.entry_count(),
        container.program_count()
    );
    exit
}
