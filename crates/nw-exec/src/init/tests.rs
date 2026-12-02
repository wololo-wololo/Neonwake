use super::*;
use nw_memory::{Backend, ByteRange, Protection};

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

/// Recording model: admits the code range, fails the call numbered `fail_at`.
#[derive(Default)]
struct Model {
    calls: Vec<InitCall>,
    fail_at: Option<usize>,
}
impl InitCaller for Model {
    fn admit(&self, target: GuestVa) -> bool {
        (CODE..CODE + CODE_BYTES).contains(&target.0)
    }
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
    ordinal: usize,
    bias: u64,
    needed: Vec<usize>,
    records: Vec<Initialization>,
}
fn spec(main: bool, needed: &[usize]) -> Spec {
    Spec {
        role: if main { Role::Main } else { Role::Shared },
        ordinal: 0,
        bias: 0,
        needed: needed.to_vec(),
        records: Vec::new(),
    }
}
/// Module 0 is main; ordinals are positions unless a spec overrides them.
fn graph(needed: &[&[usize]]) -> Vec<Spec> {
    needed
        .iter()
        .enumerate()
        .map(|(i, n)| Spec {
            ordinal: i,
            ..spec(i == 0, n)
        })
        .collect()
}
fn modules(specs: &[Spec]) -> Vec<InitModule<'_>> {
    specs
        .iter()
        .map(|s| InitModule {
            placement: ModulePlacement {
                ordinal: s.ordinal,
                role: s.role,
                bias: s.bias,
            },
            needed: &s.needed,
            records: &s.records,
        })
        .collect()
}
fn plan_with(specs: &[Spec], m: &Memory, caps: InitCaps) -> Result<Lifecycle, Error> {
    Lifecycle::new(&modules(specs), m, caps, &Model::default())
}
fn plan(specs: &[Spec]) -> Result<Lifecycle, Error> {
    plan_with(specs, &memory(), InitCaps::MAX)
}
fn order(needed: &[&[usize]]) -> Vec<usize> {
    plan(&graph(needed)).unwrap().order().to_vec()
}

/// Independent recursive statement of the documented rule.
fn oracle(needed: &[Vec<usize>]) -> Vec<usize> {
    fn visit(m: usize, needed: &[Vec<usize>], seen: &mut [bool], out: &mut Vec<usize>) {
        if std::mem::replace(&mut seen[m], true) {
            return;
        }
        for &d in needed[m].iter().rev() {
            visit(d, needed, seen, out);
        }
        out.push(m);
    }
    let mut seen = vec![false; needed.len()];
    let mut out = Vec::new();
    for root in (1..needed.len()).rev().chain([0]) {
        visit(root, needed, &mut seen, &mut out);
    }
    out
}
/// Order-free property: a permutation, every dependency first, main last.
fn valid(order: &[usize], needed: &[Vec<usize>]) -> bool {
    let mut at = vec![usize::MAX; needed.len()];
    for (p, &m) in order.iter().enumerate() {
        if at[m] != usize::MAX {
            return false;
        }
        at[m] = p;
    }
    order.len() == needed.len()
        && order.last() == Some(&0)
        && (0..needed.len()).all(|m| needed[m].iter().all(|&d| at[d] < at[m]))
}

#[test]
fn chain_diamond_and_forest_orders_put_dependencies_first_and_main_last() {
    // main -> 1 -> 2 -> 3
    assert_eq!(order(&[&[1], &[2], &[3], &[]]), [3, 2, 1, 0]);
    // Diamond: main needs 1 and 2; both need 3. Roots in reverse input
    // (load) order visit 3, 2, 1 before main, whatever main declares.
    assert_eq!(order(&[&[1, 2], &[3], &[3], &[]]), [3, 2, 1, 0]);
    assert_eq!(order(&[&[2, 1], &[3], &[3], &[]]), [3, 2, 1, 0]);
    // Root 3 needs 1 and 2: the last declared dependency is visited first.
    assert_eq!(order(&[&[3], &[], &[], &[1, 2]]), [2, 1, 3, 0]);
    assert_eq!(order(&[&[3], &[], &[], &[2, 1]]), [1, 2, 3, 0]);
    // Forest: 3 and 4 are unreachable from main; roots in reverse input order.
    assert_eq!(order(&[&[1], &[], &[], &[2], &[]]), [4, 2, 3, 1, 0]);
    // Duplicate edges (an import and a DT_NEEDED to one provider) are harmless.
    assert_eq!(order(&[&[1, 1], &[]]), [1, 0]);
    assert_eq!(order(&[&[]]), [0]);
}

#[test]
fn random_acyclic_sets_match_the_recursive_oracle() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    for _ in 0..2000 {
        let count = 1 + next(10) as usize;
        // Edges only to higher positions: acyclic, and never onto main (0).
        let needed: Vec<Vec<usize>> = (0..count)
            .map(|m| {
                let higher = (count - m - 1) as u64;
                let edges = if higher == 0 { 0 } else { next(4) };
                (0..edges).map(|_| m + 1 + next(higher) as usize).collect()
            })
            .collect();
        let refs: Vec<&[usize]> = needed.iter().map(Vec::as_slice).collect();
        let got = order(&refs);
        assert_eq!(got, oracle(&needed), "{needed:?}");
        assert!(valid(&got, &needed), "{needed:?}");
    }
}

#[test]
fn cycles_are_rejected_naming_the_cycle() {
    assert_eq!(
        plan(&graph(&[&[1], &[1]])).unwrap_err(),
        Error::Cycle([1].into())
    );
    // 1 -> 2 -> 3 -> 1. Root 3 is visited first.
    let err = plan(&graph(&[&[1], &[2], &[3], &[1]])).unwrap_err();
    assert_eq!(err, Error::Cycle([3, 1, 2].into()));
    assert_eq!(err.code(), "init-dependency-cycle");
    // A cycle beside an acyclic prefix names only the cycle.
    let err = plan(&graph(&[&[1], &[2], &[3], &[4], &[3]])).unwrap_err();
    assert_eq!(err, Error::Cycle([4, 3].into()));
}

#[test]
fn set_shape_is_checked_before_ordering() {
    let mut dup = graph(&[&[1], &[]]);
    dup[1].ordinal = 0;
    assert_eq!(
        plan(&dup).unwrap_err(),
        Error::DuplicateModule { ordinal: 0 }
    );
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
    assert_eq!(
        plan(&graph(&[&[], &[0]])).unwrap_err(),
        Error::Dependency { module: 1 }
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
    over.push(Spec {
        ordinal: MAX_INIT_MODULES,
        ..spec(false, &[])
    });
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
