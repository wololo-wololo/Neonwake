//! Shared preinit-array ownership (#195, docs/PREINIT_OWNERSHIP.md): an
//! authored companion CRT walks its own preinit span from its DT_INIT. The
//! loader never reads or calls those slots; the owner must read every slot.
use super::*;
use nw_exec::init::{
    InitCaps, InitModule, Lifecycle, MainOwner, Ownership, Phase, State, crt_owned_shared_preinit,
};
use nw_loader::container::{
    dynamic::Initialization,
    sparse::{ModulePlacement, Role},
};

const ENTRY: usize = 0x000;
const DEPENDENCY_INIT: usize = 0x040;
const PREINIT_TARGET: usize = 0x080;
const INIT_ARRAY_TARGET: usize = 0x0c0;
const CRT: usize = 0x100;
const PREINIT: u64 = 0x8000;
const INIT_ARRAY: u64 = 0x8100;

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

/// A forward CRT walk over `[start, start + walked)` found through its own
/// RIP-relative addresses: a null slot is skipped, every other value is
/// called (-1 included), then this DT_INIT logs 3 and returns.
fn crt(walked: u64) -> Vec<u8> {
    let mut c = vec![0x53, 0x41, 0x54, 0x50]; // push rbx; push r12; push rax
    c.extend([0x48, 0x8d, 0x1d]); // lea rbx, [rip + start]
    c.extend(rel32(CRT + c.len() + 4, PREINIT));
    c.extend([0x4c, 0x8d, 0x25]); // lea r12, [rip + end]
    c.extend(rel32(CRT + c.len() + 4, PREINIT + walked));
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
    c.extend(log(3));
    c.extend([0x58, 0x41, 0x5c, 0x5b, 0xc3]); // pop rax; pop r12; pop rbx; ret
    c
}

fn image(walked: u64) -> Vec<u8> {
    let mut code = vec![0x90; 0x200];
    let entry = [0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, 0xc3];
    code[ENTRY..ENTRY + entry.len()].copy_from_slice(&entry);
    for (at, digit) in [
        (DEPENDENCY_INIT, 1),
        (PREINIT_TARGET, 2),
        (INIT_ARRAY_TARGET, 4),
    ] {
        let mut f = log(digit);
        f.push(0xc3);
        code[at..at + f.len()].copy_from_slice(&f);
    }
    let crt = crt(walked);
    code[CRT..CRT + crt.len()].copy_from_slice(&crt);
    code
}

/// Slot contents: `Ok(offset)` is a relocated code address in the image,
/// `Err(raw)` is a literal value.
fn slots(s: &[Result<usize, u64>], pc: GuestVa) -> Vec<u8> {
    s.iter()
        .flat_map(|v| match *v {
            Ok(offset) => (pc.0 + offset as u64).to_le_bytes(),
            Err(raw) => raw.to_le_bytes(),
        })
        .collect()
}

/// Plans main <- companion (preinit owner) <- dependency under the startup
/// policy. The loader reads its own arrays before the coordinator owns memory.
fn plan(memory: &Memory, pc: GuestVa, slots: usize) -> Lifecycle {
    let dependency = [Initialization {
        tag: 12,
        address: pc.0 + DEPENDENCY_INIT as u64,
        values: vec![],
    }];
    let companion = [
        Initialization {
            tag: 12,
            address: pc.0 + CRT as u64,
            values: vec![],
        },
        Initialization {
            tag: 32,
            address: pc.0 + PREINIT,
            // Raw values are pre-relocation and never followed.
            values: vec![0; slots],
        },
        Initialization {
            tag: 25,
            address: pc.0 + INIT_ARRAY,
            values: vec![0],
        },
    ];
    let placement = |ordinal, role| ModulePlacement {
        ordinal,
        role,
        bias: 0,
    };
    let modules = [
        InitModule {
            placement: placement(0, Role::Main),
            needed: &[1],
            records: &[],
        },
        InitModule {
            placement: placement(1, Role::Shared),
            needed: &[2],
            records: &companion,
        },
        InitModule {
            placement: placement(2, Role::Shared),
            needed: &[],
            records: &dependency,
        },
    ];
    let shared = crt_owned_shared_preinit(&modules);
    assert_eq!(shared, [1]);
    Lifecycle::with_ownership(
        &modules,
        memory,
        InitCaps::MAX,
        Ownership {
            main: MainOwner::EntryOwnsInitFini,
            shared_preinit: &shared,
        },
        |_| true,
    )
    .unwrap()
}

struct Case {
    slots: &'static [Result<usize, u64>],
    walked: u64,
}

/// Runs the planned set on one pooled thread; returns the run, the lifecycle
/// and the final TLS log.
fn run(case: &Case, native: bool) -> (Result<u64, nw_exec::init::Error>, Lifecycle, u64) {
    let mut planned = None;
    let s = setup_before_start(&image(case.walked), native, 1, &[], |memory, pc| {
        let page = memory.allocate(LAYOUT_PAGE as usize).unwrap();
        memory
            .map(
                ByteRange::new(GuestVa(pc.0 + PREINIT), LAYOUT_PAGE).unwrap(),
                page,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        memory
            .write_exact(GuestVa(pc.0 + PREINIT), &slots(case.slots, pc))
            .unwrap();
        memory
            .write_exact(
                GuestVa(pc.0 + INIT_ARRAY),
                &(pc.0 + INIT_ARRAY_TARGET as u64).to_le_bytes(),
            )
            .unwrap();
        planned = Some(plan(memory, pc, case.slots.len()));
    });
    let mut life = planned.expect("planned before the coordinator starts");
    // The loader schedules no preinit call; the companion keeps its DT_INIT
    // and its DT_INIT_ARRAY, after the dependency.
    let phases: Vec<_> = life
        .init_calls()
        .iter()
        .map(|c| (c.module, c.phase))
        .collect();
    assert_eq!(
        phases,
        [(2, Phase::Init), (1, Phase::Init), (1, Phase::InitArray)]
    );
    assert_eq!(life.shared_preinit().len(), 1);
    assert_eq!(
        life.shared_preinit()[0].array,
        ByteRange::new(GuestVa(s.pc.0 + PREINIT), 8 * case.slots.len() as u64).unwrap()
    );
    let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
    let tls = GuestVa(t.tp().0 - 16);
    let result = t
        .run_initialized(&s.machine, &mut life, [0; 6], 1_000)
        .map(|exit| exit.result.unwrap());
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

fn failed_in_owner(result: &Result<u64, nw_exec::init::Error>, life: &Lifecycle) -> nw_exec::Error {
    let Err(nw_exec::init::Error::Failed(failure)) = result else {
        panic!("expected a failed initializer, got {result:?}");
    };
    assert_eq!((failure.call.module, failure.call.phase), (1, Phase::Init));
    assert!(matches!(life.state(), State::InitFailed(_)));
    // The dependency completed; the owner and its DT_INIT_ARRAY did not.
    assert_eq!(life.completed(), [2]);
    failure.error
}

#[test]
fn owner_crt_runs_a_relocated_slot_once_between_its_dependency_and_init_array() {
    for native in [false, true] {
        let (result, life, log) = run(
            &Case {
                slots: &[Ok(PREINIT_TARGET)],
                walked: 8,
            },
            native,
        );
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
            let walked = 8 * slots.len() as u64;
            let (result, life, log) = run(&Case { slots, walked }, native);
            assert_eq!(result.unwrap(), 0x2a1234);
            assert_eq!(log, 0x2a1234);
            assert_eq!(life.completed(), [2, 1]);
        }
        // Only null slots: nothing is called, the span is still consumed.
        let (result, _, log) = run(
            &Case {
                slots: &[Err(0), Err(0)],
                walked: 16,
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
        let (result, life, log) = run(
            &Case {
                slots: &[Err(u64::MAX)],
                walked: 8,
            },
            native,
        );
        let error = failed_in_owner(&result, &life);
        assert_ne!(error, nw_exec::Error::PreinitUnconsumed);
        // Only the dependency ran: no rtld-style -1 skip, no entry.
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
            let (result, life, log) = run(&Case { slots, walked }, native);
            assert_eq!(
                failed_in_owner(&result, &life),
                nw_exec::Error::PreinitUnconsumed
            );
            assert_eq!(
                nw_exec::Error::PreinitUnconsumed.code(),
                "preinit-unconsumed"
            );
            // The owner ran (3) and whatever it walked; its DT_INIT_ARRAY and
            // the entry did not.
            let expected = if walked != 0 && slots[0].is_ok() {
                0x2a123
            } else {
                0x2a13
            };
            assert_eq!(log, expected);
        }
    }
}
