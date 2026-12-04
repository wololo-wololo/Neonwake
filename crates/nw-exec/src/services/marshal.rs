//! Argument and result marshalling over checked service access (#67).
//!
//! Every result is `Result<Result<T, Fault>, Error>`: the inner `Fault` is a
//! guest-visible argument failure for which the provider chooses a guest
//! error code, and the outer `Error` is a host failure the driver answers
//! with `Coordinator::abort`. A host failure is never turned into a guest
//! code. Cost per call: O(A + B) for A <= MAX_ARGS arguments and B <=
//! MAX_COPY bytes staged, plus O(log M + k) per range check over M mappings
//! with k mappings crossed. Unstaged buffers are checked, not copied.
use super::signature::{
    Arg, ArgError, Len, MAX_ARGS, MAX_BUFFER, MAX_COPY, MAX_UNSTAGED, Ret, Signature, Value,
};
use crate::Error;
use crate::coordinator::{MemoryPort, Reply, Request, ServiceAccess};
use nw_memory::{Error as MemoryError, GuestVa};

/// Integer argument registers before the stack slots.
const REGISTERS: usize = 6;
/// The first string chunk. Chunks double, so a string of L bytes copies at
/// most 2L + 64 bytes whatever its declared maximum.
const STRING_CHUNK: usize = 64;

/// A guest-visible failure of one argument (its index in the signature).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub arg: usize,
    pub error: ArgError,
}
/// A host result around a guest result.
pub type Marshalled<T> = Result<Result<T, Fault>, Error>;

#[derive(Clone, Copy, Debug)]
enum Data {
    None,
    /// Staged input or string bytes (without the NUL), as a range of `bytes`.
    Input(usize, usize),
    /// Declared output length; 0 for a null output.
    Output(usize),
    /// Declared unstaged buffer length; 0 for a null buffer.
    Buffer {
        len: usize,
        write: bool,
    },
}

/// One call's decoded arguments and its staged input bytes.
#[derive(Debug)]
pub struct Args {
    signature: Signature,
    values: [Value; MAX_ARGS],
    data: [Data; MAX_ARGS],
    bytes: Vec<u8>,
}

/// A failed range check is a guest fault only when the range itself is
/// unmapped, not permitted or wraps; anything else is a host failure.
pub(super) fn checked(result: Result<(), Error>) -> Result<Result<(), ArgError>, Error> {
    match result {
        Ok(()) => Ok(Ok(())),
        Err(Error::Memory(
            MemoryError::OutOfBounds | MemoryError::Permission | MemoryError::Overflow,
        )) => Ok(Err(ArgError::Fault)),
        Err(error) => Err(error),
    }
}

/// Decodes the arguments of `request` for `signature`, in three passes, each
/// in argument order: raw values and nulls, then lengths against the caps
/// (before any guest memory is touched), then memory: inputs and strings are
/// copied, outputs and unstaged buffers are checked (for write permission
/// where written) without copying. The first failure wins.
///
/// Stack slots (arguments 7 and up, at `[rsp + 8 + 8k]`) are read with one
/// checked copy. An unreadable stack slot is a broken caller ABI, which a
/// native callee would fault on: it is the host failure [`Error::Stack`].
/// An invalid signature is [`Error::Host`]: registries only hold valid ones.
pub fn decode<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    signature: &Signature,
    request: &Request,
) -> Marshalled<Args> {
    if !signature.valid() {
        return Err(Error::Host);
    }
    let args = signature.args;
    let count = args.len();
    let mut raw = [0; MAX_ARGS];
    let registers = count.min(REGISTERS);
    raw[..registers].copy_from_slice(&request.args[..registers]);
    if count > REGISTERS {
        let mut stack = [0; 8 * (MAX_ARGS - REGISTERS)];
        let stack = &mut stack[..8 * (count - REGISTERS)];
        let at = request.rsp.0.checked_add(8).ok_or(Error::Stack)?;
        if checked(access.check(GuestVa(at), stack.len(), false))?.is_err() {
            return Err(Error::Stack);
        }
        access.read(GuestVa(at), stack)?;
        for (slot, word) in raw[REGISTERS..].iter_mut().zip(stack.as_chunks::<8>().0) {
            *slot = u64::from_le_bytes(*word);
        }
    }
    let fault = |arg, error| Ok(Err(Fault { arg, error }));

    let mut values = [Value::Unsigned(0); MAX_ARGS];
    for (i, arg) in args.iter().enumerate() {
        match arg.decode(raw[i]) {
            Ok(value) => values[i] = value,
            Err(error) => return fault(i, error),
        }
    }

    let mut data = [Data::None; MAX_ARGS];
    let mut lens = [0; MAX_ARGS];
    let (mut total, mut unstaged, mut staged) = (0, 0, 0);
    // A declared length, or `None` when a length argument exceeds `cap`.
    let size = |len, cap: u32| match len {
        Len::Fixed(n) => Ok(Some(n as usize)),
        Len::Arg(j) => match values[usize::from(j)] {
            Value::Unsigned(n) if n > u64::from(cap) => Ok(None),
            Value::Unsigned(n) => Ok(Some(n as usize)),
            _ => Err(Error::Host),
        },
    };
    for (i, arg) in args.iter().enumerate() {
        let present = values[i] != Value::Pointer(None);
        let len = match *arg {
            Arg::In { len, .. } | Arg::Out { len, .. } if present => size(len, MAX_BUFFER)?,
            Arg::Buffer { len, .. } if present => size(len, MAX_UNSTAGED)?,
            Arg::Str { max, .. } if present => Some(max as usize),
            _ => Some(0),
        };
        let Some(len) = len else {
            return fault(i, ArgError::TooLarge);
        };
        lens[i] = len;
        match *arg {
            Arg::Buffer { write, .. } => {
                unstaged += len;
                data[i] = Data::Buffer { len, write };
            }
            Arg::Out { .. } => {
                total += len;
                data[i] = Data::Output(len);
            }
            Arg::In { .. } | Arg::Str { .. } => {
                total += len;
                staged += len;
            }
            Arg::Int { .. } => {}
        }
        if total > MAX_COPY as usize || unstaged > MAX_UNSTAGED as usize {
            return fault(i, ArgError::TooLarge);
        }
    }

    let mut bytes = Vec::new();
    bytes.try_reserve_exact(staged).map_err(|_| Error::Limit)?;
    for (i, arg) in args.iter().enumerate() {
        let (Value::Pointer(Some(address)), len) = (values[i], lens[i]) else {
            continue;
        };
        match arg {
            Arg::In { .. } => {
                let start = bytes.len();
                if len > 0 {
                    if let Err(error) = checked(access.check(address, len, false))? {
                        return fault(i, error);
                    }
                    bytes.resize(start + len, 0);
                    access.read(address, &mut bytes[start..])?;
                }
                data[i] = Data::Input(start, start + len);
            }
            Arg::Out { .. } if len > 0 => {
                if let Err(error) = checked(access.check(address, len, true))? {
                    return fault(i, error);
                }
            }
            Arg::Buffer { write, .. } if len > 0 => {
                if let Err(error) = checked(access.check(address, len, *write))? {
                    return fault(i, error);
                }
            }
            Arg::Str { .. } => match string(access, address, len, &mut bytes)? {
                Ok(range) => data[i] = Data::Input(range.0, range.1),
                Err(error) => return fault(i, error),
            },
            _ => {}
        }
    }
    Ok(Ok(Args {
        signature: *signature,
        values,
        data,
        bytes,
    }))
}

/// Copies a NUL-terminated string of at most `max` bytes (terminator
/// included) into `bytes` and returns its range without the NUL. Chunks
/// start at STRING_CHUNK bytes and double. A chunk that reaches unmapped or
/// unreadable memory is halved until it is readable, so a string that ends
/// just before a hole succeeds at any mapping granularity, and one that runs
/// into it faults. The next chunk is twice the last one read, so a string of
/// L bytes costs O(L) bytes copied and O(log max) checks, a hole included.
pub(super) fn string<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    address: GuestVa,
    max: usize,
    bytes: &mut Vec<u8>,
) -> Result<Result<(usize, usize), ArgError>, Error> {
    let start = bytes.len();
    let mut chunk = STRING_CHUNK;
    let fail = |bytes: &mut Vec<u8>, error| {
        bytes.truncate(start);
        Ok(Err(error))
    };
    loop {
        let done = bytes.len() - start;
        if done == max {
            return fail(bytes, ArgError::Unterminated);
        }
        let Some(at) = address.0.checked_add(done as u64) else {
            return fail(bytes, ArgError::Fault);
        };
        let mut n = chunk.min(max - done);
        loop {
            match checked(access.check(GuestVa(at), n, false))? {
                Ok(()) => break,
                Err(error) if n == 1 => return fail(bytes, error),
                Err(_) => n /= 2,
            }
        }
        let from = bytes.len();
        bytes.resize(from + n, 0);
        access.read(GuestVa(at), &mut bytes[from..])?;
        if let Some(nul) = bytes[from..].iter().position(|&b| b == 0) {
            bytes.truncate(from + nul);
            return Ok(Ok((start, from + nul)));
        }
        chunk = n.saturating_mul(2);
    }
}

impl Args {
    /// The decoded value of argument `i`.
    pub fn value(&self, i: usize) -> Option<Value> {
        self.values[..self.signature.args.len()].get(i).copied()
    }
    /// The staged bytes of an input, or a string without its NUL. `None` for
    /// a null pointer or a non-input argument.
    pub fn input(&self, i: usize) -> Option<&[u8]> {
        match self.data.get(i)? {
            Data::Input(start, end) => Some(&self.bytes[*start..*end]),
            _ => None,
        }
    }
    /// The declared length of output `i`, the most `write` accepts for it.
    /// `None` for a null output or a non-output argument.
    pub fn output_len(&self, i: usize) -> Option<usize> {
        match (self.data.get(i)?, self.values[i]) {
            (Data::Output(len), Value::Pointer(Some(_))) => Some(*len),
            _ => None,
        }
    }
    /// The checked range of unstaged buffer `i`, which the provider copies
    /// through service access in bounded chunks. `None` for a null buffer or
    /// another argument. Write it only after [`Args::write`] succeeded.
    pub fn buffer(&self, i: usize) -> Option<(GuestVa, usize)> {
        match (self.data.get(i)?, self.values[i]) {
            (Data::Buffer { len, .. }, Value::Pointer(Some(address))) => Some((address, *len)),
            _ => None,
        }
    }

    /// Writes every staged output, all or nothing: one slice per output
    /// argument, in argument order, at most its declared length (empty for a
    /// null output). Only that prefix is written; later bytes stay
    /// unchanged. Every destination prefix, and every writable unstaged
    /// buffer, is rechecked for write permission before the first write, so
    /// a guest fault leaves guest memory unchanged. A wrong slot count or an
    /// overlong slice is a provider bug ([`Error::Host`]) found before any
    /// write. A copy failure after the checks is a host failure; once a
    /// write has landed it also ends the session. Overlapping outputs are
    /// written in argument order. O(A + B), plus O(log M + k) per check.
    pub fn write<P: MemoryPort>(
        &self,
        access: &mut ServiceAccess<'_, P>,
        outputs: &[&[u8]],
    ) -> Marshalled<()> {
        let mut writes = [(GuestVa(0), &[][..]); MAX_ARGS];
        let mut count = 0;
        let mut given = outputs.iter();
        for (i, data) in self.data[..self.signature.args.len()].iter().enumerate() {
            let (len, bytes) = match *data {
                Data::Output(len) => {
                    let bytes = given.next().ok_or(Error::Host)?;
                    if bytes.len() > len {
                        return Err(Error::Host);
                    }
                    (bytes.len(), Some(*bytes))
                }
                Data::Buffer { len, write: true } => (len, None),
                _ => continue,
            };
            let Value::Pointer(Some(address)) = self.values[i] else {
                continue;
            };
            if len == 0 {
                continue;
            }
            if let Err(error) = checked(access.check(address, len, true))? {
                return Ok(Err(Fault { arg: i, error }));
            }
            if let Some(bytes) = bytes {
                writes[count] = (address, bytes);
                count += 1;
            }
        }
        if given.next().is_some() {
            return Err(Error::Host);
        }
        for (address, bytes) in &writes[..count] {
            access.write(*address, bytes)?;
        }
        Ok(Ok(()))
    }
}

impl Ret {
    /// The guest-visible reply for a return value or a guest error code:
    /// narrow values are zero- or sign-extended to 64 bits, RDX is zero, and
    /// `Void` returns zero.
    pub fn reply(self, value: u64) -> Reply {
        let rax = match self {
            Self::Void => 0,
            Self::Int {
                width,
                signed: true,
            } => width.sign_extend(value) as u64,
            Self::Int { width, .. } => width.truncate(value),
        };
        Reply::Return { rax, rdx: 0 }
    }
}
