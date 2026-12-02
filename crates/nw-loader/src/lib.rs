//! Checked, non-executing ELF64 fixture loader. See docs/GUEST_LOADING.md.
//! Parsed images are plans, not permission to execute guest instructions.
#![forbid(unsafe_code)]

pub mod container;
mod dynamic_checks;

use std::{fmt, ops::Range};

use nw_memory::{Backend, BackingId, ByteRange, GuestVa, Mapping, Memory, Protection};

mod link;
pub use link::{
    Import, LoadedModule, LoadedProgram, MAX_MODULES, load_program, load_program_with_imports,
};

/// Synthetic-profile limits; these are not proposed target-title limits.
pub const MAX_FILE_BYTES: usize = 64 << 20;
pub const MAX_MEMORY_BYTES: usize = 64 << 20;
pub const MAX_PROGRAM_HEADERS: usize = 128;
const HEADER_BYTES: usize = 64;
const PROGRAM_BYTES: usize = 56;
const PAGE_BYTES: u64 = 4096;
const USER_END: u64 = 1 << 47;

/// Stable errors contain no input bytes, private paths or symbol names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    LimitExceeded,
    Truncated,
    Overflow,
    NotElf,
    UnsupportedEncoding,
    UnsupportedAbi,
    UnsupportedType,
    UnsupportedMachine,
    UnsupportedSections,
    UnsupportedProgram,
    InvalidHeader,
    InvalidSegment,
    InvalidAlignment,
    UnsupportedPermissions,
    OverlappingOrUnorderedLoads,
    InvalidEntry,
    InvalidDynamic,
    UnsupportedDynamic,
    InvalidSymbol,
    MissingSymbol,
    AmbiguousSymbol,
    SymbolTypeMismatch,
    InvalidRelocation,
    UnsupportedRelocation,
    OverlappingModules,
    Memory(nw_memory::Error),
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::LimitExceeded => "limit-exceeded",
            Self::Truncated => "truncated-image",
            Self::Overflow => "range-overflow",
            Self::NotElf => "not-elf",
            Self::UnsupportedEncoding => "unsupported-encoding",
            Self::UnsupportedAbi => "unsupported-abi",
            Self::UnsupportedType => "unsupported-image-type",
            Self::UnsupportedMachine => "unsupported-machine",
            Self::UnsupportedSections => "unsupported-section-table",
            Self::UnsupportedProgram => "unsupported-program-record",
            Self::InvalidHeader => "invalid-header",
            Self::InvalidSegment => "invalid-segment",
            Self::InvalidAlignment => "invalid-alignment",
            Self::UnsupportedPermissions => "unsupported-permissions",
            Self::OverlappingOrUnorderedLoads => "overlapping-or-unordered-loads",
            Self::InvalidEntry => "invalid-entry",
            Self::InvalidDynamic => "invalid-dynamic-table",
            Self::UnsupportedDynamic => "unsupported-dynamic-tag",
            Self::InvalidSymbol => "invalid-symbol",
            Self::MissingSymbol => "missing-symbol",
            Self::AmbiguousSymbol => "ambiguous-symbol",
            Self::SymbolTypeMismatch => "symbol-type-mismatch",
            Self::InvalidRelocation => "invalid-relocation",
            Self::UnsupportedRelocation => "unsupported-relocation",
            Self::OverlappingModules => "overlapping-modules",
            Self::Memory(_) => "memory-error",
        }
    }
}

impl From<nw_memory::Error> for Error {
    fn from(error: nw_memory::Error) -> Self {
        Self::Memory(error)
    }
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Error> {
    let end = offset.checked_add(N).ok_or(Error::Overflow)?;
    bytes
        .get(offset..end)
        .ok_or(Error::Truncated)?
        .try_into()
        .map_err(|_| Error::Truncated)
}
fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, Error> {
    Ok(u16::from_le_bytes(field(bytes, offset)?))
}
fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(field(bytes, offset)?))
}
fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(field(bytes, offset)?))
}

/// Check in u64 before converting; no input-controlled cast may truncate.
fn file_range(bytes: &[u8], offset: u64, size: u64) -> Result<Range<usize>, Error> {
    let end = offset.checked_add(size).ok_or(Error::Overflow)?;
    if end > bytes.len() as u64 {
        return Err(Error::Truncated);
    }
    Ok(offset as usize..end as usize)
}

/// LOAD alignment shared by the dense and sparse loaders: a power-of-two
/// alignment that `bias` preserves, with `address` congruent to `offset` modulo
/// it and modulo `page`. `address` may be biased or not, because every caller's
/// `bias` is a multiple of `page` and, when checked, of `alignment`. Callers keep
/// their own permission sets, check order and error variants.
pub(crate) fn load_aligned(
    offset: u64,
    address: u64,
    alignment: u64,
    bias: u64,
    page: u64,
) -> bool {
    (alignment <= 1
        || (alignment.is_power_of_two()
            && bias.is_multiple_of(alignment)
            && address % alignment == offset % alignment))
        && address % page == offset % page
}
/// Biased LOAD extent above the null page and below the 47-bit user limit.
pub(crate) fn in_user_space(start: u64, end: u64, page: u64) -> bool {
    start >= page && end <= USER_END
}

/// One validated, nonempty PT_LOAD. Execute is declared metadata only.
#[derive(Clone, Debug)]
pub struct Segment {
    range: ByteRange,
    file: Range<usize>,
    flags: u32,
}

impl Segment {
    pub fn range(&self) -> ByteRange {
        self.range
    }
    pub fn initialized_bytes(&self) -> usize {
        self.file.len()
    }
    pub fn writable(&self) -> bool {
        self.flags & 2 != 0
    }
    pub fn executable(&self) -> bool {
        self.flags & 1 != 0
    }
}

/// A fully validated plan borrowing the immutable file. No guest storage yet.
pub struct Image<'a> {
    bytes: &'a [u8],
    segments: Vec<Segment>,
    entry: GuestVa,
    memory_bytes: usize,
    program_headers: usize,
    link: link::Link<'a>,
}

// In particular, do not derive Debug: that would print the borrowed file bytes.
impl fmt::Debug for Image<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image")
            .field("program_headers", &self.program_headers)
            .field("load_segments", &self.segments.len())
            .field("memory_bytes", &self.memory_bytes)
            .finish_non_exhaustive()
    }
}

impl<'a> Image<'a> {
    /// Validate the sectionless static fixture profile. O(h) time/metadata for
    /// h program records; no recursion, payload copies or VA-span allocation.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        Self::parse_profile(bytes, None)
    }

    /// Explicit, bounded ET_DYN fixture profile. Bias is a guest address offset,
    /// never a host pointer. No dependencies are discovered or executed.
    pub fn parse_relocatable(bytes: &'a [u8], bias: u64) -> Result<Self, Error> {
        Self::parse_profile(bytes, Some(bias))
    }

    fn parse_profile(bytes: &'a [u8], relocation_bias: Option<u64>) -> Result<Self, Error> {
        let bias = relocation_bias.unwrap_or(0);
        if !bias.is_multiple_of(PAGE_BYTES) {
            return Err(Error::InvalidAlignment);
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(Error::LimitExceeded);
        }
        let header = bytes.get(..HEADER_BYTES).ok_or(Error::Truncated)?;
        if &header[..4] != b"\x7fELF" {
            return Err(Error::NotElf);
        }
        if header[4..7] != [2, 1, 1] {
            return Err(Error::UnsupportedEncoding);
        }
        if header[7..9] != [0, 0] {
            return Err(Error::UnsupportedAbi);
        }
        if u16_at(header, 16)? != if relocation_bias.is_some() { 3 } else { 2 } {
            return Err(Error::UnsupportedType);
        }
        if u16_at(header, 18)? != 62 {
            return Err(Error::UnsupportedMachine);
        }
        if u32_at(header, 20)? != 1
            || u32_at(header, 48)? != 0
            || u16_at(header, 52)? != HEADER_BYTES as u16
            || u16_at(header, 54)? != PROGRAM_BYTES as u16
        {
            return Err(Error::InvalidHeader);
        }
        // Section parsing, including extended counts, is a separate profile.
        if u64_at(header, 40)? != 0
            || u16_at(header, 58)? != 0
            || u16_at(header, 60)? != 0
            || u16_at(header, 62)? != 0
        {
            return Err(Error::UnsupportedSections);
        }
        let count = usize::from(u16_at(header, 56)?);
        if count == 0 {
            return Err(Error::InvalidHeader);
        }
        if count > MAX_PROGRAM_HEADERS {
            return Err(Error::LimitExceeded);
        }
        let offset = u64_at(header, 32)?;
        if offset < HEADER_BYTES as u64 {
            return Err(Error::InvalidHeader);
        }
        // The small record-count cap is checked before multiplication/allocation.
        let table = file_range(bytes, offset, (count * PROGRAM_BYTES) as u64)?;
        let mut image = Self {
            bytes,
            segments: Vec::new(),
            entry: GuestVa(
                u64_at(header, 24)?
                    .checked_add(bias)
                    .ok_or(Error::Overflow)?,
            ),
            memory_bytes: 0,
            program_headers: count,
            link: link::Link::empty(bias),
        };
        image
            .segments
            .try_reserve_exact(count)
            .map_err(|_| Error::LimitExceeded)?;
        let mut previous_end = 0;
        let mut dynamic = None;
        for program in bytes[table].as_chunks::<PROGRAM_BYTES>().0 {
            match u32_at(program, 0)? {
                0 => continue, // PT_NULL's other fields are undefined.
                1 => {}
                2 if relocation_bias.is_some() => {
                    if dynamic.replace(program).is_some() {
                        return Err(Error::InvalidDynamic);
                    }
                    continue;
                }
                _ => return Err(Error::UnsupportedProgram),
            }
            let flags = u32_at(program, 4)?;
            // Only R, RW and RX. No silent widening of guest permissions.
            if !matches!(flags, 4..=6) {
                return Err(Error::UnsupportedPermissions);
            }
            let offset = u64_at(program, 8)?;
            let address = u64_at(program, 16)?
                .checked_add(bias)
                .ok_or(Error::Overflow)?;
            let file_bytes = u64_at(program, 32)?;
            let memory_bytes = u64_at(program, 40)?;
            let alignment = u64_at(program, 48)?;
            if file_bytes > memory_bytes {
                return Err(Error::InvalidSegment);
            }
            let file = file_range(bytes, offset, file_bytes)?;
            if !load_aligned(offset, address, alignment, bias, PAGE_BYTES) {
                return Err(Error::InvalidAlignment);
            }
            let end = address.checked_add(memory_bytes).ok_or(Error::Overflow)?;
            if !in_user_space(address, end, PAGE_BYTES) {
                return Err(Error::InvalidSegment);
            }
            // Ascending order and disjoint extents permit a single-pass check.
            if address < previous_end {
                return Err(Error::OverlappingOrUnorderedLoads);
            }
            previous_end = end;
            if memory_bytes == 0 {
                continue;
            }
            if memory_bytes > (MAX_MEMORY_BYTES - image.memory_bytes) as u64 {
                return Err(Error::LimitExceeded);
            }
            image.memory_bytes += memory_bytes as usize;
            image.segments.push(Segment {
                range: ByteRange::new(GuestVa(address), memory_bytes)?,
                file,
                flags,
            });
        }
        let entry = image.entry.0;
        if !image.segments.iter().any(|segment| {
            let start = segment.range.start().0;
            segment.executable()
                && entry >= start
                && entry - start < segment.initialized_bytes() as u64
        }) {
            return Err(Error::InvalidEntry);
        }
        if let Some(dynamic) = dynamic {
            image.link = link::parse(&image, dynamic, bias)?;
        }
        Ok(image)
    }

    pub fn entry(&self) -> GuestVa {
        self.entry
    }
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
    pub fn memory_bytes(&self) -> usize {
        self.memory_bytes
    }

    /// Materialize in a new private address space. The caller cannot observe a
    /// partially initialized image. On error, all private owners are dropped.
    /// The budget is logical bytes; host page rounding adds at most one page per
    /// backing/view. Nothing is mapped at a fixed host VA or made executable.
    pub fn load(self, backend: Backend, budget: usize) -> Result<LoadedImage, Error> {
        let LoadedProgram {
            memory,
            mut modules,
        } = load_program(vec![self], backend, budget)?;
        let module = modules.remove(0); // load_program preserves the nonempty input order.
        Ok(LoadedImage {
            memory,
            segments: module.segments,
            entry: module.entry,
        })
    }
}

/// Mapping and canonical backing identity, reusable by aliases and consumers.
#[derive(Debug)]
pub struct LoadedSegment {
    segment: Segment,
    backing: BackingId,
    mapping: Mapping,
}

impl LoadedSegment {
    pub fn segment(&self) -> &Segment {
        &self.segment
    }
    pub fn backing(&self) -> BackingId {
        self.backing
    }
    pub fn mapping(&self) -> Mapping {
        self.mapping
    }
}

/// Initialized CPU storage only. Execute flags and `entry` do not mean runnable.
pub struct LoadedImage {
    memory: Memory,
    segments: Vec<LoadedSegment>,
    entry: GuestVa,
}

impl LoadedImage {
    pub fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn segments(&self) -> &[LoadedSegment] {
        &self.segments
    }
    pub fn entry(&self) -> GuestVa {
        self.entry
    }
}
