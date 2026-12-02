//! Ordered, fail-fast replay. Work counts and outputs are checked here rather
//! than trusted from the interpreter.

use crate::fixture::{Capability, Fixture, Region, Step};
use crate::memory::Memory;
use crate::report::{Completeness, Output, Report, Submission, Verdict};
use crate::{Diagnostic, Reason, named_enum, synthetic};

named_enum! {
    /// Fault that exercises a real check. An injected run can never pass.
    Injection {
        MissingBacking => "missing-backing",
        SkippedWork => "skipped-work",
    }
}

fn external_write(memory: &mut Memory, region: &Region) -> Result<(), Reason> {
    let span = memory.span(region.backing, region.offset, region.bytes.len())?;
    memory.publish(&[span], &region.bytes)
}

fn run_steps(
    fixture: &mut Fixture,
    injection: Option<Injection>,
    submissions: &mut Vec<Submission>,
) -> Result<(), Diagnostic> {
    let memory = &mut fixture.memory;
    let mut budget = synthetic::WORK_BUDGET;
    // Reused for every submission. Comparing all backings is O(backings) per
    // submission, and both counts are limited to 256 by the fixture format.
    let mut before = Vec::with_capacity(memory.backings.len());
    for step in &fixture.steps {
        match *step {
            Step::Write(ref region) => external_write(memory, region)?,
            Step::Submit {
                queue,
                payload,
                work,
            } => {
                let id = submissions.len();
                let mut executed = 0;
                before.clear();
                before.extend(memory.backings.iter().map(|backing| backing.generation));
                let result = synthetic::execute(
                    &fixture.payloads[payload].bytes,
                    &fixture.payloads,
                    memory,
                    &mut budget,
                    injection == Some(Injection::SkippedWork),
                    &mut executed,
                );
                // Recorded even if the submission failed, as its earlier
                // packets may already have published.
                let generations = (memory.backings.iter().zip(&before).enumerate())
                    .filter(|(_, (backing, old))| backing.generation != **old)
                    .map(|(index, (backing, _))| (index, backing.generation))
                    .collect();
                submissions.push(Submission {
                    queue,
                    required: work,
                    executed,
                    generations,
                });
                let complete = if executed == work {
                    Ok(())
                } else {
                    Err(Reason::SkippedWork.into())
                };
                result.and(complete).map_err(|diagnostic| Diagnostic {
                    submission: Some(id),
                    ..diagnostic
                })?;
            }
        }
    }
    Ok(())
}

fn compare(memory: &Memory, expected: Region) -> Result<Output, Reason> {
    let span = memory.span(expected.backing, expected.offset, expected.bytes.len())?;
    let actual = memory.bytes(&span).to_vec();
    Ok(Output { expected, actual })
}

pub fn replay(mut fixture: Fixture, injection: Option<Injection>) -> Report {
    let mut report = Report {
        origin: Some(fixture.origin),
        injection,
        unsupported: fixture
            .requires
            .iter()
            .copied()
            .filter(|&capability| capability != Capability::Synthetic)
            .collect(),
        requires: std::mem::take(&mut fixture.requires),
        ..Report::default()
    };
    let has_gaps = fixture.has_gaps();
    report.limitations = std::mem::take(&mut fixture.limitations);
    if !report.unsupported.is_empty() {
        report.diagnose(Reason::UnsupportedCapability.into());
        return report;
    }

    if injection == Some(Injection::MissingBacking) {
        fixture.memory.unmap_all();
    }
    // Later steps may depend on a failed one, so nothing after it is compared.
    let finished = match run_steps(&mut fixture, injection, &mut report.submissions) {
        Ok(()) => true,
        Err(diagnostic) => {
            report.diagnose(diagnostic);
            false
        }
    };
    if finished {
        for expected in fixture.expectations {
            match compare(&fixture.memory, expected) {
                Ok(output) => {
                    if !output.matched() {
                        report.diagnose(Reason::OutputMismatch.into());
                    }
                    report.outputs.push(output);
                }
                Err(reason) => report.diagnose(reason.into()),
            }
        }
    }
    if has_gaps {
        report.diagnose(Reason::CaptureIncomplete.into());
    }
    if injection.is_some() && report.diagnostics.is_empty() {
        report.diagnose(Reason::InjectionUndetected.into());
    }

    let backings = fixture.memory.backings.iter();
    report.generations = backings.map(|backing| backing.generation).collect();
    report.completeness = if finished && !has_gaps {
        Completeness::ReplayComplete
    } else {
        Completeness::Partial
    };
    report.verdict = if report.diagnostics.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../fixtures/synthetic/compute-alias.nwfix");

    fn run(text: &str, injection: Option<Injection>) -> Report {
        replay(Fixture::parse(text.as_bytes()).unwrap(), injection)
    }

    /// Replaces one part of the shared fixture, then checks the first failure.
    fn assert_fails(from: &str, to: &str, expected: Reason) -> Report {
        assert!(FIXTURE.contains(from), "{from}");
        let report = run(&FIXTURE.replacen(from, to, 1), None);
        assert_eq!(report.verdict, Verdict::Fail, "{to}");
        assert_eq!(report.diagnostics[0].reason, expected, "{to}");
        report
    }

    #[test]
    fn reproduces_independent_outputs_and_generations() {
        let report = run(FIXTURE, None);
        assert_eq!(report.verdict, Verdict::Pass, "{}", report.to_json());
        assert_eq!(report.completeness, Completeness::ReplayComplete);
        // Two external writes; one published span per packet, plus one for the
        // dispatch that crosses a mapping boundary.
        assert_eq!(report.generations, [3, 6]);
        // Backing 0 changes only through external writes. Submission 0
        // publishes three spans to backing 1, and submission 1 two more.
        let after: Vec<_> = report.submissions.iter().map(|s| &s.generations).collect();
        assert_eq!(after, [&[(1, 4)], &[(1, 6)]]);
    }

    #[test]
    fn execution_failures_have_stable_reasons() {
        use Reason::*;
        let cases = [
            ("0307574e", "0307574f", MalformedPacket),
            ("0307574e", "0308574e", MalformedPacket),
            ("0307574e", "0907574e", UnsupportedPacket),
            ("0307574e", "0107574e", MalformedPacket),
            ("0307574e00000000", "0307574e01000000", UnknownReference),
            ("shader hex=01", "shader hex=09", UnsupportedShaderOp),
            ("02000000ff000000", "02000000", MalformedShader),
            ("access=rw", "access=r", AccessDenied),
            ("map va=0x10000", "map va=0x50000", MissingBacking),
            ("work=2", "work=3", SkippedWork),
            ("work=2", "work=1", SkippedWork),
            ("hex=d2000000", "hex=d3000000", OutputMismatch),
        ];
        for (from, to, expected) in cases {
            assert_fails(from, to, expected);
        }
    }

    #[test]
    fn oversized_and_empty_work_is_rejected() {
        let count = "0800020000000000 04000000".replace(' ', "");
        for (new_count, expected) in [
            ("ffffffff", Reason::LimitExceeded),
            ("00000000", Reason::MalformedPacket),
        ] {
            assert_fails(&count, &count.replace("04000000", new_count), expected);
        }
    }

    #[test]
    fn failure_stops_the_run_and_is_located() {
        let report = assert_fails("0206574e", "0906574e", Reason::UnsupportedPacket);
        assert_eq!(report.completeness, Completeness::Partial);
        assert_eq!(report.diagnostics[0].submission, Some(0));
        assert_eq!(report.diagnostics[0].command, Some(1));
        assert_eq!(report.submissions.len(), 1);
        assert_eq!(report.submissions[0].executed, 1);
        // The dispatch before the failure published two spans.
        assert_eq!(report.submissions[0].generations, [(1, 3)]);
        assert!(report.outputs.is_empty());
    }

    #[test]
    fn injected_faults_fail_through_the_real_checks() {
        for (injection, reason) in [
            (Injection::MissingBacking, Reason::MissingBacking),
            (Injection::SkippedWork, Reason::SkippedWork),
        ] {
            let report = run(FIXTURE, Some(injection));
            assert_eq!(report.verdict, Verdict::Fail);
            assert_eq!(report.diagnostics[0].reason, reason);
        }
    }

    #[test]
    fn unsupported_capabilities_are_untested_and_run_nothing() {
        let text = FIXTURE.replace(
            "requires synthetic\n",
            "requires synthetic\nrequires vulkan-compute\n",
        );
        let report = run(&text, None);
        assert_eq!(report.verdict, Verdict::Untested);
        assert_eq!(report.completeness, Completeness::Untested);
        assert!(report.submissions.is_empty());
    }

    #[test]
    fn incomplete_capture_fails_and_redacts_values() {
        let capture = FIXTURE
            .replace("1 synthetic", "1 local-capture")
            .replace("\nend", "\nlimitation missing-memory\nend");
        let report = run(&capture, None);
        assert_eq!(report.verdict, Verdict::Fail);
        assert_eq!(report.completeness, Completeness::Partial);
        assert!(!report.to_json().contains("d2000000"));

        let unmapped = run(&capture.replace("va=0x10000", "va=0x50000"), None);
        assert_eq!(unmapped.diagnostics[0].value, Some(0x10000));
        assert!(!unmapped.to_json().contains("65536"));
    }

    #[test]
    fn diagnostics_are_bounded() {
        let wrong = "expect backing=0 offset=0 hex=ff\n".repeat(20);
        let report = run(&FIXTURE.replace("\nend", &format!("\n{wrong}end")), None);
        assert_eq!(report.diagnostics.len(), 16);
        assert_eq!(report.suppressed, 4);
    }

    #[test]
    fn undetected_injection_cannot_pass() {
        // Two identical fills but only one declared, so skipping one goes unseen.
        let fill = "0105574e0010000000000000010000000700000";
        let text = format!(
            "neonwake-fixture 1 synthetic\nrequires synthetic\nbacking size=4 fill=0\n\
             map va=0x1000 size=4 backing=0 offset=0 access=rw\n\
             payload kind=synthetic-commands hex={fill}0{fill}0\n\
             submit queue=0 payload=0 work=1\n\
             expect backing=0 offset=0 hex=07000000\nend\n"
        );
        assert_eq!(run(&text, None).diagnostics[0].reason, Reason::SkippedWork);

        let report = run(&text, Some(Injection::SkippedWork));

        assert_eq!(report.verdict, Verdict::Fail);
        assert_eq!(report.diagnostics[0].reason, Reason::InjectionUndetected);
    }
}
