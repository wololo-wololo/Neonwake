//! Pre-link admission preview over planned LOADs and raw parameters.
use super::{
    CodeLimits,
    admit::EXECUTE,
    parameters::{ParameterError, relocated_fields},
};
use nw_loader::container::{
    parameters::{self, Kind, Parameters},
    sparse::{Role, Segment, SparseModulePlan, SparseProcessPlan},
};

/// ELF `PT_GNU_RELRO`.
const RELRO: u32 = 0x6474_e552;

/// The admission rules a declared layout can be checked against before
/// linking. `startup-check` reports it when the real inputs cannot link yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewGate {
    /// Executable LOADs and parameter envelopes satisfy the preview rules.
    WithinProfile,
    /// Executable LOADs or bytes above [`CodeLimits`].
    CodeLimit,
    /// A RELRO interval would split an executable LOAD (admission `SplitCode`).
    SplitCode,
    Parameters(ParameterError),
}

/// A projection of admission over the plan and raw (pre-relocation) parameter
/// envelopes. It is not admission: final views, live permissions, relocated
/// values, catalog tokens, pool placement and capacity need a linked image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Preview {
    /// Executable LOADs with initialized bytes. Admission requires one final
    /// view per executable LOAD, so this equals its code range count unless
    /// the gate is `SplitCode`.
    pub code_ranges: usize,
    pub code_bytes: u64,
    /// The main module's process envelope size; 0 if absent or refused.
    pub process_parameter_bytes: u64,
    /// Relocation records inside it; 0 if absent or refused.
    pub relocated_parameter_fields: usize,
    pub gate: PreviewGate,
}

/// Projects admission onto a plan. `parameters[m]` is module `m`'s raw
/// inspection (`ProgramPayloads::inspect_parameters`) from the same input.
/// The first refusal in admission order (code, then parameters) is the gate.
/// O(S + P·R) for S LOADs, P envelopes and R relocations of their modules.
pub fn preview(
    plan: &SparseProcessPlan<'_>,
    parameters: &[Result<Parameters, parameters::Error>],
    limits: CodeLimits,
) -> Preview {
    let limits = CodeLimits {
        ranges: limits.ranges.min(CodeLimits::DEFAULT.ranges),
        bytes: limits.bytes.min(CodeLimits::DEFAULT.bytes),
    };
    let mut out = Preview {
        code_ranges: 0,
        code_bytes: 0,
        process_parameter_bytes: 0,
        relocated_parameter_fields: 0,
        gate: PreviewGate::WithinProfile,
    };
    let initialized = |s: &Segment| {
        let file = s.file_range();
        (file.end - file.start).min(s.range().len())
    };
    let mut split = false;
    for module in plan.modules() {
        let relro = relro_intervals(module.layout());
        for segment in module.layout().segments() {
            if segment.declared_flags() & EXECUTE == 0 {
                continue;
            }
            let (start, end) = (
                segment.range().start().0,
                segment.range().start().0 + segment.range().len(),
            );
            // The linker splits a LOAD at every merged RELRO boundary inside it.
            split |= relro
                .iter()
                .any(|r| r.start < end && start < r.end && (start < r.start || r.end < end));
            let bytes = initialized(segment);
            if bytes != 0 {
                out.code_ranges += 1;
                out.code_bytes = out.code_bytes.saturating_add(bytes);
            }
        }
    }
    if split {
        out.gate = PreviewGate::SplitCode;
        return out;
    }
    if out.code_ranges > limits.ranges || out.code_bytes > limits.bytes {
        out.gate = PreviewGate::CodeLimit;
        return out;
    }
    let (mut bytes, mut fields) = (0, 0);
    for (m, module) in plan.modules().iter().enumerate() {
        let layout = module.layout();
        let bias = layout.placement().bias;
        let refused = |e| PreviewGate::Parameters(e);
        let records = match parameters.get(m) {
            Some(Ok(records)) => records.records(),
            Some(Err(parameters::Error::Duplicate)) => {
                out.gate = refused(ParameterError::Duplicate);
                return out;
            }
            Some(Err(parameters::Error::Source(_))) | None => {
                out.gate = refused(ParameterError::Unreadable);
                return out;
            }
            Some(Err(_)) => {
                out.gate = refused(ParameterError::Extent);
                return out;
            }
        };
        for record in records {
            let main = layout.placement().role == Role::Main;
            if record.kind() == Kind::Process && !main {
                out.gate = refused(ParameterError::CompanionProcess);
                return out;
            }
            let file = record.file_range();
            let size = file.end - file.start;
            let start = bias.saturating_add(record.address());
            let end = start.saturating_add(size);
            let held = layout.segments().iter().any(|s| {
                let first = s.range().start().0;
                first <= start && end <= first + initialized(s)
            });
            if !held {
                out.gate = refused(ParameterError::Extent);
                return out;
            }
            match relocated_fields(module.metadata().relocations(), bias, start, end) {
                Ok(count) if record.kind() == Kind::Process => (bytes, fields) = (size, count),
                Ok(_) => {}
                Err(e) => {
                    out.gate = refused(e);
                    return out;
                }
            }
        }
    }
    out.process_parameter_bytes = bytes;
    out.relocated_parameter_fields = fields;
    out
}

/// A module's RELRO descriptor ranges, sorted and merged as the linker merges
/// them before partitioning LOADs. O(D log D) for D descriptors.
fn relro_intervals(layout: &SparseModulePlan<'_>) -> Vec<std::ops::Range<u64>> {
    let mut intervals: Vec<_> = layout
        .descriptors()
        .iter()
        .filter(|d| d.kind == RELRO)
        .filter_map(|d| d.memory.clone())
        .filter(|r| r.start < r.end)
        .collect();
    intervals.sort_unstable_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<u64>> = Vec::with_capacity(intervals.len());
    for r in intervals {
        match merged.last_mut() {
            Some(last) if last.end >= r.start => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}
