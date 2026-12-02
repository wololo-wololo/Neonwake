//! Audited, bounded Windows x64 fixture execution. Not a general native sandbox.
//! See docs/EXECUTION_BOUNDARY.md for the supported instruction and ABI contract.
mod audit;
pub mod fixture;
#[cfg(all(windows, target_arch = "x86_64"))]
mod native;
#[cfg(all(windows, target_arch = "x86_64"))]
mod runtime;
// Only for the `nw-exec-probe` worker binary; not part of the library API.
#[cfg(all(windows, target_arch = "x86_64"))]
#[doc(hidden)]
pub use native::FaultHandler;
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
}
impl From<nw_memory::Error> for Error {
    fn from(value: nw_memory::Error) -> Self {
        Self::Memory(value)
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
        }
    }
}
