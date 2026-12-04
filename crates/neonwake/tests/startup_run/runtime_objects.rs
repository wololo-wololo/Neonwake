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
