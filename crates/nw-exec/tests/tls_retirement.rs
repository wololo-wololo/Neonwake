#![cfg(all(windows, target_arch = "x86_64"))]
use nw_exec::{Error, Runtime, audit, fixture};
use nw_memory::{ByteRange, GuestVa, Protection};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn pinned_worker_tls_is_retained_and_close_can_be_retried() {
    for workers in [1, 8, 64] {
        let (program, functions) = fixture::load(&[
            fixture::service_function(fixture::TEXT),
            vec![0xb8, 42, 0, 0, 0, 0xc3],
        ])
        .unwrap();
        let memory = program.memory();
        let baseline = memory.stats().unwrap();
        let mut runtime = Runtime::new(audit(&program, &functions).unwrap()).unwrap();
        let snapshot = std::thread::scope(|scope| {
            let cancel = Cancel(Arc::new(AtomicBool::new(false)));
            let mut held = Vec::new();
            for _ in 0..workers {
                let runtime = &runtime;
                let entry = functions[0].address;
                let flag = cancel.0.clone();
                held.push(scope.spawn(move || runtime.run(entry, [6, 0, 0, 0, 0, 0], &[], flag)));
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while runtime.import_calls() < workers as u64 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            let snapshot = memory.snapshot_mappings(1024).unwrap();
            cancel.0.store(true, Ordering::Release);
            for worker in held {
                assert_eq!(
                    worker.join().unwrap(),
                    Err(Error::Memory(nw_memory::Error::Busy))
                );
            }
            snapshot
        });
        let pending = memory.stats().unwrap();
        assert_eq!(pending.backings, baseline.backings + workers);
        assert_eq!(pending.mappings, baseline.mappings + workers);
        assert_eq!(pending.logical_bytes, baseline.logical_bytes + workers * 64);
        assert_eq!(runtime.close(), Err(Error::Memory(nw_memory::Error::Busy)));
        assert_eq!(
            runtime.run(
                functions[1].address,
                [0; 6],
                &[],
                Arc::new(AtomicBool::new(false))
            ),
            Err(Error::Memory(nw_memory::Error::Busy))
        );
        assert_eq!(memory.stats().unwrap(), pending);
        drop(snapshot);
        runtime.collect_tls().unwrap();
        assert_eq!(memory.stats().unwrap(), baseline);
        assert_eq!(
            runtime.run(
                functions[1].address,
                [0; 6],
                &[],
                Arc::new(AtomicBool::new(false))
            ),
            Ok(42)
        );
        runtime.close().unwrap();
        runtime.close().unwrap();
        assert_eq!(
            runtime.run(
                functions[1].address,
                [0; 6],
                &[],
                Arc::new(AtomicBool::new(false))
            ),
            Err(Error::Closed)
        );
        memory.write_exact(GuestVa(fixture::GOT), &[0]).unwrap();
    }
}

#[test]
fn tls_backing_retirement_survives_unmap_before_a_busy_free() {
    let (program, functions) = fixture::load(&[fixture::service_function(fixture::TEXT)]).unwrap();
    let memory = program.memory();
    let baseline = memory.stats().unwrap();
    let mut runtime = Runtime::new(audit(&program, &functions).unwrap()).unwrap();
    let alias = std::thread::scope(|scope| {
        let cancel = Cancel(Arc::new(AtomicBool::new(false)));
        let r = &runtime;
        let flag = cancel.0.clone();
        let entry = functions[0].address;
        let worker = scope.spawn(move || r.run(entry, [6, 0, 0, 0, 0, 0], &[], flag));
        let deadline = Instant::now() + Duration::from_secs(10);
        while runtime.import_calls() == 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let snapshot = memory.snapshot_mappings(1024).unwrap();
        let tls = snapshot
            .entries()
            .iter()
            .find(|e| {
                e.mapping.range().start().0 >= 0x60000000
                    && e.mapping.range().start().0 < 0x70000000
            })
            .unwrap()
            .backing;
        drop(snapshot);
        let alias = memory
            .map(
                ByteRange::new(GuestVa(0x50000000), 64).unwrap(),
                tls,
                0,
                Protection::Read,
            )
            .unwrap();
        cancel.0.store(true, Ordering::Release);
        assert_eq!(
            worker.join().unwrap(),
            Err(Error::Memory(nw_memory::Error::BackingInUse))
        );
        alias
    });
    assert_eq!(memory.stats().unwrap().mappings, baseline.mappings + 1);
    assert_eq!(
        runtime.close(),
        Err(Error::Memory(nw_memory::Error::BackingInUse))
    );
    memory.unmap(alias).unwrap();
    runtime.close().unwrap();
    assert_eq!(memory.stats().unwrap(), baseline);
}
