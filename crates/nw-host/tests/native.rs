use nw_host::{
    Backing, Protection,
    native::{NativeSpace, Region},
};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0x0000_0040_0000_0000);
fn address() -> usize {
    NEXT.fetch_add(0x10000000, Ordering::Relaxed)
}
fn region(
    b: &Backing,
    address: usize,
    offset: usize,
    len: usize,
    protection: Protection,
) -> Region {
    Region {
        backing: b.clone(),
        address,
        offset,
        len,
        protection,
    }
}

#[test]
fn exact_aliases_phase_masks_and_scoped_pointers_share_section_bytes() {
    let b = Backing::new(16384).unwrap();
    let ordinary = b.view(0, 16384, Protection::ReadWrite).unwrap();
    let a = address();
    let mut native = NativeSpace::new(vec![
        region(&b, a + 4096, 4096, 8192, Protection::ReadWrite),
        region(&b, a + 65536, 0, 16384, Protection::Read),
    ])
    .unwrap();
    assert!(native.read(a + 4096, &mut [0]).is_err());
    native.set_active(true).unwrap();
    // SAFETY: both pointers are validated 8-byte extents of one canonical
    // section. Operations are sequential and unaligned-capable. No reference or
    // pointer escapes; the alias API probe does not dereference guest pointers.
    unsafe {
        native.with_pointers(|p| {
            let write = p.pointer(a + 8190, 8, true).unwrap();
            write.cast::<u64>().write_unaligned(0x1234_5678_aabb_ccdd);
            let read = p.pointer(a + 65536 + 8190, 8, false).unwrap();
            assert_eq!(read.cast::<u64>().read_unaligned(), 0x1234_5678_aabb_ccdd);
            assert_eq!(
                ordinary.read(0, &mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert!(p.pointer(a + 65536, 1, true).is_err());
        })
    }
    .unwrap();
    let mut bytes = [0; 8];
    ordinary.read(8190, &mut bytes).unwrap();
    assert_eq!(u64::from_le_bytes(bytes), 0x1234_5678_aabb_ccdd);
    native.set_active(false).unwrap();
    assert!(native.write(a + 4096, &[1]).is_err());
    native.close().unwrap();
}

#[test]
fn foreign_collision_is_preserved_and_successful_prefix_is_rolled_back() {
    let b = Backing::new(65536).unwrap();
    let a = address();
    let mut sentinel =
        NativeSpace::new(vec![region(&b, a + 65536, 0, 65536, Protection::ReadWrite)]).unwrap();
    sentinel.set_active(true).unwrap();
    sentinel.write(a + 65536, &[99]).unwrap();
    assert!(
        NativeSpace::new(vec![
            region(&b, a, 0, 65536, Protection::ReadWrite),
            region(&b, a + 65536, 0, 65536, Protection::ReadWrite)
        ])
        .is_err()
    );
    let mut byte = [0];
    sentinel.read(a + 65536, &mut byte).unwrap();
    assert_eq!(byte, [99]);
    let prefix = NativeSpace::new(vec![region(&b, a, 0, 65536, Protection::ReadWrite)]).unwrap();
    prefix.close().unwrap();
    sentinel.close().unwrap();
}

#[test]
fn alias_and_size_growth_counts_actual_os_operations() {
    for aliases in [1, 8, 64] {
        for bytes in [4096, 65536, 1048576] {
            let b = Backing::new(bytes).unwrap();
            let a = address();
            let mut s = NativeSpace::new(
                (0..aliases)
                    .map(|i| region(&b, a + i * 0x200000, 0, bytes, Protection::ReadWrite))
                    .collect(),
            )
            .unwrap();
            s.set_active(true).unwrap();
            s.set_active(false).unwrap();
            assert_eq!(s.counts().reservations, aliases);
            assert_eq!(s.counts().mappings, aliases);
            assert_eq!(s.counts().protections, 3 * aliases);
            s.close().unwrap();
        }
    }
}

#[test]
fn native_phase_masks_readonly_aliases_and_guards_fault_in_children() {
    if let Some(case) = std::env::var_os("NW_NATIVE_FAULT_CHILD") {
        #[cfg(windows)]
        let _handler = nw_host::fault::FaultHandler::install().unwrap();
        let b = Backing::new(8192).unwrap();
        let a = address();
        let mut s = NativeSpace::new(vec![
            region(&b, a + 4096, 0, 8192, Protection::ReadWrite),
            region(&b, a + 65536, 0, 8192, Protection::Read),
        ])
        .unwrap();
        s.set_active(true).unwrap();
        let target = match case.to_str().unwrap() {
            "readonly" => a + 65536,
            "sealed" => {
                s.set_active(false).unwrap();
                a + 4096
            }
            "gap" => a,
            "cross-page" => a + 4096 + 8192 - 4,
            _ => panic!("unknown diagnostic"),
        };
        // SAFETY: deliberately faulting single machine store in a disposable
        // child, with no Rust reference into the OS ranges. The guard/readonly/
        // phase-protected address must terminate this process; there is no
        // recovery or retry and no parent backing is shared with this child.
        unsafe {
            std::arch::asm!("mov qword ptr [{address}], 1",address=in(reg)target,options(nostack));
        }
        panic!("native mask or guard unexpectedly permitted the store");
    }
    for case in ["readonly", "sealed", "gap", "cross-page"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native_phase_masks_readonly_aliases_and_guards_fault_in_children",
                "--nocapture",
            ])
            .env("NW_NATIVE_FAULT_CHILD", case)
            .output()
            .unwrap();
        #[cfg(windows)]
        assert_eq!(
            output.status.code(),
            Some((nw_host::fault::FATAL_EXIT_BASE | 1) as i32),
            "{case}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(output.status.signal(), Some(libc::SIGSEGV), "{case}");
        }
    }
}

#[cfg(feature = "fault-injection")]
#[test]
fn partial_failures_clean_owned_pieces_and_preserve_secondary_errors() {
    for point in [
        "native_reserve",
        // Linux reserves exact page extents; only Windows envelopes split here.
        #[cfg(windows)]
        "native_split",
        "native_map",
        "native_initial_mask",
        "native_protect",
    ] {
        for nth in 1..=if point == "native_split" { 3 } else { 2 } {
            let b = Backing::new(16384).unwrap();
            let a = address();
            let regions = vec![
                region(&b, a + 4096, 4096, 4096, Protection::ReadWrite),
                region(&b, a + 65536, 0, 16384, Protection::Read),
            ];
            let (result, report) = nw_host::fault_injection::with_fault(point, nth, || {
                let mut s = NativeSpace::new(regions.clone())?;
                let activated = s.set_active(true);
                let cleaned = s.close();
                activated
                    .map_err(nw_host::native::Failure::from)
                    .and(cleaned)
            });
            assert!(report.matched_calls >= nth, "{point}/{nth}");
            assert!(result.is_err(), "{point}/{nth}");
            NativeSpace::new(regions).unwrap().close().unwrap();
        }
    }
    let b = Backing::new(65536).unwrap();
    let a = address();
    let foreign =
        NativeSpace::new(vec![region(&b, a + 65536, 0, 65536, Protection::Read)]).unwrap();
    let (result, _) = nw_host::fault_injection::with_fault("native_release", 1, || {
        NativeSpace::new(vec![
            region(&b, a, 0, 65536, Protection::Read),
            region(&b, a + 65536, 0, 65536, Protection::Read),
        ])
    });
    let failure = result.err().expect("collision");
    assert!(failure.primary.raw_os_error().is_some());
    assert_eq!(failure.cleanup.len(), 1);
    // The injected cleanup failure intentionally leaks this one reserved view.
    foreign.close().unwrap();
}
