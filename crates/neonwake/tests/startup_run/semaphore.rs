//! The contained launcher binds the authored FIFO semaphore lifecycle.
use super::*;
const SERVICES: [&str; 5] = [
    "KernelSemaphoreCreate",
    "KernelSemaphoreWait",
    "KernelSemaphorePoll",
    "KernelSemaphoreSignal",
    "KernelSemaphoreDelete",
];

fn invoke(code: &mut Vec<u8>, slot: u64, status: u32) {
    code.extend_from_slice(&[0x49, 0xbb]);
    code.extend_from_slice(&slot.to_le_bytes());
    code.extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3, 0x48, 0x3d]);
    code.extend_from_slice(&status.to_le_bytes());
    code.extend_from_slice(&[0x74, 2, 0x0f, 0x0b]);
}
fn fixture(attr: u32) -> (Temp, Temp) {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let mut manifest = String::new();
    for (i, service) in SERVICES.iter().enumerate() {
        let nid = format!("semaphore{i:02}");
        let mut sym = Sym::import();
        sym.name = format!("{nid}#B#C").into_bytes();
        spec.symbols.push(sym);
        spec.relocs.push((7, i as u32 + 1));
        manifest.push_str(&format!(
            "service {service} module 0x102 library 0x7 {nid}\n"
        ));
    }
    let slots = import_slots(&spec, &Extras::default());
    let mut code = vec![0x48, 0x83, 0xec, 0x28];
    // Name "test\0" and separate 8-byte output in an aligned stack frame.
    code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 8, b't', b'e', b's', b't']);
    code.extend_from_slice(&[0xc6, 0x44, 0x24, 12, 0]);
    code.extend_from_slice(&[0x48, 0x8d, 0x7c, 0x24, 16, 0x48, 0x8d, 0x74, 0x24, 8, 0xba]);
    code.extend_from_slice(&attr.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xc9, 0x41, 0xb8, 2, 0, 0, 0, 0x45, 0x31, 0xc9]);
    invoke(&mut code, slots[0], 0);
    for (service, units, status) in [
        (2, 1, 0x8002_0010u32),
        (3, 2, 0),
        (1, 1, 0),
        (2, 1, 0),
        (2, 1, 0x8002_0010),
        (4, 0, 0),
        (2, 1, 0x8002_0003),
    ] {
        code.extend_from_slice(&[0x48, 0x8b, 0x7c, 0x24, 16, 0xbe]);
        code.extend_from_slice(&(units as u32).to_le_bytes());
        code.extend_from_slice(&[0x31, 0xd2]);
        invoke(&mut code, slots[service], status);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0x31, 0xc0, 0xc3]);
    (
        Temp::new(&bytes_with(
            &spec,
            Role::Main,
            &[],
            &Extras {
                code,
                ..Default::default()
            },
        )),
        Temp::new(manifest.as_bytes()),
    )
}

#[test]
fn semaphore_manifest_executes_fifo_lifecycle_and_refuses_priority_profile() {
    for attr in [1, 2] {
        let (input, manifest) = fixture(attr);
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        let reason = if attr == 1 {
            "entry-returned"
        } else {
            "unsupported-profile"
        };
        assert!(text.contains(&format!("\"reason\":\"{reason}\"")), "{text}");
        assert!(
            text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
            "{text}"
        );
    }
}
