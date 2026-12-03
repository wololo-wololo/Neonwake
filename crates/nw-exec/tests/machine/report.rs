use super::*;
use nw_exec::machine::Phase;

#[test]
fn failure_report_stops_at_unsupported_instruction_after_committed_store() {
    for native in [false, true] {
        // Store A; unsupported UD2; unreachable store B.
        let s = setup(
            &[0xc6, 7, 0x41, 0x0f, 0x0b, 0xc6, 0x47, 1, 0x42],
            native,
            &[],
        );
        let mut entry = s.entry;
        entry.args[0] = s.base + 0x10000;
        let failure = s
            .machine
            .run_reported(s.c.enter().unwrap(), entry, 100)
            .unwrap_err();
        assert_eq!(failure.error, Error::UnsupportedInstruction);
        assert_eq!(failure.phase, Phase::Decode);
        assert_eq!(failure.pc, GuestVa(s.base + 3));
        assert_eq!((failure.steps, failure.budget_used), (1, 2));
        close(&s);
        let mut data = [0; 2];
        s.memory
            .read_exact(GuestVa(s.base + 0x10000), &mut data)
            .unwrap();
        assert_eq!(data, [0x41, 0]);
    }
}

#[test]
fn failure_report_distinguishes_fetch_effect_budget_and_balanced_return() {
    for native in [false, true] {
        for (code, budget, phase, steps, used, offset) in [
            (&[0x90][..], 4, Phase::Fetch, 1, 2, 1),
            (&[0x48, 0x8b, 7], 4, Phase::Instruction, 0, 1, 0),
            (&[0xeb, 0xfe], 3, Phase::Budget, 3, 3, 0),
            (&[0xc3], 0, Phase::Budget, 0, 0, 0),
            (&[0xc2, 8, 0], 4, Phase::EntryReturn, 1, 2, 0),
        ] {
            let s = setup(code, native, &[]);
            let mut entry = s.entry;
            entry.args[0] = s.base + 0x40000;
            let failure = s
                .machine
                .run_reported(s.c.enter().unwrap(), entry, budget)
                .unwrap_err();
            assert_eq!(failure.phase, phase);
            assert_eq!((failure.steps, failure.budget_used), (steps, used));
            assert_eq!(
                failure.pc,
                if phase == Phase::EntryReturn {
                    RETURN_SENTINEL
                } else {
                    GuestVa(s.base + offset)
                }
            );
            close(&s);
        }
        let s = setup(&[0xc3], native, &[]);
        let summary: nw_exec::machine::Summary = s
            .machine
            .run_reported(s.c.enter().unwrap(), s.entry, 4)
            .unwrap()
            .into();
        assert_eq!(summary.reason, nw_exec::machine::StopReason::Returned);
        assert_eq!(
            (summary.value, summary.steps, summary.budget_used),
            (0, 1, 2)
        );
        close(&s);
    }
}

#[test]
fn failure_report_does_not_claim_execution_before_memory_identity_admission() {
    let s = setup(&[0xc3], false, &[]);
    let foreign = setup(&[0xc3], false, &[]);
    let failure = foreign
        .machine
        .run_reported(s.c.enter().unwrap(), s.entry, 10)
        .unwrap_err();
    assert_eq!(failure.error, Error::StaleCapability);
    assert_eq!(failure.phase, Phase::Admission);
    assert_eq!(failure.pc, s.entry.pc);
    assert_eq!((failure.steps, failure.budget_used), (0, 0));
    close(&s);
    close(&foreign);
}

#[test]
fn failure_report_records_import_reply_transition_without_inventing_an_instruction() {
    let token = GuestVa(0x70000000);
    // Load logical import token; tail transfer. Callback target will be refused.
    let code = [0xb8, 0, 0, 0, 0x70, 0xff, 0xe0];
    for native in [false, true] {
        for callback in [false, true] {
            let s = setup(&code, native, &[(token, ImportId(1))]);
            let failure = std::thread::scope(|scope| {
                let p = s.c.enter().unwrap();
                let worker = scope.spawn(|| s.machine.run_reported(p, s.entry, 32));
                loop {
                    let mut sealed =
                        s.c.seal(s.c.quiesce(Duration::from_secs(3)).unwrap())
                            .map_err(|e| e.1)
                            .unwrap();
                    let request = sealed.requests().next();
                    if let Some((id, request)) = request {
                        if !callback {
                            s.c.service(&mut sealed, |a| {
                                a.write(request.rsp, &(s.base + 0x40000).to_le_bytes())
                            })
                            .unwrap();
                        }
                        s.c.respond(
                            &mut sealed,
                            id,
                            if callback {
                                Reply::Callback {
                                    entry: GuestVa(s.base + 0x40000),
                                    args: [0; 6],
                                }
                            } else {
                                Reply::Return { rax: 1, rdx: 0 }
                            },
                        )
                        .unwrap();
                        s.c.resume(sealed).map_err(|e| e.1).unwrap();
                        break;
                    }
                    s.c.resume(sealed).map_err(|e| e.1).unwrap();
                    std::thread::yield_now();
                }
                worker.join().unwrap().unwrap_err()
            });
            assert_eq!(failure.error, Error::Range);
            assert_eq!(
                failure.phase,
                if callback {
                    Phase::CallbackEntry
                } else {
                    Phase::ServiceReply
                }
            );
            assert_eq!(failure.pc, token);
            assert_eq!((failure.steps, failure.budget_used), (2, 4));
            close(&s);
        }
    }
}

#[test]
fn failure_report_attributes_import_call_and_callback_return_transitions() {
    let token = GuestVa(0x70000000);
    // Load logical import token; tail transfer. Offset 7 is a callback that
    // pops one extra slot, so its return to the sentinel is unbalanced.
    let code = [0xb8, 0, 0, 0, 0x70, 0xff, 0xe0, 0xc2, 8, 0];
    for native in [false, true] {
        for close_session in [false, true] {
            let s = setup(&code, native, &[(token, ImportId(1))]);
            let failure = std::thread::scope(|scope| {
                let p = s.c.enter().unwrap();
                let worker = scope.spawn(|| s.machine.run_reported(p, s.entry, 32));
                loop {
                    let mut sealed =
                        s.c.seal(s.c.quiesce(Duration::from_secs(3)).unwrap())
                            .map_err(|e| e.1)
                            .unwrap();
                    let request = sealed.requests().next().map(|(id, _)| id);
                    if let Some(id) = request {
                        if close_session {
                            s.c.close(sealed).map_err(|e| e.1).unwrap();
                        } else {
                            let entry = GuestVa(s.base + 7);
                            let reply = Reply::Callback {
                                entry,
                                args: [0; 6],
                            };
                            s.c.respond(&mut sealed, id, reply).unwrap();
                            s.c.resume(sealed).map_err(|e| e.1).unwrap();
                        }
                        break;
                    }
                    s.c.resume(sealed).map_err(|e| e.1).unwrap();
                    std::thread::yield_now();
                }
                worker.join().unwrap().unwrap_err()
            });
            if close_session {
                // The import call itself failed: no instruction ran at the token.
                assert_eq!(failure.error, Error::Closed);
                assert_eq!(failure.phase, Phase::Import);
                assert_eq!(failure.pc, token);
                assert_eq!((failure.steps, failure.budget_used), (2, 3));
            } else {
                assert_eq!(failure.error, Error::Stack);
                assert_eq!(failure.phase, Phase::CallbackReturn);
                assert_eq!(failure.pc, RETURN_SENTINEL);
                assert_eq!((failure.steps, failure.budget_used), (3, 5));
                close(&s);
            }
        }
    }
}
