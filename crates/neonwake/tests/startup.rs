#![cfg(all(windows, target_arch = "x86_64"))]
use nw_loader::container::{
    sparse::Role,
    test_fixtures::{Spec, bytes},
};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Input(PathBuf);
impl Input {
    fn new(contents: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "nw-private-startup-sentinel-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, contents).unwrap();
        Self(path)
    }
}
impl Drop for Input {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn run(inputs: &[&Input]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .arg("startup-check")
        .args(inputs.iter().map(|input| &input.0))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private-startup-sentinel"));
    assert!(!text.contains("PRIVATE_PROVIDER_SENTINEL"));
    assert!(text.contains(r#""execution":"not-attempted","guest_instructions":0"#));
    assert!(text.contains(r#""worker_exit":0,"capture":"complete""#));
    text
}
fn empty() -> Spec {
    Spec {
        names: vec![],
        symbols: vec![],
        relocs: vec![],
        attrs: vec![],
        tls: false,
    }
}

#[test]
fn bounded_link_refusal_preserves_inputs_and_redacts_provider_names() {
    let mut spec = Spec::importer();
    spec.names[0].3 = b"PRIVATE_PROVIDER_SENTINEL".to_vec();
    let original = bytes(&spec, Role::Main);
    let input = Input::new(&original);
    let text = run(&[&input]);
    assert!(
        text.contains(r#""phase":"link","reason":"missing-dependency""#),
        "{text}"
    );
    assert!(text.contains(r#""missing_dependency_records":1"#), "{text}");
    assert!(text.contains(r#""cleanup_failed":false"#));
    assert_eq!(fs::read(&input.0).unwrap(), original);
}

#[test]
fn diagnostic_link_success_still_refuses_execution_at_increasing_module_counts() {
    for count in [1, 4, 16] {
        let inputs: Vec<_> = (0..count)
            .map(|i| {
                Input::new(&bytes(
                    &empty(),
                    if i == 0 { Role::Main } else { Role::Shared },
                ))
            })
            .collect();
        let originals: Vec<_> = inputs.iter().map(|i| fs::read(&i.0).unwrap()).collect();
        let total: usize = originals.iter().map(Vec::len).sum();
        let text = run(&inputs.iter().collect::<Vec<_>>());
        assert!(
            text.contains(r#""reason":"execution-policy-unverified""#),
            "{text}"
        );
        assert!(text.contains(&format!(r#""modules":{count},"input_bytes":{total}"#)));
        assert!(text.contains(r#""missing_dependency_records":0,"raw_attribute_records":0,"unresolved_weak_records":0,"cleanup_failed":false"#));
        for (input, original) in inputs.iter().zip(originals) {
            assert_eq!(fs::read(&input.0).unwrap(), original);
        }
    }
}

#[test]
fn input_failures_are_reported_from_the_worker_without_parsing_or_path_disclosure() {
    let input = Input::new(b"private malformed payload");
    assert!(run(&[&input]).contains(r#""reason":"container-refused""#));
    let file = fs::OpenOptions::new().write(true).open(&input.0).unwrap();
    file.set_len((512 << 20) + 1).unwrap();
    drop(file);
    assert!(run(&[&input]).contains(r#""phase":"input","reason":"input-limit""#));
    assert_eq!(fs::metadata(&input.0).unwrap().len(), (512 << 20) + 1);
    let file = fs::OpenOptions::new().write(true).open(&input.0).unwrap();
    file.set_len(300 << 20).unwrap();
    drop(file);
    // Each handle fits the per-process cap alone; their combined input does not.
    assert!(run(&[&input, &input]).contains(r#""phase":"input","reason":"input-limit""#));
    assert_eq!(fs::metadata(&input.0).unwrap().len(), 300 << 20);
    fs::remove_file(&input.0).unwrap();
    assert!(run(&[&input]).contains(r#""reason":"input-unavailable""#));
}

#[test]
fn parent_validates_module_count_and_resolves_relative_paths_before_worker_cwd_change() {
    let input = Input::new(&bytes(&empty(), Role::Main));
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .current_dir(input.0.parent().unwrap())
        .arg("startup-check")
        .arg(input.0.file_name().unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("execution-policy-unverified")
    );
    for count in [0, 17] {
        let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
            .arg("startup-check")
            .args(std::iter::repeat_n(&input.0, count))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(
            !String::from_utf8(output.stderr)
                .unwrap()
                .contains("private-startup-sentinel")
        );
    }
}
