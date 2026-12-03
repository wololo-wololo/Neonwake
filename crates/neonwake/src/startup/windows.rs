use super::{ExitCode, OsString, unavailable};
use nw_host::worker::{ExitObservation, Limits, OutputState, Stop, run_worker};
use nw_loader::container::{
    linkage::{self, LinkageReport, Outcome},
    sparse::{self, ModuleInput, ModulePlacement, Role, SparseProcessPlan, linked},
};
use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    path::absolute,
    time::Duration,
};

const MAX_MODULES: usize = 16;
const MAX_INPUT: u64 = 512 << 20;
const RECORD_BYTES: usize = 56;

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
}

impl Reason {
    const ALL: [Self; 31] = [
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
            Self::Attributes => ("link", "uninterpreted-attributes"),
            Self::LinkLimit => ("link", "link-limit"),
            Self::LinkAllocation => ("link", "link-allocation"),
            Self::CloseFailed => ("cleanup", "cleanup-failed"),
            Self::ExecutionPolicy => ("execution-admission", "execution-policy-unverified"),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Record {
    reason: Reason,
    cleanup_failed: bool,
    // Supplied modules, input bytes, missing dependency records, raw attributes,
    // unresolved weak symbol records. No names, addresses, hashes or file paths.
    counts: [u64; 5],
}
impl Record {
    fn encode(&self) -> [u8; RECORD_BYTES] {
        let mut bytes = [0; RECORD_BYTES];
        bytes[..8].copy_from_slice(b"NWSTART1");
        bytes[8] = self.reason as u8;
        bytes[9] = u8::from(self.cleanup_failed);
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
            || &bytes[..8] != b"NWSTART1"
            || bytes[9] > 1
            || bytes[10..16] != [0; 6]
        {
            return None;
        }
        let reason = *Reason::ALL.get(usize::from(bytes[8]))?;
        let mut counts = [0; 5];
        for (value, input) in counts.iter_mut().zip(bytes[16..].as_chunks::<8>().0) {
            *value = u64::from_le_bytes(*input);
        }
        if counts[0] == 0
            || counts[0] > MAX_MODULES as u64
            || counts[1] > MAX_INPUT
            || counts[2] > linkage::MAX_DECLARATIONS as u64
            || counts[3] > MAX_INPUT
            || counts[4] > linkage::Limits::default().symbols as u64
        {
            return None;
        }
        Some(Self {
            reason,
            cleanup_failed: bytes[9] != 0,
            counts,
        })
    }
}

pub(crate) fn run(paths: &[OsString]) -> ExitCode {
    if paths.is_empty() || paths.len() > MAX_MODULES {
        eprintln!("startup-check requires one main and at most 15 companions.");
        return ExitCode::from(2);
    }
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
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(_) => return unavailable("worker-path-unavailable"),
    };
    let mut args = vec![OsStr::new("__startup-check-worker")];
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
    let Some(record) = record.filter(|record| record.counts[0] == paths.len() as u64) else {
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
    let [modules, bytes, missing, attributes, weak] = record.counts;
    println!(
        r#"{{"startup":"untested","phase":"{phase}","reason":"{reason}","execution":"not-attempted","guest_instructions":0,"modules":{modules},"input_bytes":{bytes},"missing_dependency_records":{missing},"raw_attribute_records":{attributes},"unresolved_weak_records":{weak},"cleanup_failed":{},"worker_exit":0,"capture":"complete","backend":"model","placement":"diagnostic-4gib-slots","deadline_ms":60000}}"#,
        record.cleanup_failed,
    );
    ExitCode::from(3)
}

pub(crate) fn worker(paths: &[OsString]) -> ExitCode {
    if paths.is_empty() || paths.len() > MAX_MODULES {
        return ExitCode::from(2);
    }
    let mut record = Record {
        reason: Reason::ExecutionPolicy,
        cleanup_failed: false,
        counts: [paths.len() as u64, 0, 0, 0, 0],
    };
    if let Err(reason) = attempt(paths, &mut record) {
        record.reason = reason;
    }
    match std::io::stdout().write_all(&record.encode()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

fn attempt(paths: &[OsString], record: &mut Record) -> Result<(), Reason> {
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
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size as usize + 1)
            .map_err(|_| Reason::Allocation)?;
        file.take(size + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Reason::InputUnavailable)?;
        if bytes.len() as u64 != size {
            return Err(Reason::InputChanged);
        }
        buffers.push(bytes);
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
    }
    let image = plan.link_diagnostic(Default::default()).map_err(|error| {
        record.cleanup_failed = error.cleanup.is_some();
        match error.cause {
            linked::Error::Storage(_) => Reason::LinkStorage,
            linked::Error::Preflight(_) => Reason::LinkPreflight,
            linked::Error::Binding(_) => Reason::Binding,
            linked::Error::Patches(_) => Reason::Patches,
            linked::Error::Tls(_) => Reason::Tls,
            linked::Error::Services(_) => Reason::Services,
            linked::Error::MissingDependency => Reason::MissingDependency,
            linked::Error::UninterpretedAttributes => Reason::Attributes,
            linked::Error::Limit => Reason::LinkLimit,
            linked::Error::Allocation => Reason::LinkAllocation,
        }
    })?;
    // Diagnostic linking never grants execution admission. Close all canonical
    // storage and report the remaining policy gate even for an authored success.
    image.close().map_err(|_| {
        record.cleanup_failed = true;
        Reason::CloseFailed
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protocol_requires_exact_version_shape_codes_and_bounded_counts() {
        for reason in Reason::ALL {
            let record = Record {
                reason,
                cleanup_failed: false,
                counts: [3, 1024, 2, 1, 0],
            };
            assert_eq!(Record::decode(&record.encode()), Some(record));
        }
        let good = Record {
            reason: Reason::MissingDependency,
            cleanup_failed: false,
            counts: [3, 1024, 2, 1, 0],
        }
        .encode();
        for (index, value) in [
            (0, 0),
            (8, 255),
            (9, 2),
            (10, 1),
            (16, 0),
            (16, 17),
            (31, 255),
        ] {
            let mut bad = good;
            bad[index] = value;
            assert!(Record::decode(&bad).is_none());
        }
        // Each count is bounded by the producer's own limit, not a copy of it.
        let weak = linkage::Limits::default().symbols as u64;
        let at_limit = Record {
            reason: Reason::MissingDependency,
            cleanup_failed: false,
            counts: [3, 1024, 2, 1, weak],
        };
        let over = Record {
            counts: [3, 1024, 2, 1, weak + 1],
            ..at_limit
        }
        .encode();
        assert_eq!(Record::decode(&at_limit.encode()), Some(at_limit));
        assert!(Record::decode(&over).is_none());
        assert!(Record::decode(&good[..55]).is_none());
        assert!(Record::decode(&[good.as_slice(), b"extra"].concat()).is_none());
    }
}
