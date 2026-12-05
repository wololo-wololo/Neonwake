//! Audited, bounded Windows x64 fixture execution. Not a general native sandbox.
//! See docs/EXECUTION_BOUNDARY.md for the supported instruction and ABI contract.
mod audit;
pub mod coordinator;
mod decode;
pub mod fixture;
pub mod init;
pub mod linking;
pub mod machine;
#[cfg(all(windows, target_arch = "x86_64"))]
mod native;
#[cfg(all(windows, target_arch = "x86_64"))]
mod runtime;
pub mod services;
mod stack_frame;
pub mod startup;
pub mod thread;
pub mod tls;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use runtime::Runtime;

pub use audit::{Function, Plan, audit};
use nw_memory::GuestVa;

/// A guest token for the explicit fixture service ABI, never a native address.
pub const SERVICE: GuestVa = GuestVa(0x70000000);
pub const MAX_FUNCTIONS: usize = 64;
pub const MAX_CODE_BYTES: usize = 65536;
pub const MAX_FUNCTION_BYTES: usize = 4096;

/// A control-flow form the auditor refuses because it could run guest code
/// without bound and without reaching an inserted safepoint poll (#63), so a
/// quiesce could not complete. Admitted loops are polled instead: Jcc and JMP
/// back-edges, including self-loops (docs/EXECUTION_COORDINATOR.md, "Native
/// safepoint polls", has each decision and its cost).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unpolled {
    /// `LOOP`, `LOOPE`, `LOOPNE`, `JRCXZ` or `JECXZ`.
    CounterBranch,
    /// A `CALL` or `JMP` through a register or memory, other than an
    /// admitted import call.
    Indirect,
    /// A direct `CALL rel32`: an intra-image call, which permits recursion.
    Call,
    /// A `REP`/`REPNE` string instruction: up to 2^64 iterations in one
    /// instruction, with no instruction boundary to poll at.
    RepString,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Range,
    UnsupportedInstruction,
    /// Guest unsigned division by zero or a quotient outside its destination width.
    DivideError,
    /// Refused control flow that no safepoint poll would bound.
    Unpolled(Unpolled),
    Stack,
    MissingImport,
    MissingFunction,
    Memory(nw_memory::Error),
    Host,
    /// Observed native exception; Failure retains its logical PC. Counts
    /// exclude the incomplete native block and are a lower bound on progress.
    NativeFault(u32),
    Thread,
    Reentry,
    ImportPanic,
    Cancelled,
    UnsupportedHost,
    /// The address mode, layout or access form is outside the admitted profile.
    UnsupportedProfile,
    /// A capability from another coordinator or an earlier epoch/space.
    StaleCapability,
    /// An operation in the wrong phase, or a duplicate one.
    OutOfOrder,
    /// Admission is closed for now; a later deliberate attempt may succeed.
    Busy,
    /// Participants did not all acknowledge in time; the session is closed.
    QuiescenceTimeout,
    /// A participant ended without exiting; its stop is unproved.
    ParticipantLost,
    /// The session failed or was closed.
    Closed,
    /// A guest thread's TLS block, slot or entry frame failed (#66). Never
    /// `tls::Error::Memory`: guest-memory failures are [`Error::Memory`].
    Tls(tls::Error),
    /// A run's guest thread ended through a [`coordinator::Reply::Exit`]
    /// answer. Internal to the native runtime: it stops the run's guest
    /// frames like any sticky error, and the run then reports `Ok` with
    /// the exit value instead. No run or service returns it.
    Exited,
    /// A guest thread's end was reported holding a value under a thread
    /// key whose destructor (this guest address) never ran: its run ended
    /// without the exit calls that run destructors (a participant not run
    /// by the native runtime, or a driver that bypassed them). The session
    /// stops rather than skip it (#67).
    KeyDestructor(u64),
    /// A [`coordinator::Reply::Callback`] would nest deeper than
    /// [`coordinator::MAX_CALLBACK_DEPTH`] callbacks on one participant.
    CallbackDepth,
    /// A guest thread called `ThreadExit` (`pthread_exit`) while its exit
    /// was already running key destructors: libthr panics there, so the
    /// session stops (#67).
    ExitInDestructor,
    /// A system-module or image lifecycle import was refused: an
    /// unqualified identifier, an unbalanced release, or runtime image
    /// lifecycle (docs/MODULE_LIFECYCLE.md). It is the run's first stop.
    ModuleLifecycle(services::modules::Refusal),
    /// An initializer whose caller profile checks its C `int` status
    /// ([`init::CallerProfile::init_status`]) returned another one (#140).
    InitStatus,
    /// A guest called the C++ pure-virtual handler (`PureVirtualCall`),
    /// which never returns: the program is terminated (#139). It is the
    /// run's first stop.
    PureVirtualCall,
    /// A `DT_INIT` that owns a delegated shared preinit span returned without
    /// guest instruction loads of every slot of that span, so its ownership
    /// was not demonstrated (docs/PREINIT_OWNERSHIP.md). The call fails.
    PreinitUnconsumed,
}
impl From<nw_memory::Error> for Error {
    fn from(value: nw_memory::Error) -> Self {
        Self::Memory(value)
    }
}
/// A guest-memory failure is [`Error::Memory`] whichever layer saw it, so a
/// caller matches one variant: pool and entry writes through a participant
/// and the pool's own checked arithmetic on guest ranges look the same.
impl From<tls::Error> for Error {
    fn from(value: tls::Error) -> Self {
        match value {
            tls::Error::Memory(error) => Self::Memory(error),
            other => Self::Tls(other),
        }
    }
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Limit => "execution-limit",
            Self::Range => "execution-range",
            Self::UnsupportedInstruction => "unsupported-instruction",
            Self::DivideError => "guest-divide-error",
            Self::Unpolled(Unpolled::CounterBranch) => "unpolled-counter-branch",
            Self::Unpolled(Unpolled::Indirect) => "unpolled-indirect-transfer",
            Self::Unpolled(Unpolled::Call) => "unpolled-call",
            Self::Unpolled(Unpolled::RepString) => "unpolled-rep-string",
            Self::Stack => "invalid-guest-stack",
            Self::MissingImport => "missing-import",
            Self::MissingFunction => "missing-function",
            Self::Memory(_) => "guest-memory-error",
            Self::Host => "host-execution-error",
            Self::NativeFault(_) => "native-cpu-fault",
            Self::Thread => "worker-thread-error",
            Self::Reentry => "unsupported-reentry",
            Self::ImportPanic => "import-panic",
            Self::Cancelled => "cancelled",
            Self::UnsupportedHost => "unsupported-host",
            Self::UnsupportedProfile => "unsupported-profile",
            Self::StaleCapability => "stale-capability",
            Self::OutOfOrder => "out-of-order",
            Self::Busy => "busy",
            Self::QuiescenceTimeout => "quiescence-timeout",
            Self::ParticipantLost => "participant-lost",
            Self::Closed => "closed",
            Self::Tls(error) => error.code(),
            Self::Exited => "guest-thread-exited",
            Self::KeyDestructor(_) => "key-destructor",
            Self::CallbackDepth => "callback-depth",
            Self::ExitInDestructor => "exit-in-destructor",
            Self::ModuleLifecycle(refusal) => refusal.reason.code(),
            Self::InitStatus => "init-status",
            Self::PureVirtualCall => "pure-virtual-call",
            Self::PreinitUnconsumed => "preinit-unconsumed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, tls};

    #[test]
    fn tls_memory_errors_are_memory_errors() {
        let memory = nw_memory::Error::Overflow;
        assert_eq!(
            Error::from(tls::Error::Memory(memory)),
            Error::Memory(memory)
        );
        assert_eq!(
            Error::from(tls::Error::Exhausted),
            Error::Tls(tls::Error::Exhausted)
        );
        // The pool's own range check, through the same conversion a guest
        // thread's start uses.
        let range = nw_memory::ByteRange::new(nw_memory::GuestVa(u64::MAX), 16)
            .map_err(tls::Error::from)
            .map_err(Error::from);
        assert!(matches!(range, Err(Error::Memory(_))));
    }
}
