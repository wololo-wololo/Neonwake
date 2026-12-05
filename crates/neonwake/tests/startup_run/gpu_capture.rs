//! Independently authored x86 guest invokes actual submission/display services.
use super::*;
const PROFILE: &str = "0:rgba8-srgb:0xa0a0000000000001";
const WORD: u64 = 0xa0a0000000000001;
const SERVICES: [&str; 12] = [
    "DisplayOpen",
    "DisplayClose",
    "DisplayOutputStatus",
    "DisplaySetBufferAttribute",
    "DisplayRegisterBuffers",
    "DisplayUnregisterBuffers",
    "DisplaySubmitFlip",
    "DisplayFlipStatus",
    "DisplayAddFlipEvent",
    "GpuSubmitDraw",
    "GpuSubmitCompute",
    "GpuDebugRegister",
];

fn mov(code: &mut Vec<u8>, arg: usize, value: u64) {
    code.extend_from_slice(
        &[
            [0x48, 0xbf],
            [0x48, 0xbe],
            [0x48, 0xba],
            [0x48, 0xb9],
            [0x49, 0xb8],
            [0x49, 0xb9],
        ][arg],
    );
    code.extend_from_slice(&value.to_le_bytes());
}
fn lea(code: &mut Vec<u8>, arg: usize, offset: u32) {
    code.extend_from_slice(
        &[
            [0x48, 0x8d, 0xbc, 0x24],
            [0x48, 0x8d, 0xb4, 0x24],
            [0x48, 0x8d, 0x94, 0x24],
            [0x48, 0x8d, 0x8c, 0x24],
            [0x4c, 0x8d, 0x84, 0x24],
            [0x4c, 0x8d, 0x8c, 0x24],
        ][arg],
    );
    code.extend_from_slice(&offset.to_le_bytes());
}
fn store(code: &mut Vec<u8>, offset: u32, word: u32) {
    code.extend_from_slice(&[0xc7, 0x84, 0x24]);
    code.extend_from_slice(&offset.to_le_bytes());
    code.extend_from_slice(&word.to_le_bytes());
}
fn pointer(code: &mut Vec<u8>, to: u32, from: u32) {
    code.extend_from_slice(&[0x48, 0x8d, 0x84, 0x24]);
    code.extend_from_slice(&from.to_le_bytes());
    code.extend_from_slice(&[0x48, 0x89, 0x84, 0x24]);
    code.extend_from_slice(&to.to_le_bytes());
}
fn invoke(code: &mut Vec<u8>, slot: u64, expected: u32) {
    code.extend_from_slice(&[0x49, 0xbb]);
    code.extend_from_slice(&slot.to_le_bytes());
    code.extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3, 0x48, 0x3d]);
    code.extend_from_slice(&expected.to_le_bytes());
    code.extend_from_slice(&[0x74, 2, 0x0f, 0x0b]);
}
fn fixture(fail: bool) -> (Temp, Temp) {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let mut manifest = String::new();
    for (i, service) in SERVICES.iter().enumerate() {
        let nid = format!("capture-{i:03}");
        let mut sym = Sym::import();
        sym.name = format!("{nid}#B#C").into_bytes();
        spec.symbols.push(sym);
        spec.relocs.push((7, i as u32 + 1));
        manifest.push_str(&format!(
            "service {service} module 0x102 library 0x7 {nid}\n"
        ));
    }
    let slots = import_slots(&spec, &Extras::default());
    let mut code = vec![0x48, 0x81, 0xec, 8, 2, 0, 0];
    // Stack argument slots, attribute/registration/submission records and
    // commands are disjoint from a four-pixel destination at +0x100.
    for at in (0..0x100).step_by(4) {
        store(&mut code, at, 0);
    }
    for (arg, value) in [0xff, 0, 0, 0].into_iter().enumerate() {
        mov(&mut code, arg, value);
    }
    invoke(&mut code, slots[0], 1);
    lea(&mut code, 0, 0x20);
    mov(&mut code, 1, WORD);
    mov(&mut code, 2, 0);
    mov(&mut code, 3, 4);
    mov(&mut code, 4, 1);
    mov(&mut code, 5, 0);
    invoke(&mut code, slots[3], 0);
    pointer(&mut code, 0x40, 0x100);
    mov(&mut code, 0, 1);
    mov(&mut code, 1, 0);
    mov(&mut code, 2, 0);
    lea(&mut code, 3, 0x40);
    mov(&mut code, 4, 1);
    lea(&mut code, 5, 0x20);
    invoke(&mut code, slots[4], 0);
    let commands = nw_gpu::authoring::fill(0, 0x44332211, 16);
    for (i, word) in commands.iter().enumerate() {
        store(&mut code, 0x80 + i as u32 * 4, *word);
    }
    pointer(&mut code, 0x90, 0x100); // DMA destination in words 4 and 5.
    pointer(&mut code, 0x60, 0x80);
    store(&mut code, 0x68, commands.len() as u32);
    lea(&mut code, 0, 0x60);
    invoke(&mut code, slots[9], 0);
    mov(&mut code, 0, 1);
    mov(&mut code, 1, 0);
    mov(&mut code, 2, 0);
    mov(&mut code, 3, 7);
    invoke(&mut code, slots[6], 0);
    // A CPU overwrite after flip must not alter the captured bytes/version.
    store(&mut code, 0x100, 0xdeadbeef);
    if fail {
        code.extend_from_slice(&[0x0f, 0x0b]);
    }
    code.extend_from_slice(&[0x48, 0x81, 0xc4, 8, 2, 0, 0, 0x31, 0xc0, 0xc3]);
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
fn capture_profile_is_never_enabled_implicitly() {
    let (input, manifest) = fixture(false);
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--providers".as_ref(),
        manifest.0.as_os_str(),
        input.0.as_os_str(),
    ]);
    assert!(text.contains(r#""reason":"unsupported-profile""#), "{text}");
    assert!(text.contains(r#""gpu_mode":"off""#), "{text}");
    #[cfg(not(feature = "gpu"))]
    {
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--gpu-capture".as_ref(),
            PROFILE.as_ref(),
            input.0.as_os_str(),
        ]);
        assert!(text.contains("gpu-feature-unavailable"), "{text}");
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan device ordinal 0 and synchronization validation"]
fn capture_launcher_receives_guest_pixels_and_cleans_up_after_guest_failure() {
    for fail in [false, true] {
        let (input, manifest) = fixture(fail);
        let evidence = Temp::path("gpu-evidence");
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--gpu-capture".as_ref(),
            PROFILE.as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            "--evidence".as_ref(),
            evidence.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        let reason = if fail {
            "unsupported-instruction"
        } else {
            "entry-returned"
        };
        assert!(text.contains(&format!("\"reason\":\"{reason}\"")), "{text}");
        for field in [
            r#""captured_frames":1"#,
            r#""presented_frames":0"#,
            r#""gpu_cleanup":true"#,
            r#""gpu_submissions":1"#,
            r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
        ] {
            assert!(text.contains(field), "{text}");
        }
        let private = fs::read_to_string(&evidence.0).unwrap();
        let report: Vec<u64> = private
            .split("\"gpu\":[")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap()
            .split(',')
            .map(|s| s.trim().parse().unwrap())
            .collect();
        let expected = [0x11u8, 0x22, 0x33, 0x44]
            .repeat(4)
            .iter()
            .fold(0xcbf29ce484222325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
            });
        assert_eq!(report[8], 16);
        assert!(report[9] > 0);
        assert_eq!(report[10], expected);
        assert!(!text.contains(&expected.to_string()));
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan loader; refuses nonexistent device before guest execution"]
fn capture_launcher_refuses_an_unavailable_device_without_cpu_fallback() {
    let input = Temp::new(&build(vec![0x31, 0xc0, 0xc3]));
    let text = report(&[
        "--deferred-stops".as_ref(),
        "--gpu-capture".as_ref(),
        "4294967295:rgba8-srgb:0x1".as_ref(),
        input.0.as_os_str(),
    ]);
    assert!(text.contains("gpu-device-unavailable"), "{text}");
    assert!(text.contains(r#""execution":"not-attempted""#), "{text}");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires visible Windows desktop, Vulkan and synchronization validation"]
fn presentation_launcher_retires_guest_frame_and_cleans_up_after_guest_failure() {
    for fail in [false, true] {
        let (input, manifest) = fixture(fail);
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--gpu-present".as_ref(),
            PROFILE.as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        let reason = if fail {
            "unsupported-instruction"
        } else {
            "entry-returned"
        };
        assert!(text.contains(&format!("\"reason\":\"{reason}\"")), "{text}");
        for field in [
            r#""gpu_mode":"present""#,
            r#""captured_frames":0"#,
            r#""presented_frames":1"#,
            r#""queued_frames":1"#,
            r#""hidden_frames":0"#,
            r#""gpu_cleanup":true"#,
            r#""gpu_submissions":1"#,
            r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
        ] {
            assert!(text.contains(field), "{text}");
        }
    }
}

#[test]
fn presentation_and_capture_profiles_are_exclusive() {
    let input = Temp::new(&build(vec![0x31, 0xc0, 0xc3]));
    for flags in [
        ["--gpu-present", "--gpu-capture"],
        ["--gpu-capture", "--gpu-present"],
        ["--gpu-present", "--gpu-present"],
    ] {
        let output = command(&[
            "--deferred-stops".as_ref(),
            flags[0].as_ref(),
            PROFILE.as_ref(),
            flags[1].as_ref(),
            PROFILE.as_ref(),
            input.0.as_os_str(),
        ]);
        assert_ne!(output.status.code(), Some(0));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("\"gpu_installed\":true"));
    }
    #[cfg(not(feature = "gpu"))]
    {
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--gpu-present".as_ref(),
            PROFILE.as_ref(),
            input.0.as_os_str(),
        ]);
        assert!(text.contains("gpu-feature-unavailable"), "{text}");
    }
}
