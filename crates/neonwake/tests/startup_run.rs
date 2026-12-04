//! Authored `startup-run` command checks (docs/BOUNDED_STARTUP.md). Every
//! container is built by `test_fixtures`; no private input.
#![cfg(all(windows, target_arch = "x86_64"))]
use nw_loader::container::{
    sparse::{ModuleInput, ModulePlacement, Role, SparseProcessPlan},
    test_fixtures::{Envelope, Extras, Spec, Sym, bytes_with},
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

/// `sub rsp,8; mov rcx,slot; mov rax,[rcx]; call rax; add rsp,8; ret`.
fn call(slot: u64) -> Vec<u8> {
    let mut c = vec![0x48, 0x83, 0xec, 8, 0x48, 0xb9];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8b, 0x01, 0xff, 0xd0, 0x48, 0x83, 0xc4, 8, 0xc3]);
    c
}

/// The function slot's address in the command's placement.
fn slot() -> u64 {
    relocation_target(call(0), 0)
}

/// The address relocation `index` patches when `code` is placed like the
/// command's first input. The code length never moves the data relocations.
fn relocation_target(code: Vec<u8>, index: usize) -> u64 {
    relocation_target_in(&build(code), index)
}

/// The address relocation `index` patches when `probe` is placed like the
/// command's first input.
fn relocation_target_in(probe: &[u8], index: usize) -> u64 {
    let plan = SparseProcessPlan::new(
        &[ModuleInput {
            bytes: probe,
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
    BIAS + plan.modules()[0].metadata().relocations()[index].target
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

/// The owner's pool and storage closed without error, on every outcome.
fn assert_torn_down(text: &str) {
    assert!(
        text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
        "{text}"
    );
}

/// `mov rcx,slot; mov rax,[rcx]; mov rax,[rax]; ret`: one load through the
/// object's GLOB_DAT slot.
fn load(slot: u64) -> Vec<u8> {
    let mut c = vec![0x48, 0xb9];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8b, 0x01, 0x48, 0x8b, 0x00, 0xc3]);
    c
}

#[test]
fn a_manifest_object_is_bound_and_readable_during_the_run() {
    let input = Temp::new(&build(load(relocation_target(load(0), 1))));
    // Unsupplied, the object is a never-mapped deferred entry: the load faults.
    let text = report(&["--deferred-stops".as_ref(), input.0.as_os_str()]);
    assert!(text.contains(r#""class":"guest-memory-fault""#), "{text}");
    assert_torn_down(&text);
    // Supplied by the catalog, it lives in the object region and the entry returns.
    let manifest = Temp::new(b"object StackGuard module 0x102 library 0x7 BCDEFGHIJKL\n");
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(
        text.contains(r#""stage":"run","class":"entry-returned""#),
        "{text}"
    );
    assert_torn_down(&text);
}

/// `mov rcx,slot; mov rax,[rcx]; mov rax,[rax]; test rax,rax; jnz ret; ud2;
/// ret`: returns only when the object's first word is nonzero, as FreeBSD
/// requires of an initialized stack guard.
fn guard_check(slot: u64) -> Vec<u8> {
    let mut c = vec![0x48, 0xb9];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[
        0x48, 0x8b, 0x01, 0x48, 0x8b, 0x00, 0x48, 0x85, 0xc0, 0x75, 0x02, 0x0f, 0x0b, 0xc3,
    ]);
    c
}

#[test]
fn the_bound_stack_guard_is_initialized_before_guest_code_reads_it() {
    let input = Temp::new(&build(guard_check(relocation_target(load(0), 1))));
    let manifest = Temp::new(b"object StackGuard module 0x102 library 0x7 BCDEFGHIJKL\n");
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(
        text.contains(r#""stage":"run","class":"entry-returned""#),
        "{text}"
    );
    assert_torn_down(&text);
}

#[test]
fn a_process_name_object_without_a_program_name_is_refused_before_execution() {
    // The run has no explicit program name, so the catalog refuses the
    // object instead of binding an invented string; nothing is read or run.
    let input = Temp::new(&build(load(relocation_target(load(0), 1))));
    let manifest = Temp::new(b"object ProcessName module 0x102 library 0x7 BCDEFGHIJKL\n");
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    for field in [
        r#""stage":"providers","class":"refused-before-execution","reason":"catalog-refused""#,
        r#""execution":"not-attempted","first_instruction_reached":false"#,
        r#""input_bytes":0,"deferred_dependency_records":0,"#,
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
    assert_torn_down(&text);
}

/// The process envelope's prefix after its size word: raw magic, revision
/// and SDK words, never interpreted by the run.
const ENVELOPE_HEAD: [u8; 16] = [0xa5; 16];

/// As [`build`], with a process parameter envelope of 24 bytes (size word
/// and prefix) placed immediately before the relocation targets.
fn build_with_envelope(code: Vec<u8>) -> Vec<u8> {
    bytes_with(
        &spec(),
        Role::Main,
        &[],
        &Extras {
            code,
            envelope: Some(Envelope {
                kind: 0x6100_0001,
                head: ENVELOPE_HEAD.to_vec(),
                fields: 0,
                extra: 0,
                repeat: 0,
            }),
            ..Default::default()
        },
    )
}

/// `sub rsp,8; mov rcx,slot; mov rax,[rcx]; call rax; add rsp,8;
/// mov rcx,expected; cmp rax,rcx; je ret; ud2; ret`: returns only when the
/// function through `slot` answers `expected`.
fn call_expecting(slot: u64, expected: u64) -> Vec<u8> {
    let mut c = call(slot);
    c.pop();
    c.extend_from_slice(&[0x48, 0xb9]);
    c.extend_from_slice(&expected.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x39, 0xc8, 0x74, 0x02, 0x0f, 0x0b, 0xc3]);
    c
}

const GETTER: &[u8] = b"service ProcessParameters module 0x102 library 0x7 ABCDEFGHIJK
module module 0x102
";

#[test]
fn guest_code_reads_the_admitted_process_envelope_through_the_run() {
    // The code length is fixed, so a probe locates the slot and envelope.
    let probe = build_with_envelope(call_expecting(0, 0));
    let slot = relocation_target_in(&probe, 0);
    let envelope = slot - 8 - ENVELOPE_HEAD.len() as u64;
    let input = Temp::new(&build_with_envelope(call_expecting(slot, envelope)));
    let manifest = Temp::new(GETTER);
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(
        text.contains(r#""stage":"run","class":"entry-returned""#),
        "{text}"
    );
    assert!(text.contains(r#""catalog_services":1,"#), "{text}");
    assert_torn_down(&text);
}

#[test]
fn the_process_parameter_getter_without_an_envelope_stops_the_run() {
    let input = Temp::new(&build(call(slot())));
    let manifest = Temp::new(GETTER);
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    // The getter stops the session instead of answering null.
    assert!(
        text.contains(r#""stage":"run","class":"execution-stop","reason":"unsupported-profile""#),
        "{text}"
    );
    assert_torn_down(&text);
}
