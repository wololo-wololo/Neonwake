//! Shareable JSON report. It never contains paths or input text. Unless the
//! fixture is synthetic, it also omits addresses, opcodes and memory contents.

use std::collections::BTreeSet;

use crate::fixture::{Capability, FORMAT_VERSION, Limitation, Origin, Region};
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

fn quote(text: &str) -> String {
    // Build metadata is the only text not fixed at compile time in this crate.
    let safe = |c: &char| matches!(c, ' '..='~') && !matches!(c, '"' | '\\');
    format!("\"{}\"", text.chars().filter(safe).collect::<String>())
}

fn list<T>(items: impl IntoIterator<Item = T>, format: impl Fn(T) -> String) -> String {
    let items: Vec<_> = items.into_iter().map(format).collect();
    format!("[{}]", items.join(","))
}

fn optional<T>(value: Option<T>, format: impl Fn(T) -> String) -> String {
    value.map_or_else(|| "null".to_owned(), format)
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
            format!(
                r#"{{"id":{id},"queue":{},"required_work":{},"executed_work":{}}}"#,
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
            ("report_version", "1".to_owned()),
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
            ("executor", quote("synthetic-cpu")),
            ("gpu", "null".to_owned()),
            ("cache", quote("cold")),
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
