//! Strict, versioned replay of self-contained fixtures.
//!
//! There is deliberately no permissive mode: unsupported or incomplete work is
//! reported as failed, partial or untested and can never become a pass.
#![forbid(unsafe_code)]

mod fixture;
mod gpu;
pub mod json;
mod matrix;
mod memory;
mod replay;
mod report;
mod synthetic;

pub use fixture::{Fixture, MAX_FILE_BYTES};
pub use gpu::replay_gpu;
pub use matrix::{MAX_RESULTS_BYTES, Results, matrix_json};
pub use replay::{Injection, replay};
pub use report::{Completeness, Report, Verdict};

/// Defines an enum whose variants have stable text names.
macro_rules! named_enum {
    ($(#[$meta:meta])* $type:ident { $($(#[$attr:meta])* $variant:ident => $name:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
        pub enum $type { $($(#[$attr])* $variant),+ }

        #[allow(dead_code, reason = "not every enum needs both directions")]
        impl $type {
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }

            pub fn parse(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}
pub(crate) use named_enum;

named_enum! {
    /// Stable failure identifier; names are part of the report format.
    Reason {
        InputUnavailable => "input-unavailable",
        LimitExceeded => "limit-exceeded",
        MalformedFixture => "malformed-fixture",
        UnsupportedVersion => "unsupported-version",
        TruncatedFixture => "truncated-fixture",
        UnknownReference => "unknown-reference",
        RangeOutOfBounds => "range-out-of-bounds",
        OverlappingMapping => "overlapping-mapping",
        MissingOracle => "missing-oracle",
        UndeclaredCapability => "undeclared-capability",
        UnsupportedCapability => "unsupported-capability",
        CaptureIncomplete => "capture-incomplete",
        MalformedPacket => "malformed-packet",
        UnsupportedPacket => "unsupported-packet",
        MalformedShader => "malformed-shader",
        UnsupportedShaderOp => "unsupported-shader-op",
        MissingBacking => "missing-backing",
        AccessDenied => "access-denied",
        SkippedWork => "skipped-work",
        PublicationFailure => "publication-failure",
        OutputMismatch => "output-mismatch",
        InjectionUndetected => "injection-undetected",
    }
}

/// One failure, described only by a reason code and numbers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub reason: Reason,
    pub line: Option<usize>,
    pub submission: Option<usize>,
    pub command: Option<usize>,
    /// Guest address or opcode. Reports omit it unless the fixture is synthetic.
    pub value: Option<u64>,
}

impl Diagnostic {
    fn with_value(reason: Reason, value: u64) -> Self {
        Self {
            value: Some(value),
            ..reason.into()
        }
    }
}

impl From<Reason> for Diagnostic {
    fn from(reason: Reason) -> Self {
        Self {
            reason,
            line: None,
            submission: None,
            command: None,
            value: None,
        }
    }
}
