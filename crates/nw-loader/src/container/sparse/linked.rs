//! Private ordinary relocation and RELRO preparation under the diagnostic,
//! strict no-interposition policy. This is not an executable process image.
use super::materialize::ViewPlan;
use super::{MaterializedSegment, SparseProcessPlan, UnlinkedStorageImage};
use crate::container::{binding, linkage, patches};
use nw_memory::{ByteRange, CleanupFailure, GuestVa, Memory, Protection};
use std::{cell::RefCell, ops::Range};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Storage(super::Error),
    Preflight(linkage::Error),
    Binding(binding::Error),
    Patches(patches::Error),
    MissingDependency,
    UninterpretedAttributes,
    Limit,
    Allocation,
}
impl From<super::Error> for Error {
    fn from(e: super::Error) -> Self {
        Self::Storage(e)
    }
}
impl From<nw_memory::Error> for Error {
    fn from(e: nw_memory::Error) -> Self {
        Self::Storage(super::Error::Memory(e))
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildError {
    pub cause: Error,
    pub cleanup: Option<CleanupFailure>,
}
impl From<Error> for BuildError {
    fn from(cause: Error) -> Self {
        Self {
            cause,
            cleanup: None,
        }
    }
}
/// Separate admission for preparation metadata and split views. Limits can only
/// lower defaults. Workspace is accounted vector capacity, not allocator/RSS cost;
/// it conservatively includes prior inspection/preflight peaks and copy scratch.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub workspace: usize,
    pub mappings: usize,
    pub mapped_views: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            workspace: 512 << 20,
            mappings: 8192,
            mapped_views: 1 << 30,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub workspace_bound: usize,
    pub patches: usize,
    pub mappings: usize,
    pub mapped_view_bytes: usize,
    pub mapped_view_peak_bound: usize,
}
/// Storage and original metadata are retained, including all unresolved startup
/// obligations. There is deliberately no conversion to an execution capability.
pub struct DiagnosticLinkedImage<'a> {
    storage: UnlinkedStorageImage<'a>,
    usage: Usage,
}
impl DiagnosticLinkedImage<'_> {
    pub fn memory(&self) -> &Memory {
        self.storage.memory()
    }
    pub fn segments(&self) -> &[MaterializedSegment] {
        self.storage.segments()
    }
    pub fn plan(&self) -> &SparseProcessPlan<'_> {
        self.storage.plan()
    }
    pub fn usage(&self) -> Usage {
        self.usage
    }
    pub fn policy_gate(&self) -> binding::PolicyGate {
        binding::PolicyGate::ConsoleBindingPolicyUnverified
    }
    pub fn close(self) -> Result<(), CleanupFailure> {
        self.storage.close()
    }
}
impl std::fmt::Debug for DiagnosticLinkedImage<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticLinkedImage")
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}
fn charge(total: &mut usize, amount: usize, cap: usize) -> Result<(), Error> {
    *total = total
        .checked_add(amount)
        .filter(|n| *n <= cap)
        .ok_or(Error::Limit)?;
    Ok(())
}
fn reserve<T>(count: usize) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(count).map_err(|_| Error::Allocation)?;
    Ok(v)
}
impl<'a> SparseProcessPlan<'a> {
    /// Consumes a fresh plan, never externally exposed storage. All symbol and
    /// dependency requirements must resolve under the named diagnostic policy.
    /// Unknown dynamic attributes and TLS/HLE requirements reject explicitly.
    /// Patches precede RELRO; no initializer, callback, or guest code is invoked.
    pub fn link_diagnostic(self, limits: Limits) -> Result<DiagnosticLinkedImage<'a>, BuildError> {
        self.link_with(limits, |_| Ok(()))
    }
    fn link_with(
        self,
        limits: Limits,
        phase: impl FnMut(&'static str) -> Result<(), Error>,
    ) -> Result<DiagnosticLinkedImage<'a>, BuildError> {
        let defaults = Limits::default();
        let limits = Limits {
            workspace: limits.workspace.min(defaults.workspace),
            mappings: limits.mappings.min(defaults.mappings),
            mapped_views: limits.mapped_views.min(defaults.mapped_views),
        };
        let mut usage = Usage {
            workspace_bound: self.inspection.workspace_peak,
            ..Usage::default()
        };
        charge(&mut usage.workspace_bound, 0, limits.workspace)?;
        let report = linkage::LinkageReport::new(
            &self,
            linkage::Limits {
                workspace: limits.workspace - usage.workspace_bound,
                ..Default::default()
            },
        )
        .map_err(Error::Preflight)?;
        charge(
            &mut usage.workspace_bound,
            report.usage().workspace_peak,
            limits.workspace,
        )?;
        if report
            .dependencies()
            .iter()
            .any(|d| d.outcome != linkage::Outcome::ExactCandidate)
        {
            return Err(Error::MissingDependency.into());
        }
        if self
            .modules
            .iter()
            .any(|m| !m.metadata.attributes().is_empty())
        {
            return Err(Error::UninterpretedAttributes.into());
        }
        charge(
            &mut usage.workspace_bound,
            report.symbols().len() * size_of::<binding::Resolution>(),
            limits.workspace,
        )?;
        let bindings = binding::BindingPlan::strict_diagnostic(&report).map_err(Error::Binding)?;
        let relocations: usize = self
            .modules
            .iter()
            .map(|m| m.metadata.relocations().len())
            .sum();
        charge(
            &mut usage.workspace_bound,
            relocations * size_of::<patches::Patch>(),
            limits.workspace,
        )?;
        let patches = patches::PatchPlan::ordinary(&bindings)
            .map_err(Error::Patches)?
            .into_patches();
        usage.patches = patches.len();
        drop(bindings);
        drop(report);

        // Every union boundary can split at most one owned LOAD on either side.
        // Count before allocating; intervals remain module-scoped even if their
        // declared holes contain another module's LOADs.
        let descriptors: usize = self
            .modules
            .iter()
            .map(|m| m.layout.descriptors.len())
            .sum();
        let max_pieces = self.cost.mappings + 2 * descriptors;
        charge(
            &mut usage.workspace_bound,
            descriptors * size_of::<Range<u64>>(),
            limits.workspace,
        )?;
        charge(
            &mut usage.workspace_bound,
            max_pieces
                * (size_of::<ViewPlan>()
                    + size_of::<Protection>()
                    + size_of::<MaterializedSegment>()),
            limits.workspace,
        )?;
        charge(
            &mut usage.workspace_bound,
            super::COPY_CHUNK,
            limits.workspace,
        )?;
        let mut pieces = reserve(max_pieces)?;
        let mut protections = reserve(max_pieces)?;
        let mut intervals: Vec<Range<u64>> = reserve(descriptors)?;
        let mut segment = 0;
        for module in &self.modules {
            intervals.clear();
            intervals.extend(
                module
                    .layout
                    .descriptors
                    .iter()
                    .filter(|d| d.kind == 0x6474_e552)
                    .filter_map(|d| d.memory.clone()),
            );
            intervals.sort_unstable_by_key(|r| r.start);
            let mut merged = 0;
            for i in 0..intervals.len() {
                if merged > 0 && intervals[merged - 1].end >= intervals[i].start {
                    intervals[merged - 1].end = intervals[merged - 1].end.max(intervals[i].end);
                } else {
                    intervals.swap(merged, i);
                    merged += 1;
                }
            }
            intervals.truncate(merged);
            for s in &module.layout.segments {
                let start = s.range.start().0;
                let end = start + s.range.len();
                let declared = match s.flags {
                    0 => Protection::None,
                    6 => Protection::ReadWrite,
                    _ => Protection::Read,
                };
                let mut at = start;
                let first = intervals.partition_point(|r| r.end <= start);
                let mut push = |from: u64, to: u64, relro: bool| -> Result<(), Error> {
                    if from < to {
                        if pieces.len() == max_pieces || pieces.len() == limits.mappings {
                            return Err(Error::Limit);
                        }
                        let protection = if relro && declared == Protection::ReadWrite {
                            Protection::Read
                        } else {
                            declared
                        };
                        let offset = (from - start) as usize;
                        let range = ByteRange::new(GuestVa(from), to - from)?;
                        charge(
                            &mut usage.mapped_view_bytes,
                            nw_memory::mapped_storage_cost(
                                self.backend,
                                offset,
                                range.len() as usize,
                            )?,
                            limits.mapped_views,
                        )?;
                        pieces.push(ViewPlan {
                            segment,
                            range,
                            offset,
                        });
                        protections.push(protection);
                    }
                    Ok(())
                };
                for r in intervals[first..].iter().take_while(|r| r.start < end) {
                    push(at, r.start.max(at).min(end), false)?;
                    push(r.start.max(at), r.end.min(end), true)?;
                    at = r.end.min(end);
                }
                push(at, end, false)?;
                segment += 1;
            }
        }
        usage.mappings = pieces.len();
        usage.mapped_view_peak_bound = usage.mapped_view_bytes;
        // Create the final partition directly. Retiring temporary views via Drop
        // could hide an OS unmap error, so there are no temporary whole LOAD views.
        let phase = RefCell::new(phase);
        let expected = self.cost;
        let (storage, ()) = self
            .build_with(
                Some((&pieces, usage.mapped_view_bytes)),
                |name| phase.borrow_mut()(name),
                |memory, segments| {
                    for patch in &patches {
                        phase.borrow_mut()("relocate")?;
                        memory.write_exact(patch.address(), patch.bytes())?;
                    }
                    for (owner, protection) in segments.iter().zip(&protections) {
                        phase.borrow_mut()("relro-protect")?;
                        if *protection != Protection::ReadWrite {
                            memory.protect(owner.mapping, *protection)?;
                        }
                    }
                    let stats = memory.stats()?;
                    if segments.len() != pieces.len()
                        || stats.mappings != usage.mappings
                        || stats.mapped_view_bytes != usage.mapped_view_bytes
                        || stats.logical_bytes != expected.logical_bytes
                        || stats.rounded_backing_bytes != expected.rounded_backing_bytes
                        || stats.backings != expected.mappings
                        || stats.pending_allocations != 0
                        || stats.pending_mappings != 0
                        || stats.pending_publications != 0
                    {
                        return Err(Error::Storage(super::Error::Layout));
                    }
                    Ok(())
                },
            )
            .map_err(|e| BuildError {
                cause: e.cause,
                cleanup: e.cleanup,
            })?;
        Ok(DiagnosticLinkedImage { storage, usage })
    }
}

#[cfg(test)]
mod tests;
