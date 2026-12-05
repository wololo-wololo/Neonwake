//! `startup-run`: the explicitly selected deferred-stop diagnostic execution
//! of a linked process inside the contained worker (docs/BOUNDED_STARTUP.md).
//! A completed protocol, including an entry that returns, is still reported
//! as untested: executing under deferred stops is not startup.
mod gpu_profile;
mod host_services;
mod record;
mod worker;

pub(crate) use worker::worker;

use self::record::{
    ENTRY_STARTED, FIRST_REACHED, FIRST_RETIRED, INITIALIZED, MAIN_BY_ENTRY, NONE, POOL_CLEANUP,
    PROVIDERS_FLAG, Record, STORAGE_CLEANUP, Stage,
};
use crate::startup::windows::{MAX_MODULES, PROVIDERS};
use nw_exec::init::MainOwner;
use nw_host::{
    evidence::PendingEvidence,
    worker::{ExitObservation, Limits, OutputState, Stop, run_worker_with_memory},
};
use nw_loader::container::sparse::LAYOUT_PAGE;
use std::{
    ffi::{OsStr, OsString},
    io::ErrorKind,
    path::absolute,
    process::ExitCode,
    time::Duration,
};

const SELECT: &str = "--deferred-stops";
const MAIN_INIT: &str = "--main-init";
const BUDGET: &str = "--budget";
const EVIDENCE: &str = "--evidence";
const COMPANION_PREINIT: &str = "--companion-preinit";
/// Option bit: shared preinit arrays delegated to their module's `DT_INIT`.
const DELEGATE_PREINIT_BIT: u8 = 1;
const SYSTEM_MODULES_BIT: u8 = 2;
const NATIVE_BIT: u8 = 4;
const ENGINE: &str = "--engine";
const SYSTEM_MODULES: &str = "--system-modules";
const GUEST_CPUS: &str = "--guest-cpus";
fn parse_cpus(value: &OsStr) -> Option<u8> {
    value
        .to_str()?
        .parse()
        .ok()
        .filter(|n| (1..=64).contains(n))
}
/// The loader's deferred-entry cap (`binding::MAX_DEFERRED`).
const MAX_DEFERRED_ENTRIES: u64 = nw_loader::container::binding::MAX_DEFERRED as u64;
/// Never-mapped deferred-stop region, inside the first 4 GiB slot that holds
/// no module and above the service entries. An explicit diagnostic choice.
const STOP_BASE: u64 = 0x2000_0000;
/// Catalog data storage, above the entire 64 MiB deferred-stop range and
/// below the thread pool. Kept separate from startup-check's object layout.
const OBJECT_BASE: u64 = 0x3000_0000;
// The largest deferred-stop region ends at or below the object region, and
// the largest object region ends at or below the pool, for every input.
const _: () = assert!(
    STOP_BASE + MAX_DEFERRED_ENTRIES * nw_loader::container::binding::DEFERRED_STRIDE
        <= OBJECT_BASE
        && OBJECT_BASE + nw_loader::container::sparse::linked::services::MAX_OBJECT_BYTES
            <= POOL_BASE
);
/// Persistent runtime state, outside the pool and all module slots.
const RUNTIME_BASE: u64 = 0x5000_0000;
/// Sparse virtual-memory arena above the diagnostic image slots, ending at
/// the low canonical user-address ceiling. Linking rejects image overlap;
/// reserving addresses allocates no backing and does not raise physical caps.
const VM_BASE: u64 = 64 << 30;
const VM_RESERVED: u64 = (1 << 47) - VM_BASE;
/// Diagnostic physical budgets, not a claim about retail hardware capacity.
const VM_DIRECT_BYTES: u64 = 6 << 30;
const VM_FLEXIBLE_BYTES: u64 = 64 << 20;
/// The thread pool's link-time reservation, also in the first slot.
const POOL_BASE: u64 = 0x4000_0000;
const POOL_RESERVED: u64 = 256 << 20;
/// Explicit diagnostic pool: slots, per-thread stack and guard bytes.
const POOL_SLOTS: usize = 4;
const STACK_BYTES: u64 = 1 << 20;
const GUARD_BYTES: u64 = LAYOUT_PAGE;
/// Explicit later-allocation capacity: the VM direct budget, the flexible
/// budget at its held factor, and 64 MiB for the pool's stacks and TLS blocks.
const HEADROOM: usize = (VM_DIRECT_BYTES
    + VM_FLEXIBLE_BYTES * nw_exec::services::vm::FLEXIBLE_HELD_FACTOR
    + (64 << 20)) as usize;
pub(super) const DEFAULT_BUDGET: u64 = 50_000_000;
const MAX_BUDGET: u64 = 1_000_000_000;
pub(super) const BUDGET_DEFAULT_MAX: u64 = MAX_BUDGET;
/// Guest run deadline inside the worker; the worker deadline is longer.
const RUN_TIMEOUT: Duration = Duration::from_secs(30);
const QUIESCENCE: Duration = Duration::from_secs(5);
const WORKER_TIMEOUT: Duration = Duration::from_secs(60);
/// Job per-process committed-memory limit of the worker.
const WORKER_MEMORY: usize = 8 << 30;
/// Neutral argv[0]; the authentic program name is unproven.
const PROGRAM: &str = "main";

/// Parsed parent options. Flags precede inputs; `--deferred-stops` is
/// required first, so the policy is always an explicit selection.
struct Options<'a> {
    native: bool,
    manifest: Option<&'a OsString>,
    system_modules: Option<&'a OsString>,
    gpu: Option<&'a OsString>,
    gpu_flag: &'static str,
    cpus: u8,
    main: MainOwner,
    delegate: bool,
    budget: u64,
    evidence: Option<&'a OsString>,
    inputs: &'a [OsString],
}

fn is_flag(arg: &OsString) -> bool {
    arg.to_string_lossy().starts_with("--")
}

fn parse(args: &[OsString]) -> Option<Options<'_>> {
    let (first, mut rest) = args.split_first()?;
    if first != SELECT {
        return None;
    }
    let mut options = Options {
        native: false,
        manifest: None,
        system_modules: None,
        gpu: None,
        gpu_flag: gpu_profile::FLAG,
        cpus: 0,
        main: MainOwner::EntryOwnsInitFini,
        // Shared preinit arrays belong to their module's DT_INIT by default
        // (docs/PREINIT_OWNERSHIP.md); `reject` is the strict library policy.
        delegate: true,
        budget: DEFAULT_BUDGET,
        evidence: None,
        inputs: &[],
    };
    let mut seen = [false; 9];
    while let [flag, value, tail @ ..] = rest
        && is_flag(flag)
    {
        let index = if flag == gpu_profile::PRESENT_FLAG {
            5
        } else {
            [
                PROVIDERS,
                MAIN_INIT,
                BUDGET,
                EVIDENCE,
                COMPANION_PREINIT,
                gpu_profile::FLAG,
                SYSTEM_MODULES,
                GUEST_CPUS,
                ENGINE,
            ]
            .iter()
            .position(|f| flag == f)?
        };
        if std::mem::replace(&mut seen[index], true) {
            return None;
        }
        match index {
            0 => options.manifest = Some(value),
            1 => {
                options.main = match value.to_str()? {
                    "entry" => MainOwner::EntryOwnsInitFini,
                    "loader" => MainOwner::Loader,
                    _ => return None,
                }
            }
            2 => {
                options.budget = value
                    .to_str()?
                    .parse()
                    .ok()
                    .filter(|b| (1..=MAX_BUDGET).contains(b))?
            }
            3 => options.evidence = Some(value),
            4 => {
                options.delegate = match value.to_str()? {
                    "reject" => false,
                    "delegate" => true,
                    _ => return None,
                }
            }
            6 => options.system_modules = Some(value),
            7 => options.cpus = parse_cpus(value)?,
            8 => {
                options.native = match value.to_str()? {
                    "native" => true,
                    "checked" => false,
                    _ => return None,
                }
            }
            _ => {
                gpu_profile::parse_flag(flag.to_str()?, value.to_str()?)?;
                options.gpu_flag = if flag == gpu_profile::PRESENT_FLAG {
                    gpu_profile::PRESENT_FLAG
                } else {
                    gpu_profile::FLAG
                };
                options.gpu = Some(value);
            }
        }
        rest = tail;
    }
    if rest.iter().any(is_flag) || !(1..=MAX_MODULES).contains(&rest.len()) {
        return None;
    }
    options.inputs = rest;
    Some(options)
}

fn unavailable(reason: &str) -> ExitCode {
    println!(
        r#"{{"startup":"untested","command":"startup-run","reason":"{reason}","execution":"not-attempted","guest_instructions":0}}"#
    );
    ExitCode::from(3)
}

/// A failure after the worker launched. The worker may have executed guest
/// instructions, so the line claims neither execution nor its absence.
fn unreported(reason: &str) -> ExitCode {
    println!(
        r#"{{"startup":"untested","command":"startup-run","reason":"{reason}","execution":"unreported"}}"#
    );
    ExitCode::from(3)
}

pub(crate) fn run(args: &[OsString]) -> ExitCode {
    let Some(options) = parse(args) else {
        eprintln!(
            "startup-run requires --deferred-stops [--engine checked|native] [--providers <manifest>] [--system-modules <manifest>] [--main-init entry|loader] [--companion-preinit reject|delegate] [--gpu-capture|--gpu-present <device:rgba8-srgb|bgra8-srgb:0xWORD>] [--guest-cpus <1..64>] [--budget <1..=1000000000>] [--evidence <new-file>], one main and at most 15 companions."
        );
        return ExitCode::from(2);
    };
    if options.gpu.is_some() && !cfg!(feature = "gpu") {
        return unavailable("gpu-feature-unavailable");
    }
    let Ok(paths) = options
        .inputs
        .iter()
        .map(absolute)
        .collect::<std::io::Result<Vec<_>>>()
    else {
        return unavailable("input-path-unavailable");
    };
    let Ok(manifest) = options.manifest.map(absolute).transpose() else {
        return unavailable("manifest-path-unavailable");
    };
    let Ok(system_modules) = options.system_modules.map(absolute).transpose() else {
        return unavailable("system-modules-path-unavailable");
    };
    let Ok(evidence) = options.evidence.map(absolute).transpose() else {
        return unavailable("evidence-path-unavailable");
    };
    // Create the evidence file before anything runs: an existing file, a
    // missing directory or any other refusal of the path never follows a run.
    let evidence = match evidence.as_deref().map(PendingEvidence::create).transpose() {
        Ok(evidence) => evidence,
        Err(error) => {
            return unavailable(match error.kind() {
                ErrorKind::AlreadyExists => "evidence-exists",
                ErrorKind::NotFound => "evidence-directory-unavailable",
                _ => "evidence-unavailable",
            });
        }
    };
    let Ok(executable) = std::env::current_exe() else {
        return unavailable("worker-path-unavailable");
    };
    let budget = options.budget.to_string();
    let cpus = options.cpus.to_string();
    let main = match options.main {
        MainOwner::EntryOwnsInitFini => "entry",
        MainOwner::Loader => "loader",
    };
    let mut args = vec![
        OsStr::new("__startup-run-worker"),
        OsStr::new(main),
        OsStr::new(if options.delegate {
            "delegate"
        } else {
            "reject"
        }),
        OsStr::new(&budget),
    ];
    if options.native {
        args.extend([OsStr::new(ENGINE), OsStr::new("native")]);
    }
    if let Some(gpu) = options.gpu {
        args.extend([OsStr::new(options.gpu_flag), gpu.as_os_str()]);
    }
    if options.cpus != 0 {
        args.extend([OsStr::new(GUEST_CPUS), OsStr::new(&cpus)]);
    }
    if let Some(path) = &system_modules {
        args.extend([OsStr::new(SYSTEM_MODULES), path.as_os_str()]);
    }
    if let Some(manifest) = &manifest {
        args.extend([OsStr::new(PROVIDERS), manifest.as_os_str()]);
    }
    args.extend(paths.iter().map(|p| p.as_os_str()));
    let run_worker = if options.native {
        nw_host::worker::run_native_broker_with_memory
    } else {
        run_worker_with_memory
    };
    let Ok(report) = run_worker(
        &executable,
        &args,
        Limits {
            timeout: WORKER_TIMEOUT,
            capture_bytes: 4096,
        },
        WORKER_MEMORY,
    ) else {
        return unavailable("worker-launch-failed");
    };
    let complete = matches!(report.stop, Stop::Exited)
        && matches!(report.exit, ExitObservation::Exited(0))
        && report.termination_request.is_none()
        && matches!(report.stdout.state, OutputState::Closed)
        && matches!(report.stderr.state, OutputState::Closed)
        && report.stdout.discarded == 0
        && report.stderr.discarded == 0
        && report.stderr.bytes.is_empty();
    let record = complete
        .then(|| Record::decode(&report.stdout.bytes))
        .flatten()
        .filter(|r| {
            r.counts[0] == paths.len() as u64
                && (r.flags & PROVIDERS_FLAG != 0) == manifest.is_some()
                && (r.flags & MAIN_BY_ENTRY != 0) == (options.main == MainOwner::EntryOwnsInitFini)
                && (r.options & DELEGATE_PREINIT_BIT != 0) == options.delegate
                && (r.options & SYSTEM_MODULES_BIT != 0) == system_modules.is_some()
                && (r.options & NATIVE_BIT != 0) == options.native
                && r.guest_cpus == u64::from(options.cpus)
                && r.counts[14] == options.budget
                && r.gpu[..3]
                    == options
                        .gpu
                        .and_then(|s| gpu_profile::parse_flag(options.gpu_flag, s.to_str()?))
                        .unwrap_or([0; 14])[..3]
        });
    let Some(record) = record else {
        // Never forward raw worker output or OS error text. The worker ran,
        // so whether it executed guest instructions is not known here.
        let reason = if matches!(report.stop, Stop::Deadline) {
            "worker-deadline"
        } else if !matches!(report.exit, ExitObservation::Exited(0)) {
            "worker-exit-failed"
        } else {
            "worker-protocol-incomplete"
        };
        return unreported(reason);
    };
    let has_evidence = evidence.is_some();
    if let Some(evidence) = evidence
        && evidence
            .commit(encode_evidence(&record).as_bytes())
            .is_err()
    {
        return unreported("evidence-write-failed");
    }
    print_public(&record, manifest.is_some(), has_evidence);
    ExitCode::from(3)
}

fn flag(record: &Record, bit: u8) -> bool {
    record.flags & bit != 0
}

fn print_public(record: &Record, providers: bool, evidence: bool) {
    let [native_blocks, native_instructions] = record.native;
    let engine = if record.options & NATIVE_BIT != 0 {
        "native-blocks"
    } else {
        "checked"
    };
    let backend = if record.options & NATIVE_BIT != 0 {
        "host"
    } else {
        "model"
    };
    let c = &record.counts;
    let providers = if providers { "manifest" } else { "none" };
    let main = if flag(record, MAIN_BY_ENTRY) {
        "entry"
    } else {
        "loader"
    };
    let execution = if record.stage == Stage::Run {
        "attempted"
    } else {
        "not-attempted"
    };
    let system_modules = if record.options & SYSTEM_MODULES_BIT != 0 {
        "explicit"
    } else {
        "none"
    };
    let direct_memory_bytes = VM_DIRECT_BYTES;
    let worker_memory_bytes = WORKER_MEMORY;
    let queued = record.gpu[11];
    let presented = record.gpu[12];
    let hidden = record.gpu[13];
    let guest_cpus = record.guest_cpus;
    let gpu_mode = gpu_profile::mode(&record.gpu);
    let gpu_format = gpu_profile::format(&record.gpu);
    let g = record.gpu;
    let cleanup = match g[4] {
        1 => "true",
        2 => "false",
        _ => "null",
    };
    println!(
        r#"{{"startup":"untested","command":"startup-run","policy":"deferred-stops","runtime_profile":"host-wall-monotonic-entropy","guest_cpu_count":{guest_cpus},"direct_memory_bytes":{direct_memory_bytes},"worker_memory_bytes":{worker_memory_bytes},"gpu_mode":"{gpu_mode}","gpu_format":"{gpu_format}","gpu_device_ordinal":{device},"gpu_installed":{installed},"gpu_cleanup":{cleanup},"gpu_submissions":{submissions},"captured_frames":{frames},"blank_flips":{blanks},"presented_frames":{presented},"queued_frames":{queued},"hidden_frames":{hidden},"stage":"{}","class":"{}","reason":"{}","phase":"{}","companion_preinit":"{}","delegated_preinit_modules":{},"execution":"{execution}","first_instruction_reached":{},"first_instruction_retired":{},"initialization_complete":{},"entry_started":{},"providers":"{providers}","system_modules":"{system_modules}","main_init":"{main}","modules":{},"input_bytes":{},"deferred_dependency_records":{},"deferred_entries":{},"deferred_trap_imports":{},"catalog_services":{},"initializer_calls_planned":{},"initializer_calls_completed":{},"stop_call_steps":{},"stop_call_budget_used":{},"code_ranges":{},"code_bytes":{},"stack_bytes":{},"tls_bytes":{},"step_budget":{},"pool_cleanup_failed":{},"storage_cleanup_failed":{},"private_evidence":{evidence},"worker_exit":0,"capture":"complete","backend":"{backend}","engine":"{engine}","native_blocks":{native_blocks},"native_instructions":{native_instructions},"placement":"diagnostic-4gib-slots","deadline_ms":{}}}"#,
        record.stage.label(),
        record.class.label(),
        record.code,
        record.phase,
        if record.options & DELEGATE_PREINIT_BIT != 0 {
            "delegate"
        } else {
            "reject"
        },
        record.delegated,
        flag(record, FIRST_REACHED),
        flag(record, FIRST_RETIRED),
        flag(record, INITIALIZED),
        flag(record, ENTRY_STARTED),
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
        c[8],
        c[9],
        c[10],
        c[11],
        c[12],
        c[13],
        c[14],
        flag(record, POOL_CLEANUP),
        flag(record, STORAGE_CLEANUP),
        WORKER_TIMEOUT.as_millis(),
        device = if g[0] == 0 {
            "null".to_owned()
        } else {
            g[1].to_string()
        },
        installed = g[3] != 0,
        submissions = g[5],
        frames = g[6],
        blanks = g[7],
    );
}

/// The private coordinates and public fields of one completed worker report.
fn encode_evidence(record: &Record) -> String {
    let p = &record.private;
    let engine = if record.options & NATIVE_BIT != 0 {
        "native-blocks"
    } else {
        "checked"
    };
    let opt = |v: u64| {
        if v == NONE {
            "null".to_owned()
        } else {
            v.to_string()
        }
    };
    let import_call = record.import_call.map_or_else(
        || "null".to_owned(),
        |call| {
            format!(
                "{{\"import_id\":{},\"rsp\":{},\"args\":{:?}}}",
                call.import.0, call.rsp.0, call.args
            )
        },
    );
    format!(
        "{{\"stage\":\"{}\",\"class\":\"{}\",\"reason\":\"{}\",\"phase\":\"{}\",\"flags\":{},\"options\":{},\"delegated\":{},\"counts\":{:?},\"elapsed_ms\":{},\"first_module\":{},\"first_offset\":{},\"stop_module\":{},\"stop_offset\":{},\"deferred_row_module\":{},\"deferred_row_symbol\":{},\"deferred_identity\":\"{}\",\"import_call\":{import_call},\"gpu\":{:?},\"guest_cpu_count\":{},\"engine\":\"{engine}\",\"native_blocks\":{},\"native_instructions\":{}}}\n",
        record.stage.label(),
        record.class.label(),
        record.code,
        record.phase,
        record.flags,
        record.options,
        record.delegated,
        &record.counts[..15],
        record.counts[15],
        opt(p[0]),
        opt(p[1]),
        opt(p[2]),
        opt(p[3]),
        opt(p[4]),
        opt(p[5]),
        record.identity,
        record.gpu,
        record.guest_cpus,
        record.native[0],
        record.native[1],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_evidence_distinguishes_native_selection_from_progress() {
        let mut record = Record::new(1, false, MainOwner::EntryOwnsInitFini, true, 10);
        for (options, counts, engine) in [
            (0, [0, 0], "checked"),
            (NATIVE_BIT, [0, 0], "native-blocks"),
            (NATIVE_BIT, [3, 17], "native-blocks"),
        ] {
            record.options = options;
            record.native = counts;
            let json = encode_evidence(&record);
            assert!(json.contains(&format!("\"engine\":\"{engine}\"")));
            assert!(json.contains(&format!("\"native_blocks\":{}", counts[0])));
            assert!(json.contains(&format!("\"native_instructions\":{}", counts[1])));
        }
    }

    #[test]
    fn affinity_option_and_wire_count_are_bounded_and_roundtrip() {
        for value in ["0", "65", "256", "-1", "x", ""] {
            let args = ["--deferred-stops", "--guest-cpus", value, "main"].map(OsString::from);
            assert!(parse(&args).is_none());
        }
        let repeated = [
            "--deferred-stops",
            "--guest-cpus",
            "1",
            "--guest-cpus",
            "2",
            "main",
        ]
        .map(OsString::from);
        assert!(parse(&repeated).is_none());
        for count in [1, 6, 64] {
            let count_text = count.to_string();
            let args =
                ["--deferred-stops", "--guest-cpus", &count_text, "main"].map(OsString::from);
            assert_eq!(parse(&args).unwrap().cpus, count);
            let mut r = Record::new(1, false, MainOwner::EntryOwnsInitFini, true, 10);
            r.guest_cpus = u64::from(count);
            assert_eq!(Record::decode(&r.encode()), Some(r.clone()));
            r.guest_cpus = 65;
            assert!(Record::decode(&r.encode()).is_none());
        }
    }

    #[test]
    fn options_require_the_explicit_policy_first_and_bounded_values() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        for bad in [
            args(&["a"]),
            args(&["--providers", "m", "--deferred-stops", "a"]),
            args(&["--deferred-stops"]),
            args(&["--deferred-stops", "--budget", "0", "a"]),
            args(&["--deferred-stops", "--budget", "1000000001", "a"]),
            args(&["--deferred-stops", "--main-init", "x", "a"]),
            args(&["--deferred-stops", "--budget", "5", "--budget", "6", "a"]),
            args(&["--deferred-stops", "--unknown", "v", "a"]),
            args(&["--deferred-stops", "--engine", "automatic", "a"]),
            args(&[
                "--deferred-stops",
                "--engine",
                "native",
                "--engine",
                "checked",
                "a",
            ]),
            args(&["--deferred-stops", "--companion-preinit", "yes", "a"]),
            // No loader-run or ignore policy exists for a shared array.
            args(&["--deferred-stops", "--companion-preinit", "loader", "a"]),
            args(&["--deferred-stops", "--companion-preinit", "ignore", "a"]),
            args(&["--deferred-stops", "--companion-preinit", "", "a"]),
            args(&["--deferred-stops", "a", "--budget", "5"]),
            args(&["--deferred-stops", "--evidence"]),
        ] {
            assert!(parse(&bad).is_none(), "{bad:?}");
        }
        let ok = args(&[
            "--deferred-stops",
            "--main-init",
            "loader",
            "--budget",
            "7",
            "--providers",
            "m",
            "--companion-preinit",
            "delegate",
            "main",
            "c",
        ]);
        let options = parse(&ok).unwrap();
        assert_eq!(options.main, MainOwner::Loader);
        assert_eq!(options.budget, 7);
        assert_eq!(options.manifest.unwrap(), "m");
        assert_eq!(options.inputs.len(), 2);
        assert!(options.delegate);
        let defaults = args(&["--deferred-stops", "main", "c1", "c2"]);
        let options = parse(&defaults).unwrap();
        assert_eq!(options.inputs.len(), 3);
        assert!(options.delegate);
        let strict = args(&["--deferred-stops", "--companion-preinit", "reject", "main"]);
        assert!(!parse(&strict).unwrap().delegate);
        assert_eq!(options.main, MainOwner::EntryOwnsInitFini);
        assert_eq!(options.budget, DEFAULT_BUDGET);
        assert!(options.manifest.is_none() && options.evidence.is_none());
        assert!(!options.native);
        let native = args(&["--deferred-stops", "--engine", "native", "main"]);
        assert!(parse(&native).unwrap().native);
    }

    #[test]
    fn dropping_evidence_leaves_a_replacement_at_its_original_path() {
        let root = std::env::temp_dir();
        let id = std::process::id();
        let path = root.join(format!("nw-evidence-replacement-{id}.json"));
        let renamed = root.join(format!("nw-evidence-renamed-{id}.json"));
        let evidence = PendingEvidence::create(&path).unwrap();
        std::fs::rename(&path, &renamed).unwrap();
        std::fs::write(&path, b"replacement").unwrap();

        drop(evidence);
        let replacement = std::fs::read(&path);
        let kept_original = renamed.exists();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&renamed);
        assert_eq!(replacement.unwrap(), b"replacement");
        assert!(!kept_original);
    }

    #[test]
    fn dropping_unwritten_evidence_removes_empty_file() {
        let path = std::env::temp_dir().join(format!(
            "nw-evidence-drop-sentinel-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let guard = PendingEvidence::create(&path).unwrap();
            assert!(path.exists());
            drop(guard);
        }
        assert!(
            !path.exists(),
            "dropping unwritten Evidence left file open/present"
        );
    }
}
