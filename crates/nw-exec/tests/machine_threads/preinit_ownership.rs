//! Shared preinit-array ownership (#195, docs/PREINIT_OWNERSHIP.md): an
//! authored companion CRT walks its own preinit span from its DT_INIT. The
//! loader never reads or calls those slots; the owner must read every slot.
use super::*;
use nw_exec::init::{
    InitCaps, InitModule, Lifecycle, MainOwner, Ownership, Phase, State, crt_owned_shared_preinit,
};
use nw_exec::thread::InitializationFailure;
use nw_loader::container::{
    dynamic::Initialization,
    sparse::{ModulePlacement, Role},
};

const ENTRY: usize = 0x000;
const DEPENDENCY_INIT: usize = 0x040;
const PREINIT_TARGET: usize = 0x080;
const INIT_ARRAY_TARGET: usize = 0x0c0;
const CRT: usize = 0x100;
const SECOND_CRT: usize = 0x180;
const SECOND_TARGET: usize = 0x200;
const PREINIT: u64 = 0x8000;
const INIT_ARRAY: u64 = 0x8100;
const SECOND_PREINIT: u64 = 0x8200;

/// `fs:[-16] = (fs:[-16] << 4) | digit`, without a return. The thread's TLS
/// word starts at 42 (0x2a), so the final value is the call log in hex.
fn log(digit: u8) -> Vec<u8> {
    let mut code = vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff];
    code.extend([0x48, 0xc1, 0xe0, 0x04, 0x48, 0x83, 0xc8, digit]);
    code.extend([0x64, 0x48, 0x89, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff]);
    code
}

fn rel32(from_next: usize, to: u64) -> [u8; 4] {
    i32::try_from(to as i64 - from_next as i64)
        .unwrap()
        .to_le_bytes()
}

/// A forward CRT walk at `at` over `[start, start + walked)`, found through
/// its own RIP-relative addresses: a null slot is skipped, every other value
/// is called (-1 included), then this DT_INIT logs `digit` and returns.
fn crt(at: usize, start: u64, walked: u64, digit: u8) -> Vec<u8> {
    let mut c = vec![0x53, 0x41, 0x54, 0x50]; // push rbx; push r12; push rax
    c.extend([0x48, 0x8d, 0x1d]); // lea rbx, [rip + start]
    c.extend(rel32(at + c.len() + 4, start));
    c.extend([0x4c, 0x8d, 0x25]); // lea r12, [rip + end]
    c.extend(rel32(at + c.len() + 4, start + walked));
    let top = c.len();
    c.extend([0x4c, 0x39, 0xe3, 0x73, 0x00]); // cmp rbx, r12; jae done
    let jae = c.len() - 1;
    c.extend([0x48, 0x8b, 0x03]); // mov rax, [rbx]
    c.extend([0x48, 0x83, 0xc3, 0x08]); // add rbx, 8
    c.extend([0x48, 0x85, 0xc0, 0x74, 0x00]); // test rax, rax; je top
    let je = c.len() - 1;
    c[je] = (top as i64 - c.len() as i64) as i8 as u8;
    c.extend([0xff, 0xd0, 0xeb, 0x00]); // call rax; jmp top
    let jmp = c.len() - 1;
    c[jmp] = (top as i64 - c.len() as i64) as i8 as u8;
    c[jae] = (c.len() - jae - 1) as u8;
    c.extend(log(digit));
    c.extend([0x58, 0x41, 0x5c, 0x5b, 0xc3]); // pop rax; pop r12; pop rbx; ret
    c
}

fn place(code: &mut [u8], at: usize, bytes: &[u8]) {
    code[at..at + bytes.len()].copy_from_slice(bytes);
}

/// A slot value: `Ok(offset)` is a relocated code address in the image,
/// `Err(raw)` is a literal value.
type Slot = Result<usize, u64>;

#[derive(Clone, Copy)]
struct Owner {
    slots: &'static [Slot],
    walked: u64,
}

struct Case {
    /// The companion whose DT_INIT owns `PREINIT` (module 1). Its own work
    /// logs 3; its relocated slot target logs 2.
    first: Owner,
    /// A second delegated owner (module 3, the dependency's dependency) of
    /// `SECOND_PREINIT`. Its own work logs 6; its slot target logs 5.
    second: Option<Owner>,
    /// The dependency's DT_INIT (module 2, logs 1) also reads every slot of
    /// the first owner's span before the owner runs.
    snoop: bool,
}

fn image(case: &Case) -> Vec<u8> {
    let mut code = vec![0x90; 0x300];
    place(
        &mut code,
        ENTRY,
        &[0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 0xc3],
    );
    let mut dependency = Vec::new();
    if case.snoop {
        for slot in 0..case.first.slots.len() as u64 {
            dependency.extend([0x48, 0x8b, 0x05]); // mov rax, [rip + slot]
            dependency.extend(rel32(
                DEPENDENCY_INIT + dependency.len() + 4,
                PREINIT + 8 * slot,
            ));
        }
    }
    dependency.extend(log(1));
    dependency.push(0xc3);
    place(&mut code, DEPENDENCY_INIT, &dependency);
    for (at, digit) in [
        (PREINIT_TARGET, 2),
        (INIT_ARRAY_TARGET, 4),
        (SECOND_TARGET, 5),
    ] {
        let mut f = log(digit);
        f.push(0xc3);
        place(&mut code, at, &f);
    }
    place(&mut code, CRT, &crt(CRT, PREINIT, case.first.walked, 3));
    if let Some(second) = case.second {
        place(
            &mut code,
            SECOND_CRT,
            &crt(SECOND_CRT, SECOND_PREINIT, second.walked, 6),
        );
    }
    code
}

fn slots(s: &[Slot], pc: GuestVa) -> Vec<u8> {
    s.iter()
        .flat_map(|v| match *v {
            Ok(offset) => (pc.0 + offset as u64).to_le_bytes(),
            Err(raw) => raw.to_le_bytes(),
        })
        .collect()
}

fn records(pc: GuestVa, init: usize, preinit: u64, owner: Owner) -> Vec<Initialization> {
    vec![
        Initialization {
            tag: 12,
            address: pc.0 + init as u64,
            values: vec![],
        },
        Initialization {
            tag: 32,
            address: pc.0 + preinit,
            // Raw values are pre-relocation and never followed.
            values: vec![0; owner.slots.len()],
        },
    ]
}

/// Plans main <- first owner <- dependency [<- second owner] under the
/// startup policy. The loader reads its own arrays before the coordinator
/// owns memory.
fn plan(memory: &Memory, pc: GuestVa, case: &Case) -> Lifecycle {
    let dependency = [Initialization {
        tag: 12,
        address: pc.0 + DEPENDENCY_INIT as u64,
        values: vec![],
    }];
    let mut first = records(pc, CRT, PREINIT, case.first);
    first.push(Initialization {
        tag: 25,
        address: pc.0 + INIT_ARRAY,
        values: vec![0],
    });
    let second = case
        .second
        .map(|owner| records(pc, SECOND_CRT, SECOND_PREINIT, owner));
    let placement = |ordinal, role| ModulePlacement {
        ordinal,
        role,
        bias: 0,
    };
    let mut modules = vec![
        InitModule {
            placement: placement(0, Role::Main),
            needed: &[1],
            records: &[],
        },
        InitModule {
            placement: placement(1, Role::Shared),
            needed: &[2],
            records: &first,
        },
        InitModule {
            placement: placement(2, Role::Shared),
            needed: if second.is_some() { &[3] } else { &[] },
            records: &dependency,
        },
    ];
    if let Some(second) = &second {
        modules.push(InitModule {
            placement: placement(3, Role::Shared),
            needed: &[],
            records: second,
        });
    }
    let shared = crt_owned_shared_preinit(&modules);
    assert_eq!(shared, if second.is_some() { &[1, 3][..] } else { &[1] });
    let life = Lifecycle::with_ownership(
        &modules,
        memory,
        InitCaps::MAX,
        Ownership {
            main: MainOwner::EntryOwnsInitFini,
            shared_preinit: &shared,
        },
        |_| true,
    )
    .unwrap();
    // The loader schedules no preinit call; each owner keeps its DT_INIT, the
    // first keeps its DT_INIT_ARRAY, in dependency order.
    let phases: Vec<_> = life
        .init_calls()
        .iter()
        .map(|c| (c.module, c.phase))
        .collect();
    let mut expected = vec![(2, Phase::Init), (1, Phase::Init), (1, Phase::InitArray)];
    if second.is_some() {
        expected.insert(0, (3, Phase::Init));
    }
    assert_eq!(phases, expected);
    assert_eq!(
        life.shared_preinit()[0].array,
        ByteRange::new(GuestVa(pc.0 + PREINIT), 8 * case.first.slots.len() as u64).unwrap()
    );
    life
}

fn map_page(memory: &Memory, at: GuestVa) {
    let page = memory.allocate(LAYOUT_PAGE as usize).unwrap();
    memory
        .map(
            ByteRange::new(at, LAYOUT_PAGE).unwrap(),
            page,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
}

/// Runs the planned set on one pooled thread; returns the run, the lifecycle
/// and the final TLS log.
fn run(case: &Case, native: bool) -> (Result<u64, InitializationFailure>, Lifecycle, u64) {
    let mut planned = None;
    let s = setup_before_start(&image(case), native, 1, &[], |memory, pc| {
        map_page(memory, GuestVa(pc.0 + PREINIT));
        memory
            .write_exact(GuestVa(pc.0 + PREINIT), &slots(case.first.slots, pc))
            .unwrap();
        memory
            .write_exact(
                GuestVa(pc.0 + INIT_ARRAY),
                &(pc.0 + INIT_ARRAY_TARGET as u64).to_le_bytes(),
            )
            .unwrap();
        if let Some(second) = case.second {
            memory
                .write_exact(GuestVa(pc.0 + SECOND_PREINIT), &slots(second.slots, pc))
                .unwrap();
        }
        planned = Some(plan(memory, pc, case));
    });
    let mut life = planned.expect("planned before the coordinator starts");
    let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
    let tls = GuestVa(t.tp().0 - 16);
    let result = t
        .run_initialized_reported(
            &s.machine,
            &mut life,
            &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 4],
            1_000,
        )
        .map(|exit| exit.result.unwrap().value);
    let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
    let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
    let mut observed = [0; 8];
    s.coordinator
        .service(&mut sealed, |access| access.read(tls, &mut observed))
        .unwrap();
    s.coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(s.pool.lock().unwrap().running(), 0);
    s.pool.lock().unwrap().close().unwrap();
    (result, life, u64::from_le_bytes(observed))
}

/// The failed call is `module`'s DT_INIT; returns its error and evidence.
fn failed_in(
    module: usize,
    result: Result<u64, InitializationFailure>,
    life: &Lifecycle,
) -> (nw_exec::Error, nw_exec::machine::Failure) {
    let Err(InitializationFailure {
        error: nw_exec::init::Error::Failed(failure),
        execution: Some(execution),
    }) = result
    else {
        panic!("expected a failed initializer with evidence, got {result:?}");
    };
    assert_eq!(
        (failure.call.module, failure.call.phase),
        (module, Phase::Init)
    );
    assert_eq!(failure.error, execution.error);
    assert!(matches!(life.state(), State::InitFailed(_)));
    (failure.error, execution)
}

/// The owner ran and returned: its call's evidence is kept. An owner that
/// reads nothing still retires at least its prologue, walk test and log.
fn assert_unconsumed(execution: nw_exec::machine::Failure) {
    assert_eq!(execution.error, nw_exec::Error::PreinitUnconsumed);
    assert_eq!(
        nw_exec::Error::PreinitUnconsumed.code(),
        "preinit-unconsumed"
    );
    assert_eq!(execution.phase, nw_exec::machine::Phase::EntryReturn);
    assert!(execution.steps >= 15, "{execution:?}");
    assert!(execution.budget_used > execution.steps);
}

const ONE: Owner = Owner {
    slots: &[Ok(PREINIT_TARGET)],
    walked: 8,
};

#[test]
fn owner_crt_runs_a_relocated_slot_once_between_its_dependency_and_init_array() {
    for native in [false, true] {
        let case = Case {
            first: ONE,
            second: None,
            snoop: false,
        };
        let (result, life, log) = run(&case, native);
        // dependency DT_INIT (1), slot (2) inside the owner's DT_INIT before
        // its own work (3), then the loader-owned DT_INIT_ARRAY (4).
        assert_eq!(result.unwrap(), 0x2a1234);
        assert_eq!(log, 0x2a1234);
        assert_eq!(life.completed(), [2, 1]);
        assert!(matches!(life.state(), State::Initialized));
    }
}

#[test]
fn a_null_slot_is_skipped_by_the_owner_and_still_counts_as_read() {
    for native in [false, true] {
        for slots in [
            &[Err(0), Ok(PREINIT_TARGET)][..],
            &[Ok(PREINIT_TARGET), Err(0)][..],
        ] {
            let first = Owner {
                slots,
                walked: 8 * slots.len() as u64,
            };
            let (result, life, log) = run(
                &Case {
                    first,
                    second: None,
                    snoop: false,
                },
                native,
            );
            assert_eq!(result.unwrap(), 0x2a1234);
            assert_eq!(log, 0x2a1234);
            assert_eq!(life.completed(), [2, 1]);
        }
        // Only null slots: nothing is called, the span is still consumed.
        let first = Owner {
            slots: &[Err(0), Err(0)],
            walked: 16,
        };
        let (result, _, log) = run(
            &Case {
                first,
                second: None,
                snoop: false,
            },
            native,
        );
        assert_eq!(result.unwrap(), 0x2a134);
        assert_eq!(log, 0x2a134);
    }
}

#[test]
fn a_minus_one_slot_is_called_by_the_owner_and_stops_before_entry() {
    for native in [false, true] {
        let first = Owner {
            slots: &[Err(u64::MAX)],
            walked: 8,
        };
        let (result, life, log) = run(
            &Case {
                first,
                second: None,
                snoop: false,
            },
            native,
        );
        let (error, execution) = failed_in(1, result, &life);
        // No rtld-style -1 skip: the CRT's call transfers there, and the
        // Machine refuses that call instruction (outside admitted code)
        // after the slot was read and before any target code runs.
        assert_eq!(error, nw_exec::Error::Range);
        assert_eq!(execution.phase, nw_exec::machine::Phase::Instruction);
        assert_ne!(execution.pc, GuestVa(u64::MAX));
        assert!(execution.steps > 0);
        assert_eq!(life.completed(), [2]);
        assert_eq!(log, 0x2a1);
    }
}

#[test]
fn an_owner_that_does_not_read_every_slot_is_refused_after_it_returns() {
    for native in [false, true] {
        for (slots, walked) in [
            (&[Ok(PREINIT_TARGET)][..], 0),
            (&[Ok(PREINIT_TARGET), Err(0)][..], 8),
            (&[Err(0), Ok(PREINIT_TARGET)][..], 8),
        ] {
            let first = Owner { slots, walked };
            let (result, life, log) = run(
                &Case {
                    first,
                    second: None,
                    snoop: false,
                },
                native,
            );
            let (_, execution) = failed_in(1, result, &life);
            // The owner ran (3) and whatever it walked; its DT_INIT_ARRAY and
            // the entry did not.
            let called = walked != 0 && slots[0].is_ok();
            assert_eq!(log, if called { 0x2a123 } else { 0x2a13 });
            assert_unconsumed(execution);
            assert_eq!(life.completed(), [2]);
        }
    }
}

#[test]
fn reads_by_another_module_do_not_consume_the_owners_span() {
    for native in [false, true] {
        let first = Owner {
            slots: &[Ok(PREINIT_TARGET), Err(0)],
            walked: 0,
        };
        let (result, life, log) = run(
            &Case {
                first,
                second: None,
                snoop: true,
            },
            native,
        );
        let (_, execution) = failed_in(1, result, &life);
        assert_unconsumed(execution);
        assert_eq!(life.completed(), [2]);
        assert_eq!(log, 0x2a13);
        // The same snooping dependency does not disturb a consuming owner.
        let (result, life, log) = run(
            &Case {
                first: Owner {
                    slots: first.slots,
                    walked: 16,
                },
                second: None,
                snoop: true,
            },
            native,
        );
        assert_eq!(result.unwrap(), 0x2a1234);
        assert_eq!((life.completed(), log), (&[2, 1][..], 0x2a1234));
    }
}

#[test]
fn each_delegated_owner_is_judged_on_its_own_span_and_call() {
    let second = Owner {
        slots: &[Ok(SECOND_TARGET)],
        walked: 8,
    };
    for native in [false, true] {
        // Both consume: second (5, 6), dependency (1), first (2, 3), array (4).
        let (result, life, log) = run(
            &Case {
                first: ONE,
                second: Some(second),
                snoop: false,
            },
            native,
        );
        assert_eq!(result.unwrap(), 0x2a561234);
        assert_eq!((life.completed(), log), (&[3, 2, 1][..], 0x2a561234));
        // The first owner does not consume: it fails after the consuming
        // second owner completed.
        let (result, life, log) = run(
            &Case {
                first: Owner {
                    slots: ONE.slots,
                    walked: 0,
                },
                second: Some(second),
                snoop: false,
            },
            native,
        );
        let (_, execution) = failed_in(1, result, &life);
        assert_unconsumed(execution);
        assert_eq!((life.completed(), log), (&[3, 2][..], 0x2a5613));
        // The second owner does not consume: it fails first, nothing else runs.
        let (result, life, log) = run(
            &Case {
                first: ONE,
                second: Some(Owner {
                    slots: second.slots,
                    walked: 0,
                }),
                snoop: false,
            },
            native,
        );
        let (_, execution) = failed_in(3, result, &life);
        assert_unconsumed(execution);
        assert!(life.completed().is_empty());
        assert_eq!(log, 0x2a6);
    }
}

#[test]
fn locked_add_on_preinit_slot_is_not_counted_as_consumed() {
    let case = Case {
        first: Owner {
            slots: &[Err(0)],
            walked: 0,
        },
        second: None,
        snoop: false,
    };
    let mut bytes = image(&case);
    // Replace CRT with `lock add qword ptr [rip + PREINIT], 0; ret` so it
    // atomically accesses the slot without any non-atomic instruction load.
    let mut atomic_crt = vec![0xf0, 0x48, 0x83, 0x05];
    atomic_crt.extend(rel32(CRT + atomic_crt.len() + 5, PREINIT));
    atomic_crt.push(0x00);
    atomic_crt.push(0xc3);
    place(&mut bytes, CRT, &atomic_crt);

    let mut planned = None;
    let s = setup_before_start(&bytes, false, 1, &[], |memory, pc| {
        map_page(memory, GuestVa(pc.0 + PREINIT));
        memory
            .write_exact(GuestVa(pc.0 + PREINIT), &0u64.to_le_bytes())
            .unwrap();
        memory
            .write_exact(
                GuestVa(pc.0 + INIT_ARRAY),
                &(pc.0 + INIT_ARRAY_TARGET as u64).to_le_bytes(),
            )
            .unwrap();
        planned = Some(plan(memory, pc, &case));
    });
    let mut life = planned.unwrap();
    let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
    let result = t
        .run_initialized_reported(
            &s.machine,
            &mut life,
            &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 4],
            1_000,
        )
        .map(|exit| exit.result.unwrap().value);
    let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
    let sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
    s.coordinator.close(sealed).map_err(|e| e.1).unwrap();
    let (_, execution) = failed_in(1, result, &life);
    assert_eq!(execution.error, nw_exec::Error::PreinitUnconsumed);
    assert_eq!(execution.phase, nw_exec::machine::Phase::EntryReturn);
    assert_eq!(execution.steps, 2);
    assert_eq!(execution.budget_used, 3);
    assert_eq!(s.pool.lock().unwrap().running(), 0);
    s.pool.lock().unwrap().close().unwrap();
}
