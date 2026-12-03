//! Bounded execution evidence. No instruction bytes or register dumps are retained.
use super::{Error, Outcome, StopReason};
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

impl Phase {
    pub fn code(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Safepoint => "safepoint",
            Self::Fetch => "fetch",
            Self::Decode => "decode",
            Self::Instruction => "instruction",
            Self::Import => "import",
            Self::ServiceReply => "service-reply",
            Self::CallbackEntry => "callback-entry",
            Self::CallbackReturn => "callback-return",
            Self::EntryReturn => "entry-return",
            Self::ThreadExit => "thread-exit",
            Self::Budget => "budget",
        }
    }
}

/// A stopped canonical run, not a resumable register checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    pub error: Error,
    pub phase: Phase,
    /// Logical PC at the start of the failed phase. During a transition this
    /// can be an import token or return sentinel, not an instruction address.
    /// Keep real-input coordinates private; this is never a host code pointer.
    pub pc: GuestVa,
    /// Successfully completed interpreter instructions in this call. The
    /// failing instruction and service/return transitions do not increment it.
    pub steps: u64,
    /// Iterations charged from this call's instruction/transition budget,
    /// including the failing iteration, or zero when admission failed.
    pub budget_used: u64,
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
    pub phase: Phase,
    pub pc: GuestVa,
    pub steps: u64,
    pub budget_used: u64,
}
impl Trace {
    pub fn start(pc: GuestVa) -> Self {
        Self {
            phase: Phase::Admission,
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
        }
    }
}
