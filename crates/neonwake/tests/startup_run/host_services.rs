use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn invoke(code: &mut Vec<u8>) {
    let mut bytes = call(slot());
    bytes.pop();
    code.extend(bytes);
    code.extend_from_slice(&[0x85, 0xc0, 0x74, 2, 0x0f, 0x0b]);
}

fn run(service: &str, code: Vec<u8>) {
    let input = Temp::new(&build(code));
    let manifest =
        Temp::new(format!("service {service} module 0x102 library 0x7 ABCDEFGHIJK\n").as_bytes());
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
    assert!(
        text.contains(r#""runtime_profile":"host-wall-monotonic-entropy""#),
        "{text}"
    );
}

#[test]
fn launcher_random_bytes_fill_exact_guest_buffer() {
    let mut code = vec![0x48, 0x83, 0xec, 80];
    for offset in (0..80).step_by(8) {
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, offset, 0, 0, 0, 0]);
    }
    code.extend_from_slice(&[0x48, 0x8d, 0x7c, 0x24, 8, 0xbe, 64, 0, 0, 0]);
    invoke(&mut code);
    code.extend_from_slice(&[0x31, 0xd2]);
    for offset in (8..72).step_by(8) {
        code.extend_from_slice(&[0x48, 0x0b, 0x54, 0x24, offset]);
    }
    // All-zero output would mean the service did not fill this buffer.
    // The host RNG has a 2^-512 probability of this false failure.
    code.extend_from_slice(&[0x48, 0x85, 0xd2, 0x75, 2, 0x0f, 0x0b]);
    for offset in [0, 72] {
        code.extend_from_slice(&[0x48, 0x83, 0x7c, 0x24, offset, 0, 0x74, 2, 0x0f, 0x0b]);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 80, 0xc3]);
    run("RandomBytes", code);
}

#[test]
fn launcher_wall_clock_is_anchored_to_host_time() {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut code = vec![0x48, 0x83, 0xec, 32, 0x31, 0xff, 0x48, 0x8d, 0x74, 0x24, 8];
    invoke(&mut code);
    code.extend_from_slice(&[0x48, 0x8b, 0x5c, 0x24, 8, 0x48, 0xb9]);
    code.extend_from_slice(&seconds.saturating_sub(60).to_le_bytes());
    code.extend_from_slice(&[0x48, 0x39, 0xcb, 0x73, 2, 0x0f, 0x0b, 0x48, 0xb9]);
    code.extend_from_slice(&(seconds + 60).to_le_bytes());
    code.extend_from_slice(&[0x48, 0x39, 0xcb, 0x76, 2, 0x0f, 0x0b]);
    code.extend_from_slice(&[0x48, 0x81, 0x7c, 0x24, 16]);
    code.extend_from_slice(&1_000_000_000u32.to_le_bytes());
    code.extend_from_slice(&[0x72, 2, 0x0f, 0x0b, 0x48, 0x83, 0xc4, 32, 0xc3]);
    run("PosixClockGettime", code);
}

#[test]
fn launcher_failed_service_preserves_executed_entry_progress() {
    // RandomBytes deliberately refuses requests above its 64-byte ABI cap.
    let mut code = vec![0x48, 0x83, 0xec, 80, 0x48, 0x89, 0xe7, 0xbe, 65, 0, 0, 0];
    code.extend(call(slot()));
    let input = Temp::new(&build(code));
    let manifest = Temp::new(b"service RandomBytes module 0x102 library 0x7 ABCDEFGHIJK\n");
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    for expected in [
        r#""reason":"unsupported-profile""#,
        r#""phase":"import""#,
        r#""first_instruction_reached":true"#,
        r#""first_instruction_retired":true"#,
        r#""entry_started":true"#,
        r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(!text.contains(r#""stop_call_steps":0"#), "{text}");
}
