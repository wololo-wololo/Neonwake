use nw_memory::{Backend, ByteRange, Error, GuestVa, Memory, Protection};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(0x0000_0050_0000_0000);

#[test]
fn native_aliases_publish_once_and_remap_requires_fresh_authority() {
    let m = Memory::with_backend(8192, Backend::Host);
    let b = m.allocate(8192).unwrap();
    let a = NEXT.fetch_add(0x100000, Ordering::Relaxed);
    let first = m
        .map(
            ByteRange::new(GuestVa(a), 8192).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let alias = m
        .map(
            ByteRange::new(GuestVa(a + 65536), 8192).unwrap(),
            b,
            0,
            Protection::Read,
        )
        .unwrap();
    let snapshot = Arc::new(m.snapshot_mappings(4).unwrap());
    let before = m
        .try_lease_read(first)
        .unwrap()
        .backing_version()
        .unwrap()
        .1;
    let mut epoch = m.begin_cpu_epoch(&snapshot).unwrap();
    epoch.enable_native().unwrap();
    let identity = epoch.identity();
    // SAFETY: the two bounded eight-byte pointers refer to the epoch's shared
    // section. Operations are sequential and use unaligned-capable primitives;
    // no pointer or reference is used outside this synchronous callback.
    unsafe {
        epoch.native_space().unwrap().with_pointers(|p| {
            p.pointer(a as usize + 4093, 8, true)
                .unwrap()
                .cast::<u64>()
                .write_unaligned(42);
            assert_eq!(
                p.pointer(a as usize + 65536 + 4093, 8, false)
                    .unwrap()
                    .cast::<u64>()
                    .read_unaligned(),
                42
            );
        })
    }
    .unwrap();
    assert_eq!(m.unmap(alias), Err(Error::Busy));
    assert!(matches!(m.try_lease_read(first), Err(Error::Busy)));
    assert_eq!(epoch.seal().unwrap(), vec![(b, before + 1)]);
    let mut result = [0; 8];
    m.read_exact(GuestVa(a + 65536 + 4093), &mut result)
        .unwrap();
    assert_eq!(u64::from_le_bytes(result), 42);
    drop(snapshot);
    m.unmap(alias).unwrap();
    m.unmap(first).unwrap();
    let fresh = m
        .map(
            ByteRange::new(GuestVa(a), 8192).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    assert_ne!(fresh.generation(), first.generation());
    let snapshot = Arc::new(m.snapshot_mappings(4).unwrap());
    let mut epoch = m.begin_cpu_epoch(&snapshot).unwrap();
    assert_ne!(epoch.identity(), identity);
    epoch.enable_native().unwrap();
    epoch.read(GuestVa(a + 4093), &mut result).unwrap();
    assert_eq!(u64::from_le_bytes(result), 42);
    epoch.seal().unwrap();
}

#[test]
fn failed_or_abandoned_native_epoch_never_reopens_memory() {
    for abandon in [false, true] {
        let m = Memory::with_backend(4096, Backend::Host);
        let b = m.allocate(4096).unwrap();
        let a = NEXT.fetch_add(0x100000, Ordering::Relaxed);
        let mapping = m
            .map(
                ByteRange::new(GuestVa(a), 4096).unwrap(),
                b,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let snapshot = Arc::new(m.snapshot_mappings(2).unwrap());
        let mut epoch = m.begin_cpu_epoch(&snapshot).unwrap();
        epoch.enable_native().unwrap();
        if abandon {
            drop(epoch);
        } else {
            std::mem::forget(epoch);
        }
        assert!(m.try_lease(mapping).is_err());
        assert!(m.shutdown().is_err());
    }
}

#[test]
fn native_workers_join_before_seal_and_shutdown_cannot_release_their_bytes() {
    let m = Memory::with_backend(4096, Backend::Host);
    let b = m.allocate(4096).unwrap();
    let a = NEXT.fetch_add(0x100000, Ordering::Relaxed);
    let mapping = m
        .map(
            ByteRange::new(GuestVa(a), 4096).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let snapshot = Arc::new(m.snapshot_mappings(2).unwrap());
    let mut epoch = m.begin_cpu_epoch(&snapshot).unwrap();
    epoch.enable_native().unwrap();
    // SAFETY: disjoint eight-byte stores, no Rust references into guest bytes,
    // both scoped workers are joined before callback return (also on panic).
    unsafe {
        epoch.native_space().unwrap().with_pointers(|p| {
            let address = p.pointer(a as usize, 16, true).unwrap() as usize;
            std::thread::scope(|scope| {
                let (send, recv) = std::sync::mpsc::channel();
                let worker = scope.spawn(move || {
                    recv.recv().unwrap();
                    (address as *mut u64).write(17);
                });
                assert!(m.try_lease(mapping).is_err());
                assert!(m.shutdown().is_err());
                (address as *mut u64).add(1).write(23);
                send.send(()).unwrap();
                worker.join().unwrap();
            });
        })
    }
    .unwrap();
    assert_eq!(epoch.seal().unwrap().len(), 1);
    // Session shutdown remains terminal, even after the writers joined.
    assert_eq!(m.read_exact(GuestVa(a), &mut [0; 16]), Err(Error::Shutdown));
}

#[cfg(feature = "fault-injection")]
#[test]
fn native_failures_are_terminal_and_preserve_the_primary_diagnostic() {
    for boundary in ["native_map", "native_protect", "seal"] {
        for nth in 1..=2 {
            let m = Memory::with_backend(4096, Backend::Host);
            let b = m.allocate(4096).unwrap();
            let a = NEXT.fetch_add(0x100000, Ordering::Relaxed);
            m.map(
                ByteRange::new(GuestVa(a), 4096).unwrap(),
                b,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
            m.map(
                ByteRange::new(GuestVa(a + 65536), 4096).unwrap(),
                b,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
            let snapshot = Arc::new(m.snapshot_mappings(2).unwrap());
            let mut epoch = m.begin_cpu_epoch(&snapshot).unwrap();
            if boundary == "seal" {
                epoch.enable_native().unwrap();
                let (result, report) =
                    nw_host::fault_injection::with_fault("native_protect", nth, || {
                        epoch.seal_retaining_native()
                    });
                assert!(report.matched_calls >= nth);
                assert!(result.is_err());
            } else {
                let (result, report) =
                    nw_host::fault_injection::with_fault(boundary, nth, || epoch.enable_native());
                assert!(report.matched_calls >= nth);
                assert!(result.is_err());
                assert_eq!(epoch.read(GuestVa(a), &mut [0]), Err(Error::Shutdown));
            }
            assert!(m.take_native_failure().is_some(), "{boundary}");
            assert_eq!(m.read_exact(GuestVa(a), &mut [0]), Err(Error::Shutdown));
        }
    }
}
