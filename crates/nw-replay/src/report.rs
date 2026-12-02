//! Shareable JSON report. It never contains paths or input text. Unless the
//! fixture is synthetic, it also omits addresses, opcodes and memory contents.

use std::collections::BTreeSet;

use crate::fixture::{Capability, FORMAT_VERSION, Limitation, Origin, Region};
use crate::json::{list, optional, quote};
use crate::{Diagnostic, Injection, Reason, named_enum};

const MAX_DIAGNOSTICS: usize = 16;
const MAX_SHOWN_BYTES: usize = 32;

named_enum! {
    #[derive(Default)]
    Verdict {
        Pass => "pass",
        Fail => "fail",
        #[default]
        Untested => "untested",
    }
}

named_enum! {
    #[derive(Default)]
    Completeness {
        ReplayComplete => "replay-complete",
        Partial => "partial",
        #[default]
        Untested => "untested",
    }
}

#[derive(Debug)]
pub struct Submission {
    pub queue: u32,
    pub required: u32,
    pub executed: u32,
    /// Each backing this submission published to, with its generation after
    /// the submission, in backing order.
    pub generations: Vec<(usize, u64)>,
}

#[derive(Debug)]
pub struct Output {
    pub expected: Region,
    pub actual: Vec<u8>,
}

impl Output {
    pub fn matched(&self) -> bool {
        self.expected.bytes == self.actual
    }
}

/// The default report is untested, so nothing passes by omission.
#[derive(Debug, Default)]
pub struct Report {
    /// None preserves the CPU interpreter's existing report format.
    pub gpu: Option<GpuEvidence>,
    pub verdict: Verdict,
    pub completeness: Completeness,
    /// `None` when the input could not be read or parsed.
    pub origin: Option<Origin>,
    pub injection: Option<Injection>,
    pub requires: BTreeSet<Capability>,
    pub unsupported: BTreeSet<Capability>,
    pub limitations: BTreeSet<Limitation>,
    pub submissions: Vec<Submission>,
    /// Final generation of each backing.
    pub generations: Vec<u64>,
    pub outputs: Vec<Output>,
    pub diagnostics: Vec<Diagnostic>,
    pub suppressed: usize,
}

#[derive(Debug, Default)]
pub struct GpuEvidence {
    pub profile: Option<nw_vulkan::Profile>,
    pub stats: nw_vulkan::schedule::Stats,
    pub error: Option<nw_vulkan::schedule::Error>,
    /// Canonical versions observed after each completed/failed fixture submission.
    pub generations: Vec<Vec<u64>>,
}
impl GpuEvidence {
    fn to_json(&self) -> String {
        let profile = optional(self.profile.as_ref(), |p| {
            format!(
                r#"{{"vendor":{},"device":{},"driver":{},"api":[{},{},{}]}}"#,
                p.vendor, p.device, p.driver, p.api[0], p.api[1], p.api[2]
            )
        });
        let s = self.stats;
        format!(
            r#"{{"profile":{profile},"submitted":{},"uncertain_submissions":{},"gpu_complete":{},"cpu_visible":{},"live_batches":{},"logical_live_bytes":{},"logical_peak_bytes":{},"error":{},"submission_generations":{}}}"#,
            s.submitted,
            s.uncertain_submissions,
            s.gpu_complete,
            s.published,
            s.live_batches,
            s.live_bytes,
            s.peak_bytes,
            optional(self.error, |e| quote(&format!("{e:?}"))),
            list(&self.generations, |g| list(g, |n| n.to_string()))
        )
    }
}

fn hex(bytes: &[u8]) -> String {
    let shown = bytes.iter().take(MAX_SHOWN_BYTES);
    quote(&shown.map(|byte| format!("{byte:02x}")).collect::<String>())
}

impl Report {
    /// Report for input that was rejected before replay.
    pub fn rejected(diagnostic: Diagnostic) -> Self {
        let mut report = Self {
            verdict: Verdict::Fail,
            ..Self::default()
        };
        report.diagnose(diagnostic);
        report
    }

    /// Report for input that could not be read, which is untested, not failed.
    pub fn unavailable() -> Self {
        let mut report = Self::default();
        report.diagnose(Reason::InputUnavailable.into());
        report
    }

    pub(crate) fn diagnose(&mut self, diagnostic: Diagnostic) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics.push(diagnostic);
        } else {
            self.suppressed += 1;
        }
    }

    pub fn to_json(&self) -> String {
        let public = self.origin == Some(Origin::Synthetic);
        let number = |value: usize| value.to_string();
        let submissions = list(self.submissions.iter().enumerate(), |(id, submission)| {
            let generations = list(&submission.generations, |(backing, generation)| {
                format!(r#"{{"backing":{backing},"generation":{generation}}}"#)
            });
            format!(
                r#"{{"id":{id},"queue":{},"required_work":{},"executed_work":{},"generations":{generations}}}"#,
                submission.queue, submission.required, submission.executed
            )
        });
        let outputs = list(&self.outputs, |output| {
            let Region {
                backing,
                offset,
                bytes,
            } = &output.expected;
            let detail = if public {
                format!(
                    r#","backing":{backing},"offset":{offset},"expected":{},"actual":{}"#,
                    hex(bytes),
                    hex(&output.actual)
                )
            } else {
                String::new()
            };
            let (matched, len) = (output.matched(), bytes.len());
            format!(r#"{{"matched":{matched},"bytes":{len}{detail}}}"#)
        });
        let diagnostics = list(&self.diagnostics, |diagnostic| {
            format!(
                r#"{{"reason":{},"line":{},"submission":{},"command":{},"value":{}}}"#,
                quote(diagnostic.reason.name()),
                optional(diagnostic.line, number),
                optional(diagnostic.submission, number),
                optional(diagnostic.command, number),
                optional(diagnostic.value.filter(|_| public), |v| v.to_string()),
            )
        });
        let capabilities =
            |set: &BTreeSet<Capability>| list(set, |capability| quote(capability.name()));
        let fields = [
            ("report_version", "2".to_owned()),
            ("fixture_version", FORMAT_VERSION.to_owned()),
            ("strict", "true".to_owned()),
            ("verdict", quote(self.verdict.name())),
            ("completeness", quote(self.completeness.name())),
            ("origin", optional(self.origin, |o| quote(o.name()))),
            ("commit", quote(env!("NW_COMMIT"))),
            ("build_inputs", quote(env!("NW_BUILD_INPUTS"))),
            ("toolchain", quote(env!("NW_TOOLCHAIN"))),
            // The only interpreter runs on the CPU and keeps no cache between
            // runs. NW-19 must report real values once a GPU is involved.
            (
                "executor",
                quote(if self.gpu.is_some() {
                    "synthetic-vulkan"
                } else {
                    "synthetic-cpu"
                }),
            ),
            ("gpu", optional(self.gpu.as_ref(), GpuEvidence::to_json)),
            (
                "cache",
                quote(if self.gpu.is_some() {
                    "no-application-cache;driver-unmeasured"
                } else {
                    "cold"
                }),
            ),
            (
                "rt_paths",
                r#"{"recognized":0,"hardware":0,"software":0,"rejected":0}"#.to_owned(),
            ),
            ("injection", optional(self.injection, |i| quote(i.name()))),
            ("requires", capabilities(&self.requires)),
            ("unsupported", capabilities(&self.unsupported)),
            (
                "limitations",
                list(&self.limitations, |limitation| quote(limitation.name())),
            ),
            ("submissions", submissions),
            (
                "backing_generations",
                list(&self.generations, |generation| generation.to_string()),
            ),
            ("outputs", outputs),
            ("diagnostics", diagnostics),
            ("diagnostics_suppressed", number(self.suppressed)),
        ];
        let fields = fields.map(|(key, value)| format!("  \"{key}\": {value}"));
        format!("{{\n{}\n}}", fields.join(",\n"))
    }
}
