use super::*;

fn fixture(guard: bool, name: bool) -> Temp {
    let mut spec = spec();
    spec.symbols.push(Sym {
        name: b"CDEFGHIJKLM#B#C".to_vec(),
        kind: 1,
        ..Sym::import()
    });
    spec.relocs.push((6, 3));
    let probe = bytes_with(&spec, Role::Main, &[], &Extras::default());
    let plan = SparseProcessPlan::new(
        &[ModuleInput {
            bytes: &probe,
            placement: ModulePlacement {
                ordinal: 0,
                role: Role::Main,
                bias: BIAS,
            },
        }],
        Backend::Model,
        Default::default(),
    )
    .unwrap();
    let slots: Vec<_> = plan.modules()[0]
        .metadata()
        .relocations()
        .iter()
        .map(|r| BIAS + r.target)
        .collect();
    let mut code = Vec::new();
    if guard {
        // Read the guard through its relocated OBJECT slot; zero entropy traps.
        code.extend_from_slice(&[0x48, 0xb9]); // mov rcx, slot
        code.extend_from_slice(&slots[1].to_le_bytes());
        code.extend_from_slice(&[
            0x48, 0x8b, 0x09, // mov rcx,[rcx]
            0x48, 0x8b, 0x01, // mov rax,[rcx]
            0x48, 0x85, 0xc0, 0x75, 2, 0x0f, 0x0b, // nonzero or ud2
            // Write/read the last word of the 64-byte guard, too.
            0x48, 0xc7, 0x41, 56, 0x78, 0x56, 0x34, 0x12, 0x48, 0x81, 0x79, 56, 0x78, 0x56, 0x34,
            0x12, 0x74, 2, 0x0f, 0x0b,
        ]);
    }
    if name {
        code.extend_from_slice(&[0x48, 0xb9]);
        code.extend_from_slice(&slots[2].to_le_bytes());
        code.extend_from_slice(&[
            0x48, 0x8b, 0x01, // mov rax,[rcx]: object pointer
            0x48, 0x8b, 0x00, // mov rax,[rax]: relocated string pointer
            0x81, 0x38, b'm', b'a', b'i', b'n', // cmp dword [rax],"main"
            0x74, 2, 0x0f, 0x0b, 0x80, 0x78, 4, 0, // cmp byte [rax+4],0
            0x74, 2, 0x0f, 0x0b,
        ]);
    }
    // A missing function still traps after the object reads and writes.
    code.extend_from_slice(&call(slots[0]));
    Temp::new(&bytes_with(
        &spec,
        Role::Main,
        &[],
        &Extras {
            code,
            ..Default::default()
        },
    ))
}

#[test]
fn runtime_objects_are_initialized_and_accessible_before_deferred_stops() {
    for (guard, name) in [(true, false), (false, true), (true, true)] {
        let input = fixture(guard, name);
        let mut entries = String::new();
        if guard {
            entries.push_str("object StackGuard module 0x102 library 0x7 BCDEFGHIJKL\n");
        }
        if name {
            entries.push_str("object ProcessName module 0x102 library 0x7 CDEFGHIJKLM\n");
        }
        let manifest = Temp::new(entries.as_bytes());
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        for field in [
            r#""stage":"run","class":"deferred-import","reason":"missing-import""#,
            r#""initialization_complete":true,"entry_started":true"#,
            r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
        ] {
            assert!(text.contains(field), "{field} in {text}");
        }
    }
}

#[test]
fn an_unbound_runtime_object_still_faults_instead_of_getting_placeholder_storage() {
    let input = fixture(true, false);
    let text = report(&["--deferred-stops".as_ref(), input.0.as_os_str()]);
    assert!(text.contains(r#""class":"guest-memory-fault""#), "{text}");
    assert!(text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#));
}

#[test]
fn process_parameter_getter_returns_the_admitted_envelope_and_refuses_absence() {
    use nw_loader::container::test_fixtures::Envelope;
    for present in [true, false] {
        let mut spec = Spec::importer();
        spec.attrs.clear();
        let mut head = vec![0; 16];
        head[8..].copy_from_slice(&0x1234u64.to_le_bytes());
        let envelope = present.then_some(Envelope {
            kind: 0x6100_0001,
            head,
            fields: 0,
            extra: 0,
            repeat: 0,
        });
        let mut extras = Extras {
            envelope,
            code: call(0),
            ..Default::default()
        };
        let probe = bytes_with(&spec, Role::Main, &[], &extras);
        let plan = SparseProcessPlan::new(
            &[ModuleInput {
                bytes: &probe,
                placement: ModulePlacement {
                    ordinal: 0,
                    role: Role::Main,
                    bias: BIAS,
                },
            }],
            Backend::Model,
            Default::default(),
        )
        .unwrap();
        let slot = BIAS + plan.modules()[0].metadata().relocations()[0].target;
        let mut code = call(slot);
        code.pop(); // keep the call's result in RAX
        code.extend_from_slice(&[
            0x48, 0x81, 0x78, 16, 0x34, 0x12, 0, 0, 0x74, 2, 0x0f, 0x0b, 0x31, 0xc0, 0xc3,
        ]);
        extras.code = code;
        let input = Temp::new(&bytes_with(&spec, Role::Main, &[], &extras));
        let manifest =
            Temp::new(b"service ProcessParameters module 0x102 library 0x7 ABCDEFGHIJK\n");
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        // Absent, the getter stops the session instead of answering null.
        let expected = if present {
            r#""stage":"run","class":"entry-returned""#
        } else {
            r#""stage":"run","class":"execution-stop","reason":"unsupported-profile""#
        };
        assert!(text.contains(expected), "{text}");
        assert!(
            text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
            "{text}"
        );
    }
}

#[test]
fn disabled_runtime_capabilities_return_zero() {
    for service in [
        "SanitizerNewReplacements",
        "SanitizerMallocReplacements",
        "HardwareEnhancedAvailable",
    ] {
        let mut spec = Spec::importer();
        spec.attrs.clear();
        let mut extras = Extras {
            code: call(0),
            ..Default::default()
        };
        let probe = bytes_with(&spec, Role::Main, &[], &extras);
        let plan = SparseProcessPlan::new(
            &[ModuleInput {
                bytes: &probe,
                placement: ModulePlacement {
                    ordinal: 0,
                    role: Role::Main,
                    bias: BIAS,
                },
            }],
            Backend::Model,
            Default::default(),
        )
        .unwrap();
        let slot = BIAS + plan.modules()[0].metadata().relocations()[0].target;
        let mut code = call(slot);
        code.pop();
        code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x74, 2, 0x0f, 0x0b, 0xc3]);
        extras.code = code;
        let input = Temp::new(&bytes_with(&spec, Role::Main, &[], &extras));
        let manifest = Temp::new(
            format!("service {service} module 0x102 library 0x7 ABCDEFGHIJK\n").as_bytes(),
        );
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        assert!(text.contains(r#""class":"entry-returned""#), "{text}");
    }
}

#[test]
fn heap_trace_state_is_persistent_writable_and_cleaned_up() {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    let mut extras = Extras {
        code: call(0),
        ..Default::default()
    };
    let probe = bytes_with(&spec, Role::Main, &[], &extras);
    let plan = SparseProcessPlan::new(
        &[ModuleInput {
            bytes: &probe,
            placement: ModulePlacement {
                ordinal: 0,
                role: Role::Main,
                bias: BIAS,
            },
        }],
        Backend::Model,
        Default::default(),
    )
    .unwrap();
    let slot = BIAS + plan.modules()[0].metadata().relocations()[0].target;
    let mut code = vec![
        0x48, 0x83, 0xec, 48, 0x48, 0x89, 0xe7, 0x48, 0xc7, 0x04, 0x24, 32, 0, 0, 0, 0x48, 0xc7,
        0x44, 0x24, 8, 0x5a, 0, 0, 0,
    ];
    for value in [0u8, 0x55] {
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 12, 1, 0, 0, 0]);
        let mut invoke = call(slot);
        invoke.pop();
        code.extend(invoke);
        // The size/flag stay intact; getSegmentInfo is zero.
        code.extend_from_slice(&[
            0x48, 0x83, 0x3c, 0x24, 32, 0x74, 2, 0x0f, 0x0b, 0x48, 0x83, 0x7c, 0x24, 8, 0x5a, 0x74,
            2, 0x0f, 0x0b, 0x48, 0x8b, 0x5c, 0x24, 16, // rbx=mask
            0x48, 0x83, 0x3b, value, 0x74, 2, 0x0f, 0x0b, 0x48, 0xc7, 0x03, 0x55, 0, 0, 0, 0x48,
            0x8b, 0x5c, 0x24, 24, // rbx=table
            0x48, 0x83, 0xbb, 0xf8, 1, 0, 0, value, 0x74, 2, 0x0f, 0x0b, 0x48, 0xc7, 0x83, 0xf8, 1,
            0, 0, 0x55, 0, 0, 0,
        ]);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 48, 0x31, 0xc0, 0xc3]);
    extras.code = code;
    let input = Temp::new(&bytes_with(&spec, Role::Main, &[], &extras));
    let manifest = Temp::new(b"service HeapTraceInfo module 0x102 library 0x7 ABCDEFGHIJK\n");
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(text.contains(r#""class":"entry-returned""#), "{text}");
    assert!(
        text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
        "{text}"
    );
}

/// The process envelope's prefix after its size word: raw magic, revision
/// and SDK words, never interpreted by the run.
const ENVELOPE_HEAD: [u8; 16] = [0xa5; 16];

/// As [`build`], with a process parameter envelope of 24 bytes (size word
/// and prefix) placed immediately before the relocation targets.
fn build_with_envelope(code: Vec<u8>) -> Vec<u8> {
    bytes_with(
        &spec(),
        Role::Main,
        &[],
        &Extras {
            code,
            envelope: Some(nw_loader::container::test_fixtures::Envelope {
                kind: 0x6100_0001,
                head: ENVELOPE_HEAD.to_vec(),
                fields: 0,
                extra: 0,
                repeat: 0,
            }),
            ..Default::default()
        },
    )
}

/// `sub rsp,8; mov rcx,slot; mov rax,[rcx]; call rax; add rsp,8;
/// mov rcx,expected; cmp rax,rcx; je ret; ud2; ret`: returns only when the
/// function through `slot` answers `expected`.
fn call_expecting(slot: u64, expected: u64) -> Vec<u8> {
    let mut c = call(slot);
    c.pop();
    c.extend_from_slice(&[0x48, 0xb9]);
    c.extend_from_slice(&expected.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x39, 0xc8, 0x74, 0x02, 0x0f, 0x0b, 0xc3]);
    c
}

const GETTER: &[u8] = b"service ProcessParameters module 0x102 library 0x7 ABCDEFGHIJK
module module 0x102
";

#[test]
fn guest_code_reads_the_admitted_process_envelope_through_the_run() {
    // The code length is fixed, so a probe locates the slot and envelope.
    let probe = build_with_envelope(call_expecting(0, 0));
    let slot = relocation_target(&probe, 0);
    let envelope = slot - 8 - ENVELOPE_HEAD.len() as u64;
    let input = Temp::new(&build_with_envelope(call_expecting(slot, envelope)));
    let manifest = Temp::new(GETTER);
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(
        text.contains(r#""stage":"run","class":"entry-returned""#),
        "{text}"
    );
    assert!(text.contains(r#""catalog_services":1,"#), "{text}");
    assert!(
        text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
        "{text}"
    );
}
