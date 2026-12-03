//! Declared System V integer-class signatures and the decoding of one raw
//! argument slot. Marshalling over guest memory is in `marshal`.
use nw_memory::GuestVa;

/// Arguments beyond six are stack slots; declaring them does not execute them.
pub const MAX_ARGS: usize = 16;
/// Largest fixed or argument-sized buffer a provider may declare, in bytes.
pub const MAX_BUFFER: u32 = 64 << 10;
/// Largest string a provider may declare, terminator included, in bytes.
pub const MAX_STRING: u32 = 4 << 10;
/// Most guest bytes one call may stage: inputs, outputs and string maxima.
pub const MAX_COPY: u32 = 64 << 10;
/// Most guest bytes one call may declare in unstaged buffers, together.
pub const MAX_UNSTAGED: u32 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    W8,
    W16,
    W32,
    W64,
}
impl Width {
    pub fn bits(self) -> u32 {
        match self {
            Self::W8 => 8,
            Self::W16 => 16,
            Self::W32 => 32,
            Self::W64 => 64,
        }
    }
    /// System V leaves register bits above a narrow argument undefined, so they
    /// are discarded, never validated or rejected.
    pub fn truncate(self, raw: u64) -> u64 {
        raw & (u64::MAX >> (64 - self.bits()))
    }
    pub fn sign_extend(self, raw: u64) -> i64 {
        let shift = 64 - self.bits();
        ((raw << shift) as i64) >> shift
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Null {
    Rejected,
    Allowed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Len {
    Fixed(u32),
    /// Byte length taken from this unsigned integer argument. The call-time
    /// value is checked against MAX_BUFFER by the marshalling layer.
    Arg(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    Int {
        width: Width,
        signed: bool,
    },
    /// Guest bytes the provider reads.
    In {
        len: Len,
        null: Null,
    },
    /// Guest bytes the provider writes, all or nothing.
    Out {
        len: Len,
        null: Null,
    },
    /// NUL-terminated; at most `max` bytes including the terminator.
    Str {
        max: u32,
        null: Null,
    },
    /// Guest bytes the provider copies itself through service access, in
    /// bounded chunks. The whole range is checked (for write permission if
    /// `write`) but never staged, so it is capped by MAX_UNSTAGED, not
    /// MAX_COPY.
    Buffer {
        len: Len,
        null: Null,
        write: bool,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    Void,
    Int { width: Width, signed: bool },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signature {
    pub args: &'static [Arg],
    pub ret: Ret,
}
/// One decoded argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Unsigned(u64),
    Signed(i64),
    /// A guest address, never a host pointer. `None` only where null is allowed.
    Pointer(Option<GuestVa>),
}
/// A guest-visible argument failure. The provider chooses the guest error
/// code; it is never a host error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgError {
    /// Null for an argument that rejects it, never an empty success.
    Null,
    /// Unmapped, not permitted, or the range wraps the address space.
    Fault,
    /// A length above MAX_BUFFER (MAX_UNSTAGED for a buffer), or the call
    /// above MAX_COPY staged or MAX_UNSTAGED unstaged bytes.
    TooLarge,
    /// No NUL within the declared maximum, never a truncated prefix.
    Unterminated,
}
impl Arg {
    /// Decodes one raw 64-bit register or stack slot. Integers are truncated
    /// or sign-extended to their width; pointers are never truncated.
    pub(super) fn decode(self, raw: u64) -> Result<Value, ArgError> {
        let null = match self {
            Self::Int { width, signed } => {
                return Ok(if signed {
                    Value::Signed(width.sign_extend(raw))
                } else {
                    Value::Unsigned(width.truncate(raw))
                });
            }
            Self::In { null, .. }
            | Self::Out { null, .. }
            | Self::Str { null, .. }
            | Self::Buffer { null, .. } => null,
        };
        match (raw, null) {
            (0, Null::Rejected) => Err(ArgError::Null),
            (0, Null::Allowed) => Ok(Value::Pointer(None)),
            _ => Ok(Value::Pointer(Some(GuestVa(raw)))),
        }
    }
}
impl Signature {
    /// O(A) for A <= MAX_ARGS. Rejects every declaration a later adapter could
    /// not honour within the caps, including fixed staged lengths and string
    /// maxima above MAX_COPY together, or fixed buffers above MAX_UNSTAGED
    /// together (argument-sized lengths count at call time).
    pub(super) fn valid(&self) -> bool {
        let staged = |arg: &Arg| match *arg {
            Arg::In {
                len: Len::Fixed(n), ..
            }
            | Arg::Out {
                len: Len::Fixed(n), ..
            }
            | Arg::Str { max: n, .. } => u64::from(n),
            _ => 0,
        };
        let unstaged = |arg: &Arg| match *arg {
            Arg::Buffer {
                len: Len::Fixed(n), ..
            } => u64::from(n),
            _ => 0,
        };
        // Only pointers reach `Len::Arg`, so `i` never names that argument.
        let length = |len, cap| match len {
            Len::Fixed(n) => (1..=cap).contains(&n),
            Len::Arg(i) => matches!(
                self.args.get(usize::from(i)),
                Some(Arg::Int { signed: false, .. })
            ),
        };
        self.args.len() <= MAX_ARGS
            && self.args.iter().map(staged).sum::<u64>() <= u64::from(MAX_COPY)
            && self.args.iter().map(unstaged).sum::<u64>() <= u64::from(MAX_UNSTAGED)
            && self.args.iter().all(|arg| match *arg {
                Arg::Int { .. } => true,
                Arg::In { len, .. } | Arg::Out { len, .. } => length(len, MAX_BUFFER),
                Arg::Buffer { len, .. } => length(len, MAX_UNSTAGED),
                Arg::Str { max, .. } => (1..=MAX_STRING).contains(&max),
            })
    }
}
