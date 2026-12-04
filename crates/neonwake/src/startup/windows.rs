use super::{ExitCode, OsString, unavailable};
use nw_exec::services::{
    catalog::{Catalog, GUARD_BYTES, MAX_ARGV0, ObjectValues},
    manifest::{self, MAX_MANIFEST_BYTES, ManifestError},
};
use nw_host::worker::{ExitObservation, Limits, OutputState, Stop, run_worker};
use nw_loader::container::{
    attributes::{self, AttributePlan},
    binding::BindingPlan,
    linkage::{self, LinkageReport, Outcome},
    sparse::{
        self, ModuleInput, ModulePlacement, Role, SparseProcessPlan,
        linked::{
            self, BuildError, DiagnosticLinkedImage,
            services::{self, NoServices, Resolver, Summary, summarize},
            tls::NoTls,
        },
    },
};
use nw_memory::GuestVa;
use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    path::absolute,
    time::Duration,
};

const MAX_MODULES: usize = 16;
const MAX_INPUT: u64 = 512 << 20;
const RECORD_BYTES: usize = 120;
const VERSION: &[u8; 8] = b"NWSTART4";
const PROVIDERS: &str = "--providers";
const PROGRAM_NAME: &str = "--program-name";
/// Explicit diagnostic service-entry base inside the first 4 GiB slot, which
/// holds no module (input biases start at 4 GiB). The loader still refuses any
/// overlap with owned module pages. Not a proven retail address.
const SERVICE_BASE: u64 = 0x1000_0000;
/// Explicit diagnostic object-region base in the same unused slot, above the
/// largest service-entry range. Not a proven retail address.
const OBJECT_BASE: u64 = 0x2000_0000;
/// Cap on the catalog's own accounted metadata, far above MAX_PROVIDERS entries.
const CATALOG_WORKSPACE: usize = 16 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum Reason {
    InputUnavailable,
    InputType,
    InputLimit,
    InputChanged,
    Allocation,
    Source,
    Dynamic,
    PlanLimit,
    Overflow,
    Profile,
    Layout,
    Entry,
    Placement,
    Descriptor,
    MissingSource,
    Memory,
    PreflightLimit,
    PreflightAllocation,
    PreflightInvariant,
    LinkStorage,
    LinkPreflight,
    Binding,
    Patches,
    Tls,
    Services,
    MissingDependency,
    Attributes,
    LinkLimit,
    LinkAllocation,
    CloseFailed,
    ExecutionPolicy,
    ManifestUnavailable,
    ManifestType,
    ManifestLimit,
    ManifestChanged,
    ManifestRefused,
    CatalogRefused,
    EntropyUnavailable,
}

impl Reason {
    const ALL: [Self; 38] = [
        Self::InputUnavailable,
        Self::InputType,
        Self::InputLimit,
        Self::InputChanged,
        Self::Allocation,
        Self::Source,
        Self::Dynamic,
        Self::PlanLimit,
        Self::Overflow,
        Self::Profile,
        Self::Layout,
        Self::Entry,
        Self::Placement,
        Self::Descriptor,
        Self::MissingSource,
        Self::Memory,
        Self::PreflightLimit,
        Self::PreflightAllocation,
        Self::PreflightInvariant,
        Self::LinkStorage,
        Self::LinkPreflight,
        Self::Binding,
        Self::Patches,
        Self::Tls,
        Self::Services,
        Self::MissingDependency,
        Self::Attributes,
        Self::LinkLimit,
        Self::LinkAllocation,
        Self::CloseFailed,
        Self::ExecutionPolicy,
        Self::ManifestUnavailable,
        Self::ManifestType,
        Self::ManifestLimit,
        Self::ManifestChanged,
        Self::ManifestRefused,
        Self::CatalogRefused,
        Self::EntropyUnavailable,
    ];
    fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::InputUnavailable => ("input", "input-unavailable"),
            Self::InputType => ("input", "regular-file-required"),
            Self::InputLimit => ("input", "input-limit"),
            Self::InputChanged => ("input", "input-size-changed"),
            Self::Allocation => ("input", "allocation-failed"),
            Self::Source => ("plan", "container-refused"),
            Self::Dynamic => ("plan", "dynamic-metadata-refused"),
            Self::PlanLimit => ("plan", "plan-limit"),
            Self::Overflow => ("plan", "overflow"),
            Self::Profile => ("plan", "profile-refused"),
            Self::Layout => ("plan", "layout-refused"),
            Self::Entry => ("plan", "entry-refused"),
            Self::Placement => ("plan", "placement-refused"),
            Self::Descriptor => ("plan", "descriptor-refused"),
            Self::MissingSource => ("plan", "missing-source"),
            Self::Memory => ("plan", "memory-refused"),
            Self::PreflightLimit => ("linkage", "linkage-limit"),
            Self::PreflightAllocation => ("linkage", "linkage-allocation"),
            Self::PreflightInvariant => ("linkage", "linkage-invariant"),
            Self::LinkStorage => ("link", "storage-refused"),
            Self::LinkPreflight => ("link", "preflight-refused"),
            Self::Binding => ("link", "binding-refused"),
            Self::Patches => ("link", "patches-refused"),
            Self::Tls => ("link", "tls-refused"),
            Self::Services => ("link", "services-refused"),
            Self::MissingDependency => ("link", "missing-dependency"),
            Self::Attributes => ("link", "attributes-refused"),
            Self::LinkLimit => ("link", "link-limit"),
            Self::LinkAllocation => ("link", "link-allocation"),
            Self::CloseFailed => ("cleanup", "cleanup-failed"),
            Self::ExecutionPolicy => ("execution-admission", "execution-policy-unverified"),
            Self::ManifestUnavailable => ("providers", "manifest-unavailable"),
            Self::ManifestType => ("providers", "regular-file-required"),
            Self::ManifestLimit => ("providers", "manifest-limit"),
            Self::ManifestChanged => ("providers", "manifest-size-changed"),
            Self::ManifestRefused => ("providers", "manifest-refused"),
            Self::CatalogRefused => ("providers", "catalog-refused"),
            Self::EntropyUnavailable => ("providers", "entropy-unavailable"),
        }
    }
}

/// Attribute classification, evaluated independently of the dependency gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttributeGate {
    NotEvaluated,
    Admitted,
    Refused(attributes::Error),
}
impl AttributeGate {
    const REFUSALS: [attributes::Error; 10] = [
        attributes::Error::UnsupportedTag,
        attributes::Error::ReservedBits,
        attributes::Error::UnsupportedFlags,
        attributes::Error::MissingLibrary,
        attributes::Error::DirectionConflict,
        attributes::Error::AmbiguousLibrary,
        attributes::Error::UnsupportedFamily,
        attributes::Error::Duplicate,
        attributes::Error::Limit,
        attributes::Error::Allocation,
    ];
    fn code(self) -> u8 {
        match self {
            Self::NotEvaluated => 0,
            Self::Admitted => 1,
            Self::Refused(e) => {
                let index = Self::REFUSALS
                    .iter()
                    .position(|&candidate| candidate == e)
                    .expect("all attributes::Error variants are in REFUSALS");
                (index + 2) as u8
            }
        }
    }
    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::NotEvaluated),
            1 => Some(Self::Admitted),
            n => Self::REFUSALS
                .get(usize::from(n) - 2)
                .map(|&e| Self::Refused(e)),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::NotEvaluated => "not-evaluated",
            Self::Admitted => "admitted",
            Self::Refused(e) => e.code(),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Record {
    reason: Reason,
    cleanup_failed: bool,
    /// Whether a provider manifest was supplied.
    providers: bool,
    /// Whether an explicit `argv[0]` was supplied for the process-name object.
    program_name: bool,
    /// Whether the guard bytes were actually drawn from the host generator.
    /// Set only after a successful draw; implies `providers`.
    entropy: bool,
    attribute_gate: AttributeGate,
    // Supplied modules, input bytes, missing dependency records, raw attributes,
    // unresolved weak symbol records, dependency records still missing after
    // coverage, unresolved undefined symbol requirements after guest and catalog
    // lookup, catalog-bound symbol requirements, admitted attribute records,
    // weak rows bound (weak definitions, weak-involved exact candidates and
    // catalog-bound weak references), proven-absent weak references, weak rows
    // still refused, catalog-owned object requirements. No names, addresses,
    // hashes, identities, guard bytes or file paths.
    counts: [u64; 13],
}
impl Record {
    fn encode(&self) -> [u8; RECORD_BYTES] {
        let mut bytes = [0; RECORD_BYTES];
        bytes[..8].copy_from_slice(VERSION);
        bytes[8] = self.reason as u8;
        bytes[9] = u8::from(self.cleanup_failed);
        bytes[10] = u8::from(self.providers);
        bytes[11] = self.attribute_gate.code();
        bytes[12] = u8::from(self.program_name);
        bytes[13] = u8::from(self.entropy);
        for (out, value) in bytes[16..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(self.counts)
        {
            out.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != RECORD_BYTES
            || &bytes[..8] != VERSION
            || bytes[9] > 1
            || bytes[10] > 1
            || bytes[12] > 1
            || bytes[13] > 1
            || bytes[14..16] != [0; 2]
            || (bytes[13] != 0 && bytes[10] == 0)
        {
            return None;
        }
        let reason = *Reason::ALL.get(usize::from(bytes[8]))?;
        let providers = bytes[10] != 0;
        let attribute_gate = AttributeGate::from_code(bytes[11])?;
        let mut counts = [0; 13];
        for (value, input) in counts.iter_mut().zip(bytes[16..].as_chunks::<8>().0) {
            *value = u64::from_le_bytes(*input);
        }
        let max_symbols = linkage::Limits::default().symbols as u64;
        if counts[0] == 0
            || counts[0] > MAX_MODULES as u64
            || counts[1] > MAX_INPUT
            || counts[2] > linkage::MAX_DECLARATIONS as u64
            || counts[3] > MAX_INPUT
            || counts[4] > max_symbols
            || counts[5] > counts[2]
            || counts[6] > max_symbols
            || counts[7] > max_symbols - counts[6]
            || counts[10] > max_symbols - counts[6] - counts[7]
            || counts[12] > max_symbols - counts[6] - counts[7] - counts[10]
            // Weak-policy rows are unresolved, catalog-bound or proven absent.
            || counts[4] > counts[6] + counts[7] + counts[10]
            || counts[10] > counts[4]
            || (!providers && (counts[5] != counts[2] || counts[7] != 0 || counts[12] != 0))
            || counts[8] > counts[3]
            || match attribute_gate {
                AttributeGate::Admitted => counts[8] != counts[3],
                AttributeGate::Refused(_) => counts[3] == 0 || counts[8] != 0,
                AttributeGate::NotEvaluated => counts[8] != 0,
            }
            || counts[9] > max_symbols
            || counts[11] > max_symbols - counts[9]
        {
            return None;
        }
        Some(Self {
            reason,
            cleanup_failed: bytes[9] != 0,
            providers,
            program_name: bytes[12] != 0,
            entropy: bytes[13] != 0,
            attribute_gate,
            counts,
        })
    }
}

/// Leading options, each at most once and in either order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Options<'a> {
    manifest: Option<&'a OsString>,
    /// Explicit `argv[0]` for a catalog process-name object.
    program_name: Option<&'a OsString>,
}
/// Optional leading `--providers <manifest>` and `--program-name <argv0>`
/// pairs, then the module inputs. Only leading arguments can be flags; later
/// arguments are input paths. A repeated or valueless flag refuses.
fn split(args: &[OsString]) -> Option<(Options<'_>, &[OsString])> {
    let mut options = Options::default();
    let mut rest = args;
    loop {
        let slot = match rest.first() {
            Some(flag) if flag == PROVIDERS => &mut options.manifest,
            Some(flag) if flag == PROGRAM_NAME => &mut options.program_name,
            _ => return Some((options, rest)),
        };
        let (value, tail) = rest[1..].split_first()?;
        if slot.replace(value).is_some() {
            return None;
        }
        rest = tail;
    }
}
/// An explicit program name is printable ASCII of at most `MAX_ARGV0` bytes.
fn program_name(name: &OsString) -> Option<&[u8]> {
    name.to_str()
        .map(str::as_bytes)
        .filter(|b| b.len() <= MAX_ARGV0 && b.iter().all(|c| (b' '..=b'~').contains(c)))
}

pub(crate) fn run(args: &[OsString]) -> ExitCode {
    let Some((options, paths)) = split(args).filter(|(o, p)| {
        (1..=MAX_MODULES).contains(&p.len())
            && o.program_name.is_none_or(|n| program_name(n).is_some())
    }) else {
        eprintln!(
            "startup-check requires [--providers <manifest>] [--program-name <printable argv0>], one main and at most 15 companions."
        );
        return ExitCode::from(2);
    };
    let manifest = options.manifest;
    // Resolve only the lexical path here; all file opens and parsing take place
    // in the contained worker. Its working directory is the executable's parent.
    let paths = match paths
        .iter()
        .map(absolute)
        .collect::<std::io::Result<Vec<_>>>()
    {
        Ok(paths) => paths,
        Err(_) => return unavailable("input-path-unavailable"),
    };
    let manifest = match manifest.map(absolute).transpose() {
        Ok(manifest) => manifest,
        Err(_) => return unavailable("manifest-path-unavailable"),
    };
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(_) => return unavailable("worker-path-unavailable"),
    };
    let mut args = vec![OsStr::new("__startup-check-worker")];
    if let Some(manifest) = &manifest {
        args.extend([OsStr::new(PROVIDERS), manifest.as_os_str()]);
    }
    if let Some(name) = options.program_name {
        args.extend([OsStr::new(PROGRAM_NAME), name.as_os_str()]);
    }
    args.extend(paths.iter().map(|p| p.as_os_str()));
    let report = match run_worker(
        &executable,
        &args,
        Limits {
            timeout: Duration::from_secs(60),
            capture_bytes: 4096,
        },
    ) {
        Ok(report) => report,
        Err(_) => return unavailable("worker-launch-failed"),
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
        .flatten();
    let Some(record) = record.filter(|record| {
        record.counts[0] == paths.len() as u64
            && record.providers == manifest.is_some()
            && record.program_name == options.program_name.is_some()
    }) else {
        // Never forward raw worker output or OS error text: either may contain
        // a private path. Keep timeout, abnormal exit and protocol failure distinct.
        let reason = if matches!(report.stop, Stop::Deadline) {
            "worker-deadline"
        } else if !matches!(report.exit, ExitObservation::Exited(0)) {
            "worker-exit-failed"
        } else {
            "worker-protocol-incomplete"
        };
        return unavailable(reason);
    };
    let (phase, reason) = record.reason.labels();
    let [
        modules,
        bytes,
        missing,
        attributes,
        weak,
        uncovered,
        unresolved,
        bound,
        admitted,
        weak_bound,
        weak_absent,
        weak_blocked,
        objects,
    ] = record.counts;
    let attribute_gate = record.attribute_gate.label();
    let providers = if record.providers { "manifest" } else { "none" };
    // Reported only after a successful host draw; the bytes are never reported.
    let entropy = if record.entropy { "host" } else { "none" };
    let name = if record.program_name {
        "explicit"
    } else {
        "none"
    };
    println!(
        r#"{{"startup":"untested","phase":"{phase}","reason":"{reason}","execution":"not-attempted","guest_instructions":0,"providers":"{providers}","modules":{modules},"input_bytes":{bytes},"missing_dependency_records":{missing},"raw_attribute_records":{attributes},"unresolved_weak_records":{weak},"uncovered_dependency_records":{uncovered},"unresolved_symbol_requirements":{unresolved},"catalog_bound_symbol_requirements":{bound},"attribute_gate":"{attribute_gate}","admitted_attribute_records":{admitted},"weak_bound_records":{weak_bound},"weak_absent_records":{weak_absent},"weak_blocked_records":{weak_blocked},"cleanup_failed":{},"worker_exit":0,"capture":"complete","backend":"model","placement":"diagnostic-4gib-slots","deadline_ms":60000,"catalog_bound_object_requirements":{objects},"guard_entropy":"{entropy}","program_name":"{name}"}}"#,
        record.cleanup_failed,
    );
    ExitCode::from(3)
}

pub(crate) fn worker(args: &[OsString]) -> ExitCode {
    let Some((options, paths)) = split(args).filter(|(_, p)| (1..=MAX_MODULES).contains(&p.len()))
    else {
        return ExitCode::from(2);
    };
    let mut record = Record {
        reason: Reason::ExecutionPolicy,
        cleanup_failed: false,
        providers: options.manifest.is_some(),
        program_name: options.program_name.is_some(),
        entropy: false,
        attribute_gate: AttributeGate::NotEvaluated,
        counts: [paths.len() as u64, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    };
    if let Err(reason) = attempt(options, paths, &mut record) {
        record.reason = reason;
    }
    match std::io::stdout().write_all(&record.encode()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

/// Reads exactly `size` bytes from an open file handle, refusing if its length
/// changed between metadata and EOF.
fn read_bounded(
    file: File,
    size: u64,
    unavailable: Reason,
    changed: Reason,
) -> Result<Vec<u8>, Reason> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size as usize + 1)
        .map_err(|_| Reason::Allocation)?;
    file.take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable)?;
    if bytes.len() as u64 != size {
        return Err(changed);
    }
    Ok(bytes)
}

/// Bounded read of the manifest, counted separately from module input bytes,
/// then a strict parse into an implemented catalog. The buffer is leaked for
/// this short-lived worker's lifetime because catalog keys are `'static`; it
/// is at most MAX_MANIFEST_BYTES + 1 bytes and is never written back. Object
/// initial values are the host guard bytes and the explicit program name.
fn providers(
    path: &OsStr,
    argv0: Option<&OsString>,
    entropy: &mut bool,
) -> Result<Catalog, Reason> {
    let file = File::open(path).map_err(|_| Reason::ManifestUnavailable)?;
    let metadata = file.metadata().map_err(|_| Reason::ManifestUnavailable)?;
    if !metadata.is_file() {
        return Err(Reason::ManifestType);
    }
    let size = metadata.len();
    if size > MAX_MANIFEST_BYTES as u64 {
        return Err(Reason::ManifestLimit);
    }
    let bytes = read_bounded(
        file,
        size,
        Reason::ManifestUnavailable,
        Reason::ManifestChanged,
    )?;
    let mut guard = [0; GUARD_BYTES];
    nw_host::entropy::fill(&mut guard).map_err(|_| Reason::EntropyUnavailable)?;
    *entropy = true;
    let argv0 = match argv0 {
        Some(name) => Some(program_name(name).ok_or(Reason::ManifestRefused)?),
        None => None,
    };
    let values = ObjectValues {
        guard: Some(&guard),
        argv0,
    };
    manifest::parse_with(bytes.leak(), CATALOG_WORKSPACE, values).map_err(|e| match e {
        ManifestError::Line { .. } => Reason::ManifestRefused,
        ManifestError::Catalog(_) => Reason::CatalogRefused,
    })
}

fn record_summary(record: &mut Record, summary: Summary) {
    record.counts[5] = summary.uncovered_dependencies as u64;
    record.counts[6] = summary.unresolved_symbols as u64;
    record.counts[7] = summary.resolver_symbols as u64;
    record.counts[12] = summary.object_symbols as u64;
}

fn finish<A, R: Resolver>(
    result: Result<DiagnosticLinkedImage<'_, A, R>, BuildError>,
    record: &mut Record,
) -> Result<(), Reason> {
    let image = result.map_err(|error| {
        record.cleanup_failed = error.cleanup.is_some();
        match error.cause {
            linked::Error::Storage(_) => Reason::LinkStorage,
            linked::Error::Preflight(_) => Reason::LinkPreflight,
            linked::Error::Binding(_) => Reason::Binding,
            linked::Error::Patches(_) => Reason::Patches,
            linked::Error::Tls(_) => Reason::Tls,
            linked::Error::Services(_) => Reason::Services,
            linked::Error::MissingDependency => Reason::MissingDependency,
            linked::Error::Attributes(_) => Reason::Attributes,
            linked::Error::Limit => Reason::LinkLimit,
            linked::Error::Allocation => Reason::LinkAllocation,
        }
    })?;
    // Diagnostic linking never grants execution admission. Close all canonical
    // storage and report the remaining policy gate even for an authored success.
    image.close().map_err(|_| {
        record.cleanup_failed = true;
        Reason::CloseFailed
    })
}

fn attempt(options: Options<'_>, paths: &[OsString], record: &mut Record) -> Result<(), Reason> {
    // The small manifest is admitted, parsed and checked before any module input.
    let catalog = options
        .manifest
        .map(|p| providers(p.as_os_str(), options.program_name, &mut record.entropy))
        .transpose()?;
    let mut files = Vec::with_capacity(paths.len());
    // Admit the aggregate size before reserving any file-sized buffer. Retain
    // the same read-only handles from metadata through the bounded read.
    for path in paths {
        let file = File::open(path).map_err(|_| Reason::InputUnavailable)?;
        let metadata = file.metadata().map_err(|_| Reason::InputUnavailable)?;
        if !metadata.is_file() {
            return Err(Reason::InputType);
        }
        let size = metadata.len();
        record.counts[1] = record.counts[1]
            .checked_add(size)
            .filter(|n| *n <= MAX_INPUT)
            .ok_or(Reason::InputLimit)?;
        files.push((file, size));
    }
    let mut buffers = Vec::with_capacity(files.len());
    for (file, size) in files {
        buffers.push(read_bounded(
            file,
            size,
            Reason::InputUnavailable,
            Reason::InputChanged,
        )?);
    }
    let inputs: Vec<_> = buffers
        .iter()
        .enumerate()
        .map(|(i, bytes)| ModuleInput {
            bytes,
            placement: ModulePlacement {
                ordinal: i,
                role: if i == 0 { Role::Main } else { Role::Shared },
                bias: (i as u64 + 1) << 32,
            },
        })
        .collect();
    let plan = SparseProcessPlan::new(&inputs, nw_memory::Backend::Model, Default::default())
        .map_err(|error| match error {
            sparse::Error::Source(_) => Reason::Source,
            sparse::Error::Dynamic(_) => Reason::Dynamic,
            sparse::Error::Limit => Reason::PlanLimit,
            sparse::Error::Overflow => Reason::Overflow,
            sparse::Error::Profile => Reason::Profile,
            sparse::Error::Layout => Reason::Layout,
            sparse::Error::Entry => Reason::Entry,
            sparse::Error::Placement => Reason::Placement,
            sparse::Error::Descriptor => Reason::Descriptor,
            sparse::Error::MissingSource => Reason::MissingSource,
            sparse::Error::Memory(_) => Reason::Memory,
        })?;
    record.counts[3] = plan
        .modules()
        .iter()
        .map(|m| m.metadata().attributes().len() as u64)
        .sum();
    {
        let report =
            LinkageReport::new(&plan, Default::default()).map_err(|error| match error {
                linkage::Error::Limit => Reason::PreflightLimit,
                linkage::Error::Allocation => Reason::PreflightAllocation,
                linkage::Error::MetadataInvariant => Reason::PreflightInvariant,
            })?;
        record.counts[2] = report
            .dependencies()
            .iter()
            .filter(|d| d.outcome == Outcome::MissingProvider)
            .count() as u64;
        record.counts[4] = report
            .symbols()
            .iter()
            .filter(|s| s.outcome == Outcome::UnresolvedWeakPolicy)
            .count() as u64;
        // The same dependency and service rules as the link below. A catalog
        // that refuses this guest set applies no coverage to the counts.
        let facts = catalog.as_ref().map(|c| (c, c.check_guests(&report)));
        let summary = match &facts {
            Some((catalog, Ok(facts))) => summarize(&report, *catalog, facts),
            _ => summarize(&report, &NoServices, &()),
        };
        record_summary(record, summary);
        // From the summary, so it stays consistent with the unresolved count.
        record.counts[10] = summary.absent_weak_symbols as u64;
        // Attribute and weak gates use the link's own classifiers but do not
        // depend on dependency coverage, so they are reported even when an
        // earlier gate refuses the link below.
        match AttributePlan::check(&report) {
            Ok(plan) => {
                record.attribute_gate = AttributeGate::Admitted;
                record.counts[8] = plan.admitted().len() as u64;
            }
            Err(refusal) => record.attribute_gate = AttributeGate::Refused(refusal.error),
        }
        if let Ok(bindings) = BindingPlan::strict_diagnostic(&report) {
            let weak = bindings.weak_summary();
            let catalog = summary.weak_resolver_symbols;
            record.counts[9] = (weak.definitions + weak.candidates + catalog) as u64;
            // Catalog-bound weak rows are a subset of the strictly blocked ones.
            record.counts[11] = weak
                .blocked
                .checked_sub(catalog)
                .ok_or(Reason::PreflightInvariant)? as u64;
        }
    }
    match catalog {
        None => finish(plan.link_diagnostic(Default::default()), record),
        Some(catalog) => {
            let layout = services::Layout::new(GuestVa(SERVICE_BASE), &[])
                .and_then(|l| l.with_objects(GuestVa(OBJECT_BASE)))
                .map_err(|_| Reason::Services)?;
            finish(
                plan.link_diagnostic_with_services(Default::default(), NoTls, catalog, layout),
                record,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(providers: bool) -> Record {
        Record {
            reason: Reason::MissingDependency,
            cleanup_failed: false,
            providers,
            program_name: providers,
            entropy: providers,
            attribute_gate: AttributeGate::Admitted,
            counts: if providers {
                [3, 1024, 2, 1, 0, 1, 5, 4, 1, 3, 0, 2, 1]
            } else {
                [3, 1024, 2, 1, 0, 2, 5, 0, 1, 3, 0, 2, 0]
            },
        }
    }
    #[test]
    fn protocol_requires_exact_version_shape_codes_and_bounded_counts() {
        for providers in [false, true] {
            for reason in Reason::ALL {
                let record = Record {
                    reason,
                    ..record(providers)
                };
                assert_eq!(Record::decode(&record.encode()), Some(record));
            }
        }
        let good = record(true).encode();
        for (index, value) in [
            (0, 0),
            (7, b'1'),
            (8, 255),
            (9, 2),
            (10, 2),
            // Unknown attribute gate code; not-evaluated or refused with
            // admitted records; reserved byte.
            (11, 12),
            (11, 0),
            (11, 2),
            (12, 2),
            (13, 2),
            (14, 1),
            (15, 1),
            (16, 0),
            (16, 17),
            (31, 255),
            // Uncovered dependency records exceed the records before coverage.
            (56, 3),
            // Unresolved and catalog-bound symbols exceed the symbol limit.
            (66, 4),
            (74, 4),
            // More unresolved weak rows than unresolved, bound and absent rows.
            (48, 10),
            // More, or (while admitted) fewer, admitted records than raw ones.
            (80, 2),
            (80, 0),
            // Weak counts beyond the symbol limit.
            (90, 4),
            (98, 4),
            // More proven-absent rows than preflight weak rows.
            (96, 1),
            (106, 4),
            // Object requirements beyond the symbol limit left by the others.
            (114, 4),
        ] {
            let mut bad = good;
            bad[index] = value;
            assert!(Record::decode(&bad).is_none(), "{index}");
        }
        // Each count is bounded by the producer's own limit, not a copy of it.
        let weak = linkage::Limits::default().symbols as u64;
        let at_limit = Record {
            reason: Reason::MissingDependency,
            cleanup_failed: false,
            providers: true,
            program_name: false,
            entropy: true,
            attribute_gate: AttributeGate::Admitted,
            counts: [3, 1024, 2, 1, weak, 1, weak, 0, 1, weak, 0, 0, 0],
        };
        let over = Record {
            counts: [3, 1024, 2, 1, weak + 1, 1, weak + 1, 0, 1, weak, 0, 0, 0],
            ..at_limit
        }
        .encode();
        assert_eq!(Record::decode(&at_limit.encode()), Some(at_limit));
        assert!(Record::decode(&over).is_none());
        // Without a manifest, no coverage, catalog binding or guard draw can
        // be reported.
        let none = record(false).encode();
        for (index, value) in [(13, 1), (56, 1), (72, 1), (112, 1)] {
            let mut bad = none;
            bad[index] = value;
            assert!(Record::decode(&bad).is_none(), "{index}");
        }
        // Every gate code round-trips, and a refusal needs raw records.
        for code in 0..12u8 {
            let gate = AttributeGate::from_code(code).unwrap();
            assert_eq!(gate.code(), code);
            let mut record = record(true);
            record.attribute_gate = gate;
            if gate != AttributeGate::Admitted {
                record.counts[8] = 0;
            }
            assert_eq!(Record::decode(&record.encode()), Some(record));
        }
        let mut refused = record(true);
        refused.attribute_gate = AttributeGate::Refused(attributes::Error::Duplicate);
        refused.counts[3] = 0;
        refused.counts[8] = 0;
        assert!(Record::decode(&refused.encode()).is_none());
        assert!(Record::decode(&good[..RECORD_BYTES - 1]).is_none());
        assert!(Record::decode(&[good.as_slice(), b"extra"].concat()).is_none());
        // The previous 112-byte version is refused rather than misread.
        let mut third = [0; 112];
        third[..8].copy_from_slice(b"NWSTART3");
        third[16] = 1;
        assert!(Record::decode(&third).is_none());
        // The 80-byte version is refused rather than misread.
        let mut previous = [0; 80];
        previous[..8].copy_from_slice(b"NWSTART2");
        previous[16] = 1;
        assert!(Record::decode(&previous).is_none());
        // The first 56-byte version is refused rather than misread.
        let mut old = [0; 56];
        old[..8].copy_from_slice(b"NWSTART1");
        old[16] = 1;
        assert!(Record::decode(&old).is_none());
    }
    #[test]
    fn only_leading_flags_with_values_select_options() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let with = args(&["--providers", "m", "a", "b"]);
        let (options, inputs) = split(&with).unwrap();
        assert_eq!(options.manifest.unwrap(), "m");
        assert_eq!(options.program_name, None);
        assert_eq!(inputs, &with[2..]);
        let later = args(&["a", "--providers", "m"]);
        assert_eq!(
            split(&later).unwrap(),
            (Options::default(), later.as_slice())
        );
        assert!(split(&args(&["--providers"])).is_none());
        assert_eq!(split(&args(&["--providers", "m"])).unwrap().1.len(), 0);
        for order in [
            args(&["--program-name", "/a/b", "--providers", "m", "x"]),
            args(&["--providers", "m", "--program-name", "/a/b", "x"]),
        ] {
            let (options, inputs) = split(&order).unwrap();
            assert_eq!(options.manifest.unwrap(), "m");
            assert_eq!(options.program_name.unwrap(), "/a/b");
            assert_eq!(inputs, &order[4..]);
        }
        assert!(split(&args(&["--program-name", "a", "--program-name", "b", "x"])).is_none());
        assert!(split(&args(&["--providers", "m", "--providers", "n", "x"])).is_none());
        assert!(split(&args(&["--program-name"])).is_none());
    }
    #[test]
    fn program_name_is_bounded_printable_ascii() {
        let name = |s: &str| program_name(&OsString::from(s)).map(<[u8]>::to_vec);
        assert_eq!(name("/app/run.bin"), Some(b"/app/run.bin".to_vec()));
        assert_eq!(name(""), Some(Vec::new()));
        for bad in ["tab\there", "line\nbreak", "del\u{7f}", "caf\u{e9}"] {
            assert_eq!(name(bad), None, "{bad:?}");
        }
        assert!(name(&"x".repeat(MAX_ARGV0)).is_some());
        assert!(name(&"x".repeat(MAX_ARGV0 + 1)).is_none());
    }
}
