//! Executes one decoded guest submission, in command order, on the
//! scheduler's queue against canonical guest memory (#142).
//!
//! Each command is taken with the authority it had when the command
//! processor reached it: register state from [`nw_gpu::ordered::Ordered`],
//! code and descriptors read from canonical memory only once every earlier
//! command that could write them has been published. Commands are grouped
//! into scheduler batches; within a batch the scheduler derives barriers
//! from each operation's accesses, and batches publish in order before the
//! next is admitted. A builder flip ([`nw_gpu::builder`]) runs once every
//! earlier command has published, through the caller's display (see
//! [`Executor::execute_presenting`]). A draw runs in the modelled shape of
//! [`nw_gpu::graphics`] (`docs/GPU_SCHEDULING.md`, Guest draws). Anything
//! this slice does not execute is refused with the command's index: other
//! draws, waits that are not already satisfied, descriptors produced by GPU
//! work that has not run, images, samplers and device-address accesses.

use crate::schedule::{
    Binding, DrawWork, Error as ScheduleError, GuestDraw, GuestGroups, GuestLaunch, GuestMesh,
    GuestStage, MAX_BINDINGS, MAX_BYTES, MAX_OPERATIONS, Operation, OperationCost, Scheduler,
    Status, Token, canonical_bytes, draw_work, operation_cost,
};
use nw_gpu::builder::Flip;
use nw_gpu::decode::{Compare, Decoded, Draw, Groups, IndexType, Op};
use nw_gpu::graphics::GraphicsLaunch;
use nw_gpu::ngg::NggStage;
use nw_gpu::ngg::subgroup::{DrawInput, Former, IndexSource, SubgroupError, subgroups};
use nw_gpu::ordered::{ComputeLaunch, LaunchError, Ordered};
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Memory};
use nw_shader::mesh::{self, LaunchLayout, MeshLowering};
use nw_shader::module_cache::{self, Lowering, ModuleCache};
use nw_shader::ssa::Stage;
use nw_shader::ssa::SystemValue;
use nw_shader::translate::{
    FloatMode, InitialExec, InputValue, PassthroughLaunch, TranslateOptions,
};
use nw_shader::wave::{self, DeviceWaves};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// Code bytes captured for a program whose length only its decode finds:
/// the compiler's 16,384-instruction budget, cut at the end of its mapping.
pub const MAX_PROGRAM_BYTES: u64 = 64 * 1024;
/// Largest group count per axis every Vulkan device accepts.
pub const MAX_GROUPS: u32 = 65_535;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The command's launch registers are missing or unmodelled.
    Launch { command: usize, error: LaunchError },
    /// The device cannot run the guest wave and workgroup.
    Wave { command: usize },
    Module {
        command: usize,
        error: module_cache::Error,
    },
    /// The program's resources are outside what this slice binds.
    Resources { command: usize, what: &'static str },
    /// The command is not executed by this slice.
    Unsupported { command: usize, what: &'static str },
    /// A wait whose condition is false once all earlier work published:
    /// nothing on this queue can make it true.
    WaitUnsatisfied { command: usize },
    Memory {
        command: usize,
        error: nw_memory::Error,
    },
    /// Admission, execution or publication failed for the batch that holds
    /// the commands from `command` on: every command before `command` was
    /// published, and none from it on. A GPU-detected refusal
    /// ([`ScheduleError::GuestStatus`], [`ScheduleError::GuestGroups`])
    /// cancels the whole batch, so `command` can precede the refused one.
    Schedule {
        command: usize,
        error: ScheduleError,
    },
    /// The batch that holds the commands from `command` on was not published
    /// in time. It may still publish; the next [`Executor::execute`] waits
    /// for it before reading memory.
    Timeout { command: usize },
    /// The display refused the flip at `command`; every earlier command was
    /// published.
    Flip {
        command: usize,
        error: Box<crate::provider::Error>,
    },
    /// The device cannot run the mesh module of the draw at `command`
    /// (#88): the first constraint of [`crate::mesh::check`] it fails on
    /// its queried profile. Nothing from `command` on was admitted.
    Mesh {
        command: usize,
        rejection: crate::mesh::Rejection,
    },
}

/// One draw a guest draw becomes: its geometry module, and the launch
/// records for a mesh module.
type Run = (std::sync::Arc<module_cache::Lowered>, Option<GuestMesh>);

/// Keep one canonical program generation while lowering a draw's mesh variants.
/// The caller resolves the code and publishes its pending writers first.
fn with_pinned_mesh_code<T>(
    memory: &Memory,
    code: Mapping,
    command: usize,
    lower: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    let _pin = memory
        .try_lease_read(code)
        .map_err(|error| Error::Memory { command, error })?;
    lower()
}

/// The name of what subgroup formation refuses.
fn subgroup_refusal(error: SubgroupError) -> &'static str {
    match error {
        SubgroupError::Stage { field, .. } => field,
        SubgroupError::Input(_) => "NGG input primitive type",
        SubgroupError::OutputMismatch { .. } => "VGT_GS_OUT_PRIM_TYPE",
        SubgroupError::PrimitiveDoesNotFit { .. } => "NGG subgroup limits",
        SubgroupError::IndexBufferTooSmall { .. } => "index buffer",
    }
}

/// What a completed submission did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// One per scheduler batch, in order; each was published before the
    /// next was admitted.
    pub tokens: Vec<Token>,
    pub dispatches: usize,
    /// Draws executed, including those with no vertices or instances.
    pub draws: usize,
    /// Mesh draws recorded for full NGG programs (#88): one per run of
    /// subgroups with the same wave count.
    pub mesh_draws: usize,
    /// Commands executed as buffer writes, copies or fills.
    pub transfers: usize,
    /// Command indices of interrupting releases, each reported only after
    /// its write (if any) and all earlier work were published.
    pub interrupts: Vec<usize>,
    /// Command indices of flips, each performed after all earlier work was
    /// published.
    pub flips: Vec<usize>,
}

/// Executes decoded submissions on one scheduler. Keeps the module cache
/// between submissions; the cache is subordinate to canonical memory (a
/// code write invalidates it) and to each batch, which retains its modules
/// until it retires.
pub struct Executor {
    cache: ModuleCache,
    waves: DeviceWaves,
    timeout: Duration,
}

/// The bytes a batch fills before a command whose bindings would exceed
/// them starts a new batch (the admission limit before display-sized draw
/// targets), so commands within it batch as before. A command that needs
/// more, such as a draw into a 3840x2160 target, starts a new batch, up
/// to [`MAX_BYTES`]. Later commands may reuse already-bound ranges; adding
/// another range beyond this batching threshold starts the next batch.
const BATCH_BYTES: usize = 8 * 1024 * 1024;

/// The binding set, operations and side tables of the batch being built.
#[derive(Default)]
struct Batch {
    /// The first command with an operation in this batch.
    first: Option<usize>,
    bindings: Vec<Binding>,
    /// Each binding's canonical bytes, in binding order.
    canonical: Vec<Canonical>,
    /// Bound ranges by start: (end, binding index).
    ranges: BTreeMap<u64, (u64, usize)>,
    bytes: usize,
    operations: Vec<Operation>,
    launches: Vec<GuestLaunch>,
    writes: Vec<Vec<u32>>,
    draws: Vec<GuestDraw>,
    draw_work: DrawWork,
    interrupts: Vec<usize>,
}

enum Bound {
    Index(usize),
    /// Partially overlaps a range of the batch, or the batch is full.
    Flush,
}

/// A guest range's canonical identity: its backing and its byte range in
/// that backing. Two guest addresses alias exactly when these overlap.
#[derive(Clone, Copy)]
struct Canonical {
    backing: BackingId,
    start: u64,
    end: u64,
}

impl Canonical {
    /// The canonical bytes of `range`, which lies inside `mapping`. Takes
    /// and drops a nonblocking read lease, the only way to learn the
    /// backing. O(log M) for M mappings.
    fn of(memory: &Memory, mapping: Mapping, range: ByteRange) -> Result<Self, nw_memory::Error> {
        let lease = memory.try_lease_read(mapping)?;
        let (backing, _) = lease.backing_version()?;
        let start = lease.backing_offset() as u64 + (range.start().0 - mapping.range().start().0);
        Ok(Self {
            backing,
            start,
            end: start + range.len(),
        })
    }

    fn overlaps(self, other: Self) -> bool {
        self.backing == other.backing && self.start < other.end && other.start < self.end
    }
}

impl Batch {
    /// Check provisional writes without changing accepted binding intent.
    /// Canonical windows include holes and all aliases of a writable backing.
    /// O(B log B + O + R) time, O(B) metadata; B <= 64, O <= 256.
    /// R counts stage references, which may repeat the same binding.
    fn fits_budget(
        &self,
        indices: &[usize],
        ranges: &[(ByteRange, bool)],
        incoming: OperationCost,
        available: usize,
    ) -> Result<bool, ScheduleError> {
        if self.bindings.len() > MAX_BINDINGS {
            return Err(ScheduleError::Capacity);
        }
        let mut writes = [false; MAX_BINDINGS];
        for (write, binding) in writes.iter_mut().zip(&self.bindings) {
            *write = binding.write;
        }
        for (&index, &(_, write)) in indices.iter().zip(ranges) {
            *writes.get_mut(index).ok_or(ScheduleError::Invalid)? |= write;
        }
        let (raw, input, output) = canonical_bytes(
            self.canonical
                .iter()
                .zip(writes)
                .map(|(range, write)| (range.backing, range.start, range.end, write)),
        )?;
        let cost = operation_cost(&self.operations, &self.launches, &self.draws, None)?
            .checked_add(incoming)?;
        // prepare also caps both the raw binding sum and canonical windows
        // before any payload allocation, even when aliases reduce input size.
        Ok(raw <= MAX_BYTES
            && input <= MAX_BYTES
            && raw <= available / 3
            && input <= available / 3
            && cost.bytes(input, output)? <= available)
    }

    /// The index of a binding of exactly `range`, adding one if no bound
    /// range overlaps it. `mark` is the number of bindings the batch held
    /// before the current command: new ranges join a nonempty batch only
    /// within [`BATCH_BYTES`]; exact existing ranges may be reused. A command
    /// starting a batch may bind up to [`MAX_BYTES`].
    /// O(log b) for b bindings.
    fn bind(
        &mut self,
        memory: &Memory,
        range: ByteRange,
        write: bool,
        mark: usize,
    ) -> Result<Bound, nw_memory::Error> {
        let (start, end) = (range.start().0, range.start().0 + range.len());
        if let Some((&s, &(e, index))) = self.ranges.range(..=start).next_back()
            && e > start
        {
            if s == start && e == end {
                // Existing intent changes only after every range of the
                // incoming command has been admitted by bind_ranges.
                return Ok(Bound::Index(index));
            }
            return Ok(Bound::Flush);
        }
        if self.ranges.range(start..end).next().is_some() {
            return Ok(Bound::Flush);
        }
        let len = usize::try_from(range.len()).unwrap_or(usize::MAX);
        let total = self.bytes.saturating_add(len);
        if self.bindings.len() == MAX_BINDINGS
            || total > MAX_BYTES
            || (mark > 0 && total > BATCH_BYTES)
        {
            return Ok(Bound::Flush);
        }
        let mapping = memory.resolve(range)?;
        self.canonical.push(Canonical::of(memory, mapping, range)?);
        self.ranges.insert(start, (end, self.bindings.len()));
        self.bytes += len;
        self.bindings.push(Binding {
            mapping,
            range,
            write,
        });
        Ok(Bound::Index(self.bindings.len() - 1))
    }

    /// Whether an output of this batch writes bytes of `range`, inside
    /// `mapping`, through any alias: compared by backing, not by guest
    /// address. O(log M + b) for b <= `MAX_BINDINGS` bindings.
    fn outputs_overlap(
        &self,
        memory: &Memory,
        mapping: Mapping,
        range: ByteRange,
    ) -> Result<bool, nw_memory::Error> {
        if !self.bindings.iter().any(|b| b.write) {
            return Ok(false);
        }
        let query = Canonical::of(memory, mapping, range)?;
        Ok(self
            .bindings
            .iter()
            .zip(&self.canonical)
            .any(|(b, &c)| b.write && c.overlaps(query)))
    }

    /// Removes the bindings from index `len` on.
    fn truncate(&mut self, len: usize) {
        self.canonical.truncate(len);
        for binding in self.bindings.drain(len..) {
            self.ranges.remove(&binding.range.start().0);
            self.bytes -= binding.range.len() as usize;
        }
    }

    fn is_full(&self) -> bool {
        self.operations.len() >= MAX_OPERATIONS
    }
}

/// Byte range of a word-aligned guest V#: its base and records times its
/// stride (or records bytes without one), rounded up to a word.
fn buffer_range(v: &[u32]) -> Option<ByteRange> {
    let base = u64::from(v[0]) | u64::from(v[1] & 0xFFFF) << 32;
    let stride = u64::from(v[1] >> 16 & 0x3FFF);
    let bytes = u64::from(v[2]) * stride.max(1);
    ByteRange::new(GuestVa(base), bytes.next_multiple_of(4)).ok()
}

/// A program's guest buffers and the flattened table words it reads.
struct Resources {
    buffers: Vec<ByteRange>,
    table: Vec<u32>,
}

impl Resources {
    /// The control words of `lowered` with these resources bound at their
    /// guest bases.
    fn control(
        &self,
        command: usize,
        lowered: &module_cache::Lowered,
        user_data: &[u32],
    ) -> Result<Vec<u32>, Error> {
        let bases: Vec<u64> = self.buffers.iter().map(|r| r.start().0).collect();
        crate::guest::control(lowered.module.interface(), user_data, &self.table, &bases).map_err(
            |_| Error::Resources {
                command,
                what: "control words",
            },
        )
    }
}

/// Translation options for a draw's pixel program: user data from s0, the
/// primitive mask after it (which only `M0` for interpolation reads, and
/// interpolation does not use), and the enabled launch VGPRs from v0.
fn pixel_options(launch: &GraphicsLaunch) -> TranslateOptions {
    let p = &launch.pixel;
    let wave_size = if p.wave32 { 32 } else { 64 };
    let mut options =
        TranslateOptions::with_user_data(wave_size, Stage::Pixel, u32::from(p.user_sgprs));
    options.sgprs.push((
        p.user_sgprs,
        InputValue::System(SystemValue::Unprovided(u16::from(p.user_sgprs))),
    ));
    let inputs = launch.inputs;
    let values = [
        (inputs.perspective, SystemValue::Barycentric(0)),
        (inputs.perspective, SystemValue::Barycentric(1)),
        (inputs.linear, SystemValue::Barycentric(2)),
        (inputs.linear, SystemValue::Barycentric(3)),
        (inputs.x, SystemValue::FragCoord(0)),
        (inputs.y, SystemValue::FragCoord(1)),
    ];
    options.vgprs = values
        .into_iter()
        .filter(|&(enabled, _)| enabled)
        .zip(0u16..)
        .map(|((_, value), vgpr)| (vgpr, InputValue::System(value)))
        .collect();
    options.shared_vgpr_blocks = Some(p.shared_vgprs);
    options.float_mode = FloatMode::from_rsrc1(p.rsrc1, FloatMode::fp16_overflow_bit(Stage::Pixel));
    options.strict_mode_writes = true;
    options
}

/// Translation options for a launch: user data from s0, then the enabled
/// workgroup-ID SGPRs, thread IDs in v0 up to the launch's count.
fn options(launch: &ComputeLaunch, wave_size: u32, threads: u32) -> TranslateOptions {
    let mut options = TranslateOptions::compute(wave_size, u32::from(launch.user_sgprs));
    let mut sgprs: Vec<(u8, InputValue)> = (0..launch.user_sgprs)
        .map(|i| (i, InputValue::UserData(u32::from(i))))
        .collect();
    let mut next = launch.user_sgprs;
    for (axis, &enabled) in (0u8..).zip(&launch.workgroup_ids) {
        if enabled {
            sgprs.push((next, InputValue::System(SystemValue::WorkgroupId(axis))));
            next += 1;
        }
    }
    options.sgprs = sgprs;
    options.vgprs = (0..u16::from(launch.thread_id_components))
        .map(|a| {
            (
                a,
                InputValue::System(SystemValue::LocalInvocationId(a as u8)),
            )
        })
        .collect();
    options.shared_vgpr_blocks = launch.shared_vgprs;
    options.float_mode =
        FloatMode::from_rsrc1(launch.rsrc1, FloatMode::fp16_overflow_bit(Stage::Compute));
    options.initial_exec = InitialExec::compute(wave_size, threads);
    // The strict compiler boundary refuses unmodelled MODE writes.
    options.strict_mode_writes = true;
    options
}

impl Executor {
    pub fn new(waves: DeviceWaves) -> Self {
        Self {
            cache: ModuleCache::new(),
            waves,
            timeout: Duration::from_secs(10),
        }
    }

    pub fn cache(&self) -> &ModuleCache {
        &self.cache
    }

    /// Executes `decoded` with no display: a flip is refused
    /// ([`Error::Unsupported`]). Otherwise as [`Executor::execute_presenting`].
    pub fn execute(
        &mut self,
        scheduler: &mut Scheduler,
        decoded: &Decoded,
    ) -> Result<Report, Error> {
        self.execute_presenting(scheduler, decoded, |_, command, _| {
            Err(Error::Unsupported {
                command,
                what: "flip without a display",
            })
        })
    }

    /// Executes `decoded` to completion: every command's effect is published
    /// to canonical memory, in order, or the first command that cannot be
    /// executed is refused. Every command before the error's `command` stays
    /// published; nothing from it on runs (see [`Error::Schedule`] for
    /// refusals the GPU detects). Work the scheduler still holds from
    /// earlier is published first, so memory is read after it.
    ///
    /// A flip at command `c` calls `present(memory, c, flip)` once every
    /// earlier command has published and before any later one runs; its
    /// error stops the submission there.
    ///
    /// Register planning costs O(V log V + C log V) for C commands and V
    /// register values. Binding admission costs O(R log B + B log B + O)
    /// per attempt (at most two), for R range references, B <= 64 unique
    /// bindings and O <= 256 existing operations, plus O(log M) per range
    /// resolved among M mappings. Repeated bounded prefix scans can total
    /// O(O squared) within a batch. Code and descriptor hazard checks cost
    /// O(log M + B) each. Subgroup/record formation, compilation on cache
    /// misses, scheduler admission and flip presentation are additional work;
    /// their bounds are documented in `docs/GPU_SCHEDULING.md`.
    pub fn execute_presenting(
        &mut self,
        scheduler: &mut Scheduler,
        decoded: &Decoded,
        mut present: impl FnMut(&Memory, usize, Flip) -> Result<(), Error>,
    ) -> Result<Report, Error> {
        let ordered = Ordered::new(decoded).ok_or(Error::Unsupported {
            command: 0,
            what: "submission size",
        })?;
        self.settle(scheduler, 0, None)?;
        let mut report = Report::default();
        let mut batch = Batch::default();
        for command in 0..decoded.commands.len() {
            if batch.is_full() {
                self.flush(scheduler, &mut batch, command, &mut report)?;
            }
            let result = self.command(
                scheduler,
                &mut batch,
                &ordered,
                command,
                &mut report,
                &mut present,
            );
            // A command adds its operations last, after any flush it causes.
            if !batch.operations.is_empty() {
                batch.first.get_or_insert(command);
            }
            if let Err(error) = result {
                // The command processor stops at the refused command; what
                // it already passed still executes, in order.
                if !matches!(error, Error::Schedule { .. } | Error::Timeout { .. }) {
                    self.flush(scheduler, &mut batch, command, &mut report)?;
                }
                return Err(error);
            }
        }
        self.flush(scheduler, &mut batch, decoded.commands.len(), &mut report)?;
        Ok(report)
    }

    /// Executes or queues command `command`.
    fn command(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        ordered: &Ordered<'_>,
        command: usize,
        report: &mut Report,
        present: &mut impl FnMut(&Memory, usize, Flip) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let decoded = ordered.decoded();
        let entry = &decoded.commands[command];
        match &entry.op {
            Op::SetRegisters { .. } | Op::ClearState => {}
            // Every operation already waits for the earlier accesses it
            // conflicts with, and batches publish in order: these only
            // order and flush caches the host does not have. Every access
            // run here is tracked by canonical backing, aliases included,
            // so an acquire is already one full memory
            // barrier in command order, a superset of its range and cache
            // actions (docs/GPU_SCHEDULING.md).
            Op::Event { .. } | Op::Acquire => {}
            Op::WriteData { dst, values } => {
                let words = decoded.data[values.clone()].to_vec();
                self.write(scheduler, batch, command, *dst, words, report)?;
            }
            Op::Release {
                write, interrupt, ..
            } => {
                if let Some((dst, value)) = *write {
                    // Publication across backings is not atomic: whoever sees
                    // the release value must already see every earlier
                    // output, so those publish first.
                    self.flush(scheduler, batch, command, report)?;
                    let words = if dst.len() == 4 {
                        vec![value as u32]
                    } else {
                        vec![value as u32, (value >> 32) as u32]
                    };
                    self.write(scheduler, batch, command, dst, words, report)?;
                }
                if *interrupt {
                    batch.interrupts.push(command);
                }
            }
            Op::Copy { src, dst } => {
                let i = self.bind_ranges(
                    scheduler,
                    batch,
                    command,
                    &[(*src, false), (*dst, true)],
                    report,
                )?;
                batch.operations.push(Operation::Copy {
                    source: i[0],
                    target: i[1],
                });
                report.transfers += 1;
            }
            Op::Fill { dst, value } => {
                let i = self.bind_ranges(scheduler, batch, command, &[(*dst, true)], report)?;
                batch.operations.push(Operation::Fill {
                    target: i[0],
                    value: *value,
                });
                report.transfers += 1;
            }
            Op::Wait {
                address,
                compare,
                reference,
                mask,
            } => {
                self.flush(scheduler, batch, command, report)?;
                let mut word = [0; 4];
                scheduler
                    .memory()
                    .read_exact(address.start(), &mut word)
                    .map_err(|error| Error::Memory { command, error })?;
                if !satisfied(*compare, u32::from_le_bytes(word) & mask, *reference) {
                    return Err(Error::WaitUnsatisfied { command });
                }
            }
            Op::Dispatch { .. } => {
                self.dispatch(scheduler, batch, ordered, command, report)?;
                report.dispatches += 1;
            }
            Op::Draw(_) => {
                self.draw(scheduler, batch, ordered, command, report)?;
                report.draws += 1;
            }
            Op::Flip(flip) => {
                // The flip shows what every earlier command wrote, so they
                // publish first; no later command runs before it.
                self.flush(scheduler, batch, command, report)?;
                present(scheduler.memory(), command, *flip)?;
                report.flips.push(command);
            }
        }
        Ok(())
    }

    fn write(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        dst: ByteRange,
        words: Vec<u32>,
        report: &mut Report,
    ) -> Result<(), Error> {
        let target = self.bind_ranges(scheduler, batch, command, &[(dst, true)], report)?[0];
        batch.operations.push(Operation::Write {
            target,
            data: batch.writes.len(),
        });
        batch.writes.push(words);
        report.transfers += 1;
        Ok(())
    }

    /// Binds every range in one batch, flushing the batch first when one
    /// of them cannot join it. A failed attempt removes tentative bindings
    /// and never promotes the accepted prefix's existing write intent.
    fn bind_ranges(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        ranges: &[(ByteRange, bool)],
        report: &mut Report,
    ) -> Result<Vec<usize>, Error> {
        self.bind_ranges_cost(
            scheduler,
            batch,
            command,
            ranges,
            OperationCost::default(),
            report,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_ranges_cost(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        ranges: &[(ByteRange, bool)],
        incoming: OperationCost,
        report: &mut Report,
    ) -> Result<Vec<usize>, Error> {
        let mut budget_refusal = false;
        for attempt in 0..2 {
            let mark = batch.bindings.len();
            let mut indices = Vec::with_capacity(ranges.len());
            for &(range, write) in ranges {
                let bound = match batch.bind(scheduler.memory(), range, write, mark) {
                    Ok(bound) => bound,
                    Err(error) => {
                        batch.truncate(mark);
                        return Err(Error::Memory { command, error });
                    }
                };
                match bound {
                    Bound::Index(i) => indices.push(i),
                    Bound::Flush => break,
                }
            }
            if indices.len() == ranges.len() {
                budget_refusal = !batch
                    .fits_budget(&indices, ranges, incoming, scheduler.available_budget())
                    .unwrap_or(false);
                if !budget_refusal {
                    for (&index, &(_, write)) in indices.iter().zip(ranges) {
                        batch.bindings[index].write |= write;
                    }
                    return Ok(indices);
                }
            }
            batch.truncate(mark);
            if attempt == 0 {
                self.flush(scheduler, batch, command, report)?;
            }
        }
        Err(Error::Unsupported {
            command,
            what: if budget_refusal {
                "command byte budget"
            } else {
                "overlapping or oversized ranges within one command"
            },
        })
    }

    fn dispatch(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        ordered: &Ordered<'_>,
        command: usize,
        report: &mut Report,
    ) -> Result<(), Error> {
        let launch = ordered
            .compute_launch(command)
            .map_err(|error| Error::Launch { command, error })?;
        let wave_size = if launch.wave32 { 32 } else { 64 };
        // Each axis is below 2^16, so the product can exceed u32.
        let threads = launch
            .threads
            .iter()
            .try_fold(1u32, |n, &t| n.checked_mul(t))
            .ok_or(Error::Wave { command })?;
        let lowering = wave::select(Stage::Compute, wave_size, threads, &self.waves)
            .map_err(|_| Error::Wave { command })?;
        let lowered = self.module(
            scheduler,
            batch,
            command,
            launch.shader,
            &options(&launch, wave_size, threads),
            Lowering::Compute {
                local_size: launch.threads,
                lds_bytes: launch.lds_bytes,
                wave: lowering,
            },
            report,
        )?;
        let resources = self.resources(
            scheduler,
            batch,
            command,
            &lowered,
            launch.user_data(),
            report,
        )?;
        let buffers = resources.buffers.len();
        let mut ranges: Vec<_> = resources.buffers.iter().map(|&r| (r, true)).collect();
        if let Groups::Indirect(args) = launch.groups {
            ranges.push((args, false));
        } else if let Groups::Direct(groups) = launch.groups
            && groups.iter().any(|&g| g > MAX_GROUPS)
        {
            return Err(Error::Unsupported {
                command,
                what: "group count",
            });
        }
        let control = resources.control(command, &lowered, launch.user_data())?;
        let cost =
            OperationCost::compute(control.len(), matches!(launch.groups, Groups::Indirect(_)))
                .map_err(|_| Error::Unsupported {
                    command,
                    what: "command byte budget",
                })?;
        let indices = self.bind_ranges_cost(scheduler, batch, command, &ranges, cost, report)?;
        let groups = match launch.groups {
            Groups::Direct(g) => GuestGroups::Direct(g),
            Groups::Indirect(_) => GuestGroups::Indirect(indices[buffers]),
        };
        batch.operations.push(Operation::Guest {
            launch: batch.launches.len(),
        });
        batch.launches.push(GuestLaunch {
            module: lowered,
            control,
            buffers: indices[..buffers].to_vec(),
            groups,
        });
        Ok(())
    }

    /// Queues the draw at `command`: both programs translated, their
    /// resources materialized and the draw into the guest's color target
    /// added in command order. A draw with no vertices or instances does
    /// nothing; everything outside the modelled shape is refused.
    fn draw(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        ordered: &Ordered<'_>,
        command: usize,
        report: &mut Report,
    ) -> Result<(), Error> {
        let launch = ordered
            .graphics_launch(command)
            .map_err(|error| Error::Launch { command, error })?;
        let unsupported = |what| Error::Unsupported { command, what };
        let (vertices, instances, indices) = match launch.draw {
            Draw::Auto {
                vertices,
                instances,
            } => (vertices, instances, None),
            Draw::Indexed {
                indices,
                count,
                index,
                instances,
            } => (
                count,
                instances,
                indices.map(|r| (r, index == IndexType::U32)),
            ),
            Draw::Indirect { .. } | Draw::IndexedIndirect { .. } => {
                return Err(unsupported("indirect draw"));
            }
        };
        if vertices == 0 || instances == 0 {
            return Ok(());
        }
        // Whether the guest runs the vertex program for the vertices of an
        // incomplete triangle is not modelled.
        if !vertices.is_multiple_of(3) {
            return Err(unsupported("incomplete triangle"));
        }
        let s = launch.scissor;
        let scissor = if s.is_empty() {
            [0; 4]
        } else {
            [s.x0, s.y0, s.x1 - s.x0, s.y1 - s.y0]
        };
        // This is a command refusal before scheduler admission. Preserve
        // the normal refusal path that publishes commands already queued.
        let area = [scissor[2], scissor[3]];
        let (count, copies) = (u64::from(vertices), u64::from(instances));
        let input_work = DrawWork::new((count * copies, count.div_ceil(3) * copies), area)
            .map_err(|_| unsupported("draw work limit"))?;
        let wave = |wave32| if wave32 { 32 } else { 64 };
        let v = &launch.vertex;
        // A full NGG program runs as mesh draws, one per run of subgroups
        // with the same wave count; the passthrough one as a vertex shader.
        let runs = match &launch.ngg {
            Some(stage) => self.mesh_runs(
                scheduler,
                batch,
                command,
                (&launch, stage),
                (indices, vertices, instances, area),
                report,
            )?,
            None => {
                let mut vertex = TranslateOptions::ngg_passthrough(PassthroughLaunch {
                    wave_size: wave(v.wave32),
                    user_sgprs: u32::from(v.user_sgprs),
                    es_vgpr_comp_cnt: if launch.instance_index { 3 } else { 0 },
                })
                .ok_or(unsupported("vertex user data"))?;
                vertex.shared_vgpr_blocks = Some(v.shared_vgprs);
                vertex.float_mode =
                    FloatMode::from_rsrc1(v.rsrc1, FloatMode::fp16_overflow_bit(Stage::Vertex));
                vertex.strict_mode_writes = true;
                let vertex = self.module(
                    scheduler,
                    batch,
                    command,
                    v.shader,
                    &vertex,
                    Lowering::Vertex,
                    report,
                )?;
                vec![(vertex, None)]
            }
        };
        let Some(vertex) = runs.first().map(|(module, _)| module.clone()) else {
            return Ok(());
        };
        let p = &launch.pixel;
        let pixel = self.module(
            scheduler,
            batch,
            command,
            p.shader,
            &pixel_options(&launch),
            Lowering::Pixel,
            report,
        )?;
        let (vi, pi) = (vertex.module.interface(), pixel.module.interface());
        let attributes = (1u64 << launch.interpolants) - 1;
        let exports = (1u64 << launch.exports) - 1;
        if pi.targets != 1 {
            return Err(unsupported("pixel exports other than color target 0"));
        }
        if u64::from(pi.params) & !attributes != 0 || pi.params & !vi.params != 0 {
            return Err(unsupported(
                "pixel attribute the vertex program does not export",
            ));
        }
        if u64::from(vi.params) & !exports != 0 {
            return Err(unsupported("vertex param beyond SPI_VS_OUT_CONFIG"));
        }
        let vr = self.resources(scheduler, batch, command, &vertex, v.user_data(), report)?;
        let pr = self.resources(scheduler, batch, command, &pixel, p.user_data(), report)?;
        let memory_error = |error| Error::Memory { command, error };
        let target =
            ByteRange::new(launch.target.base, launch.target.bytes()).map_err(memory_error)?;
        let mut ranges: Vec<_> = vr
            .buffers
            .iter()
            .chain(&pr.buffers)
            .map(|&r| (r, true))
            .collect();
        ranges.push((target, true));
        // A mesh draw's indices were read on the host to form its subgroups.
        let indices = indices.filter(|_| launch.ngg.is_none());
        if let Some((range, _)) = indices {
            ranges.push((range, false));
        }
        if vr.buffers.contains(&target) || pr.buffers.contains(&target) {
            // The host renders and resolves the target separately from the
            // programs' own accesses to it.
            return Err(Error::Resources {
                command,
                what: "color target bound as a program buffer",
            });
        }
        // All fallible preparation for every run precedes binding commit,
        // so refusal cannot change the accepted prefix the caller flushes.
        let runs = runs
            .into_iter()
            .map(|(module, mesh)| {
                let control = vr.control(command, &module, v.user_data())?;
                Ok((module, mesh, control))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let pixel_control = pr.control(command, &pixel, p.user_data())?;
        let command_cost = runs
            .iter()
            .try_fold(OperationCost::default(), |total, (_, mesh, control)| {
                total.checked_add(OperationCost::draw(
                    control.len(),
                    pixel_control.len(),
                    mesh.as_ref().map_or(0, |mesh| mesh.records.len()),
                    scissor,
                )?)
            })
            .map_err(|_| unsupported("command byte budget"))?;
        let command_work =
            runs.iter()
                .try_fold(DrawWork::default(), |total, (module, mesh, _)| {
                    let work = match mesh {
                        Some(mesh) => {
                            let threads = module
                                .module
                                .interface()
                                .mesh
                                .ok_or(unsupported("mesh module"))?
                                .max_threads;
                            DrawWork::new(mesh.work(threads), area)
                                .map_err(|_| unsupported("draw work limit"))?
                        }
                        None => input_work,
                    };
                    total
                        .checked_add(work)
                        .map_err(|_| unsupported("draw work limit"))
                })?;
        // A guest command may expand into several operations. Flush the
        // accepted prefix before either operation slots or aggregate work
        // would overflow; no bindings of the new command are committed yet.
        if runs.len() > MAX_OPERATIONS.saturating_sub(batch.operations.len())
            || batch.draw_work.checked_add(command_work).is_err()
        {
            self.flush(scheduler, batch, command, report)?;
        }
        let bound =
            self.bind_ranges_cost(scheduler, batch, command, &ranges, command_cost, report)?;
        // Binding can only leave this batch unchanged or flush it. Either
        // case has no more work than the preflight just accepted.
        batch.draw_work = batch
            .draw_work
            .checked_add(command_work)
            .expect("binding cannot increase admitted draw work");
        let (stages, rest) = bound.split_at(vr.buffers.len() + pr.buffers.len());
        let (vertex_buffers, pixel_buffers) = stages.split_at(vr.buffers.len());
        let pixel = GuestStage {
            control: pixel_control,
            module: pixel,
            buffers: pixel_buffers.to_vec(),
        };
        let viewport = launch.viewport;
        // Every run's module translates the same program with the same
        // options, so they share its resource plan and buffers; each has its
        // own control words.
        for (module, mesh, control) in runs {
            let vertex = GuestStage {
                control,
                module,
                buffers: vertex_buffers.to_vec(),
            };
            let (vertices, instances) = if mesh.is_some() {
                report.mesh_draws += 1;
                (0, 0)
            } else {
                (vertices, instances)
            };
            batch.operations.push(Operation::GuestDraw {
                draw: batch.draws.len(),
            });
            batch.draws.push(GuestDraw {
                vertex,
                pixel: pixel.clone(),
                target: rest[0],
                width: launch.target.width,
                height: launch.target.height,
                bgra: launch.target.bgra,
                viewport: [viewport.x, viewport.y, viewport.width, viewport.height],
                scissor,
                cull_front: launch.cull_front,
                cull_back: launch.cull_back,
                front_clockwise: launch.front_clockwise,
                vertices,
                instances,
                indices: indices.map(|(_, wide)| (rest[1], wide)),
                mesh,
            });
        }
        Ok(())
    }

    /// The mesh draws of the full NGG program of `launch` (#88): its
    /// subgroups formed by `nw_gpu::ngg::subgroup` from the draw's indices
    /// (read once every earlier writer published) for each instance in
    /// turn, split into runs of consecutive subgroups with the same wave
    /// count, each with the module lowered for that count and its launch
    /// records. Runs keep the guest's subgroup order, and a mesh draw keeps
    /// its workgroups' order, so primitives rasterize in the guest's order.
    /// The device's mesh gate is checked for each module before admission.
    ///
    /// O(n * I) for n indices and I instances, plus O(1) per launch-record
    /// word, which the draw work limit bounds (at most 9 words per thread a
    /// module may run, and `MAX_DRAW_VERTEX_WORK` such threads).
    #[allow(clippy::too_many_arguments)]
    fn mesh_runs(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        (launch, stage): (&GraphicsLaunch, &NggStage),
        (indices, count, instances, area): (Option<(ByteRange, bool)>, u32, u32, [u32; 2]),
        report: &mut Report,
    ) -> Result<Vec<Run>, Error> {
        let unsupported = |what| Error::Unsupported { command, what };
        // A device without mesh shaders is named as such, before the
        // subgroup constraints `select_mesh` checks.
        scheduler
            .mesh_shaders()
            .map_err(|rejection| Error::Mesh { command, rejection })?;
        let former = Former::new(stage).map_err(|error| unsupported(subgroup_refusal(error)))?;
        let lanes = stage.module.wave.lanes();
        let wave = mesh::select_mesh(lanes, &self.waves).map_err(|_| Error::Wave { command })?;
        let bytes = match indices {
            Some((range, wide)) => Some((
                self.published(scheduler, batch, command, range, report)?,
                wide,
            )),
            None => None,
        };
        let source = match &bytes {
            None => IndexSource::Auto,
            Some((bytes, wide)) => IndexSource::Indexed {
                bytes,
                index: if *wide {
                    IndexType::U32
                } else {
                    IndexType::U16
                },
                // `graphics_launch` refused GE_MULTI_PRIM_IB_RESET_EN.
                restart: None,
            },
        };
        let draw = DrawInput {
            source,
            count,
            instances,
        };
        // T_max of the widest module (contract §6).
        const MAX_THREADS: u16 = mesh::MAX_THREADS as u16;
        const _: () = assert!(MAX_THREADS as u32 == mesh::MAX_THREADS);
        // (waves, records) of each run, in draw order.
        let mut runs: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut work = 0u64;
        for instance in 0..instances {
            let formed = subgroups(&former, draw, MAX_THREADS)
                .map_err(|error| unsupported(subgroup_refusal(error)))?;
            for subgroup in formed {
                let waves = subgroup.waves();
                // Each workgroup may output T_max vertices and primitives.
                work += u64::from(waves * lanes);
                draw_work((work, work), area).map_err(|_| unsupported("draw work limit"))?;
                let layout = LaunchLayout {
                    wave_size: lanes,
                    waves,
                };
                if runs.last().is_none_or(|&(w, _)| w != waves) {
                    if runs.len() == MAX_OPERATIONS {
                        return Err(unsupported("mesh run limit"));
                    }
                    runs.push((waves, Vec::new()));
                }
                let (_, records) = runs.last_mut().expect("pushed above");
                layout.record_into(
                    records,
                    subgroup.gs_tg_info(),
                    subgroup.threads(),
                    |w| subgroup.merged_wave_info(w),
                    |t| subgroup.launch_vgprs(t, instance),
                );
            }
        }
        // The launch, float mode and user data come from the stage; the
        // rest as for the passthrough program.
        let mut options = TranslateOptions::ngg(&stage.module);
        options.shared_vgpr_blocks = Some(launch.vertex.shared_vgprs);
        options.strict_mode_writes = true;
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let (code, range) =
            self.published_code(scheduler, batch, command, launch.vertex.shader, report)?;
        let memory = scheduler.memory();
        with_pinned_mesh_code(memory, code, command, || {
            let mut lowered = Vec::with_capacity(runs.len());
            for (waves, records) in runs {
                let module = self
                    .cache
                    .module(
                        memory,
                        code,
                        range,
                        &options,
                        Lowering::Mesh {
                            ngg: stage.module,
                            mesh: MeshLowering { wave, waves },
                        },
                    )
                    .map_err(|error| Error::Module { command, error })?;
                let interface = module.module.interface();
                let (Some(m), Some(requirements)) = (interface.mesh, interface.mesh_requirements())
                else {
                    return Err(unsupported("mesh module"));
                };
                scheduler
                    .mesh_check(&requirements.into())
                    .map_err(|rejection| Error::Mesh { command, rejection })?;
                let words = m.layout.words();
                lowered.push((module, Some(GuestMesh { records, words })));
            }
            Ok(lowered)
        })
    }

    /// The bytes of `range`, read from canonical memory once every earlier
    /// command of the batch that writes them, through any alias, has
    /// published.
    fn published(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        range: ByteRange,
        report: &mut Report,
    ) -> Result<Vec<u8>, Error> {
        let memory_error = |error| Error::Memory { command, error };
        let mapping = scheduler.memory().resolve(range).map_err(memory_error)?;
        if batch
            .outputs_overlap(scheduler.memory(), mapping, range)
            .map_err(memory_error)?
        {
            self.flush(scheduler, batch, command, report)?;
        }
        let mut bytes = vec![0; range.len() as usize];
        scheduler
            .memory()
            .read_exact(range.start(), &mut bytes)
            .map_err(memory_error)?;
        Ok(bytes)
    }

    /// The program at `shader`, translated with `options` and lowered with
    /// `lowering` through the module cache. Its code is read from canonical
    /// memory once every earlier command of the batch that writes it has
    /// published.
    #[allow(clippy::too_many_arguments)]
    fn module(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        shader: GuestVa,
        options: &TranslateOptions,
        lowering: Lowering,
        report: &mut Report,
    ) -> Result<std::sync::Arc<module_cache::Lowered>, Error> {
        let (code, range) = self.published_code(scheduler, batch, command, shader, report)?;
        self.cache
            .module(scheduler.memory(), code, range, options, lowering)
            .map_err(|error| Error::Module { command, error })
    }

    /// Resolve the bounded program window and publish earlier writes to its backing.
    fn published_code(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        shader: GuestVa,
        report: &mut Report,
    ) -> Result<(Mapping, ByteRange), Error> {
        let memory_error = |error| Error::Memory { command, error };
        let code = scheduler
            .memory()
            .resolve(ByteRange::new(shader, 4).map_err(memory_error)?)
            .map_err(memory_error)?;
        let end = code.range().start().0 + code.range().len();
        let len = (end - shader.0).min(MAX_PROGRAM_BYTES) & !3;
        let code_range = ByteRange::new(shader, len).map_err(memory_error)?;
        // Code an earlier command of this batch writes, through any alias,
        // is read after that command publishes.
        if batch
            .outputs_overlap(scheduler.memory(), code, code_range)
            .map_err(memory_error)?
        {
            self.flush(scheduler, batch, command, report)?;
        }
        Ok((code, code_range))
    }

    /// The guest resources `lowered` reads with `user_data`, materialized
    /// from canonical memory once every earlier command of the batch that
    /// writes a descriptor word has published. Refuses resources this slice
    /// does not bind.
    fn resources(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        lowered: &module_cache::Lowered,
        user_data: &[u32],
        report: &mut Report,
    ) -> Result<Resources, Error> {
        let memory_error = |error| Error::Memory { command, error };
        let resources = loop {
            let reads = Mutex::new(Vec::new());
            let memory = scheduler.memory();
            let read = |address: u64| {
                let mut word = [0; 4];
                memory.read_exact(GuestVa(address), &mut word).ok()?;
                reads.lock().ok()?.push(address);
                Some(u32::from_le_bytes(word))
            };
            // Stale pointer words can make materialization fail before it
            // reaches a descriptor. Retain that provisional result until
            // every successful read has been checked for an earlier writer.
            let materialized = nw_shader::memory::materialize_with(&lowered.plan, user_data, &read);
            // A poisoned list would hide which words were read, and so a
            // hazard: refuse rather than assume none.
            let reads = reads.into_inner().map_err(|_| Error::Resources {
                command,
                what: "descriptors",
            })?;
            // Descriptors written by unpublished work of this batch, through
            // any alias, are read again once it has published.
            let mut stale = false;
            if !batch.operations.is_empty() {
                for &a in &reads {
                    let word = ByteRange::new(GuestVa(a), 4).map_err(memory_error)?;
                    let mapping = match memory.resolve(word) {
                        Ok(mapping) => mapping,
                        Err(nw_memory::Error::OutOfBounds) => {
                            // The exact read succeeded, but a word spanning
                            // mappings cannot be compared as one interval.
                            // Publish the prefix before reading it again.
                            stale = true;
                            break;
                        }
                        Err(error) => return Err(memory_error(error)),
                    };
                    if batch
                        .outputs_overlap(memory, mapping, word)
                        .map_err(memory_error)?
                    {
                        stale = true;
                        break;
                    }
                }
            }
            if stale {
                self.flush(scheduler, batch, command, report)?;
                // Flush empties the batch, so the retry has no pending prefix
                // to compare, including when a word spans mappings.
                continue;
            }
            break materialized
                .map_err(|_| Error::Resources {
                    command,
                    what: "descriptors",
                })?
                .0;
        };
        let unsupported = |what| Error::Resources { command, what };
        if !resources.images.is_empty() || !resources.samplers.is_empty() {
            return Err(unsupported("images or samplers"));
        }
        if !resources.device_address_ranges.is_empty() {
            return Err(unsupported("device addresses"));
        }
        if !resources.deferred_table_reads.is_empty() || !resources.bindless_tables.is_empty() {
            return Err(unsupported("deferred or bindless tables"));
        }
        if resources.buffers.len() != lowered.module.interface().buffers as usize {
            return Err(unsupported("candidate buffers"));
        }
        let buffers = resources
            .buffers
            .iter()
            .map(|v| buffer_range(v.as_slice()).ok_or(unsupported("empty buffer")))
            .collect::<Result<_, _>>()?;
        Ok(Resources {
            buffers,
            table: resources.flattened_resource_table,
        })
    }

    /// Admits the batch and waits until it is published. A batch whose
    /// bindings no operation uses yet is dropped without admission.
    fn flush(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        report: &mut Report,
    ) -> Result<(), Error> {
        let taken = std::mem::take(batch);
        if taken.operations.is_empty() {
            report.interrupts.extend(taken.interrupts);
            return Ok(());
        }
        let command = taken.first.unwrap_or(command);
        let token = scheduler
            .submit_guest(
                &taken.bindings,
                &taken.operations,
                taken.launches,
                taken.writes,
                taken.draws,
            )
            .map_err(|error| Error::Schedule { command, error })?;
        self.settle(scheduler, command, Some(token))?;
        report.tokens.push(token);
        report.interrupts.extend(taken.interrupts);
        Ok(())
    }
}

impl Executor {
    /// Polls until `token` is published, or with `None` until the scheduler
    /// holds no batch. Errors name `command` as [`Error::Schedule`] does.
    fn settle(
        &self,
        scheduler: &mut Scheduler,
        command: usize,
        token: Option<Token>,
    ) -> Result<(), Error> {
        let schedule = |error| Error::Schedule { command, error };
        let deadline = Instant::now() + self.timeout;
        loop {
            let stats = scheduler.poll().map_err(schedule)?;
            let done = match token {
                Some(token) => scheduler.status(token).map_err(schedule)? == Status::CpuVisible,
                None => stats.live_batches == 0,
            };
            if done {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(Error::Timeout { command });
            }
            std::thread::yield_now();
        }
    }
}

fn satisfied(compare: Compare, value: u32, reference: u32) -> bool {
    match compare {
        Compare::Always => true,
        Compare::Less => value < reference,
        Compare::LessEqual => value <= reference,
        Compare::Equal => value == reference,
        Compare::NotEqual => value != reference,
        Compare::GreaterEqual => value >= reference,
        Compare::Greater => value > reference,
    }
}
