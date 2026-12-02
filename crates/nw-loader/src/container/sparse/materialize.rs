use super::*;
use nw_memory::{BackingId, CleanupFailure, GuestVa, Mapping, Memory, Protection};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildError {
    pub cause: Error,
    /// None means explicit cleanup succeeded. Some means OS ownership cannot be
    /// claimed released, regardless of logical counters.
    pub cleanup: Option<CleanupFailure>,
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
        mut phase: impl FnMut(&'static str) -> Result<(), Error>,
    ) -> Result<UnlinkedStorageImage<'a>, BuildError> {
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
            segments
                .try_reserve_exact(self.cost.mappings)
                .map_err(|_| Error::Limit)?;
            for m in &self.modules {
                for s in &m.layout.segments {
                    phase("allocate")?;
                    let backing = memory.allocate(s.range.len() as usize)?;
                    phase("map")?;
                    let mapping = memory.map(s.range, backing, 0, Protection::ReadWrite)?;
                    {
                        let mut lease = memory.lease(mapping)?;
                        let mut copied = 0;
                        let size = s.file.end - s.file.start;
                        while copied < size {
                            let chunk = (size - copied).min(COPY_CHUNK as u64) as usize;
                            phase("read")?;
                            m.layout
                                .source
                                .read_exact(s.file.start + copied, &mut scratch[..chunk])?;
                            phase("write")?;
                            lease.write(GuestVa(s.range.start().0 + copied), &scratch[..chunk])?;
                            copied += chunk as u64;
                        }
                    }
                    let protection = match s.flags {
                        0 => Protection::None,
                        6 => Protection::ReadWrite,
                        _ => Protection::Read,
                    };
                    phase("protect")?;
                    if protection != Protection::ReadWrite {
                        memory.protect(mapping, protection)?;
                    }
                    segments.push(MaterializedSegment {
                        module_ordinal: m.layout.placement.ordinal,
                        program_ordinal: s.program,
                        backing,
                        mapping,
                        backing_offset: 0,
                    });
                }
            }
            phase("publish")?;
            let stats = memory.stats()?;
            if stats.logical_bytes != self.cost.logical_bytes
                || stats.rounded_backing_bytes != self.cost.rounded_backing_bytes
                || stats.mapped_view_bytes != self.cost.mapped_view_bytes
                || stats.backings != self.cost.mappings
                || stats.mappings != self.cost.mappings
                || stats.pending_allocations != 0
                || stats.pending_mappings != 0
                || stats.pending_publications != 0
            {
                return Err(Error::Layout);
            }
            Ok(segments)
        })();
        match result {
            Ok(segments) => Ok(UnlinkedStorageImage {
                memory,
                segments,
                plan: self,
            }),
            Err(cause) => Err(BuildError {
                cause,
                cleanup: memory.close_private().err(),
            }),
        }
    }
}
