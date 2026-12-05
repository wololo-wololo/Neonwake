#![cfg(all(windows, target_arch = "x86_64"))]
use nw_exec::Error;
use nw_exec::coordinator::{AddressMode, Coordinator, MemoryPort, ModelPort};
use nw_exec::thread::GuestThread;
use nw_exec::tls::{
    Arg, EntryKind, EntryRequest, PoolConfig, StaticTlsPlan, ThreadPool, TlsCaps, TlsLayout,
};
use nw_loader::container::dynamic::Tls;
use nw_memory::{Backend, GuestVa, Memory};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn pool(memory: &Memory, value: u64) -> Arc<Mutex<ThreadPool>> {
    let tls = Tls {
        address: 0,
        initialized_bytes: 8,
        memory_bytes: 64,
        alignment: 16,
    };
    let plan = StaticTlsPlan::new(&[&tls], TlsLayout::FREEBSD_AMD64, TlsCaps::MAX).unwrap();
    let config = PoolConfig {
        base: GuestVa(0x1000_0000),
        slots: 1,
        stack_bytes: 16 << 10,
        guard_bytes: 16 << 10,
    };
    Arc::new(Mutex::new(
        ThreadPool::new(memory, plan, &[&value.to_le_bytes()], config).unwrap(),
    ))
}

#[test]
fn affinity_native_runtime_refuses_and_retires_pool_and_participant() {
    use nw_exec::{Runtime, audit, coordinator::CpuTopology, fixture};
    let (program, functions) =
        fixture::load(&[fixture::import_frame(fixture::TEXT, fixture::GOT)]).unwrap();
    let runtime = Runtime::new(audit(&program, &functions).unwrap()).unwrap();
    for backend in [Backend::Model, Backend::Host] {
        let memory = Memory::with_backend(1 << 20, backend);
        let pool = pool(&memory, 42);
        let c = Coordinator::start_with_cpus(
            ModelPort::new(memory.clone()),
            AddressMode::CheckedTranslated,
            CpuTopology::new(1).unwrap(),
        )
        .unwrap();
        let request = EntryRequest {
            target: GuestVa(0xdead),
            kind: EntryKind::Call,
            args: [Arg::Value(0); 6],
            block: None,
        };
        // A missing function would fail later; profile admission must refuse first.
        // Repeat beyond the roster cap to prove refusal retires each participant.
        for _ in 0..65 {
            let guest = GuestThread::start(&c, &pool, &request, 7).unwrap();
            assert_eq!(guest.run(&runtime).result, Err(Error::UnsupportedProfile));
            assert_eq!(pool.lock().unwrap().running(), 0);
        }
        let sealed = c
            .seal(c.quiesce(Duration::from_secs(2)).unwrap())
            .map_err(|(_, e)| e)
            .unwrap();
        c.close(sealed).map_err(|(_, e)| e).unwrap();
        pool.lock().unwrap().close().unwrap();
        assert_eq!(memory.stats().unwrap().backings, 0);
        memory.shutdown().unwrap();
    }
}

#[test]
fn foreign_pool_rejects_before_writes_and_matching_memory_still_starts() {
    for backend in [Backend::Model, Backend::Host] {
        let a = Memory::with_backend(1 << 20, backend);
        let b = Memory::with_backend(1 << 20, backend);
        assert!(a.same_address_space(&a.clone()));
        assert!(!a.same_address_space(&b));
        let pa = pool(&a, 11);
        let pb = pool(&b, 22);
        let existing = pb.lock().unwrap().start().unwrap();
        let address = GuestVa(existing.tp().0 - 64);
        let coordinator =
            Coordinator::start(ModelPort::new(b.clone()), AddressMode::CheckedTranslated).unwrap();
        let request = EntryRequest {
            target: GuestVa(0x10000),
            kind: EntryKind::Call,
            args: [Arg::Value(0); 6],
            block: None,
        };
        for _ in 0..65 {
            assert!(matches!(
                GuestThread::start(&coordinator, &pa, &request, 0),
                Err(Error::StaleCapability)
            ));
        }
        assert_eq!(pa.lock().unwrap().running(), 0);
        assert_eq!(pb.lock().unwrap().running(), 1);
        let quiesced = coordinator.quiesce(Duration::from_secs(2)).unwrap();
        let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        let mut word = [0; 8];
        coordinator
            .service(&mut sealed, |access| access.read(address, &mut word))
            .unwrap();
        assert_eq!(u64::from_le_bytes(word), 22);
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        pb.lock().unwrap().exit(existing).unwrap();
        // The rejected starts consumed neither coordinator slots nor the pool.
        // A pool on a clone of the coordinator's Memory is still accepted.
        let guest = GuestThread::start(&coordinator, &pb, &request, 1).unwrap();
        assert_eq!(pb.lock().unwrap().running(), 1);
        drop(guest);
        assert_eq!(pb.lock().unwrap().running(), 0);
        let quiesced = coordinator.quiesce(Duration::from_secs(2)).unwrap();
        let sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
        pa.lock().unwrap().close().unwrap();
        pb.lock().unwrap().close().unwrap();
        assert_eq!(a.stats().unwrap().backings, 0);
        assert_eq!(b.stats().unwrap().backings, 0);
    }
}

#[test]
fn model_port_identity_uses_memory_ownership_not_address_layout() {
    let memory = Memory::with_backend(4096, Backend::Model);
    let port = ModelPort::new(memory.clone());
    assert_eq!(port.check_memory(&memory), Ok(()));
    assert_eq!(
        port.check_memory(&Memory::with_backend(4096, Backend::Model)),
        Err(Error::StaleCapability)
    );
}

#[test]
fn reserved_start_checks_pool_identity_before_reservation_and_service_writes() {
    for backend in [Backend::Model, Backend::Host] {
        let a = Memory::with_backend(1 << 20, backend);
        let b = Memory::with_backend(1 << 20, backend);
        let pa = pool(&a, 11);
        let pb = pool(&b, 22);
        let existing = pb.lock().unwrap().start().unwrap();
        let address = GuestVa(existing.tp().0 - 64);
        let coordinator =
            Coordinator::start(ModelPort::new(b.clone()), AddressMode::CheckedTranslated).unwrap();
        let request = EntryRequest {
            target: GuestVa(0x10000),
            kind: EntryKind::Call,
            args: [Arg::Value(0); 6],
            block: None,
        };
        let quiesced = coordinator.quiesce(Duration::from_secs(2)).unwrap();
        let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        for _ in 0..65 {
            assert!(matches!(
                GuestThread::start_reserved(&coordinator, &mut sealed, &pa, &request, 0),
                Err(Error::StaleCapability)
            ));
        }
        assert_eq!(pa.lock().unwrap().running(), 0);
        assert_eq!(pb.lock().unwrap().running(), 1);
        let mut word = [0; 8];
        coordinator
            .service(&mut sealed, |access| access.read(address, &mut word))
            .unwrap();
        assert_eq!(u64::from_le_bytes(word), 22);
        pb.lock().unwrap().exit(existing).unwrap();
        let guest =
            GuestThread::start_reserved(&coordinator, &mut sealed, &pb, &request, 1).unwrap();
        assert_eq!(pb.lock().unwrap().running(), 1);
        drop(guest);
        assert_eq!(pb.lock().unwrap().running(), 0);
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
        pa.lock().unwrap().close().unwrap();
        pb.lock().unwrap().close().unwrap();
        assert_eq!(a.stats().unwrap().backings, 0);
        assert_eq!(b.stats().unwrap().backings, 0);
    }
}
