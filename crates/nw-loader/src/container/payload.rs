use super::*;

pub(super) struct Span {
    logical: Range<usize>,
    source: Range<usize>,
}

/// Proven initialized ELF-file bytes. No guest mappings or executable storage.
/// Logical padding is not a source for any declared program-file range.
pub struct Payloads<'a> {
    pub(super) source: SourceMap<'a>,
}

pub(super) struct SourceMap<'a> {
    bytes: &'a [u8],
    spans: Vec<Span>,
    coverage: Vec<Range<usize>>,
    pub(super) file_bytes: usize,
}
impl fmt::Debug for Payloads<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Payloads")
            .field("source_spans", &self.source.spans.len())
            .field("file_bytes", &self.source.file_bytes)
            .finish_non_exhaustive()
    }
}
impl Payloads<'_> {
    pub fn file_bytes(&self) -> usize {
        self.source.file_bytes
    }
    pub fn source_spans(&self) -> usize {
        self.source.spans.len()
    }
    /// O(F + E) time/O(F) output storage, F <= the existing loader's file cap.
    /// Only file padding becomes zero. All initialized program ranges have
    /// proven sources. The resulting ELF still needs the loader's ABI checks.
    pub fn reconstruct(&self) -> Vec<u8> {
        let mut output = vec![0; self.source.file_bytes];
        for span in &self.source.spans {
            output[span.logical.clone()].copy_from_slice(&self.source.bytes[span.source.clone()]);
        }
        output
    }
}

/// O(log U) containment in a sorted union of merged (disjoint, nonadjacent) ranges.
/// Empty ranges are contained and prove no byte.
pub(super) fn covers<T: Ord>(union: &[Range<T>], range: &Range<T>) -> bool {
    if range.is_empty() {
        return true;
    }
    let i = union.partition_point(|r| r.end <= range.start);
    union
        .get(i)
        .is_some_and(|r| r.start <= range.start && range.end <= r.end)
}

impl SourceMap<'_> {
    pub(super) fn span_count(&self) -> usize {
        self.spans.len()
    }
    pub(super) fn covers(&self, range: Range<usize>) -> bool {
        covers(&self.coverage, &range)
    }
    pub(super) fn read_exact(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
        let end = offset
            .checked_add(output.len() as u64)
            .ok_or(Error::Overflow)?;
        if end > MAX_PROGRAM_FILE_BYTES as u64 {
            return Err(Error::Limit);
        }
        let range = offset as usize..end as usize;
        // Check the entire read before any destination write. Zero-filled file
        // padding and BSS are never readable through this provenance interface.
        if !self.covers(range.clone()) {
            return Err(Error::MissingSource);
        }
        let first = self.spans.partition_point(|s| s.logical.end <= range.start);
        for span in &self.spans[first..] {
            if span.logical.start >= range.end {
                break;
            }
            let start = span.logical.start.max(range.start);
            let stop = span.logical.end.min(range.end);
            let source = span.source.start + start - span.logical.start;
            output[start - range.start..stop - range.start]
                .copy_from_slice(&self.bytes[source..source + stop - start]);
        }
        Ok(())
    }
}

fn owns(kind: u32) -> bool {
    matches!(kind, 1 | 0x6100_0000 | 0x6100_0010 | 0x6fff_ff00)
}
fn nonowner(kind: u32) -> bool {
    matches!(
        kind,
        0 | 2 | 4 | 6 | 7 | 0x6474_e550 | 0x6474_e551 | 0x6474_e552 | 0x6100_0001 | 0x6100_0002
    )
}

pub(super) fn map<'a>(c: &Container<'a>) -> Result<ProgramPayloads<'a>, Error> {
    let b = c.bytes;
    // The supported envelope reserves 64 + 48 bytes after the aligned ELF
    // headers, then 80 bytes per entry, an 80-byte footer and 256-byte signature.
    // Structural bounds alone must not relabel this metadata as program bytes.
    if c.family != Family::Legacy
        || b[4..8] != [0, 1, 1, 0x12]
        || u32_at(b, 8)? != 0x101
        || u16_at(b, 26)? != 0x22
        || u32_at(b, 28)? != 0
        || usize::from(u16_at(b, 12)?) != (c.elf + c.phend).next_multiple_of(16) + 112
        || usize::from(u16_at(b, 14)?) != c.entries.len() * 80 + 336
    {
        return Err(Error::Profile);
    }
    if c.entries.iter().any(|e| e.flags & 2 != 0) {
        return Err(Error::Encrypted);
    }
    if c.entries.iter().any(|e| e.flags & 8 != 0) {
        return Err(Error::Compressed);
    }
    let eh = &b[c.elf..c.elf + 64];
    if u16_at(eh, 60)? != 0 {
        return Err(Error::Sections);
    }
    let sections_absent = u64_at(eh, 40)? == 0 && u16_at(eh, 58)? == 0 && u16_at(eh, 62)? == 0;
    // Validate every physical row, including digests. Empty rows own no bytes.
    let mut physical: Vec<_> = c
        .entries
        .iter()
        .filter(|e| !e.source.is_empty())
        .map(|e| e.source.clone())
        .collect();
    physical.sort_unstable_by_key(|r| r.start);
    let mut end = c.prefix;
    for r in physical {
        if r.start < end {
            return Err(Error::PhysicalOverlap);
        }
        end = r.end;
    }
    let index = |e: &Entry| ((e.flags >> 20) & 0xffff) as usize;
    let low = |e: &Entry| e.flags & 0xfffff;
    if c.entries
        .iter()
        .any(|e| e.flags >> 36 != 0 || !matches!(low(e), 0x2804 | 0x10004))
    {
        return Err(Error::EntryFlags);
    }
    let mut owners = vec![false; c.programs.len()];
    let mut digests = vec![false; c.entries.len()];
    let mut spans = Vec::with_capacity(c.entries.len() + 2);
    // The documented writer appends a single version program after its declared
    // container extent. It has no data-entry row. No other trailing bytes are
    // inferred, even if they happen to resemble an ELF section or signature.
    let mut versions = c.programs.iter().filter(|p| p.kind == 0x6fff_ff01);
    if let Some(version) = versions.next() {
        if versions.next().is_some()
            || version.file.end - version.file.start != (b.len() - c.declared) as u64
        {
            return Err(Error::Trailer);
        }
        if !version.file.is_empty() && version.file.end > MAX_PROGRAM_FILE_BYTES as u64 {
            return Err(Error::Limit);
        }
        if !version.file.is_empty() {
            spans.push(Span {
                logical: version.file.start as usize..version.file.end as usize,
                source: c.declared..b.len(),
            });
        }
    } else if c.declared != b.len() {
        return Err(Error::Trailer);
    }
    for e in &c.entries {
        match low(e) {
            0x2804 => {
                // Signed, blocked plain bytes; public 16 KiB block profile.
                let p = c.programs.get(index(e)).ok_or(Error::ProgramReference)?;
                if !owns(p.kind) || owners[index(e)] {
                    return Err(Error::ProgramReference);
                }
                owners[index(e)] = true;
                if e.source.len() as u64 != e.decoded || e.decoded != p.file.end - p.file.start {
                    return Err(Error::Length);
                }
                if !p.file.is_empty() && p.file.end > MAX_PROGRAM_FILE_BYTES as u64 {
                    return Err(Error::Limit);
                }
                if !e.source.is_empty() {
                    spans.push(Span {
                        logical: p.file.start as usize..p.file.end as usize,
                        source: e.source.clone(),
                    });
                }
            }
            0x10004 => {
                // Digest reference is an ENTRY ordinal, not a program.
                let target = c.entries.get(index(e)).ok_or(Error::DigestReference)?;
                if low(target) != 0x2804 || digests[index(e)] {
                    return Err(Error::DigestReference);
                }
                digests[index(e)] = true;
                let expected = target
                    .decoded
                    .div_ceil(16384)
                    .checked_mul(32)
                    .ok_or(Error::Overflow)?;
                if e.source.len() as u64 != expected || e.decoded != expected {
                    return Err(Error::Length);
                }
            }
            _ => return Err(Error::EntryFlags),
        }
    }
    if c.entries
        .iter()
        .enumerate()
        .any(|(i, e)| low(e) == 0x2804 && !digests[i])
    {
        return Err(Error::DigestReference);
    }
    for (i, p) in c.programs.iter().enumerate() {
        if owns(p.kind) && !p.file.is_empty() && !owners[i] {
            return Err(Error::MissingOwner);
        }
        if !owns(p.kind) && !nonowner(p.kind) && p.kind != 0x6fff_ff01 {
            return Err(Error::ProgramKind);
        }
        // Owner and version caps above fire before later row errors; this one
        // also caps non-owners, which no row checks.
        if !p.file.is_empty() && p.file.end > MAX_PROGRAM_FILE_BYTES as u64 {
            return Err(Error::Limit);
        }
    }
    spans.sort_unstable_by_key(|s| s.logical.start);
    if spans
        .windows(2)
        .any(|w| w[0].logical.end > w[1].logical.start)
    {
        return Err(Error::LogicalOverlap);
    }
    // Only the two actual metadata regions are proven; a phoff gap is padding.
    let headers = [
        Span {
            logical: 0..64,
            source: c.elf..c.elf + 64,
        },
        Span {
            logical: c.phoff..c.phend,
            source: c.elf + c.phoff..c.elf + c.phend,
        },
    ];
    for data in &spans {
        for header in &headers {
            let start = data.logical.start.max(header.logical.start);
            let end = data.logical.end.min(header.logical.end);
            if start < end {
                let src = data.source.start + start - data.logical.start;
                let hdr = header.source.start + start - header.logical.start;
                if b[src..src + end - start] != b[hdr..hdr + end - start] {
                    return Err(Error::HeaderConflict);
                }
            }
        }
    }
    spans.extend(headers);
    spans.sort_unstable_by_key(|s| s.logical.start);
    // Payload spans are disjoint; all header overlaps were compared above.
    // Trim identical overlap so reads see one source per logical byte.
    let mut normalized: Vec<Span> = Vec::with_capacity(spans.len());
    for mut span in spans {
        if let Some(last) = normalized.last() {
            if span.logical.end <= last.logical.end {
                continue;
            }
            if span.logical.start < last.logical.end {
                span.source.start += last.logical.end - span.logical.start;
                span.logical.start = last.logical.end;
            }
        }
        normalized.push(span);
    }
    let spans = normalized;
    let mut coverage: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in &spans {
        if let Some(last) = coverage.last_mut()
            && span.logical.start <= last.end
        {
            last.end = last.end.max(span.logical.end);
        } else {
            coverage.push(span.logical.clone());
        }
    }
    // Within MAX_PROGRAM_FILE_BYTES: every nonempty program end was capped
    // above, and header spans end below the u16 header_end.
    let file_bytes = spans.iter().map(|s| s.logical.end).max().unwrap_or(0);
    let source = SourceMap {
        bytes: b,
        spans,
        coverage,
        file_bytes,
    };
    Ok(ProgramPayloads::new(
        source,
        &c.programs,
        sections_absent,
        c.facts,
        b.len(),
    ))
}
