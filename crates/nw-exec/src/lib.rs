//! Audited, bounded Windows x64 fixture execution. Not a general native sandbox.
//! See docs/EXECUTION_BOUNDARY.md for the supported instruction and ABI contract.
mod audit;
pub mod coordinator;
pub mod fixture;
#[cfg(all(windows, target_arch = "x86_64"))]
mod native;
#[cfg(all(windows, target_arch = "x86_64"))]
mod runtime;
#[cfg(all(windows, target_arch = "x86_64"))]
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Range,
    UnsupportedInstruction,
    Stack,
    MissingImport,
    MissingFunction,
    Memory(nw_memory::Error),
    Host,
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
    /// A guest thread's TLS block, slot or entry frame failed (#66).
    Tls(tls::Error),
}
impl From<nw_memory::Error> for Error {
    fn from(value: nw_memory::Error) -> Self {
        Self::Memory(value)
    }
}
impl From<tls::Error> for Error {
    fn from(value: tls::Error) -> Self {
        Self::Tls(value)
    }
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Limit => "execution-limit",
            Self::Range => "execution-range",
            Self::UnsupportedInstruction => "unsupported-instruction",
            Self::Stack => "invalid-guest-stack",
            Self::MissingImport => "missing-import",
            Self::MissingFunction => "missing-function",
            Self::Memory(_) => "guest-memory-error",
            Self::Host => "host-execution-error",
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
        }
    }
}
