//! Authored `startup-run` command checks (docs/BOUNDED_STARTUP.md). Every
//! container is built by `test_fixtures`; no private input.
#![cfg(all(windows, target_arch = "x86_64"))]
#[path = "startup_run/byte_broadcast.rs"]
mod byte_broadcast;
#[path = "startup_run/gpu_capture.rs"]
mod gpu_capture;
#[path = "startup_run/host_services.rs"]
mod host_services;
#[path = "startup_run/import_evidence.rs"]
mod import_evidence;
#[path = "startup_run/memory.rs"]
mod memory;
#[path = "startup_run/mulx.rs"]
mod mulx;
#[path = "startup_run/pthread.rs"]
mod pthread;
#[path = "startup_run/runtime_objects.rs"]
mod runtime_objects;
#[path = "startup_run/semaphore.rs"]
mod semaphore;
#[path = "startup_run/system_modules.rs"]
mod system_modules;
#[path = "startup_run/vbroadcastf128.rs"]
mod vbroadcastf128;
#[path = "startup_run/vbroadcastsd.rs"]
mod vbroadcastsd;
#[path = "startup_run/vmovsd.rs"]
mod vmovsd;
use nw_loader::container::{
    sparse::{ModuleInput, ModulePlacement, Role, SparseProcessPlan},
    test_fixtures::{Extras, Spec, Sym, bytes_with},
};
use nw_memory::Backend;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
/// The command's diagnostic placement of the first input.
const BIAS: u64 = 1 << 32;

struct Temp(PathBuf);
impl Temp {
    fn path(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!(
            "nw-private-run-sentinel-{tag}-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
    fn new(contents: &[u8]) -> Self {
        let temp = Self::path("input");
        fs::write(&temp.0, contents).unwrap();
        temp
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn command(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .arg("startup-run")
        .args(args)
        .output()
        .unwrap()
}

/// A completed protocol: exit 3, no stderr, redacted single-line JSON.
fn report(args: &[&std::ffi::OsStr]) -> String {
    let output = command(args);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("sentinel"), "{text}");
    assert!(text.contains(r#""startup":"untested","command":"startup-run""#));
    text
}

/// A missing function (row 1) called through its JUMP_SLOT.
fn spec() -> Spec {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    let mut object = Sym::import();
    object.name = b"BCDEFGHIJKL#B#C".to_vec();
    object.kind = 1;
    spec.symbols.push(object);
    spec.relocs = vec![(7, 1), (6, 2)];
    spec
}

fn build(code: Vec<u8>) -> Vec<u8> {
    bytes_with(
        &spec(),
        Role::Main,
        &[],
        &Extras {
            code,
            ..Default::default()
        },
    )
}

#[test]
fn popcnt_executes_in_contained_launcher_and_retires_cleanly() {
    let input = Temp::new(&build(vec![
        0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff, // mov rax,-1
        0xf3, 0x48, 0x0f, 0xb8, 0xc0, // popcnt rax,rax
        0x75, 2, 0x0f, 0x0b, // nonzero source: jnz +2; ud2
        0x48, 0x83, 0xf8, 64, 0x74, 2, 0x0f, 0x0b, // count must be 64
        0x31, 0xc0, // xor eax,eax (sets PF)
        0xf3, 0x0f, 0xb8, 0xc0, // popcnt eax,eax
        0x74, 2, 0x0f, 0x0b, // zero source: jz +2; ud2
        0x7b, 2, 0x0f, 0x0b, // PF must clear: jnp +2; ud2
        0xc3,
    ]));
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--guest-cpus".as_ref(),
        "6".as_ref(),
        input.0.as_os_str(),
    ]);
    for field in [
        r#""class":"entry-returned""#,
        r#""guest_cpu_count":6"#,
        r#""initialization_complete":true,"entry_started":true"#,
        r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
}

/// `sub rsp,8; mov rcx,slot; mov rax,[rcx]; call rax; add rsp,8; ret`.
fn call(slot: u64) -> Vec<u8> {
    let mut c = vec![0x48, 0x83, 0xec, 8, 0x48, 0xb9];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8b, 0x01, 0xff, 0xd0, 0x48, 0x83, 0xc4, 8, 0xc3]);
    c
}

/// Every relocation target of `spec`'s module built with `extras`, in record
/// order, at the command's placement.
fn import_slots(spec: &Spec, extras: &Extras) -> Vec<u64> {
    let probe = bytes_with(spec, Role::Main, &[], extras);
    let plan = SparseProcessPlan::new(
        &[ModuleInput {
            bytes: &probe,
            placement: ModulePlacement {
                ordinal: 0,
                role: Role::Main,
                bias: BIAS,
            },
        }],
        Backend::Model,
        Default::default(),
    )
    .unwrap();
    plan.modules()[0]
        .metadata()
        .relocations()
        .iter()
        .map(|r| BIAS + r.target)
        .collect()
}

/// The function slot's address in the command's placement.
fn slot() -> u64 {
    let extras = Extras {
        code: call(0),
        ..Default::default()
    };
    import_slots(&spec(), &extras)[0]
}

#[test]
fn the_policy_must_be_selected_explicitly_before_any_input_is_read() {
    let input = Temp::new(&build(call(slot())));
    for args in [
        vec![input.0.as_os_str()],
        vec!["--budget".as_ref(), "5".as_ref(), input.0.as_os_str()],
        vec!["--deferred-stops".as_ref()],
        vec![
            "--deferred-stops".as_ref(),
            "--budget".as_ref(),
            "0".as_ref(),
            input.0.as_os_str(),
        ],
    ] {
        let output = command(&args);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn a_call_to_a_missing_function_is_a_recorded_deferred_import_stop() {
    let input = Temp::new(&build(call(slot())));
    let evidence = Temp::path("evidence");
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--evidence".as_ref(),
        evidence.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    for field in [
        r#""stage":"run","class":"deferred-import","reason":"missing-import","phase":"import""#,
        r#""execution":"attempted","first_instruction_reached":true,"first_instruction_retired":true"#,
        r#""initialization_complete":true,"entry_started":true"#,
        r#""deferred_entries":2,"deferred_trap_imports":1,"catalog_services":0"#,
        r#""stop_call_steps":4,"#,
        r#""private_evidence":true"#,
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
    // Coordinates and the identity reach only the new evidence file.
    assert!(!text.contains("deferred_row") && !text.contains("identity"));
    let private = fs::read_to_string(&evidence.0).unwrap();
    assert!(private.contains(r#""stop_module":null"#), "{private}");
    assert!(private.contains(r#""deferred_row_module":0"#), "{private}");
    assert!(private.contains(r#""deferred_row_symbol":1"#), "{private}");
    assert!(private.contains(r#""first_module":0,"first_offset":"#));
    // The identity value itself never reaches stdout, which is one line.
    let identity = private
        .split(r#""deferred_identity":""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    let nid = identity.split(':').next().unwrap();
    assert!(identity.contains(':') && nid.len() >= 8, "{private}");
    assert!(!text.contains(identity) && !text.contains(nid), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    // An existing evidence file is never overwritten; nothing runs.
    let again = report(&[
        "--deferred-stops".as_ref(),
        "--evidence".as_ref(),
        evidence.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(again.contains(r#""reason":"evidence-exists""#), "{again}");
    assert!(again.contains(r#""execution":"not-attempted""#));
    assert_eq!(fs::read_to_string(&evidence.0).unwrap(), private);
}

#[test]
fn an_evidence_file_that_cannot_be_created_refuses_before_anything_runs() {
    // The directory exists and the name does not, but Windows refuses to
    // create a file whose name contains `*`. Creating the evidence file is
    // part of the precheck, so the refusal is truthful: nothing executed.
    let input = Temp::new(&build(call(slot())));
    let evidence = Temp(std::env::temp_dir().join(format!(
        "nw-private-run-sentinel-*-{}.json",
        std::process::id()
    )));
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--evidence".as_ref(),
        evidence.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(
        text.contains(r#""reason":"evidence-unavailable","execution":"not-attempted""#),
        "{text}"
    );
}

#[test]
fn the_step_budget_stops_the_run_before_the_import() {
    let input = Temp::new(&build(call(slot())));
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--budget".as_ref(),
        "2".as_ref(),
        input.0.as_os_str(),
    ]);
    assert!(
        text.contains(r#""class":"budget-exhausted","reason":"execution-limit","phase":"budget""#),
        "{text}"
    );
    assert!(text.contains(r#""step_budget":2,"#), "{text}");
    assert!(text.contains(r#""private_evidence":false"#));
}

#[test]
fn a_refused_link_never_executes() {
    // A nonzero addend on the deferred function's slot refuses the link.
    let mut spec = spec();
    spec.relocs = vec![(1, 1)];
    let input = Temp::new(&nw_loader::container::test_fixtures::bytes_with_addends(
        &spec,
        Role::Main,
        &[8],
        0,
    ));
    let text = report(&["--deferred-stops".as_ref(), input.0.as_os_str()]);
    assert!(
        text.contains(r#""stage":"link","class":"refused-before-execution""#),
        "{text}"
    );
    assert!(text.contains(r#""execution":"not-attempted","first_instruction_reached":false"#));
    assert!(text.contains(r#""stop_call_steps":0,"#));
}

#[test]
fn companion_preinit_option_propagates_to_the_public_line() {
    let input = Temp::new(&build(call(slot())));
    for mode in ["reject", "delegate"] {
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--companion-preinit".as_ref(),
            mode.as_ref(),
            input.0.as_os_str(),
        ]);
        assert!(
            text.contains(&format!(
                r#""companion_preinit":"{mode}","delegated_preinit_modules":0,"#
            )),
            "{text}"
        );
    }
}

#[test]
fn exhaustion_after_initialization_does_not_report_entry_started() {
    let mut spec = spec();
    // Main starts at 0x8000, and its loader-owned DT_INIT at 0x8001.
    spec.attrs.push((12, 0x8001));
    let input = Temp::new(&bytes_with(
        &spec,
        Role::Main,
        &[],
        &Extras {
            code: vec![0xc3, 0xc3],
            ..Default::default()
        },
    ));
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--main-init".as_ref(),
        "loader".as_ref(),
        "--budget".as_ref(),
        "3".as_ref(),
        input.0.as_os_str(),
    ]);
    for field in [
        r#""class":"budget-exhausted""#,
        r#""first_instruction_retired":true"#,
        r#""initialization_complete":true,"entry_started":false"#,
        r#""initializer_calls_planned":1,"initializer_calls_completed":1"#,
        r#""stop_call_steps":0,"stop_call_budget_used":0"#,
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
}

#[test]
fn the_internal_worker_refuses_to_run_without_the_bounded_job() {
    let absent = Temp::path("absent-worker-input");
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .args(["__startup-run-worker", "entry", "delegate", "5"])
        .arg(&absent.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
