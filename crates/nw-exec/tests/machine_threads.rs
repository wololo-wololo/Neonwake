use nw_exec::{
    Error,
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator},
    machine::Machine,
    thread::GuestThread,
    tls::{
        Arg, EntryKind, EntryRequest, PoolConfig, StaticTlsPlan, ThreadPool, TlsCaps, TlsLayout,
    },
};
use nw_loader::container::{dynamic::Tls, sparse::LAYOUT_PAGE};
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(0x0000_0050_0000_0000);
struct Setup {
    memory: Memory,
    machine: Machine,
    coordinator: Coordinator<CheckedCanonicalPort>,
    pool: Arc<Mutex<ThreadPool>>,
    pc: GuestVa,
}
fn pool(memory: &Memory, base: u64, slots: usize) -> Arc<Mutex<ThreadPool>> {
    let tls = Tls {
        address: 0,
        initialized_bytes: 8,
        memory_bytes: 8,
        alignment: 16,
    };
    let plan = StaticTlsPlan::new(&[&tls], TlsLayout::FREEBSD_AMD64, TlsCaps::MAX).unwrap();
    Arc::new(Mutex::new(
        ThreadPool::new(
            memory,
            plan,
            &[&42u64.to_le_bytes()],
            PoolConfig {
                base: GuestVa(base),
                slots,
                stack_bytes: LAYOUT_PAGE,
                guard_bytes: LAYOUT_PAGE,
            },
        )
        .unwrap(),
    ))
}
fn setup(bytes: &[u8], native: bool, slots: usize) -> Setup {
    let base = NEXT.fetch_add(0x1000000, Ordering::Relaxed);
    let memory = Memory::with_backend(
        1 << 20,
        if native {
            Backend::Host
        } else {
            Backend::Model
        },
    );
    let backing = memory.allocate(LAYOUT_PAGE as usize).unwrap();
    let map = memory
        .map(
            ByteRange::new(GuestVa(base), LAYOUT_PAGE).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    memory.write_exact(GuestVa(base), bytes).unwrap();
    memory.protect(map, Protection::Read).unwrap();
    let pool = pool(&memory, base + 0x10000, slots);
    let machine = Machine::from_ranges(
        &memory,
        &[ByteRange::new(GuestVa(base), bytes.len() as u64).unwrap()],
        &[],
    )
    .unwrap();
    let coordinator = Coordinator::start(
        if native {
            CheckedCanonicalPort::native(memory.clone())
        } else {
            CheckedCanonicalPort::new(memory.clone())
        },
        if native {
            AddressMode::ExactNative
        } else {
            AddressMode::CheckedTranslated
        },
    )
    .unwrap();
    Setup {
        memory,
        machine,
        coordinator,
        pool,
        pc: GuestVa(base),
    }
}
fn request(pc: GuestVa) -> EntryRequest<'static> {
    EntryRequest {
        target: pc,
        kind: EntryKind::Call,
        args: [Arg::Value(0); 6],
        block: None,
    }
}
fn close(s: &Setup) {
    let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
    let sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
    s.coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(s.pool.lock().unwrap().running(), 0);
    s.pool.lock().unwrap().close().unwrap();
}
#[test]
fn pooled_canonical_threads_read_tls_and_use_real_stack_bytes() {
    // Read the independently specified TLS word at TP-16, use a variable guest
    // frame, and return 43. The expected bytes do not use executor arithmetic.
    let code = [
        0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89,
        0x04, 0x24, 0x48, 0x8b, 0x04, 0x24, 0x48, 0x83, 0xc0, 0x01, 0x48, 0x83, 0xc4, 0x28, 0xc3,
    ];
    for native in [false, true] {
        let s = setup(&code, native, 2);
        let a = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 11).unwrap();
        let b = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 12).unwrap();
        let at = a.entry().rsp.0 - 40;
        assert_ne!(a.tp(), b.tp());
        assert_eq!(s.pool.lock().unwrap().running(), 2);
        assert_eq!(a.run_machine(&s.machine, 100).result, Ok(43));
        let out = b.run_machine(&s.machine, 100);
        assert_eq!((out.tag, out.result), (12, Ok(43)));
        close(&s);
        // Pool cleanup unmapped the stack; reaching closure without lost
        // participants or retained slots is part of the oracle.
        assert!(s.memory.read_exact(GuestVa(at), &mut [0; 8]).is_err());
    }
}
#[test]
fn reserved_machine_threads_and_terminal_errors_release_slots() {
    for native in [false, true] {
        for (code, expected) in [
            (&[0xc3][..], Ok(0)),
            (&[0xeb, 0xfe][..], Err(Error::Limit)),
            (&[0x0f, 0x0b][..], Err(Error::UnsupportedInstruction)),
        ] {
            let s = setup(code, native, 1);
            let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
            let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
            let t = GuestThread::start_reserved(
                &s.coordinator,
                &mut sealed,
                &s.pool,
                &request(s.pc),
                7,
            )
            .unwrap();
            s.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
            let result = t.run_machine(&s.machine, 12).result;
            if expected == Err(Error::UnsupportedInstruction) {
                assert!(result.is_err());
            } else {
                assert_eq!(result, expected);
            }
            close(&s);
        }
        let s = setup(&[0xc3], native, 1);
        let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
        s.coordinator.cancel();
        assert_eq!(t.run_machine(&s.machine, 10).result, Err(Error::Cancelled));
        assert_eq!(s.pool.lock().unwrap().running(), 0);
    }
}

#[test]
fn foreign_pool_and_machine_are_rejected_without_leaking_a_slot() {
    let a = setup(&[0xc3], false, 1);
    let b = setup(&[0xc3], false, 1);
    assert!(matches!(
        GuestThread::start(&a.coordinator, &b.pool, &request(a.pc), 0),
        Err(Error::StaleCapability)
    ));
    assert_eq!(b.pool.lock().unwrap().running(), 0);
    let t = GuestThread::start(&a.coordinator, &a.pool, &request(a.pc), 0).unwrap();
    assert_eq!(
        t.run_machine(&b.machine, 10).result,
        Err(Error::StaleCapability)
    );
    close(&a);
    close(&b);
}
