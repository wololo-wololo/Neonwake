use nw_loader::container::{Container, Error, Family, MAX_CONTAINER_BYTES};
use std::{ffi::OsStr, process::ExitCode};

pub(super) fn inspect(path: &OsStr, dynamic: bool) -> ExitCode {
    let not_attempted = if dynamic {
        r#", "dynamic_metadata":{"state":"not-attempted"}"#
    } else {
        ""
    };
    let bytes = match super::read_input(path, MAX_CONTAINER_BYTES) {
        Ok(bytes) => bytes,
        Err(_) => {
            println!(
                r#"{{"structure":"untested","payload_mapping":"not-attempted","reason":"input-unavailable","logical_file_bytes":null,"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"{not_attempted}}}"#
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
                r#"{{"structure":"{state}","payload_mapping":"not-attempted","reason":"{}","logical_file_bytes":null,"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"{not_attempted}}}"#,
                error.code()
            );
            return ExitCode::from(if error.unsupported() { 3 } else { 1 });
        }
    };
    let family = match container.family() {
        Family::Legacy => "legacy",
        Family::Newer => "newer",
    };
    let mut dynamic_summary = not_attempted.to_owned();
    let mut dynamic_exit = ExitCode::SUCCESS;
    let (mapping, program_summary) = match container.program_payloads() {
        Ok(view) => {
            if dynamic {
                match view.inspect_dynamic() {
                    Ok(metadata) => {
                        dynamic_summary = format!(
                            r#", "dynamic_metadata":{{"state":"checked-subset","records":{},"symbols":{},"names":{},"relocations":{},"tls_programs":{},"initialization_records":{},"unresolved_programs":{},"raw_attribute_records":{},"got_first_word_checked":{},"read_bytes":{},"binding":"not-attempted","program_semantics":"not-complete"}}"#,
                            metadata.dynamic_records(),
                            metadata.symbols().len(),
                            metadata.names().len(),
                            metadata.relocations().len(),
                            metadata.tls().len(),
                            metadata.initialization().len(),
                            metadata.unresolved_programs(),
                            metadata.attributes().len(),
                            metadata.got_address().is_some(),
                            metadata.read_bytes()
                        );
                    }
                    Err(error) => {
                        let state = if error.unsupported() {
                            "unsupported"
                        } else {
                            "rejected"
                        };
                        dynamic_summary = format!(
                            r#", "dynamic_metadata":{{"state":"{state}","reason":"{}"}}"#,
                            error.code()
                        );
                        dynamic_exit = ExitCode::from(if error.unsupported() { 3 } else { 1 });
                    }
                }
            }
            let (mut nonempty, mut covered, mut loads) = (0, 0, 0);
            for program in view
                .programs()
                .iter()
                .filter(|p| !p.file_range().is_empty())
            {
                nonempty += 1;
                covered += usize::from(program.is_covered());
                loads += usize::from(program.kind() == 1);
            }
            let section_state = if view.sections_absent() {
                "absent"
            } else {
                "unresolved"
            };
            let load_state = if loads == 0 { "empty" } else { "available" };
            let summary = format!(
                r#"{{"state":"checked","nonempty_ranges":{},"covered_ranges":{covered},"unavailable_ranges":{},"initialized_load_ranges":{loads},"initialized_load_bytes":"{load_state}","sections":"{section_state}"}}"#,
                nonempty,
                nonempty - covered,
            );
            (view.reconstruction_status(), summary)
        }
        Err(error) => (Err(error), r#"{"state":"not-attempted"}"#.to_owned()),
    };
    // A valid view whose non-owning ranges lack proven bytes is unavailable work,
    // not malformed input: missing LOAD owners already fail as MissingOwner.
    let (state, reason, output, exit) = match mapping {
        Ok(file_bytes) => ("mapped", "none", file_bytes.to_string(), ExitCode::SUCCESS),
        Err(error) if error.unsupported() || error == Error::MissingSource => (
            "unavailable",
            error.code(),
            "null".into(),
            ExitCode::from(3),
        ),
        Err(error) => ("rejected", error.code(), "null".into(), ExitCode::from(1)),
    };
    println!(
        r#"{{"structure":"valid","family":"{family}","entries":{},"programs":{},"payload_mapping":"{state}","reason":"{reason}","logical_file_bytes":{output},"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted","program_payloads":{program_summary}{dynamic_summary}}}"#,
        container.entry_count(),
        container.program_count()
    );
    if exit == ExitCode::SUCCESS {
        dynamic_exit
    } else {
        exit
    }
}
