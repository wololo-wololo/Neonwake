//! Offline network state callbacks (#138) in authored Machine sessions: owed
//! events run as guest callbacks on the checking thread, nest correctly
//! inside process-exit handlers and thread-key destructors, and refuse an
//! exit sequence started inside a network callback.
use super::process_exit::{assert_log, record};
use super::*;
use nw_exec::services::input::{Local, Profile};

const MARK: u64 = 0x5a4b_3c2d_1e0f_9876;
const NET_CB: usize = 0x800;
const NP_CB: usize = 0x880;
const NESTING_CB: usize = 0x900;
const HANDLER: usize = 0xa00;
const LATER_HANDLER: usize = 0xb00;
const WORKER: usize = 0x400;
const DTOR: usize = 0x600;
const USER: u32 = 0x51;
const DSO: u64 = 0x246;

/// The console values the sources give: event 1 is *disconnected*, state 1
/// is *signed out*. Literal on purpose, so a changed constant fails here.
const DISCONNECTED: u64 = 1;
const SIGNED_OUT: u64 = 1;

fn mov_rdi_rsi(code: &mut Code) {
    code.emit(&[0x48, 0x89, 0xf7]);
}
fn mov_rdi_rdx(code: &mut Code) {
    code.emit(&[0x48, 0x89, 0xd7]);
}
fn mark(code: &mut Code, data: u64, value: u64) {
    code.imm(7, value);
    record(code, data);
}

/// `NetCallbackRegister(function, argument, id out)` at import `at`.
fn net_register(code: &mut Code, at: u32, function: u64, argument: u64, id: u64) {
    code.imm(7, function);
    code.imm(6, argument);
    code.imm(2, id);
    code.call(at);
}

/// Logs a connection callback's (event, argument).
fn net_callback(code: &mut Code, data: u64) {
    code.at(NET_CB);
    record(code, data);
    mov_rdi_rsi(code);
    record(code, data);
    code.emit(&[0xc3]);
}

fn with_user(dispatcher: &mut Dispatcher) {
    let profile = Profile::new(&[(USER, 0)]).unwrap();
    dispatcher.set_local(Local::new(profile, None));
}

#[test]
fn network_checks_deliver_each_owed_state_once_through_the_machine() {
    let services = [
        Service::NetCallbackRegister,
        Service::NetCallbackUnregister,
        Service::NetCallbackCheck,
        Service::NpStateCallbackRegister,
        Service::NpStateCallbackUnregister,
        Service::NpCallbackCheck,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 1, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            net_register(&mut code, 0, base + NET_CB as u64, 0x77, data + 0x800);
            code.imm(7, base + NP_CB as u64);
            code.imm(6, 0x99);
            code.call(3); // NpStateCallbackRegister
            code.save_rax(data + 0x808);
            for _ in 0..2 {
                code.call(2); // NetCallbackCheck
                code.call(5); // NpCallbackCheck
            }
            code.save_rax(data + 0x810);
            code.imm(0, MARK);
            code.end();
            net_callback(&mut code, data);
            // Logs an account callback's (user, state, user data).
            code.at(NP_CB);
            record(&mut code, data);
            mov_rdi_rsi(&mut code);
            record(&mut code, data);
            mov_rdi_rdx(&mut code);
            record(&mut code, data);
            code.emit(&[0xc3]);
            code
        });
        let mut dispatcher = s.dispatcher(&services, false);
        with_user(&mut dispatcher);
        assert_eq!(s.run(dispatcher, RUN), Ok(MARK));
        // Each registration once, with the console's values; the second
        // round of checks delivered nothing and answered 0.
        assert_log(&s, &[DISCONNECTED, 0x77, u64::from(USER), SIGNED_OUT, 0x99]);
        assert_eq!(s.word(0x800) as u32, 0);
        assert_eq!(s.word(0x808), 1);
        assert_eq!(s.word(0x810), 0);
        s.done(None);
    }
}

/// A check inside a process-exit handler delivers its event, and the
/// callback's return goes back to the check, then the handler continues.
/// A second handler, registered first and so run after it, logs 0x44: if
/// the callback's return were taken as a handler's return, that handler
/// would start inside the callback and the order would differ.
#[test]
fn a_check_inside_a_process_exit_handler_returns_into_the_handler() {
    let services = [
        Service::CxaExitRegister,
        Service::CxaExitFinalize,
        Service::NetCallbackRegister,
        Service::NetCallbackUnregister,
        Service::NetCallbackCheck,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 1, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            for (handler, argument) in [(LATER_HANDLER, 0x44), (HANDLER, 0x55)] {
                code.imm(7, base + handler as u64);
                code.imm(6, argument);
                code.imm(2, DSO);
                code.call(0); // CxaExitRegister
            }
            net_register(&mut code, 2, base + NET_CB as u64, 0x77, data + 0x800);
            code.imm(7, DSO);
            code.call(1); // CxaExitFinalize
            mark(&mut code, data, 0x88);
            code.imm(0, MARK);
            code.end();
            net_callback(&mut code, data);
            code.at(HANDLER);
            code.begin();
            record(&mut code, data);
            code.call(4); // NetCallbackCheck
            mark(&mut code, data, 0x66);
            code.end();
            code.at(LATER_HANDLER);
            record(&mut code, data);
            code.emit(&[0xc3]);
            code
        });
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(MARK));
        assert_log(&s, &[0x55, DISCONNECTED, 0x77, 0x66, 0x44, 0x88]);
        s.done(None);
    }
}

/// Process-exit finalization inside a network callback would start a second
/// callback sequence inside the delivery: refused before any handler runs.
#[test]
fn process_exit_finalization_inside_a_network_callback_is_refused() {
    let services = [
        Service::CxaExitRegister,
        Service::CxaExitFinalize,
        Service::NetCallbackRegister,
        Service::NetCallbackUnregister,
        Service::NetCallbackCheck,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 1, services.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            code.imm(7, base + HANDLER as u64);
            code.imm(6, 0x55);
            code.imm(2, DSO);
            code.call(0); // CxaExitRegister
            net_register(&mut code, 2, base + NESTING_CB as u64, 0x77, data + 0x800);
            code.call(4); // NetCallbackCheck
            code.imm(0, MARK);
            code.end();
            code.at(NESTING_CB);
            code.begin();
            record(&mut code, data);
            code.imm(7, DSO);
            code.call(1); // CxaExitFinalize
            mark(&mut code, data, 0x66);
            code.end();
            code.at(HANDLER);
            record(&mut code, data);
            code.emit(&[0xc3]);
            code
        });
        let failure = Error::UnsupportedProfile;
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Err(failure));
        // The callback ran; the handler and the callback's continuation did not.
        assert_log(&s, &[DISCONNECTED]);
        s.done(Some(failure));
    }
}

/// `ThreadCreate(entry)` (import 0) then `ThreadJoin(handle, out)` (import 1).
fn spawn_join(code: &mut Code, entry: u64, out: u64) {
    code.imm(7, entry);
    code.imm(6, 0);
    code.imm(2, 0);
    code.call(0);
    code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
    code.imm(6, out);
    code.call(1);
}

const THREAD_SERVICES: [Service; 8] = [
    Service::ThreadCreate,
    Service::ThreadJoin,
    Service::KeyCreate,
    Service::KeySetValue,
    Service::ThreadExit,
    Service::NetCallbackRegister,
    Service::NetCallbackUnregister,
    Service::NetCallbackCheck,
];

/// A worker sets a key value (so its end runs the destructor as a callback),
/// registers `callback`, and then either checks and returns, or returns at
/// once. Main creates the key with [`DTOR`] and joins the worker.
fn thread_case(
    native: bool,
    callback: usize,
    check_in_worker: bool,
    mut destructor: impl FnMut(&mut Code, u64),
    mut callback_body: impl FnMut(&mut Code, u64),
) -> Setup {
    Setup::new(native, 2, THREAD_SERVICES.len(), &[], |base, data, _| {
        let key = data + 0x300;
        let mut code = Code::default();
        code.begin();
        code.imm(7, base + DTOR as u64);
        code.call(2); // KeyCreate
        code.save_rax(key);
        spawn_join(&mut code, base + WORKER as u64, data + 0x100);
        code.imm(0, MARK);
        code.end();

        code.at(WORKER);
        code.begin();
        code.load_rax(key);
        code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        code.imm(6, 5);
        code.call(3); // KeySetValue
        net_register(&mut code, 5, base + callback as u64, 0x77, data + 0x800);
        if check_in_worker {
            code.call(7); // NetCallbackCheck
        }
        code.imm(0, 0x10);
        code.end();

        code.at(DTOR);
        destructor(&mut code, data);
        code.at(callback);
        callback_body(&mut code, data);
        code
    })
}

/// A check inside a thread-key destructor delivers its event, and the
/// callback's return goes back to the check inside the destructor.
#[test]
fn a_check_inside_a_key_destructor_returns_into_the_destructor() {
    for native in [false, true] {
        let s = thread_case(
            native,
            NET_CB,
            false,
            |code, data| {
                code.begin();
                record(code, data);
                code.call(7); // NetCallbackCheck
                mark(code, data, 0x66);
                code.end();
            },
            |code, data| {
                record(code, data);
                mov_rdi_rsi(code);
                record(code, data);
                code.emit(&[0xc3]);
            },
        );
        assert_eq!(s.run(s.dispatcher(&THREAD_SERVICES, false), RUN), Ok(MARK));
        assert_log(&s, &[5, DISCONNECTED, 0x77, 0x66]);
        assert_eq!(s.word(0x100), 0x10);
        s.done(None);
    }
}

/// Thread exit inside a network callback would start the key destructors
/// inside the delivery: refused before any destructor runs.
#[test]
fn thread_exit_inside_a_network_callback_is_refused() {
    for native in [false, true] {
        let s = thread_case(
            native,
            NESTING_CB,
            true,
            |code, data| {
                record(code, data);
                code.emit(&[0xc3]);
            },
            |code, data| {
                code.begin();
                record(code, data);
                code.imm(7, 0x22);
                code.call(4); // ThreadExit
                code.end();
            },
        );
        let failure = Error::UnsupportedProfile;
        assert_eq!(
            s.run(s.dispatcher(&THREAD_SERVICES, false), RUN),
            Err(failure)
        );
        // The callback ran; the key destructor (which logs 5) did not.
        assert_log(&s, &[DISCONNECTED]);
        s.done(Some(failure));
    }
}
