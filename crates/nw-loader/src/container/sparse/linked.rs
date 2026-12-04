//! Private ordinary relocation and RELRO preparation under the diagnostic,
//! strict no-interposition policy. This is not an executable process image.
use super::materialize::ViewPlan;
use super::{MaterializedSegment, SparseProcessPlan, UnlinkedStorageImage};
use crate::container::{attributes, binding, linkage, patches};
use nw_memory::{BackingId, ByteRange, CleanupFailure, GuestVa, Mapping, Memory, Protection};
use std::{cell::RefCell, ops::Range};
pub mod services;
pub mod tls;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Storage(super::Error),
    Preflight(linkage::Error),
    Binding(binding::Error),
    Patches(patches::Error),
    Tls(tls::Error),
    Services(services::Error),
    MissingDependency,
    Attributes(attributes::Refusal),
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
    /// Page-rounded bytes of the resolver object region, zero when no object
    /// is bound. Counted in `mappings` and `mapped_view_bytes` too.
    pub object_bytes: usize,
    /// Deferred-stop policy only: `MissingProvider` dependency records accepted
    /// as deferred instead of refusing the link. Never coverage.
    pub deferred_dependencies: usize,
    /// Deferred-stop policy only: requirement rows bound to deferred entries.
    pub deferred_entries: usize,
}
/// The one canonical backing and read-write mapping that own every resolver
/// object declaration of a linked image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectStorage {
    pub range: ByteRange,
    pub backing: BackingId,
    pub mapping: Mapping,
}
/// Storage and original metadata are retained, including all unresolved startup
/// obligations. There is deliberately no conversion to an execution capability.
pub struct DiagnosticLinkedImage<'a, A = tls::NoTls, R: services::Resolver = services::NoServices> {
    storage: UnlinkedStorageImage<'a>,
    usage: Usage,
    adapter: A,
    templates: Vec<tls::Template>,
    bindings: Vec<binding::Resolution>,
    attributes: attributes::AttributePlan,
    services: R,
    service_layout: services::Layout,
    service_range: Option<ByteRange>,
    service_tokens: Vec<Option<R::Token>>,
    objects: Option<ObjectStorage>,
    object_offsets: Vec<u64>,
    object_tokens: Vec<Option<R::Token>>,
    deferred_range: Option<ByteRange>,
    /// Requirement row of each deferred entry, in entry order.
    deferred_rows: Vec<usize>,
}
impl<A, R: services::Resolver> DiagnosticLinkedImage<'_, A, R> {
    /// The never-mapped deferred-stop region, when that policy bound rows.
    pub fn deferred_range(&self) -> Option<ByteRange> {
        self.deferred_range
    }
    /// The requirement row (an index into `bindings()` and the linkage
    /// report's symbols) whose deferred entry is exactly `address`. O(1).
    pub fn deferred_row(&self, address: GuestVa) -> Option<usize> {
        let range = self.deferred_range?;
        let delta = address.0.checked_sub(range.start().0)?;
        if delta >= range.len() || !delta.is_multiple_of(binding::DEFERRED_STRIDE) {
            return None;
        }
        self.deferred_rows
            .get((delta / binding::DEFERRED_STRIDE) as usize)
            .copied()
    }
    /// Requirement rows bound to deferred entries, in entry order.
    pub fn deferred_rows(&self) -> &[usize] {
        &self.deferred_rows
    }
    /// The module index and symbol-table index of requirement `row`: rows
    /// enumerate every module's symbol table, null symbol included, in module
    /// order, as the linkage report does. O(M) for M modules.
    pub fn row_symbol(&self, row: usize) -> Option<(usize, usize)> {
        let mut first = 0usize;
        for (module, m) in self.plan().modules().iter().enumerate() {
            let len = m.metadata().symbols().len();
            if row < first.checked_add(len)? {
                return Some((module, row - first));
            }
            first += len;
        }
        None
    }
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
    pub fn tls_resolver(&self) -> &A {
        &self.adapter
    }
    /// Lets the retained adapter hand its exact owned state (for example its
    /// TLS plan) to a later runtime owner instead of rebuilding it. Relocation
    /// is complete, so this grants no relocation or execution capability.
    pub fn tls_resolver_mut(&mut self) -> &mut A {
        &mut self.adapter
    }
    pub fn tls_templates(&self) -> &[tls::Template] {
        &self.templates
    }
    /// Definition provenance for the retained exact source plan. These indices
    /// are observational data, never callable targets or mutation capabilities.
    pub fn bindings(&self) -> &[binding::Resolution] {
        &self.bindings
    }
    /// Admitted attribute records, retained as typed unexercised obligations.
    pub fn attributes(&self) -> &attributes::AttributePlan {
        &self.attributes
    }
    pub fn service_range(&self) -> Option<ByteRange> {
        self.service_range
    }
    pub fn service_layout(&self) -> &services::Layout {
        &self.service_layout
    }
    pub fn service_target(&self, address: GuestVa) -> Option<services::Target<'_, R>> {
        let range = self.service_range?;
        let delta = address.0.checked_sub(range.start().0)?;
        if delta >= range.len() || !delta.is_multiple_of(services::ENTRY_STRIDE) {
            return None;
        }
        let token = self
            .service_tokens
            .get((delta / services::ENTRY_STRIDE) as usize)
            .copied()
            .flatten()?;
        Some(services::Target {
            owner: &self.services,
            token,
        })
    }
    /// The owned object region, present only when an import bound an object.
    pub fn object_storage(&self) -> Option<ObjectStorage> {
        self.objects
    }
    /// The bound object whose declaration starts exactly at `address`, with
    /// its issuing resolver. Internal and unbound declarations have none.
    pub fn object_target(&self, address: GuestVa) -> Option<services::Target<'_, R>> {
        let storage = self.objects?;
        let delta = address.0.checked_sub(storage.range.start().0)?;
        let slot = self.object_offsets.binary_search(&delta).ok()?;
        let token = self.object_tokens.get(slot).copied().flatten()?;
        Some(services::Target {
            owner: &self.services,
            token,
        })
    }
    /// A custom safe extension is not proof of guest/console TLS compatibility.
    pub fn extension_gate(&self) -> tls::Gate {
        tls::Gate::PolicyUnverified
    }
    pub fn policy_gate(&self) -> binding::PolicyGate {
        binding::PolicyGate::ConsoleBindingPolicyUnverified
    }
    pub fn close(self) -> Result<(), CleanupFailure> {
        self.storage.close()
    }
}
impl<A, R: services::Resolver> std::fmt::Debug for DiagnosticLinkedImage<'_, A, R> {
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
        self.link_tls_with(limits, tls::NoTls, phase)
    }
    /// Retains the exact scalar resolver and snapshots initialized TLS bytes
    /// after every relocation. Neither extension nor console readiness is inferred.
    pub fn link_diagnostic_with_tls<A: tls::Resolver>(
        self,
        limits: Limits,
        adapter: A,
    ) -> Result<DiagnosticLinkedImage<'a, A>, BuildError> {
        self.link_tls_with(limits, adapter, |_| Ok(()))
    }
    fn link_tls_with<A: tls::Resolver>(
        self,
        limits: Limits,
        adapter: A,
        phase: impl FnMut(&'static str) -> Result<(), Error>,
    ) -> Result<DiagnosticLinkedImage<'a, A>, BuildError> {
        self.link_adapters_with(
            limits,
            adapter,
            services::NoServices,
            services::unused_layout(),
            phase,
        )
    }
    /// Eager diagnostic binding with retained exact TLS and service owners.
    /// Service entries are layout-reserved guest tokens, not executable mappings.
    pub fn link_diagnostic_with_services<A: tls::Resolver, R: services::Resolver>(
        self,
        limits: Limits,
        adapter: A,
        services: R,
        layout: services::Layout,
    ) -> Result<DiagnosticLinkedImage<'a, A, R>, BuildError> {
        self.link_adapters_with(limits, adapter, services, layout, |_| Ok(()))
    }
    fn link_adapters_with<A: tls::Resolver, R: services::Resolver>(
        mut self,
        limits: Limits,
        mut adapter: A,
        services: R,
        service_layout: services::Layout,
        phase: impl FnMut(&'static str) -> Result<(), Error>,
    ) -> Result<DiagnosticLinkedImage<'a, A, R>, BuildError> {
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
        let slots = services.slots();
        if slots > services::MAX_ENTRIES {
            return Err(Error::Services(services::Error::Limit).into());
        }
        charge(
            &mut usage.workspace_bound,
            services.workspace_bound(),
            limits.workspace,
        )?;
        charge(
            &mut usage.workspace_bound,
            service_layout.workspace(),
            limits.workspace,
        )?;
        charge(
            &mut usage.workspace_bound,
            slots
                .checked_mul(size_of::<Option<R::Token>>())
                .ok_or(Error::Limit)?,
            limits.workspace,
        )?;
        let service_range = service_layout
            .range(slots, &self)
            .map_err(Error::Services)?;
        let mut service_tokens = reserve(slots)?;
        service_tokens.resize(slots, None);
        let object_count = services.object_count();
        if object_count > services::MAX_OBJECTS {
            return Err(Error::Services(services::Error::Limit).into());
        }
        charge(
            &mut usage.workspace_bound,
            object_count * (size_of::<u64>() + size_of::<Option<R::Token>>()),
            limits.workspace,
        )?;
        let region = service_layout
            .objects(&services, &self, service_range)
            .map_err(Error::Services)?;
        let mut object_tokens = reserve(object_count)?;
        object_tokens.resize(object_count, None);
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
        let guests = services.check_guests(&report).map_err(Error::Services)?;
        // The deferred-stop policy accepts a missing provider the resolver does
        // not supply as deferred; every other outcome still refuses.
        let deferring = service_layout.deferred_stops().is_some();
        for (i, d) in report.dependencies().iter().enumerate() {
            if d.outcome == linkage::Outcome::ExactCandidate {
                continue;
            }
            let missing = d.outcome == linkage::Outcome::MissingProvider;
            if missing && services.supplies(&guests, &report, i) {
                continue;
            }
            if missing && deferring {
                usage.deferred_dependencies += 1;
                continue;
            }
            return Err(Error::MissingDependency.into());
        }
        // Per-report coverage facts are only for this gate.
        drop(guests);
        charge(
            &mut usage.workspace_bound,
            attributes::AttributePlan::workspace_bound(&report),
            limits.workspace,
        )?;
        let attributes = attributes::AttributePlan::check(&report).map_err(Error::Attributes)?;
        let adapter_bytes = adapter
            .prepare(&self, limits.workspace - usage.workspace_bound)
            .map_err(Error::Tls)?;
        charge(&mut usage.workspace_bound, adapter_bytes, limits.workspace)?;
        charge(
            &mut usage.workspace_bound,
            report.symbols().len() * size_of::<binding::Resolution>(),
            limits.workspace,
        )?;
        let mut bindings =
            binding::BindingPlan::strict_diagnostic(&report).map_err(Error::Binding)?;
        bindings
            .bind_services(&services, service_range, &mut service_tokens)
            .map_err(Error::Services)?;
        bindings
            .bind_objects(
                &services,
                region.as_ref().map(|r| (r.range.start(), &r.offsets[..])),
                &mut object_tokens,
            )
            .map_err(Error::Services)?;
        // Storage exists only when an import uses it. It is charged against the
        // mapping, mapped-window and logical limits before any allocation.
        let region = region.filter(|_| object_tokens.iter().any(Option::is_some));
        let rows = if deferring {
            bindings.deferrable_rows()
        } else {
            0
        };
        let deferred_range = service_layout
            .deferred_range(rows, &self, service_range, region.as_ref().map(|r| r.range))
            .map_err(Error::Services)?;
        charge(
            &mut usage.workspace_bound,
            rows * size_of::<usize>(),
            limits.workspace,
        )?;
        let mut deferred_rows = reserve(rows)?;
        if let Some(range) = deferred_range {
            bindings
                .bind_deferred(range, &mut deferred_rows)
                .map_err(Error::Services)?;
        }
        usage.deferred_entries = deferred_rows.len();
        let relocations: usize = self
            .modules
            .iter()
            .map(|m| m.metadata.relocations().len())
            .sum();
        charge(
            &mut usage.workspace_bound,
            relocations * (size_of::<patches::Patch>() + size_of::<patches::TlsPatch>()),
            limits.workspace,
        )?;
        let (mut patches, tls_patches) = patches::PatchPlan::including_tls(&bindings)
            .map_err(Error::Patches)?
            .into_parts();
        usage.patches = patches.len() + tls_patches.len();
        let bindings = bindings.into_resolutions();
        drop(report);

        let tls_count: usize = self.modules.iter().map(|m| m.metadata.tls().len()).sum();
        charge(
            &mut usage.workspace_bound,
            tls_count * size_of::<tls::Template>(),
            limits.workspace,
        )?;
        let mut templates = reserve(tls_count)?;
        for (module, m) in self.modules.iter().enumerate() {
            for descriptor in m.metadata.tls() {
                let len =
                    usize::try_from(descriptor.initialized_bytes).map_err(|_| Error::Limit)?;
                charge(&mut usage.workspace_bound, len, limits.workspace)?;
                let mut bytes = reserve(len)?;
                bytes.resize(len, 0);
                let address = GuestVa(
                    m.layout
                        .placement
                        .bias
                        .checked_add(descriptor.address)
                        .ok_or(Error::Limit)?,
                );
                templates.push(tls::Template {
                    module,
                    address,
                    bytes,
                });
            }
        }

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
                    .filter_map(|d| d.memory.clone())
                    .filter(|r| r.start < r.end),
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
                let declared = super::materialize::declared_protection(s.flags);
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
        let (mut object_backing, mut object_view) = (0, 0);
        if let Some(region) = &region {
            let len = region.range.len() as usize;
            if usage.mappings == limits.mappings {
                return Err(Error::Limit.into());
            }
            usage.mappings += 1;
            object_view =
                nw_memory::mapped_storage_cost(self.backend, 0, len).map_err(Error::from)?;
            charge(
                &mut usage.mapped_view_bytes,
                object_view,
                limits.mapped_views,
            )?;
            object_backing = nw_memory::initial_storage_cost(self.backend, len)
                .map_err(Error::from)?
                .0;
            self.memory_capacity = self
                .memory_capacity
                .checked_add(len)
                .filter(|total| *total <= self.logical_limit)
                .ok_or(Error::Limit)?;
            self.object_bytes = len;
            usage.object_bytes = len;
        }
        usage.mapped_view_peak_bound = usage.mapped_view_bytes;
        // Create the final partition directly. Retiring temporary views via Drop
        // could hide an OS unmap error, so there are no temporary whole LOAD views.
        let phase = RefCell::new(phase);
        let expected = self.cost;
        let segment_views = usage.mapped_view_bytes - object_view;
        let (storage, objects) = self
            .build_with(
                Some((&pieces, segment_views)),
                |name| phase.borrow_mut()(name),
                |memory, segments| {
                    // The object region is complete before any relocation write
                    // can publish its address. Gaps and the page tail stay zero.
                    let objects = match &region {
                        None => None,
                        Some(region) => {
                            phase.borrow_mut()("objects")?;
                            let backing = memory.allocate(region.range.len() as usize)?;
                            let mapping =
                                memory.map(region.range, backing, 0, Protection::ReadWrite)?;
                            for (index, offset) in region.offsets.iter().enumerate() {
                                let decl = services
                                    .object(index)
                                    .ok_or(Error::Services(services::Error::Identity))?;
                                let at = GuestVa(region.range.start().0 + offset);
                                // Re-check what layout validated, so a resolver
                                // that answers differently now can neither
                                // write past the region nor index out of range.
                                let changed = Error::Services(services::Error::Layout);
                                match decl.init {
                                    services::ObjectInit::Bytes(bytes)
                                        if decl.size > 0
                                            && bytes.len() as u64 == decl.size
                                            && offset
                                                .checked_add(decl.size)
                                                .is_some_and(|end| end <= region.range.len()) =>
                                    {
                                        memory.write_exact(at, bytes)?
                                    }
                                    services::ObjectInit::Pointer { target, offset }
                                        if decl.size == 8 =>
                                    {
                                        let value = region
                                            .offsets
                                            .get(target)
                                            .and_then(|t| region.range.start().0.checked_add(*t))
                                            .and_then(|t| t.checked_add(offset))
                                            .filter(|v| {
                                                *v < region.range.start().0 + region.range.len()
                                            })
                                            .ok_or(changed)?;
                                        memory.write_exact(at, &value.to_le_bytes())?
                                    }
                                    _ => return Err(changed),
                                }
                            }
                            Some(ObjectStorage {
                                range: region.range,
                                backing,
                                mapping,
                            })
                        }
                    };
                    // Every old word is sampled before any relocation write. The
                    // original patch capacity includes all TLS records as well.
                    for patch in &tls_patches {
                        phase.borrow_mut()("tls-resolve")?;
                        let mut old = [0; 8];
                        memory.read_exact(patch.address, &mut old)?;
                        let value = adapter
                            .value(tls::Request {
                                kind: patch.kind,
                                current_module: patch.current_module,
                                defining_module: patch.defining_module,
                                symbol_offset: patch.symbol_offset,
                                addend: patch.addend,
                                old_word: u64::from_le_bytes(old),
                            })
                            .map_err(Error::Tls)?;
                        patches.push(patches::Patch {
                            address: patch.address,
                            bytes: value.to_le_bytes(),
                        });
                    }
                    for patch in &patches {
                        phase.borrow_mut()("relocate")?;
                        memory.write_exact(patch.address(), patch.bytes())?;
                    }
                    for template in &mut templates {
                        phase.borrow_mut()("tls-snapshot")?;
                        if !template.bytes.is_empty() {
                            memory.read_exact(template.address, &mut template.bytes)?;
                        }
                    }
                    for (owner, protection) in segments.iter().zip(&protections) {
                        phase.borrow_mut()("relro-protect")?;
                        if *protection != Protection::ReadWrite {
                            memory.protect(owner.mapping, *protection)?;
                        }
                    }
                    let stats = memory.stats()?;
                    let extra = usize::from(objects.is_some());
                    if segments.len() != pieces.len()
                        || stats.mappings != usage.mappings
                        || stats.mapped_view_bytes != usage.mapped_view_bytes
                        || stats.logical_bytes != expected.logical_bytes + usage.object_bytes
                        || stats.rounded_backing_bytes
                            != expected.rounded_backing_bytes + object_backing
                        || stats.backings != expected.mappings + extra
                        || stats.pending_allocations != 0
                        || stats.pending_mappings != 0
                        || stats.pending_publications != 0
                    {
                        return Err(Error::Storage(super::Error::Layout));
                    }
                    Ok(objects)
                },
            )
            .map_err(|e| BuildError {
                cause: e.cause,
                cleanup: e.cleanup,
            })?;
        Ok(DiagnosticLinkedImage {
            storage,
            usage,
            adapter,
            templates,
            bindings,
            attributes,
            services,
            service_layout,
            service_range,
            service_tokens,
            objects,
            object_offsets: region.map(|r| r.offsets).unwrap_or_default(),
            object_tokens,
            deferred_range,
            deferred_rows,
        })
    }
}

#[cfg(test)]
mod deferred;
#[cfg(test)]
mod growth;
#[cfg(test)]
mod objects;
#[cfg(test)]
mod oracle;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod weak;
