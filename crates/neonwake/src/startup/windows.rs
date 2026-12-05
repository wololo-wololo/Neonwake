use super::{ExitCode, OsString, unavailable};
use nw_exec::{
    services::{
        Service,
        catalog::{Catalog, GUARD_BYTES, MAX_ARGV0, ObjectValues},
        manifest::{self, MAX_MANIFEST_BYTES, ManifestError},
    },
    startup::{self, CodeLimits, ParameterError, PreviewGate},
};
use nw_host::worker::{ExitObservation, Limits, OutputState, Stop, run_worker};
use nw_loader::container::{
    Container,
    attributes::{self, AttributePlan},
    binding::{self, BindingPlan},
    linkage::{self, LinkageReport, Outcome},
    parameters::{MAX_PARAMETER_BYTES, PREFIX_BYTES},
    patches,
    sparse::{
        self, ModuleInput, ModulePlacement, Role, SparseProcessPlan,
        linked::{
            self, BuildError, DiagnosticLinkedImage,
            services::{self, NoServices, Resolver, Summary, summarize, summarize_classified},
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

pub(super) mod run;

const MAX_MODULES: usize = 16;
const MAX_INPUT: u64 = 512 << 20;
const RECORD_BYTES: usize = 160;
const VERSION: &[u8; 8] = b"NWSTART5";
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

/// Defines `REFUSALS`, the attribute refusals in record-code order, and
/// `refusal_code`, from one list. The match is exhaustive, so a refusal kind
/// missing from the list does not compile, and every listed kind is in the
/// table; the check after `AttributeGate` ties each code to its table position.
macro_rules! refusals {
    ($($kind:ident = $code:literal),+ $(,)?) => {
        const REFUSALS: &[attributes::Error] = &[$(attributes::Error::$kind),+];
        /// The record code of a refusal.
        const fn refusal_code(e: attributes::Error) -> u8 {
            match e {
                $(attributes::Error::$kind => $code),+
            }
        }
    };
}

/// Attribute classification, evaluated independently of the dependency gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttributeGate {
    NotEvaluated,
    Admitted,
    Refused(attributes::Error),
}
impl AttributeGate {
    refusals! {
        UnsupportedTag = 2,
        ReservedBits = 3,
        UnsupportedFlags = 4,
        MissingLibrary = 5,
        DirectionConflict = 6,
        AmbiguousLibrary = 7,
        UnsupportedFamily = 8,
        Duplicate = 9,
        Limit = 10,
        Allocation = 11,
    }
    fn code(self) -> u8 {
        match self {
            Self::NotEvaluated => 0,
            Self::Admitted => 1,
            Self::Refused(e) => Self::refusal_code(e),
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
// Every table entry encodes to its own position, so codes are distinct and
// contiguous, and `from_code` inverts `code` for every refusal kind.
const _: () = {
    let mut i = 0;
    while i < AttributeGate::REFUSALS.len() {
        assert!(AttributeGate::refusal_code(AttributeGate::REFUSALS[i]) as usize == i + 2);
        i += 1;
    }
};

/// Weak classification, evaluated independently of the dependency gate. A
/// refusal is reported as such, never as zero weak rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WeakGate {
    NotEvaluated,
    /// The strict plan classified every row and every relocation use of a
    /// proven-absent weak symbol is admitted.
    Classified,
    /// The strict plan refused; its weak counts are unknown, not zero.
    Binding(binding::Error),
    /// A proven-absent weak symbol has a relocation use the link refuses.
    AbsentWeakUse,
}
impl WeakGate {
    const ALL: [Self; 5] = [
        Self::NotEvaluated,
        Self::Classified,
        Self::Binding(binding::Error::Limit),
        Self::Binding(binding::Error::Allocation),
        Self::AbsentWeakUse,
    ];
    /// Exhaustive, so a new binding refusal does not compile without a code.
    const fn code(self) -> u8 {
        match self {
            Self::NotEvaluated => 0,
            Self::Classified => 1,
            Self::Binding(binding::Error::Limit) => 2,
            Self::Binding(binding::Error::Allocation) => 3,
            Self::AbsentWeakUse => 4,
        }
    }
    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }
    fn label(self) -> &'static str {
        match self {
            Self::NotEvaluated => "not-evaluated",
            Self::Classified => "classified",
            Self::Binding(binding::Error::Limit) => "weak-binding-limit",
            Self::Binding(binding::Error::Allocation) => "weak-binding-allocation",
            Self::AbsentWeakUse => "absent-weak-use",
        }
    }
}
// Every gate encodes to its own position in `ALL`.
const _: () = {
    let mut i = 0;
    while i < WeakGate::ALL.len() {
        assert!(WeakGate::ALL[i].code() as usize == i);
        i += 1;
    }
};

/// Records proven-absent rows from the coverage summary, then the weak gate and
/// its counts. The absent count is written first, so a record stopped by the
/// gate's invariant still accounts for every preflight weak row and decodes.
fn record_weak(
    record: &mut Record,
    strict: Result<BindingPlan<'_, '_>, binding::Error>,
    summary: &Summary,
) -> Result<(), Reason> {
    // From the summary, so it stays consistent with the unresolved count;
    // `weak_gate` checks that the strict plan agrees.
    record.counts[10] = summary.absent_weak_symbols as u64;
    let (gate, bound, blocked) = weak_gate(strict, summary)?;
    record.weak_gate = gate;
    record.counts[9] = bound;
    record.counts[11] = blocked;
    Ok(())
}

/// The weak gate with weak rows bound and still refused, from the strict plan's
/// own result and the coverage summary of the same report. A strict-plan refusal
/// is a typed gate with unknown (zero) counts. The plan's proven-absent rows
/// must equal the summary's, which the record reports as `weak_absent_records`.
fn weak_gate(
    strict: Result<BindingPlan<'_, '_>, binding::Error>,
    summary: &Summary,
) -> Result<(WeakGate, u64, u64), Reason> {
    let bindings = match strict {
        Ok(bindings) => bindings,
        Err(error) => return Ok((WeakGate::Binding(error), 0, 0)),
    };
    let weak = bindings.weak_summary();
    if weak.absent != summary.absent_weak_symbols {
        return Err(Reason::PreflightInvariant);
    }
    let catalog = summary.weak_resolver_symbols;
    let bound = weak.definitions + weak.candidates + catalog;
    // Catalog-bound weak rows are a subset of the strictly blocked ones.
    let blocked = weak
        .blocked
        .checked_sub(catalog)
        .ok_or(Reason::PreflightInvariant)?;
    let gate = match patches::check_absent_weak_uses(&bindings) {
        Ok(_) => WeakGate::Classified,
        Err(patches::Error::AbsentWeakUse) => WeakGate::AbsentWeakUse,
        Err(_) => return Err(Reason::PreflightInvariant),
    };
    Ok((gate, bound as u64, blocked as u64))
}

/// The pre-link admission preview (#143), a projection of the owner's code and
/// parameter rules over the declared layout under the default code limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreviewCode {
    NotEvaluated,
    Evaluated(PreviewGate),
}
impl PreviewCode {
    const PARAMETERS: [ParameterError; 6] = [
        ParameterError::Extent,
        ParameterError::Unreadable,
        ParameterError::RelocatedPrefix,
        ParameterError::Straddle,
        ParameterError::CompanionProcess,
        ParameterError::Duplicate,
    ];
    fn code(self) -> u8 {
        match self {
            Self::NotEvaluated => 0,
            Self::Evaluated(PreviewGate::WithinProfile) => 1,
            Self::Evaluated(PreviewGate::CodeLimit) => 2,
            Self::Evaluated(PreviewGate::Parameters(e)) => match e {
                ParameterError::Extent => 3,
                ParameterError::Unreadable => 4,
                ParameterError::RelocatedPrefix => 5,
                ParameterError::Straddle => 6,
                ParameterError::CompanionProcess => 7,
                ParameterError::Duplicate => 8,
            },
            Self::Evaluated(PreviewGate::SplitCode) => 9,
        }
    }
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::NotEvaluated,
            1 => Self::Evaluated(PreviewGate::WithinProfile),
            2 => Self::Evaluated(PreviewGate::CodeLimit),
            9 => Self::Evaluated(PreviewGate::SplitCode),
            n => Self::Evaluated(PreviewGate::Parameters(
                *Self::PARAMETERS.get(usize::from(n).checked_sub(3)?)?,
            )),
        })
    }
    fn label(self) -> &'static str {
        match self {
            Self::NotEvaluated => "not-evaluated",
            Self::Evaluated(PreviewGate::WithinProfile) => "within-profile",
            Self::Evaluated(PreviewGate::CodeLimit) => "code-limit",
            Self::Evaluated(PreviewGate::SplitCode) => "split-code",
            Self::Evaluated(PreviewGate::Parameters(e)) => match e {
                ParameterError::Extent => "parameter-extent",
                ParameterError::Unreadable => "parameter-unreadable",
                ParameterError::RelocatedPrefix => "parameter-relocated-prefix",
                ParameterError::Straddle => "parameter-straddle",
                ParameterError::CompanionProcess => "parameter-companion-process",
                ParameterError::Duplicate => "parameter-duplicate",
            },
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
    weak_gate: WeakGate,
    preview: PreviewCode,
    // Supplied modules, input bytes, missing dependency records, raw attributes,
    // unresolved weak symbol records, dependency records still missing after
    // coverage, unresolved undefined symbol requirements after guest and catalog
    // lookup, catalog-bound symbol requirements, admitted attribute records,
    // weak rows bound (weak definitions, weak-involved exact candidates and
    // catalog-bound weak references), proven-absent weak references, weak rows
    // still refused, support-family catalog-bound requirements (#139),
    // catalog-owned object requirements (#130), then the admission preview's
    // executable LOADs, initialized executable bytes, main process-parameter
    // bytes and relocated parameter fields. No names, addresses, hashes,
    // identities, guard bytes or file paths.
    counts: [u64; 18],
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
        bytes[14] = self.preview.code();
        bytes[15] = self.weak_gate.code();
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
            || (bytes[13] != 0 && bytes[10] == 0)
        {
            return None;
        }
        let reason = *Reason::ALL.get(usize::from(bytes[8]))?;
        let providers = bytes[10] != 0;
        let attribute_gate = AttributeGate::from_code(bytes[11])?;
        let preview = PreviewCode::from_code(bytes[14])?;
        let weak_gate = WeakGate::from_code(bytes[15])?;
        let mut counts = [0; 18];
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
            || counts[13] > max_symbols - counts[6] - counts[7] - counts[10]
            // Weak-policy rows are unresolved, catalog-bound or proven absent.
            || counts[4] > counts[6] + counts[7] + counts[10]
            || counts[10] > counts[4]
            || (!providers
                && (counts[5] != counts[2]
                    || counts[7] != 0
                    || counts[12] != 0
                    || counts[13] != 0))
            || counts[8] > counts[3]
            || match attribute_gate {
                AttributeGate::Admitted => counts[8] != counts[3],
                AttributeGate::Refused(_) => counts[3] == 0 || counts[8] != 0,
                AttributeGate::NotEvaluated => counts[8] != 0,
            }
            || counts[9] > max_symbols
            || counts[11] > max_symbols - counts[9]
            || match weak_gate {
                // Proven-absent rows come from the coverage summary, so a
                // worker stopped by the weak gate's invariant still reports them.
                WeakGate::NotEvaluated | WeakGate::Binding(_) => counts[9] != 0 || counts[11] != 0,
                WeakGate::Classified => false,
                WeakGate::AbsentWeakUse => counts[10] == 0,
            }
            // Support-bound requirements are a subset of the catalog-bound ones.
            || counts[12] > counts[7]
            || !preview_consistent(preview, &counts)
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
            weak_gate,
            preview,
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
/// Preview counts agree with their gate: none unless evaluated; at least one
/// executable LOAD (planning admits only executable entries); default limits
/// hold exactly unless the gate is `code-limit`; parameters only within the
/// profile, at most one 64 KiB envelope whose fields are whole 8-byte words
/// after the 24-byte prefix.
fn preview_consistent(preview: PreviewCode, counts: &[u64; 18]) -> bool {
    let [ranges, bytes, parameter_bytes, fields] = [counts[14], counts[15], counts[16], counts[17]];
    let within = ranges <= CodeLimits::DEFAULT.ranges as u64 && bytes <= CodeLimits::DEFAULT.bytes;
    let parameters = parameter_bytes == 0 && fields == 0
        || (PREFIX_BYTES as u64..=MAX_PARAMETER_BYTES as u64).contains(&parameter_bytes)
            && fields <= (parameter_bytes - PREFIX_BYTES as u64) / 8;
    match preview {
        PreviewCode::NotEvaluated => counts[14..] == [0; 4],
        PreviewCode::Evaluated(gate) => {
            ranges != 0
                && ranges <= bytes
                && match gate {
                    PreviewGate::WithinProfile => within && parameters,
                    PreviewGate::CodeLimit => !within && parameter_bytes == 0 && fields == 0,
                    PreviewGate::Parameters(_) => within && parameter_bytes == 0 && fields == 0,
                    PreviewGate::SplitCode => parameter_bytes == 0 && fields == 0,
                }
        }
    }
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
        support,
        objects,
        executable_loads,
        executable_bytes,
        parameter_bytes,
        parameter_fields,
    ] = record.counts;
    let attribute_gate = record.attribute_gate.label();
    let weak_gate = record.weak_gate.label();
    let preview = record.preview.label();
    let providers = if record.providers { "manifest" } else { "none" };
    // Reported only after a successful host draw; the bytes are never reported.
    let entropy = if record.entropy { "host" } else { "none" };
    let name = if record.program_name {
        "explicit"
    } else {
        "none"
    };
    println!(
        r#"{{"startup":"untested","phase":"{phase}","reason":"{reason}","execution":"not-attempted","guest_instructions":0,"providers":"{providers}","modules":{modules},"input_bytes":{bytes},"missing_dependency_records":{missing},"raw_attribute_records":{attributes},"unresolved_weak_records":{weak},"uncovered_dependency_records":{uncovered},"unresolved_symbol_requirements":{unresolved},"catalog_bound_symbol_requirements":{bound},"support_bound_symbol_requirements":{support},"attribute_gate":"{attribute_gate}","admitted_attribute_records":{admitted},"weak_gate":"{weak_gate}","weak_bound_records":{weak_bound},"weak_absent_records":{weak_absent},"weak_blocked_records":{weak_blocked},"cleanup_failed":{},"admission_preview":"{preview}","executable_loads":{executable_loads},"executable_bytes":{executable_bytes},"process_parameter_bytes":{parameter_bytes},"relocated_parameter_fields":{parameter_fields},"worker_exit":0,"capture":"complete","backend":"model","placement":"diagnostic-4gib-slots","deadline_ms":60000,"catalog_bound_object_requirements":{objects},"guard_entropy":"{entropy}","program_name":"{name}"}}"#,
        record.cleanup_failed,
    );
    ExitCode::from(3)
}

pub(crate) fn worker(args: &[OsString]) -> ExitCode {
    let Some((options, paths)) = split(args).filter(|(o, p)| {
        (1..=MAX_MODULES).contains(&p.len())
            && o.program_name.is_none_or(|n| program_name(n).is_some())
    }) else {
        return ExitCode::from(2);
    };
    let mut record = Record {
        reason: Reason::ExecutionPolicy,
        cleanup_failed: false,
        providers: options.manifest.is_some(),
        program_name: options.program_name.is_some(),
        entropy: false,
        attribute_gate: AttributeGate::NotEvaluated,
        weak_gate: WeakGate::NotEvaluated,
        preview: PreviewCode::NotEvaluated,
        counts: [
            paths.len() as u64,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ],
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

/// Read-only, bounded manifest bytes, shared by provider and activation configuration.
fn read_manifest(path: &OsStr) -> Result<Vec<u8>, Reason> {
    let file = File::open(path).map_err(|_| Reason::ManifestUnavailable)?;
    let metadata = file.metadata().map_err(|_| Reason::ManifestUnavailable)?;
    if !metadata.is_file() {
        return Err(Reason::ManifestType);
    }
    let size = metadata.len();
    if size > MAX_MANIFEST_BYTES as u64 {
        return Err(Reason::ManifestLimit);
    }
    read_bounded(
        file,
        size,
        Reason::ManifestUnavailable,
        Reason::ManifestChanged,
    )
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
    let bytes = read_manifest(path)?;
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

/// Opens every input read-only, admits the aggregate metadata size against
/// `MAX_INPUT` before any file-sized allocation (adding each size to
/// `input_bytes` as it is admitted), then reads each retained handle with
/// `read_bounded`. Shared by `startup-check` and `startup-run`.
fn read_inputs(paths: &[OsString], input_bytes: &mut u64) -> Result<Vec<Vec<u8>>, Reason> {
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
        *input_bytes = input_bytes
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
    Ok(buffers)
}

/// Plans input zero as main and the rest as companions in disjoint 4 GiB
/// diagnostic slots on the model backend, with `headroom` bytes of explicit
/// later-allocation capacity (zero for admission only).
fn plan_inputs(buffers: &[Vec<u8>], headroom: usize) -> Result<SparseProcessPlan<'_>, Reason> {
    plan_inputs_backend(buffers, headroom, nw_memory::Backend::Model)
}
fn plan_inputs_backend(
    buffers: &[Vec<u8>],
    headroom: usize,
    backend: nw_memory::Backend,
) -> Result<SparseProcessPlan<'_>, Reason> {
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
    let plan = SparseProcessPlan::new(&inputs, backend, Default::default()).map_err(plan_reason)?;
    if headroom == 0 {
        return Ok(plan);
    }
    plan.with_runtime_headroom(headroom).map_err(plan_reason)
}

fn plan_reason(error: sparse::Error) -> Reason {
    match error {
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
    }
}

fn link_reason(error: linked::Error) -> Reason {
    match error {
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
}

fn record_summary(record: &mut Record, summary: Summary) {
    record.counts[5] = summary.uncovered_dependencies as u64;
    record.counts[6] = summary.unresolved_symbols as u64;
    record.counts[7] = summary.resolver_symbols as u64;
    record.counts[12] = summary.classified_resolver_symbols as u64;
    record.counts[13] = summary.object_symbols as u64;
}

fn finish<A, R: Resolver>(
    result: Result<DiagnosticLinkedImage<'_, A, R>, BuildError>,
    record: &mut Record,
) -> Result<(), Reason> {
    let image = result.map_err(|error| {
        record.cleanup_failed = error.cleanup.is_some();
        link_reason(error.cause)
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
    let buffers = read_inputs(paths, &mut record.counts[1])?;
    let plan = plan_inputs(&buffers, 0)?;
    // The owner's code and parameter rules over the declared layout. Planning
    // already parsed every input, so a parse failure here leaves the preview
    // not evaluated rather than refusing the check.
    let parameters: Option<Vec<_>> = buffers
        .iter()
        .map(|bytes| {
            let payloads = Container::parse(bytes).ok()?.program_payloads().ok()?;
            Some(payloads.inspect_parameters())
        })
        .collect();
    if let Some(parameters) = parameters {
        let preview = startup::preview(&plan, &parameters, CodeLimits::DEFAULT);
        record.preview = PreviewCode::Evaluated(preview.gate);
        record.counts[14] = preview.code_ranges as u64;
        record.counts[15] = preview.code_bytes;
        record.counts[16] = preview.process_parameter_bytes;
        record.counts[17] = preview.relocated_parameter_fields as u64;
    }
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
            Some((catalog, Ok(facts))) => summarize_classified(&report, *catalog, facts, |token| {
                catalog
                    .handler(token)
                    .is_ok_and(|service| Service::SUPPORT.contains(&service))
            }),
            _ => summarize(&report, &NoServices, &()),
        };
        record_summary(record, summary);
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
        record_weak(record, BindingPlan::strict_diagnostic(&report), &summary)?;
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
            weak_gate: WeakGate::Classified,
            preview: PreviewCode::Evaluated(PreviewGate::WithinProfile),
            counts: if providers {
                [3, 1024, 2, 1, 0, 1, 5, 4, 1, 3, 0, 2, 3, 1, 2, 64, 48, 3]
            } else {
                [3, 1024, 2, 1, 0, 2, 5, 0, 1, 3, 0, 2, 0, 0, 2, 64, 48, 3]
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
            // Unknown preview code.
            (14, 10),
            // Unknown weak gate code.
            (15, 5),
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
            // More support-bound than catalog-bound requirements.
            (112, 5),
            // Object requirements beyond the symbol limit left by the others.
            (122, 4),
            // Preview: no executable LOAD; fewer bytes than LOADs; a parameter
            // envelope below the prefix or above 64 KiB; more fields than
            // whole words after the prefix; a refusal or code-limit gate with
            // in-profile counts; not evaluated with counts.
            (128, 0),
            (136, 1),
            (144, 23),
            (146, 1),
            (152, 4),
            (14, 2),
            (14, 3),
            (14, 0),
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
            weak_gate: WeakGate::Classified,
            preview: PreviewCode::NotEvaluated,
            counts: [
                3, 1024, 2, 1, weak, 1, weak, 0, 1, weak, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        };
        let over = Record {
            counts: [
                3,
                1024,
                2,
                1,
                weak + 1,
                1,
                weak + 1,
                0,
                1,
                weak,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
            ..at_limit
        }
        .encode();
        assert_eq!(Record::decode(&at_limit.encode()), Some(at_limit));
        assert!(Record::decode(&over).is_none());
        // Without a manifest, no coverage, catalog binding or guard draw can
        // be reported.
        let none = record(false).encode();
        for (index, value) in [(13, 1), (56, 1), (72, 1), (112, 1), (120, 1)] {
            let mut bad = none;
            bad[index] = value;
            assert!(Record::decode(&bad).is_none(), "{index}");
        }
        // Every gate code round-trips, a code past the table decodes to
        // nothing, and a refusal needs raw records.
        let codes = AttributeGate::REFUSALS.len() as u8 + 2;
        assert_eq!(AttributeGate::from_code(codes), None);
        for code in 0..codes {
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
        // Every weak gate code round-trips; counts must match the gate.
        assert_eq!(WeakGate::from_code(WeakGate::ALL.len() as u8), None);
        for gate in WeakGate::ALL {
            assert_eq!(WeakGate::from_code(gate.code()), Some(gate));
            let mut record = record(true);
            record.weak_gate = gate;
            // `record` has bound and blocked weak rows but none proven absent.
            let consistent = gate == WeakGate::Classified;
            assert_eq!(
                Record::decode(&record.encode()).is_some(),
                consistent,
                "{gate:?}"
            );
            record.counts[9] = 0;
            record.counts[11] = 0;
            let consistent = !matches!(gate, WeakGate::AbsentWeakUse);
            assert_eq!(
                Record::decode(&record.encode()).as_ref() == Some(&record),
                consistent,
                "{gate:?}"
            );
            // Proven-absent rows come from the summary and are valid with
            // every gate.
            record.counts[4] = 1;
            record.counts[10] = 1;
            assert_eq!(
                Record::decode(&record.encode()).as_ref(),
                Some(&record),
                "{gate:?}"
            );
            // Either unknown count alone breaks a gate that did not classify.
            for index in [9, 11] {
                let mut one = Record {
                    counts: record.counts,
                    ..record
                };
                one.counts[index] = 1;
                let consistent = matches!(gate, WeakGate::Classified | WeakGate::AbsentWeakUse);
                assert_eq!(
                    Record::decode(&one.encode()).is_some(),
                    consistent,
                    "{gate:?} {index}"
                );
            }
        }
        // Every preview code round-trips with counts consistent with it.
        for code in 0..10u8 {
            let preview = PreviewCode::from_code(code).unwrap();
            assert_eq!(preview.code(), code);
            let mut record = record(true);
            record.preview = preview;
            match preview {
                PreviewCode::NotEvaluated => record.counts[14..].fill(0),
                PreviewCode::Evaluated(PreviewGate::WithinProfile) => {}
                PreviewCode::Evaluated(PreviewGate::CodeLimit) => {
                    record.counts[14..].copy_from_slice(&[1, CodeLimits::DEFAULT.bytes + 1, 0, 0])
                }
                PreviewCode::Evaluated(PreviewGate::Parameters(_) | PreviewGate::SplitCode) => {
                    record.counts[16..].fill(0)
                }
            }
            assert_eq!(Record::decode(&record.encode()), Some(record));
        }
        assert!(Record::decode(&good[..RECORD_BYTES - 1]).is_none());
        assert!(Record::decode(&[good.as_slice(), b"extra"].concat()).is_none());
        // The previous 144-byte and 120-byte versions are refused rather than misread.
        let mut fourth_preview = [0; 144];
        fourth_preview[..8].copy_from_slice(b"NWSTART4");
        fourth_preview[16] = 1;
        assert!(Record::decode(&fourth_preview).is_none());
        // The previous 120-byte version is refused rather than misread.
        let mut fourth = [0; 120];
        fourth[..8].copy_from_slice(b"NWSTART4");
        fourth[16] = 1;
        assert!(Record::decode(&fourth).is_none());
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
    /// One report with one weak function reference whose exact scope the
    /// supplied companion proves absent, used by `relocs`.
    fn absent_weak(relocs: Vec<(u32, u32)>) -> Vec<Vec<u8>> {
        use nw_loader::container::test_fixtures::{Spec, pair};
        let mut main = Spec::importer();
        main.attrs.clear();
        main.symbols[0].binding = 2;
        main.relocs = relocs;
        let mut provider = Spec::provider();
        provider.symbols[0].name = b"ZBCDEFGHIJK#B#C".to_vec();
        pair(&main, &provider)
    }
    /// The gate for `buffers`, with the strict plan replaced by `refusal`.
    fn gate_for(
        buffers: &[Vec<u8>],
        refusal: Option<binding::Error>,
        adjust: impl FnOnce(&mut Summary),
    ) -> Result<(WeakGate, u64, u64), Reason> {
        let plan = nw_loader::container::test_fixtures::checked(buffers);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        let mut summary = summarize(&report, &NoServices, &());
        adjust(&mut summary);
        let strict = match refusal {
            Some(error) => Err(error),
            None => BindingPlan::strict_diagnostic(&report),
        };
        weak_gate(strict, &summary)
    }
    #[test]
    fn weak_gate_reports_refusals_instead_of_zero_rows() {
        let buffers = absent_weak(vec![(6, 1), (7, 1)]);
        let strict = None;
        assert_eq!(
            gate_for(&buffers, strict, |_| {}),
            Ok((WeakGate::Classified, 0, 0))
        );
        // A strict-plan refusal is its own typed gate with unknown counts, for
        // every refusal kind; a record carrying it says so, not "no weak rows".
        for error in [binding::Error::Limit, binding::Error::Allocation] {
            let (gate, bound, blocked) = gate_for(&buffers, Some(error), |_| {}).unwrap();
            assert_eq!((gate, bound, blocked), (WeakGate::Binding(error), 0, 0));
            assert_ne!(gate.label(), WeakGate::Classified.label());
            assert_ne!(gate.label(), WeakGate::NotEvaluated.label());
            let mut record = record(true);
            record.weak_gate = gate;
            record.counts[9] = bound;
            record.counts[11] = blocked;
            assert_eq!(Record::decode(&record.encode()), Some(record));
        }
        // An absent weak use the link refuses is reported before any link.
        // Inspection admits no other kind for a function symbol, so a nonzero
        // addend is the only refused use that can reach the gate.
        for (kind, addend) in [(1, 8), (6, 1), (7, -1), (1, i64::MIN)] {
            let mut main = nw_loader::container::test_fixtures::Spec::importer();
            main.attrs.clear();
            main.symbols[0].binding = 2;
            main.relocs = vec![(6, 1), (kind, 1)];
            let mut provider = nw_loader::container::test_fixtures::Spec::provider();
            provider.symbols[0].name = b"ZBCDEFGHIJK#B#C".to_vec();
            let buffers = vec![
                nw_loader::container::test_fixtures::bytes_with_addends(
                    &main,
                    Role::Main,
                    &[0, addend],
                    0,
                ),
                nw_loader::container::test_fixtures::bytes(&provider, Role::Shared),
            ];
            assert_eq!(
                gate_for(&buffers, strict, |_| {}),
                Ok((WeakGate::AbsentWeakUse, 0, 0)),
                "{kind} {addend}"
            );
        }
        // The strict plan and the summary must agree on proven-absent rows, and
        // catalog-bound weak rows cannot exceed the strictly blocked ones.
        assert_eq!(
            gate_for(&buffers, strict, |s| s.absent_weak_symbols = 0),
            Err(Reason::PreflightInvariant)
        );
        assert_eq!(
            gate_for(&buffers, strict, |s| s.weak_resolver_symbols = 1),
            Err(Reason::PreflightInvariant)
        );
        // A worker stopped by that invariant still writes a record the parent
        // decodes, with the proven-absent row accounted and the gate unevaluated.
        let plan = nw_loader::container::test_fixtures::checked(&buffers);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        let mut summary = summarize(&report, &NoServices, &());
        summary.weak_resolver_symbols = 1;
        let mut record = Record {
            reason: Reason::PreflightInvariant,
            cleanup_failed: false,
            providers: false,
            program_name: false,
            entropy: false,
            attribute_gate: AttributeGate::NotEvaluated,
            weak_gate: WeakGate::NotEvaluated,
            preview: PreviewCode::NotEvaluated,
            counts: [2, 1024, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        record_summary(&mut record, summary);
        assert_eq!(
            record_weak(
                &mut record,
                BindingPlan::strict_diagnostic(&report),
                &summary
            ),
            Err(Reason::PreflightInvariant)
        );
        assert_eq!(record.counts[10], 1);
        assert_eq!(record.weak_gate, WeakGate::NotEvaluated);
        assert_eq!(Record::decode(&record.encode()), Some(record));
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
