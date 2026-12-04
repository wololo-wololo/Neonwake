//! Checked console LOAD projection. This is neither linking nor process startup.
//! Sources stay borrowed and immutable. No file/VA holes are allocated, and no
//! executable host pointer or conversion to the authored fixture loader exists.
use super::{Container, ProgramPayloads, dynamic};
use dynamic::budget::{self, Budget, Reservation};
use nw_memory::{Backend, ByteRange};
use std::{fmt, ops::Range};

mod layout;
pub mod linked;
mod materialize;
mod process;
#[cfg(test)]
mod tests;
pub use materialize::{BuildError, MaterializedSegment, UnlinkedStorageImage};

pub const LAYOUT_PAGE: u64 = 16 << 10;
pub const COPY_CHUNK: usize = 1 << 20;
/// Explicit runtime capacity beyond the separately bounded image profile.
/// Selecting this capacity allocates nothing; the execution owner bounds OS use.
pub const MAX_RUNTIME_HEADROOM: usize = 7 << 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Main,
    Shared,
}
#[derive(Clone, Copy)]
pub struct ModulePlacement {
    pub ordinal: usize,
    pub role: Role,
    pub bias: u64,
}
pub struct ModuleInput<'a> {
    pub bytes: &'a [u8],
    pub placement: ModulePlacement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Source(super::Error),
    Dynamic(dynamic::Error),
    Limit,
    Overflow,
    Profile,
    Layout,
    Entry,
    Placement,
    Descriptor,
    MissingSource,
    Memory(nw_memory::Error),
}
impl From<super::Error> for Error {
    fn from(e: super::Error) -> Self {
        Self::Source(e)
    }
}
impl From<dynamic::Error> for Error {
    fn from(e: dynamic::Error) -> Self {
        Self::Dynamic(e)
    }
}
impl From<nw_memory::Error> for Error {
    fn from(e: nw_memory::Error) -> Self {
        Self::Memory(e)
    }
}

/// Caller limits may lower, but never raise, the initial process profile caps.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub modules: usize,
    pub headers: usize,
    pub inputs: usize,
    pub logical: usize,
    pub mappings: usize,
    pub rounded_backings: usize,
    pub mapped_views: usize,
    pub inspection: dynamic::InspectionLimits,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            modules: 64,
            headers: 8192,
            inputs: 512 << 20,
            logical: 512 << 20,
            mappings: 8192,
            rounded_backings: 1 << 30,
            mapped_views: 1 << 30,
            inspection: dynamic::InspectionLimits::default(),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageCost {
    pub logical_bytes: usize,
    pub initialized_bytes: usize,
    pub zero_bytes: usize,
    pub rounded_backing_bytes: usize,
    pub mapped_view_bytes: usize,
    pub mappings: usize,
    pub copy_chunks: usize,
}
/// Declaration only; host storage has no executable permission.
pub struct Segment {
    pub(super) program: usize,
    pub(super) file: Range<u64>,
    pub(super) range: ByteRange,
    pub(super) flags: u32,
    pub(super) alignment: u64,
}
impl Segment {
    pub fn program_ordinal(&self) -> usize {
        self.program
    }
    pub fn file_range(&self) -> Range<u64> {
        self.file.clone()
    }
    pub fn range(&self) -> ByteRange {
        self.range
    }
    pub fn declared_flags(&self) -> u32 {
        self.flags
    }
    pub fn alignment(&self) -> u64 {
        self.alignment
    }
}
/// Semantics that this byte-storage projection deliberately does not resolve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obligation {
    NativePagePermissions,
    Sections,
    ProgramSemantics(usize),
    MemoryOutsideLoads(usize),
    StackPolicy(usize),
    RelroAfterLink(usize),
}
pub struct Descriptor {
    pub program: usize,
    pub kind: u32,
    pub available: bool,
    pub declared_flags: u32,
    pub declared_memory_bytes: u64,
    /// Biased declaration, not an owner. STACK has no address-range semantics.
    pub memory: Option<Range<u64>>,
}
pub struct SparseModulePlan<'a> {
    source: ProgramPayloads<'a>,
    placement: ModulePlacement,
    segments: Vec<Segment>,
    descriptors: Vec<Descriptor>,
    obligations: Vec<Obligation>,
    pages: Vec<Range<u64>>,
    entry: Option<u64>,
}
impl<'a> SparseModulePlan<'a> {
    /// Validate layout only. Dynamic inspection is a separate process-plan gate.
    pub fn new(source: ProgramPayloads<'a>, placement: ModulePlacement) -> Result<Self, Error> {
        layout::plan(source, placement)
    }
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
    pub fn descriptors(&self) -> &[Descriptor] {
        &self.descriptors
    }
    pub fn obligations(&self) -> &[Obligation] {
        &self.obligations
    }
    pub fn placement(&self) -> ModulePlacement {
        self.placement
    }
    pub fn entry(&self) -> Option<u64> {
        self.entry
    }
    /// Biased, `LAYOUT_PAGE`-rounded address ranges this module owns, including
    /// LOAD padding. Later placements must not intersect them.
    pub fn pages(&self) -> &[Range<u64>] {
        &self.pages
    }
    pub fn reconstruction_status(&self) -> Result<usize, super::Error> {
        self.source.reconstruction_status()
    }
}
pub struct PlannedModule<'a> {
    layout: SparseModulePlan<'a>,
    metadata: dynamic::Metadata,
}
impl PlannedModule<'_> {
    pub fn layout(&self) -> &SparseModulePlan<'_> {
        &self.layout
    }
    /// Metadata remains in original module coordinates; TLS offsets and ABS
    /// values are never blindly rebased.
    pub fn metadata(&self) -> &dynamic::Metadata {
        &self.metadata
    }
}
pub struct SparseProcessPlan<'a> {
    modules: Vec<PlannedModule<'a>>,
    cost: StorageCost,
    backend: Backend,
    memory_capacity: usize,
    logical_limit: usize,
    runtime_headroom: usize,
    /// Logical bytes added for a linked resolver object region; not headroom.
    object_bytes: usize,
    inspection: dynamic::InspectionUsage,
    _workspace: Vec<Reservation>,
}
impl<'a> SparseProcessPlan<'a> {
    /// Checks aggregate input sizes before parsing or retaining any input view.
    /// The caller owns the buffers; this API performs no IO or implicit rereads.
    pub fn new(
        inputs: &[ModuleInput<'a>],
        backend: Backend,
        limits: Limits,
    ) -> Result<Self, Error> {
        process::plan(inputs, backend, limits)
    }
    /// Allow later allocations in the same canonical address space. The default
    /// is zero headroom. Reconfiguration replaces the previous request.
    ///
    /// LOAD bytes plus headroom must fit the original bounded `Limits::logical`.
    /// This O(1) check allocates no backing and reserves no virtual addresses.
    /// Later owners must validate their placement, OS storage costs and cleanup.
    /// It does not discharge any linking, TLS, ABI or execution policy gate.
    pub fn with_memory_headroom(mut self, bytes: usize) -> Result<Self, Error> {
        self.memory_capacity = self
            .cost
            .logical_bytes
            .checked_add(bytes)
            .filter(|&total| total <= self.logical_limit)
            .ok_or(Error::Limit)?;
        self.runtime_headroom = 0;
        Ok(self)
    }
    /// Selects a separate runtime allocation budget, replacing prior headroom.
    /// LOADs and resolver objects still fit the original image logical limit;
    /// at most 7 GiB of extra capacity is admitted, without allocating storage.
    /// The caller must bound runtime placement, OS costs and process lifetime.
    /// O(1); ordinary `with_memory_headroom` retains its image-inclusive ceiling.
    pub fn with_runtime_headroom(mut self, bytes: usize) -> Result<Self, Error> {
        if bytes > MAX_RUNTIME_HEADROOM {
            return Err(Error::Limit);
        }
        self.memory_capacity = self
            .cost
            .logical_bytes
            .checked_add(bytes)
            .ok_or(Error::Overflow)?;
        self.runtime_headroom = bytes;
        Ok(self)
    }
    /// Unallocated logical capacity selected for later owners, not reserved VAs
    /// or currently allocated bytes. Zero unless explicitly configured.
    pub fn memory_headroom(&self) -> usize {
        self.memory_capacity - self.cost.logical_bytes - self.object_bytes
    }
    pub fn modules(&self) -> &[PlannedModule<'a>] {
        &self.modules
    }
    pub fn cost(&self) -> StorageCost {
        self.cost
    }
    pub fn inspection_usage(&self) -> dynamic::InspectionUsage {
        self.inspection
    }
}
macro_rules! redacted {
    ($($t:ty),*) => { $(impl fmt::Debug for $t {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct(stringify!($t)).finish_non_exhaustive()
        }
    })* };
}
redacted!(
    ModulePlacement,
    ModuleInput<'_>,
    Segment,
    Descriptor,
    SparseModulePlan<'_>,
    PlannedModule<'_>,
    SparseProcessPlan<'_>
);

/// Process caps reuse the inspector's checked charge. Each amount is a slice
/// length, header count or sub-2^47 extent and each total stays within its cap,
/// so its overflow case is unreachable and both outcomes are `Limit`.
fn add(value: &mut usize, amount: usize, limit: usize) -> Result<(), Error> {
    budget::charge(value, amount, limit).map_err(|_| Error::Limit)
}
