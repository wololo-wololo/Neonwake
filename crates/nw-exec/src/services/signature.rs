//! Declared System V integer-class signatures. Declarations only: marshalling
//! over guest memory is a later slice and must honour these rules.
use nw_memory::GuestVa;

/// Arguments beyond six are stack slots; declaring them does not execute them.
pub const MAX_ARGS: usize = 16;
/// Largest fixed or argument-sized buffer a provider may declare, in bytes.
pub const MAX_BUFFER: u32 = 64 << 10;
/// Largest string a provider may declare, terminator included, in bytes.
pub const MAX_STRING: u32 = 4 << 10;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Unsigned(u64),
    Signed(i64),
    /// A guest address, never a host pointer. None only where null is allowed.
    Pointer(Option<GuestVa>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgError {
    /// Null for an argument that rejects it: a guest error, never empty success.
    Null,
}
impl Arg {
    /// Decodes one raw 64-bit register or stack slot. Pointers are not truncated.
    pub fn decode(self, raw: u64) -> Result<Value, ArgError> {
        let null = match self {
            Self::Int { width, signed } => {
                return Ok(if signed {
                    Value::Signed(width.sign_extend(raw))
                } else {
                    Value::Unsigned(width.truncate(raw))
                });
            }
            Self::In { null, .. } | Self::Out { null, .. } | Self::Str { null, .. } => null,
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
    /// not honour within the caps.
    pub(super) fn valid(&self) -> bool {
        self.args.len() <= MAX_ARGS
            && self.args.iter().all(|arg| match *arg {
                Arg::Int { .. } => true,
                Arg::In { len, .. } | Arg::Out { len, .. } => match len {
                    Len::Fixed(n) => (1..=MAX_BUFFER).contains(&n),
                    // An integer argument cannot be its own length.
                    Len::Arg(i) => matches!(
                        self.args.get(usize::from(i)),
                        Some(Arg::Int { signed: false, .. })
                    ),
                },
                Arg::Str { max, .. } => (1..=MAX_STRING).contains(&max),
            })
    }
}
