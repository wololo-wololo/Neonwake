use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new(bytes: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "neonwake-private-path-sentinel-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, bytes).unwrap();
        Self(path)
    }
    fn run(&self, mode: &str) -> std::process::Output {
        let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
            .arg(mode)
            .arg(&self.0)
            .output()
            .unwrap();
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("private-path-sentinel"));
        }
        output
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn shader_inspection_is_explicitly_decode_only() {
    let fixture = Fixture::new(&[0x01, 0x03, 0x80, 0xbe, 0, 0, 0x81, 0xbf]);
    let output = fixture.run("--inspect-shader");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("2 named instructions, 2 dwords"));
    assert!(text.contains("this command does not compile or execute"));
}

#[test]
fn pm4_inspection_does_not_claim_opcode_support() {
    let fixture = Fixture::new(&[0, 0, 0, 0x80, 0, 0xfe, 0, 0xc0, 0, 0, 0, 0]);
    let output = fixture.run("--inspect-pm4");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("2 packets, 3 dwords"));
    assert!(text.contains("semantics and execution are not validated"));
}

#[test]
fn malformed_and_oversized_inputs_fail_without_success_or_path_disclosure() {
    for (mode, bytes) in [
        ("--inspect-shader", vec![]),
        ("--inspect-shader", vec![0; 3]),
        ("--inspect-shader", vec![0, 0, 0xff, 0xd5, 0, 0, 0, 0]),
        ("--inspect-shader", vec![0; 1024 * 1024 + 1]),
        ("--inspect-pm4", vec![0, 0x15, 2, 0xc0]),
        ("--inspect-pm4", vec![0; 4]),
    ] {
        let output = Fixture::new(&bytes).run(mode);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
    let fixture = Fixture::new(&[]);
    fs::remove_file(&fixture.0).unwrap();
    assert_eq!(fixture.run("--inspect-shader").status.code(), Some(2));
}

#[test]
fn compilation_uses_an_explicit_profile_and_rejects_bad_code() {
    let output = Fixture::new(&[0, 0, 0x81, 0xbf]).run("--compile-shader");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Verified SSA:"));
    assert!(text.contains("compute, wave32, no user SGPRs"));
    assert!(text.contains("No SPIR-V emission or GPU execution"));
    for bytes in [
        vec![],
        vec![0; 3],
        vec![0; 65540],
        vec![0, 0, 0xff, 0xd5, 0, 0, 0, 0],
    ] {
        let output = Fixture::new(&bytes).run("--compile-shader");
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}
