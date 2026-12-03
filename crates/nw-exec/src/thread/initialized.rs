//! Explicit scalar initializer calls on the thread that will enter the process.
use super::*;
use crate::init::{self, Lifecycle, State};
use crate::machine::{Machine, StopReason};
use crate::tls::RETURN_SENTINEL;

impl<P: MemoryPort> GuestThread<P> {
    /// Executes the explicit lifecycle and then this thread's prepared entry.
    ///
    /// The caller selects which modules the lifecycle owns (including whether
    /// the main CRT owns its own constructors), and supplies the constructor ABI
    /// arguments. Pointers must refer to retained canonical storage. The prepared
    /// process frame is kept intact: constructors use a lower frame, below its
    /// red zone, on the same thread, TLS and coordinator participant.
    ///
    /// Every constructor must actually return with a balanced stack. An explicit
    /// thread exit, cancellation, fault or exhausted shared budget records the
    /// failing call and prevents process entry. Intermediate returns never invoke
    /// the thread-exit/destructor protocol. No guest code runs under a pool lock.
    /// This does not prove linking, relocated templates or a target-specific ABI.
    pub fn run_initialized(
        mut self,
        machine: &Machine,
        lifecycle: &mut Lifecycle,
        constructor_args: [u64; 6],
        mut budget: u64,
    ) -> Result<Exit, init::Error> {
        if lifecycle.state() != State::Initializing {
            return Err(init::Error::Order);
        }
        let precheck = machine
            .check_participant(&self.participant)
            .and_then(|()| machine.check_entry(self.entry.pc));
        if let Err(error) = precheck {
            lifecycle.abort()?;
            return Ok(Exit {
                tag: self.tag,
                result: Err(error),
            });
        }
        for &call in lifecycle.init_calls() {
            if machine.check_entry(call.target).is_err() {
                lifecycle.abort()?;
                return Err(init::Error::Unadmitted(call));
            }
        }
        while let Some(call) = lifecycle.begin_init()? {
            let result = (|| {
                budget = budget.checked_sub(1).ok_or(Error::Limit)?;
                let rsp = (self.entry.rsp.0.checked_sub(128).ok_or(Error::Stack)? & !15)
                    .checked_sub(8)
                    .ok_or(Error::Stack)?;
                if rsp
                    .checked_sub(128)
                    .is_none_or(|redzone| redzone < self.block.stack().start().0)
                {
                    return Err(Error::Stack);
                }
                self.participant
                    .write(GuestVa(rsp), &RETURN_SENTINEL.0.to_le_bytes())?;
                let entry = Entry {
                    pc: call.target,
                    rsp: GuestVa(rsp),
                    args: constructor_args,
                    tp: self.block.tp(),
                    return_to: Some(RETURN_SENTINEL),
                };
                let outcome = machine.run_call(&mut self.participant, entry, budget)?;
                budget = budget
                    .checked_sub(outcome.budget_used)
                    .ok_or(Error::Limit)?;
                if outcome.reason != StopReason::Returned {
                    return Err(Error::Exited);
                }
                Ok(())
            })();
            lifecycle.finish(result)?;
        }
        Ok(Exit {
            tag: self.tag,
            result: machine
                .run_participant(&mut self.participant, self.entry, budget)
                .map(|outcome| outcome.registers.gpr[0]),
        })
    }
}
