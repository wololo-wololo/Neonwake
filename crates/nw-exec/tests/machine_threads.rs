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

#[path = "machine_threads/companion_startup.rs"]
mod companion_startup;
#[path = "machine_threads/initial_abi.rs"]
mod initial_abi;
#[path = "machine_threads/preinit_ownership.rs"]
mod preinit_ownership;

struct CancelOnPanic<'a>(&'a Coordinator<CheckedCanonicalPort>);
impl Drop for CancelOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
        }
    }
}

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
    setup_imports(bytes, native, slots, &[])
}
fn setup_imports(
    bytes: &[u8],
    native: bool,
    slots: usize,
    imports: &[(GuestVa, nw_exec::coordinator::ImportId)],
) -> Setup {
    setup_before_start(bytes, native, slots, imports, |_, _| {})
}
fn setup_before_start(
    bytes: &[u8],
    native: bool,
    slots: usize,
    imports: &[(GuestVa, nw_exec::coordinator::ImportId)],
    prepare: impl FnOnce(&Memory, GuestVa),
) -> Setup {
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
    prepare(&memory, GuestVa(base));
    let pool = pool(&memory, base + 0x10000, slots);
    let machine = Machine::from_ranges(
        &memory,
        &[ByteRange::new(GuestVa(base), bytes.len() as u64).unwrap()],
        imports,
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

/// The same authored registers, unchecked, for every module position a
/// test plans (at most 64).
fn every(args: [u64; 6]) -> Vec<Option<nw_exec::init::CallerProfile>> {
    vec![Some(nw_exec::init::CallerProfile::unchecked(args)); 64]
}
fn make_lifecycle(s: &Setup, offsets: &[u64]) -> nw_exec::init::Lifecycle {
    use nw_exec::init::{InitCaps, InitModule, Lifecycle};
    use nw_loader::container::{
        dynamic::Initialization,
        sparse::{ModulePlacement, Role},
    };
    let records: Vec<_> = offsets
        .iter()
        .map(|&offset| {
            vec![Initialization {
                tag: 12,
                address: s.pc.0 + offset,
                values: vec![],
            }]
        })
        .collect();
    let needed: Vec<_> = (0..offsets.len())
        .map(|i| {
            if i + 1 < offsets.len() {
                vec![i + 1]
            } else {
                vec![]
            }
        })
        .collect();
    let modules: Vec<_> = records
        .iter()
        .enumerate()
        .map(|(i, records)| InitModule {
            placement: ModulePlacement {
                ordinal: i,
                role: if i == 0 { Role::Main } else { Role::Shared },
                bias: 0,
            },
            needed: &needed[i],
            records,
        })
        .collect();
    Lifecycle::new(&modules, &s.memory, InitCaps::MAX, |_| true).unwrap()
}
#[test]
fn initializers_share_tls_and_keep_the_original_argument_storage() {
    use nw_exec::tls::ArgBlock;
    let mut code = vec![0x90; 128];
    let main = [
        0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 0x48, 0x8b, 0x0f, 0x0f, 0xb6, 0x11,
        0x48, 0x01, 0xd0, 0xc3,
    ];
    code[..main.len()].copy_from_slice(&main);
    // Constructor changes argv[0][0] and increments TLS. Main must see both.
    let ctor = [
        0x48, 0x8b, 0x07, 0xc6, 0x00, 0x5a, 0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff,
        0x01, 0xc3,
    ];
    code[64..64 + ctor.len()].copy_from_slice(&ctor);
    code[96..96 + ctor.len()].copy_from_slice(&ctor);
    for native in [false, true] {
        let s = setup(&code, native, 1);
        let mut lifecycle = make_lifecycle(&s, &[64, 96]);
        let req = EntryRequest {
            target: s.pc,
            kind: EntryKind::Call,
            args: [
                Arg::Argv,
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            block: Some(ArgBlock {
                argv: &[b"a"],
                envp: &[],
                auxv: &[],
            }),
        };
        let t = GuestThread::start(&s.coordinator, &s.pool, &req, 4).unwrap();
        let args = t.entry().args;
        let out = t
            .run_initialized(&s.machine, &mut lifecycle, &every(args), 100)
            .unwrap();
        assert_eq!(out.result, Ok(44 + u64::from(b'Z')));
        assert_eq!(lifecycle.state(), nw_exec::init::State::Initialized);
        assert_eq!(lifecycle.completed(), [1, 0]);
        close(&s);
    }
}
#[test]
fn shared_budget_and_bad_constructor_prevent_process_entry() {
    use nw_exec::init::{Error as InitError, State};
    for native in [false, true] {
        let s = setup(&[0xc3, 0xc3], native, 1);
        let mut lifecycle = make_lifecycle(&s, &[0, 1]);
        let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
        assert!(
            matches!(t.run_initialized(&s.machine,&mut lifecycle,&every([0;6]),4),Err(InitError::Failed(f)) if f.error==Error::Limit)
        );
        assert_eq!(lifecycle.completed(), [1]);
        assert!(matches!(lifecycle.state(), State::InitFailed(_)));
        close(&s);
        let s = setup(&[0xc3], native, 1);
        let mut lifecycle = make_lifecycle(&s, &[1]); // caller's permissive admission is not enough
        let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
        assert!(matches!(
            t.run_initialized(&s.machine, &mut lifecycle, &every([0; 6]), 100),
            Err(InitError::Unadmitted(_))
        ));
        assert_eq!(lifecycle.state(), State::InitAborted);
        close(&s);
    }
}
#[test]
fn constructor_return_is_not_thread_exit_and_explicit_exit_is_not_success() {
    use nw_exec::coordinator::{Call, ImportId, Reply};
    const IMPORT: GuestVa = GuestVa(0x100000);
    let mut code = vec![0x90; 64];
    code[..6].copy_from_slice(&[0xb8, 43, 0, 0, 0, 0xc3]);
    let mut ctor = vec![0x48, 0xb8];
    ctor.extend_from_slice(&IMPORT.0.to_le_bytes());
    ctor.extend_from_slice(&[0xff, 0xd0, 0xc3]);
    code[32..32 + ctor.len()].copy_from_slice(&ctor);
    for native in [false, true] {
        for explicit_exit in [false, true] {
            let s = setup_imports(&code, native, 1, &[(IMPORT, ImportId(1))]);
            let mut life = make_lifecycle(&s, &[32]);
            let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
            std::thread::scope(|scope| {
                let _cancel_on_panic = CancelOnPanic(&s.coordinator);
                let worker =
                    scope.spawn(|| t.run_initialized(&s.machine, &mut life, &every([0; 6]), 100));
                s.coordinator
                    .wait_for_request(Duration::from_secs(3))
                    .unwrap();
                let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
                let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
                let (id, call) = sealed.calls().next().unwrap();
                assert!(matches!(call, Call::Import(_)));
                s.coordinator.call_at_exit(&sealed, id).unwrap();
                let reply = if explicit_exit {
                    Reply::Exit { value: 0 }
                } else {
                    Reply::Return { rax: 7, rdx: 0 }
                };
                s.coordinator.respond(&mut sealed, id, reply).unwrap();
                s.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
                if !explicit_exit {
                    s.coordinator
                        .wait_for_request(Duration::from_secs(3))
                        .unwrap();
                    let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
                    let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
                    let (id, call) = sealed.calls().next().unwrap();
                    assert_eq!(call, Call::Exiting { value: 43 });
                    s.coordinator
                        .respond(&mut sealed, id, Reply::Exit { value: 43 })
                        .unwrap();
                    s.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
                }
                let out = worker.join().unwrap();
                if explicit_exit {
                    assert!(
                        matches!(out,Err(nw_exec::init::Error::Failed(f)) if f.error==Error::Exited)
                    );
                } else {
                    assert_eq!(out.unwrap().result, Ok(43));
                }
            });
            close(&s);
        }
    }
}

#[test]
fn actual_constructor_work_and_shared_budget_scale_at_three_sizes() {
    let mut code = vec![0x90; 64];
    let main = [0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 0xc3];
    code[..main.len()].copy_from_slice(&main);
    let ctor = [
        0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 1, 0xc3,
    ];
    code[32..32 + ctor.len()].copy_from_slice(&ctor);
    for native in [false, true] {
        for count in [1usize, 8, 64] {
            for short in [false, true] {
                let s = setup(&code, native, 1);
                let mut life = make_lifecycle(&s, &vec![32; count]);
                let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
                // Each ctor: one setup, ADD, RET, return detection. Entry:
                // MOV, RET, return detection. These are independently counted.
                let budget = 4 * count as u64 + 3 - u64::from(short);
                let started = std::time::Instant::now();
                let result = t
                    .run_initialized_reported(&s.machine, &mut life, &every([0; 6]), budget)
                    .unwrap()
                    .result;
                if short {
                    let failure = result.unwrap_err();
                    assert_eq!(failure.error, Error::Limit);
                    assert_eq!(failure.phase, nw_exec::machine::Phase::Budget);
                    assert_eq!((failure.steps, failure.budget_used), (2, 2));
                } else {
                    let summary = result.unwrap();
                    assert_eq!(summary.value, 42 + count as u64);
                    assert_eq!(summary.steps, 2 * count as u64 + 2);
                    assert_eq!(summary.budget_used, budget);
                }
                assert_eq!(life.completed().len(), count);
                eprintln!(
                    "initializer-cost native={native} calls={count} budget={budget} short={short} micros={}",
                    started.elapsed().as_micros()
                );
                close(&s);
            }
        }
    }
}

#[test]
fn constructor_faults_preserve_prefix_and_never_execute_main() {
    use nw_exec::init::{Error as InitError, State};
    for native in [false, true] {
        for (bad, expected) in [
            (
                &[0xc2, 8, 0][..],
                Error::Tls(nw_exec::tls::Error::UnbalancedReturn),
            ),
            (&[0x0f, 0x0b][..], Error::UnsupportedInstruction),
            (&[0xeb, 0xfe][..], Error::Limit),
        ] {
            let mut code = vec![0x90; 64];
            // In this independent one-module TLS layout errno is TP+48.
            // Only main would set it to99; failed constructors must not reach it.
            code[..14]
                .copy_from_slice(&[0x64, 0x48, 0xc7, 0x04, 0x25, 48, 0, 0, 0, 99, 0, 0, 0, 0xc3]);
            code[32..32 + bad.len()].copy_from_slice(bad);
            code[48] = 0xc3;
            let s = setup(&code, native, 1);
            let mut life = make_lifecycle(&s, &[32, 48]);
            let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 1).unwrap();
            assert_eq!(t.errno().0 - t.tp().0, 48);
            let errno = t.errno();
            let result = t.run_initialized(&s.machine, &mut life, &every([0; 6]), 20);
            assert!(
                matches!(result,Err(InitError::Failed(f)) if f.error==expected && f.call.module==0),
                "{result:?}"
            );
            assert_eq!(life.completed(), [1]);
            assert!(matches!(life.state(), State::InitFailed(_)));
            assert_eq!(s.pool.lock().unwrap().running(), 0);
            let mut sealed = s
                .coordinator
                .seal(s.coordinator.quiesce(Duration::from_secs(3)).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            let mut bytes = [0; 8];
            s.coordinator
                .service(&mut sealed, |access| access.read(errno, &mut bytes))
                .unwrap();
            assert_eq!(bytes, [0; 8]);
            s.coordinator.close(sealed).map_err(|e| e.1).unwrap();
            s.pool.lock().unwrap().close().unwrap();
        }
    }
}

#[test]
fn external_lifecycle_progress_cannot_skip_calls_on_the_owned_thread() {
    let s = setup(&[0xc3, 0xc3, 0xc3], false, 1);
    let mut life = make_lifecycle(&s, &[1, 2]);
    assert!(life.begin_init().unwrap().is_some());
    life.finish(Ok(())).unwrap(); // This is bookkeeping, not a call on our thread.
    let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
    assert!(matches!(
        t.run_initialized(&s.machine, &mut life, &every([0; 6]), 100),
        Err(nw_exec::init::Error::Order)
    ));
    close(&s);
}

#[test]
fn entry_owned_main_initializes_once_after_dependencies() {
    use nw_exec::init::{InitCaps, InitModule, Lifecycle, MainOwner};
    use nw_loader::container::{
        dynamic::Initialization,
        sparse::{ModulePlacement, Role},
    };
    // Authored entry: align stack, call its own initializer, then return TLS.
    let entry = [
        0x48, 0x83, 0xec, 8, 0xe8, 55, 0, 0, 0, 0x48, 0x83, 0xc4, 8, 0x64, 0x48, 0x8b, 0x04, 0x25,
        0xf0, 0xff, 0xff, 0xff, 0xc3,
    ];
    let increment = |amount| {
        [
            0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, amount, 0xc3,
        ]
    };
    for native in [false, true] {
        for failure in [false, true] {
            let mut code = vec![0x90; 112];
            code[..entry.len()].copy_from_slice(&entry);
            code[32..43].copy_from_slice(&increment(10));
            code[64..75].copy_from_slice(&increment(1));
            code[96..98].copy_from_slice(&[0x0f, 0x0b]); // Never loader-owned fini.
            if failure {
                code[32..34].copy_from_slice(&[0x0f, 0x0b]);
            }
            let s = setup(&code, native, 1);
            let main = [
                Initialization {
                    tag: 12,
                    address: 64,
                    values: vec![],
                },
                Initialization {
                    tag: 13,
                    address: 96,
                    values: vec![],
                },
            ];
            let dependency = [Initialization {
                tag: 12,
                address: 32,
                values: vec![],
            }];
            let modules = [
                InitModule {
                    placement: ModulePlacement {
                        ordinal: 0,
                        role: Role::Main,
                        bias: s.pc.0,
                    },
                    needed: &[1],
                    records: &main,
                },
                InitModule {
                    placement: ModulePlacement {
                        ordinal: 1,
                        role: Role::Shared,
                        bias: s.pc.0,
                    },
                    needed: &[],
                    records: &dependency,
                },
            ];
            let mut life = Lifecycle::with_main_owner(
                &modules,
                &s.memory,
                InitCaps::MAX,
                MainOwner::EntryOwnsInitFini,
                |_| true,
            )
            .unwrap();
            assert!(life.fini_calls().is_empty());
            let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
            let tls = GuestVa(t.entry().tp.0 - 16);
            let result = t.run_initialized(&s.machine, &mut life, &every([0; 6]), 100);
            if failure {
                assert!(matches!(result, Err(nw_exec::init::Error::Failed(_))));
                assert!(life.completed().is_empty());
            } else {
                assert_eq!(result.unwrap().result, Ok(53)); // 42 + dependency 10 + main 1.
                assert_eq!(life.completed(), [1]);
            }
            let mut sealed = s
                .coordinator
                .seal(s.coordinator.quiesce(Duration::from_secs(3)).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            let mut bytes = [0; 8];
            s.coordinator
                .service(&mut sealed, |access| access.read(tls, &mut bytes))
                .unwrap();
            assert_eq!(u64::from_le_bytes(bytes), if failure { 42 } else { 53 });
            s.coordinator.close(sealed).map_err(|e| e.1).unwrap();
            s.pool.lock().unwrap().close().unwrap();
        }
    }
}

#[test]
fn independent_report_constructor_failure_keeps_completed_prefix_and_local_counters() {
    use nw_exec::{
        init::{self, State},
        machine::Phase,
    };
    let mut code = vec![0x90; 160];
    let add = |value| {
        [
            0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, value, 0xc3,
        ]
    };
    code[..11].copy_from_slice(&add(100));
    code[64..75].copy_from_slice(&add(1));
    code[96..99].copy_from_slice(&[0x90, 0x0f, 0x0b]);
    code[128..139].copy_from_slice(&add(10));
    for native in [false, true] {
        let s = setup(&code, native, 1);
        let mut life = make_lifecycle(&s, &[128, 96, 64]);
        let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
        let tp = t.entry().tp;
        let failure = t
            .run_initialized_reported(&s.machine, &mut life, &every([0; 6]), 100)
            .unwrap_err();
        assert!(
            matches!(failure.error,init::Error::Failed(f) if f.call.module==1 && f.call.target==GuestVa(s.pc.0+96) && f.error==Error::UnsupportedInstruction)
        );
        let execution = failure.execution.unwrap();
        assert_eq!(
            (
                execution.phase,
                execution.pc,
                execution.steps,
                execution.budget_used
            ),
            (Phase::Decode, GuestVa(s.pc.0 + 97), 1, 2)
        );
        assert_eq!(life.completed(), [2]);
        assert!(matches!(life.state(), State::InitFailed(_)));
        let mut bytes = [0; 8];
        let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
        let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
        s.coordinator
            .service(&mut sealed, |access| {
                access.read(GuestVa(tp.0 - 16), &mut bytes)
            })
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 43);
        s.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        close(&s);
    }
}
