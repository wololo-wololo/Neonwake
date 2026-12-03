//! Raw, pre-relocation process/module parameter envelopes. Inspection does not
//! validate a startup ABI, resolve pointers or discharge program semantics.
//! See docs/STARTUP_ABI_RESEARCH.md. No proprietary fixtures or implementation.
use super::{ProgramPayloads, dynamic};
use dynamic::{
    InspectionLimits,
    budget::{Budget, Bytes, Reservation},
    read::Reader,
};
use std::{fmt, ops::Range};

pub const PREFIX_BYTES: usize = 24;
pub const MAX_PARAMETER_BYTES: usize = 64 << 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Process,
    Module,
}
impl Kind {
    fn from_program(kind: u32) -> Option<Self> {
        match kind {
            0x6100_0001 => Some(Self::Process),
            0x6100_0002 => Some(Self::Module),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Source(dynamic::Error),
    Duplicate,
    Extent,
    Limit,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Source(e) => e.code(),
            Self::Duplicate => "duplicate-parameter-kind",
            Self::Extent => "invalid-parameter-extent",
            Self::Limit => "parameter-limit-exceeded",
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for Error {}
impl From<dynamic::Error> for Error {
    fn from(value: dynamic::Error) -> Self {
        Self::Source(value)
    }
}

/// A checked byte envelope, not validated parameter semantics. Every field and
/// byte is raw before relocation, including zeros at relocation destinations.
pub struct Parameter {
    kind: Kind,
    program: usize,
    address: u64,
    file: Range<u64>,
    extra: u64,
    bytes: Bytes,
}
impl Parameter {
    pub fn kind(&self) -> Kind {
        self.kind
    }
    pub fn program_index(&self) -> usize {
        self.program
    }
    /// Declared guest VA, before any load bias or relocation.
    pub fn address(&self) -> u64 {
        self.address
    }
    /// Exact logical-file extent of the envelope, excluding extra descriptor bytes.
    pub fn file_range(&self) -> Range<u64> {
        self.file.clone()
    }
    /// Initialized descriptor bytes beyond the envelope. Their contents and
    /// source coverage are not inspected or implied by this result.
    pub fn extra_descriptor_bytes(&self) -> u64 {
        self.extra
    }
    pub fn raw_magic(&self) -> u32 {
        dynamic::u32_at(&self.bytes, 8)
    }
    pub fn raw_revision(&self) -> u32 {
        dynamic::u32_at(&self.bytes, 12)
    }
    /// The entire raw 64-bit SDK/version word; no compatibility is inferred.
    pub fn raw_sdk_version(&self) -> u64 {
        dynamic::u64_at(&self.bytes, 16)
    }
    /// Complete declared envelope. Unknown prefixes/tails remain opaque. This
    /// explicit accessor may expose private input; Debug never prints it.
    pub fn raw_bytes(&self) -> &[u8] {
        &self.bytes
    }
}
impl fmt::Debug for Parameter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parameter").finish_non_exhaustive()
    }
}

pub struct Parameters {
    records: Vec<Parameter>,
    _reservations: Vec<Reservation>,
    read_bytes: usize,
}
impl Parameters {
    /// Program-header order, with at most one descriptor of each kind. Both
    /// kinds can be reported; this does not select or admit an executable role.
    pub fn records(&self) -> &[Parameter] {
        &self.records
    }
    /// Proven source bytes copied, including each initial eight-byte size read.
    pub fn read_bytes(&self) -> usize {
        self.read_bytes
    }
}
impl fmt::Debug for Parameters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parameters")
            .field("record_count", &self.records.len())
            .finish_non_exhaustive()
    }
}

impl ProgramPayloads<'_> {
    /// Inspects bounded, raw startup parameter envelopes without executing or
    /// following nested pointers. Unknown magic/revisions are retained, not
    /// accepted as an ABI. Existing dynamic unresolved-program counts remain.
    ///
    /// O(P log P + B) for P programs and B declared bytes, plus indexed payload
    /// reads; O(P+B) temporary and O(B) retained storage. B <= 2 * 64 KiB.
    pub fn inspect_parameters(&self) -> Result<Parameters, Error> {
        let mut seen = [false; 2];
        for p in self.programs() {
            if let Some(kind) = Kind::from_program(p.kind) {
                let i = usize::from(kind == Kind::Module);
                if std::mem::replace(&mut seen[i], true) {
                    return Err(Error::Duplicate);
                }
            }
        }
        let mut budget = Budget::new(InspectionLimits {
            reads: 2 * (MAX_PARAMETER_BYTES + 8),
            workspace: 1 << 20,
            ..InspectionLimits::default()
        });
        let mut r = Reader::new(self, &mut budget)?;
        let mut records = r.output(2)?;
        for (program, p) in self.programs().iter().enumerate() {
            let Some(kind) = Kind::from_program(p.kind) else {
                continue;
            };
            let available = p.file.end - p.file.start;
            if available < PREFIX_BYTES as u64 || p.memory_bytes < PREFIX_BYTES as u64 {
                return Err(Error::Extent);
            }
            if r.file_address(p.address, 8)? != p.file.start {
                return Err(Error::Extent);
            }
            let size = dynamic::u64_at(&r.va(p.address, 8)?, 0);
            if size > MAX_PARAMETER_BYTES as u64 {
                return Err(Error::Limit);
            }
            if size < PREFIX_BYTES as u64 || size > available || size > p.memory_bytes {
                return Err(Error::Extent);
            }
            // Validate the entire declared extent against initialized LOAD bytes,
            // not merely against p_memsz or a covered prefix of the descriptor.
            if r.file_address(p.address, size)? != p.file.start {
                return Err(Error::Extent);
            }
            let bytes = r.va(p.address, size)?;
            records.push(Parameter {
                kind,
                program,
                address: p.address,
                file: p.file.start..p.file.start.checked_add(size).ok_or(Error::Extent)?,
                extra: available - size,
                bytes,
            });
        }
        Ok(Parameters {
            records,
            _reservations: r.retained,
            read_bytes: r.bytes,
        })
    }
}

#[cfg(test)]
mod tests;
