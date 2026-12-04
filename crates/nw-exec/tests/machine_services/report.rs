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
        for fail in [0, 1, 2] {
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
                if fail == 1 {
                    asm.emit(&[0x0f, 0x0b]);
                } else if fail == 2 {
                    asm.call(0);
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
                InitializedEntry::authored(
                    s.entry(),
                    &mut life,
                    &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 2],
                ),
                RUN,
            );
            let error = if fail == 2 {
                Error::MissingImport
            } else {
                Error::UnsupportedInstruction
            };
            if fail != 0 {
                let failure = actual.unwrap_err();
                assert!(
                    matches!(failure.cause, StartupError::Initialization(init::Error::Failed(f))
                    if f.call.module == 0 && f.call.target == GuestVa(s.base + 64)
                    && f.error == error)
                );
                let execution = failure.execution.unwrap().failure;
                if fail == 1 {
                    assert_eq!(execution.phase, Phase::Decode);
                    assert_eq!(execution.import_call, None);
                    assert_eq!(execution.pc, GuestVa(s.base + 91));
                    assert_eq!((execution.steps, execution.budget_used), (4, 5));
                } else {
                    assert_eq!(execution.phase, Phase::Import);
                    assert_eq!(execution.pc, GuestVa(u64::from(IMPORT)));
                    assert_eq!((execution.steps, execution.budget_used), (6, 7));
                    assert_eq!(execution.import_call.as_ref().unwrap().import, ImportId(0));
                }
                assert_eq!(execution.error, error);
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
            s.done((fail != 0).then_some(error));
        }
    }
}

#[test]
fn reported_session_preserves_failed_import_call_evidence() {
    for native in [false, true] {
        let s = Setup::new(native, 1, 0, &[], |_, _, _| {
            let mut asm = Code::default();
            asm.begin();
            for (reg, value) in [7, 6, 2, 1, 8, 9]
                .into_iter()
                .zip([11u32, 22, 33, 44, 55, 66])
            {
                // Code::imm supports low registers; explicit REX.B for r8/r9.
                if reg >= 8 {
                    asm.emit(&[0x49, 0xb8 + reg - 8]);
                    asm.emit(&u64::from(value).to_le_bytes());
                } else {
                    asm.imm(reg, u64::from(value));
                }
            }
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
        let guest = failure.execution.unwrap();
        assert_ne!(guest.thread, 0);
        assert_eq!(guest.failure.error, Error::MissingImport);
        assert_eq!(guest.failure.phase, Phase::Import);
        assert_eq!(guest.failure.pc, GuestVa(u64::from(IMPORT)));
        assert_eq!(guest.failure.steps, 9);
        let call = guest.failure.import_call.unwrap();
        assert_eq!(call.import, ImportId(0));
        assert_eq!(call.args, [11, 22, 33, 44, 55, 66]);
        assert_eq!(call.rsp.0 % 16, 8);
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
        Service::RandomBytes,
    ];
    for native in [false, true] {
        for import in [false, true] {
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
                if import {
                    a.call(5);
                } else {
                    a.emit(&[0x0f, 0x0b]);
                }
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
            let error = if import {
                Error::UnsupportedProfile
            } else {
                Error::UnsupportedInstruction
            };
            assert_eq!(failure.cause, StartupError::Execution(error));
            let guest = failure.execution.unwrap();
            assert_eq!(guest.thread, s.word(8));
            assert_ne!(guest.thread, 0);
            assert_eq!(guest.failure.error, error);
            if import {
                assert_eq!(guest.failure.pc, GuestVa(u64::from(IMPORT + 5 * 16)));
                assert_eq!(guest.failure.phase, Phase::Import);
                assert_eq!((guest.failure.steps, guest.failure.budget_used), (6, 8));
                let call = guest.failure.import_call.as_ref().unwrap();
                assert_eq!(call.import, ImportId(5));
                assert_eq!(call.args[1], u64::MAX);
            } else {
                assert_eq!(guest.failure.pc, GuestVa(s.base + 279));
                assert_eq!(guest.failure.phase, Phase::Decode);
                assert_eq!((guest.failure.steps, guest.failure.budget_used), (4, 6));
                assert_eq!(guest.failure.import_call, None);
            }
            assert_eq!(s.word(0), 0);
            s.done(Some(error));
        }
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

#[test]
fn a_later_instruction_failure_does_not_retain_an_earlier_import_call() {
    for native in [false, true] {
        let s = Setup::new(native, 1, 1, &[], |_, _, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.call(0);
            asm.emit(&[0x0f, 0x0b]);
            asm
        });
        let failure = run_machine_session_reported(
            &s.machine,
            &s.coordinator,
            s.dispatcher(&[Service::ThreadSelf], false),
            &s.pool,
            &s.entry(),
            RUN,
        )
        .unwrap_err();
        let guest = failure.execution.unwrap();
        assert_eq!(guest.failure.error, Error::UnsupportedInstruction);
        assert_eq!(guest.failure.phase, Phase::Decode);
        assert_eq!(guest.failure.import_call, None);
        s.done(Some(Error::UnsupportedInstruction));
    }
}
