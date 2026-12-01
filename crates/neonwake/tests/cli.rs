use std::process::Command;

#[test]
fn unsupported_inputs_fail_without_disclosing_arguments() {
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .args(["--game", "private-path-sentinel"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-path-sentinel"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-path-sentinel"));
}

#[test]
fn status_does_not_claim_guest_execution() {
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .arg("--status")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Guest execution: not implemented"));
    assert!(text.contains("Graphics: not implemented"));
}
