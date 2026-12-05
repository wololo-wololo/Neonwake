use super::*;
use crate::{
    coordinator::{MAX_CALLBACK_DEPTH, Reply, Request},
    tls::{Entry, RETURN_SENTINEL},
};

#[derive(Clone, Copy)]
enum Origin {
    Import,
    Exit,
}
struct Continuation {
    saved: Registers,
    expected_rsp: u64,
    origin: Origin,
}
struct Running<P: MemoryPort>(Participant<P>);
impl<P: MemoryPort> Drop for Running<P> {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// The return-address slot for a nested host-initiated call below `rsp`: it
/// skips the 128-byte red zone, aligns to 16 and leaves `slot + 8` 16-aligned
/// as the SysV ABI requires at function entry. Shared by callbacks and
/// initializer calls so both preserve the suspended frame identically. O(1).
pub(crate) fn call_frame(rsp: u64) -> Result<u64, Error> {
    (rsp.checked_sub(128).ok_or(Error::Stack)? & !15)
        .checked_sub(8)
        .ok_or(Error::Stack)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    Returned,
    Exited,
}

#[derive(Clone, Copy, Debug)]
pub struct Outcome {
    pub registers: Registers,
    pub steps: u64,
    /// Instruction and coordinator/callback transition iterations consumed.
    pub budget_used: u64,
    pub reason: StopReason,
}

impl Machine {
    /// Execute a prepared canonical entry. No host recursion follows guest
    /// CALLs or callbacks. Each step/transition consumes budget and polls; a
    /// synchronous error proves this participant stopped before leaving it.
    pub fn run<P: MemoryPort>(
        &self,
        participant: Participant<P>,
        entry: Entry,
        budget: u64,
    ) -> Result<Outcome, Error> {
        self.run_reported(participant, entry, budget)
            .map_err(|failure| failure.error)
    }

    /// Like [`Self::run`], retaining the exact stopping phase and bounded
    /// progress on failure. The participant leaves before this returns.
    pub fn run_reported<P: MemoryPort>(
        &self,
        participant: Participant<P>,
        entry: Entry,
        budget: u64,
    ) -> Result<Outcome, Failure> {
        let mut running = Running(participant);
        self.run_participant_reported(&mut running.0, entry, budget)
    }

    // Keep participant borrows private: a failed run cannot be resumed while
    // its service/callback state remains in the coordinator.
    pub(crate) fn run_participant_reported<P: MemoryPort>(
        &self,
        p: &mut Participant<P>,
        entry: Entry,
        budget: u64,
    ) -> Result<Outcome, Failure> {
        self.execute(p, entry, budget, true)
    }

    pub(crate) fn run_call_reported<P: MemoryPort>(
        &self,
        p: &mut Participant<P>,
        entry: Entry,
        budget: u64,
    ) -> Result<Outcome, Failure> {
        self.execute(p, entry, budget, false)
    }

    fn execute<P: MemoryPort>(
        &self,
        p: &mut Participant<P>,
        entry: Entry,
        budget: u64,
        complete_thread: bool,
    ) -> Result<Outcome, Failure> {
        let mut trace = report::Trace::start(entry.pc);
        #[cfg(all(windows, target_arch = "x86_64"))]
        let mut native = None;
        let result = (|| -> Result<Outcome, Error> {
            p.check_memory(&self.memory)?;
            #[cfg(all(windows, target_arch = "x86_64"))]
            if complete_thread && let Some(config) = &self.native {
                native = Some(native_run::Runner::new(config)?);
            }
            let mut r = Registers {
                rip: entry.pc.0,
                fs: entry.tp.0,
                tcb: entry.tcb,
                ..Registers::default()
            };
            r.gpr[4] = entry.rsp.0;
            r.set_args(entry.args);
            let mut frames = Vec::<Continuation>::with_capacity(MAX_CALLBACK_DEPTH as usize);
            let mut reply: Option<(Reply, Origin)> = None;
            let mut steps = 0;
            let mut budget_used = 0;
            while budget_used < budget {
                budget_used += 1;
                trace.budget_used = budget_used;
                trace.pc = GuestVa(r.rip);
                trace.phase = Phase::Safepoint;
                p.safepoint()?;
                if let Some((answer, origin)) = reply.take() {
                    match answer {
                        Reply::Exit { value } => {
                            r.gpr[0] = value;
                            return Ok(Outcome {
                                registers: r,
                                steps,
                                budget_used,
                                reason: StopReason::Exited,
                            });
                        }
                        Reply::Return { rax, rdx } => {
                            trace.phase = Phase::ServiceReply;
                            if matches!(origin, Origin::Exit) {
                                return Err(Error::OutOfOrder);
                            }
                            // The service may have modified its return slot. Read
                            // canonical bytes now; never restore an old frame copy.
                            let mut bytes = [0; 8];
                            p.read(access(r.tcb, r.gpr[4], 8, false)?, &mut bytes)?;
                            let target = u64::from_le_bytes(bytes);
                            if target != RETURN_SENTINEL.0 {
                                self.target(target)?;
                            }
                            r.gpr[4] = r.gpr[4].checked_add(8).ok_or(Error::Stack)?;
                            r.rip = target;
                            r.gpr[0] = rax;
                            r.gpr[2] = rdx;
                        }
                        Reply::Callback {
                            entry: callback,
                            args,
                        } => {
                            trace.phase = Phase::CallbackEntry;
                            if frames.len() >= MAX_CALLBACK_DEPTH as usize {
                                return Err(Error::CallbackDepth);
                            }
                            self.target(callback.0)?;
                            // Preserve the suspended guest frame and its red zone.
                            // Only the logical sentinel is written; host continuation
                            // metadata stays in this bounded host Vec.
                            let at = call_frame(r.gpr[4])?;
                            p.write(
                                access(r.tcb, at, 8, true)?,
                                &RETURN_SENTINEL.0.to_le_bytes(),
                            )?;
                            frames.push(Continuation {
                                saved: r,
                                expected_rsp: at + 8,
                                origin,
                            });
                            r.gpr[4] = at;
                            r.rip = callback.0;
                            r.set_args(args);
                        }
                    }
                }
                trace.pc = GuestVa(r.rip);
                if r.rip == RETURN_SENTINEL.0 {
                    if let Some(frame) = frames.pop() {
                        trace.phase = Phase::CallbackReturn;
                        if r.gpr[4] != frame.expected_rsp {
                            return Err(Error::Stack);
                        }
                        let result = r.gpr[0];
                        r = frame.saved;
                        reply = Some((p.returned(result)?, frame.origin));
                        continue;
                    }
                    trace.phase = Phase::EntryReturn;
                    if !entry.is_return(GuestVa(r.rip), GuestVa(r.gpr[4]))? {
                        return Err(Error::Stack);
                    }
                    trace.phase = Phase::ThreadExit;
                    if complete_thread && let Some(answer) = p.exiting(r.gpr[0])? {
                        reply = Some((answer, Origin::Exit));
                        continue;
                    }
                    return Ok(Outcome {
                        registers: r,
                        steps,
                        budget_used,
                        reason: StopReason::Returned,
                    });
                }
                if let Some(&import) = self.imports.get(&GuestVa(r.rip)) {
                    trace.phase = Phase::Import;
                    let request = Request {
                        import,
                        args: r.args(),
                        rsp: GuestVa(r.gpr[4]),
                    };
                    trace.import_call = Some(request);
                    if self.traps_from.is_some_and(|first| import.0 >= first.0) {
                        return Err(Error::MissingImport);
                    }
                    reply = Some((p.call(request)?, Origin::Import));
                    continue;
                }
                #[cfg(all(windows, target_arch = "x86_64"))]
                let step = if let Some(native) = &mut native {
                    native.step(self, p, &mut r, budget - budget_used + 1)
                } else {
                    self.step_reported(p, &mut r).map(|_| 1)
                };
                #[cfg(not(all(windows, target_arch = "x86_64")))]
                let step = self.step_reported(p, &mut r).map(|_| 1);
                let completed = step.map_err(|(phase, error)| {
                    trace.phase = phase;
                    if matches!(error, Error::NativeFault(_)) {
                        trace.pc = GuestVa(r.rip);
                    }
                    error
                })?;
                budget_used += completed - 1;
                trace.budget_used = budget_used;
                steps += completed;
                trace.steps = steps;
            }
            trace.pc = GuestVa(r.rip);
            trace.phase = Phase::Budget;
            Err(Error::Limit)
        })();
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(native) = &mut native
            && let Err(error) = native.close()
        {
            return Err(trace.failure(error));
        }
        result.map_err(|error| trace.failure(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Behaviour-preservation check for the extracted helper: compare it with
    // the previous inline expression on edge and varied stack pointers.
    #[test]
    fn call_frame_matches_the_previous_inline_expression() {
        let old = |rsp: u64| -> Result<u64, Error> {
            (rsp.checked_sub(128).ok_or(Error::Stack)? & !15)
                .checked_sub(8)
                .ok_or(Error::Stack)
        };
        let mut inputs = vec![0, 1, 8, 127, 128, 129, 135, 136, 143, 144, 145, u64::MAX];
        inputs.extend((0..4096u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
        for rsp in inputs {
            let (new, old) = (call_frame(rsp), old(rsp));
            assert_eq!(new.as_ref().ok(), old.as_ref().ok(), "rsp {rsp:#x}");
            assert_eq!(new.is_err(), old.is_err(), "rsp {rsp:#x}");
            if let Ok(at) = new {
                assert_eq!((at + 8) % 16, 0);
                assert!(at + 8 + 128 <= rsp);
            }
        }
    }
}
