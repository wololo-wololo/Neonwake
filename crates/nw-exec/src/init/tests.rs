use super::*;
use nw_memory::{Backend, ByteRange, Protection};

mod companion;

/// Arrays live in one mapped region; targets live in an admitted code range.
const DATA: u64 = 0x10_0000;
const DATA_BYTES: u64 = 0x1_0000;
const CODE: u64 = 0x40_0000;
const CODE_BYTES: u64 = 0x10_0000;
/// Pre-relocation values the planner must never follow.
const STALE: u64 = 0xdead_0000;

fn memory() -> Memory {
    let m = Memory::with_backend(DATA_BYTES as usize, Backend::Model);
    let id = m.allocate(DATA_BYTES as usize).unwrap();
    let range = ByteRange::new(GuestVa(DATA), DATA_BYTES).unwrap();
    m.map(range, id, 0, Protection::ReadWrite).unwrap();
    m
}
fn put(m: &Memory, address: u64, words: &[u64]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.write_exact(GuestVa(address), &bytes).unwrap();
}
fn rec(tag: u64, address: u64, count: usize) -> Initialization {
    Initialization {
        tag,
        address,
        values: vec![STALE; count],
    }
}

/// Admission model: only the code range.
fn admitted(target: GuestVa) -> bool {
    (CODE..CODE + CODE_BYTES).contains(&target.0)
}
/// Recording model: fails the call numbered `fail_at`.
#[derive(Default)]
struct Model {
    calls: Vec<InitCall>,
    fail_at: Option<usize>,
}
impl InitCaller for Model {
    fn call(&mut self, call: InitCall) -> Result<(), crate::Error> {
        let n = self.calls.len();
        self.calls.push(call);
        if self.fail_at == Some(n) {
            return Err(crate::Error::Host);
        }
        Ok(())
    }
}

struct Spec {
    role: Role,
    bias: u64,
    needed: Vec<usize>,
    records: Vec<Initialization>,
}
fn spec(main: bool, needed: &[usize]) -> Spec {
    Spec {
        role: if main { Role::Main } else { Role::Shared },
        bias: 0,
        needed: needed.to_vec(),
        records: Vec::new(),
    }
}
/// Module `main` is the main module.
fn graph_at(needed: &[&[usize]], main: usize) -> Vec<Spec> {
    needed
        .iter()
        .enumerate()
        .map(|(i, n)| spec(i == main, n))
        .collect()
}
fn graph(needed: &[&[usize]]) -> Vec<Spec> {
    graph_at(needed, 0)
}
fn modules(specs: &[Spec]) -> Vec<InitModule<'_>> {
    specs
        .iter()
        .enumerate()
        .map(|(i, s)| InitModule {
            placement: ModulePlacement {
                ordinal: i,
                role: s.role,
                bias: s.bias,
            },
            needed: &s.needed,
            records: &s.records,
        })
        .collect()
}
fn plan_with(specs: &[Spec], m: &Memory, caps: InitCaps) -> Result<Lifecycle, Error> {
    Lifecycle::new(&modules(specs), m, caps, admitted)
}
fn plan(specs: &[Spec]) -> Result<Lifecycle, Error> {
    plan_with(specs, &memory(), InitCaps::MAX)
}
fn order(needed: &[&[usize]]) -> Vec<usize> {
    plan(&graph(needed)).unwrap().order().to_vec()
}

#[test]
fn entry_owned_main_is_never_reported_as_loader_completed() {
    for count in [1, 8, 64] {
        let mut specs = vec![spec(true, &(1..count).collect::<Vec<_>>())];
        specs.extend((1..count).map(|_| spec(false, &[])));
        for (i, s) in specs.iter_mut().enumerate() {
            s.records = vec![
                rec(DT_INIT, CODE + 16 * i as u64, 0),
                rec(DT_FINI, CODE + 16 * i as u64 + 8, 0),
            ];
        }
        let mut life = Lifecycle::with_main_owner(
            &modules(&specs),
            &memory(),
            InitCaps::MAX,
            MainOwner::EntryOwnsInitFini,
            admitted,
        )
        .unwrap();
        assert_eq!(life.main_owner(), MainOwner::EntryOwnsInitFini);
        let expected = (1..count).rev().collect::<Vec<_>>();
        assert_eq!(life.order(), expected);
        assert_eq!(life.init_calls().len(), count - 1);
        assert_eq!(life.fini_calls().len(), count - 1);
        let mut caller = Model::default();
        life.run_init(&mut caller).unwrap();
        assert_eq!(life.completed(), expected);
        assert_eq!(life.state(), State::Initialized);
        life.run_fini(&mut caller).unwrap();
        assert_eq!(life.state(), State::Finalized);
        assert!(caller.calls.iter().all(|c| c.module != 0));
        assert_eq!(caller.calls.len(), 2 * (count - 1));
        let default = plan(&specs).unwrap();
        assert_eq!(default.main_owner(), MainOwner::Loader);
        assert_eq!(default.init_calls().len(), count);
    }
}

#[test]
fn main_delegation_keeps_record_graph_and_array_guards() {
    let m = memory();
    let make = |specs: &[Spec]| {
        Lifecycle::with_main_owner(
            &modules(specs),
            &m,
            InitCaps::MAX,
            MainOwner::EntryOwnsInitFini,
            admitted,
        )
    };
    for tag in [DT_PREINIT_ARRAY, DT_INIT_ARRAY, DT_FINI_ARRAY] {
        let mut specs = graph(&[&[]]);
        specs[0].records.push(Initialization {
            tag,
            address: DATA,
            values: vec![0],
        });
        put(&m, DATA, &[0]);
        assert_eq!(make(&specs).unwrap_err(), Error::MainOwnership);
        specs[0].records[0].values.clear();
        assert!(make(&specs).is_ok());
    }
    let mut specs = graph(&[&[]]);
    specs[0].records.push(rec(0x1234, 0, 0));
    assert_eq!(make(&specs).unwrap_err(), Error::Record { module: 0 });
    let specs = graph(&[&[1], &[0]]);
    assert!(matches!(make(&specs), Err(Error::Cycle(_))));
    let specs = graph(&[&[], &[]]);
    assert_eq!(make(&specs).unwrap_err(), Error::Unreachable { module: 1 });
    let specs = graph(&[&[2], &[]]);
    assert_eq!(make(&specs).unwrap_err(), Error::Dependency { module: 0 });
}

/// Independent statement of FreeBSD rtld's startup rule, written from
/// `initlist_add_objects`/`initlist_add_neededs` rather than from the planner:
/// mark scanned before descending, process the rest of the needed list before
/// the current entry, append the object after its needed objects.
fn rtld_oracle(needed: &[Vec<usize>], main: usize) -> Vec<usize> {
    struct Walk<'a> {
        needed: &'a [Vec<usize>],
        scanned: Vec<bool>,
        list: Vec<usize>,
    }
    impl Walk<'_> {
        fn add_objects(&mut self, obj: usize) {
            if self.scanned[obj] {
                return;
            }
            self.scanned[obj] = true;
            if !self.needed[obj].is_empty() {
                self.add_neededs(obj, 0);
            }
            self.list.push(obj);
        }
        fn add_neededs(&mut self, obj: usize, entry: usize) {
            if entry + 1 < self.needed[obj].len() {
                self.add_neededs(obj, entry + 1);
            }
            self.add_objects(self.needed[obj][entry]);
        }
    }
    let mut walk = Walk {
        needed,
        scanned: vec![false; needed.len()],
        list: Vec::new(),
    };
    walk.add_objects(main);
    walk.list
}
/// Order-free property: a permutation, every dependency first, main last.
fn valid(order: &[usize], needed: &[Vec<usize>], main: usize) -> bool {
    let mut at = vec![usize::MAX; needed.len()];
    for (p, &m) in order.iter().enumerate() {
        if at[m] != usize::MAX {
            return false;
        }
        at[m] = p;
    }
    order.len() == needed.len()
        && order.last() == Some(&main)
        && (0..needed.len()).all(|m| needed[m].iter().all(|&d| at[d] < at[m]))
}

#[test]
fn chain_diamond_and_load_order_cases_follow_rtld_startup_order() {
    // main -> 1 -> 2 -> 3
    assert_eq!(order(&[&[1], &[2], &[3], &[]]), [3, 2, 1, 0]);
    // Diamond: 1 and 2 need 3. Main's last declared dependency goes first.
    assert_eq!(order(&[&[1, 2], &[3], &[3], &[]]), [3, 2, 1, 0]);
    assert_eq!(order(&[&[2, 1], &[3], &[3], &[]]), [3, 1, 2, 0]);
    // Load order [main, A, B, C], main needs [A, B], A needs [C]: B, C, A, main.
    assert_eq!(order(&[&[1, 2], &[3], &[], &[]]), [2, 3, 1, 0]);
    // Input position does not matter, only the walk from main.
    assert_eq!(order(&[&[3], &[], &[], &[2, 1]]), [1, 2, 3, 0]);
    // Main need not be first.
    let g = graph_at(&[&[], &[0, 2], &[]], 1);
    assert_eq!(plan(&g).unwrap().order(), [2, 0, 1]);
    // Duplicate edges (an import and a DT_NEEDED to one provider) are harmless.
    assert_eq!(order(&[&[1, 1], &[]]), [1, 0]);
    assert_eq!(order(&[&[]]), [0]);
}

#[test]
fn modules_unreachable_from_main_are_rejected() {
    assert_eq!(
        plan(&graph(&[&[1], &[], &[]])).unwrap_err(),
        Error::Unreachable { module: 2 }
    );
    // Reaching main from a preloaded-style module does not make it reachable.
    assert_eq!(
        plan(&graph(&[&[], &[2], &[]])).unwrap_err(),
        Error::Unreachable { module: 1 }
    );
}

#[test]
fn random_acyclic_sets_match_the_rtld_oracle() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    for _ in 0..2000 {
        let count = 1 + next(10) as usize;
        // rank -> position, shuffled; rank 0 is main. Edges go from a lower to a
        // higher rank (acyclic), so in positions they point both ways.
        let mut position: Vec<usize> = (0..count).collect();
        for i in (1..count).rev() {
            position.swap(i, next(i as u64 + 1) as usize);
        }
        let mut by_rank: Vec<Vec<usize>> = vec![Vec::new(); count];
        for rank in 1..count {
            // One edge from an earlier rank keeps every module reachable.
            by_rank[next(rank as u64) as usize].push(rank);
        }
        for (rank, deps) in by_rank.iter_mut().enumerate().take(count - 1) {
            for _ in 0..next(3) {
                let higher = (count - rank - 1) as u64;
                deps.push(rank + 1 + next(higher) as usize);
            }
        }
        let mut needed = vec![Vec::new(); count];
        for (rank, deps) in by_rank.iter_mut().enumerate() {
            for i in (1..deps.len()).rev() {
                deps.swap(i, next(i as u64 + 1) as usize);
            }
            needed[position[rank]] = deps.iter().map(|&d| position[d]).collect();
        }
        let main = position[0];
        let refs: Vec<&[usize]> = needed.iter().map(Vec::as_slice).collect();
        let got = plan(&graph_at(&refs, main)).unwrap().order().to_vec();
        assert_eq!(got, rtld_oracle(&needed, main), "{needed:?} main {main}");
        assert!(valid(&got, &needed, main), "{needed:?} main {main}");
    }
}

#[test]
fn cycles_are_rejected_naming_the_cycle() {
    assert_eq!(
        plan(&graph(&[&[1], &[1]])).unwrap_err(),
        Error::Cycle([1].into())
    );
    // 1 -> 2 -> 3 -> 1.
    let err = plan(&graph(&[&[1], &[2], &[3], &[1]])).unwrap_err();
    assert_eq!(err, Error::Cycle([1, 2, 3].into()));
    assert_eq!(err.code(), "init-dependency-cycle");
    // A cycle below an acyclic prefix names only the cycle.
    let err = plan(&graph(&[&[1], &[2], &[3], &[4], &[3]])).unwrap_err();
    assert_eq!(err, Error::Cycle([3, 4].into()));
    // A dependency on main is a cycle through main.
    let err = plan(&graph(&[&[1], &[0]])).unwrap_err();
    assert_eq!(err, Error::Cycle([0, 1].into()));
}

#[test]
fn set_shape_is_checked_before_ordering() {
    let mut none = graph(&[&[]]);
    none[0].role = Role::Shared;
    assert_eq!(plan(&none).unwrap_err(), Error::MainModule);
    assert_eq!(plan(&[]).unwrap_err(), Error::MainModule);
    let mut two = graph(&[&[], &[]]);
    two[1].role = Role::Main;
    assert_eq!(plan(&two).unwrap_err(), Error::MainModule);
    assert_eq!(
        plan(&graph(&[&[2], &[]])).unwrap_err(),
        Error::Dependency { module: 0 }
    );
}

#[test]
fn records_must_be_known_unique_and_preinit_only_in_main() {
    let with = |module: usize, records: Vec<Initialization>| {
        let mut g = graph(&[&[1], &[]]);
        g[module].records = records;
        plan(&g)
    };
    assert_eq!(
        with(1, vec![rec(14, 0, 0)]).unwrap_err(),
        Error::Record { module: 1 }
    );
    assert_eq!(
        with(0, vec![rec(DT_INIT, CODE, 0), rec(DT_INIT, CODE, 0)]).unwrap_err(),
        Error::Record { module: 0 }
    );
    assert_eq!(
        with(1, vec![rec(DT_PREINIT_ARRAY, DATA, 1)]).unwrap_err(),
        Error::Record { module: 1 }
    );
    let six = (0..6).map(|_| rec(DT_INIT, 0, 0)).collect();
    assert_eq!(with(1, six).unwrap_err(), Error::Record { module: 1 });
}

/// main (bias 0) needs lib (bias LIB). Arrays hold relocated absolute targets.
const LIB: u64 = 0x8_0000;
fn process(m: &Memory) -> Vec<Spec> {
    put(m, DATA, &[CODE + 0x10, 0, CODE + 0x18, 1]); // preinit
    put(m, DATA + 0x40, &[CODE + 0x20]); // main init array
    put(m, DATA + 0x80, &[CODE + 0x28, 0, CODE + 0x30]); // main fini array
    // lib arrays are module-relative records: DATA - LIB + offset after bias.
    put(m, DATA + 0x100, &[CODE + 0x40, 0, u64::MAX, 1, CODE + 0x48]);
    put(m, DATA + 0x140, &[CODE + 0x50, u64::MAX, CODE + 0x58]);
    let mut g = graph(&[&[1], &[]]);
    g[0].records = vec![
        rec(DT_FINI_ARRAY, DATA + 0x80, 3),
        rec(DT_PREINIT_ARRAY, DATA, 4),
        rec(DT_INIT, CODE + 0x8, 0),
        rec(DT_INIT_ARRAY, DATA + 0x40, 1),
    ];
    g[1].bias = LIB;
    g[1].records = vec![
        rec(DT_INIT, CODE - LIB, 0),
        rec(DT_FINI, CODE + 0x60 - LIB, 0),
        rec(DT_INIT_ARRAY, DATA + 0x100 - LIB, 5),
        rec(DT_FINI_ARRAY, DATA + 0x140 - LIB, 3),
    ];
    g
}
fn call(module: usize, phase: Phase, index: usize, offset: u64) -> InitCall {
    InitCall {
        module,
        phase,
        index,
        target: GuestVa(CODE + offset),
    }
}
fn init_sequence() -> Vec<InitCall> {
    use Phase::*;
    vec![
        call(0, Preinit, 0, 0x10),
        call(0, Preinit, 2, 0x18),
        call(1, Init, 0, 0),
        call(1, InitArray, 0, 0x40),
        call(1, InitArray, 4, 0x48),
        call(0, Init, 0, 0x8),
        call(0, InitArray, 0, 0x20),
    ]
}
fn fini_sequence() -> Vec<InitCall> {
    use Phase::*;
    vec![
        call(0, FiniArray, 2, 0x30),
        call(0, FiniArray, 0, 0x28),
        call(1, FiniArray, 2, 0x58),
        call(1, FiniArray, 0, 0x50),
        call(1, Fini, 0, 0x60),
    ]
}

#[test]
fn phases_follow_rtld_order_and_arrays_come_from_memory() {
    let m = memory();
    let g = process(&m);
    let mut lc = plan_with(&g, &m, InitCaps::MAX).unwrap();
    assert_eq!(lc.order(), [1, 0]);
    assert_eq!(lc.init_calls(), init_sequence());
    assert_eq!(lc.fini_calls(), fini_sequence());
    let mut model = Model::default();
    lc.run_init(&mut model).unwrap();
    assert_eq!(model.calls, init_sequence());
    assert_eq!(lc.state(), State::Initialized);
    assert_eq!(lc.completed(), [1, 0]);
    lc.run_fini(&mut model).unwrap();
    assert_eq!(model.calls[7..], fini_sequence());
    assert_eq!(lc.state(), State::Finalized);
}

#[test]
fn zero_init_and_fini_mean_none_even_with_a_bias() {
    let m = memory();
    let mut g = process(&m);
    // lib's bias is nonzero, so bias + 0 is a nonzero target if 0 were not
    // "none"; admit everything so such a call could not hide as Unadmitted.
    g[1].records[0].address = 0;
    g[1].records[1].address = 0;
    let lc = Lifecycle::new(&modules(&g), &m, InitCaps::MAX, |_| true).unwrap();
    let init: Vec<_> = init_sequence()
        .into_iter()
        .filter(|c| c.phase != Phase::Init || c.module != 1)
        .collect();
    let fini: Vec<_> = fini_sequence()
        .into_iter()
        .filter(|c| c.phase != Phase::Fini)
        .collect();
    assert_eq!(lc.init_calls(), init);
    assert_eq!(lc.fini_calls(), fini);
}

#[test]
fn completed_is_observable_during_initialization() {
    let m = memory();
    let mut lc = plan_with(&process(&m), &m, InitCaps::MAX).unwrap();
    let mut seen = Vec::new();
    while let Some(_call) = lc.begin_init().unwrap() {
        seen.push(lc.completed().len());
        lc.finish(Ok(())).unwrap();
    }
    // Calls 0-4 run before lib completes (end 5), 5-6 before main does.
    assert_eq!(seen, [0, 0, 0, 0, 0, 1, 1]);
    assert_eq!(lc.completed(), [1, 0]);
    // A module with no calls completes as soon as its predecessors have.
    let g = graph(&[&[1], &[]]);
    let lc = plan_with(&g, &m, InitCaps::MAX).unwrap();
    assert_eq!(lc.completed(), [1, 0]);
}

#[test]
fn abort_between_calls_keeps_completed_modules_finalizable() {
    let m = memory();
    let mut lc = plan_with(&process(&m), &m, InitCaps::MAX).unwrap();
    let mut model = Model::default();
    for _ in 0..6 {
        let call = lc.begin_init().unwrap().unwrap();
        lc.finish(model.call(call)).unwrap();
    }
    let in_flight = lc.begin_init().unwrap().unwrap();
    assert_eq!(lc.abort(), Err(Error::Reentry));
    lc.finish(model.call(in_flight)).unwrap();
    // Every call returned, but initialization has not been declared finished.
    lc.abort().unwrap();
    assert_eq!(lc.state(), State::InitAborted);
    assert_eq!(lc.abort(), Err(Error::Order));
    assert_eq!(lc.begin_init(), Err(Error::Duplicate));
    assert_eq!(lc.completed(), [1, 0]);

    let mut lc = plan_with(&process(&m), &m, InitCaps::MAX).unwrap();
    let mut model = Model::default();
    for _ in 0..5 {
        let call = lc.begin_init().unwrap().unwrap();
        lc.finish(model.call(call)).unwrap();
    }
    lc.abort().unwrap();
    assert_eq!(lc.completed(), [1]);
    lc.run_fini(&mut model).unwrap();
    assert_eq!(model.calls[5..], fini_sequence()[2..]);
    assert_eq!(lc.abort(), Err(Error::Order));
}

#[test]
fn unskipped_preinit_minus_one_and_unadmitted_targets_reject_before_any_call() {
    let m = memory();
    let mut g = process(&m);
    // -1 is skipped in init/fini arrays only; here it reaches admission.
    put(&m, DATA, &[CODE, u64::MAX]);
    let err = plan_with(&g, &m, InitCaps::MAX).unwrap_err();
    assert_eq!(
        err,
        Error::Unadmitted(InitCall {
            module: 0,
            phase: Phase::Preinit,
            index: 1,
            target: GuestVa(u64::MAX),
        })
    );
    put(&m, DATA, &[CODE, 0]);
    g[1].records[1].address = STALE; // DT_FINI outside the code range
    assert!(matches!(
        plan_with(&g, &m, InitCaps::MAX).unwrap_err(),
        Error::Unadmitted(InitCall {
            module: 1,
            phase: Phase::Fini,
            ..
        })
    ));
}

#[test]
fn misaligned_overflowing_oversize_and_unmapped_arrays_reject() {
    let m = memory();
    let mut g = process(&m);
    let check =
        |g: &[Spec], want: Error| assert_eq!(plan_with(g, &m, InitCaps::MAX).unwrap_err(), want);
    g[1].records[2].address += 4;
    check(
        &g,
        Error::Address {
            module: 1,
            phase: Phase::InitArray,
        },
    );
    g[1].records[2].address -= 4;
    g[1].bias = u64::MAX - 8;
    check(
        &g,
        Error::Address {
            module: 1,
            phase: Phase::Init,
        },
    );
    g[1].bias = LIB;
    // In range of the address space, but the end overflows.
    g[0].records[1].address = u64::MAX - 15;
    check(
        &g,
        Error::Address {
            module: 0,
            phase: Phase::Preinit,
        },
    );
    // Unmapped start, and a mapped start whose end leaves the mapping.
    g[0].records[1].address = DATA + DATA_BYTES;
    assert!(matches!(
        plan_with(&g, &m, InitCaps::MAX).unwrap_err(),
        Error::Memory {
            module: 0,
            phase: Phase::Preinit,
            ..
        }
    ));
    g[0].records[1].address = DATA + DATA_BYTES - 8;
    assert!(matches!(
        plan_with(&g, &m, InitCaps::MAX).unwrap_err(),
        Error::Memory {
            module: 0,
            phase: Phase::Preinit,
            ..
        }
    ));
    g[0].records[1].address = DATA;
    g[0].records[0].values = vec![0; MAX_ARRAY_ENTRIES + 1];
    check(&g, Error::Limit);
    g[0].records[0].values = vec![0; 3];
    assert!(plan_with(&g, &m, InitCaps::MAX).is_ok());
}

#[test]
fn failure_records_the_phase_and_fini_runs_only_for_completed_modules() {
    let m = memory();
    let g = process(&m);
    // Call 3 is lib's first init array entry: nothing completed.
    let mut lc = plan_with(&g, &m, InitCaps::MAX).unwrap();
    let mut model = Model {
        fail_at: Some(3),
        ..Model::default()
    };
    let failure = Failure {
        call: init_sequence()[3],
        error: crate::Error::Host,
    };
    assert_eq!(lc.run_init(&mut model), Err(Error::Failed(failure)));
    assert_eq!(lc.state(), State::InitFailed(failure));
    assert!(lc.completed().is_empty());
    model.fail_at = None;
    lc.run_fini(&mut model).unwrap();
    assert_eq!(model.calls.len(), 4);
    assert_eq!(lc.state(), State::Finalized);

    // Call 6 is main's init array: lib completed, so only lib finalizes.
    let mut lc = plan_with(&g, &m, InitCaps::MAX).unwrap();
    let mut model = Model {
        fail_at: Some(6),
        ..Model::default()
    };
    let err = lc.run_init(&mut model).unwrap_err();
    assert!(matches!(
        err,
        Error::Failed(Failure {
            call: InitCall {
                module: 0,
                phase: Phase::InitArray,
                index: 0,
                ..
            },
            ..
        })
    ));
    assert_eq!(lc.completed(), [1]);
    assert_eq!(lc.begin_init(), Err(Error::Duplicate));
    model.fail_at = None;
    lc.run_fini(&mut model).unwrap();
    assert_eq!(model.calls[7..], fini_sequence()[2..]);

    // Boundaries: failing main's first call (5) leaves lib completed; lib's
    // last call (4) and the first preinit call (0) complete nothing.
    for (fail, completed) in [(5, &[1][..]), (4, &[]), (0, &[])] {
        let mut lc = plan_with(&g, &m, InitCaps::MAX).unwrap();
        let mut model = Model {
            fail_at: Some(fail),
            ..Model::default()
        };
        assert!(lc.run_init(&mut model).is_err());
        assert_eq!(lc.completed(), completed);
        model.fail_at = None;
        lc.run_fini(&mut model).unwrap();
        let fini = if completed.is_empty() {
            &[][..]
        } else {
            &fini_sequence()[2..]
        };
        assert_eq!(model.calls[fail + 1..], *fini);
        assert_eq!(lc.state(), State::Finalized);
    }
}

#[test]
fn fini_failure_stops_and_is_recorded() {
    let m = memory();
    let mut lc = plan_with(&process(&m), &m, InitCaps::MAX).unwrap();
    let mut model = Model {
        fail_at: Some(7 + 2),
        ..Model::default()
    };
    lc.run_init(&mut model).unwrap();
    let failure = Failure {
        call: fini_sequence()[2],
        error: crate::Error::Host,
    };
    assert_eq!(lc.run_fini(&mut model), Err(Error::Failed(failure)));
    assert_eq!(lc.state(), State::FiniFailed(failure));
    assert_eq!(model.calls.len(), 10);
    assert_eq!(lc.begin_fini(), Err(Error::Duplicate));
}

#[test]
fn reentry_duplicate_and_out_of_order_runs_are_refused() {
    let m = memory();
    let mut lc = plan_with(&process(&m), &m, InitCaps::MAX).unwrap();
    let mut model = Model::default();
    assert_eq!(lc.finish(Ok(())), Err(Error::Order));
    assert_eq!(lc.begin_fini(), Err(Error::Order));
    let first = lc.begin_init().unwrap().unwrap();
    assert_eq!(lc.state(), State::InitCall(first));
    // A constructor re-entering the lifecycle while it runs.
    assert_eq!(lc.begin_init(), Err(Error::Reentry));
    assert_eq!(lc.begin_fini(), Err(Error::Reentry));
    assert_eq!(lc.run_init(&mut model), Err(Error::Reentry));
    assert!(model.calls.is_empty());
    lc.finish(Ok(())).unwrap();
    lc.run_init(&mut model).unwrap();
    assert_eq!(model.calls, init_sequence()[1..]);
    // Every initializer ran exactly once; another run is refused.
    assert_eq!(lc.run_init(&mut model), Err(Error::Duplicate));
    let f = lc.begin_fini().unwrap().unwrap();
    assert_eq!(lc.begin_fini(), Err(Error::Reentry));
    assert_eq!(lc.begin_init(), Err(Error::Reentry));
    lc.finish(Ok(())).unwrap();
    assert_eq!(f, fini_sequence()[0]);
    lc.run_fini(&mut model).unwrap();
    assert_eq!(lc.run_fini(&mut model), Err(Error::Duplicate));
    assert_eq!(lc.begin_init(), Err(Error::Duplicate));
    assert_eq!(lc.finish(Ok(())), Err(Error::Order));
    // The model made every call except the two driven by hand.
    assert_eq!(model.calls.len(), 6 + 4);
}

#[test]
fn caps_hold_at_the_limit_and_reject_one_past_it() {
    let m = memory();
    // 64 modules in one chain: the iterative walk handles full depth.
    let chain: Vec<Vec<usize>> = (0..MAX_INIT_MODULES)
        .map(|i| {
            if i + 1 < MAX_INIT_MODULES {
                vec![i + 1]
            } else {
                vec![]
            }
        })
        .collect();
    let refs: Vec<&[usize]> = chain.iter().map(Vec::as_slice).collect();
    let g = graph(&refs);
    let want: Vec<usize> = (0..MAX_INIT_MODULES).rev().collect();
    assert_eq!(plan_with(&g, &m, InitCaps::MAX).unwrap().order(), want);
    let mut over = graph(&refs);
    over[MAX_INIT_MODULES - 1].needed.push(MAX_INIT_MODULES);
    over.push(spec(false, &[]));
    assert_eq!(
        plan_with(&over, &m, InitCaps::MAX).unwrap_err(),
        Error::Limit
    );
    let caps = |modules, edges, entries| InitCaps {
        modules,
        edges,
        entries,
    };
    for bad in [
        caps(MAX_INIT_MODULES + 1, 0, 0),
        caps(64, MAX_INIT_EDGES + 1, 0),
        caps(64, 0, MAX_INIT_ENTRIES + 1),
    ] {
        assert_eq!(
            plan_with(&graph(&[&[]]), &m, bad).unwrap_err(),
            Error::Limit
        );
    }
    // Edges: 4 in the diamond.
    let diamond = graph(&[&[1, 2], &[3], &[3], &[]]);
    assert!(plan_with(&diamond, &m, caps(4, 4, 0)).is_ok());
    assert_eq!(
        plan_with(&diamond, &m, caps(4, 3, 0)).unwrap_err(),
        Error::Limit
    );
    assert_eq!(
        plan_with(&diamond, &m, caps(3, 4, 0)).unwrap_err(),
        Error::Limit
    );
    // Entries: process() declares 4 + 1 + 3 + 5 + 3 = 16.
    let g = process(&m);
    assert!(plan_with(&g, &m, caps(2, 1, 16)).is_ok());
    assert_eq!(plan_with(&g, &m, caps(2, 1, 15)).unwrap_err(), Error::Limit);
}
#[test]
fn main_at_each_position_and_failed_prefix_finalization() {
    for main in 0..4 {
        let mut specs: Vec<_> = (0..4).map(|i| spec(i == main, &[])).collect();
        specs[main].needed = (0..4).filter(|i| *i != main).collect();
        for (i, s) in specs.iter_mut().enumerate() {
            s.records = vec![
                rec(DT_INIT, CODE + 16 * i as u64, 0),
                rec(DT_FINI, CODE + 16 * i as u64 + 8, 0),
            ];
        }
        let mut life = Lifecycle::with_main_owner(
            &modules(&specs),
            &memory(),
            InitCaps::MAX,
            MainOwner::EntryOwnsInitFini,
            admitted,
        )
        .unwrap();
        let expected: Vec<_> = (0..4).rev().filter(|i| *i != main).collect();
        assert_eq!(life.order(), expected);
        assert_eq!(life.completed(), []);
        let mut caller = Model {
            fail_at: Some(1),
            ..Default::default()
        };
        assert!(matches!(life.run_init(&mut caller), Err(Error::Failed(_))));
        assert_eq!(life.completed(), &expected[..1]);
        assert_eq!(life.begin_init(), Err(Error::Duplicate));
        caller.fail_at = None;
        life.run_fini(&mut caller).unwrap();
        assert_eq!(caller.calls.len(), 3);
        assert_eq!(caller.calls[2].module, expected[0]);
        assert_eq!(caller.calls[2].phase, Phase::Fini);
        assert!(caller.calls.iter().all(|c| c.module != main));
        assert_eq!(life.main_owner(), MainOwner::EntryOwnsInitFini);
        assert_eq!(life.state(), State::Finalized);
        assert_eq!(life.begin_fini(), Err(Error::Duplicate));
    }
}

#[test]
fn delegation_does_not_skip_nonzero_index_main_validation() {
    let mut specs = graph_at(&[&[], &[0]], 1);
    let m = memory();
    let make = |s: &[Spec], caps| {
        Lifecycle::with_main_owner(
            &modules(s),
            &m,
            caps,
            MainOwner::EntryOwnsInitFini,
            admitted,
        )
    };
    specs[1].records = vec![rec(DT_INIT, CODE, 0), rec(DT_INIT, CODE, 0)];
    assert_eq!(
        make(&specs, InitCaps::MAX).unwrap_err(),
        Error::Record { module: 1 }
    );
    for tag in [DT_PREINIT_ARRAY, DT_INIT_ARRAY, DT_FINI_ARRAY] {
        specs[1].records = vec![rec(tag, DATA, 1)];
        assert_eq!(
            make(&specs, InitCaps::MAX).unwrap_err(),
            Error::MainOwnership
        );
        assert_eq!(
            make(
                &specs,
                InitCaps {
                    entries: 0,
                    ..InitCaps::MAX
                }
            )
            .unwrap_err(),
            Error::Limit
        );
    }
    specs[1].records.clear();
    assert_eq!(
        make(
            &specs,
            InitCaps {
                modules: 1,
                ..InitCaps::MAX
            }
        )
        .unwrap_err(),
        Error::Limit
    );
    assert_eq!(
        make(
            &specs,
            InitCaps {
                edges: 0,
                ..InitCaps::MAX
            }
        )
        .unwrap_err(),
        Error::Limit
    );
    specs[0].role = Role::Main;
    assert_eq!(make(&specs, InitCaps::MAX).unwrap_err(), Error::MainModule);
}

#[test]
fn main_only_delegation_admits_no_calls_and_claims_no_completion() {
    let mut specs = graph(&[&[]]);
    specs[0].records = vec![rec(DT_INIT, u64::MAX, 0), rec(DT_FINI, u64::MAX, 0)];
    let mut life = Lifecycle::with_main_owner(
        &modules(&specs),
        &memory(),
        InitCaps::MAX,
        MainOwner::EntryOwnsInitFini,
        |_| panic!("delegated function was admitted as loader work"),
    )
    .unwrap();
    assert!(life.completed().is_empty());
    assert_eq!(life.begin_fini(), Err(Error::Order));
    assert_eq!(life.begin_init(), Ok(None));
    assert_eq!(life.state(), State::Initialized);
    assert_eq!(life.begin_init(), Err(Error::Duplicate));
    assert_eq!(life.begin_fini(), Ok(None));
    assert_eq!(life.state(), State::Finalized);
    assert!(life.completed().is_empty());
}
