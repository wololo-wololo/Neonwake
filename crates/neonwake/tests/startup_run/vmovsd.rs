use super::*;

#[test]
fn vmovsd_launcher_merges_loads_stores_and_clears_upper_bits() {
    for opcode in [0x10, 0x11] {
        let mut code = vec![0x48, 0x83, 0xec, 0x68]; // private stack bytes
        for (offset, value) in [
            (0, 0x7ff0_0000_0000_0001u64), // signaling NaN bit pattern, no arithmetic
            (8, 0x8877_6655_4433_2211),
            (16, 0x8000_0000_0000_0000), // negative zero bit pattern
        ] {
            code.extend_from_slice(&[0x48, 0xb8]);
            code.extend_from_slice(&value.to_le_bytes());
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, offset]);
        }
        code.extend_from_slice(&[
            0xc6,
            0x44,
            0x24,
            32,
            0xff,
            0xc4,
            0xe2,
            0x7d,
            0x78,
            0x44,
            0x24,
            32, // fill ymm0
            0xc4,
            0xe2,
            0x7d,
            0x78,
            0x54,
            0x24,
            32, // fill ymm2
            0xc5,
            0xf8,
            0x10,
            0x0c,
            0x24, // vmovups xmm1,[rsp]
            0x31,
            0xc9, // ZF/PF set
            0xc5,
            0xfb,
            0x10,
            0x54,
            0x24,
            16, // vmovsd xmm2,[rsp+16]
            0xc5,
            0xf3,
            opcode,
            if opcode == 0x10 { 0xc2 } else { 0xd0 }, // xmm0 = xmm1 high : xmm2 low
            0xc6,
            0x44,
            0x24,
            39,
            0x69,
            0xc6,
            0x44,
            0x24,
            48,
            0xa5,
            0xc5,
            0xfb,
            0x11,
            0x44,
            0x24,
            40, // vmovsd [rsp+40],xmm0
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
            0x24, // snapshot ymm0
            0xc5,
            0xfe,
            0x7f,
            0x54,
            0x24,
            64, // snapshot ymm2
        ]);
        for (offset, value) in [
            (0, 0x8000_0000_0000_0000u64),
            (8, 0x8877_6655_4433_2211),
            (16, 0),
            (24, 0),
            (40, 0x8000_0000_0000_0000),
            (64, 0x8000_0000_0000_0000),
            (72, 0),
            (80, 0),
            (88, 0),
        ] {
            code.extend_from_slice(&[0x48, 0xb8]);
            code.extend_from_slice(&value.to_le_bytes());
            code.extend_from_slice(&[0x48, 0x39, 0x44, 0x24, offset, 0x74, 2, 0x0f, 0x0b]);
        }
        for (offset, value) in [(39, 0x69), (48, 0xa5)] {
            code.extend_from_slice(&[0x80, 0x7c, 0x24, offset, value, 0x74, 2, 0x0f, 0x0b]);
        }
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x68, 0xc3]);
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
