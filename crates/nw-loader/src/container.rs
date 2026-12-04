//! Non-executing module container inspection. See docs/MODULE_CONTAINERS.md.
//! Structural validity, plaintext provenance and executable ABI support are
//! separate gates. No authentication, decryption or execution is performed.
use super::{u16_at, u32_at, u64_at};
use std::{fmt, ops::Range};

pub mod attributes;
pub mod binding;
pub mod dynamic;
pub mod linkage;
pub mod parameters;
pub mod patches;
mod payload;
mod programs;
pub mod relocation;
pub mod sparse;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_fixtures;
pub use payload::Payloads;
pub use programs::{MAX_PROGRAM_FILE_BYTES, ProgramPayloads, ProgramRange};

pub const MAX_CONTAINER_BYTES: usize = 256 << 20;
pub const MAX_ENTRIES: usize = 512;
const HEADER_BYTES: usize = 32;
const ENTRY_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Family {
    Legacy,
    Newer,
}

/// Reason codes never contain paths, input bytes, names or guest addresses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Truncated,
    Overflow,
    Magic,
    Encoding,
    Header,
    Elf,
    PayloadBounds,
    PhysicalOverlap,
    Profile,
    Trailer,
    Encrypted,
    Compressed,
    EntryFlags,
    ProgramReference,
    DigestReference,
    Length,
    MissingOwner,
    LogicalOverlap,
    MissingSource,
    HeaderConflict,
    ProgramKind,
    Sections,
}
impl Error {
    /// True for an explicit unsupported boundary rather than a malformed map.
    pub fn unsupported(self) -> bool {
        matches!(
            self,
            Self::Limit
                | Self::Encoding
                | Self::Profile
                | Self::Trailer
                | Self::Encrypted
                | Self::Compressed
                | Self::EntryFlags
                | Self::ProgramKind
                | Self::Sections
        )
    }
    pub fn code(self) -> &'static str {
        match self {
            Self::Limit => "limit-exceeded",
            Self::Truncated => "truncated-container",
            Self::Overflow => "range-overflow",
            Self::Magic => "not-container",
            Self::Encoding => "unsupported-encoding",
            Self::Header => "invalid-container-header",
            Self::Elf => "invalid-embedded-elf",
            Self::PayloadBounds => "payload-out-of-bounds",
            Self::PhysicalOverlap => "overlapping-container-sources",
            Self::Profile => "unsupported-container-profile",
            Self::Trailer => "unsupported-trailer",
            Self::Encrypted => "encrypted-payload-unavailable",
            Self::Compressed => "compressed-payload-unsupported",
            Self::EntryFlags => "unsupported-entry-flags",
            Self::ProgramReference => "invalid-program-reference",
            Self::DigestReference => "invalid-digest-reference",
            Self::Length => "payload-length-mismatch",
            Self::MissingOwner => "missing-payload-owner",
            Self::LogicalOverlap => "overlapping-logical-sources",
            Self::MissingSource => "missing-file-source",
            Self::HeaderConflict => "conflicting-embedded-header",
            Self::ProgramKind => "unsupported-program-kind",
            Self::Sections => "unsupported-section-table",
        }
    }
}
impl From<super::Error> for Error {
    fn from(error: super::Error) -> Self {
        match error {
            super::Error::Truncated => Self::Truncated,
            super::Error::Overflow => Self::Overflow,
            _ => Self::Elf,
        }
    }
}

struct Entry {
    flags: u64,
    source: Range<usize>,
    decoded: u64,
}
struct Program {
    kind: u32,
    file: Range<u64>,
    flags: u32,
    address: u64,
    memory_bytes: u64,
    alignment: u64,
}

/// Validated outer structure borrowing immutable input. This is not a loaded
/// executable or a guarantee that its declared payloads are readable plaintext.
pub struct Container<'a> {
    bytes: &'a [u8],
    family: Family,
    entries: Vec<Entry>,
    programs: Vec<Program>,
    elf: usize,
    phoff: usize,
    phend: usize,
    declared: usize,
    prefix: usize,
    facts: HeaderFacts,
}
#[derive(Clone, Copy)]
struct HeaderFacts {
    osabi: u8,
    abi_version: u8,
    kind: u16,
    flags: u32,
    padding_zero: bool,
    entry: u64,
    phoff: u64,
    phbytes: u64,
}
impl fmt::Debug for Container<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Container")
            .field("family", &self.family)
            .field("entry_count", &self.entries.len())
            .field("program_count", &self.programs.len())
            .finish_non_exhaustive()
    }
}
impl<'a> Container<'a> {
    /// O(E + P) bounded structural inspection; no payload copies or reads
    /// through declared pointers. Input must remain immutable for this borrow.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_CONTAINER_BYTES {
            return Err(Error::Limit);
        }
        let h = bytes.get(..HEADER_BYTES).ok_or(Error::Truncated)?;
        let family = match &h[..4] {
            [0x4f, 0x15, 0x3d, 0x1d] => Family::Legacy,
            [0x54, 0x14, 0xf5, 0xee] => Family::Newer,
            _ => return Err(Error::Magic),
        };
        if h[6] != 1 {
            return Err(Error::Encoding);
        }
        let count = usize::from(u16_at(h, 24)?);
        if count > MAX_ENTRIES {
            return Err(Error::Limit);
        }
        if count == 0 {
            return Err(Error::Header);
        }
        let elf = HEADER_BYTES + count * ENTRY_BYTES;
        let header_end = usize::from(u16_at(h, 12)?);
        let prefix = header_end + usize::from(u16_at(h, 14)?);
        let declared = u64_at(h, 16)?;
        if declared > bytes.len() as u64 {
            return Err(Error::Truncated);
        }
        if declared < prefix as u64 || header_end < elf + 64 {
            return Err(Error::Header);
        }
        let eh = &bytes[elf..elf + 64];
        if &eh[..4] != b"\x7fELF" {
            return Err(Error::Elf);
        }
        if eh[4..6] != [2, 1] || u16_at(eh, 18)? != 62 {
            return Err(Error::Encoding);
        }
        if eh[6] != 1 || u32_at(eh, 20)? != 1 || u16_at(eh, 52)? != 64 || u16_at(eh, 54)? != 56 {
            return Err(Error::Elf);
        }
        let pcount = usize::from(u16_at(eh, 56)?);
        if pcount > super::MAX_PROGRAM_HEADERS {
            return Err(Error::Limit);
        }
        if pcount == 0 {
            return Err(Error::Elf);
        }
        let phoff = u64_at(eh, 32)?;
        let phend = phoff
            .checked_add((pcount * 56) as u64)
            .ok_or(Error::Overflow)?;
        if phoff < 64 || phend > (header_end - elf) as u64 {
            return Err(Error::Elf);
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let at = HEADER_BYTES + i * ENTRY_BYTES;
            let offset = u64_at(bytes, at + 8)?;
            let size = u64_at(bytes, at + 16)?;
            let end = offset.checked_add(size).ok_or(Error::Overflow)?;
            if offset < prefix as u64 || end > declared {
                return Err(Error::PayloadBounds);
            }
            entries.push(Entry {
                flags: u64_at(bytes, at)?,
                source: offset as usize..end as usize,
                decoded: u64_at(bytes, at + 24)?,
            });
        }
        let mut programs = Vec::with_capacity(pcount);
        for i in 0..pcount {
            let at = elf + phoff as usize + i * 56;
            let kind = u32_at(bytes, at)?;
            // PT_NULL's remaining fields have no defined meaning.
            programs.push(if kind == 0 {
                Program {
                    kind,
                    file: 0..0,
                    flags: 0,
                    address: 0,
                    memory_bytes: 0,
                    alignment: 0,
                }
            } else {
                let start = u64_at(bytes, at + 8)?;
                let size = u64_at(bytes, at + 32)?;
                Program {
                    kind,
                    file: start..start.checked_add(size).ok_or(Error::Overflow)?,
                    flags: u32_at(bytes, at + 4)?,
                    address: u64_at(bytes, at + 16)?,
                    memory_bytes: u64_at(bytes, at + 40)?,
                    alignment: u64_at(bytes, at + 48)?,
                }
            });
        }
        Ok(Self {
            bytes,
            family,
            entries,
            programs,
            elf,
            phoff: phoff as usize,
            phend: phend as usize,
            declared: declared as usize,
            prefix,
            facts: HeaderFacts {
                osabi: eh[7],
                abi_version: eh[8],
                kind: u16_at(eh, 16)?,
                flags: u32_at(eh, 48)?,
                padding_zero: eh[9..16].iter().all(|&b| b == 0),
                entry: u64_at(eh, 24)?,
                phoff,
                phbytes: phend - phoff,
            },
        })
    }
    pub fn family(&self) -> Family {
        self.family
    }
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
    pub fn program_count(&self) -> usize {
        self.programs.len()
    }
    /// Prove source coverage for the supported plain legacy profile. Unknown
    /// profiles and transformed payloads are errors, never guessed plaintext.
    pub fn payloads(&self) -> Result<Payloads<'a>, Error> {
        self.program_payloads()?.into_payloads()
    }
    /// Validate initialized program sources without reconstructing a complete ELF.
    ///
    /// # Errors
    /// Rejects unsupported profiles, nonzero section counts, transformed bytes,
    /// invalid ownership/references, overlaps, conflicts and inspection limits.
    /// Known non-owning ranges without sources remain explicitly unavailable.
    pub fn program_payloads(&self) -> Result<ProgramPayloads<'a>, Error> {
        payload::map(self)
    }
}
