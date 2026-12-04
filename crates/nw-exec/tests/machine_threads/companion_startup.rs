use super::*;
use nw_exec::init::{InitCaps, InitModule, Lifecycle, MainOwner, Ownership, Phase, State};
use nw_loader::container::{
    dynamic::Initialization,
    sparse::{ModulePlacement, Role},
};

#[test]
fn empty_shared_preinit_does_not_prevent_actual_companion_startup() {
    let mut code = vec![0x90; 64];
    let entry = [0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 0xc3];
    code[..entry.len()].copy_from_slice(&entry);
    let init = [
        0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 1, 0xc3,
    ];
    code[32..32 + init.len()].copy_from_slice(&init);
    for native in [false, true] {
        let s = setup(&code, native, 1);
        let records = [
            Initialization {
                tag: 12,
                address: s.pc.0 + 32,
                values: vec![],
            },
            Initialization {
                tag: 32,
                address: u64::MAX,
                values: vec![],
            },
        ];
        let modules = [
            InitModule {
                placement: ModulePlacement {
                    ordinal: 0,
                    role: Role::Main,
                    bias: 0,
                },
                needed: &[1],
                records: &[],
            },
            InitModule {
                placement: ModulePlacement {
                    ordinal: 1,
                    role: Role::Shared,
                    bias: 0,
                },
                needed: &[],
                records: &records,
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
        assert!(life.shared_preinit().is_empty());
        let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
        assert_eq!(
            t.run_initialized(&s.machine, &mut life, &every([0; 6]), 100)
                .unwrap()
                .result,
            Ok(43)
        );
        assert_eq!(life.completed(), [1]);
        close(&s);
    }
}

#[test]
fn shared_crt_executes_its_delegated_preinit_once() {
    let mut code = vec![0x90; 128];
    // Main reads the TLS effect. Preinit increments it; DT_INIT calls the
    // relocated slot through the supplied canonical pointer, then returns.
    let entry = [
        0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 10, 0x64, 0x48, 0x8b, 0x04, 0x25,
        0xf0, 0xff, 0xff, 0xff, 0xc3,
    ];
    code[..entry.len()].copy_from_slice(&entry);
    let init = [0x48, 0x83, 0xec, 8, 0xff, 0x17, 0x48, 0x83, 0xc4, 8, 0xc3];
    code[32..32 + init.len()].copy_from_slice(&init);
    let preinit = [
        0x64, 0x48, 0x83, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 1, 0xc3,
    ];
    code[64..64 + preinit.len()].copy_from_slice(&preinit);
    for native in [false, true] {
        // 0: success, 1: fault inside preinit, 2: unreadable delegated slot.
        for fault in [0, 1, 2] {
            let mut bytes = code.clone();
            if fault == 1 {
                bytes[64..66].copy_from_slice(&[0x0f, 0x0b]);
            }
            let s = setup_before_start(&bytes, native, 1, &[], |memory, pc| {
                if fault == 2 {
                    return;
                }
                let array = GuestVa(pc.0 + 0x8000);
                let storage = memory.allocate(LAYOUT_PAGE as usize).unwrap();
                memory
                    .map(
                        ByteRange::new(array, LAYOUT_PAGE).unwrap(),
                        storage,
                        0,
                        Protection::ReadWrite,
                    )
                    .unwrap();
                memory
                    .write_exact(array, &(pc.0 + 64).to_le_bytes())
                    .unwrap();
            });
            let array = GuestVa(s.pc.0 + 0x8000);
            let records = [
                Initialization {
                    tag: 12,
                    address: s.pc.0 + 32,
                    values: vec![],
                },
                Initialization {
                    tag: 32,
                    address: array.0,
                    values: vec![0],
                },
            ];
            let modules = [
                InitModule {
                    placement: ModulePlacement {
                        ordinal: 0,
                        role: Role::Main,
                        bias: 0,
                    },
                    needed: &[1],
                    records: &[],
                },
                InitModule {
                    placement: ModulePlacement {
                        ordinal: 1,
                        role: Role::Shared,
                        bias: 0,
                    },
                    needed: &[],
                    records: &records,
                },
            ];
            let mut life = Lifecycle::with_ownership(
                &modules,
                &s.memory,
                InitCaps::MAX,
                Ownership {
                    main: MainOwner::EntryOwnsInitFini,
                    shared_preinit: &[1],
                },
                |_| true,
            )
            .unwrap();
            assert_eq!(life.init_calls().len(), 1);
            assert_eq!(life.init_calls()[0].phase, Phase::Init);
            let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
            let tls = GuestVa(t.tp().0 - 16);
            let result =
                t.run_initialized(&s.machine, &mut life, &every([array.0, 0, 0, 0, 0, 0]), 100);
            if fault != 0 {
                assert!(matches!(result, Err(nw_exec::init::Error::Failed(_))));
                assert!(matches!(life.state(), State::InitFailed(_)));
                assert!(life.completed().is_empty());
            } else {
                assert_eq!(result.unwrap().result, Ok(53));
                assert_eq!(life.completed(), [1]);
            }
            let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
            let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
            let mut observed = [0; 8];
            s.coordinator
                .service(&mut sealed, |access| access.read(tls, &mut observed))
                .unwrap();
            assert_eq!(
                u64::from_le_bytes(observed),
                if fault != 0 { 42 } else { 53 }
            );
            s.coordinator.close(sealed).map_err(|e| e.1).unwrap();
            assert_eq!(s.pool.lock().unwrap().running(), 0);
            s.pool.lock().unwrap().close().unwrap();
        }
    }
}
