use super::*;
use nw_memory::{BackingId, CleanupFailure, GuestVa, Mapping, Memory, Protection};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildError {
    pub cause: Error,
    /// None means explicit cleanup succeeded. Some means OS ownership cannot be
    /// claimed released, regardless of logical counters.
    pub cleanup: Option<CleanupFailure>,
}
/// Final host protection for a LOAD's declared flags. Shared by unlinked and
/// linked materialization so both seal identical permissions.
pub(super) fn declared_protection(flags: u32) -> Protection {
    match flags {
        0 => Protection::None,
        6 => Protection::ReadWrite,
        _ => Protection::Read,
    }
}
pub(super) struct PrivateBuildError<E> {
    pub cause: E,
    pub cleanup: Option<CleanupFailure>,
}
pub(super) struct ViewPlan {
    pub segment: usize,
    pub range: ByteRange,
    pub offset: usize,
}
pub struct MaterializedSegment {
    pub module_ordinal: usize,
    pub program_ordinal: usize,
    pub backing: BackingId,
    pub mapping: Mapping,
    pub backing_offset: usize,
}
pub struct UnlinkedStorageImage<'a> {
    memory: Memory,
    segments: Vec<MaterializedSegment>,
    plan: SparseProcessPlan<'a>,
}
impl UnlinkedStorageImage<'_> {
    pub fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn segments(&self) -> &[MaterializedSegment] {
        &self.segments
    }
    pub fn plan(&self) -> &SparseProcessPlan<'_> {
        &self.plan
    }
    pub fn close(self) -> Result<(), CleanupFailure> {
        self.memory.close_private()
    }
}
impl fmt::Debug for UnlinkedStorageImage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnlinkedStorageImage")
            .field("segments", &self.segments.len())
            .finish_non_exhaustive()
    }
}
impl<'a> SparseProcessPlan<'a> {
    /// Atomically publish new byte storage only after every supplied module is
    /// copied and sealed. Never links, invokes initializers or executes a guest.
    pub fn materialize(self) -> Result<UnlinkedStorageImage<'a>, BuildError> {
        self.build(|_| Ok(()))
    }
    pub(super) fn build(
        self,
        phase: impl FnMut(&'static str) -> Result<(), Error>,
    ) -> Result<UnlinkedStorageImage<'a>, BuildError> {
        self.build_with(None, phase, |_, _| Ok(()))
            .map(|(image, ())| image)
            .map_err(|e| BuildError {
                cause: e.cause,
                cleanup: e.cleanup,
            })
    }
    /// Only sibling preparation code can access this hook. Public callers never
    /// receive a memory handle or arbitrary mutation callback before publication.
    pub(super) fn build_with<E: From<Error>, T>(
        self,
        partition: Option<(&[ViewPlan], usize)>,
        mut phase: impl FnMut(&'static str) -> Result<(), E>,
        finalize: impl FnOnce(&Memory, &mut Vec<MaterializedSegment>) -> Result<T, E>,
    ) -> Result<(UnlinkedStorageImage<'a>, T), PrivateBuildError<E>> {
        let memory = Memory::with_backend(self.cost.logical_bytes, self.backend);
        let result = (|| {
            phase("reserve")?;
            // One reusable buffer no larger than a chunk or the largest initialized
            // prefix; pure BSS needs none.
            let chunk = self
                .modules
                .iter()
                .flat_map(|m| &m.layout.segments)
                .map(|s| s.file.end - s.file.start)
                .max()
                .unwrap_or(0)
                .min(COPY_CHUNK as u64) as usize;
            let mut scratch = Vec::new();
            scratch.try_reserve_exact(chunk).map_err(|_| Error::Limit)?;
            scratch.resize(chunk, 0);
            let mut segments = Vec::new();
            let mappings = partition.map_or(self.cost.mappings, |(p, _)| p.len());
            segments
                .try_reserve_exact(mappings)
                .map_err(|_| Error::Limit)?;
            let mut segment_index = 0;
            let mut first = 0;
            for m in &self.modules {
                for s in &m.layout.segments {
                    phase("allocate")?;
                    let backing = memory
                        .allocate(s.range.len() as usize)
                        .map_err(Error::from)?;
                    let whole = [ViewPlan {
                        segment: segment_index,
                        range: s.range,
                        offset: 0,
                    }];
                    let views = if let Some((pieces, _)) = partition {
                        let start = first;
                        while first < pieces.len() && pieces[first].segment == segment_index {
                            first += 1;
                        }
                        &pieces[start..first]
                    } else {
                        &whole
                    };
                    // This private partition must cover exactly the original
                    // backing, in order, without gaps, overlap or extra bytes.
                    let mut end = 0;
                    for view in views {
                        if view.offset != end
                            || view.range.start().0 != s.range.start().0 + end as u64
                        {
                            return Err(E::from(Error::Layout));
                        }
                        end = end
                            .checked_add(view.range.len() as usize)
                            .ok_or(Error::Overflow)?;
                        if end > s.range.len() as usize {
                            return Err(E::from(Error::Layout));
                        }
                        phase("map")?;
                        let mapping = memory
                            .map(
                                view.range,
                                backing,
                                view.offset as u64,
                                Protection::ReadWrite,
                            )
                            .map_err(Error::from)?;
                        {
                            let mut lease = memory.lease(mapping).map_err(Error::from)?;
                            let mut copied = 0;
                            let size = (s.file.end - s.file.start)
                                .saturating_sub(view.offset as u64)
                                .min(view.range.len());
                            while copied < size {
                                let chunk = (size - copied).min(COPY_CHUNK as u64) as usize;
                                phase("read")?;
                                m.layout
                                    .source
                                    .read_exact(
                                        s.file.start + view.offset as u64 + copied,
                                        &mut scratch[..chunk],
                                    )
                                    .map_err(Error::from)?;
                                phase("write")?;
                                lease
                                    .write(
                                        GuestVa(view.range.start().0 + copied),
                                        &scratch[..chunk],
                                    )
                                    .map_err(Error::from)?;
                                copied += chunk as u64;
                            }
                        }
                        let protection = declared_protection(s.flags);
                        phase("protect")?;
                        // Linked preparation samples TLS before final declared
                        // permissions, including templates in no-access LOADs.
                        // Its private finalizer seals every planned view.
                        if partition.is_none() && protection != Protection::ReadWrite {
                            memory.protect(mapping, protection).map_err(Error::from)?;
                        }
                        segments.push(MaterializedSegment {
                            module_ordinal: m.layout.placement.ordinal,
                            program_ordinal: s.program,
                            backing,
                            mapping,
                            backing_offset: view.offset,
                        });
                    }
                    if end != s.range.len() as usize {
                        return Err(E::from(Error::Layout));
                    }
                    segment_index += 1;
                }
            }
            let stats = memory.stats().map_err(Error::from)?;
            if stats.logical_bytes != self.cost.logical_bytes
                || stats.rounded_backing_bytes != self.cost.rounded_backing_bytes
                || stats.mapped_view_bytes
                    != partition.map_or(self.cost.mapped_view_bytes, |(_, bytes)| bytes)
                || stats.backings != self.cost.mappings
                || stats.mappings != mappings
                || stats.pending_allocations != 0
                || stats.pending_mappings != 0
                || stats.pending_publications != 0
            {
                return Err(E::from(Error::Layout));
            }
            let prepared = finalize(&memory, &mut segments)?;
            phase("publish")?;
            Ok((segments, prepared))
        })();
        match result {
            Ok((segments, prepared)) => Ok((
                UnlinkedStorageImage {
                    memory,
                    segments,
                    plan: self,
                },
                prepared,
            )),
            Err(cause) => Err(PrivateBuildError {
                cause,
                cleanup: memory.close_private().err(),
            }),
        }
    }
}
