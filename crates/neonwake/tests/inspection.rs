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

fn module_fixture() -> Vec<u8> {
    let mut b = vec![0; 880];
    b[..8].copy_from_slice(&[0x4f, 0x15, 0x3d, 0x1d, 0, 1, 1, 0x12]);
    for (at, value) in [
        (12, 336u16),
        (14, 496),
        (24, 2),
        (26, 0x22),
        (96 + 16, 2),
        (96 + 18, 62),
        (96 + 52, 64),
        (96 + 54, 56),
        (96 + 56, 1),
    ] {
        b[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (at, value) in [(8, 0x101u32), (96 + 20, 1), (160, 1), (164, 5)] {
        b[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (at, value) in [
        (16, 880u64),
        (32, 0x110004),
        (40, 832),
        (48, 32),
        (56, 32),
        (64, 0x2804),
        (72, 864),
        (80, 4),
        (88, 4),
        (96 + 24, 0x10000),
        (96 + 32, 64),
        (160 + 8, 4096),
        (160 + 16, 0x10000),
        (160 + 32, 4),
        (160 + 40, 8),
        (160 + 48, 4096),
    ] {
        b[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    b[96..103].copy_from_slice(b"\x7fELF\x02\x01\x01");
    b[864..868].copy_from_slice(b"SECR");
    b
}

/// A separate minimal authored oracle: one LOAD and a dynamic string dependency.
fn dynamic_fixture() -> Vec<u8> {
    let original = module_fixture();
    let mut b = vec![0; 1040];
    b[..216].copy_from_slice(&original[..216]);
    for (at, value) in [(12, 384u16), (152, 2)] {
        b[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    b[216..220].copy_from_slice(&2u32.to_le_bytes());
    let strings = b"\0PRIVATE_DYNAMIC_SENTINEL\0";
    for (at, value) in [
        (16, 1040u64),
        (40, 880),
        (72, 912),
        (80, 128),
        (88, 128),
        (192, 128),
        (200, 128),
        (224, 4112),
        (232, 0x10010),
        (248, 64),
        (256, 64),
        (928, 5),
        (936, 0x10060),
        (944, 10),
        (952, strings.len() as u64),
        (960, 1),
        (968, 1),
    ] {
        b[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    b[1008..1008 + strings.len()].copy_from_slice(strings);
    b
}

#[test]
fn dynamic_inspection_reports_only_checked_subset_and_keeps_mapping_failures() {
    let original = dynamic_fixture();
    for unresolved in [false, true] {
        let mut bytes = original.clone();
        if unresolved {
            bytes[136..144].copy_from_slice(&u64::MAX.to_le_bytes());
        }
        let file = Fixture::new(&bytes);
        let output = file.run("inspect-dynamic");
        assert_eq!(output.status.code(), Some(if unresolved { 3 } else { 0 }));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(r#""dynamic_metadata":{"state":"checked-subset""#));
        assert!(text.contains(r#""names":1"#));
        assert!(text.contains(r#""binding":"not-attempted""#));
        assert!(text.contains(r#""execution":"not-attempted""#));
        assert!(text.contains(r#""program_semantics":"not-complete""#));
        assert!(!text.contains("PRIVATE_DYNAMIC_SENTINEL"));
        assert!(!text.contains("65536"));
        assert_eq!(fs::read(&file.0).unwrap(), bytes);
        if unresolved {
            assert!(text.contains(r#""reason":"unsupported-section-table""#));
        }
    }
    for (offset, value, code, reason) in [
        (968, 999u64, 1, "invalid-dynamic-strings"),
        (928, 0x61000035, 3, "unsupported-dynamic-tag"),
        (936, 4096, 1, "unavailable-dynamic-address"),
    ] {
        let mut b = original.clone();
        b[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        let output = Fixture::new(&b).run("inspect-dynamic");
        assert_eq!(output.status.code(), Some(code));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(reason));
        assert!(!text.contains("PRIVATE_DYNAMIC_SENTINEL"));
        assert!(text.contains(r#""payload_mapping":"mapped""#));
    }
    let result = Fixture::new(&module_fixture()).run("inspect-dynamic");
    assert_eq!(result.status.code(), Some(3));
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("dynamic-not-present")
    );
    let result = Fixture::new(b"SECR").run("inspect-dynamic");
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains(r#""dynamic_metadata":{"state":"not-attempted"}"#)
    );
}

#[test]
fn module_inspection_separates_mapping_execution_and_unavailable_payloads() {
    let bytes = module_fixture();
    let file = Fixture::new(&bytes);
    let result = file.run("inspect-module");
    assert!(result.status.success());
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("\"payload_mapping\":\"mapped\""));
    assert!(text.contains("\"execution\":\"not-attempted\""));
    assert!(text.contains("\"loader_abi\":\"not-checked\""));
    assert!(text.contains("\"logical_file_bytes\":4100"));
    assert!(text.contains("\"authentication\":\"not-verified\""));
    assert!(!text.contains("SECR"));
    assert_eq!(fs::read(&file.0).unwrap(), bytes);
    let mut other_machine = bytes.clone();
    other_machine[96 + 18] = 183;
    let result = Fixture::new(&other_machine).run("inspect-module");
    assert_eq!(result.status.code(), Some(3));
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("\"structure\":\"unsupported\""));
    assert!(text.contains("\"payload_mapping\":\"not-attempted\""));
    assert!(text.contains("\"reason\":\"unsupported-encoding\""));
    let mut encrypted = bytes.clone();
    encrypted[64] |= 2;
    let result = Fixture::new(&encrypted).run("inspect-module");
    assert_eq!(result.status.code(), Some(3));
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("\"payload_mapping\":\"unavailable\""));
    assert!(text.contains("\"reason\":\"encrypted-payload-unavailable\""));
    assert!(text.contains("\"logical_file_bytes\":null"));
    let mut invalid = bytes;
    invalid[88] = 5;
    let result = Fixture::new(&invalid).run("inspect-module");
    assert_eq!(result.status.code(), Some(1));
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("\"payload_mapping\":\"rejected\""));
    assert!(text.contains("\"reason\":\"payload-length-mismatch\""));
    assert!(text.contains("\"logical_file_bytes\":null"));
    let short = Fixture::new(b"SECR").run("inspect-module");
    assert_eq!(short.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(short.stdout).unwrap().trim(),
        r#"{"structure":"rejected","payload_mapping":"not-attempted","reason":"truncated-container","logical_file_bytes":null,"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"}"#
    );
    fs::remove_file(&file.0).unwrap();
    let missing = file.run("inspect-module");
    assert_eq!(missing.status.code(), Some(3));
    assert_eq!(
        String::from_utf8(missing.stdout).unwrap().trim(),
        r#"{"structure":"untested","payload_mapping":"not-attempted","reason":"input-unavailable","logical_file_bytes":null,"authentication":"not-verified","loader_abi":"not-checked","execution":"not-attempted"}"#
    );
}

#[test]
fn partial_program_inspection_keeps_full_mapping_failure_and_redaction() {
    let mut retained_sections = module_fixture();
    retained_sections[136..144].copy_from_slice(&u64::MAX.to_le_bytes());
    let output = Fixture::new(&retained_sections).run("inspect-module");
    assert_eq!(output.status.code(), Some(3));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(r#""payload_mapping":"unavailable""#));
    assert!(text.contains(r#""reason":"unsupported-section-table""#));
    assert!(text.contains(r#""logical_file_bytes":null"#));
    assert!(text.contains(r#""program_payloads":{"state":"checked""#));
    assert!(text.contains(r#""initialized_load_bytes":"available""#));
    assert!(text.contains(r#""sections":"unresolved""#));
    assert!(!text.contains("SECR"));
    // Add a non-owning NOTE in an unproven logical hole, with an independently
    // authored larger header envelope; neither zero memory size nor readable
    // neighboring loads may turn its absent file bytes into success.
    let original = module_fixture();
    let mut b = vec![0; 928];
    b[..216].copy_from_slice(&original[..216]);
    b[912..916].copy_from_slice(b"SECR");
    for (at, value) in [(12, 384u16), (152, 2)] {
        b[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    b[216..220].copy_from_slice(&4u32.to_le_bytes());
    for (at, value) in [(16, 928u64), (40, 880), (72, 912), (224, 8000), (248, 8)] {
        b[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    let output = Fixture::new(&b).run("inspect-module");
    assert_eq!(output.status.code(), Some(3));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(r#""structure":"valid""#));
    assert!(text.contains(r#""payload_mapping":"unavailable""#));
    assert!(text.contains(r#""reason":"missing-file-source""#));
    assert!(text.contains(r#""unavailable_ranges":1"#));
    assert!(text.contains(r#""covered_ranges":1"#));
    assert!(text.contains(r#""logical_file_bytes":null"#));
    assert!(text.contains(r#""execution":"not-attempted""#));
    assert!(!text.contains("SECR"));
    b[64] |= 2;
    let output = Fixture::new(&b).run("inspect-module");
    assert_eq!(output.status.code(), Some(3));
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains(r#""program_payloads":{"state":"not-attempted"}"#)
    );
}

#[test]
fn shader_inspection_is_explicitly_decode_only() {
    let fixture = Fixture::new(&[0x01, 0x03, 0x80, 0xbe, 0, 0, 0x81, 0xbf]);
    let output = fixture.run("inspect-shader");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("2 named instructions, 2 dwords"));
    assert!(text.contains("this command does not compile or execute"));
}

#[test]
fn pm4_inspection_does_not_claim_opcode_support() {
    let fixture = Fixture::new(&[0, 0, 0, 0x80, 0, 0xfe, 0, 0xc0, 0, 0, 0, 0]);
    let output = fixture.run("inspect-pm4");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("2 packets, 3 dwords"));
    assert!(text.contains("semantics and execution are not validated"));
}

#[test]
fn malformed_and_oversized_inputs_fail_without_success_or_path_disclosure() {
    for (mode, bytes) in [
        ("inspect-shader", vec![]),
        ("inspect-shader", vec![0; 3]),
        ("inspect-shader", vec![0, 0, 0xff, 0xd5, 0, 0, 0, 0]),
        ("inspect-shader", vec![0; 1024 * 1024 + 1]),
        ("inspect-pm4", vec![0, 0x15, 2, 0xc0]),
        ("inspect-pm4", vec![0; 4]),
    ] {
        let output = Fixture::new(&bytes).run(mode);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
    let fixture = Fixture::new(&[]);
    fs::remove_file(&fixture.0).unwrap();
    assert_eq!(fixture.run("inspect-shader").status.code(), Some(2));
}

#[test]
fn compilation_uses_an_explicit_profile_and_rejects_bad_code() {
    let output = Fixture::new(&[0, 0, 0x81, 0xbf]).run("compile-shader");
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
        let output = Fixture::new(&bytes).run("compile-shader");
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}
