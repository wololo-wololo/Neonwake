//! The thread teardown hook (`ThreadExitHookSet`, #133) and the module
//! cleanup hooks (`ModuleCleanupQueryHookSet`, `ModuleCleanupNoticeHookSet`)
//! in authored Machine sessions: their effects and explicit refusals.
use super::process_exit::{assert_log, load_tp, record};
use super::*;

const HOOK_SET: Service = Service::ThreadExitHookSet;
const QUERY_SET: Service = Service::ModuleCleanupQueryHookSet;
const NOTICE_SET: Service = Service::ModuleCleanupNoticeHookSet;
const HOOK: usize = 0x900;
const QUERY: usize = 0xa00;
const NOTICE: usize = 0xa80;
const KEY_DTOR: usize = 0x800;
const MARK: u64 = 0x1f2e_3d4c_5b6a_7988;

fn set_hook(code: &mut Code, hook: u64) {
    register(code, 0, hook);
}

/// Registers `hook` with import `import`, after a nonzero RAX so that the
/// saved answer is the service's.
fn register(code: &mut Code, import: u32, hook: u64) {
    code.imm(0, 0x55);
    code.imm(7, hook);
    code.call(import);
}

/// A module cleanup hook body: logs its own address if ever called.
fn module_hook(code: &mut Code, at: usize, base: u64, data: u64) {
    code.at(at);
    code.imm(7, base + at as u64);
    record(code, data);
    code.emit(&[0xc3]);
}

/// `ThreadCreate(entry)` (import 1) then `ThreadJoin(handle, out)` (import 2).
fn spawn_join(code: &mut Code, entry: u64, out: u64) {
    code.imm(7, entry);
    code.imm(6, 0);
    code.imm(2, 0);
    code.call(1);
    code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
    code.imm(6, out);
    code.call(2);
}

/// The hook logs the TP of the thread it runs on.
fn hook(code: &mut Code, data: u64) {
    code.at(HOOK);
    load_tp(code);
    code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
    record(code, data);
    code.emit(&[0xc3]);
}

/// Hook effects: no call for an exit before registration; afterwards one
/// call on the exiting thread itself (its own TP), before its key
/// destructors, for an entry return and for `ThreadExit`, with or without
/// key values. The main thread's return is then refused, because whether
/// process exit runs the hook is unproven; the workers' effects remain.
#[test]
fn thread_exit_hook_runs_once_on_each_later_exit_before_key_destructors() {
    let services = [
        HOOK_SET,
        Service::ThreadCreate,
        Service::ThreadJoin,
        Service::KeyCreate,
        Service::KeySetValue,
        Service::ThreadExit,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
            let key = data + 0x300;
            let mut code = Code::default();
            code.begin();
            code.imm(7, base + KEY_DTOR as u64);
            code.call(3); // KeyCreate
            code.save_rax(key);
            spawn_join(&mut code, base + 0x400, data + 0x100);
            set_hook(&mut code, base + HOOK as u64);
            code.save_rax(data + 0x308);
            spawn_join(&mut code, base + 0x500, data + 0x108);
            spawn_join(&mut code, base + 0x600, data + 0x110);
            spawn_join(&mut code, base + 0x700, data + 0x118);
            code.imm(0, MARK);
            code.save_rax(data + 0x310);
            code.end();

            // A worker: save its TP, set the key to `value` (0: no set),
            // then return `result` or call ThreadExit with it.
            let worker = |code: &mut Code, at: usize, value: u64, exit: bool, result: u64| {
                code.at(at);
                code.begin();
                load_tp(code);
                code.save_rax(data + 0x200 + (at as u64 - 0x400) / 0x10);
                if value != 0 {
                    code.load_rax(key);
                    code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
                    code.imm(6, value);
                    code.call(4); // KeySetValue
                }
                code.imm(7, result);
                code.imm(0, result);
                if exit {
                    code.call(5); // ThreadExit
                }
                code.end();
            };
            worker(&mut code, 0x400, 5, false, 0x10);
            worker(&mut code, 0x500, 6, false, 0x11);
            worker(&mut code, 0x600, 7, true, 0x22);
            worker(&mut code, 0x700, 0, false, 0x33);
            code.at(KEY_DTOR);
            record(&mut code, data);
            code.emit(&[0xc3]);
            hook(&mut code, data);
            code
        });
        let failure = Error::UnsupportedProfile;
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
        let tp = |at: u64| s.word(0x200 + at);
        for at in [0x10, 0x20, 0x30] {
            assert_ne!(tp(at), 0);
        }
        assert_log(&s, &[5, tp(0x10), 6, tp(0x20), 7, tp(0x30)]);
        let joined: Vec<_> = (0..4).map(|i| s.word(0x100 + i * 8)).collect();
        assert_eq!(joined, [0x10, 0x11, 0x22, 0x33]);
        assert_eq!(s.word(0x308), 0);
        // The entry ran to its return; the session reports the refused
        // main return, not the entry's value.
        assert_eq!(s.word(0x310), MARK);
        s.done(Some(failure));
    }
}

/// Registration by a worker arms every thread still in the roster through
/// the coordinator: the registering worker itself (parked at the call) runs
/// the hook at its return, and the main thread, blocked in its join, gets an
/// exit call, so its return is the refused main return rather than a silent
/// end without the hook.
#[test]
fn thread_exit_hook_registered_by_a_worker_arms_itself_and_the_blocked_main() {
    let services = [HOOK_SET, Service::ThreadCreate, Service::ThreadJoin];
    for native in [false, true] {
        let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            load_tp(&mut code);
            code.save_rax(data + 0x200);
            spawn_join(&mut code, base + 0x400, data + 0x100);
            code.imm(0, MARK);
            code.save_rax(data + 0x310);
            code.end();

            code.at(0x400);
            code.begin();
            load_tp(&mut code);
            code.save_rax(data + 0x210);
            set_hook(&mut code, base + HOOK as u64);
            code.save_rax(data + 0x308);
            code.imm(0, 0x44);
            code.end();
            hook(&mut code, data);
            code
        });
        let failure = Error::UnsupportedProfile;
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
        let worker_tp = s.word(0x210);
        assert_ne!(worker_tp, 0);
        assert_ne!(worker_tp, s.word(0x200));
        assert_log(&s, &[worker_tp]);
        assert_eq!(s.word(0x100), 0x44);
        assert_eq!(s.word(0x308), 0);
        assert_eq!(s.word(0x310), MARK);
        s.done(Some(failure));
    }
}

/// A fault on an armed thread is the session's failure, never replaced by
/// the hook rules: a fault in the worker body before its exit begins, and a
/// fault inside the hook itself.
#[test]
fn thread_exit_hook_keeps_the_original_fault() {
    let services = [HOOK_SET, Service::ThreadCreate, Service::ThreadJoin];
    for native in [false, true] {
        for fault_in_hook in [false, true] {
            let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
                let mut code = Code::default();
                code.begin();
                set_hook(&mut code, base + HOOK as u64);
                spawn_join(&mut code, base + 0x400, data + 0x100);
                code.imm(0, MARK);
                code.save_rax(data + 0x308);
                code.end();
                code.at(0x400);
                code.begin();
                if !fault_in_hook {
                    code.emit(&[0x0f, 0x0b]); // UD2 before the exit
                }
                code.end();
                code.at(HOOK);
                code.emit(&[0x0f, 0x0b]); // UD2 in the hook
                code
            });
            let failure = Error::UnsupportedInstruction;
            assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
            assert_eq!(s.word(0x308), 0, "fault_in_hook {fault_in_hook}");
            s.done(Some(failure));
        }
    }
}

/// The main-return refusal comes before any process exit callback runs,
/// whichever teardown hook (thread or module cleanup) is registered.
#[test]
fn thread_exit_hook_refuses_main_return_before_process_callbacks() {
    for (native, hook_set) in [false, true]
        .into_iter()
        .flat_map(|native| [HOOK_SET, QUERY_SET, NOTICE_SET].map(|set| (native, set)))
    {
        let services = [hook_set, Service::CxaExitRegister, Service::CxaExitFinalize];
        let s = Setup::new(native, 1, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            code.imm(7, base + KEY_DTOR as u64);
            code.imm(6, 1);
            code.imm(2, 0);
            code.call(1); // CxaExitRegister
            set_hook(&mut code, base + HOOK as u64);
            code.imm(0, MARK);
            code.end();
            code.at(KEY_DTOR);
            record(&mut code, data);
            code.emit(&[0xc3]);
            hook(&mut code, data);
            code
        });
        let failure = Error::UnsupportedProfile;
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
        assert_log(&s, &[]);
        s.done(Some(failure));
    }
}

/// Unproven or invalid registrations stop at the registering call, before
/// the guest continues: a null hook and any second registration (even of
/// the same hook) are unsupported, and unadmitted code is refused. A
/// `ThreadExit` inside the hook is an exit begun twice.
#[test]
fn thread_exit_hook_refusals_stop_before_guest_continuation() {
    let services = [
        HOOK_SET,
        Service::ThreadCreate,
        Service::ThreadJoin,
        Service::ThreadExit,
    ];
    for native in [false, true] {
        for (variant, failure) in [
            (0, Error::UnsupportedProfile),
            (1, Error::UnsupportedProfile),
            (2, Error::MissingFunction),
            (3, Error::ExitInDestructor),
        ] {
            let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
                let hook_at = base + HOOK as u64;
                let mut code = Code::default();
                code.begin();
                match variant {
                    0 => set_hook(&mut code, 0),
                    1 => {
                        set_hook(&mut code, hook_at);
                        code.imm(0, 1);
                        code.save_rax(data + 0x300);
                        set_hook(&mut code, hook_at);
                    }
                    2 => set_hook(&mut code, data),
                    _ => {
                        set_hook(&mut code, hook_at);
                        spawn_join(&mut code, base + 0x400, data + 0x100);
                    }
                }
                code.imm(0, MARK);
                code.save_rax(data + 0x308);
                code.end();
                code.at(0x400);
                code.begin();
                code.end();
                code.at(HOOK);
                code.imm(7, 3);
                code.call(3); // ThreadExit inside the hook
                code.emit(&[0xc3]);
                code
            });
            assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
            assert_eq!(s.word(0x308), 0, "variant {variant} continued");
            assert_eq!(s.word(0x300), u64::from(variant == 1));
            s.done(Some(failure));
        }
    }
}

/// The module cleanup hooks in the order a runtime's start registers them,
/// with and without the thread hook: each registration answers 0 and the
/// guest continues; no thread end calls them (the worker's return logs only
/// the thread hook, when registered); the main thread's return is refused,
/// because whether process exit calls them is unproven.
#[test]
fn module_cleanup_registrations_answer_zero_and_the_main_return_is_refused() {
    let services = [
        HOOK_SET,
        QUERY_SET,
        NOTICE_SET,
        Service::ThreadCreate,
        Service::ThreadJoin,
    ];
    for native in [false, true] {
        for with_thread_hook in [false, true] {
            let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
                let mut code = Code::default();
                code.begin();
                if with_thread_hook {
                    set_hook(&mut code, base + HOOK as u64);
                }
                register(&mut code, 1, base + QUERY as u64);
                code.save_rax(data + 0x300);
                register(&mut code, 2, base + NOTICE as u64);
                code.save_rax(data + 0x308);
                code.imm(7, base + 0x400);
                code.imm(6, 0);
                code.imm(2, 0);
                code.call(3); // ThreadCreate
                code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
                code.imm(6, data + 0x100);
                code.call(4); // ThreadJoin
                code.imm(0, MARK);
                code.save_rax(data + 0x310);
                code.end();

                code.at(0x400);
                code.begin();
                load_tp(&mut code);
                code.save_rax(data + 0x200);
                code.imm(0, 0x44);
                code.end();
                hook(&mut code, data);
                module_hook(&mut code, QUERY, base, data);
                module_hook(&mut code, NOTICE, base, data);
                code
            });
            let failure = Error::UnsupportedProfile;
            assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
            let worker_tp = s.word(0x200);
            assert_ne!(worker_tp, 0);
            let log: &[u64] = if with_thread_hook { &[worker_tp] } else { &[] };
            assert_log(&s, log);
            assert_eq!([s.word(0x300), s.word(0x308)], [0, 0]);
            assert_eq!(s.word(0x100), 0x44);
            assert_eq!(s.word(0x310), MARK);
            s.done(Some(failure));
        }
    }
}

/// A worker's module cleanup registration arms the main thread blocked in
/// its join, so the main return is refused rather than ending silently,
/// while the registering worker's own return completes.
#[test]
fn module_cleanup_hook_registered_by_a_worker_arms_the_blocked_main() {
    for (native, hook_set) in [false, true]
        .into_iter()
        .flat_map(|native| [QUERY_SET, NOTICE_SET].map(|set| (native, set)))
    {
        let services = [hook_set, Service::ThreadCreate, Service::ThreadJoin];
        let s = Setup::new(native, 2, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            spawn_join(&mut code, base + 0x400, data + 0x100);
            code.imm(0, MARK);
            code.save_rax(data + 0x310);
            code.end();

            code.at(0x400);
            code.begin();
            register(&mut code, 0, base + QUERY as u64);
            code.save_rax(data + 0x308);
            code.imm(0, 0x44);
            code.end();
            module_hook(&mut code, QUERY, base, data);
            code
        });
        let failure = Error::UnsupportedProfile;
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
        assert_log(&s, &[]);
        assert_eq!(s.word(0x100), 0x44);
        assert_eq!(s.word(0x308), 0);
        assert_eq!(s.word(0x310), MARK);
        s.done(Some(failure));
    }
}

/// Unproven or invalid module cleanup registrations stop at the
/// registering call, before the guest continues: a null hook and any second
/// registration of the same service (even of the same hook) are
/// unsupported, and unadmitted code is refused.
#[test]
fn module_cleanup_hook_refusals_stop_before_guest_continuation() {
    let services = [QUERY_SET, NOTICE_SET];
    for native in [false, true] {
        for import in [0, 1] {
            for (variant, failure) in [
                (0, Error::UnsupportedProfile),
                (1, Error::UnsupportedProfile),
                (2, Error::MissingFunction),
                (3, Error::UnsupportedProfile),
            ] {
                let s = Setup::new(native, 1, services.len(), &[], |base, data, _| {
                    let hook_at = base + QUERY as u64;
                    let mut code = Code::default();
                    code.begin();
                    match variant {
                        0 => register(&mut code, import, 0),
                        2 => register(&mut code, import, data),
                        _ => {
                            // The same hook again (1), or a replacement (3).
                            register(&mut code, import, hook_at);
                            code.save_rax(data + 0x300);
                            code.imm(0, 1);
                            code.save_rax(data + 0x2f8);
                            let second = if variant == 1 {
                                hook_at
                            } else {
                                base + NOTICE as u64
                            };
                            register(&mut code, import, second);
                        }
                    }
                    code.imm(0, MARK);
                    code.save_rax(data + 0x308);
                    code.end();
                    module_hook(&mut code, QUERY, base, data);
                    module_hook(&mut code, NOTICE, base, data);
                    code
                });
                assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
                assert_eq!(
                    s.word(0x308),
                    0,
                    "import {import} variant {variant} continued"
                );
                // Only variants 1 and 3 continued past a first registration,
                // which answered 0.
                assert_eq!(s.word(0x2f8), u64::from(variant % 2 == 1));
                assert_eq!(s.word(0x300), 0);
                assert_log(&s, &[]);
                s.done(Some(failure));
            }
        }
    }
}
