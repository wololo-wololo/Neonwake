use super::*;

#[test]
fn mulx_executes_in_contained_launcher_and_preserves_flags() {
    let input = Temp::new(&build(vec![
        0x48, 0xc7, 0xc2, 0xff, 0xff, 0xff, 0xff, // rdx = unsigned max
        0xb8, 2, 0, 0, 0, // rax = 2
        0x31, 0xc9, // xor ecx,ecx: ZF/PF set, CF clear
        0xc4, 0xe2, 0xfb, 0xf6, 0xc0, // mulx rax,rax,rax: high wins
        0x74, 2, 0x0f, 0x0b, // ZF preserved
        0x7a, 2, 0x0f, 0x0b, // PF preserved
        0x73, 2, 0x0f, 0x0b, // CF preserved
        0x48, 0x83, 0xf8, 1, 0x74, 2, 0x0f, 0x0b, // high half = 1
        0x48, 0xb8, 2, 0, 0, 0, 1, 0, 0, 0, // rax = 2^32 + 2
        0x31, 0xff, 0x83, 0xff, 1, // cmp edi,1: CF set
        0xc4, 0xe2, 0x73, 0xf6, 0xc0, // mulx eax,ecx,eax (EDX implicit)
        0x72, 2, 0x0f, 0x0b, // CF remains set
        0x48, 0x83, 0xf8, 1, 0x74, 2, 0x0f, 0x0b, // zero-extended high = 1
        0xb8, 0xfe, 0xff, 0xff, 0xff, // zero-extended low = 2^32 - 2
        0x48, 0x39, 0xc1, 0x74, 2, 0x0f, 0x0b, // compare full RCX
        0x48, 0x83, 0xfa, 0xff, 0x74, 2, 0x0f, 0x0b, // RDX unchanged
        0xc3,
    ]));
    let text = report(&["--deferred-stops".as_ref(), input.0.as_os_str()]);
    for field in [
        r#""class":"entry-returned""#,
        r#""initialization_complete":true,"entry_started":true"#,
        r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
}
