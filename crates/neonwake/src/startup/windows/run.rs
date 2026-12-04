//! `startup-run`: the explicitly selected deferred-stop diagnostic execution
//! of a linked process inside the contained worker (docs/BOUNDED_STARTUP.md).
//! A completed protocol, including an entry that returns, is still reported
//! as untested: executing under deferred stops is not startup.
use super::{MAX_MODULES, PROVIDERS, Reason, SERVICE_BASE, plan_inputs, providers, read_inputs};
use nw_exec::{
    Error as ExecError,
    init::{InitCaps, InitModule, MainOwner, Ownership, State},
    linking::{StaticTls, TlsProfile},
    machine::Phase,
    services::{
        InitializedEntry, ReadLimits, Registry, RunLimits, StartupError, StartupFailure,
        catalog::Catalog, waits,
    },
    startup::{self, AdmissionError, CleanupError, Profile, SessionError, StartupOwner},
    tls::{ArgBlock, EntryRequest, PoolConfig, TlsCaps, TlsLayout},
};
use nw_host::worker::{ExitObservation, Limits, OutputState, Stop, run_worker_with_memory};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::{
    linkage::{DeclarationKind, LinkageReport, Outcome},
    sparse::{LAYOUT_PAGE, Role, SparseProcessPlan, linked::services::Layout},
};
use nw_memory::{ByteRange, GuestVa};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{ErrorKind, Write},
    num::NonZeroU64,
    path::{Path, absolute},
    process::ExitCode,
    time::{Duration, Instant},
};

const VERSION: &[u8; 8] = b"NWRUN001";
const RECORD_BYTES: usize = 320;
/// Private stopping-import identity text at `[256..320]`.
const IDENTITY_AT: usize = 256;
const IDENTITY_BYTES: usize = 64;
const CODE_BYTES: usize = 48;
const PHASE_BYTES: usize = 16;
const COUNTS: usize = 16;
const PRIVATE: usize = 6;
const NONE: u64 = u64::MAX;
const SELECT: &str = "--deferred-stops";
const MAIN_INIT: &str = "--main-init";
const BUDGET: &str = "--budget";
const EVIDENCE: &str = "--evidence";
const COMPANION_PREINIT: &str = "--companion-preinit";
/// gABI `DT_PREINIT_ARRAY`.
const PREINIT_TAG: u64 = 32;
/// The loader's deferred-entry cap (`binding::MAX_DEFERRED`).
const MAX_DEFERRED_ENTRIES: u64 = nw_loader::container::binding::MAX_DEFERRED as u64;
/// Never-mapped deferred-stop region, inside the first 4 GiB slot that holds
/// no module and above the service entries. An explicit diagnostic choice.
const STOP_BASE: u64 = 0x2000_0000;
/// The thread pool's link-time reservation, also in the first slot.
const POOL_BASE: u64 = 0x4000_0000;
const POOL_RESERVED: u64 = 256 << 20;
/// Explicit diagnostic pool: slots, per-thread stack and guard bytes.
const POOL_SLOTS: usize = 4;
const STACK_BYTES: u64 = 1 << 20;
const GUARD_BYTES: u64 = LAYOUT_PAGE;
/// Explicit later-allocation capacity for the pool's stacks and TLS blocks.
const HEADROOM: usize = 64 << 20;
pub(super) const DEFAULT_BUDGET: u64 = 50_000_000;
const MAX_BUDGET: u64 = 1_000_000_000;
/// Guest run deadline inside the worker; the worker deadline is longer.
const RUN_TIMEOUT: Duration = Duration::from_secs(30);
const QUIESCENCE: Duration = Duration::from_secs(5);
const WORKER_TIMEOUT: Duration = Duration::from_secs(60);
/// Job per-process committed-memory limit of the worker.
const WORKER_MEMORY: usize = 4 << 30;
/// Neutral argv[0]; the authentic program name is unproven.
const PROGRAM: &[u8] = b"main";

/// Where the run stopped. Execution stages are only reached in order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u8)]
enum Stage {
    Input,
    Providers,
    Plan,
    Link,
    Admission,
    Lifecycle,
    Dispatcher,
    Run,
}
impl Stage {
    const ALL: [Self; 8] = [
        Self::Input,
        Self::Providers,
        Self::Plan,
        Self::Link,
        Self::Admission,
        Self::Lifecycle,
        Self::Dispatcher,
        Self::Run,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Providers => "providers",
            Self::Plan => "plan",
            Self::Link => "link",
            Self::Admission => "admission",
            Self::Lifecycle => "lifecycle",
            Self::Dispatcher => "dispatcher",
            Self::Run => "run",
        }
    }
}

/// What kind of stop ended the run. `Refused` is any stop before the first
/// guest call; the others come from the run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum Class {
    Refused,
    EntryReturned,
    DeferredImport,
    UnsupportedInstruction,
    MemoryFault,
    Budget,
    RunLimit,
    Initializer,
    Execution,
}
impl Class {
    const ALL: [Self; 9] = [
        Self::Refused,
        Self::EntryReturned,
        Self::DeferredImport,
        Self::UnsupportedInstruction,
        Self::MemoryFault,
        Self::Budget,
        Self::RunLimit,
        Self::Initializer,
        Self::Execution,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::Refused => "refused-before-execution",
            Self::EntryReturned => "entry-returned",
            Self::DeferredImport => "deferred-import",
            Self::UnsupportedInstruction => "unsupported-instruction",
            Self::MemoryFault => "guest-memory-fault",
            Self::Budget => "budget-exhausted",
            Self::RunLimit => "run-limit",
            Self::Initializer => "initializer-refused",
            Self::Execution => "execution-stop",
        }
    }
}

const PROVIDERS_FLAG: u8 = 1;
const MAIN_BY_ENTRY: u8 = 1 << 1;
const FIRST_REACHED: u8 = 1 << 2;
const FIRST_RETIRED: u8 = 1 << 3;
const INITIALIZED: u8 = 1 << 4;
const ENTRY_STARTED: u8 = 1 << 5;
const POOL_CLEANUP: u8 = 1 << 6;
const STORAGE_CLEANUP: u8 = 1 << 7;
/// Option byte: shared preinit arrays delegated to their module's DT_INIT.
const DELEGATE_PREINIT: u8 = 1;

/// The worker's single stdout record. Codes are static ASCII labels. Counts:
/// modules, input bytes, deferred dependency records, deferred entries,
/// deferred trap imports, catalog-bound services, loader-owned initializer
/// calls planned and completed, steps and budget used by the
/// failed (or successful) call, admitted code ranges and bytes, pool stack and
/// TLS bytes, the step budget and elapsed run milliseconds. Private
/// coordinates (module ordinal and module-relative offset of the first
/// instruction and of the stop PC, and the stopping deferred row's module and
/// symbol index; `u64::MAX` when absent) reach only `--evidence`.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Record {
    stage: Stage,
    class: Class,
    flags: u8,
    /// Selected options (`DELEGATE_PREINIT`).
    options: u8,
    /// Shared modules whose preinit array was delegated to their DT_INIT.
    delegated: u8,
    code: String,
    phase: String,
    counts: [u64; COUNTS],
    private: [u64; PRIVATE],
    /// Private: `nid:library:module` of the stopping deferred import, or empty.
    identity: String,
}

/// Printable ASCII other than space, quote and backslash.
fn identity_ok(text: &str) -> bool {
    text.len() <= IDENTITY_BYTES
        && text
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != BACKSLASH)
}
const BACKSLASH: u8 = 0x5c;

fn label_ok(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b':')
}

impl Record {
    fn new(modules: usize, providers: bool, main: MainOwner, delegate: bool, budget: u64) -> Self {
        let mut counts = [0; COUNTS];
        counts[0] = modules as u64;
        counts[14] = budget;
        Self {
            stage: Stage::Input,
            class: Class::Refused,
            flags: if providers { PROVIDERS_FLAG } else { 0 }
                | if main == MainOwner::EntryOwnsInitFini {
                    MAIN_BY_ENTRY
                } else {
                    0
                },
            options: if delegate { DELEGATE_PREINIT } else { 0 },
            delegated: 0,
            code: "not-evaluated".into(),
            phase: "none".into(),
            counts,
            private: [NONE; PRIVATE],
            identity: String::new(),
        }
    }
    fn refuse(&mut self, stage: Stage, code: impl Into<String>) {
        self.stage = stage;
        self.class = Class::Refused;
        self.code = code.into();
    }
    fn encode(&self) -> [u8; RECORD_BYTES] {
        let mut bytes = [0; RECORD_BYTES];
        bytes[..8].copy_from_slice(VERSION);
        bytes[8] = self.stage as u8;
        bytes[9] = self.class as u8;
        bytes[10] = self.flags;
        bytes[11] = self.options;
        bytes[12] = self.delegated;
        let code = self.code.as_bytes();
        let phase = self.phase.as_bytes();
        bytes[16..16 + code.len().min(CODE_BYTES)]
            .copy_from_slice(&code[..code.len().min(CODE_BYTES)]);
        let at = 16 + CODE_BYTES;
        bytes[at..at + phase.len().min(PHASE_BYTES)]
            .copy_from_slice(&phase[..phase.len().min(PHASE_BYTES)]);
        let at = at + PHASE_BYTES;
        for (out, value) in bytes[at..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(self.counts.iter().chain(&self.private))
        {
            out.copy_from_slice(&value.to_le_bytes());
        }
        let identity = self.identity.as_bytes();
        let len = identity.len().min(IDENTITY_BYTES);
        bytes[IDENTITY_AT..IDENTITY_AT + len].copy_from_slice(&identity[..len]);
        bytes
    }
    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != RECORD_BYTES || &bytes[..8] != VERSION || bytes[13..16] != [0; 3] {
            return None;
        }
        let stage = *Stage::ALL.get(usize::from(bytes[8]))?;
        let class = *Class::ALL.get(usize::from(bytes[9]))?;
        let flags = bytes[10];
        let (options, delegated) = (bytes[11], bytes[12]);
        let text = |field: &[u8], max| {
            let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
            let text = std::str::from_utf8(&field[..end]).ok()?;
            (label_ok(text, max) && field[end..].iter().all(|&b| b == 0)).then(|| text.to_owned())
        };
        let code = text(&bytes[16..16 + CODE_BYTES], CODE_BYTES)?;
        let at = 16 + CODE_BYTES;
        let phase = text(&bytes[at..at + PHASE_BYTES], PHASE_BYTES)?;
        let at = at + PHASE_BYTES;
        let identity = {
            let field = &bytes[IDENTITY_AT..];
            let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
            let text = std::str::from_utf8(&field[..end]).ok()?;
            (identity_ok(text) && field[end..].iter().all(|&b| b == 0)).then(|| text.to_owned())?
        };
        let words: Vec<u64> = bytes[at..IDENTITY_AT]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|w| u64::from_le_bytes(*w))
            .collect();
        if words.len() != COUNTS + PRIVATE {
            return None;
        }
        let counts: [u64; COUNTS] = words[..COUNTS].try_into().ok()?;
        let private: [u64; PRIVATE] = words[COUNTS..].try_into().ok()?;
        let record = Self {
            stage,
            class,
            flags,
            options,
            delegated,
            code,
            phase,
            counts,
            private,
            identity,
        };
        record.consistent().then_some(record)
    }
    /// Cross-field rules the parent requires before reporting anything.
    fn consistent(&self) -> bool {
        let c = &self.counts;
        let executed = self.stage == Stage::Run;
        let retired = self.flags & FIRST_RETIRED != 0;
        let reached = self.flags & FIRST_REACHED != 0;
        let initialized = self.flags & INITIALIZED != 0;
        let entry = self.flags & ENTRY_STARTED != 0;
        c[0] != 0
            && c[0] <= MAX_MODULES as u64
            && c[14] != 0
            && c[14] <= MAX_BUDGET
            && c[8] <= c[9]
            && c[9] <= c[14].saturating_add(c[6]).saturating_add(1)
            && c[4] <= c[3]
            && c[7] <= c[6]
            // Completed initialization ran every loader-owned call.
            && (!initialized || c[7] == c[6])
            && c[3] <= MAX_DEFERRED_ENTRIES
            && (self.class != Class::DeferredImport || self.phase == "import")
            && self.options & !DELEGATE_PREINIT == 0
            && u64::from(self.delegated) < c[0]
            && (self.options & DELEGATE_PREINIT != 0 || self.delegated == 0)
            && (self.stage > Stage::Lifecycle || self.delegated == 0)
            // Only a run reaches, retires, initializes or enters.
            && (executed || self.flags & (FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED) == 0)
            && (executed == (self.class != Class::Refused))
            && (!retired || reached)
            && (!entry || initialized)
            && (self.class != Class::EntryReturned || (entry && retired))
            && (self.class != Class::DeferredImport || (c[4] != 0 && self.private[4] != NONE))
            && (self.identity.is_empty() || self.class == Class::DeferredImport)
            && (executed || (c[8] == 0 && c[9] == 0 && self.phase == "none"))
            && (self.stage >= Stage::Link || c[2..8] == [0; 6])
    }
}

/// Parsed parent options. Flags precede inputs; `--deferred-stops` is
/// required first, so the policy is always an explicit selection.
struct Options<'a> {
    manifest: Option<&'a OsString>,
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
        manifest: None,
        main: MainOwner::EntryOwnsInitFini,
        delegate: false,
        budget: DEFAULT_BUDGET,
        evidence: None,
        inputs: &[],
    };
    let mut seen = [false; 5];
    while let [flag, value, tail @ ..] = rest
        && is_flag(flag)
    {
        let index = [PROVIDERS, MAIN_INIT, BUDGET, EVIDENCE, COMPANION_PREINIT]
            .iter()
            .position(|f| flag == f)?;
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
            _ => {
                options.delegate = match value.to_str()? {
                    "reject" => false,
                    "delegate" => true,
                    _ => return None,
                }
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

/// The private evidence file, created new before the worker launches so that
/// every refusal of its path happens while nothing has executed. Removed on
/// drop unless a record was written to it.
struct Evidence<'a> {
    path: &'a Path,
    file: File,
    written: bool,
}
impl<'a> Evidence<'a> {
    fn create(path: &'a Path) -> Result<Self, &'static str> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| match error.kind() {
                ErrorKind::AlreadyExists => "evidence-exists",
                ErrorKind::NotFound => "evidence-directory-unavailable",
                _ => "evidence-unavailable",
            })?;
        Ok(Self {
            path,
            file,
            written: false,
        })
    }
}
impl Drop for Evidence<'_> {
    fn drop(&mut self) {
        if !self.written {
            // Best effort: an empty or partial file this run created is not
            // evidence. A failed removal leaves only that file behind.
            let _ = std::fs::remove_file(self.path);
        }
    }
}

pub(crate) fn run(args: &[OsString]) -> ExitCode {
    let Some(options) = parse(args) else {
        eprintln!(
            "startup-run requires --deferred-stops [--providers <manifest>] [--main-init entry|loader] [--companion-preinit reject|delegate] [--budget <1..=1000000000>] [--evidence <new-file>], one main and at most 15 companions."
        );
        return ExitCode::from(2);
    };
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
    let Ok(evidence) = options.evidence.map(absolute).transpose() else {
        return unavailable("evidence-path-unavailable");
    };
    // Create the evidence file before anything runs: an existing file, a
    // missing directory or any other refusal of the path never follows a run.
    let mut evidence = match evidence.as_deref().map(Evidence::create).transpose() {
        Ok(evidence) => evidence,
        Err(reason) => return unavailable(reason),
    };
    let Ok(executable) = std::env::current_exe() else {
        return unavailable("worker-path-unavailable");
    };
    let budget = options.budget.to_string();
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
    if let Some(manifest) = &manifest {
        args.extend([OsStr::new(PROVIDERS), manifest.as_os_str()]);
    }
    args.extend(paths.iter().map(|p| p.as_os_str()));
    let Ok(report) = run_worker_with_memory(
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
                && (r.options & DELEGATE_PREINIT != 0) == options.delegate
                && r.counts[14] == options.budget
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
    if let Some(evidence) = &mut evidence {
        if write_evidence(&mut evidence.file, &record).is_err() {
            return unreported("evidence-write-failed");
        }
        evidence.written = true;
    }
    print_public(&record, manifest.is_some(), evidence.is_some());
    ExitCode::from(3)
}

fn flag(record: &Record, bit: u8) -> bool {
    record.flags & bit != 0
}

fn print_public(record: &Record, providers: bool, evidence: bool) {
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
    println!(
        r#"{{"startup":"untested","command":"startup-run","policy":"deferred-stops","stage":"{}","class":"{}","reason":"{}","phase":"{}","companion_preinit":"{}","delegated_preinit_modules":{},"execution":"{execution}","first_instruction_reached":{},"first_instruction_retired":{},"initialization_complete":{},"entry_started":{},"providers":"{providers}","main_init":"{main}","modules":{},"input_bytes":{},"deferred_dependency_records":{},"deferred_entries":{},"deferred_trap_imports":{},"catalog_services":{},"initializer_calls_planned":{},"initializer_calls_completed":{},"stop_call_steps":{},"stop_call_budget_used":{},"code_ranges":{},"code_bytes":{},"stack_bytes":{},"tls_bytes":{},"step_budget":{},"pool_cleanup_failed":{},"storage_cleanup_failed":{},"private_evidence":{evidence},"worker_exit":0,"capture":"complete","backend":"model","placement":"diagnostic-4gib-slots","deadline_ms":{}}}"#,
        record.stage.label(),
        record.class.label(),
        record.code,
        record.phase,
        if record.options & DELEGATE_PREINIT != 0 {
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
    );
}

/// The private coordinates and the public fields, into the evidence file the
/// parent created new before the run.
fn write_evidence(file: &mut File, record: &Record) -> std::io::Result<()> {
    let p = &record.private;
    let opt = |v: u64| {
        if v == NONE {
            "null".to_owned()
        } else {
            v.to_string()
        }
    };
    let text = format!(
        "{{\"stage\":\"{}\",\"class\":\"{}\",\"reason\":\"{}\",\"phase\":\"{}\",\"flags\":{},\"options\":{},\"delegated\":{},\"counts\":{:?},\"elapsed_ms\":{},\"first_module\":{},\"first_offset\":{},\"stop_module\":{},\"stop_offset\":{},\"deferred_row_module\":{},\"deferred_row_symbol\":{},\"deferred_identity\":\"{}\"}}\n",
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
    );
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

pub(crate) fn worker(args: &[OsString]) -> ExitCode {
    let parsed = (|| {
        let [main, delegate, budget, rest @ ..] = args else {
            return None;
        };
        let main = match main.to_str()? {
            "entry" => MainOwner::EntryOwnsInitFini,
            "loader" => MainOwner::Loader,
            _ => return None,
        };
        let delegate = match delegate.to_str()? {
            "reject" => false,
            "delegate" => true,
            _ => return None,
        };
        let budget: u64 = budget
            .to_str()?
            .parse()
            .ok()
            .filter(|b| (1..=MAX_BUDGET).contains(b))?;
        let (manifest, inputs) = match rest {
            [flag, manifest, inputs @ ..] if flag == PROVIDERS => (Some(manifest), inputs),
            inputs => (None, inputs),
        };
        (1..=MAX_MODULES)
            .contains(&inputs.len())
            .then_some((main, delegate, budget, manifest, inputs))
    })();
    let Some((main, delegate, budget, manifest, inputs)) = parsed else {
        return ExitCode::from(2);
    };
    let mut record = Record::new(inputs.len(), manifest.is_some(), main, delegate, budget);
    execute(main, delegate, budget, manifest, inputs, &mut record);
    match std::io::stdout().write_all(&record.encode()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

fn reason_code(reason: Reason) -> &'static str {
    reason.labels().1
}

/// Module dependency edges for the initializer graph: DT_NEEDED and newer
/// module-import declarations with one exact supplied candidate module other
/// than the declaring one, in declaration order. Deferred (missing) providers
/// have no module, so no edge. O(D) for D dependency records.
fn needed_edges(plan: &SparseProcessPlan<'_>) -> Result<Vec<Vec<usize>>, &'static str> {
    let report = LinkageReport::new(plan, Default::default()).map_err(|e| match e {
        nw_loader::container::linkage::Error::Limit => "linkage-limit",
        nw_loader::container::linkage::Error::Allocation => "linkage-allocation",
        nw_loader::container::linkage::Error::MetadataInvariant => "linkage-invariant",
    })?;
    let mut edges = vec![Vec::new(); plan.modules().len()];
    for (i, d) in report.dependencies().iter().enumerate() {
        if d.outcome != Outcome::ExactCandidate {
            continue;
        }
        let declaration = &report.declarations()[d.declaration_index];
        if !matches!(
            declaration.kind,
            DeclarationKind::Needed | DeclarationKind::ModuleImport
        ) {
            continue;
        }
        let mut candidates = report.dependency_candidates(i).ok_or("linkage-invariant")?;
        let (Some(provider), None) = (candidates.next(), candidates.next()) else {
            return Err("linkage-invariant");
        };
        if provider.module_index != declaration.module_index {
            edges[declaration.module_index].push(provider.module_index);
        }
    }
    Ok(edges)
}

fn admission_code(error: startup::Error) -> String {
    use startup::Error as E;
    match error {
        E::Tls => "admission-tls".into(),
        E::Layout => "admission-layout".into(),
        E::NoCode => "admission-no-code".into(),
        E::Permission => "admission-permission".into(),
        E::SplitCode => "admission-split-code".into(),
        E::Code(e) => format!("admission-code:{}", e.code()),
        E::Entry => "admission-entry".into(),
        E::Services => "admission-services".into(),
        E::Imports => "admission-imports".into(),
        E::Parameters(_) => "admission-parameters".into(),
        E::Placement => "admission-placement".into(),
        E::Capacity => "admission-capacity".into(),
        E::Workspace => "admission-workspace".into(),
        E::Pool(_) => "admission-pool".into(),
        E::Accounting => "admission-accounting".into(),
        E::Memory(_) => "admission-memory".into(),
        E::Allocation => "admission-allocation".into(),
    }
}

fn record_cleanup(record: &mut Record, cleanup: Option<CleanupError>) {
    if let Some(cleanup) = cleanup {
        if cleanup.pool.is_some() {
            record.flags |= POOL_CLEANUP;
        }
        if cleanup.storage.is_some() {
            record.flags |= STORAGE_CLEANUP;
        }
    }
}

/// The module a lifecycle refusal names, if any; private evidence only.
fn init_module(error: &nw_exec::init::Error) -> Option<usize> {
    use nw_exec::init::Error as E;
    match *error {
        E::PreinitOwnership { module }
        | E::Dependency { module }
        | E::Unreachable { module }
        | E::Record { module }
        | E::Address { module, .. }
        | E::Memory { module, .. } => Some(module),
        _ => None,
    }
}

/// `nid:library:module` of requirement `row`, for private evidence only;
/// empty when the row has no checked identity or the text is unprintable.
/// Rebuilds the linkage report once, after the run. O(report).
fn row_identity(plan: &SparseProcessPlan<'_>, row: usize) -> String {
    let Ok(report) = LinkageReport::new(plan, Default::default()) else {
        return String::new();
    };
    let Some(identity) = report.symbols().get(row).and_then(|r| r.identity) else {
        return String::new();
    };
    let text = [identity.nid, identity.library, identity.module]
        .iter()
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(":");
    if identity_ok(&text) {
        text
    } else {
        String::new()
    }
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Admission => "admission",
        Phase::Safepoint => "safepoint",
        Phase::Fetch => "fetch",
        Phase::Decode => "decode",
        Phase::Instruction => "instruction",
        Phase::Import => "import",
        Phase::ServiceReply => "service-reply",
        Phase::CallbackEntry => "callback-entry",
        Phase::CallbackReturn => "callback-return",
        Phase::EntryReturn => "entry-return",
        Phase::ThreadExit => "thread-exit",
        Phase::Budget => "budget",
    }
}

/// Module ordinal and module-relative offset of a guest address inside a
/// module's owned pages, or `(NONE, NONE)`. O(M + P).
fn locate(plan: &SparseProcessPlan<'_>, address: GuestVa) -> (u64, u64) {
    for (m, module) in plan.modules().iter().enumerate() {
        let bias = module.layout().placement().bias;
        if module
            .layout()
            .pages()
            .iter()
            .any(|r| r.start <= address.0 && address.0 < r.end)
        {
            return (m as u64, address.0 - bias);
        }
    }
    (NONE, NONE)
}

fn execute(
    main: MainOwner,
    delegate: bool,
    budget: u64,
    manifest: Option<&OsString>,
    inputs: &[OsString],
    record: &mut Record,
) {
    record.stage = Stage::Providers;
    // An empty catalog when no manifest is supplied: nothing is covered.
    let catalog = match manifest {
        Some(path) => providers(path.as_os_str()),
        None => Registry::new(&[])
            .ok()
            .and_then(|r| Catalog::new(r, &[], &[], &[], &[], 1 << 20).ok())
            .ok_or(Reason::CatalogRefused),
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(reason) => return record.refuse(Stage::Providers, reason_code(reason)),
    };
    let buffers = match read_inputs(inputs, &mut record.counts[1]) {
        Ok(buffers) => buffers,
        Err(reason) => return record.refuse(Stage::Input, reason_code(reason)),
    };
    let plan = match plan_inputs(&buffers, HEADROOM) {
        Ok(plan) => plan,
        Err(reason) => return record.refuse(Stage::Plan, reason_code(reason)),
    };
    let needed = match needed_edges(&plan) {
        Ok(needed) => needed,
        Err(code) => return record.refuse(Stage::Plan, code),
    };
    let layout = match ByteRange::new(GuestVa(POOL_BASE), POOL_RESERVED)
        .ok()
        .and_then(|pool| {
            Layout::with_deferred_stops(GuestVa(SERVICE_BASE), &[pool], GuestVa(STOP_BASE)).ok()
        }) {
        Some(layout) => layout,
        None => return record.refuse(Stage::Link, "services-refused"),
    };
    let image = match plan.link_diagnostic_with_services(
        Default::default(),
        StaticTls::new(
            TlsLayout::FREEBSD_AMD64,
            TlsCaps::MAX,
            TlsProfile::CommonSubset,
        ),
        catalog,
        layout,
    ) {
        Ok(image) => image,
        Err(error) => {
            if error.cleanup.is_some() {
                record.flags |= STORAGE_CLEANUP;
            }
            return record.refuse(Stage::Link, reason_code(super::link_reason(error.cause)));
        }
    };
    record.counts[2] = image.usage().deferred_dependencies as u64;
    record.counts[3] = image.usage().deferred_entries as u64;
    let profile = Profile::new(PoolConfig {
        base: GuestVa(POOL_BASE),
        slots: POOL_SLOTS,
        stack_bytes: STACK_BYTES,
        guard_bytes: GUARD_BYTES,
    });
    let mut owner = match StartupOwner::admit(image, profile) {
        Ok(owner) => owner,
        Err(AdmissionError { cause, cleanup }) => {
            record_cleanup(record, cleanup);
            return record.refuse(Stage::Admission, admission_code(cause));
        }
    };
    record.counts[4] = owner.deferred_imports() as u64;
    record.counts[5] = owner.services().len() as u64;
    let accounting = owner.accounting();
    record.counts[10] = accounting.code_ranges as u64;
    record.counts[11] = accounting.code_bytes;
    record.counts[12] = accounting.stack_bytes;
    record.counts[13] = accounting.tls_bytes;
    let outcome = run_owned(&mut owner, main, delegate, budget, &needed, record);
    let cleanup = owner.close().err();
    record_cleanup(record, cleanup);
    if let Err((stage, code)) = outcome {
        record.refuse(stage, code);
    }
}

/// Lifecycle, dispatcher and the single run on an admitted owner. A refusal
/// before the run is returned; the caller closes the owner on every path.
fn run_owned(
    owner: &mut StartupOwner<'_>,
    main: MainOwner,
    delegate: bool,
    budget: u64,
    needed: &[Vec<usize>],
    record: &mut Record,
) -> Result<(), (Stage, String)> {
    // With delegation selected, every shared module with a nonempty preinit
    // array hands it to its own DT_INIT (docs/COMPANION_STARTUP.md); the
    // lifecycle still refuses a missing DT_INIT. Otherwise such an array
    // refuses, as by default.
    let shared: Vec<usize> = if delegate {
        owner
            .image()
            .plan()
            .modules()
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.layout().placement().role == Role::Shared
                    && m.metadata()
                        .initialization()
                        .iter()
                        .any(|r| r.tag == PREINIT_TAG && !r.values.is_empty())
            })
            .map(|(i, _)| i)
            .collect()
    } else {
        Vec::new()
    };
    let lifecycle = {
        let plan = owner.image().plan();
        let modules: Vec<_> = plan
            .modules()
            .iter()
            .zip(needed)
            .map(|(m, needed)| InitModule {
                placement: m.layout().placement(),
                needed,
                records: m.metadata().initialization(),
            })
            .collect();
        owner.lifecycle(
            &modules,
            InitCaps::MAX,
            Ownership {
                main,
                shared_preinit: &shared,
            },
        )
    };
    let mut lifecycle = lifecycle.map_err(|e| {
        record.private[2] = init_module(&e).map_or(NONE, |m| m as u64);
        (Stage::Lifecycle, e.code().to_owned())
    })?;
    record.delegated = shared.len() as u8;
    record.counts[6] = lifecycle.init_calls().len() as u64;
    let first = lifecycle
        .init_calls()
        .first()
        .map_or(owner.entry(), |call| call.target);
    let (module, offset) = locate(owner.image().plan(), first);
    record.private[0] = module;
    record.private[1] = offset;
    let kernel = Kernel::new(false);
    let dispatcher = owner
        .dispatcher(
            kernel.services(),
            GuestClock::new(
                kernel.services(),
                NonZeroU64::new(1_000_000_000).expect("nonzero"),
            ),
            waits::Limits::DEFAULT,
            ReadLimits {
                sync_max: 0,
                slice: 4096,
                workers: 1,
                buffers: 2,
            },
        )
        .map_err(|e| {
            (
                Stage::Dispatcher,
                match e {
                    SessionError::Coordinator(e) => format!("coordinator:{}", e.code()),
                    SessionError::Dispatch(e) => e.code().to_owned(),
                },
            )
        })?;
    let argv: [&[u8]; 1] = [PROGRAM];
    let entry = EntryRequest::freebsd_amd64_process(
        owner.entry(),
        ArgBlock {
            argv: &argv,
            envp: &[],
            auxv: &[],
        },
        0,
    );
    record.stage = Stage::Run;
    let started = Instant::now();
    let result = owner.run_initialized(
        dispatcher,
        InitializedEntry {
            entry,
            lifecycle: &mut lifecycle,
            constructor_args: [0; 6],
        },
        RunLimits {
            steps_per_thread: budget,
            timeout: RUN_TIMEOUT,
            quiescence_timeout: QUIESCENCE,
        },
    );
    record.counts[15] = started.elapsed().as_millis() as u64;
    let initialized = matches!(lifecycle.state(), State::Initialized);
    record.counts[7] = completed_calls(&lifecycle) as u64;
    if initialized {
        record.flags |= INITIALIZED;
    }
    classify(owner, &result, initialized, record);
    Ok(())
}

/// Loader-owned initializer calls that returned. Calls finish in order, so a
/// failed call's position is the number before it. A module without calls
/// completes without running anything, so modules are not counted. O(C).
fn completed_calls(lifecycle: &nw_exec::init::Lifecycle) -> usize {
    match lifecycle.state() {
        State::Initialized => lifecycle.init_calls().len(),
        State::InitFailed(failure) => lifecycle
            .init_calls()
            .iter()
            .position(|call| *call == failure.call)
            .unwrap_or(0),
        _ => 0,
    }
}

/// Progress flags from measured evidence only. A completed initializer call
/// retired at least its return (admitted constructor targets are code, never
/// imports). The entry started only when initialization completed and the
/// entry's own execution produced guest evidence; a host setup failure after
/// initialization carries none.
fn progress(
    completed_calls: u64,
    initialized: bool,
    entry_failure: bool,
    steps: Option<u64>,
) -> u8 {
    let mut flags = 0;
    if steps.is_some() || completed_calls > 0 {
        flags |= FIRST_REACHED;
    }
    if steps.is_some_and(|s| s > 0) || completed_calls > 0 {
        flags |= FIRST_RETIRED;
    }
    if initialized && entry_failure && steps.is_some() {
        flags |= ENTRY_STARTED;
    }
    flags
}

fn classify(
    owner: &StartupOwner<'_>,
    result: &Result<nw_exec::machine::Summary, StartupFailure>,
    initialized: bool,
    record: &mut Record,
) {
    let plan = owner.image().plan();
    match result {
        Ok(summary) => {
            record.class = Class::EntryReturned;
            record.code = "entry-returned".into();
            record.phase = "entry-return".into();
            record.counts[8] = summary.steps;
            record.counts[9] = summary.budget_used;
            record.flags |= FIRST_REACHED | FIRST_RETIRED | ENTRY_STARTED;
        }
        Err(failure) => {
            // An initializer's own execution error keeps its code, marked as
            // an initializer stop; other lifecycle errors keep theirs.
            record.code = match &failure.cause {
                StartupError::Initialization(nw_exec::init::Error::Failed(f)) => {
                    format!("init:{}", f.error.code())
                }
                cause => cause.to_string(),
            };
            let execution = failure.execution.map(|g| g.failure);
            // An admission-phase precheck fetched nothing; it is not a reached
            // instruction (startup admission already checks the entry).
            record.flags |= progress(
                record.counts[7],
                initialized,
                matches!(failure.cause, StartupError::Execution(_)),
                execution
                    .filter(|f| f.phase != Phase::Admission)
                    .map(|f| f.steps),
            );
            if let Some(f) = execution {
                record.phase = phase_label(f.phase).into();
                record.counts[8] = f.steps;
                record.counts[9] = f.budget_used;
                let (module, offset) = locate(plan, f.pc);
                record.private[2] = module;
                record.private[3] = offset;
                record.class = match (f.error, f.phase) {
                    (ExecError::MissingImport, Phase::Import)
                        if owner.image().deferred_row(f.pc).is_some() =>
                    {
                        let row = owner.image().deferred_row(f.pc).expect("checked");
                        if let Some((m, s)) = owner.image().row_symbol(row) {
                            record.private[4] = m as u64;
                            record.private[5] = s as u64;
                        }
                        record.identity = row_identity(plan, row);
                        Class::DeferredImport
                    }
                    (ExecError::UnsupportedInstruction, _) => Class::UnsupportedInstruction,
                    (ExecError::Memory(_), _) => Class::MemoryFault,
                    (ExecError::Limit, Phase::Budget) => Class::Budget,
                    _ if matches!(failure.cause, StartupError::Initialization(_)) => {
                        Class::Initializer
                    }
                    _ => Class::Execution,
                };
            } else {
                record.class = match failure.cause {
                    StartupError::Execution(ExecError::Limit) => Class::RunLimit,
                    StartupError::Initialization(_) => Class::Initializer,
                    StartupError::Execution(_) => Class::Execution,
                };
            }
        }
    }
    if !label_ok(&record.code, CODE_BYTES) {
        record.code = "unlabelled-stop".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Record {
        let mut record = Record::new(3, true, MainOwner::EntryOwnsInitFini, true, DEFAULT_BUDGET);
        record.delegated = 1;
        record.stage = Stage::Run;
        record.class = Class::DeferredImport;
        record.code = "missing-import".into();
        record.phase = "import".into();
        record.flags |= FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED;
        record.counts[1..14].copy_from_slice(&[1024, 2, 3, 2, 1, 4, 4, 10, 12, 3, 64, 1, 1]);
        record.private = [0, 16, 0, 32, 0, 5];
        record.identity = "AAAAAAAAAAA:libX:libX".into();
        record
    }

    #[test]
    fn progress_flags_follow_measured_calls_and_steps_only() {
        // No initializer calls (a module without them completes vacuously) and
        // an entry refused at its first instruction: reached, not retired.
        assert_eq!(
            progress(0, true, true, Some(0)),
            FIRST_REACHED | ENTRY_STARTED
        );
        // An earlier call returned, a later one failed at its first instruction.
        assert_eq!(
            progress(1, false, false, Some(0)),
            FIRST_REACHED | FIRST_RETIRED
        );
        // A run limit with no guest evidence and nothing completed.
        assert_eq!(progress(0, false, false, None), 0);
        // A host failure after initialization: no entry evidence.
        assert_eq!(progress(2, true, true, None), FIRST_REACHED | FIRST_RETIRED);
        assert_eq!(
            progress(0, true, true, Some(3)),
            FIRST_REACHED | FIRST_RETIRED | ENTRY_STARTED
        );
        // An initializer's own failure never marks the entry.
        assert_eq!(
            progress(0, true, false, Some(3)),
            FIRST_REACHED | FIRST_RETIRED
        );
    }

    #[test]
    fn the_record_round_trips_and_every_stage_and_class_is_encodable() {
        let good = record();
        assert_eq!(Record::decode(&good.encode()), Some(good.clone()));
        for stage in Stage::ALL {
            let mut r = Record::new(1, false, MainOwner::Loader, false, 1);
            r.refuse(stage, "x-y");
            if stage == Stage::Run {
                continue;
            }
            assert_eq!(Record::decode(&r.encode()), Some(r), "{stage:?}");
        }
        for class in Class::ALL {
            assert_eq!(Class::ALL[class as usize], class);
        }
    }

    #[test]
    fn the_parent_refuses_malformed_or_inconsistent_records() {
        let good = record().encode();
        let mut cases: Vec<[u8; RECORD_BYTES]> = Vec::new();
        for (index, value) in [
            (0, b'X'),
            (8, 99),
            (9, 99),
            (11, 2),
            (12, 9),
            (13, 1),
            (15, 1),
            (16, b'A'),
            (17, b' '),
        ] {
            let mut bad = good;
            bad[index] = value;
            cases.push(bad);
        }
        let mutate = |f: &dyn Fn(&mut Record)| {
            let mut r = record();
            f(&mut r);
            r.encode()
        };
        // Refused stages carry no execution flags, steps or phase; a deferred
        // import needs a trap import and its row; an entry needs initialization;
        // steps never exceed budget used; the budget is in range.
        cases.push(mutate(&|r| r.stage = Stage::Admission));
        cases.push(mutate(&|r| r.counts[4] = 0));
        cases.push(mutate(&|r| r.private[4] = NONE));
        cases.push(mutate(&|r| r.flags &= !INITIALIZED));
        cases.push(mutate(&|r| r.flags &= !FIRST_REACHED));
        cases.push(mutate(&|r| r.counts[8] = r.counts[9] + 1));
        cases.push(mutate(&|r| r.counts[14] = 0));
        cases.push(mutate(&|r| r.counts[14] = MAX_BUDGET + 1));
        cases.push(mutate(&|r| r.counts[0] = 0));
        cases.push(mutate(&|r| r.class = Class::Refused));
        // Delegation needs the option, a reached lifecycle and fewer
        // modules than the set; unknown option bits refuse.
        cases.push(mutate(&|r| r.options = 0));
        // Completed calls never exceed planned calls; a deferred import stops in
        // the import phase; deferred entries stay within the loader cap.
        cases.push(mutate(&|r| r.counts[7] = r.counts[6] + 1));
        cases.push(mutate(&|r| r.counts[7] = r.counts[6] - 1));
        cases.push(mutate(&|r| r.phase = "instruction".into()));
        cases.push(mutate(&|r| r.counts[3] = MAX_DEFERRED_ENTRIES + 1));
        cases.push(mutate(&|r| r.identity = "a b".into()));
        cases.push(mutate(&|r| {
            r.class = Class::Budget;
            r.private[4] = NONE;
        }));
        cases.push(mutate(&|r| r.options = 2));
        cases.push(mutate(&|r| r.delegated = 3));
        cases.push(mutate(&|r| {
            r.refuse(Stage::Lifecycle, "init-record");
            r.flags &= !(FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED);
            r.counts[8] = 0;
            r.counts[9] = 0;
            r.phase = "none".into();
        }));
        cases.push(mutate(&|r| {
            r.class = Class::EntryReturned;
            r.flags &= !ENTRY_STARTED;
        }));
        // More trap imports than deferred entries; budget used beyond the
        // step budget plus one per planned initializer call and the entry.
        cases.push(mutate(&|r| r.counts[4] = r.counts[3] + 1));
        cases.push(mutate(&|r| r.counts[9] = r.counts[14] + r.counts[6] + 2));
        // A refusal before linking carries no link, admission or lifecycle
        // counts; the same refusal without them is a valid record.
        let before_link = |counts: [u64; 6]| {
            let mut r = record();
            r.refuse(Stage::Plan, "plan-limit");
            r.flags &= !(FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED);
            r.delegated = 0;
            r.identity.clear();
            r.counts[2..8].copy_from_slice(&counts);
            r.counts[8] = 0;
            r.counts[9] = 0;
            r.phase = "none".into();
            r
        };
        let valid = before_link([0; 6]);
        assert_eq!(Record::decode(&valid.encode()), Some(valid));
        cases.push(before_link([2, 3, 2, 1, 4, 4]).encode());
        for (i, bad) in cases.iter().enumerate() {
            assert_eq!(Record::decode(bad), None, "case {i}");
        }
        assert_eq!(Record::decode(&good[..RECORD_BYTES - 1]), None);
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
            args(&["--deferred-stops", "--companion-preinit", "yes", "a"]),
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
        assert!(!options.delegate);
        assert_eq!(options.main, MainOwner::EntryOwnsInitFini);
        assert_eq!(options.budget, DEFAULT_BUDGET);
        assert!(options.manifest.is_none() && options.evidence.is_none());
    }
}
