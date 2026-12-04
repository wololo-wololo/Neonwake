use super::*;
use nw_exec::services::MAX_PROCESS_EXIT_CALLBACKS;

const REGISTER: Service = Service::CxaExitRegister;
const FINALIZE: Service = Service::CxaExitFinalize;
const MARK: u64 = 0x78a9_bcde_e1f2_3456;
const ROUTINE: usize = 0x3000;
const NESTED: usize = 0x3100;
const DSO_A: u64 = 0x246;
const DSO_B: u64 = 0x567;

fn register(code: &mut Code, function: u64, context: u64, dso: u64) {
    code.imm(7, function); // RDI, RSI, RDX
    code.imm(6, context);
    code.imm(2, dso);
    code.call(0);
}

fn finalize(code: &mut Code, dso: u64) {
    code.imm(7, dso);
    code.call(1);
}

/// Append the supplied RDI value to the canonical guest log at `data`.
pub(super) fn record(code: &mut Code, data: u64) {
    code.imm(1, data);
    code.emit(&[
        0x48, 0x8b, 0x01, // mov rax,[rcx]
        0x48, 0x89, 0x7c, 0xc1, 0x08, // mov [rcx+rax*8+8],rdi
        0x48, 0xff, 0xc0, // inc rax
        0x48, 0x89, 0x01, // mov [rcx],rax
    ]);
}

pub(super) fn load_tp(code: &mut Code) {
    code.emit(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0]); // mov rax,fs:[0]
}

fn save_tp(code: &mut Code, address: u64) {
    load_tp(code);
    code.save_rax(address);
}

fn routine(code: &mut Code, data: u64) {
    code.at(ROUTINE);
    record(code, data);
    code.emit(&[0xc3]); // ret with a nonzero scratch RAX
}

pub(super) fn assert_log(setup: &Setup, expected: &[u64]) {
    assert_eq!(setup.word(0), expected.len() as u64);
    for (index, &value) in expected.iter().enumerate() {
        assert_eq!(setup.word((index + 1) as u64 * 8), value, "entry {index}");
    }
    assert_eq!(setup.word((expected.len() + 1) as u64 * 8), 0);
}

#[test]
fn process_exit_dso_nested_and_normal_return_run_each_callback_once() {
    for native in [false, true] {
        let s = Setup::new(native, 1, 2, &[], |base, data, alias| {
            let mut code = Code::default();
            let func = base + ROUTINE as u64;
            code.begin();
            register(&mut code, func, 1, DSO_A);
            register(&mut code, func, 2, DSO_B);
            register(&mut code, base + NESTED as u64, 3, DSO_A);
            finalize(&mut code, DSO_A);
            finalize(&mut code, DSO_A);
            code.imm(0, MARK);
            code.end();
            routine(&mut code, alias);

            code.at(NESTED);
            code.begin();
            record(&mut code, data);
            // The currently running entry must no longer be reachable.
            register(&mut code, func, 4, DSO_A);
            finalize(&mut code, DSO_A);
            code.imm(7, 9);
            record(&mut code, data);
            code.end();
            code
        });
        assert_eq!(
            s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
            Ok(MARK)
        );
        assert_log(&s, &[3, 4, 1, 9, 2]);
        s.done(None);
    }
}

#[test]
fn process_exit_all_filter_retains_duplicate_registrations() {
    for native in [false, true] {
        for count in [1, 8, 64] {
            let s = Setup::new(native, 1, 2, &[], |base, data, _| {
                let mut code = Code::default();
                code.begin();
                for index in 0..count {
                    // Repeated identical triples are independently registered.
                    register(&mut code, base + ROUTINE as u64, index % 2, 0);
                }
                finalize(&mut code, 0);
                finalize(&mut code, 0);
                code.imm(0, MARK);
                code.end();
                routine(&mut code, data);
                code
            });
            assert_eq!(
                s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
                Ok(MARK)
            );
            let expected: Vec<_> = (0..count).rev().map(|index| index % 2).collect();
            assert_log(&s, &expected);
            s.done(None);
        }
    }
}

#[test]
fn module_hook_registered_during_main_return_never_answers_the_callback() {
    for native in [false, true] {
        for hook in [
            Service::ModuleCleanupQueryHookSet,
            Service::ModuleCleanupNoticeHookSet,
        ] {
            let s = Setup::new(native, 1, 5, &[], |base, data, _| {
                let mut code = Code::default();
                code.begin();
                register(&mut code, base + ROUTINE as u64, 0, DSO_A);
                code.imm(0, MARK);
                code.end();

                code.at(ROUTINE);
                code.begin();
                code.imm(7, 1);
                record(&mut code, data);
                code.imm(7, base + NESTED as u64);
                code.call(if hook == Service::ModuleCleanupQueryHookSet {
                    3
                } else {
                    4
                });
                code.imm(7, 2);
                record(&mut code, data);
                code.end();

                code.at(NESTED);
                code.emit(&[0xc3]);
                code
            });
            let services = [
                REGISTER,
                FINALIZE,
                Service::ThreadExitHookSet,
                Service::ModuleCleanupQueryHookSet,
                Service::ModuleCleanupNoticeHookSet,
            ];
            assert_eq!(
                s.run(s.dispatcher(&services, false), RUN),
                Err(Error::UnsupportedProfile)
            );
            assert_log(&s, &[1]);
            s.done(Some(Error::UnsupportedProfile));
        }
    }
}

#[test]
fn process_exit_cap_returns_signed_failure_without_recording() {
    for native in [false, true] {
        let s = Setup::new(native, 1, 2, &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            for index in 1..=MAX_PROCESS_EXIT_CALLBACKS as u64 + 1 {
                register(&mut code, base + ROUTINE as u64, index, DSO_A);
            }
            code.save_rax(data + 0x1000);
            code.imm(0, MARK);
            code.end();
            routine(&mut code, data);
            code
        });
        assert_eq!(
            s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
            Ok(MARK)
        );
        assert_eq!(s.word(0x1000), u64::MAX);
        let expected: Vec<_> = (1..=MAX_PROCESS_EXIT_CALLBACKS as u64).rev().collect();
        assert_log(&s, &expected);
        s.done(None);
    }
}

#[test]
fn process_exit_rejects_unadmitted_callback_before_guest_continuation() {
    for native in [false, true] {
        for variant in [0, 1, 2, 3] {
            let s = Setup::new(native, 1, 2, &[], |_, data, _| {
                let invalid = match variant {
                    0 => 0,
                    1 => IMPORT as u64 + 16,
                    2 => data,
                    _ => u64::MAX,
                };
                let mut code = Code::default();
                code.begin();
                register(&mut code, invalid, 123, DSO_A);
                code.imm(0, MARK);
                code.save_rax(data);
                code.end();
                code
            });
            let failure = Error::MissingFunction;
            assert_eq!(
                s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
                Err(failure)
            );
            assert_log(&s, &[]);
            s.done(Some(failure));
        }
    }
}

#[test]
fn process_exit_faults_stop_without_manufacturing_normal_cleanup() {
    for native in [false, true] {
        for fault_in_callback in [false, true] {
            let s = Setup::new(native, 1, 2, &[], |base, data, _| {
                let mut code = Code::default();
                code.begin();
                register(&mut code, base + ROUTINE as u64, 42, DSO_A);
                if fault_in_callback {
                    register(&mut code, base + NESTED as u64, 0, DSO_A);
                    code.end();
                } else {
                    code.emit(&[0x0f, 0x0b]); // UD2 in the entry
                }
                routine(&mut code, data);
                code.at(NESTED);
                code.emit(&[0x0f, 0x0b]);
                code
            });
            let failure = Error::UnsupportedInstruction;
            assert_eq!(
                s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
                Err(failure)
            );
            assert_log(&s, &[]);
            s.done(Some(failure));
        }
    }
}

#[test]
fn process_exit_nests_inside_a_workers_key_cleanup() {
    let services = [
        REGISTER,
        FINALIZE,
        Service::ThreadCreate,
        Service::ThreadJoin,
        Service::KeyCreate,
        Service::KeySetValue,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            let worker = base + 0x400;
            let key_dtor = base + 0x800;
            let func = base + ROUTINE as u64;
            code.begin();
            save_tp(&mut code, data + 0x200);
            code.imm(7, worker);
            code.imm(6, 0);
            code.imm(2, 0);
            code.call(2); // ThreadCreate
            code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
            code.imm(6, data + 0x100);
            code.call(3); // ThreadJoin
            code.imm(0, MARK);
            code.end();

            code.at(0x400);
            code.begin();
            save_tp(&mut code, data + 0x208);
            register(&mut code, func, 1, DSO_A);
            register(&mut code, func, 2, DSO_B);
            code.imm(7, key_dtor);
            code.call(4); // KeyCreate
            code.emit(&[0x48, 0x89, 0xc7]);
            code.imm(6, 3);
            code.call(5); // KeySetValue
            code.imm(0, 0x473);
            code.end();

            code.at(0x800);
            code.begin();
            record(&mut code, data);
            finalize(&mut code, DSO_A);
            code.imm(7, 4);
            record(&mut code, data);
            code.end();
            code.at(ROUTINE);
            code.imm(1, data + 0x210);
            load_tp(&mut code);
            code.emit(&[0x48, 0x89, 0x04, 0xf9]); // mov [rcx+rdi*8],rax
            record(&mut code, data);
            code.emit(&[0xc3]);
            code
        });
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(MARK));
        assert_eq!(s.word(0x100), 0x473);
        assert_log(&s, &[3, 1, 4, 2]);
        let root_tp = s.word(0x200);
        let worker_tp = s.word(0x208);
        assert_ne!(root_tp, worker_tp);
        assert_eq!(s.word(0x218), worker_tp);
        assert_eq!(s.word(0x220), root_tp);
        s.done(None);
    }
}

#[test]
fn process_exit_concurrent_finalize_cannot_take_a_live_scope() {
    let services = [
        REGISTER,
        FINALIZE,
        Service::ThreadCreate,
        Service::ThreadJoin,
        Service::EventCreate,
        Service::EventWait,
        Service::EventSignal,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            let event_out = data + 0x100;
            let thread_id = data + 0x108;
            code.begin();
            code.imm(7, event_out);
            code.imm(6, 0);
            code.imm(2, 0);
            code.call(4); // EventCreate
            register(&mut code, base + NESTED as u64, 1, DSO_A);
            code.imm(7, base + 0x400);
            code.imm(6, 0);
            code.imm(2, 0);
            code.call(2); // ThreadCreate
            code.save_rax(thread_id);
            finalize(&mut code, DSO_A);
            code.end();

            code.at(0x400);
            code.begin();
            code.load_rax(event_out);
            code.emit(&[0x48, 0x89, 0xc7]);
            code.imm(6, u64::MAX);
            code.call(5); // EventWait
            finalize(&mut code, DSO_B);
            code.imm(7, 2);
            record(&mut code, data);
            code.end();

            code.at(NESTED);
            code.begin();
            record(&mut code, data);
            code.load_rax(event_out);
            code.emit(&[0x48, 0x89, 0xc7]);
            code.call(6); // EventSignal
            code.load_rax(thread_id);
            code.emit(&[0x48, 0x89, 0xc7]);
            code.imm(6, 0);
            code.call(3); // ThreadJoin
            code.end();
            code
        });
        let failure = Error::UnsupportedProfile;
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
        assert_log(&s, &[1]);
        s.done(Some(failure));
    }
}

#[test]
fn process_exit_constructor_registration_waits_for_normal_entry_return() {
    use nw_exec::{
        init::{InitCaps, InitModule, Lifecycle, State},
        services::{InitializedEntry, run_initialized_machine_session},
    };

    use nw_loader::container::{
        dynamic::Initialization,
        sparse::{ModulePlacement, Role},
    };

    for native in [false, true] {
        let s = Setup::new(native, 1, 2, &[], |base, data, _| {
            let mut code = Code::default();
            code.imm(7, 11);
            record(&mut code, data);
            code.imm(0, MARK);
            code.emit(&[0xc3]);
            code.at(0x400);
            code.begin();
            register(&mut code, base + ROUTINE as u64, 22, DSO_A);
            code.end();
            routine(&mut code, data);
            code
        });
        let records = [Initialization {
            tag: 12,
            address: s.base + 0x400,
            values: vec![],
        }];
        let modules = [InitModule {
            placement: ModulePlacement {
                ordinal: 0,
                role: Role::Main,
                bias: 0,
            },
            needed: &[],
            records: &records,
        }];
        let mut lifecycle = Lifecycle::new(&modules, &s.memory, InitCaps::MAX, |_| true).unwrap();
        assert_eq!(
            run_initialized_machine_session(
                &s.machine,
                &s.coordinator,
                s.dispatcher(&[REGISTER, FINALIZE], false),
                &s.pool,
                InitializedEntry::authored(
                    s.entry(),
                    &mut lifecycle,
                    &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 2],
                ),
                RUN,
            ),
            Ok(MARK),
        );
        assert_eq!(lifecycle.state(), State::Initialized);
        assert_log(&s, &[11, 22]);
        s.done(None);
    }
}

#[test]
fn process_exit_rejects_null_despite_mapped_executable_zero() {
    let s = Setup::new_at(false, 1, 2, &[], 0, |base, data, _| {
        assert_eq!(base, 0);
        let mut code = Code::default();
        code.begin();
        code.imm(0, MARK);
        code.save_rax(data + 0x10);
        register(&mut code, 0, 0, 0);
        code.save_rax(data + 0x18);
        code.end();
        code
    });
    let failure = Error::MissingFunction;
    assert_eq!(
        s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
        Err(failure)
    );
    assert_eq!(s.word(0x10), MARK);
    assert_eq!(s.word(0x18), 0);
    s.done(Some(failure));
}

#[test]
fn process_exit_main_return_keeps_authored_key_cleanup_policy() {
    let services = [REGISTER, FINALIZE, Service::KeyCreate, Service::KeySetValue];
    for native in [false, true] {
        let s = Setup::new(native, 1, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            let func = base + ROUTINE as u64;
            code.begin();
            code.imm(7, func);
            code.call(2); // KeyCreate
            code.emit(&[0x48, 0x89, 0xc7]);
            code.imm(6, 9);
            code.call(3); // KeySetValue
            register(&mut code, func, 1, 0);
            code.imm(0, MARK);
            code.end();
            routine(&mut code, data);
            code
        });
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(MARK));
        // Process callback ran. Normal process return does not run the main
        // thread's pthread-key destructors in this authored session.
        assert_log(&s, &[1]);
        s.done(None);
    }
}

/// Callback ABI at the guest boundary: the context is the only argument the
/// callback reads, its entry RSP is call-aligned (8 mod 16) whatever the
/// finalizing caller's alignment, and the suspended caller's red zone and
/// return path survive callbacks that write their own stack.
#[test]
fn process_exit_callback_abi_keeps_alignment_context_and_red_zone() {
    const RED: u64 = 0x5a5a_0123_4567_89ab;
    for native in [false, true] {
        let s = Setup::new(native, 1, 2, &[], |base, data, _| {
            let mut code = Code::default();
            let func = base + ROUTINE as u64;
            code.begin();
            register(&mut code, func, 0x1234, DSO_A);
            register(&mut code, func, 0x5678, DSO_A);
            code.imm(0, RED);
            code.emit(&[0x48, 0x89, 0x44, 0x24, 0xc0]); // mov [rsp-64],rax
            finalize(&mut code, DSO_A);
            code.emit(&[0x48, 0x8b, 0x44, 0x24, 0xc0]); // mov rax,[rsp-64]
            code.save_rax(data + 0x800);
            // Finalize again from a frame that is not 16-byte aligned.
            code.emit(&[0x48, 0x83, 0xec, 8]); // sub rsp,8
            register(&mut code, func, 0x9abc, DSO_B);
            finalize(&mut code, DSO_B);
            code.emit(&[0x48, 0x83, 0xc4, 8]); // add rsp,8
            code.imm(0, MARK);
            code.end();

            code.at(ROUTINE);
            record(&mut code, data);
            code.emit(&[0x48, 0x89, 0xe7]); // mov rdi,rsp
            code.emit(&[0x48, 0x83, 0xe7, 0x0f]); // and rdi,15
            record(&mut code, data);
            // Use the callback's whole 128-byte stack below its entry RSP,
            // which overlaps the caller's red zone unless the frame skips it.
            code.emit(&[0x51; 16]); // push rcx x16
            code.emit(&[0x48, 0x81, 0xc4, 0x80, 0, 0, 0]); // add rsp,128
            code.emit(&[0xc3]);
            code
        });
        assert_eq!(
            s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
            Ok(MARK)
        );
        assert_log(&s, &[0x5678, 8, 0x1234, 8, 0x9abc, 8]);
        assert_eq!(s.word(0x800), RED);
        s.done(None);
    }
}

/// Reentrancy and lifetime across both finalization scopes: a DSO-scoped
/// finalization runs only its own DSO, including entries its callbacks add,
/// and leaves other DSOs pending; the normal main return then runs every
/// remaining entry, newest first, including one registered by a callback
/// of that same scope, on the still-live root thread (same TP).
#[test]
fn process_exit_scopes_isolate_dsos_and_main_return_runs_late_registrations() {
    const NESTED2: usize = 0x3200;
    for native in [false, true] {
        let s = Setup::new(native, 1, 2, &[], |base, data, _| {
            let mut code = Code::default();
            let func = base + ROUTINE as u64;
            code.begin();
            save_tp(&mut code, data + 0x200);
            register(&mut code, func, 1, DSO_A);
            register(&mut code, func, 2, DSO_B);
            register(&mut code, base + NESTED as u64, 3, DSO_A);
            finalize(&mut code, DSO_A);
            code.imm(7, 8);
            record(&mut code, data);
            register(&mut code, base + NESTED2 as u64, 11, DSO_B);
            code.imm(0, MARK);
            code.end();

            code.at(ROUTINE);
            record(&mut code, data);
            save_tp(&mut code, data + 0x210);
            code.emit(&[0xc3]);

            code.at(NESTED);
            code.begin();
            record(&mut code, data);
            register(&mut code, func, 4, DSO_B); // other DSO: stays pending
            register(&mut code, func, 7, DSO_A); // same DSO: runs in this scope
            code.end();

            code.at(NESTED2);
            code.begin();
            record(&mut code, data);
            register(&mut code, func, 12, DSO_A);
            code.end();
            code
        });
        assert_eq!(
            s.run(s.dispatcher(&[REGISTER, FINALIZE], false), RUN),
            Ok(MARK)
        );
        assert_log(&s, &[3, 7, 1, 8, 11, 12, 4, 2]);
        let root_tp = s.word(0x200);
        assert_ne!(root_tp, 0);
        assert_eq!(s.word(0x210), root_tp);
        s.done(None);
    }
}
