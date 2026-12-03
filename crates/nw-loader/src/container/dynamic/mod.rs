//! Non-executing dynamic metadata inspection over proven program sources.
//!
//! Ordinary dynamic pointers are guest VAs translated through initialized LOADs.
//! OS dynamic-data-relative pointers and unknown tags reject. Successful inspection
//! proves this documented metadata profile only: it does not resolve symbols,
//! authenticate bytes, interpret all program metadata, or authorize execution.
//! Names/addresses are available to explicit callers, never through Debug or CLI.
use super::{ProgramPayloads, ProgramRange};
use std::{fmt, ops::Range};

pub(in crate::container) mod budget;
mod inspect;
pub use budget::{InspectionLimits, InspectionUsage};
pub(in crate::container) mod read;
mod tables;
pub(super) use inspect::inspect;
pub(in crate::container) use inspect::inspect_budgeted;

pub const MAX_DYNAMIC_RECORDS: usize = 4096;
pub const MAX_SYMBOLS: usize = 65_536;
pub const MAX_RELOCATIONS: usize = 1_000_000;
/// Entries per initialization/finalization array.
pub const MAX_ARRAY_ENTRIES: usize = 65_536;
/// Default and maximum array entries across a process (`InspectionLimits::arrays`).
pub const MAX_PROCESS_ARRAY_ENTRIES: usize = 262_144;
pub const MAX_STRING_BYTES: usize = 4 << 20;
pub const MAX_NAME_BYTES: usize = 4096;
/// Cumulative copied metadata bytes, charged before allocation/read.
pub const MAX_READ_BYTES: usize = 64 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Source(super::Error),
    Absent,
    Limit,
    Overflow,
    Program,
    Address,
    Dynamic,
    UnsupportedTag,
    Strings,
    Symbols,
    UnsupportedSymbol,
    Relocations,
    UnsupportedRelocation,
    Tls,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Source(e) => e.code(),
            Self::Absent => "dynamic-not-present",
            Self::Limit => "dynamic-limit-exceeded",
            Self::Overflow => "dynamic-range-overflow",
            Self::Program => "invalid-dynamic-programs",
            Self::Address => "unavailable-dynamic-address",
            Self::Dynamic => "invalid-dynamic-records",
            Self::UnsupportedTag => "unsupported-dynamic-tag",
            Self::Strings => "invalid-dynamic-strings",
            Self::Symbols => "invalid-dynamic-symbols",
            Self::UnsupportedSymbol => "unsupported-dynamic-symbol",
            Self::Relocations => "invalid-dynamic-relocations",
            Self::UnsupportedRelocation => "unsupported-dynamic-relocation",
            Self::Tls => "invalid-dynamic-tls",
        }
    }
    pub fn unsupported(self) -> bool {
        match self {
            Self::Source(e) => e.unsupported(),
            Self::Absent
            | Self::Limit
            | Self::UnsupportedTag
            | Self::UnsupportedSymbol
            | Self::UnsupportedRelocation => true,
            _ => false,
        }
    }
}
impl From<super::Error> for Error {
    fn from(value: super::Error) -> Self {
        Self::Source(value)
    }
}

/// Names index the metadata's owned, checked string table.
pub struct Symbol {
    name: Range<usize>,
    pub binding: u8,
    pub kind: u8,
    pub visibility: u8,
    pub section: u16,
    pub value: u64,
    pub size: u64,
}
/// Declared name or namespace record; versions are raw bits, not ABI acceptance.
pub struct NamedRecord {
    name: Range<usize>,
    pub tag: u64,
    pub raw: u64,
}
/// Preserved recognized non-pointer metadata. Its presence does not prove semantics.
pub struct Attribute {
    pub tag: u64,
    pub value: u64,
}
pub struct Relocation {
    pub target: u64,
    pub kind: u32,
    pub symbol: u32,
    pub addend: i64,
    pub plt: bool,
}
pub struct Tls {
    pub address: u64,
    pub initialized_bytes: u64,
    pub memory_bytes: u64,
    pub alignment: u64,
}
/// Array values are recorded before relocation and are deliberately not followed.
pub struct Initialization {
    pub tag: u64,
    pub address: u64,
    pub values: Vec<u64>,
}
macro_rules! redacted_debug {
    ($($t:ty),*) => { $(impl fmt::Debug for $t {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct(stringify!($t)).finish_non_exhaustive()
        }
    })* };
}
redacted_debug!(
    Symbol,
    NamedRecord,
    Attribute,
    Relocation,
    Tls,
    Initialization
);

/// Immutable result. Only selected metadata is checked; see the scope counters.
pub struct Metadata {
    _reservations: Vec<budget::Reservation>,
    strings: Vec<u8>,
    symbols: Vec<Symbol>,
    names: Vec<NamedRecord>,
    attributes: Vec<Attribute>,
    relocations: Vec<Relocation>,
    tls: Vec<Tls>,
    initialization: Vec<Initialization>,
    dynamic_records: usize,
    read_bytes: usize,
    unresolved_programs: usize,
    got: Option<u64>,
    entry: Option<u64>,
}
impl Metadata {
    pub fn symbols(&self) -> &[Symbol] {
        &self.symbols
    }
    pub fn names(&self) -> &[NamedRecord] {
        &self.names
    }
    pub fn attributes(&self) -> &[Attribute] {
        &self.attributes
    }
    pub fn relocations(&self) -> &[Relocation] {
        &self.relocations
    }
    pub fn tls(&self) -> &[Tls] {
        &self.tls
    }
    pub fn initialization(&self) -> &[Initialization] {
        &self.initialization
    }
    pub fn dynamic_records(&self) -> usize {
        self.dynamic_records
    }
    pub fn read_bytes(&self) -> usize {
        self.read_bytes
    }
    /// Program descriptors whose contents/semantics this inspector does not parse.
    pub fn unresolved_programs(&self) -> usize {
        self.unresolved_programs
    }
    /// Only the first pointer-sized word is source-checked; GOT extent/layout unknown.
    pub fn got_address(&self) -> Option<u64> {
        self.got
    }
    /// Nonzero declared entry with one proven initialized executable byte.
    pub fn entry_address(&self) -> Option<u64> {
        self.entry
    }
    pub fn symbol_name(&self, index: usize) -> Option<&[u8]> {
        self.symbols
            .get(index)
            .map(|s| &self.strings[s.name.clone()])
    }
    pub fn record_name(&self, index: usize) -> Option<&[u8]> {
        self.names.get(index).map(|s| &self.strings[s.name.clone()])
    }
}
impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metadata")
            .field("symbols", &self.symbols.len())
            .field("relocations", &self.relocations.len())
            .finish_non_exhaustive()
    }
}

pub(in crate::container) fn u64_at(bytes: &[u8], at: usize) -> u64 {
    // Callers supply fixed-size checked records, never arbitrary offsets.
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("fixed record"))
}
pub(in crate::container) fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("fixed record"))
}
