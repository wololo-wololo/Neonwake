//! Bounded execution evidence. No instruction bytes or full register dumps are retained.
use super::{Error, Outcome, StopReason};
use crate::coordinator::Request;
use nw_memory::GuestVa;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Admission,
    Safepoint,
    Fetch,
    Decode,
    Instruction,
    Import,
    ServiceReply,
    CallbackEntry,
    CallbackReturn,
    EntryReturn,
    ThreadExit,
    Budget,
}

/// A stopped canonical run, not a resumable register checkpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub error: Error,
    pub phase: Phase,
    /// Logical PC at the start of the failed phase. During a transition this
    /// can be an import token or return sentinel, not an instruction address.
    /// Keep real-input coordinates private; this is never a host code pointer.
    pub pc: GuestVa,
    /// Confirmed completed source instructions in this call. Native blocks
    /// count only after their exact completion trap: on NativeFault this is a
    /// lower bound that excludes the incomplete block's preceding instructions.
    /// Failing instructions and service/return transitions do not increment it.
    pub steps: u64,
    /// Iterations charged from this call's instruction/transition budget,
    /// including the failing iteration, or zero when admission failed.
    pub budget_used: u64,
    /// The failed import's six integer arguments and stack pointer, captured
    /// before dispatch. Present only in the import phase; never dereferenced.
    /// These guest values are private diagnostic data, not public log fields.
    /// Boxed only when an import fails, keeping the outer error type small.
    pub import_call: Option<Box<Request>>,
}

/// Successful run evidence without retaining the register image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Summary {
    pub value: u64,
    pub steps: u64,
    pub budget_used: u64,
    pub reason: StopReason,
}
impl From<Outcome> for Summary {
    fn from(outcome: Outcome) -> Self {
        Self {
            value: outcome.registers.gpr[0],
            steps: outcome.steps,
            budget_used: outcome.budget_used,
            reason: outcome.reason,
        }
    }
}

pub(super) struct Trace {
    pub import_call: Option<Request>,
    pub phase: Phase,
    pub pc: GuestVa,
    pub steps: u64,
    pub budget_used: u64,
}
impl Trace {
    pub fn start(pc: GuestVa) -> Self {
        Self {
            phase: Phase::Admission,
            import_call: None,
            pc,
            steps: 0,
            budget_used: 0,
        }
    }
    pub fn failure(self, error: Error) -> Failure {
        Failure {
            error,
            phase: self.phase,
            pc: self.pc,
            steps: self.steps,
            budget_used: self.budget_used,
            import_call: if self.phase == Phase::Import {
                self.import_call.map(Box::new)
            } else {
                None
            },
        }
    }
}
