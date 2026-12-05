use super::*;
use nw_exec::services::{
    DispatchError, StartupError,
    catalog::{Catalog, Coverage},
    modules::{Operation, Reason, Refusal, SystemModule, SystemModules},
    run_machine_session_reported,
};

/// Import ids follow this order (see `Setup::dispatcher`).
const SERVICES: [Service; 4] = [
    Service::SystemModuleLoad,
    Service::SystemModuleUnload,
    Service::ImageLoadStart,
    Service::ImageStopUnload,
];
const RESULTS: u64 = 0x100;
const UNTOUCHED: u64 = u64::from_le_bytes([0xa5; 8]);

/// A catalog covering the dispatcher's authored provider module, with one
/// singleton family per lifecycle service.
fn catalog() -> Catalog {
    const NIDS: [&[u8]; 4] = [
        b"service0000",
        b"service0001",
        b"service0002",
        b"service0003",
    ];
    let pairs: Vec<_> = SERVICES
        .iter()
        .zip(NIDS)
        .map(|(&service, nid)| {
            (
                ProviderKey {
                    module: b"service",
                    library: b"startup",
                    nid,
                    module_version: 1,
                    library_version: 1,
                },
                service,
            )
        })
        .collect();
    let providers: Vec<_> = pairs.iter().map(|&(k, s)| s.provider(k)).collect();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[COVERAGE],
        &[],
        &[],
        1 << 20,
    )
    .unwrap()
}
const COVERAGE: Coverage = Coverage {
    module: b"service",
    version: 1,
};

/// Calls `(import, first argument)` in order, saving each RAX, then writes a
/// continuation marker that only a completed sequence reaches.
fn program(calls: &[(u32, u64)]) -> impl FnMut(u64, u64, u64) -> Code + '_ {
    move |_, data, _| {
        let mut asm = Code::default();
        asm.begin();
        for (i, &(import, arg)) in calls.iter().enumerate() {
            asm.imm(7, arg);
            asm.call(import);
            asm.save_rax(data + RESULTS + 8 * i as u64);
        }
        asm.imm(0, 0x77);
        asm.save_rax(data);
        asm.end();
        asm
    }
}

fn dispatcher(s: &Setup, ids: &[u32]) -> Dispatcher {
    let mut d = s.dispatcher(&SERVICES, false);
    let catalog = catalog();
    let table: Vec<_> = ids
        .iter()
        .map(|&id| SystemModule {
            id,
            coverage: COVERAGE,
        })
        .collect();
    d.attach_system_modules(&catalog, SystemModules::new(&catalog, &table).unwrap())
        .unwrap();
    d
}

#[test]
fn qualified_activations_return_zero_and_balance() {
    for native in [false, true] {
        for count in [1u64, 8, 64] {
            let mut calls = vec![];
            calls.extend((0..count).map(|_| (0, 0x8000_0007)));
            calls.extend((0..count).map(|_| (1, 0x8000_0007)));
            let s = Setup::new(native, 1, SERVICES.len(), &[0xa5; 0x400], program(&calls));
            assert_eq!(s.run(dispatcher(&s, &[0x8000_0007]), RUN), Ok(0x77));
            s.done(None);
            for i in 0..2 * count {
                assert_eq!(s.word(RESULTS + 8 * i), 0);
            }
            assert_eq!(s.word(0), 0x77);
        }
    }
}

#[test]
fn the_identifier_is_the_low_32_bits() {
    // Bits above the declared width are undefined in System V and ignored.
    let s = Setup::new(
        false,
        1,
        SERVICES.len(),
        &[0xa5; 0x400],
        program(&[(0, 0xdead_0000_0000_0003), (1, 3)]),
    );
    assert_eq!(s.run(dispatcher(&s, &[3]), RUN), Ok(0x77));
    s.done(None);
}

/// `code` is the stop's stable report code, spelled out so a remapped
/// `Error::code` fails here.
fn refused(calls: &[(u32, u64)], ids: &[u32], expected: Refusal, code: &str, completed: u64) {
    for native in [false, true] {
        let s = Setup::new(native, 1, SERVICES.len(), &[0xa5; 0x400], program(calls));
        let failure = run_machine_session_reported(
            &s.machine,
            &s.coordinator,
            dispatcher(&s, ids),
            &s.pool,
            &s.entry(),
            RUN,
        )
        .unwrap_err();
        let error = Error::ModuleLifecycle(expected);
        assert_eq!(error.code(), code);
        assert_eq!(failure.cause, StartupError::Execution(error));
        // Keep the actual caller's import token and measured progress.
        let guest = failure.execution.unwrap();
        assert_ne!(guest.thread, 0);
        assert_eq!(guest.failure.error, error);
        assert_eq!(guest.failure.phase, nw_exec::machine::Phase::Import);
        assert_eq!(
            guest.failure.pc,
            GuestVa(u64::from(IMPORT + calls[completed as usize].0 * 16))
        );
        assert_eq!(guest.failure.steps, 4 + 5 * completed);
        assert_eq!(guest.failure.budget_used, 5 + 6 * completed);
        s.done(Some(error));
        // Calls before the stop completed; the stopped call and everything
        // after it never ran.
        for i in 0..completed {
            assert_eq!(s.word(RESULTS + 8 * i), 0);
        }
        assert_eq!(s.word(RESULTS + 8 * completed), UNTOUCHED);
        assert_eq!(s.word(0), UNTOUCHED);
    }
}

#[test]
fn undeclared_identifiers_stop_the_run() {
    refused(
        &[(0, 3), (0, 4)],
        &[3],
        Refusal {
            operation: Operation::SystemLoad,
            reason: Reason::Unqualified,
            id: 4,
        },
        "module-unqualified",
        1,
    );
    // With no table attached, nothing is qualified.
    let s = Setup::new(false, 1, SERVICES.len(), &[0xa5; 0x400], program(&[(0, 3)]));
    let error = Error::ModuleLifecycle(Refusal {
        operation: Operation::SystemLoad,
        reason: Reason::Unqualified,
        id: 3,
    });
    assert_eq!(s.run(s.dispatcher(&SERVICES, false), RUN), Err(error));
    s.done(Some(error));
}

#[test]
fn unbalanced_release_stops_instead_of_retiring() {
    refused(
        &[(0, 3), (1, 3), (1, 3)],
        &[3],
        Refusal {
            operation: Operation::SystemUnload,
            reason: Reason::Retirement,
            id: 3,
        },
        "module-retirement-refused",
        2,
    );
}

#[test]
fn image_lifecycle_stops_the_run() {
    for (import, operation) in [
        (2, Operation::ImageLoadStart),
        (3, Operation::ImageStopUnload),
    ] {
        refused(
            &[(0, 3), (import, 0x1234)],
            &[3],
            Refusal {
                operation,
                reason: Reason::ImageLifecycle,
                id: 0,
            },
            "module-image-lifecycle-unsupported",
            1,
        );
    }
}

#[test]
fn a_table_from_another_catalog_is_not_attached() {
    let s = Setup::new(false, 1, SERVICES.len(), &[0xa5; 0x400], program(&[]));
    let mut d = s.dispatcher(&SERVICES, false);
    let (issuer, other) = (catalog(), catalog());
    let table = SystemModules::new(&issuer, &[]).unwrap();
    assert_eq!(
        d.attach_system_modules(&other, table).err(),
        Some(DispatchError::ModuleTable)
    );
    let table = SystemModules::new(&issuer, &[]).unwrap();
    d.attach_system_modules(&issuer, table).unwrap();
    let again = SystemModules::new(&issuer, &[]).unwrap();
    assert_eq!(
        d.attach_system_modules(&issuer, again).err(),
        Some(DispatchError::ModuleTable)
    );
}

#[test]
fn lifecycle_signatures_are_exact() {
    use nw_exec::services::{Arg as AbiArg, Ret, Signature, Width};
    const U32: AbiArg = AbiArg::Int {
        width: Width::W32,
        signed: false,
    };
    const U64: AbiArg = AbiArg::Int {
        width: Width::W64,
        signed: false,
    };
    const I32: AbiArg = AbiArg::Int {
        width: Width::W32,
        signed: true,
    };
    const STATUS: Ret = Ret::Int {
        width: Width::W32,
        signed: true,
    };
    for service in [Service::SystemModuleLoad, Service::SystemModuleUnload] {
        let expected = Signature {
            args: &[U32],
            ret: STATUS,
        };
        assert_eq!(service.signature(), expected);
    }
    let load = Signature {
        args: &[U64, U64, U64, U32, U64, U64],
        ret: STATUS,
    };
    assert_eq!(Service::ImageLoadStart.signature(), load);
    let unload = Signature {
        args: &[I32, U64, U64, U32, U64, U64],
        ret: STATUS,
    };
    assert_eq!(Service::ImageStopUnload.signature(), unload);
}
