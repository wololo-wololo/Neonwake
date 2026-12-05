use super::*;

#[test]
fn vbroadcastsd_launcher_copies_memory_and_aliased_register_bits() {
    let value = 0x7ff0_0000_0000_0001u64; // Signaling NaN remains an exact bit copy.
    let mut code = vec![0x48, 0x83, 0xec, 0x48, 0x48, 0xb8];
    code.extend_from_slice(&value.to_le_bytes());
    code.extend_from_slice(&[
        0x48, 0x89, 0x44, 0x24, 0x40, // [rsp+64] = value
        0x31, 0xc9, // ZF/PF set
        0xc4, 0xe2, 0x7d, 0x19, 0x44, 0x24, 0x40, // vbroadcastsd ymm0,[rsp+64]
        0xc5, 0xfe, 0x7f, 0x04, 0x24, // snapshot all four memory-source lanes
        0xc4, 0xe2, 0x7d, 0x19, 0xc0, // vbroadcastsd ymm0,xmm0
        0x74, 2, 0x0f, 0x0b, 0x7a, 2, 0x0f, 0x0b, // flags preserved
        0xc5, 0xfe, 0x7f, 0x44, 0x24, 0x20, // snapshot register result
    ]);
    for offset in (0..=64).step_by(8) {
        code.extend_from_slice(&[0x48, 0x39, 0x44, 0x24, offset, 0x74, 2, 0x0f, 0x0b]);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
    let input = Temp::new(&build(code));
    let text = report(&["--deferred-stops".as_ref(), input.0.as_os_str()]);
    for field in [
        r#""class":"entry-returned""#,
        r#""initialization_complete":true,"entry_started":true"#,
        r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
}
