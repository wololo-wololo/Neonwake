//! Authored #145 fixtures: the deferred-stop diagnostic policy through one
//! retained owner. Independently built containers; no private input.
use nw_exec::{
    Error,
    linking::{StaticTls, TlsProfile},
    machine::Phase,
    services::{ReadLimits, Registry, RunLimits, catalog::Catalog, waits::Limits},
    startup::{Profile, StartupOwner},
    tls::{Arg, EntryKind, EntryRequest, PoolConfig, TlsCaps, TlsLayout},
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::{
    binding::{DEFERRED_STRIDE, Resolution},
    sparse::{
        LAYOUT_PAGE, ModuleInput, ModulePlacement, Role, SparseProcessPlan,
        linked::services::Layout,
    },
    test_fixtures::*,
};
use nw_memory::{Backend, ByteRange, GuestVa};
use std::{num::NonZeroU64, time::Duration};

const BIAS: u64 = 0x2_0000_0000;
const POOL: u64 = 0x3_0000_0000;
const SERVICE_BASE: u64 = 0x1000_0000;
const STOPS: u64 = 0x2000_0000;
const RUN: RunLimits = RunLimits {
    steps_per_thread: 10_000,
    timeout: Duration::from_secs(5),
    quiescence_timeout: Duration::from_secs(5),
};

/// An empty catalog: nothing is covered or bound, so every requirement of
/// the fixture stays missing.
fn catalog() -> Catalog {
    Catalog::new(Registry::new(&[]).unwrap(), &[], &[], &[], &[], 1 << 20).unwrap()
}

/// A missing function (row 1) used by JUMP_SLOT and a missing object
/// (row 2) used by GLOB_DAT.
fn spec() -> Spec {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    let mut object = Sym::import();
    object.name = b"BCDEFGHIJKL#B#C".to_vec();
    object.kind = 1;
    spec.symbols.push(object);
    spec.relocs = vec![(7, 1), (6, 2)];
    spec
}

fn plan(inputs: &[Vec<u8>]) -> SparseProcessPlan<'_> {
    let modules: Vec<_> = inputs
        .iter()
        .map(|bytes| ModuleInput {
            bytes,
            placement: ModulePlacement {
                ordinal: 3,
                role: Role::Main,
                bias: BIAS,
            },
        })
        .collect();
    SparseProcessPlan::new(&modules, Backend::Model, Default::default())
        .unwrap()
        .with_memory_headroom(1 << 20)
        .unwrap()
}

fn input(code: Vec<u8>) -> Vec<Vec<u8>> {
    vec![bytes_with(
        &spec(),
        Role::Main,
        &[],
        &Extras {
            code,
            ..Default::default()
        },
    )]
}

/// Biased relocation targets of an authored build whose code has `len` bytes.
fn slots(len: usize) -> Vec<u64> {
    let inputs = input(vec![0x90; len]);
    plan(&inputs).modules()[0]
        .metadata()
        .relocations()
        .iter()
        .map(|r| BIAS + r.target)
        .collect()
}

fn layout() -> Layout {
    Layout::with_deferred_stops(
        GuestVa(SERVICE_BASE),
        &[ByteRange::new(GuestVa(POOL), 16 << 20).unwrap()],
        GuestVa(STOPS),
    )
    .unwrap()
}

fn owner(inputs: &[Vec<u8>]) -> StartupOwner<'_> {
    let image = plan(inputs)
        .link_diagnostic_with_services(
            Default::default(),
            StaticTls::new(
                TlsLayout::FREEBSD_AMD64,
                TlsCaps::MAX,
                TlsProfile::CommonSubset,
            ),
            catalog(),
            layout(),
        )
        .unwrap();
    assert_eq!(image.usage().deferred_entries, 2);
    assert_eq!(
        image.bindings()[1],
        Resolution::Deferred {
            entry: GuestVa(STOPS)
        }
    );
    StartupOwner::admit(
        image,
        Profile::new(PoolConfig {
            base: GuestVa(POOL),
            slots: 2,
            stack_bytes: LAYOUT_PAGE,
            guard_bytes: LAYOUT_PAGE,
        }),
    )
    .unwrap()
}

fn run(owner: &mut StartupOwner<'_>) -> nw_exec::machine::Failure {
    let kernel = Kernel::new(false);
    let dispatcher = owner
        .dispatcher(
            kernel.services(),
            GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap()),
            Limits::DEFAULT,
            ReadLimits {
                sync_max: 0,
                slice: 4096,
                workers: 1,
                buffers: 2,
            },
        )
        .unwrap();
    let entry = EntryRequest {
        target: owner.entry(),
        kind: EntryKind::Call,
        args: [Arg::Value(0); 6],
        block: None,
    };
    let failure = owner.run(dispatcher, &entry, RUN).unwrap_err();
    failure.execution.expect("a guest execution stop").failure
}

/// `mov rcx,slot; mov rax,[rcx]; <tail>`.
fn load(slot: u64, tail: &[u8]) -> Vec<u8> {
    let mut c = vec![0x48, 0xb9];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8b, 0x01]);
    c.extend_from_slice(tail);
    c
}

/// `sub rsp,8; mov rcx,slot; mov rax,[rcx]; call rax; add rsp,8; ret`.
fn call(slot: u64) -> Vec<u8> {
    let mut c = vec![0x48, 0x83, 0xec, 8];
    c.extend(load(slot, &[0xff, 0xd0, 0x48, 0x83, 0xc4, 8, 0xc3]));
    c
}

#[test]
fn a_call_through_a_deferred_function_slot_stops_at_its_entry_after_real_instructions() {
    let len = call(0).len();
    let inputs = input(call(slots(len)[0]));
    let mut owner = owner(&inputs);
    // Only the function row is callable; the object row is a data address.
    assert_eq!(owner.deferred_imports(), 1);
    assert!(owner.services().is_empty());
    let failure = run(&mut owner);
    assert_eq!(failure.error, Error::MissingImport);
    assert_eq!(failure.phase, Phase::Import);
    assert_eq!(failure.pc, GuestVa(STOPS));
    // sub, mov, mov and the call retired before the import was refused.
    assert_eq!(failure.steps, 4);
    assert!(failure.budget_used > failure.steps);
    owner.close().unwrap();
}

#[test]
fn a_read_through_a_deferred_object_slot_stops_at_the_reading_instruction() {
    // ... then `mov rax,[rax]; ret`: the object's own entry is never mapped.
    let tail = [0x48, 0x8b, 0x00, 0xc3];
    let len = load(0, &tail).len();
    let inputs = input(load(slots(len)[1], &tail));
    let mut owner = owner(&inputs);
    let failure = run(&mut owner);
    assert!(matches!(failure.error, Error::Memory(_)), "{failure:?}");
    assert_eq!(failure.phase, Phase::Instruction);
    // The third instruction, after the 10-byte and 3-byte moves.
    assert_eq!(failure.pc, GuestVa(owner.entry().0 + 13));
    assert_eq!(failure.steps, 2);
    owner.close().unwrap();
}

#[test]
fn a_jump_to_a_deferred_object_entry_is_refused_at_the_jump() {
    // A transfer to the object's entry (one page after the function's) is
    // not an admitted import, so the transferring instruction is refused.
    let tail = [0xff, 0xe0];
    let len = load(0, &tail).len();
    let inputs = input(load(slots(len)[1], &tail));
    let mut owner = owner(&inputs);
    assert_eq!(
        owner.image().deferred_row(GuestVa(STOPS + DEFERRED_STRIDE)),
        Some(2)
    );
    let failure = run(&mut owner);
    assert_eq!(failure.error, Error::Range);
    assert_eq!(failure.phase, Phase::Instruction);
    // The jump itself: its target is neither admitted code nor an import.
    assert_eq!(failure.pc, GuestVa(owner.entry().0 + 13));
    assert_eq!(failure.steps, 2);
    owner.close().unwrap();
}

#[test]
fn callable_deferred_entries_above_the_machine_import_cap_refuse_admission() {
    // One more distinct missing function than the Machine's import table
    // holds; none is referenced, so linking itself succeeds.
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-";
    let mut spec = spec();
    spec.relocs.clear();
    spec.symbols.clear();
    for i in 0..=nw_exec::machine::MAX_CODE_RANGES {
        let mut name = *b"ZZZZZZZZZZZ#B#C";
        let mut n = i;
        for digit in name[..4].iter_mut().rev() {
            *digit = DIGITS[n % 64];
            n /= 64;
        }
        let mut function = Sym::import();
        function.name = name.to_vec();
        spec.symbols.push(function);
    }
    let inputs = vec![bytes_with(&spec, Role::Main, &[], &Extras::default())];
    let image = plan(&inputs)
        .link_diagnostic_with_services(
            Default::default(),
            StaticTls::new(
                TlsLayout::FREEBSD_AMD64,
                TlsCaps::MAX,
                TlsProfile::CommonSubset,
            ),
            catalog(),
            layout(),
        )
        .unwrap();
    assert_eq!(
        image.usage().deferred_entries,
        nw_exec::machine::MAX_CODE_RANGES + 1
    );
    let error = StartupOwner::admit(
        image,
        Profile::new(PoolConfig {
            base: GuestVa(POOL),
            slots: 2,
            stack_bytes: LAYOUT_PAGE,
            guard_bytes: LAYOUT_PAGE,
        }),
    )
    .err()
    .unwrap();
    assert_eq!(error.cause, nw_exec::startup::Error::Imports);
    assert_eq!(error.cleanup, None);
}
