//! Bounded canonical-memory admission and single-queue completion ownership.
//! No Vulkan calls or unsafe code: the private driver owns that boundary.
#![forbid(unsafe_code)]

use nw_memory::{BackingId, ByteRange, Completion, CpuLease, Mapping, Memory, Publication};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

mod cost;
#[cfg(test)]
use cost::draw_image_bytes;
use cost::include_draw_extent;
pub(crate) use cost::{OperationCost, canonical_bytes, operation_cost};

#[cfg(test)]
pub(crate) mod tests;

/// Device admission follows the bounded operation list, just like scratch
/// geometry and work admission. Unused draw records require no device feature.
fn referenced_mesh(operations: &[Operation], draws: &[GuestDraw]) -> Result<bool, Error> {
    if operations.len() > MAX_OPERATIONS {
        return Err(Error::Capacity);
    }
    let mut mesh = false;
    for &operation in operations {
        if let Operation::GuestDraw { draw } = operation {
            mesh |= draws.get(draw).ok_or(Error::Invalid)?.mesh.is_some();
        }
    }
    Ok(mesh)
}

pub const MAX_BINDINGS: usize = 64;
pub const MAX_OPERATIONS: usize = 256;
/// Summed binding bytes of one admission: room for a 3840x2160 8-bit
/// color target (31.6 MiB) with its programs' buffers, below the
/// 2^27-byte minimum `maxStorageBufferRange`.
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
/// Logical vertex-index items per batch, independent of binding-byte capacity.
const MAX_DRAW_VERTEX_WORK: u64 = 2_097_152;
/// Logical triangle/scissor pixel work per batch, before coverage or culling.
const MAX_DRAW_RASTER_WORK: u64 = 64 * 1024 * 1024;
/// Summed binding bytes of a residency walk's admission.
const WALK_BYTES: usize = 8 * 1024 * 1024;
/// The largest logical byte budget a scheduler accepts.
pub const MAX_BUDGET: usize = 512 * 1024 * 1024;
/// The longest slice a word operation transforms: 65535 groups of 256
/// bytes, the minimum `maxComputeWorkGroupCount`.
const MAX_WORD_BYTES: usize = 65_535 * 256;
/// Walk outcomes kept for `status`; older ones are forgotten (`StaleToken`).
pub const MAX_WALK_OUTCOMES: usize = 1024;
static EPOCH: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidGuestAddress,
    GuestPermission,
    GuestAlignment,
    TraversalLimit,
    /// A walk needed more than its 32-entry stack.
    TraversalDepth,
    NoHit,
    Memory(nw_memory::Error),
    Vulkan(crate::Error),
    Capacity,
    Invalid,
    Unsupported,
    StaleToken,
    Shutdown,
    Timeout,
    DeviceLost,
    CompletionUnknown,
    Publication,
    /// A guest program's [`nw_shader::spirv::status`] bits were not zero:
    /// it did not run as the guest requires. Its batch is cancelled
    /// unpublished; the scheduler and memory stay usable.
    GuestStatus(u32),
    /// A guest indirect dispatch asked for more groups than the host runs
    /// on an axis. Its batch is cancelled unpublished.
    GuestGroups,
    /// The device cannot run a mesh draw's module (#88): the first mesh
    /// constraint it fails, from its queried profile.
    Mesh(crate::mesh::Rejection),
}
impl Error {
    /// Whether this is a walk's own result rather than a failure of the run:
    /// no leaf matched, or the walk reached its step or stack cap. Invalid
    /// addresses, permissions and alignment stay fatal, because they are
    /// unbacked guest accesses.
    fn is_walk_outcome(self) -> bool {
        matches!(
            self,
            Self::NoHit
                | Self::TraversalLimit
                | Self::TraversalDepth
                | Self::GuestStatus(_)
                | Self::GuestGroups
        )
    }
}
impl From<nw_memory::Error> for Error {
    fn from(value: nw_memory::Error) -> Self {
        Self::Memory(value)
    }
}
impl From<crate::Error> for Error {
    fn from(value: crate::Error) -> Self {
        match value {
            crate::Error::Vulkan(ash::vk::Result::ERROR_DEVICE_LOST) => Self::DeviceLost,
            crate::Error::CompletionUnknown => Self::CompletionUnknown,
            value => Self::Vulkan(value),
        }
    }
}

/// A checked guest interval. Read/write means GPU output is published here.
#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub mapping: Mapping,
    pub range: ByteRange,
    pub write: bool,
}

/// Deliberately bounded authored operations. Unknown guest shaders/pointers are
/// not accepted by this API. Every index names a binding in the same submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// Authored first-access consumer; only admitted by submit_first_access.
    Walk {
        root: u64,
        selector: u32,
        max_steps: u32,
        output: usize,
    },
    Fill {
        target: usize,
        value: u32,
    },
    Word {
        words: usize,
        op: WordOp,
    },
    Transform {
        words: usize,
    },
    Copy {
        source: usize,
        target: usize,
    },
    Draw {
        vertices: usize,
        target: usize,
        arguments: Option<usize>,
    },
    DispatchIndirect {
        words: usize,
        arguments: usize,
    },
    /// A translated guest compute program: `launch` indexes the
    /// submission's [`GuestLaunch`]es. Only admitted by `submit_guest`.
    Guest {
        launch: usize,
    },
    /// Writes the words of the submission's `data`th write list to binding
    /// `target`, whose length they fill exactly.
    Write {
        target: usize,
        data: usize,
    },
    /// A translated guest draw: `draw` indexes the submission's
    /// [`GuestDraw`]s. Only admitted by `submit_guest`.
    GuestDraw {
        draw: usize,
    },
}

/// One guest program launch. Its module stays retained by the batch until
/// the batch retires, whatever the caller's cache does meanwhile.
#[derive(Clone, Debug)]
pub struct GuestLaunch {
    pub module: std::sync::Arc<nw_shader::module_cache::Lowered>,
    /// The module's control words ([`nw_shader::spirv::Interface`]).
    pub control: Vec<u32>,
    /// The binding of each of the module's buffers, in order.
    pub buffers: Vec<usize>,
    pub groups: GuestGroups,
}

/// One stage of a guest draw: its module, control words and the binding of
/// each of its buffers, in order. Every binding must be writable.
#[derive(Clone, Debug)]
pub struct GuestStage {
    pub module: std::sync::Arc<nw_shader::module_cache::Lowered>,
    pub control: Vec<u32>,
    pub buffers: Vec<usize>,
}

/// One guest draw of triangle lists into a linear 8-bit RGBA or BGRA
/// target, `width` by `height` pixels with a pitch of `width`, bound
/// writable as `target`. Every pixel the draw covers inside `scissor` is
/// written; the others keep their bytes. Its modules stay retained by the
/// batch until the batch retires.
#[derive(Clone, Debug)]
pub struct GuestDraw {
    pub vertex: GuestStage,
    pub pixel: GuestStage,
    pub target: usize,
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
    /// Vulkan's x, y, width and height (which may be negative).
    pub viewport: [f32; 4],
    /// x, y, width and height, inside the target.
    pub scissor: [u32; 4],
    pub cull_front: bool,
    pub cull_back: bool,
    pub front_clockwise: bool,
    pub vertices: u32,
    pub instances: u32,
    /// The index binding and whether its indices are 32-bit (else 16-bit):
    /// exactly `vertices` of them.
    pub indices: Option<(usize, bool)>,
    /// A mesh draw (#88): `vertex` is a mesh module, run once per launch
    /// record; `vertices`, `instances` and `indices` are unused (0, 0 and
    /// `None`).
    pub mesh: Option<GuestMesh>,
}

/// The launch records of a mesh draw, in workgroup order: record `r` is
/// `records[r * words..(r + 1) * words]`, read by the `r`th workgroup
/// (`nw_shader::mesh::LaunchLayout`, `words` its `words()`).
#[derive(Clone, Debug)]
pub struct GuestMesh {
    pub records: Vec<u32>,
    pub words: u32,
}

impl GuestMesh {
    pub fn workgroups(&self) -> usize {
        self.records.len() / self.words.max(1) as usize
    }

    pub(crate) fn work(&self, max_threads: u32) -> (u64, u64) {
        let items = self.workgroups() as u64 * u64::from(max_threads);
        (items, items)
    }
}

impl GuestDraw {
    /// The draw's vertex-pipeline items and primitives, for the work
    /// bounds ([`draw_work`]): every vertex of every instance and one
    /// primitive per three, or for a mesh draw `T_max` of each per
    /// workgroup (what the module may output).
    pub(crate) fn work(&self) -> (u64, u64) {
        let instances = u64::from(self.instances);
        match &self.mesh {
            None => {
                let vertices = u64::from(self.vertices);
                (vertices * instances, vertices.div_ceil(3) * instances)
            }
            Some(mesh) => {
                let threads = self
                    .vertex
                    .module
                    .module
                    .interface()
                    .mesh
                    .map_or(0, |m| m.max_threads);
                mesh.work(threads)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestGroups {
    Direct([u32; 3]),
    /// A binding of exactly three dwords of group counts, read when the
    /// dispatch executes.
    Indirect(usize),
}

/// The side tables of guest operations.
#[derive(Clone, Debug, Default)]
pub(crate) struct Guest {
    pub launches: Vec<GuestLaunch>,
    pub writes: Vec<Vec<u32>>,
    pub draws: Vec<GuestDraw>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordOp {
    Add(u32),
    Xor(u32),
    Mul(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    FillWrite,
    CopyRead,
    CopyWrite,
    ComputeReadWrite,
    VertexRead,
    IndirectRead,
    ImageCopyWrite,
    UpdateWrite,
    /// Storage reads and writes by vertex and fragment shaders.
    GraphicsReadWrite,
    IndexRead,
    /// Storage reads and writes by mesh and fragment shaders (#88).
    MeshReadWrite,
}
impl Access {
    fn writes(self) -> bool {
        matches!(
            self,
            Self::FillWrite
                | Self::CopyWrite
                | Self::ComputeReadWrite
                | Self::ImageCopyWrite
                | Self::UpdateWrite
                | Self::GraphicsReadWrite
                | Self::MeshReadWrite
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dependency {
    pub group: usize,
    pub before: Access,
    pub after: Access,
}

#[derive(Clone, Copy)]
pub(crate) struct Slice {
    pub group: usize,
    pub offset: usize,
    pub len: usize,
    pub write: bool,
}
impl Slice {
    /// Two valid slices share bytes of the same canonical allocation.
    fn overlaps(self, other: Self) -> bool {
        self.group == other.group
            && self.offset < other.offset + other.len
            && other.offset < self.offset + self.len
    }
}

/// Validated recording description. Only this module constructs or mutates it;
/// drivers receive read-only views after admission and dependency validation.
pub(crate) struct Plan {
    table: Option<crate::residency::AddressTable>,
    inputs: Vec<Vec<u8>>,
    slices: Vec<Slice>,
    operations: Vec<Operation>,
    barriers: Vec<Vec<Dependency>>,
    /// Whether each group publishes output, and so needs readback.
    outputs: Vec<bool>,
    /// Guest launches, draws and register writes the operations refer to.
    guest: Guest,
    /// Shared images cover only validated referenced draws, never unused records.
    draw_extent: Option<[u32; 2]>,
}
impl Plan {
    pub(crate) fn draw_extent(&self) -> Option<[u32; 2]> {
        self.draw_extent
    }
    pub(crate) fn table(&self) -> Option<&crate::residency::AddressTable> {
        self.table.as_ref()
    }
    pub(crate) fn outputs(&self) -> &[bool] {
        &self.outputs
    }
    pub(crate) fn inputs(&self) -> &[Vec<u8>] {
        &self.inputs
    }
    pub(crate) fn slices(&self) -> &[Slice] {
        &self.slices
    }
    pub(crate) fn operations(&self) -> &[Operation] {
        &self.operations
    }
    pub(crate) fn barriers(&self) -> &[Vec<Dependency>] {
        &self.barriers
    }
    pub(crate) fn guest(&self) -> &Guest {
        &self.guest
    }
}

struct Part {
    group: usize,
    offset: usize,
    len: usize,
    /// The output backing and the canonical offset this part publishes to.
    backing: BackingId,
    at: usize,
}
struct Ownership {
    table_lease: Option<nw_memory::MappingSnapshot>,
    publications: Vec<Publication>,
    parts: Vec<Vec<Part>>,
    /// Each output backing and the version its publication will create.
    outputs: Vec<(BackingId, u64)>,
    _leases: Vec<CpuLease>,
}
struct Submitted {
    _table_lease: Option<nw_memory::MappingSnapshot>,
    completions: Vec<Completion>,
    settled: usize,
    parts: Vec<Vec<Part>>,
    outputs: Vec<(BackingId, u64)>,
    _leases: Vec<CpuLease>,
}
impl Ownership {
    fn submit(self) -> Result<Submitted, Error> {
        let mut completions: Vec<Completion> = Vec::new();
        for publication in self.publications {
            match publication.submit() {
                Ok(c) => completions.push(c),
                Err(e) => {
                    // No driver submission has happened yet.
                    for c in &mut completions {
                        c.confirm_cancelled()?;
                    }
                    return Err(e.into());
                }
            }
        }
        Ok(Submitted {
            _table_lease: self.table_lease,
            completions,
            settled: 0,
            parts: self.parts,
            outputs: self.outputs,
            _leases: self._leases,
        })
    }
}
impl Submitted {
    fn cancel(&mut self) -> Result<(), Error> {
        for c in &mut self.completions[self.settled..] {
            c.confirm_cancelled()?;
            self.settled += 1;
        }
        Ok(())
    }
    fn publish(&mut self, bytes: &[Vec<u8>]) -> Result<(), Error> {
        // Validate ALL output extents before changing any backing.
        for parts in &self.parts {
            for p in parts {
                if bytes
                    .get(p.group)
                    .and_then(|b| b.get(p.offset..p.offset + p.len))
                    .is_none()
                {
                    return Err(Error::Publication);
                }
            }
        }
        for (c, parts) in self
            .completions
            .iter_mut()
            .zip(&self.parts)
            .skip(self.settled)
        {
            let slices: Vec<_> = parts
                .iter()
                .map(|p| &bytes[p.group][p.offset..p.offset + p.len])
                .collect();
            c.publish_ranges(&slices)?;
            self.settled += 1;
        }
        Ok(())
    }
}

fn accesses(op: Operation, guest: &Guest) -> Vec<(usize, Access)> {
    match op {
        Operation::Guest { launch } => match guest.launches.get(launch) {
            Some(l) => {
                let mut a: Vec<_> = l
                    .buffers
                    .iter()
                    .map(|&b| (b, Access::ComputeReadWrite))
                    .collect();
                if let GuestGroups::Indirect(i) = l.groups {
                    a.push((i, Access::IndirectRead));
                }
                a
            }
            // `validate_operations` rejects it.
            None => Vec::new(),
        },
        Operation::Write { target, .. } => vec![(target, Access::UpdateWrite)],
        Operation::GuestDraw { draw } => match guest.draws.get(draw) {
            Some(d) => {
                let access = if d.mesh.is_some() {
                    Access::MeshReadWrite
                } else {
                    Access::GraphicsReadWrite
                };
                let mut a: Vec<_> = d
                    .vertex
                    .buffers
                    .iter()
                    .chain(&d.pixel.buffers)
                    .map(|&b| (b, access))
                    .collect();
                // `resolve.comp` writes the target.
                a.push((d.target, Access::ComputeReadWrite));
                if let Some((i, _)) = d.indices {
                    a.push((i, Access::IndexRead));
                }
                a
            }
            // `validate_operations` rejects it.
            None => Vec::new(),
        },
        Operation::Walk { output, .. } => vec![(output, Access::ComputeReadWrite)],
        Operation::Fill { target, .. } => vec![(target, Access::FillWrite)],
        Operation::Word { words, .. } => vec![(words, Access::ComputeReadWrite)],
        Operation::Transform { words } => vec![(words, Access::ComputeReadWrite)],
        Operation::Copy { source, target } => {
            vec![(source, Access::CopyRead), (target, Access::CopyWrite)]
        }
        Operation::Draw {
            vertices,
            target,
            arguments,
        } => {
            let mut a = vec![
                (vertices, Access::VertexRead),
                (target, Access::ImageCopyWrite),
            ];
            if let Some(i) = arguments {
                a.push((i, Access::IndirectRead));
            }
            a
        }
        Operation::DispatchIndirect { words, arguments } => vec![
            (words, Access::ComputeReadWrite),
            (arguments, Access::IndirectRead),
        ],
    }
}

/// Conservative per-backing hazards; remember every read since the last write.
/// A single last-read record is insufficient when different consumers read it.
#[cfg(test)]
pub(crate) fn dependencies(
    slices: &[Slice],
    operations: &[Operation],
    groups: usize,
) -> Result<Vec<Vec<Dependency>>, Error> {
    dependencies_with(slices, operations, &Guest::default(), groups)
}

/// [`dependencies`] for validated operations that may include guest
/// launches. Per backing, each distinct access contributes at most one
/// dependency to each distinct preceding access. O(G + O + A log(1 + G))
/// for G groups, O operations and A binding accesses, with a fixed set
/// of access kinds per group and operation.
pub(crate) fn dependencies_with(
    slices: &[Slice],
    operations: &[Operation],
    guest: &Guest,
    groups: usize,
) -> Result<Vec<Vec<Dependency>>, Error> {
    let mut previous = vec![vec![Access::CopyWrite]; groups];
    let mut result = Vec::with_capacity(operations.len());
    for &op in operations {
        let mut current: BTreeMap<usize, Vec<Access>> = BTreeMap::new();
        for (index, access) in accesses(op, guest) {
            let s = slices.get(index).ok_or(Error::Invalid)?;
            if access.writes() && !s.write {
                return Err(Error::Invalid);
            }
            let group = current.entry(s.group).or_default();
            if !group.contains(&access) {
                group.push(access);
            }
        }
        let mut barriers = Vec::new();
        for (group, accesses) in current {
            for &after in &accesses {
                for &before in &previous[group] {
                    if before.writes() || after.writes() {
                        barriers.push(Dependency {
                            group,
                            before,
                            after,
                        });
                    }
                }
            }
            if accesses.iter().any(|a| a.writes()) {
                previous[group] = accesses;
            } else {
                for a in accesses {
                    if !previous[group].contains(&a) {
                        previous[group].push(a);
                    }
                }
            }
        }
        result.push(barriers);
    }
    Ok(result)
}

fn prepare(
    memory: &Memory,
    bindings: &[Binding],
    operations: &[Operation],
    guest: Guest,
    budget: usize,
) -> Result<(Plan, Ownership, usize), Error> {
    if bindings.is_empty()
        || bindings.len() > MAX_BINDINGS
        || operations.is_empty()
        || operations.len() > MAX_OPERATIONS
    {
        return Err(Error::Capacity);
    }
    validate_draw_work(operations, &guest)?;
    let mut groups: BTreeMap<BackingId, Vec<(usize, CpuLease, usize, u64)>> = BTreeMap::new();
    let mut sum = 0usize;
    for (i, b) in bindings.iter().enumerate() {
        let len = usize::try_from(b.range.len()).map_err(|_| Error::Capacity)?;
        sum = sum
            .checked_add(len)
            .filter(|n| *n <= MAX_BYTES && *n <= budget)
            .ok_or(Error::Capacity)?;
        if b.range.start().0 % 4 != 0 || len % 4 != 0 {
            return Err(Error::Invalid);
        }
        let lease = memory.try_lease_read(b.mapping)?;
        let (id, version) = lease.backing_version()?;
        let relative = b
            .range
            .start()
            .0
            .checked_sub(b.mapping.range().start().0)
            .ok_or(Error::Invalid)?;
        if relative
            .checked_add(b.range.len())
            .is_none_or(|end| end > b.mapping.range().len())
        {
            return Err(Error::Invalid);
        }
        let offset = lease
            .backing_offset()
            .checked_add(relative as usize)
            .ok_or(Error::Capacity)?;
        groups
            .entry(id)
            .or_default()
            .push((i, lease, offset, version));
    }
    let mut plan = Plan {
        table: None,
        inputs: Vec::new(),
        outputs: Vec::new(),
        slices: vec![
            Slice {
                group: 0,
                offset: 0,
                len: 0,
                write: false
            };
            bindings.len()
        ],
        operations: operations.to_vec(),
        barriers: Vec::new(),
        guest,
        draw_extent: None,
    };
    let mut ownership = Ownership {
        table_lease: None,
        publications: Vec::new(),
        parts: Vec::new(),
        outputs: Vec::new(),
        _leases: Vec::new(),
    };
    let mut total = 0usize;
    for (id, mut entries) in groups {
        entries.sort_by_key(|e| e.2);
        let start = entries[0].2;
        let end = entries
            .iter()
            .map(|e| e.2 + bindings[e.0].range.len() as usize)
            .max()
            .ok_or(Error::Invalid)?;
        let size = end - start;
        total = total
            .checked_add(size)
            .filter(|n| *n <= MAX_BYTES && *n <= budget)
            .ok_or(Error::Capacity)?;
        let mut input = vec![0; size];
        let group = plan.inputs.len();
        let version = entries[0].3;
        let mut ranges = Vec::new();
        let mut parts = Vec::new();
        let mut written_end = 0usize;
        for (i, lease, offset, v) in &entries {
            if *v != version {
                return Err(Error::Memory(nw_memory::Error::Conflict));
            }
            let b = bindings[*i];
            let at = *offset;
            let offset = offset - start;
            if offset % 4 != 0 {
                return Err(Error::Unsupported);
            }
            let len = b.range.len() as usize;
            lease.read(b.range.start(), &mut input[offset..offset + len])?;
            plan.slices[*i] = Slice {
                group,
                offset,
                len,
                write: b.write,
            };
            if b.write {
                // Entries are sorted by canonical offset. Publish only the new
                // tail of each write interval, preserving gaps and original
                // GPU slices. Each canonical byte is published exactly once.
                let begin = offset.max(written_end);
                let end = offset + len;
                if begin < end {
                    let range = ByteRange::new(
                        nw_memory::GuestVa(b.range.start().0 + (begin - offset) as u64),
                        (end - begin) as u64,
                    )?;
                    ranges.push((b.mapping, range));
                    parts.push(Part {
                        group,
                        offset: begin,
                        len: end - begin,
                        backing: id,
                        at: at + (begin - offset),
                    });
                }
                written_end = written_end.max(end);
            }
        }
        plan.outputs.push(!ranges.is_empty());
        if ranges.is_empty() {
            ownership._leases.extend(entries.into_iter().map(|e| e.1));
        } else {
            let required: Vec<_> = entries
                .iter()
                .map(|(i, _, _, _)| {
                    let binding = bindings[*i];
                    (
                        binding.mapping,
                        if binding.write {
                            nw_memory::Protection::ReadWrite
                        } else {
                            nw_memory::Protection::Read
                        },
                    )
                })
                .collect();
            drop(entries);
            ownership
                .publications
                .push(memory.begin_publication_ranges_checked(&ranges, version, &required)?);
            ownership.parts.push(parts);
            // A version-checked publication advances its backing exactly once.
            let published = version.checked_add(1).ok_or(Error::Capacity)?;
            ownership.outputs.push((id, published));
        }
        plan.inputs.push(input);
    }
    plan.draw_extent = validate_operations(&plan)?;
    plan.barriers = dependencies_with(&plan.slices, operations, &plan.guest, plan.inputs.len())?;
    Ok((plan, ownership, total))
}

/// Bounds draw work independent of the bytes retained by the batch. One
/// triangle can cover the entire scissor even if other triangles cover it too.
/// `(vertex_work, primitives)` is [`GuestDraw::work`].
pub(crate) fn draw_work(
    (vertex_work, primitives): (u64, u64),
    scissor: [u32; 2],
) -> Result<(u64, u64), Error> {
    let [width, height] = scissor.map(u64::from);
    let raster_work = primitives
        .checked_mul(width * height)
        .ok_or(Error::Capacity)?;
    bounded_draw_work(vertex_work, raster_work)
}

fn bounded_draw_work(vertex_work: u64, raster_work: u64) -> Result<(u64, u64), Error> {
    if vertex_work > MAX_DRAW_VERTEX_WORK || raster_work > MAX_DRAW_RASTER_WORK {
        return Err(Error::Capacity);
    }
    Ok((vertex_work, raster_work))
}

/// Shared admission counters for a command, its builder batch and the
/// scheduler. A counter is committed only after all of that work is admitted.
#[derive(Clone, Copy, Default)]
pub(crate) struct DrawWork {
    vertices: u64,
    raster: u64,
}
impl DrawWork {
    pub(crate) fn new(items: (u64, u64), scissor: [u32; 2]) -> Result<Self, Error> {
        let (vertices, raster) = draw_work(items, scissor)?;
        Ok(Self { vertices, raster })
    }

    pub(crate) fn checked_add(self, other: Self) -> Result<Self, Error> {
        let (vertices, raster) = bounded_draw_work(
            self.vertices
                .checked_add(other.vertices)
                .ok_or(Error::Capacity)?,
            self.raster
                .checked_add(other.raster)
                .ok_or(Error::Capacity)?,
        )?;
        Ok(Self { vertices, raster })
    }
}

fn validate_draw_work(operations: &[Operation], guest: &Guest) -> Result<(), Error> {
    let mut total = DrawWork::default();
    for &op in operations {
        if let Operation::GuestDraw { draw } = op {
            let d = guest.draws.get(draw).ok_or(Error::Invalid)?;
            let [_, _, width, height] = d.scissor;
            total = total.checked_add(DrawWork::new(d.work(), [width, height])?)?;
        }
    }
    Ok(())
}

fn validate_operations(plan: &Plan) -> Result<Option<[u32; 2]>, Error> {
    let mut extent = None;
    for &op in &plan.operations {
        let slice = |i| plan.slices.get(i).copied().ok_or(Error::Invalid);
        match op {
            Operation::Walk {
                max_steps, output, ..
            } => {
                if max_steps == 0 || max_steps > 1024 || slice(output)?.len != 8 {
                    return Err(Error::Invalid);
                }
            }
            Operation::Fill { target, .. } => {
                slice(target)?;
            }
            // One `schedule.comp` group a 256-byte block, at most 65535.
            Operation::Word { words, .. } | Operation::Transform { words } => {
                if slice(words)?.len > MAX_WORD_BYTES {
                    return Err(Error::Unsupported);
                }
            }
            Operation::Copy { source, target } => {
                let (s, t) = (slice(source)?, slice(target)?);
                if s.len != t.len || s.overlaps(t) {
                    return Err(Error::Invalid);
                }
            }
            Operation::Draw {
                vertices,
                target,
                arguments,
            } => {
                if slice(vertices)?.len != 24 || slice(target)?.len != 64 * 64 * 4 {
                    return Err(Error::Unsupported);
                }
                if let Some(i) = arguments
                    && slice(i)?.len != 16
                {
                    return Err(Error::Invalid);
                }
            }
            Operation::DispatchIndirect { words, arguments } => {
                if slice(words)?.len > MAX_WORD_BYTES {
                    return Err(Error::Unsupported);
                }
                if slice(arguments)?.len != 12 {
                    return Err(Error::Invalid);
                }
            }
            Operation::Guest { launch } => {
                let l = plan.guest.launches.get(launch).ok_or(Error::Invalid)?;
                let interface = l.module.module.interface();
                if l.buffers.len() != interface.buffers as usize
                    || l.control.len() != interface.control_words() as usize
                    || interface.stage != nw_shader::ssa::Stage::Compute
                {
                    return Err(Error::Invalid);
                }
                for &b in &l.buffers {
                    if !slice(b)?.write {
                        // A guest program may write any buffer it binds.
                        return Err(Error::Invalid);
                    }
                }
                match l.groups {
                    GuestGroups::Direct(g) if g.iter().any(|&n| n > 65_535) => {
                        return Err(Error::Unsupported);
                    }
                    GuestGroups::Indirect(i) if slice(i)?.len != 12 => {
                        return Err(Error::Invalid);
                    }
                    _ => {}
                }
            }
            Operation::Write { target, data } => {
                let words = plan.guest.writes.get(data).ok_or(Error::Invalid)?;
                if words.is_empty() || words.len() * 4 != slice(target)?.len {
                    return Err(Error::Invalid);
                }
            }
            Operation::GuestDraw { draw } => {
                let d = plan.guest.draws.get(draw).ok_or(Error::Invalid)?;
                validate_draw(d, slice)?;
                // This pass visits at most MAX_OPERATIONS admitted operations.
                // Repeated references share images, but still count as work.
                include_draw_extent(&mut extent, d.scissor)?;
            }
        }
    }
    Ok(extent)
}

/// A draw's stages, target, scissor, viewport and indices are consistent
/// with its bindings. The device's own limits are checked when it records.
fn validate_draw(
    d: &GuestDraw,
    slice: impl Fn(usize) -> Result<Slice, Error>,
) -> Result<(), Error> {
    use nw_shader::ssa::Stage;
    use nw_shader::wave::WaveLowering;
    let (v, p) = (
        d.vertex.module.module.interface(),
        d.pixel.module.module.interface(),
    );
    // A mesh module runs the lowering its device selection chose (`Native`
    // or `Paired`), with records of its own layout.
    let geometry = match &d.mesh {
        None if v.mesh.is_some() => return Err(Error::Invalid),
        None => (Stage::Vertex, WaveLowering::LaneWave),
        Some(mesh) => {
            let layout = v.mesh.ok_or(Error::Invalid)?.layout;
            if mesh.words != layout.words()
                || mesh.records.is_empty()
                || !mesh.records.len().is_multiple_of(mesh.words as usize)
                || d.indices.is_some()
                || d.vertices != 0
                || d.instances != 0
            {
                return Err(Error::Invalid);
            }
            (Stage::Geometry, v.wave_lowering.ok_or(Error::Invalid)?)
        }
    };
    let stages = [
        (&d.vertex, geometry.0, geometry.1),
        (&d.pixel, Stage::Pixel, WaveLowering::QuadWave),
    ];
    // The pipeline's one color attachment, and only attributes the vertex
    // module exports.
    if p.targets != 1 || p.params & !v.params != 0 {
        return Err(Error::Invalid);
    }
    let target = slice(d.target)?;
    let indices = if let Some((i, wide)) = d.indices {
        let indices = slice(i)?;
        let size = if wide { 4 } else { 2 };
        if indices.len as u64 != u64::from(d.vertices) * size {
            return Err(Error::Invalid);
        }
        Some(indices)
    } else {
        None
    };
    for (stage, expected, lowering) in stages {
        let interface = stage.module.module.interface();
        if stage.buffers.len() > nw_shader::resources::ShaderResourceInfo::MAX_BUFFERS
            || interface.stage != expected
            || interface.wave_lowering != Some(lowering)
            || stage.buffers.len() != interface.buffers as usize
            || stage.control.len() != interface.control_words() as usize
        {
            return Err(Error::Invalid);
        }
        for &b in &stage.buffers {
            // A guest program may write any buffer it binds. It cannot
            // feed back into the separate attachment resolve, or race index
            // reads in the same draw, even when the aliases have distinct VAs.
            let buffer = slice(b)?;
            if !buffer.write
                || buffer.overlaps(target)
                || indices.is_some_and(|indices| buffer.overlaps(indices))
            {
                return Err(Error::Invalid);
            }
        }
    }
    let pixels = u64::from(d.width) * u64::from(d.height);
    let bytes = pixels.checked_mul(4).ok_or(Error::Invalid)?;
    let [x, y, w, h] = d.scissor.map(u64::from);
    if !target.write
        || bytes == 0
        || target.len as u64 != bytes
        || x + w > u64::from(d.width)
        || y + h > u64::from(d.height)
        || !d.viewport.iter().all(|v| v.is_finite())
        || d.viewport[2] <= 0.0
        || d.viewport[3] == 0.0
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

pub(crate) enum SubmitError {
    Rejected(Error),
    Unknown(Error),
}
pub(crate) trait Driver {
    type Batch;
    fn prepare(&mut self, plan: &Plan) -> Result<Self::Batch, Error>;
    fn submit(&mut self, batch: &mut Self::Batch, value: u64) -> Result<(), SubmitError>;
    fn completed(&mut self) -> Result<u64, Error>;
    fn readback(&mut self, batch: &mut Self::Batch) -> Result<Vec<Vec<u8>>, Error>;
    fn retire(&mut self, batch: Self::Batch) -> Result<(), Error>;
    fn finish(&mut self) -> Result<(), Error>;
    fn max_difference(&self) -> u64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    epoch: u64,
    value: u64,
}
/// One submission's completed publication, reported to the scheduler's
/// observer after its bytes became CPU-visible and before any later
/// submission publishes. Each output backing appears once, with the canonical
/// version this publication created.
#[derive(Clone, Copy, Debug)]
pub struct Published<'a> {
    pub token: Token,
    pub outputs: &'a [(BackingId, u64)],
    /// The bytes this publication wrote, by canonical backing offset, as
    /// maximal contiguous runs: a range written through several overlapping
    /// or adjacent bindings is one run. They are exactly those bytes at the
    /// listed output version, whatever a CPU writer does to the backing
    /// afterwards.
    pub writes: &'a [Written<'a>],
}
/// Bytes one publication wrote at canonical `offset` of `backing`.
#[derive(Clone, Copy, Debug)]
pub struct Written<'a> {
    pub backing: BackingId,
    pub offset: usize,
    pub bytes: &'a [u8],
}
/// A publication's written bytes as maximal contiguous runs. Parts are
/// disjoint tails in canonical order, so overlapping or adjacent write
/// bindings yield several parts; a part continues the previous run only when
/// it is adjacent both in the staging bytes and in the backing. O(parts).
/// Ownership validated every part's extent before publishing.
fn written<'a>(parts: &[Vec<Part>], bytes: &'a [Vec<u8>]) -> Vec<Written<'a>> {
    // (backing, canonical offset, group, staging offset, length)
    let mut runs: Vec<(BackingId, usize, usize, usize, usize)> = Vec::new();
    for part in parts.iter().flatten() {
        if let Some(run) = runs.last_mut()
            && run.0 == part.backing
            && run.2 == part.group
            && run.3 + run.4 == part.offset
            && run.1 + run.4 == part.at
        {
            run.4 += part.len;
            continue;
        }
        runs.push((part.backing, part.at, part.group, part.offset, part.len));
    }
    runs.into_iter()
        .map(|(backing, offset, group, start, len)| Written {
            backing,
            offset,
            bytes: &bytes[group][start..start + len],
        })
        .collect()
}
/// Called once for each published submission, on every path that publishes:
/// polls, CPU readmission and shutdown.
pub type Observer = Box<dyn FnMut(Published<'_>) + Send>;
/// Called once for each submission cancelled without publishing because of
/// its walk or guest outcome (the errors `status` reports for it), in
/// retirement order: after every earlier publication or cancellation and
/// before any later one. `status` keeps only the last [`MAX_WALK_OUTCOMES`]
/// outcomes; this report is not lost when an outcome is forgotten.
pub type CancellationObserver = Box<dyn FnMut(Token, Error) + Send>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Submitted,
    GpuComplete,
    CpuVisible,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub submitted: u64,
    pub uncertain_submissions: u64,
    pub gpu_complete: u64,
    pub published: u64,
    pub live_batches: usize,
    pub live_bytes: usize,
    pub peak_bytes: usize,
}
struct Pending<B> {
    value: u64,
    bytes: usize,
    batch: B,
    ownership: Submitted,
}

pub(crate) struct Core<D: Driver> {
    driver: D,
    memory: Memory,
    pending: VecDeque<Pending<D::Batch>>,
    epoch: u64,
    stats: Stats,
    published_through: u64,
    capacity: usize,
    budget: usize,
    closing: bool,
    failure: Option<Error>,
    // Walks that ended without a leaf, by token value. Their output was
    // cancelled, not published, and the scheduler stayed usable. At most
    // MAX_WALK_OUTCOMES; tokens at or below `forgotten` report StaleToken.
    rejected: BTreeMap<u64, Error>,
    forgotten: u64,
    observer: Option<Observer>,
    cancellations: Option<CancellationObserver>,
}
impl<D: Driver> Core<D> {
    #[cfg(test)]
    pub(crate) fn driver_mut(&mut self) -> &mut D {
        &mut self.driver
    }
    #[cfg(test)]
    pub(crate) fn stats(&self) -> Stats {
        self.stats
    }
    fn fail(&mut self, error: Error) -> Error {
        self.failure = Some(error);
        self.closing = true;
        let _ = self.memory.shutdown();
        // Completed work may be retired even when its output is invalid. Close
        // guest memory first, so cancellation cannot expose stale RAM as valid.
        // Later/unknown device uses remain quarantined, never force-completed.
        while self
            .pending
            .front()
            .is_some_and(|p| p.value <= self.stats.gpu_complete)
        {
            if let Some(mut p) = self.pending.pop_front() {
                let _ = p.ownership.cancel();
                let _ = self.driver.retire(p.batch);
                self.stats.live_bytes -= p.bytes;
            }
        }
        self.stats.live_batches = self.pending.len();
        error
    }
    pub fn new(driver: D, memory: Memory, capacity: usize, budget: usize) -> Result<Self, Error> {
        validate_limits(capacity, budget)?;
        let epoch = EPOCH
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Capacity)?;
        Ok(Self {
            driver,
            memory,
            pending: VecDeque::new(),
            epoch,
            stats: Stats::default(),
            published_through: 0,
            capacity,
            budget,
            closing: false,
            failure: None,
            rejected: BTreeMap::new(),
            forgotten: 0,
            observer: None,
            cancellations: None,
        })
    }
    pub fn submit(
        &mut self,
        bindings: &[Binding],
        operations: &[Operation],
    ) -> Result<Token, Error> {
        self.submit_with_snapshot(bindings, operations, None)
    }
    fn submit_with_snapshot(
        &mut self,
        bindings: &[Binding],
        operations: &[Operation],
        snapshot: Option<nw_memory::MappingSnapshot>,
    ) -> Result<Token, Error> {
        self.submit_planned(bindings, operations, snapshot, Guest::default())
    }
    pub(crate) fn submit_planned(
        &mut self,
        bindings: &[Binding],
        operations: &[Operation],
        snapshot: Option<nw_memory::MappingSnapshot>,
        guest: Guest,
    ) -> Result<Token, Error> {
        if bindings.is_empty()
            || bindings.len() > MAX_BINDINGS
            || operations.is_empty()
            || operations.len() > MAX_OPERATIONS
        {
            return Err(Error::Capacity);
        }
        let walks = operations
            .iter()
            .filter(|o| matches!(o, Operation::Walk { .. }))
            .count();
        if (snapshot.is_some() && (walks != 1 || operations.len() != 1))
            || (snapshot.is_none() && walks != 0)
        {
            return Err(Error::Invalid);
        }
        if let Some(e) = self.failure {
            return Err(e);
        }
        if self.closing {
            return Err(Error::Shutdown);
        }
        if self.pending.len() >= self.capacity {
            return Err(Error::Capacity);
        }
        let value = self.stats.submitted.checked_add(1).ok_or(Error::Capacity)?;
        if value - self.stats.gpu_complete > self.driver.max_difference() {
            return Err(Error::Capacity);
        }
        let available = self.budget.saturating_sub(self.stats.live_bytes);
        // A walk keeps its 8 MiB admission bound (`docs/FIRST_ACCESS.md`).
        let limit = if snapshot.is_some() {
            WALK_BYTES
        } else {
            MAX_BYTES
        };
        let (mut plan, mut ownership, bytes) = prepare(
            &self.memory,
            bindings,
            operations,
            guest,
            (available / 3).min(limit),
        )?;
        if let Some(snapshot) = snapshot {
            plan.table = Some(crate::residency::AddressTable::build(
                &snapshot, &plan, bindings,
            )?);
            ownership.table_lease = Some(snapshot);
        }
        // Upload and device representations plus the CPU snapshot of every
        // group, and a device and CPU readback of each output group. This is
        // logical accounting, not an assertion of measured OS/VRAM residency.
        let output: usize = plan
            .inputs
            .iter()
            .zip(&plan.outputs)
            .filter(|(_, output)| **output)
            .map(|(input, _)| input.len())
            .sum();
        let cost = operation_cost(
            operations,
            &plan.guest.launches,
            &plan.guest.draws,
            plan.table.as_ref().map(|table| (bytes, table.words.len())),
        )?;
        let bytes = cost.bytes(bytes, output)?;
        if bytes > self.budget.saturating_sub(self.stats.live_bytes) {
            return Err(Error::Capacity);
        }
        let mut batch = match self.driver.prepare(&plan) {
            Ok(batch) => batch,
            Err(e @ (Error::DeviceLost | Error::Vulkan(crate::Error::Validation))) => {
                return Err(self.fail(e));
            }
            Err(e) => return Err(e),
        };
        let mut ownership = match ownership.submit() {
            Ok(o) => o,
            Err(e) => {
                self.driver.retire(batch).map_err(|e| self.fail(e))?;
                return Err(e);
            }
        };
        match self.driver.submit(&mut batch, value) {
            Err(SubmitError::Rejected(e)) => {
                let cancelled = ownership.cancel();
                self.driver.retire(batch).map_err(|e| self.fail(e))?;
                cancelled.map_err(|e| self.fail(e))?;
                return Err(e);
            }
            Err(SubmitError::Unknown(e)) => {
                self.fail(e);
            }
            Ok(()) => {}
        }
        if self.failure.is_none() {
            self.stats.submitted = value;
        } else {
            self.stats.uncertain_submissions += 1;
        }
        self.stats.live_bytes += bytes;
        self.stats.peak_bytes = self.stats.peak_bytes.max(self.stats.live_bytes);
        self.pending.push_back(Pending {
            value,
            bytes,
            batch,
            ownership,
        });
        self.stats.live_batches = self.pending.len();
        if let Some(e) = self.failure {
            return Err(e);
        }
        Ok(Token {
            epoch: self.epoch,
            value,
        })
    }
    /// Replaces the publication observer and returns the previous one.
    pub fn set_observer(&mut self, observer: Option<Observer>) -> Option<Observer> {
        std::mem::replace(&mut self.observer, observer)
    }
    /// Replaces the cancellation observer and returns the previous one.
    pub fn set_cancellation_observer(
        &mut self,
        observer: Option<CancellationObserver>,
    ) -> Option<CancellationObserver> {
        std::mem::replace(&mut self.cancellations, observer)
    }
    pub fn poll(&mut self) -> Result<Stats, Error> {
        if let Some(e) = self.failure {
            return Err(e);
        }
        let done = match self.driver.completed() {
            Ok(v) => v,
            Err(e) => {
                return Err(self.fail(e));
            }
        };
        if done < self.stats.gpu_complete || done > self.stats.submitted {
            return Err(self.fail(Error::CompletionUnknown));
        }
        self.stats.gpu_complete = done;
        while let Some(p) = self.pending.front_mut() {
            if p.value > done {
                break;
            }
            let result = match self.driver.readback(&mut p.batch) {
                // A walk that found no leaf, or stopped at a traversal cap, is
                // the answer to its query, not a broken run: its output is
                // cancelled unpublished and the scheduler and memory stay usable.
                Err(e) if e.is_walk_outcome() => p.ownership.cancel().map(|()| Err(e)),
                result => result.and_then(|bytes| p.ownership.publish(&bytes).map(|()| Ok(bytes))),
            };
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(e) => return Err(self.fail(e)),
            };
            let p = self.pending.pop_front().ok_or(Error::Invalid)?;
            let retired = self.driver.retire(p.batch);
            self.stats.live_bytes -= p.bytes;
            self.stats.live_batches = self.pending.len();
            retired.map_err(|e| self.fail(e))?;
            match outcome {
                Err(e) => {
                    self.rejected.insert(p.value, e);
                    // Token values only grow, so the oldest outcome goes first:
                    // O(log k) and bounded memory however many walks miss.
                    if self.rejected.len() > MAX_WALK_OUTCOMES
                        && let Some((value, _)) = self.rejected.pop_first()
                    {
                        self.forgotten = value;
                    }
                    // After the outcome is recorded, so `status` answers it
                    // even if the observer unwinds.
                    if let Some(observer) = &mut self.cancellations {
                        let token = Token {
                            epoch: self.epoch,
                            value: p.value,
                        };
                        observer(token, e);
                    }
                }
                Ok(bytes) => {
                    self.stats.published += 1;
                    self.published_through = p.value;
                    // Runs before any later submission publishes. Ownership
                    // validated every part's extent before publishing.
                    if let Some(observer) = &mut self.observer {
                        let writes = written(&p.ownership.parts, &bytes);
                        observer(Published {
                            token: Token {
                                epoch: self.epoch,
                                value: p.value,
                            },
                            outputs: &p.ownership.outputs,
                            writes: &writes,
                        });
                    }
                }
            }
        }
        self.stats.live_batches = self.pending.len();
        Ok(self.stats)
    }
    pub fn status(&self, token: Token) -> Result<Status, Error> {
        if token.epoch != self.epoch || token.value == 0 || token.value > self.stats.submitted {
            return Err(Error::StaleToken);
        }
        if let Some(&e) = self.rejected.get(&token.value) {
            return Err(e);
        }
        if token.value <= self.forgotten {
            // Its outcome may have been evicted; don't claim it was published.
            return Err(Error::StaleToken);
        }
        if token.value <= self.published_through {
            return Ok(Status::CpuVisible);
        }
        if let Some(e) = self.failure {
            return Err(e);
        }
        Ok(if token.value <= self.stats.gpu_complete {
            Status::GpuComplete
        } else {
            Status::Submitted
        })
    }
    /// Fresh health/publication/retirement check, not historical token status.
    /// The caller holds exclusive scheduler access across this observation.
    pub(crate) fn cpu_readmission(
        &mut self,
        memory: &Memory,
        required: &[Token],
    ) -> Result<bool, Error> {
        if !self.memory.same_address_space(memory) {
            return Err(Error::Invalid);
        }
        if self.closing {
            return Err(self.failure.unwrap_or(Error::Shutdown));
        }
        if required.len() > MAX_WALK_OUTCOMES {
            return Err(Error::Capacity);
        }
        self.poll()?;
        for &token in required {
            if self.status(token)? != Status::CpuVisible {
                return Ok(false);
            }
        }
        Ok(self.pending.is_empty())
    }
    pub fn finish(&mut self) -> Result<(), Error> {
        self.closing = true;
        self.poll()?;
        if !self.pending.is_empty() {
            return Err(Error::Timeout);
        }
        if let Err(e) = self.driver.finish() {
            return Err(self.fail(e));
        }
        Ok(())
    }
}

impl<D: Driver> Drop for Core<D> {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            // A dropped scheduler is not a GPU fence. Close admission to guest
            // memory and retain every lease/publication in this terminal epoch.
            // The driver separately retains possibly in-use Vulkan objects.
            let _ = self.memory.shutdown();
            for p in self.pending.drain(..) {
                std::mem::forget(p.ownership);
            }
        }
    }
}

/// Checked atom-aligned range in a wholly mapped allocation. Both staging
/// ownership and cache operations cover this interval, including padding.
pub fn atom_range(offset: u64, len: u64, allocation: u64, atom: u64) -> Result<(u64, u64), Error> {
    if atom == 0 || !atom.is_power_of_two() || len == 0 {
        return Err(Error::Invalid);
    }
    let end = offset
        .checked_add(len)
        .filter(|v| *v <= allocation)
        .ok_or(Error::Invalid)?;
    let start = offset & !(atom - 1);
    let end = end.checked_add(atom - 1).ok_or(Error::Invalid)? & !(atom - 1);
    Ok((start, end.min(allocation) - start))
}

/// Actual Vulkan scheduler; construction requires an explicit discovered device.
pub struct Scheduler {
    core: Core<crate::schedule_driver::Vulkan>,
}
impl Scheduler {
    /// Poll actual completion, publish canonical bytes and retire finished uses.
    /// Return true only for this Memory, a healthy nonterminal scheduler, all
    /// required tokens published and no pending batches. False means pending;
    /// errors never grant CPU ownership. O(completed work + required tokens).
    /// Does not call terminal `finish` or prove presentation retirement.
    pub fn cpu_readmission(&mut self, memory: &Memory, required: &[Token]) -> Result<bool, Error> {
        self.core.cpu_readmission(memory, required)
    }
    pub fn allocation_usage(&self) -> crate::residency::AllocationUsage {
        self.core.driver.allocation_usage()
    }
    /// Conservatively materializes all readable mapped bytes for GPU pointer loads.
    pub fn submit_first_access(
        &mut self,
        required: &[ByteRange],
        walk: crate::residency::Walk,
        output: Binding,
    ) -> Result<Token, Error> {
        let (snapshot, bindings, operation) =
            crate::residency::admit(&self.core.memory, required, walk, output)?;
        self.core
            .submit_with_snapshot(&bindings, &[operation], Some(snapshot))
    }
    /// Batched Vulkan objects, excluding the persistent device/pool/timeline.
    pub fn retained_device_objects(&self) -> usize {
        self.core.driver.retained_objects()
    }
    pub fn noncoherent_host_memory_available(&self) -> bool {
        self.core.driver.noncoherent_available()
    }
    pub fn validation_messages(&self) -> Vec<String> {
        self.core.driver.messages()
    }
    pub fn new(
        memory: Memory,
        device_index: usize,
        capacity: usize,
        budget: usize,
    ) -> Result<Self, Error> {
        validate_limits(capacity, budget)?;
        Ok(Self {
            core: Core::new(
                crate::schedule_driver::Vulkan::new(device_index)?,
                memory,
                capacity,
                budget,
            )?,
        })
    }
    pub fn submit(
        &mut self,
        bindings: &[Binding],
        operations: &[Operation],
    ) -> Result<Token, Error> {
        self.core.submit(bindings, operations)
    }
    /// [`Self::submit`] with guest launches, write lists and draws, which
    /// [`Operation::Guest`], [`Operation::Write`] and
    /// [`Operation::GuestDraw`] index. Every binding a launch or draw stage
    /// names must be writable: a guest program may write any buffer it
    /// binds, and its outputs are published only if its statuses are zero.
    pub fn submit_guest(
        &mut self,
        bindings: &[Binding],
        operations: &[Operation],
        launches: Vec<GuestLaunch>,
        writes: Vec<Vec<u32>>,
        draws: Vec<GuestDraw>,
    ) -> Result<Token, Error> {
        // Barriers name the mesh stage for a mesh draw's bindings before
        // its pipeline is made, so the device must draw mesh shaders.
        if referenced_mesh(operations, &draws)? {
            self.core.driver.mesh_shaders().map_err(Error::Mesh)?;
        }
        let guest = Guest {
            launches,
            writes,
            draws,
        };
        self.core.submit_planned(bindings, operations, None, guest)
    }
    /// The canonical memory this scheduler binds and publishes.
    pub fn memory(&self) -> &Memory {
        &self.core.memory
    }
    /// The device's wave facts, for selecting guest wave lowerings.
    pub fn device_waves(&self) -> nw_shader::wave::DeviceWaves {
        self.core.driver.device_waves()
    }
    /// Whether the device runs a mesh module with `requirements` (#88):
    /// [`crate::mesh::check`] on its queried profile, with `meshShader`
    /// enabled on this scheduler's device. O(1).
    pub fn mesh_check(
        &self,
        requirements: &crate::mesh::Requirements,
    ) -> Result<(), crate::mesh::Rejection> {
        self.core.driver.mesh_check(requirements)
    }
    /// Whether the device draws mesh shaders at all (#88): it has
    /// `VK_EXT_mesh_shader` with `meshShader` enabled. O(1).
    pub fn mesh_shaders(&self) -> Result<(), crate::mesh::Rejection> {
        self.core.driver.mesh_shaders()
    }
    /// Whether the device can present a display buffer of each provider pixel
    /// format, indexed by `format as usize`.
    pub(crate) fn display_formats(&self) -> [bool; crate::provider::PixelFormat::ALL.len()] {
        self.core.driver.display_formats()
    }
    pub fn poll(&mut self) -> Result<Stats, Error> {
        self.core.poll()
    }
    /// Replaces the publication observer and returns the previous one. Every
    /// path that publishes, `poll`, `cpu_readmission` and `finish`, calls it
    /// once for each submission whose outputs it published, in submission
    /// order, between that publication and the next. Consumers that need the
    /// exact bytes a submission produced, such as a guest flip ordered after
    /// it, capture them there.
    pub fn set_observer(&mut self, observer: Option<Observer>) -> Option<Observer> {
        self.core.set_observer(observer)
    }
    /// Replaces the cancellation observer and returns the previous one. Every
    /// path that retires work calls it once for each submission cancelled
    /// without publishing because of its walk or guest outcome, in submission
    /// order with the publications. Unlike `status`, which forgets old
    /// outcomes, it reports every one, so a consumer waiting for a submission
    /// learns that it will never publish however late it looks.
    pub fn set_cancellation_observer(
        &mut self,
        observer: Option<CancellationObserver>,
    ) -> Option<CancellationObserver> {
        self.core.set_cancellation_observer(observer)
    }
    pub fn status(&self, token: Token) -> Result<Status, Error> {
        self.core.status(token)
    }
    pub fn stats(&self) -> Stats {
        self.core.stats
    }
    /// Internal builder admission only; no allocation or ownership is reserved.
    pub(crate) fn available_budget(&self) -> usize {
        self.core.budget.saturating_sub(self.core.stats.live_bytes)
    }
    /// Nonblocking shutdown. Timeout retains every live resource; call again
    /// after progress. Dropping does not publish or manufacture completion.
    pub fn finish(&mut self) -> Result<(), Error> {
        self.core.finish()
    }
}

fn validate_limits(capacity: usize, budget: usize) -> Result<(), Error> {
    if capacity == 0 || capacity > 64 || budget == 0 || budget > MAX_BUDGET {
        Err(Error::Capacity)
    } else {
        Ok(())
    }
}
