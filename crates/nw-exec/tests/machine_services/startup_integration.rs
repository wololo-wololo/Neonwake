use super::*;
use nw_exec::{
    machine::Phase,
    services::{StartupError, run_machine_session_reported},
};

#[test]
fn process_callback_reports_preserve_root_result_or_exact_first_failure() {
    for native in [false, true] {
        for fail in [false, true] {
            let s = Setup::new(native, 1, 2, &[0; 16], |base, data, _| {
                let mut code = Code::default();
                code.begin();
                code.imm(7, base + 128);
                code.imm(6, 0x33);
                code.imm(2, 1);
                code.call(0);
                code.imm(0, 0x44);
                code.end();
                code.at(128);
                code.imm(0, 0x55);
                code.save_rax(data);
                if fail {
                    code.emit(&[0x0f, 0x0b]);
                }
                code.emit(&[0xc3]);
                code
            });
            let actual = run_machine_session_reported(
                &s.machine,
                &s.coordinator,
                s.dispatcher(&[Service::CxaExitRegister, Service::CxaExitFinalize], false),
                &s.pool,
                &s.entry(),
                RUN,
            );
            if fail {
                let report = actual.unwrap_err();
                assert_eq!(
                    report.cause,
                    StartupError::Execution(Error::UnsupportedInstruction)
                );
                let guest = report.execution.unwrap();
                assert_ne!(guest.thread, 0);
                assert_eq!(guest.failure.phase, Phase::Decode);
                assert_eq!(guest.failure.pc, GuestVa(s.base + 151));
                assert_eq!((guest.failure.steps, guest.failure.budget_used), (12, 15));
            } else {
                let summary = actual.unwrap();
                assert_eq!(
                    (summary.value, summary.steps, summary.budget_used),
                    (0x44, 13, 17)
                );
            }
            assert_eq!(s.word(0), 0x55);
            assert_eq!(s.word(8), 0);
            s.done(fail.then_some(Error::UnsupportedInstruction));
        }
    }
}
