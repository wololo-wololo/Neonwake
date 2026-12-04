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
//! [`Executor::execute_presenting`]). Anything this slice does not execute
//! is refused with the command's index: draws, waits that are not already
//! satisfied, descriptors produced by GPU work that has not run, images,
//! samplers and device-address accesses.

use crate::schedule::{
    Binding, Error as ScheduleError, GuestGroups, GuestLaunch, MAX_BINDINGS, MAX_BYTES,
    MAX_OPERATIONS, Operation, Scheduler, Status, Token,
};
use nw_gpu::builder::Flip;
use nw_gpu::decode::{Compare, Decoded, Groups, Op};
use nw_gpu::ordered::{ComputeLaunch, LaunchError, Ordered};
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Memory};
use nw_shader::module_cache::{self, Lowering, ModuleCache};
use nw_shader::ssa::Stage;
use nw_shader::ssa::SystemValue;
use nw_shader::translate::{FloatMode, InitialExec, InputValue, TranslateOptions};
use nw_shader::wave::{self, DeviceWaves};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
}

/// What a completed submission did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// One per scheduler batch, in order; each was published before the
    /// next was admitted.
    pub tokens: Vec<Token>,
    pub dispatches: usize,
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
    /// The index of a binding of exactly `range`, adding one if no bound
    /// range overlaps it. O(log b) for b bindings.
    fn bind(
        &mut self,
        memory: &Memory,
        range: ByteRange,
        write: bool,
    ) -> Result<Bound, nw_memory::Error> {
        let (start, end) = (range.start().0, range.start().0 + range.len());
        if let Some((&s, &(e, index))) = self.ranges.range(..=start).next_back()
            && e > start
        {
            if s == start && e == end {
                self.bindings[index].write |= write;
                return Ok(Bound::Index(index));
            }
            return Ok(Bound::Flush);
        }
        if self.ranges.range(start..end).next().is_some() {
            return Ok(Bound::Flush);
        }
        let len = usize::try_from(range.len()).unwrap_or(usize::MAX);
        if self.bindings.len() == MAX_BINDINGS || self.bytes.saturating_add(len) > MAX_BYTES {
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
        self.operations.len() == MAX_OPERATIONS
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
    /// For C commands, V register values, B bindings per batch and O
    /// operations: O(V log V + C log V + C log B) host work, O(log M + B)
    /// for each code range and descriptor word checked against the batch's
    /// writes (M mappings, B <= `MAX_BINDINGS`), plus each
    /// program's compilation on a module-cache miss, each batch's
    /// scheduler admission and each flip's `present`.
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
                return Err(Error::Unsupported {
                    command,
                    what: "draw",
                });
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
    /// of them cannot join it. Bindings added by a failed attempt are
    /// removed before the flush.
    fn bind_ranges(
        &mut self,
        scheduler: &mut Scheduler,
        batch: &mut Batch,
        command: usize,
        ranges: &[(ByteRange, bool)],
        report: &mut Report,
    ) -> Result<Vec<usize>, Error> {
        for attempt in 0..2 {
            let mark = batch.bindings.len();
            let mut indices = Vec::with_capacity(ranges.len());
            for &(range, write) in ranges {
                match batch
                    .bind(scheduler.memory(), range, write)
                    .map_err(|error| Error::Memory { command, error })?
                {
                    Bound::Index(i) => indices.push(i),
                    Bound::Flush => break,
                }
            }
            if indices.len() == ranges.len() {
                return Ok(indices);
            }
            batch.truncate(mark);
            if attempt == 0 {
                self.flush(scheduler, batch, command, report)?;
            }
        }
        Err(Error::Unsupported {
            command,
            what: "overlapping or oversized ranges within one command",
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
        let memory_error = |error| Error::Memory { command, error };
        let code = scheduler
            .memory()
            .resolve(ByteRange::new(launch.shader, 4).map_err(memory_error)?)
            .map_err(memory_error)?;
        let end = code.range().start().0 + code.range().len();
        let len = (end - launch.shader.0).min(MAX_PROGRAM_BYTES) & !3;
        let code_range = ByteRange::new(launch.shader, len).map_err(memory_error)?;
        // Code an earlier command of this batch writes, through any alias,
        // is read after that command publishes.
        if batch
            .outputs_overlap(scheduler.memory(), code, code_range)
            .map_err(memory_error)?
        {
            self.flush(scheduler, batch, command, report)?;
        }
        let lowered = self
            .cache
            .module(
                scheduler.memory(),
                code,
                code_range,
                &options(&launch, wave_size, threads),
                Lowering::Compute {
                    local_size: launch.threads,
                    lds_bytes: launch.lds_bytes,
                    wave: lowering,
                },
            )
            .map_err(|error| Error::Module { command, error })?;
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
            let materialized =
                nw_shader::memory::materialize_with(&lowered.plan, launch.user_data(), &read);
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
        let interface = lowered.module.interface();
        if resources.buffers.len() != interface.buffers as usize {
            return Err(unsupported("candidate buffers"));
        }
        let mut ranges = Vec::with_capacity(resources.buffers.len() + 1);
        for v in &resources.buffers {
            let range = buffer_range(v.as_slice()).ok_or(unsupported("empty buffer"))?;
            ranges.push((range, true));
        }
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
        let indices = self.bind_ranges(scheduler, batch, command, &ranges, report)?;
        let bases: Vec<u64> = ranges[..resources.buffers.len()]
            .iter()
            .map(|(r, _)| r.start().0)
            .collect();
        let control = crate::guest::control(
            interface,
            launch.user_data(),
            &resources.flattened_resource_table,
            &bases,
        )
        .map_err(|_| unsupported("control words"))?;
        let groups = match launch.groups {
            Groups::Direct(g) => GuestGroups::Direct(g),
            Groups::Indirect(_) => GuestGroups::Indirect(indices[resources.buffers.len()]),
        };
        batch.operations.push(Operation::Guest {
            launch: batch.launches.len(),
        });
        batch.launches.push(GuestLaunch {
            module: lowered,
            control,
            buffers: indices[..resources.buffers.len()].to_vec(),
            groups,
        });
        Ok(())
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
