use super::*;
use nw_exec::{
    init::{self, InitCaps, InitModule, Lifecycle},
    machine::Phase,
    services::{
        InitializedEntry, StartupError, run_initialized_machine_session_reported,
        run_machine_session_reported,
    },
};
use nw_loader::container::{
    dynamic::Initialization,
    sparse::{ModulePlacement, Role},
};

#[test]
fn reported_session_preserves_constructor_identity_and_completed_prefix() {
    for native in [false, true] {
        for fail in [false, true] {
            let s = Setup::new(native, 1, 0, &[0xa5; 16], |_, data, _| {
                let mut asm = Code::default();
                asm.begin();
                asm.imm(0, 0x44);
                asm.save_rax(data + 8);
                asm.end();
                asm.at(64);
                asm.begin();
                asm.imm(0, 0x33);
                asm.save_rax(data);
                if fail {
                    asm.emit(&[0x0f, 0x0b]);
                }
                asm.end();
                asm
            });
            let records = [Initialization {
                tag: 12,
                address: s.base + 64,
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
            let mut life = Lifecycle::new(&modules, &s.memory, InitCaps::MAX, |_| true).unwrap();
            let actual = run_initialized_machine_session_reported(
                &s.machine,
                &s.coordinator,
                s.dispatcher(&[], false),
                &s.pool,
                InitializedEntry {
                    entry: s.entry(),
                    lifecycle: &mut life,
                    profiles: &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 2],
                },
                RUN,
            );
            if fail {
                let failure = actual.unwrap_err();
                assert!(
                    matches!(failure.cause, StartupError::Initialization(init::Error::Failed(f))
                    if f.call.module == 0 && f.call.target == GuestVa(s.base + 64)
                    && f.error == Error::UnsupportedInstruction)
                );
                let execution = failure.execution.unwrap().failure;
                assert_eq!(execution.phase, Phase::Decode);
                assert_eq!(execution.pc, GuestVa(s.base + 91));
                assert_eq!((execution.steps, execution.budget_used), (4, 5));
                assert_eq!(s.word(8), u64::from_le_bytes([0xa5; 8]));
            } else {
                let summary = actual.unwrap();
                assert_eq!(
                    (summary.value, summary.steps, summary.budget_used),
                    (0x44, 12, 15)
                );
                assert_eq!(s.word(8), 0x44);
            }
            assert_eq!(s.word(0), 0x33);
            s.done(fail.then_some(Error::UnsupportedInstruction));
        }
    }
}

#[test]
fn reported_session_keeps_host_service_failure_primary_without_fabricated_pc() {
    for native in [false, true] {
        let s = Setup::new(native, 1, 0, &[], |_, _, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.call(0);
            asm.end();
            asm
        });
        let failure = run_machine_session_reported(
            &s.machine,
            &s.coordinator,
            s.dispatcher(&[], false),
            &s.pool,
            &s.entry(),
            RUN,
        )
        .unwrap_err();
        assert_eq!(failure.cause, StartupError::Execution(Error::MissingImport));
        assert_eq!(failure.execution, None);
        s.done(Some(Error::MissingImport));
    }
}

#[test]
fn reported_session_keeps_entry_instruction_failure_after_worker_retirement() {
    for native in [false, true] {
        let s = Setup::new(native, 1, 0, &[], |_, _, _| Code(vec![0x90, 0x0f, 0x0b]));
        let failure = run_machine_session_reported(
            &s.machine,
            &s.coordinator,
            s.dispatcher(&[], false),
            &s.pool,
            &s.entry(),
            RUN,
        )
        .unwrap_err();
        assert_eq!(
            failure.cause,
            StartupError::Execution(Error::UnsupportedInstruction)
        );
        let execution = failure.execution.unwrap().failure;
        assert_eq!(execution.pc, GuestVa(s.base + 1));
        assert_eq!(execution.phase, Phase::Decode);
        assert_eq!((execution.steps, execution.budget_used), (1, 2));
        s.done(Some(Error::UnsupportedInstruction));
    }
}

#[test]
fn independent_report_keeps_child_identity_and_guest_failure_over_root_cancellation() {
    let services = [
        Service::EventCreate,
        Service::ThreadCreate,
        Service::EventWait,
        Service::EventSignal,
        Service::ThreadJoin,
    ];
    for native in [false, true] {
        let s = Setup::new(native, 2, services.len(), &[0; 24], |base, data, _| {
            let mut a = Code::default();
            a.begin();
            a.imm(7, data + 16);
            a.imm(6, 0);
            a.imm(2, 0);
            a.call(0);
            a.load_rax(data + 16);
            a.emit(&[0x48, 0x89, 0xc6]);
            a.imm(7, base + 256);
            a.imm(2, 0);
            a.call(1);
            a.save_rax(data + 8);
            a.load_rax(data + 16);
            a.emit(&[0x48, 0x89, 0xc7]);
            a.call(3);
            a.load_rax(data + 8);
            a.emit(&[0x48, 0x89, 0xc7]);
            a.imm(6, data);
            a.call(4);
            a.end();
            a.at(256);
            a.begin();
            a.imm(6, u64::MAX);
            a.call(2);
            a.emit(&[0x0f, 0x0b]);
            a
        });
        let failure = run_machine_session_reported(
            &s.machine,
            &s.coordinator,
            s.dispatcher(&services, false),
            &s.pool,
            &s.entry(),
            RUN,
        )
        .unwrap_err();
        assert_eq!(
            failure.cause,
            StartupError::Execution(Error::UnsupportedInstruction)
        );
        let guest = failure.execution.unwrap();
        assert_eq!(guest.thread, s.word(8));
        assert_ne!(guest.thread, 0);
        assert_eq!(guest.failure.pc, GuestVa(s.base + 279));
        assert_eq!(guest.failure.phase, Phase::Decode);
        assert_eq!((guest.failure.steps, guest.failure.budget_used), (4, 6));
        assert_eq!(s.word(0), 0);
        s.done(Some(Error::UnsupportedInstruction));
    }
}

#[test]
fn independent_report_host_timeout_has_no_cleanup_pc() {
    let services = [Service::EventCreate, Service::EventWait];
    for native in [false, true] {
        let s = Setup::new(native, 1, services.len(), &[0; 8], |_, data, _| {
            let mut a = Code::default();
            a.begin();
            a.imm(7, data);
            a.imm(6, 0);
            a.imm(2, 0);
            a.call(0);
            a.load_rax(data);
            a.emit(&[0x48, 0x89, 0xc7]);
            a.imm(6, u64::MAX);
            a.call(1);
            a.end();
            a
        });
        let failure = run_machine_session_reported(
            &s.machine,
            &s.coordinator,
            s.dispatcher(&services, false),
            &s.pool,
            &s.entry(),
            RunLimits {
                timeout: Duration::from_millis(10),
                ..RUN
            },
        )
        .unwrap_err();
        assert_eq!(failure.cause, StartupError::Execution(Error::Limit));
        assert_eq!(failure.execution, None);
        s.done(None);
    }
}
