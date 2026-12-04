//! The main-CRT startup profile and its argument getters (#140), on
//! authored fixtures: a CRT-shaped entry, an entry-owned main DT_INIT and a
//! C-library-shaped companion initializer. No target bytes are used.
use super::*;
use nw_exec::{
    init::{self, CallerProfile, InitCaps, InitModule, Lifecycle, MainOwner, State},
    machine::CLEANUP_STUB,
    services::{InitializedEntry, StartupError, run_initialized_machine_session},
};
use nw_loader::container::{
    dynamic::Initialization,
    sparse::{ModulePlacement, Role},
};

const GETTERS: [Service; 2] = [Service::ProcessArgc, Service::ProcessArgv];
const MAIN_INIT: usize = 0x100;
const COMPANION_INIT: usize = 0x180;
const COMPANION_ARRAY: usize = 0x1c0;
const STUB: usize = 0x200;
/// The pointer main stores into `argv[0]`.
const ARGV0: u64 = 0x5151_0000;
/// Data words, as offsets from the data page.
const BLOCK: u64 = 0;
const RSI: u64 = 8;
const MAIN_INITS: u64 = 16;
const ARGV: u64 = 32;
const ARGC: u64 = 40;
const SLOT0: u64 = 48;
const SLOT1: u64 = 56;
const COMPANION_ARGS: u64 = 64;
/// The companion's one-entry DT_INIT_ARRAY, relocated, in the code page.
const ARRAY: usize = 0x1f0;

#[derive(Clone, Copy, PartialEq)]
enum Companion {
    /// Forwards (RDI, RSI) to a nonnull RDX callback, else returns 0.
    CLibrary,
    /// EAX 0 with RAX's upper half set: still status 0.
    UpperHalf,
    /// Status 1.
    Nonzero,
}

fn call_rel(asm: &mut Code, target: usize) {
    let next = asm.0.len() + 5;
    asm.emit(&[0xe8]);
    asm.emit(&((target as i64 - next as i64) as i32).to_le_bytes());
}

/// `_start`: keeps RDI/RSI, calls the cleanup in RSI and main's DT_INIT
/// itself, then main stores `argv[0]` (and, with `rewrite`, argc 7) in the
/// block and reads both back through the getters.
fn crt(companion: Companion, rewrite: bool) -> impl FnOnce(u64, u64, u64) -> Code {
    move |base, data, _| {
        let mut asm = Code::default();
        asm.begin();
        asm.imm(1, data + BLOCK);
        asm.emit(&[0x48, 0x89, 0x39]); // mov [rcx],rdi
        asm.imm(1, data + RSI);
        asm.emit(&[0x48, 0x89, 0x31]); // mov [rcx],rsi
        asm.emit(&[0xff, 0xd6]); // call rsi
        call_rel(&mut asm, MAIN_INIT);
        asm.load_rax(data + BLOCK);
        asm.emit(&[0x48, 0x8d, 0x50, 0x08]); // lea rdx,[rax+8]
        asm.imm(1, ARGV0);
        asm.emit(&[0x48, 0x89, 0x0a]); // mov [rdx],rcx
        if rewrite {
            asm.imm(1, 7);
            asm.emit(&[0x48, 0x89, 0x08]); // mov [rax],rcx
        }
        asm.call(1);
        asm.save_rax(data + ARGV);
        asm.emit(&[0x48, 0x8b, 0x10]); // mov rdx,[rax]
        asm.emit(&[0x48, 0x8b, 0x40, 0x08]); // mov rax,[rax+8]
        asm.imm(1, data + SLOT0);
        asm.emit(&[0x48, 0x89, 0x11]); // mov [rcx],rdx
        asm.imm(1, data + SLOT1);
        asm.emit(&[0x48, 0x89, 0x01]); // mov [rcx],rax
        asm.call(0);
        asm.save_rax(data + ARGC);
        asm.imm(0, 0x55);
        asm.end();

        asm.at(MAIN_INIT);
        asm.imm(1, data + MAIN_INITS);
        asm.emit(&[0x48, 0xff, 0x01, 0xc3]); // inc qword [rcx]; ret

        asm.at(COMPANION_INIT);
        asm.imm(1, data + COMPANION_ARGS);
        asm.emit(&[0x48, 0x89, 0x39]); // mov [rcx],rdi
        asm.emit(&[0x48, 0x89, 0x71, 0x08]); // mov [rcx+8],rsi
        asm.emit(&[0x48, 0x89, 0x51, 0x10]); // mov [rcx+16],rdx
        match companion {
            // test rdx,rdx; jz +2; jmp rdx; xor eax,eax; ret
            Companion::CLibrary => {
                asm.emit(&[0x48, 0x85, 0xd2, 0x74, 0x02, 0xff, 0xe2, 0x31, 0xc0, 0xc3])
            }
            Companion::UpperHalf => {
                asm.imm(0, 1 << 32);
                asm.emit(&[0xc3]);
            }
            Companion::Nonzero => asm.emit(&[0xb8, 1, 0, 0, 0, 0xc3]),
        }
        // An array entry returns nothing: its RAX (1) is never a status.
        asm.at(COMPANION_ARRAY);
        asm.emit(&[0xb8, 1, 0, 0, 0, 0xc3]); // mov eax,1; ret
        asm.at(ARRAY);
        asm.emit(&(base + COMPANION_ARRAY as u64).to_le_bytes());
        asm.at(STUB);
        asm.emit(&CLEANUP_STUB);
        asm
    }
}

/// The fixture's authored no-op cleanup.
fn stub(s: &Setup) -> GuestVa {
    GuestVa(s.base + STUB as u64)
}

fn setup(native: bool, companion: Companion, rewrite: bool) -> Setup {
    let mut initial = vec![0xa5; 96];
    initial[MAIN_INITS as usize..][..8].fill(0);
    Setup::new(native, 1, GETTERS.len(), &initial, crt(companion, rewrite))
}

fn lifecycle(s: &Setup, owner: MainOwner) -> Lifecycle {
    let main = [Initialization {
        tag: 12,
        address: s.base + MAIN_INIT as u64,
        values: vec![],
    }];
    let companion = [
        Initialization {
            tag: 12,
            address: s.base + COMPANION_INIT as u64,
            values: vec![],
        },
        Initialization {
            tag: 25,
            address: s.base + ARRAY as u64,
            values: vec![0],
        },
    ];
    let module = |ordinal, role, needed, records| InitModule {
        placement: ModulePlacement {
            ordinal,
            role,
            bias: 0,
        },
        needed,
        records,
    };
    let modules = [
        module(0, Role::Main, &[1][..], &main[..]),
        module(1, Role::Shared, &[], &companion),
    ];
    Lifecycle::with_main_owner(&modules, &s.memory, InitCaps::MAX, owner, |_| true).unwrap()
}

#[test]
fn crt_profile_runs_the_companion_once_and_getters_share_the_writable_block() {
    for native in [false, true] {
        for (argv, rewrite) in [
            (&[][..], false),
            (&[&b"title"[..]][..], false),
            (&[][..], true),
        ] {
            for companion in [Companion::CLibrary, Companion::UpperHalf] {
                let s = setup(native, companion, rewrite);
                let mut life = lifecycle(&s, MainOwner::EntryOwnsInitFini);
                // Only the companion's DT_INIT and array are the loader's.
                assert_eq!(life.init_calls().len(), 2);
                let profiles = [None, Some(CallerProfile::C_LIBRARY)];
                let startup = InitializedEntry::crt(
                    &s.machine,
                    GuestVa(s.base),
                    argv,
                    stub(&s),
                    &mut life,
                    &profiles,
                )
                .unwrap();
                let actual = run_initialized_machine_session(
                    &s.machine,
                    &s.coordinator,
                    s.dispatcher(&GETTERS, false),
                    &s.pool,
                    startup,
                    RUN,
                );
                assert_eq!(actual, Ok(0x55));
                assert_eq!(life.state(), State::Initialized);
                assert_eq!(life.completed(), [1]);
                // The companion saw exactly (0, 0, 0); main's DT_INIT ran
                // once, from the CRT; RSI was the admitted cleanup.
                assert_eq!([0, 8, 16].map(|o| s.word(COMPANION_ARGS + o)), [0; 3]);
                assert_eq!(s.word(MAIN_INITS), 1);
                assert_eq!(s.word(RSI), s.base + STUB as u64);
                // The getters answer from the entry block itself: the argv
                // vector main received and wrote, still terminated, and the
                // count stored there.
                let block = s.word(BLOCK);
                assert_eq!(s.word(ARGV), block + 8);
                assert_eq!((s.word(SLOT0), s.word(SLOT1)), (ARGV0, 0));
                let argc = if rewrite { 7 } else { argv.len() as u64 };
                assert_eq!(s.word(ARGC), argc);
                s.done(None);
            }
        }
    }
}

#[test]
fn crt_profile_refuses_an_unproven_caller_a_wrong_status_and_a_loader_owned_main_init() {
    for native in [false, true] {
        // A loader that would also run main's DT_INIT.
        let s = setup(native, Companion::CLibrary, false);
        let mut life = lifecycle(&s, MainOwner::Loader);
        assert!(matches!(
            InitializedEntry::crt(&s.machine, GuestVa(s.base), &[], stub(&s), &mut life, &[]),
            Err(StartupError::Initialization(init::Error::MainOwnership))
        ));
        s.coordinator.cancel();

        for (companion, profiles) in [
            // No verified caller convention for the companion.
            (Companion::CLibrary, [None, None]),
            (Companion::Nonzero, [None, Some(CallerProfile::C_LIBRARY)]),
        ] {
            let s = setup(native, companion, false);
            let mut life = lifecycle(&s, MainOwner::EntryOwnsInitFini);
            let startup = InitializedEntry::crt(
                &s.machine,
                GuestVa(s.base),
                &[],
                stub(&s),
                &mut life,
                &profiles,
            )
            .unwrap();
            let actual = run_initialized_machine_session(
                &s.machine,
                &s.coordinator,
                s.dispatcher(&GETTERS, false),
                &s.pool,
                startup,
                RUN,
            );
            if companion == Companion::Nonzero {
                assert!(matches!(
                    actual,
                    Err(StartupError::Initialization(init::Error::Failed(f)))
                        if f.error == Error::InitStatus && f.call.module == 1
                ));
                assert!(matches!(life.state(), State::InitFailed(_)));
                // The companion ran with the profile's registers; the entry did not.
                assert_eq!(s.word(COMPANION_ARGS), 0);
                s.done(Some(Error::InitStatus));
            } else {
                assert!(matches!(
                    actual,
                    Err(StartupError::Initialization(init::Error::Unadmitted(c))) if c.module == 1
                ));
                assert_eq!(life.state(), State::InitAborted);
                assert_eq!(s.word(COMPANION_ARGS), u64::from_le_bytes([0xa5; 8]));
                s.done(Some(Error::MissingFunction));
            }
            assert_eq!(s.word(BLOCK), u64::from_le_bytes([0xa5; 8]));
            assert_eq!(s.word(MAIN_INITS), 0);
        }
    }
}

#[test]
fn cleanup_is_callable_code_never_null_data_or_an_import_slot() {
    for native in [false, true] {
        let s = setup(native, Companion::CLibrary, false);
        let refused = |machine: &Machine, at: u64| {
            let mut life = lifecycle(&s, MainOwner::EntryOwnsInitFini);
            InitializedEntry::crt(machine, GuestVa(s.base), &[], GuestVa(at), &mut life, &[]).err()
        };
        assert_eq!(refused(&s.machine, stub(&s).0), None);
        for at in [
            0,
            u64::from(IMPORT),
            s.base + PAGE,
            s.base + STUB as u64 + CLEANUP_STUB.len() as u64,
        ] {
            assert_eq!(
                refused(&s.machine, at),
                Some(StartupError::Execution(Error::MissingFunction)),
                "{at:#x}"
            );
        }
        s.coordinator.cancel();
        // Retained code at address 0 is still never a cleanup.
        let memory = Memory::with_backend(
            1 << 20,
            if native {
                Backend::Host
            } else {
                Backend::Model
            },
        );
        let backing = memory.allocate(PAGE as usize).unwrap();
        let map = memory
            .map(range(0, PAGE), backing, 0, Protection::ReadWrite)
            .unwrap();
        memory.write_exact(GuestVa(0), &CLEANUP_STUB).unwrap();
        memory.protect(map, Protection::Read).unwrap();
        let low = Machine::from_ranges(&memory, &[range(0, 1)], &[]).unwrap();
        assert_eq!(
            refused(&low, 0),
            Some(StartupError::Execution(Error::MissingFunction))
        );
    }
}

#[test]
fn crt_cleanup_must_be_callable_on_the_machine_running_the_session() {
    for native in [false, true] {
        let s = setup(native, Companion::CLibrary, false);
        let mut life = lifecycle(&s, MainOwner::EntryOwnsInitFini);
        let profiles = [None, Some(CallerProfile::C_LIBRARY)];
        let startup = InitializedEntry::crt(
            &s.machine,
            GuestVa(s.base),
            &[],
            stub(&s),
            &mut life,
            &profiles,
        )
        .unwrap();
        let imports = [0, 1].map(|id| (GuestVa(u64::from(IMPORT + id * 16)), ImportId(id)));
        let machine =
            Machine::from_ranges(&s.memory, &[range(s.base, STUB as u64)], &imports).unwrap();
        assert_eq!(
            run_initialized_machine_session(
                &machine,
                &s.coordinator,
                s.dispatcher(&GETTERS, false),
                &s.pool,
                startup,
                RUN,
            ),
            Err(StartupError::Execution(Error::MissingFunction))
        );
        assert_eq!(life.state(), State::Initializing);
        // Preflight failed before the driver took ownership, so inspect
        // through a participant rather than bypassing the canonical port.
        let mut observer = s.coordinator.enter().unwrap();
        let mut arguments = [0; 8];
        let mut inits = [0; 8];
        observer
            .read(GuestVa(s.base + PAGE + COMPANION_ARGS), &mut arguments)
            .unwrap();
        observer
            .read(GuestVa(s.base + PAGE + MAIN_INITS), &mut inits)
            .unwrap();
        assert_eq!(arguments, [0xa5; 8]);
        assert_eq!(inits, [0; 8]);
        drop(observer);
        s.coordinator.cancel();
    }
}

#[test]
fn argument_getters_without_an_entry_block_stop_the_session() {
    for native in [false, true] {
        for import in [0, 1] {
            let s = Setup::new(native, 1, GETTERS.len(), &[], |_, _, _| {
                let mut asm = Code::default();
                asm.begin();
                asm.call(import);
                asm.end();
                asm
            });
            assert_eq!(
                s.run(s.dispatcher(&GETTERS, false), RUN),
                Err(Error::UnsupportedProfile)
            );
            s.done(Some(Error::UnsupportedProfile));
        }
    }
}
