#![cfg(all(windows, target_arch = "x86_64"))]
use nw_loader::container::{
    sparse::Role,
    test_fixtures::{Envelope, Extras, MOD_IN, Spec, bytes, bytes_with, bytes_with_addends},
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
    run_with(None, inputs)
}
fn run_with(manifest: Option<&Input>, inputs: &[&Input]) -> String {
    run_named(manifest, None, inputs)
}
fn run_named(manifest: Option<&Input>, name: Option<&str>, inputs: &[&Input]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_neonwake"));
    command.arg("startup-check");
    if let Some(manifest) = manifest {
        command.arg("--providers").arg(&manifest.0);
    }
    if let Some(name) = name {
        command.arg("--program-name").arg(name);
    }
    let output = command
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
    let providers = if manifest.is_some() {
        r#""providers":"manifest""#
    } else {
        r#""providers":"none""#
    };
    assert!(text.contains(providers), "{text}");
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
    assert!(
        text.contains(r#""uncovered_dependency_records":1,"unresolved_symbol_requirements":1,"catalog_bound_symbol_requirements":0"#),
        "{text}"
    );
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
        assert!(text.contains(r#""missing_dependency_records":0,"raw_attribute_records":0,"unresolved_weak_records":0,"uncovered_dependency_records":0,"unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":0,"support_bound_symbol_requirements":0,"attribute_gate":"admitted","admitted_attribute_records":0,"weak_gate":"classified","weak_bound_records":0,"weak_absent_records":0,"weak_blocked_records":0,"cleanup_failed":false"#));
        // The admission preview: one executable LOAD of authored code bytes
        // per module and no parameter envelope.
        let code = 16 * count;
        assert!(
            text.contains(&format!(r#""cleanup_failed":false,"admission_preview":"within-profile","executable_loads":{count},"executable_bytes":{code},"process_parameter_bytes":0,"relocated_parameter_fields":0,"worker_exit":0"#)),
            "{text}"
        );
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

const FILES: &str = "\
service FileOpen module 0x102 library 0x7 ABCDEFGHIJK
service FileClose module 0x102 library 0x7 BCDEFGHIJKL
service FileRead module 0x102 library 0x7 CDEFGHIJKLM
service FilePread module 0x102 library 0x7 DEFGHIJKLMN
service FileSeek module 0x102 library 0x7 EFGHIJKLMNO
service FileStat module 0x102 library 0x7 FGHIJKLMNOP
service PathStat module 0x102 library 0x7 GHIJKLMNOPQ
";
/// Main imports one file service through module/0x102 and also declares
/// DT_NEEDED "libmodule.so"; both start as missing dependency records.
fn importer() -> Spec {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.names.push((1, 0, 0, b"libmodule.so".to_vec()));
    spec
}

#[test]
fn provider_manifest_covers_both_namespaces_and_binds_the_service() {
    let original = bytes(&importer(), Role::Main);
    let input = Input::new(&original);
    let text = run(&[&input]);
    assert!(text.contains(r#""reason":"missing-dependency""#), "{text}");
    assert!(
        text.contains(r#""missing_dependency_records":2,"raw_attribute_records":0,"unresolved_weak_records":0,"uncovered_dependency_records":2,"unresolved_symbol_requirements":1,"catalog_bound_symbol_requirements":0"#),
        "{text}"
    );
    // Module coverage alone leaves the DT_NEEDED uncovered.
    let manifest = Input::new(format!("{FILES}module module 0x102\n").as_bytes());
    let text = run_with(Some(&manifest), &[&input]);
    assert!(text.contains(r#""reason":"missing-dependency""#), "{text}");
    assert!(
        text.contains(r#""uncovered_dependency_records":1,"unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":1"#),
        "{text}"
    );
    // Explicit ELF coverage admits it; linking succeeds and execution is refused.
    let manifest = Input::new(
        format!("# authored\n{FILES}module module 0x102\nelf libmodule.so module 0x102\n")
            .as_bytes(),
    );
    let before = fs::read(&manifest.0).unwrap();
    let text = run_with(Some(&manifest), &[&input]);
    assert!(
        text.contains(r#""phase":"execution-admission","reason":"execution-policy-unverified""#),
        "{text}"
    );
    assert!(
        text.contains(r#""missing_dependency_records":2,"raw_attribute_records":0,"unresolved_weak_records":0,"uncovered_dependency_records":0,"unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":1,"support_bound_symbol_requirements":0,"attribute_gate":"admitted","admitted_attribute_records":0,"weak_gate":"classified","weak_bound_records":0,"weak_absent_records":0,"weak_blocked_records":0,"cleanup_failed":false"#),
        "{text}"
    );
    assert_eq!(fs::read(&manifest.0).unwrap(), before);
    assert_eq!(fs::read(&input.0).unwrap(), original);
    // A weak reference without a guest candidate is blocked without the
    // manifest and counted as bound once the catalog implements it.
    let mut weak = importer();
    weak.symbols[0].binding = 2;
    let weak = Input::new(&bytes(&weak, Role::Main));
    let text = run(&[&weak]);
    assert!(
        text.contains(r#""weak_gate":"classified","weak_bound_records":0,"weak_absent_records":0,"weak_blocked_records":1,"#),
        "{text}"
    );
    let text = run_with(Some(&manifest), &[&weak]);
    assert!(
        text.contains(r#""phase":"execution-admission","reason":"execution-policy-unverified""#),
        "{text}"
    );
    assert!(
        text.contains(r#""unresolved_weak_records":1,"uncovered_dependency_records":0,"unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":1,"support_bound_symbol_requirements":0,"attribute_gate":"admitted","admitted_attribute_records":0,"weak_gate":"classified","weak_bound_records":1,"weak_absent_records":0,"weak_blocked_records":0,"#),
        "{text}"
    );
}

#[test]
fn support_family_bindings_are_counted_separately() {
    let original = bytes(&importer(), Role::Main);
    let input = Input::new(&original);
    // The same imported identity bound to a support service (#139) instead.
    let manifest = Input::new(
        b"service StrLength module 0x102 library 0x7 ABCDEFGHIJK
          module module 0x102
elf libmodule.so module 0x102
",
    );
    let text = run_with(Some(&manifest), &[&input]);
    assert!(
        text.contains(r#""unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":1,"support_bound_symbol_requirements":1,"#),
        "{text}"
    );
    // A core-family binding of it is not a support binding.
    let manifest = Input::new(
        format!(
            "{FILES}module module 0x102
elf libmodule.so module 0x102
"
        )
        .as_bytes(),
    );
    let text = run_with(Some(&manifest), &[&input]);
    assert!(
        text.contains(
            r#""catalog_bound_symbol_requirements":1,"support_bound_symbol_requirements":0,"#
        ),
        "{text}"
    );
    assert_eq!(fs::read(&input.0).unwrap(), original);
}

#[test]
fn guest_and_catalog_claims_of_one_dependency_refuse_as_a_conflict() {
    let mut provider = Spec::provider();
    provider.symbols.clear();
    let mut import = Spec::importer();
    import.attrs.clear();
    import.symbols.clear();
    import.relocs.clear();
    let main = Input::new(&bytes(&import, Role::Main));
    let companion = Input::new(&bytes(&provider, Role::Shared));
    assert!(run(&[&main, &companion]).contains("execution-policy-unverified"));
    let manifest = Input::new(format!("{FILES}module module 0x102\n").as_bytes());
    let text = run_with(Some(&manifest), &[&main, &companion]);
    assert!(
        text.contains(r#""phase":"link","reason":"services-refused""#),
        "{text}"
    );
}

#[test]
fn manifest_refusals_are_typed_redacted_and_precede_module_input() {
    let input = Input::new(&bytes(&importer(), Role::Main));
    let long = "PRIVATE_PROVIDER_SENTINEL".repeat(11);
    for (text, reason) in [
        // Unknown directive naming a private-looking identity.
        (
            "PRIVATE_PROVIDER_SENTINEL module 0x1\n".to_string(),
            "manifest-refused",
        ),
        // Overlong name.
        (format!("module {long} 0x1\n"), "manifest-refused"),
        // Well-formed, but coverage without an implemented provider.
        (
            "module PRIVATE_PROVIDER_SENTINEL 0x1\n".to_string(),
            "catalog-refused",
        ),
        // A partial service family.
        (
            FILES.lines().skip(1).map(|l| format!("{l}\n")).collect(),
            "catalog-refused",
        ),
    ] {
        let manifest = Input::new(text.as_bytes());
        let output = run_with(Some(&manifest), &[&input]);
        assert!(
            output.contains(&format!(r#""phase":"providers","reason":"{reason}""#)),
            "{output}"
        );
        // Module inputs are not admitted after a manifest refusal.
        assert!(output.contains(r#""input_bytes":0"#), "{output}");
        // No line number, field or manifest byte is echoed.
        assert!(!output.contains(r#""line""#), "{output}");
        assert!(!output.contains("PRIVATE_PROVIDER_SENTINEL"), "{output}");
    }
    let manifest = Input::new(b"");
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&manifest.0)
        .unwrap();
    file.set_len((1 << 20) + 1).unwrap();
    drop(file);
    assert!(
        run_with(Some(&manifest), &[&input])
            .contains(r#""phase":"providers","reason":"manifest-limit""#)
    );
    fs::remove_file(&manifest.0).unwrap();
    assert!(
        run_with(Some(&manifest), &[&input])
            .contains(r#""phase":"providers","reason":"manifest-unavailable""#)
    );
    // An empty manifest is a valid empty catalog: the dependencies stay missing.
    let empty = Input::new(b"");
    assert!(run_with(Some(&empty), &[&input]).contains(r#""reason":"missing-dependency""#));
}

#[test]
fn providers_flag_requires_a_manifest_and_at_least_one_input() {
    let input = Input::new(&bytes(&empty(), Role::Main));
    for args in [
        vec!["--providers".into()],
        vec!["--providers".into(), input.0.clone().into_os_string()],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
            .arg("startup-check")
            .args(&args)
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
    // A relative manifest path resolves against the parent's directory.
    let manifest = Input::new(b"# nothing\n");
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .current_dir(manifest.0.parent().unwrap())
        .arg("startup-check")
        .arg("--providers")
        .arg(manifest.0.file_name().unwrap())
        .arg(&input.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(r#""providers":"manifest""#), "{text}");
    assert!(text.contains("execution-policy-unverified"), "{text}");
}

#[test]
fn attribute_and_weak_gates_are_reported_independently_of_dependencies() {
    // #129: the main module alone misses its provider, yet the admitted
    // attribute and unproven weak rows are still classified and reported.
    let mut main = Spec::importer();
    main.attrs = vec![(0x6100_0019, 1 << 48 | 0x9)];
    main.symbols[0].binding = 2;
    main.relocs = vec![(6, 1), (7, 1)];
    let input = Input::new(&bytes(&main, Role::Main));
    let text = run(&[&input]);
    assert!(text.contains(r#""reason":"missing-dependency""#), "{text}");
    assert!(
        text.contains(r#""raw_attribute_records":1,"unresolved_weak_records":1,"#),
        "{text}"
    );
    assert!(
        text.contains(r#""attribute_gate":"admitted","admitted_attribute_records":1,"weak_gate":"classified","weak_bound_records":0,"weak_absent_records":0,"weak_blocked_records":1,"#),
        "{text}"
    );
    // With the provider supplied, its exact scope proves the weak function
    // absent; both admitted attribute records are retained and linking succeeds.
    let mut provider = Spec::provider();
    provider.attrs = vec![(0x6100_0017, 1 << 48 | 0x1)];
    provider.symbols[0].name = b"ZBCDEFGHIJK#B#C".to_vec();
    let companion = Input::new(&bytes(&provider, Role::Shared));
    let text = run(&[&input, &companion]);
    assert!(
        text.contains(r#""phase":"execution-admission","reason":"execution-policy-unverified""#),
        "{text}"
    );
    assert!(
        text.contains(r#""unresolved_weak_records":1,"uncovered_dependency_records":0,"unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":0,"support_bound_symbol_requirements":0,"attribute_gate":"admitted","admitted_attribute_records":2,"weak_gate":"classified","weak_bound_records":0,"weak_absent_records":1,"weak_blocked_records":0,"#),
        "{text}"
    );
    // An unknown flag bit refuses at the attribute gate, reported by code even
    // while the dependency gate refuses first.
    main.attrs = vec![(0x6100_0019, 1 << 48 | 0xb)];
    let refused = Input::new(&bytes(&main, Role::Main));
    let text = run(&[&refused]);
    assert!(text.contains(r#""reason":"missing-dependency""#), "{text}");
    assert!(
        text.contains(
            r#""attribute_gate":"attribute-flags-unsupported","admitted_attribute_records":0,"#
        ),
        "{text}"
    );
    let text = run(&[&refused, &companion]);
    assert!(
        text.contains(r#""phase":"link","reason":"attributes-refused""#),
        "{text}"
    );
    // A proven-absent weak function used with a nonzero addend is refused at
    // the weak gate, reported while an unrelated declared module is missing and
    // before any link. Supplied, the link refuses the same use.
    main.attrs.clear();
    main.relocs = vec![(6, 1), (7, 1)];
    let absent = bytes_with_addends(&main, Role::Main, &[0, 8], 0);
    main.names.push((MOD_IN, 3, 0x102, b"unsupplied".to_vec()));
    let absent_missing = bytes_with_addends(&main, Role::Main, &[0, 8], 0);
    let refused = Input::new(&absent_missing);
    let text = run(&[&refused, &companion]);
    assert!(
        text.contains(r#""phase":"link","reason":"missing-dependency""#),
        "{text}"
    );
    assert!(
        text.contains(r#""weak_gate":"absent-weak-use","weak_bound_records":0,"weak_absent_records":1,"weak_blocked_records":0,"#),
        "{text}"
    );
    let refused = Input::new(&absent);
    let text = run(&[&refused, &companion]);
    assert!(
        text.contains(r#""phase":"link","reason":"patches-refused""#),
        "{text}"
    );
    assert!(text.contains(r#""weak_gate":"absent-weak-use","#), "{text}");
}

#[test]
fn catalog_objects_need_an_explicit_program_name_and_are_counted() {
    // Main imports one file service and one OBJECT of the same module.
    let mut spec = importer();
    spec.names.pop();
    spec.symbols.push(nw_loader::container::test_fixtures::Sym {
        name: b"HIJKLMNOPQR#B#C".to_vec(),
        kind: 1,
        ..nw_loader::container::test_fixtures::Sym::import()
    });
    spec.relocs.push((6, 2));
    let input = Input::new(&bytes(&spec, Role::Main));
    let text = run(&[&input]);
    assert!(
        text.contains(
            r#""unresolved_symbol_requirements":2,"catalog_bound_symbol_requirements":0"#
        ),
        "{text}"
    );
    assert!(
        text.contains(
            r#""catalog_bound_object_requirements":0,"guard_entropy":"none","program_name":"none"}"#
        ),
        "{text}"
    );
    let manifest = Input::new(
        format!(
            "{FILES}module module 0x102
             object StackGuard module 0x102 library 0x7 HIJKLMNOPQR
             object ProcessName module 0x102 library 0x7 IJKLMNOPQRS
"
        )
        .as_bytes(),
    );
    // The process-name object is refused without an explicit argv[0].
    let text = run_with(Some(&manifest), &[&input]);
    assert!(
        text.contains(r#""phase":"providers","reason":"catalog-refused""#),
        "{text}"
    );
    let text = run_named(
        Some(&manifest),
        Some("/private-startup-sentinel/run"),
        &[&input],
    );
    assert!(
        text.contains(r#""phase":"execution-admission","reason":"execution-policy-unverified""#),
        "{text}"
    );
    assert!(
        text.contains(r#""uncovered_dependency_records":0,"unresolved_symbol_requirements":0,"catalog_bound_symbol_requirements":1"#),
        "{text}"
    );
    assert!(
        text.contains(r#""catalog_bound_object_requirements":1,"guard_entropy":"host","program_name":"explicit"}"#),
        "{text}"
    );
    // A manifest that is never read draws no guard bytes, and says so.
    fs::remove_file(&manifest.0).unwrap();
    let text = run_named(Some(&manifest), Some("/a/run"), &[&input]);
    assert!(
        text.contains(r#""phase":"providers","reason":"manifest-unavailable""#),
        "{text}"
    );
    assert!(
        text.contains(r#""guard_entropy":"none","program_name":"explicit"}"#),
        "{text}"
    );
    // An unprintable program name is a usage error in the parent.
    let output = Command::new(env!("CARGO_BIN_EXE_neonwake"))
        .args(["startup-check", "--program-name", "bad	name"])
        .arg(&input.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[test]
fn the_admission_preview_reports_relocated_parameter_fields_and_refusals() {
    // A main process envelope holding two RELATIVE fields after its prefix.
    let mut main = empty();
    main.relocs = vec![(8, 0), (8, 0)];
    let with_head = |head: usize| Extras {
        envelope: Some(Envelope {
            kind: 0x6100_0001,
            head: vec![0x5a; head],
            fields: 2,
            extra: 0,
            repeat: 0,
        }),
        seal_envelope: true,
        ..Extras::default()
    };
    let input = Input::new(&bytes_with(
        &main,
        Role::Main,
        &[0x8000, 0x8008],
        &with_head(24),
    ));
    let text = run(&[&input]);
    assert!(
        text.contains(r#""reason":"execution-policy-unverified""#),
        "{text}"
    );
    assert!(
        text.contains(r#""admission_preview":"within-profile","executable_loads":1,"executable_bytes":16,"process_parameter_bytes":48,"relocated_parameter_fields":2,"#),
        "{text}"
    );
    // A relocation inside the typed prefix is refused by the preview only;
    // diagnostic linking itself is unaffected.
    let input = Input::new(&bytes_with(
        &main,
        Role::Main,
        &[0x8000, 0x8008],
        &with_head(8),
    ));
    let text = run(&[&input]);
    assert!(
        text.contains(r#""reason":"execution-policy-unverified""#),
        "{text}"
    );
    assert!(
        text.contains(r#""admission_preview":"parameter-relocated-prefix","executable_loads":1,"executable_bytes":16,"process_parameter_bytes":0,"relocated_parameter_fields":0,"#),
        "{text}"
    );
}
