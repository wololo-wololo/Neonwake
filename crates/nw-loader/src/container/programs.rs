use super::{
    Error, Program,
    payload::{Payloads, SourceMap},
};
use std::{fmt, ops::Range};

/// Maximum logical program-file endpoint; inspection never allocates this extent.
pub const MAX_PROGRAM_FILE_BYTES: usize = 256 << 20;

/// One declared program-file range and its checked source availability.
pub struct ProgramRange {
    pub(super) kind: u32,
    pub(super) file: Range<u64>,
    covered: bool,
    pub(super) flags: u32,
    pub(super) address: u64,
    pub(super) memory_bytes: u64,
    pub(super) alignment: u64,
}
impl ProgramRange {
    /// ELF program kind. Recognition does not imply executable ABI support.
    pub fn kind(&self) -> u32 {
        self.kind
    }
    /// Logical ELF file coordinates, never physical container offsets or guest VAs.
    pub fn file_range(&self) -> Range<u64> {
        self.file.clone()
    }
    /// True if every initialized byte has a source; empty ranges require no bytes.
    pub fn is_covered(&self) -> bool {
        self.covered
    }
}
impl fmt::Debug for ProgramRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgramRange")
            .field("covered", &self.covered)
            .finish_non_exhaustive()
    }
}

/// Proven sources for individual program-file reads, not a loaded or complete ELF.
/// Missing known descriptor ranges remain unavailable. This view cannot synthesize
/// bytes, grant guest permissions, or produce a dense reconstructed image.
pub struct ProgramPayloads<'a> {
    source: SourceMap<'a>,
    programs: Vec<ProgramRange>,
    sections_absent: bool,
    reconstruction: Result<usize, Error>,
    pub(super) entry: u64,
    pub(super) facts: super::HeaderFacts,
    pub(super) input_bytes: usize,
}
impl fmt::Debug for ProgramPayloads<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgramPayloads")
            .field("program_count", &self.programs.len())
            .field("source_spans", &self.source.span_count())
            .field("sections_absent", &self.sections_absent)
            .finish_non_exhaustive()
    }
}
impl<'a> ProgramPayloads<'a> {
    pub(super) fn new(
        source: SourceMap<'a>,
        programs: &[Program],
        sections_absent: bool,
        facts: super::HeaderFacts,
        input_bytes: usize,
    ) -> Self {
        let programs: Vec<_> = programs
            .iter()
            .map(|p| ProgramRange {
                kind: p.kind,
                file: p.file.clone(),
                flags: p.flags,
                address: p.address,
                memory_bytes: p.memory_bytes,
                alignment: p.alignment,
                // Nonempty ranges have been capped before narrowing. Empty offsets
                // can be arbitrary and prove no readable byte.
                covered: p.file.is_empty()
                    || source.covers(p.file.start as usize..p.file.end as usize),
            })
            .collect();
        let reconstruction = if !sections_absent {
            Err(Error::Sections)
        } else if source.file_bytes > super::super::MAX_FILE_BYTES
            || programs
                .iter()
                .any(|p| !p.file.is_empty() && p.file.end > super::super::MAX_FILE_BYTES as u64)
        {
            Err(Error::Limit)
        } else if programs.iter().any(|p| !p.covered) {
            Err(Error::MissingSource)
        } else {
            Ok(source.file_bytes)
        };
        Self {
            source,
            programs,
            sections_absent,
            reconstruction,
            entry: facts.entry,
            facts,
            input_bytes,
        }
    }
    /// Coverage in original program-header order. Empty ranges prove no bytes.
    pub fn programs(&self) -> &[ProgramRange] {
        &self.programs
    }
    /// Number of normalized, disjoint source spans retained in metadata.
    pub fn source_spans(&self) -> usize {
        self.source.span_count()
    }
    /// True only when all section-table fields are zero. Otherwise unresolved.
    pub fn sections_absent(&self) -> bool {
        self.sections_absent
    }
    /// Complete supported-profile size, without allocating or reconstructing it.
    ///
    /// # Errors
    /// Returns [`Error::Sections`] for unresolved sections, [`Error::Limit`] for
    /// dense reconstruction limits, or [`Error::MissingSource`] for missing bytes.
    pub fn reconstruction_status(&self) -> Result<usize, Error> {
        self.reconstruction
    }
    /// Copy an exact logical-file range after preflighting all source coverage.
    /// O(log S + K + R) time; no allocation. On error, output is unchanged.
    /// Empty reads within the inspection cap succeed without proving any bytes.
    ///
    /// # Errors
    /// Returns [`Error::Overflow`] for arithmetic overflow, [`Error::Limit`] for
    /// inspection bounds, or [`Error::MissingSource`] for any unproven byte.
    pub fn read_exact(&self, file_offset: u64, output: &mut [u8]) -> Result<(), Error> {
        self.source.read_exact(file_offset, output)
    }
    /// Inspect a bounded dynamic metadata profile without loading or linking.
    /// See [`super::dynamic`] for the checked scope and unresolved semantics.
    pub fn inspect_dynamic(&self) -> Result<super::dynamic::Metadata, super::dynamic::Error> {
        super::dynamic::inspect(self)
    }
    pub(super) fn into_payloads(self) -> Result<Payloads<'a>, Error> {
        self.reconstruction?;
        Ok(Payloads {
            source: self.source,
        })
    }
}
