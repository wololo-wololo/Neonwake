//! Runs the real binary, so every replay happens in a fresh process.

use std::process::{Command, Output};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/synthetic/compute-alias.nwfix"
);

fn neonwake(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .args(args)
        .output()
        .expect("the neonwake binary should start")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn fresh_processes_reproduce_the_same_passing_report() {
    let (first, second) = (
        neonwake(&["replay", FIXTURE]),
        neonwake(&["replay", FIXTURE]),
    );
    assert_eq!(first.status.code(), Some(0), "{}", stdout(&first));
    assert!(stdout(&first).contains(r#""verdict": "pass""#));
    for generation in [4, 6] {
        let entry = format!(r#""generations":[{{"backing":1,"generation":{generation}}}]"#);
        assert!(stdout(&first).contains(&entry), "{generation}");
    }
    assert_eq!(first.stdout, second.stdout);
}

#[test]
fn injected_faults_fail_the_process() {
    for fault in ["missing-backing", "skipped-work"] {
        let output = neonwake(&["replay", FIXTURE, "--inject", fault]);
        assert_eq!(output.status.code(), Some(1), "{fault}");
        assert!(stdout(&output).contains(&format!(r#""reason":"{fault}""#)));
    }
}

#[test]
fn malformed_input_fails() {
    let output = neonwake(&["replay", concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("malformed-fixture"));
}

#[test]
fn vulkan_info_reports_devices_or_untested() {
    // CI machines may have no GPU or Vulkan loader, which must not be a crash.
    let output = neonwake(&["vulkan-info"]);
    match output.status.code() {
        Some(0) => {
            let text = stdout(&output);
            assert!(text.contains(r#""base_profile_supported":true"#));
            // Every 1.3 device reports its wave-lowering row.
            assert!(text.contains(r#""waves":[{"stage":"Compute","wave":32,"#));
            assert!(
                text.contains(r#"{"stage":"Geometry","wave":64,"rejected":"Stage(Geometry)"}"#)
            );
        }
        Some(3) => assert!(!stdout(&output).contains(r#""base_profile_supported":true"#)),
        code => panic!("unexpected exit code {code:?}"),
    }
}

#[test]
fn status_does_not_claim_guest_execution_or_compatibility() {
    let output = neonwake(&["--status"]);
    assert!(output.status.success());
    let status = stdout(&output);
    assert!(status.contains("Guest execution: Windows x64 authored fixtures only"));
    assert!(status.contains("Target-title compatibility: unverified"));
}

#[test]
fn private_arguments_are_never_echoed() {
    for (args, code) in [
        (&["replay", "private-name.nwfix"][..], 3),
        (&["replay", FIXTURE, "--inject", "private-name"], 2),
        (&["private-name"], 2),
        (&["--game", "private-name"], 2),
    ] {
        let output = neonwake(args);
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout(&output).contains("private-name"));
        assert!(!stderr.contains("private-name"));
    }
}

const MATRIX_EXAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/synthetic/matrix-example.nwres"
);

#[test]
fn incomplete_matrix_is_untested_and_bad_input_fails() {
    let output = neonwake(&["matrix", MATRIX_EXAMPLE]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    let report = stdout(&output);
    assert!(report.contains(r#""verdict": "untested""#));
    // Five intervals totalling 100 ms are 50 FPS, and p95 and p99 are both
    // the 33.333 ms interval. There is no warm segment, three latency samples
    // are too few, and five declared gates are missing.
    for (gate, status) in [
        ("frame-delivery", "pass"),
        ("cold-warm", "untested"),
        ("responsiveness", "untested"),
        ("save-resume", "pass"),
        ("memory", "untested"),
    ] {
        assert!(
            report.contains(&format!(r#""{gate}":"{status}""#)),
            "{gate}"
        );
    }
    assert!(!report.contains("invented"));

    let output = neonwake(&["matrix", FIXTURE]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("malformed-results"));

    let output = neonwake(&["matrix", "private-name.nwres"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(!stdout(&output).contains("private-name"));
}
