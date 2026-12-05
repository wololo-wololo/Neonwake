use super::*;

#[test]
fn launcher_memory_services_reserve_map_access_and_unmap_canonical_storage() {
    for unmap in [false, true] {
        reservation_roundtrip(0, 0x4000, unmap, true);
    }
}

#[test]
fn launcher_memory_fixed_reservations_support_sparse_high_addresses() {
    for (hint, len) in [
        (64 << 30, 0x4000),
        (1 << 40, 0x4000),
        (1 << 40, 1 << 30),
        (1 << 40, 1 << 40),
        (1 << 44, 0x4000),
        ((1 << 47) - 0x4000, 0x4000),
    ] {
        reservation_roundtrip(hint, len, true, true);
    }
}

#[test]
fn launcher_memory_fixed_reservations_refuse_protected_and_noncanonical_ranges() {
    for (hint, len) in [
        (1 << 32, 0x4000),             // image window
        (0x4000_0000, 0x4000),         // thread pool
        (0x5000_0000, 0x4000),         // runtime storage
        ((64 << 30) - 0x4000, 0x8000), // crosses arena start
        (1 << 47, 0x4000),             // noncanonical start
        ((1 << 47) - 0x4000, 0x8000),  // crosses canonical end
        (u64::MAX - 0x3fff, 0x4000),   // wraps
    ] {
        reservation_roundtrip(hint, len, false, false);
    }
}

fn reservation_roundtrip(hint: u64, len: u64, unmap: bool, accepted: bool) {
    let services = [
        "DirectAllocate",
        "DirectAllocateMain",
        "DirectRelease",
        "DirectSize",
        "VirtualReserve",
        "DirectMap",
        "DirectMapTyped",
        "FlexibleMap",
        "FlexibleMapNamed",
        "MemoryUnmap",
        "MemoryProtect",
        "MemoryTypeProtect",
        "VirtualQuery",
    ];
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let mut manifest = String::new();
    for (i, service) in services.iter().enumerate() {
        let nid = format!("MEM{i:08}");
        spec.symbols.push(Sym {
            name: format!("{nid}#B#C").into_bytes(),
            ..Sym::import()
        });
        spec.relocs.push((7, (i + 1) as u32));
        manifest.push_str(&format!(
            "service {service} module 0x102 library 0x7 {nid}\n"
        ));
    }
    let slots = import_slots(&spec, &Extras::default());
    let mut code = vec![0x48, 0x83, 0xec, 0x68]; // private stack slots
    code.extend_from_slice(&[0x48, 0xb8]); // mov rax,hint
    code.extend_from_slice(&hint.to_le_bytes());
    code.extend_from_slice(&[0x48, 0x89, 0x04, 0x24]); // store placement hint
    let invoke = |code: &mut Vec<u8>, index: usize| {
        code.extend_from_slice(&[0x49, 0xbb]);
        code.extend_from_slice(&slots[index].to_le_bytes());
        code.extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3]);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 2, 0x0f, 0x0b]); // status zero or trap
    };
    code.extend_from_slice(&[0x48, 0x89, 0xe7, 0x48, 0xbe]); // rdi=slot; rsi=len
    code.extend_from_slice(&len.to_le_bytes());
    code.push(0xba); // edx=flags: fixed/no-overwrite for a fixed hint
    code.extend_from_slice(&(if hint == 0 { 0_u32 } else { 0x90 }).to_le_bytes());
    code.extend_from_slice(&[0xb9, 0, 0x40, 0, 0]); // page alignment
    invoke(&mut code, 4);
    let expected = if hint == 0 { 64 << 30 } else { hint };
    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&expected.to_le_bytes());
    code.extend_from_slice(&[0x48, 0x39, 0x04, 0x24, 0x74, 2, 0x0f, 0x0b]);
    code.extend_from_slice(&[
        0x48, 0x89, 0xe7, 0xbe, 0, 0x40, 0, 0, 0xba, 3, 0, 0, 0, // CPU read/write
        0xb9, 0x10, 0, 0, 0, // fixed: replace the reservation
    ]);
    invoke(&mut code, 7);
    code.extend_from_slice(&[
        0x48, 0x8b, 0x3c, 0x24, // mapped address
        0xc6, 7, 0x5a, 0x80, 0x3f, 0x5a, 0x74, 2, 0x0f, 0x0b,
    ]);
    if unmap {
        code.extend_from_slice(&[0x48, 0xbe]);
        code.extend_from_slice(&len.to_le_bytes());
        invoke(&mut code, 9);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x68, 0xc3]);
    let input = Temp::new(&bytes_with(
        &spec,
        Role::Main,
        &[],
        &Extras {
            code,
            ..Default::default()
        },
    ));
    let manifest = Temp::new(manifest.as_bytes());
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    if accepted {
        assert!(text.contains(r#""class":"entry-returned""#), "{text}");
    } else {
        assert!(text.contains(r#""class":"execution-stop""#), "{text}");
        assert!(text.contains(r#""reason":"unsupported-profile""#), "{text}");
    }
    assert!(
        text.contains(r#""direct_memory_bytes":6442450944"#),
        "{text}"
    );
    assert!(
        text.contains(r#""worker_memory_bytes":8589934592"#),
        "{text}"
    );
    assert!(
        text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
        "{text}"
    );
}
