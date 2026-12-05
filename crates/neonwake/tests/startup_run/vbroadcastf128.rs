use super::*;

#[test]
fn vbroadcastf128_launcher_repeats_both_distinct_quadwords_and_preserves_flags() {
    let values = [0x7f80_0001_0000_0001u64, 0x8000_0000_7fc0_1234];
    let mut code = vec![0x48, 0x83, 0xec, 0x48];
    for (offset, value) in [0x30, 0x38].into_iter().zip(values) {
        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&value.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, offset]);
    }
    code.extend_from_slice(&[
        0x31, 0xc9, // ZF/PF set
        0xc4, 0xe2, 0x7d, 0x1a, 0x44, 0x24, 0x30, // vbroadcastf128 ymm0,[rsp+48]
        0x74, 2, 0x0f, 0x0b, 0x7a, 2, 0x0f, 0x0b, // flags preserved
        0xc5, 0xfe, 0x7f, 0x04, 0x24, // snapshot both halves
    ]);
    for offset in [0, 8, 16, 24, 48, 56] {
        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&values[(offset % 16 / 8) as usize].to_le_bytes());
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
