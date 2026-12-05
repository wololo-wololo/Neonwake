use super::*;

#[test]
fn byte_broadcast_executes_memory_register_and_upper_clearing_in_launcher() {
    for width in [16, 32] {
        let mut code = vec![
            0x48,
            0x83,
            0xec,
            0x48, // reserve private stack bytes
            0xc6,
            0x44,
            0x24,
            0x40,
            0xa5, // byte [rsp+64] = a5
            0xc4,
            0xe2,
            0x7d,
            0x78,
            0x44,
            0x24,
            0x40, // seed all of ymm0
            0xc6,
            0x44,
            0x24,
            0x40,
            0x3c, // byte [rsp+64] = 3c
            0x31,
            0xc9, // ZF/PF set
            0xc4,
            0xe2,
            if width == 16 { 0x79 } else { 0x7d },
            0x78,
            0x44,
            0x24,
            0x40,
            0xc4,
            0xe2,
            if width == 16 { 0x79 } else { 0x7d },
            0x78,
            0xc0, // aliased register source
            0x74,
            2,
            0x0f,
            0x0b,
            0x7a,
            2,
            0x0f,
            0x0b, // flags preserved
            0xc5,
            0xfe,
            0x7f,
            0x04,
            0x24, // vmovdqu [rsp],ymm0
        ];
        for offset in [0, 8, 16, 24] {
            let expected = if offset < width {
                0x3c3c_3c3c_3c3c_3c3cu64
            } else {
                0
            };
            code.extend_from_slice(&[0x48, 0xb8]);
            code.extend_from_slice(&expected.to_le_bytes());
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
}
