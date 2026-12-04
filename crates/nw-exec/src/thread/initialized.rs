//! Explicit scalar initializer calls on the thread that will enter the process.
use super::*;
use crate::init::{self, CallerProfile, Lifecycle, Phase};
use crate::machine::{Machine, StopReason, call_frame};
use crate::tls::RETURN_SENTINEL;

/// Initialization policy failure, with execution evidence only when a Machine
/// call failed. The lifecycle error retains the constructor's module and phase.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitializationFailure {
    pub error: init::Error,
    pub execution: Option<crate::machine::Failure>,
}
impl From<init::Error> for InitializationFailure {
    fn from(error: init::Error) -> Self {
        Self {
            error,
            execution: None,
        }
    }
}

impl<P: MemoryPort> GuestThread<P> {
    /// Executes the explicit lifecycle and then this thread's prepared entry.
    ///
    /// The caller selects which modules the lifecycle owns (including whether
    /// the main CRT owns its own constructors), and supplies each module's
    /// caller profile, indexed by module position (#140). A planned call whose
    /// module has no profile is [`init::Error::Unadmitted`] before any call
    /// runs: no register set is assumed for an unverified caller. A profile's
    /// status check applies to its module's DT_INIT only. Pointers must refer
    /// to retained canonical storage. The prepared
    /// process frame is kept intact: constructors use a lower frame, below its
    /// red zone, on the same thread, TLS and coordinator participant.
    ///
    /// A `DT_INIT` that owns a delegated shared preinit span
    /// ([`Lifecycle::shared_preinit`]) must also have read every slot of that
    /// span with guest instruction loads before it returns; otherwise the call
    /// fails with [`Error::PreinitUnconsumed`] and the entry never starts.
    ///
    /// Every constructor must actually return with a balanced stack. An explicit
    /// thread exit, cancellation, fault or exhausted shared budget records the
    /// failing call and prevents process entry. Intermediate returns never invoke
    /// the thread-exit/destructor protocol. No guest code runs under a pool lock.
    /// This does not prove linking, relocated templates or a target-specific ABI.
    pub fn run_initialized(
        self,
        machine: &Machine,
        lifecycle: &mut Lifecycle,
        profiles: &[Option<CallerProfile>],
        budget: u64,
    ) -> Result<Exit, init::Error> {
        self.run_initialized_reported(machine, lifecycle, profiles, budget)
            .map(ReportedExit::into_exit)
            .map_err(|failure| failure.error)
    }

    /// Like [`Self::run_initialized`], retaining the failing call's Machine
    /// evidence. Success totals include constructors and entry; failure counters
    /// describe the failed call only. Earlier completed calls remain in Lifecycle.
    pub fn run_initialized_reported(
        mut self,
        machine: &Machine,
        lifecycle: &mut Lifecycle,
        profiles: &[Option<CallerProfile>],
        mut budget: u64,
    ) -> Result<ReportedExit, InitializationFailure> {
        let initial_budget = budget;
        let mut steps = 0;
        if !lifecycle.is_fresh() {
            return Err(init::Error::Order.into());
        }
        let precheck = machine
            .check_participant(&self.participant)
            .and_then(|()| machine.check_entry(self.entry.pc));
        if let Err(error) = precheck {
            lifecycle.abort()?;
            return Ok(ReportedExit {
                tag: self.tag,
                result: Err(crate::machine::Failure {
                    error,
                    phase: crate::machine::Phase::Admission,
                    import_call: None,
                    pc: self.entry.pc,
                    steps: 0,
                    budget_used: 0,
                }),
            });
        }
        let profile_of = |module: usize| profiles.get(module).copied().flatten();
        for &call in lifecycle.init_calls() {
            if profile_of(call.module).is_none() || machine.check_entry(call.target).is_err() {
                lifecycle.abort()?;
                return Err(init::Error::Unadmitted(call).into());
            }
        }
        while let Some(call) = lifecycle.begin_init()? {
            // A DT_INIT that owns a delegated preinit span must read every
            // slot of it during this call (docs/PREINIT_OWNERSHIP.md).
            let owned = (call.phase == init::Phase::Init)
                .then(|| {
                    lifecycle
                        .shared_preinit()
                        .iter()
                        .find(|d| d.module == call.module && d.initializer == call.target)
                        .map(|d| d.array)
                })
                .flatten();
            let mut execution = None;
            let mut returned = None;
            let result = (|| {
                // Checked for every planned call above.
                let profile = profile_of(call.module).ok_or(Error::Host)?;
                budget = budget.checked_sub(1).ok_or(Error::Limit)?;
                let rsp = call_frame(self.entry.rsp.0)?;
                if rsp
                    .checked_sub(128)
                    .is_none_or(|redzone| redzone < self.block.stack().start().0)
                {
                    return Err(Error::Stack);
                }
                self.participant
                    .write(GuestVa(rsp), &RETURN_SENTINEL.0.to_le_bytes())?;
                if let Some(span) = owned {
                    let watch = init::SlotWatch::new(span).ok_or(Error::Limit)?;
                    if self.participant.arm_watch(watch).is_some() {
                        return Err(Error::Reentry);
                    }
                }
                let entry = Entry {
                    pc: call.target,
                    rsp: GuestVa(rsp),
                    args: profile.args,
                    tp: self.block.tp(),
                    tcb: self.block.tcb(),
                    return_to: Some(RETURN_SENTINEL),
                };
                let outcome = machine
                    .run_call_reported(&mut self.participant, entry, budget)
                    .map_err(|failure| {
                        let error = failure.error;
                        execution = Some(failure);
                        error
                    })?;
                budget = budget
                    .checked_sub(outcome.budget_used)
                    .ok_or(Error::Limit)?;
                if outcome.reason != StopReason::Returned {
                    return Err(Error::Exited);
                }
                if call.phase == Phase::Init
                    && let Some(status) = profile.init_status
                    && outcome.registers.gpr[0] as u32 != status as u32
                {
                    return Err(Error::InitStatus);
                }
                // Every completed instruction consumed this shared budget.
                steps += outcome.steps;
                returned = Some(outcome);
                Ok(())
            })();
            // Disarmed on every path; only a returned owner is judged. Its
            // refusal keeps the returned call's evidence: it ran and retired
            // `steps` instructions before returning to the sentinel.
            let watch = self.participant.take_watch();
            let result = match (result, owned, returned) {
                (Ok(()), Some(_), returned) if !watch.is_some_and(|w| w.complete()) => {
                    execution = returned.map(|outcome| crate::machine::Failure {
                        error: Error::PreinitUnconsumed,
                        phase: crate::machine::Phase::EntryReturn,
                        import_call: None,
                        pc: RETURN_SENTINEL,
                        steps: outcome.steps,
                        budget_used: outcome.budget_used,
                    });
                    Err(Error::PreinitUnconsumed)
                }
                (result, _, _) => result,
            };
            lifecycle
                .finish(result)
                .map_err(|error| InitializationFailure { error, execution })?;
        }
        Ok(ReportedExit {
            tag: self.tag,
            result: machine
                .run_participant_reported(&mut self.participant, self.entry, budget)
                .map(|outcome| crate::machine::Summary {
                    value: outcome.registers.gpr[0],
                    reason: outcome.reason,
                    steps: steps + outcome.steps,
                    budget_used: initial_budget - budget + outcome.budget_used,
                }),
        })
    }
}
