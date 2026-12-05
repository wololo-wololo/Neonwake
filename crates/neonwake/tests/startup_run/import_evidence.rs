//! Failed-import arguments belong only in the explicitly requested evidence.
use super::*;

const ARGS: [u64; 6] = [
    111_111_111_111,
    222_222_222_222,
    333_333_333_333,
    444_444_444_444,
    555_555_555_555,
    666_666_666_666,
];

fn fixture() -> Temp {
    let mut code = vec![0x48, 0x83, 0xec, 8];
    for (reg, value) in [7u8, 6, 2, 1, 8, 9].into_iter().zip(ARGS) {
        code.extend_from_slice(&[if reg >= 8 { 0x49 } else { 0x48 }, 0xb8 + (reg & 7)]);
        code.extend_from_slice(&value.to_le_bytes());
    }
    code.extend_from_slice(&[0x49, 0xbb]);
    code.extend_from_slice(&slot().to_le_bytes());
    code.extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3, 0x0f, 0x0b]);
    Temp::new(&build(code))
}

#[test]
fn failed_import_arguments_are_private_and_later_stops_do_not_reuse_them() {
    let input = fixture();
    for bound in [false, true] {
        // ThreadSelf succeeds; the following authored UD2 must have no stale call.
        let manifest = Temp::new(b"service ThreadSelf module 0x102 library 0x7 ABCDEFGHIJK\n");
        let evidence = Temp::path("call-evidence");
        let mut args = vec![
            "--deferred-stops".as_ref(),
            "--evidence".as_ref(),
            evidence.0.as_os_str(),
        ];
        if bound {
            args.extend(["--providers".as_ref(), manifest.0.as_os_str()]);
        }
        args.push(input.0.as_os_str());
        let text = report(&args);
        assert!(!text.contains("import_call"), "{text}");
        for value in ARGS {
            assert!(!text.contains(&value.to_string()), "{text}");
        }
        let private = fs::read_to_string(&evidence.0).unwrap();
        if bound {
            assert!(
                text.contains(r#""class":"unsupported-instruction""#),
                "{text}"
            );
            assert!(private.contains(r#""import_call":null"#), "{private}");
        } else {
            assert!(text.contains(r#""class":"deferred-import""#), "{text}");
            assert!(
                private.contains(r#""import_call":{"import_id":0,"rsp":"#),
                "{private}"
            );
            assert!(private.contains(&format!("\"args\":{ARGS:?}")), "{private}");
        }
    }
    let text = report(&["--deferred-stops".as_ref(), input.0.as_os_str()]);
    assert!(text.contains(r#""private_evidence":false"#), "{text}");
    assert!(!text.contains("import_call"), "{text}");
    for value in ARGS {
        assert!(!text.contains(&value.to_string()), "{text}");
    }
}
