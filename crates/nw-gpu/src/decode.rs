//! Bounded decode of one guest PM4 submission into ordered commands.
//!
//! The decoder reads the submitted buffer and every indirect buffer it calls or
//! chains to from canonical guest memory, at decode time, and turns a small
//! packet subset into [`Command`]s in the order the command processor would see
//! them. Each command carries the guest ranges it reads or writes.
//!
//! What this does **not** establish:
//! - Decoded is not submitted, and submitted is not GPU-complete. Those states
//!   belong to the scheduler.
//! - Command memory is read once, here. A submission whose commands would be
//!   produced or changed by its own earlier packets is rejected
//!   ([`Reason::GpuProducedCommands`], [`Reason::WritesCommands`],
//!   [`Reason::FetchAfterShaderWork`]) rather than decoded from bytes the GPU
//!   might not see.
//! - Packets whose effect depends on GPU-time memory values (predication,
//!   conditional execution) and every packet outside the subset are rejected
//!   with a reason code, never skipped.
use crate::{Packet, builder, pm4, pm4::op, waves};
mod memory;
mod state;
use memory::CommandMemory;
pub use memory::{MAX_MAPPINGS, MAX_TRANSLATED_SPANS};
use nw_memory::{ByteRange, GuestVa, Memory};
use state::{Kind, Shadow};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    time::{Duration, Instant},
};

/// The submitted buffer may call indirect buffers, which may not call further,
/// matching the command processor's two buffer levels. Chains stay at a level.
pub const MAX_CALL_DEPTH: usize = 1;
/// Dwords fetched across all buffers of one submission (16 MiB).
pub const MAX_SUBMISSION_DWORDS: usize = 4 * 1024 * 1024;
/// Buffers fetched by one submission, including the submitted one.
pub const MAX_BUFFERS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queue {
    Graphics,
    Compute,
}

/// Register spaces written by `SET_*_REG` packets, as dword register offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegSpace {
    Config,
    Sh,
    Context,
    Uconfig,
}

impl RegSpace {
    /// Absolute dword register base and number of registers.
    const fn bounds(self) -> (u32, u32) {
        match self {
            Self::Config => (0x2000, 0x0C00),
            Self::Sh => (0x2C00, 0x0400),
            Self::Context => (0xA000, 0x0400),
            Self::Uconfig => (0xC000, 0x4000),
        }
    }
}

const COMPUTE_REGISTERS: Range<u32> = reg::COMPUTE_NUM_THREAD_X..reg::COMPUTE_PGM_HI + 1;

/// Registers the decoder itself reads, as offsets in their space.
pub mod reg {
    pub const COMPUTE_NUM_THREAD_X: u32 = 0x207;
    pub const COMPUTE_NUM_THREAD_Y: u32 = 0x208;
    pub const COMPUTE_NUM_THREAD_Z: u32 = 0x209;
    pub const COMPUTE_PGM_LO: u32 = 0x20C;
    pub const COMPUTE_PGM_HI: u32 = 0x20D;
}

/// Where a packet came from: an index into [`Decoded::buffers`] and the dword
/// offset of its header in that buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub buffer: usize,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    /// `None` for failures of the submitted buffer itself.
    pub at: Option<Location>,
    pub reason: Reason,
}

/// Strict reason codes. None of them is a partial success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Framing(crate::Error),
    /// A type-3 opcode outside the supported subset.
    UnsupportedOpcode(u32),
    /// A supported opcode with a field value outside the subset.
    UnsupportedField {
        opcode: u32,
        field: &'static str,
    },
    /// Wrong payload length or a reserved value. `NOP` takes any length,
    /// except one carrying a builder flip.
    Malformed {
        opcode: u32,
    },
    /// A graphics-only packet on a compute queue.
    WrongQueue {
        opcode: u32,
    },
    RegisterRange {
        opcode: u32,
    },
    /// A command needs register or packet state that was never set.
    MissingState {
        what: &'static str,
    },
    Memory {
        address: u64,
        error: nw_memory::Error,
    },
    /// Past the end of the address space, or reserved address bits above
    /// bit 47 are set.
    AddressOverflow,
    Misaligned {
        address: u64,
    },
    EmptyBuffer,
    CallDepth,
    /// A chain back to a buffer already chained to at the same call level.
    ChainCycle {
        address: u64,
    },
    /// Over a dword, buffer, mapping or translated-span limit.
    Budget,
    /// A buffer would be fetched from bytes an earlier packet writes.
    GpuProducedCommands {
        address: u64,
    },
    /// A packet writes bytes of a buffer that was already fetched.
    WritesCommands {
        address: u64,
    },
    /// A buffer would be fetched after a dispatch or draw of the same
    /// submission. Shaders may write any memory, so its bytes can't be trusted
    /// until that work has run, and decoding reads them now.
    FetchAfterShaderWork {
        address: u64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decoded {
    /// The guest range of each fetched buffer, in fetch order. Their words are
    /// not kept: commands carry everything decoded from them.
    pub buffers: Vec<ByteRange>,
    pub commands: Vec<Command>,
    /// Register values and `WRITE_DATA` payloads, referenced by range.
    pub data: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub at: Location,
    pub op: Op,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    Always,
    Less,
    LessEqual,
    Equal,
    NotEqual,
    GreaterEqual,
    Greater,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexType {
    U16,
    U32,
    U8,
}

impl IndexType {
    pub(crate) const fn bytes(self) -> u64 {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::U32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Groups {
    Direct([u32; 3]),
    /// Three dwords of group counts.
    Indirect(ByteRange),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draw {
    Auto {
        vertices: u32,
        instances: u32,
    },
    /// `indices` is `None` only when `count` is zero.
    Indexed {
        indices: Option<ByteRange>,
        count: u32,
        index: IndexType,
        instances: u32,
    },
    /// Four dwords: vertex count, instance count, first vertex, first instance.
    Indirect {
        args: ByteRange,
    },
    /// Five dwords of indexed arguments; indices may be read anywhere in the
    /// bound index buffer.
    IndexedIndirect {
        args: ByteRange,
        indices: ByteRange,
        index: IndexType,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    SetRegisters {
        space: RegSpace,
        offset: u32,
        values: Range<usize>,
    },
    /// Context registers return to their defaults. The decoder doesn't read
    /// context registers, so it only passes this on.
    ClearState,
    Dispatch {
        groups: Groups,
        /// Start of the compute program; its length is the compiler's to find.
        shader: GuestVa,
        threads: [u32; 3],
        /// `CS_W32_EN`: the program runs in wave32 rather than wave64.
        wave32: bool,
        /// `COMPUTE_PGM_RSRC3.SHARED_VGPR_CNT`: wave-shared VGPR blocks.
        /// `None` when no earlier packet of the submission wrote the
        /// register: the count is then unknown and must not be taken as 0.
        shared_vgprs: Option<u8>,
    },
    Draw(Draw),
    WriteData {
        dst: ByteRange,
        values: Range<usize>,
    },
    Copy {
        src: ByteRange,
        dst: ByteRange,
    },
    Fill {
        dst: ByteRange,
        value: u32,
    },
    Wait {
        address: ByteRange,
        compare: Compare,
        reference: u32,
        mask: u32,
    },
    /// End-of-pipe release: optionally writes `value` (4 or 8 bytes, the
    /// length of `dst`) and optionally requests an interrupt.
    Release {
        event: u32,
        write: Option<(ByteRange, u64)>,
        /// With data, interrupt after write confirmation; without data, at EOP.
        interrupt: bool,
    },
    Event {
        event: u32,
    },
    /// Cache acquire: one full memory barrier in command order. The
    /// packet's range and cache actions ([`builder::ACQUIRE_CACHE`]) are a
    /// subset of it, so they are not kept.
    Acquire,
    /// A display flip the command-buffer builder wrote
    /// ([`builder`](crate::builder)): it shows what every earlier command
    /// wrote. Graphics queue only.
    Flip(builder::Flip),
}

/// A guest range a command reads or writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub range: ByteRange,
    pub write: bool,
}

impl Op {
    /// The fixed guest ranges this command reads or writes. The compute
    /// program is excluded: only its start is known here.
    pub fn accesses(&self) -> impl Iterator<Item = Access> {
        let read = |range| {
            Some(Access {
                range,
                write: false,
            })
        };
        let write = |range| Some(Access { range, write: true });
        let pair = match *self {
            Self::Dispatch {
                groups: Groups::Indirect(args),
                ..
            } => [read(args), None],
            Self::Draw(Draw::Indexed { indices, .. }) => [indices.and_then(read), None],
            Self::Draw(Draw::Indirect { args }) => [read(args), None],
            Self::Draw(Draw::IndexedIndirect { args, indices, .. }) => [read(args), read(indices)],
            Self::WriteData { dst, .. } | Self::Fill { dst, .. } => [write(dst), None],
            Self::Copy { src, dst } => [read(src), write(dst)],
            Self::Wait { address, .. } => [read(address), None],
            Self::Release {
                write: Some((dst, _)),
                ..
            } => [write(dst), None],
            _ => [None, None],
        };
        pair.into_iter().flatten()
    }
}

/// Decodes the `dwords`-long buffer at `root` on `queue`.
///
/// Cost: O(M + D + (B + W) log M + S log S) time and O(M + D + S) memory,
/// for M mappings, D fetched dwords, B buffers, W writes and S translated
/// mapping spans. M, D, B and S have explicit limits checked before work.
/// Mapping metadata and fetched backing contents stay pinned until return.
/// The returned IR is not a reservation for later execution; its caller must
/// provide submission ordering and execution-time memory ownership separately.
///
/// This is a one-shot [`Decoder`] without a shadow register file or pipeline
/// keys, which it couldn't return. Decoding a stream of submissions with one
/// `Decoder` reuses its buffers instead.
pub fn decode(memory: &Memory, queue: Queue, root: GuestVa, dwords: u32) -> Result<Decoded, Error> {
    let mut decoder = Decoder {
        regs: None,
        ..Decoder::default_parts()
    };
    decoder.decode(memory, queue, root, dwords)?;
    Ok(decoder.out)
}

/// Counters of one [`Decoder::decode`] call, successful or not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Wall time of the call. Every other counter is deterministic.
    pub time: Duration,
    /// Packets framed, including fillers, NOPs and a rejected last packet.
    pub packets: u64,
    pub buffers: u64,
    pub dwords: u64,
    pub draws: u64,
    pub dispatches: u64,
    /// Register values written by `SET_*_REG` packets.
    pub register_writes: u64,
    /// Register groups rehashed for pipeline keys.
    pub groups_rehashed: u64,
    /// Times one of the decoder's reused output, key, word or read buffers
    /// had to grow. Zero once the decoder has seen a submission with at least
    /// as many dwords per call level, packets, register and `WRITE_DATA`
    /// values, draws and dispatches. The call stack, the address-translation
    /// span list and the memory snapshot's per-call bookkeeping aren't
    /// counted; see `docs/GPU_COMMANDS.md`.
    pub buffer_growths: u64,
}

/// The register-state key at a draw or dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipelineKey {
    /// Index of the draw or dispatch in [`Decoded::commands`].
    pub command: usize,
    /// For a draw, a hash of every register except compute SH registers; for
    /// a dispatch, of every register except context and graphics SH
    /// registers. Unwritten registers hash differently from written zeros.
    /// Equal register state gives equal keys; different state gives
    /// different keys up to 64-bit hash collisions.
    pub key: u64,
}

/// Decodes submissions one after another, reusing its buffers, a shadow
/// register file and pipeline keys.
///
/// Each submission starts from empty state, exactly as [`decode`] does: no
/// register, index or instance state carries over from an earlier one.
pub struct Decoder {
    /// `None` only inside one-shot [`decode`], which returns no keys.
    regs: Option<Shadow>,
    /// Words of the buffer at each call level.
    words: [Vec<u32>; MAX_CALL_DEPTH + 1],
    /// Reused read buffer, so fetching doesn't allocate bytes per buffer.
    scratch: Vec<u8>,
    stack: Vec<Frame>,
    out: Decoded,
    keys: Vec<PipelineKey>,
    stats: Stats,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            regs: Some(Shadow::new()),
            ..Self::default_parts()
        }
    }

    fn default_parts() -> Self {
        Self {
            regs: None,
            words: Default::default(),
            scratch: Vec::new(),
            stack: Vec::new(),
            out: Decoded::default(),
            keys: Vec::new(),
            stats: Stats::default(),
        }
    }

    /// Decodes like [`decode`], with the same result. The output stays valid
    /// until the next call.
    ///
    /// Cost: as [`decode`], plus O(1) per register value, and per draw or
    /// dispatch O(members of the register groups written since the last
    /// one). Resetting state costs O(G/64 + members of the groups the previous
    /// submission wrote), for G register groups. Register writes, draws and
    /// dispatches allocate nothing once the buffers have grown to the
    /// submission's size. The buffers keep their largest size: up to about
    /// 48 MiB of read and word buffers after a maximum-size submission, plus
    /// the largest output.
    pub fn decode(
        &mut self,
        memory: &Memory,
        queue: Queue,
        root: GuestVa,
        dwords: u32,
    ) -> Result<&Decoded, Error> {
        let start = Instant::now();
        let result = self.run(memory, queue, root, dwords);
        self.stats.time = start.elapsed();
        if result.is_err() {
            // Keys index commands the caller never receives.
            self.keys.clear();
        }
        result.map(|()| &self.out)
    }

    /// The key at each draw and dispatch of the last decode, in command
    /// order. Empty after a failed decode.
    pub fn pipeline_keys(&self) -> &[PipelineKey] {
        &self.keys
    }

    /// Counters of the last call.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// A register's shadow value at the end of the last decode: `None` if
    /// the submission didn't write it, `CLEAR_STATE` cleared it since, or the
    /// offset is outside the space.
    pub fn register(&self, space: RegSpace, offset: u32) -> Option<u32> {
        let regs = self.regs.as_ref()?;
        (offset < space.bounds().1)
            .then(|| regs.get(space, offset))
            .flatten()
    }

    fn run(
        &mut self,
        memory: &Memory,
        queue: Queue,
        root: GuestVa,
        dwords: u32,
    ) -> Result<(), Error> {
        let Self {
            regs,
            words,
            scratch,
            stack,
            out,
            keys,
            stats,
        } = self;
        out.buffers.clear();
        out.commands.clear();
        out.data.clear();
        keys.clear();
        stack.clear();
        if let Some(regs) = regs {
            regs.reset();
        }
        *stats = Stats::default();
        let memory = CommandMemory::new(memory).map_err(|reason| Error { at: None, reason })?;
        // The pass owns the output, keys and counters while it runs, so the
        // per-packet path reaches them without an extra indirection.
        let mut d = Pass {
            memory,
            queue,
            fetched_dwords: 0,
            shader_work: false,
            scratch,
            state: State::default(),
            regs: regs.as_mut(),
            out: std::mem::take(out),
            keys: std::mem::take(keys),
            stats: Stats::default(),
        };
        let result = d.walk(words, stack, root, dwords);
        *out = d.out;
        *keys = d.keys;
        *stats = d.stats;
        result
    }
}

impl Pass<'_, '_> {
    fn walk(
        &mut self,
        words: &mut [Vec<u32>; MAX_CALL_DEPTH + 1],
        stack: &mut Vec<Frame>,
        root: GuestVa,
        dwords: u32,
    ) -> Result<(), Error> {
        let d = self;
        let buffer = d
            .fetch(root.0, dwords, &mut words[0])
            .map_err(|reason| Error { at: None, reason })?;
        // Explicit stack: guest input never controls recursion.
        stack.push(Frame {
            buffer,
            position: 0,
            chains: BTreeSet::new(),
        });
        while let Some(level) = stack.len().checked_sub(1) {
            let frame = &mut stack[level];
            let current = &words[level];
            if frame.position == current.len() {
                stack.pop();
                continue;
            }
            let at = Location {
                buffer: frame.buffer,
                offset: frame.position,
            };
            let fail = |reason| Error {
                at: Some(at),
                reason,
            };
            let packet =
                crate::packet_at(current, frame.position).map_err(|e| fail(Reason::Framing(e)))?;
            d.stats.packets += 1;
            let next = d.packet(&packet, at).map_err(fail)?;
            frame.position += 1 + packet.payload.len();
            match next {
                Next::Continue => {}
                Next::Call { address, dwords } => {
                    if level == MAX_CALL_DEPTH {
                        return Err(fail(Reason::CallDepth));
                    }
                    let buffer = d
                        .fetch(address, dwords, &mut words[level + 1])
                        .map_err(fail)?;
                    stack.push(Frame {
                        buffer,
                        position: 0,
                        chains: BTreeSet::new(),
                    });
                }
                Next::Chain { address, dwords } => {
                    // A chain never returns, so the rest of this buffer is unused.
                    // Revisiting a target at the same level can only loop until the
                    // budget runs out. Each call starts a new level, so calling one
                    // chained buffer twice is not a cycle.
                    if !frame.chains.insert((address, dwords)) {
                        return Err(fail(Reason::ChainCycle { address }));
                    }
                    frame.buffer = d.fetch(address, dwords, &mut words[level]).map_err(fail)?;
                    frame.position = 0;
                }
            }
        }
        Ok(())
    }
}

struct Frame {
    buffer: usize,
    position: usize,
    /// Chain targets taken at this call level.
    chains: BTreeSet<(u64, u32)>,
}

enum Next {
    Continue,
    Call { address: u64, dwords: u32 },
    Chain { address: u64, dwords: u32 },
}

/// One decode call's state, borrowing the [`Decoder`]'s reused parts.
struct Pass<'d, 'm> {
    memory: CommandMemory<'m>,
    queue: Queue,
    fetched_dwords: usize,
    /// A dispatch or draw has been decoded, so later fetches may see bytes a
    /// shader is yet to write.
    shader_work: bool,
    scratch: &'d mut Vec<u8>,
    state: State,
    /// `None` in one-shot decoding, which keeps no shadow or keys.
    regs: Option<&'d mut Shadow>,
    out: Decoded,
    keys: Vec<PipelineKey>,
    stats: Stats,
}

/// Makes room for `additional` more items, counting a growth when `v` must
/// reallocate. `Vec::reserve` grows by amortized doubling.
fn reserve<T>(v: &mut Vec<T>, additional: usize, growths: &mut u64) {
    if v.capacity() - v.len() < additional {
        *growths += 1;
        v.reserve(additional);
    }
}

impl Pass<'_, '_> {
    /// Fetches a buffer into `words`, replacing its contents, and returns its
    /// index in [`Decoded::buffers`].
    fn fetch(&mut self, address: u64, dwords: u32, words: &mut Vec<u32>) -> Result<usize, Reason> {
        if dwords == 0 {
            return Err(Reason::EmptyBuffer);
        }
        if !address.is_multiple_of(4) {
            return Err(Reason::Misaligned { address });
        }
        let range = range(address, u64::from(dwords) * 4)?;
        let total = self.fetched_dwords + dwords as usize;
        if total > MAX_SUBMISSION_DWORDS || self.out.buffers.len() == MAX_BUFFERS {
            return Err(Reason::Budget);
        }
        if self.shader_work {
            return Err(Reason::FetchAfterShaderWork { address });
        }
        let growths = &mut self.stats.buffer_growths;
        let bytes = &mut *self.scratch;
        let needed = dwords as usize * 4;
        // Keep the initialized high-water mark: equal or smaller reads need
        // no zero-fill pass before the canonical read overwrites the prefix.
        reserve(bytes, needed.saturating_sub(bytes.len()), growths);
        if bytes.len() < needed {
            bytes.resize(needed, 0);
        }
        let bytes = &mut bytes[..needed];
        self.memory.fetch(range, bytes)?;
        words.clear();
        reserve(words, dwords as usize, growths);
        words.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| u32::from_le_bytes(b)),
        );
        self.fetched_dwords = total;
        reserve(&mut self.out.buffers, 1, growths);
        self.out.buffers.push(range);
        self.stats.buffers += 1;
        self.stats.dwords += u64::from(dwords);
        Ok(self.out.buffers.len() - 1)
    }

    /// Records a write by a packet, rejecting writes to fetched commands.
    fn record(&mut self, range: ByteRange) -> Result<(), Reason> {
        self.memory.record(range)
    }

    /// Appends register or `WRITE_DATA` values to [`Decoded::data`].
    fn data(&mut self, values: &[u32]) -> Range<usize> {
        let start = self.out.data.len();
        reserve(
            &mut self.out.data,
            values.len(),
            &mut self.stats.buffer_growths,
        );
        self.out.data.extend_from_slice(values);
        start..self.out.data.len()
    }

    /// Records the pipeline key of the draw or dispatch about to be pushed.
    fn key(&mut self, kind: Kind) {
        let Some(regs) = self.regs.as_deref_mut() else {
            return;
        };
        let (key, rehashed) = regs.key(kind);
        self.stats.groups_rehashed += rehashed;
        reserve(&mut self.keys, 1, &mut self.stats.buffer_growths);
        self.keys.push(PipelineKey {
            command: self.out.commands.len(),
            key,
        });
    }
}

/// Disjoint, merged half-open byte ranges (also used for backing offsets).
#[derive(Default)]
struct Intervals(BTreeMap<u64, u64>);

impl Intervals {
    /// First overlapping address, in O(log n).
    fn overlap(&self, range: ByteRange) -> Option<u64> {
        let (start, end) = bounds(range);
        // Stored ranges are disjoint, so only one can contain `start`;
        // otherwise the first one starting inside the query is the answer.
        if let Some((_, &e)) = self.0.range(..=start).next_back()
            && e > start
        {
            return Some(start);
        }
        self.0.range(start..end).next().map(|(&s, _)| s)
    }
    /// Amortized O(log n): each merged entry is removed once.
    fn insert(&mut self, range: ByteRange) {
        let (mut start, mut end) = bounds(range);
        while let Some((&s, &e)) = self.0.range(..=end).next_back() {
            if e < start {
                break;
            }
            start = start.min(s);
            end = end.max(e);
            self.0.remove(&s);
        }
        self.0.insert(start, end);
    }
}

fn bounds(range: ByteRange) -> (u64, u64) {
    (range.start().0, range.start().0 + range.len())
}

fn range(address: u64, bytes: u64) -> Result<ByteRange, Reason> {
    ByteRange::new(GuestVa(address), bytes).map_err(|_| Reason::AddressOverflow)
}

fn aligned(address: u64, bytes: u64, align: u64) -> Result<ByteRange, Reason> {
    if !address.is_multiple_of(align) {
        return Err(Reason::Misaligned { address });
    }
    range(address, bytes)
}

/// A 48-bit packet address; its high dword's upper 16 bits are reserved.
fn address(lo: u32, hi: u32) -> Result<u64, Reason> {
    if hi > 0xFFFF {
        return Err(Reason::AddressOverflow);
    }
    Ok(u64::from(lo) | u64::from(hi) << 32)
}

/// `COMPUTE_DISPATCH_INITIATOR` bits the subset accepts.
mod initiator {
    pub const COMPUTE_SHADER_EN: u32 = 1;
    pub const FORCE_START_AT_000: u32 = 1 << 2;
    pub const ORDER_MODE: u32 = 1 << 6;
    pub const CS_W32_EN: u32 = 1 << 15;
    pub const SUPPORTED: u32 = COMPUTE_SHADER_EN | FORCE_START_AT_000 | ORDER_MODE | CS_W32_EN;
}

#[derive(Default)]
struct State {
    /// The SH registers the decoder reads, COMPUTE_NUM_THREAD_X through
    /// COMPUTE_PGM_HI. The shadow register file, when kept, holds them too.
    compute: [Option<u32>; COMPUTE_REGISTERS.end as usize - COMPUTE_REGISTERS.start as usize],
    /// `COMPUTE_PGM_RSRC3`, for its shared-VGPR count.
    compute_rsrc3: Option<u32>,
    index_type: Option<IndexType>,
    index_base: Option<u64>,
    index_count: Option<u32>,
    instances: Option<u32>,
    /// SET_BASE indirect argument base, by the header's shader-type bit.
    indirect_base: [Option<u64>; 2],
}

impl State {
    fn register(&self, offset: u32, what: &'static str) -> Result<u32, Reason> {
        self.compute[(offset - COMPUTE_REGISTERS.start) as usize]
            .ok_or(Reason::MissingState { what })
    }

    /// One `COMPUTE_NUM_THREAD_*` value: a full group size of 1 to 65,535
    /// threads, with no partial group.
    fn threads(&self, offset: u32, what: &'static str, opcode: u32) -> Result<u32, Reason> {
        let value = self.register(offset, what)?;
        let field = match value {
            0 => "zero threads",
            0x1_0000.. => "partial thread group",
            _ => return Ok(value),
        };
        Err(Reason::UnsupportedField { opcode, field })
    }
}

impl Pass<'_, '_> {
    fn packet(&mut self, packet: &Packet<'_>, at: Location) -> Result<Next, Reason> {
        if pm4::packet_type(packet.header) == 2 {
            return Ok(Next::Continue);
        }
        let opcode = pm4::opcode(packet.header);
        let p = packet.payload;
        let malformed = Reason::Malformed { opcode };
        let exact = |n: usize| if p.len() == n { Ok(()) } else { Err(malformed) };
        let queue = self.queue;
        let graphics_only = || match queue {
            Queue::Graphics => Ok(()),
            Queue::Compute => Err(Reason::WrongQueue { opcode }),
        };
        let unsupported = |field| Reason::UnsupportedField { opcode, field };
        if packet.header & 1 != 0 {
            return Err(unsupported("predication"));
        }
        if packet.header & 0xFC != 0 {
            return Err(unsupported("header control"));
        }
        let shader_type = (packet.header >> 1 & 1) as usize;
        let state = &mut self.state;
        let op = match opcode {
            // A NOP is skipped unless it carries the builder's flip, which
            // only a draw command buffer holds.
            op::NOP => match builder::Flip::decode(p) {
                None => return Ok(Next::Continue),
                Some(flip) => {
                    graphics_only()?;
                    Op::Flip(flip.ok_or(malformed)?)
                }
            },
            op::CONTEXT_CONTROL => {
                graphics_only()?;
                exact(2)?;
                if p != [0, 0] {
                    return Err(unsupported("context load or shadow control"));
                }
                return Ok(Next::Continue);
            }
            op::PFP_SYNC_ME => {
                // The compute queue has no prefetch parser to synchronize.
                graphics_only()?;
                exact(1)?;
                return Ok(Next::Continue);
            }
            op::SET_CONFIG_REG | op::SET_SH_REG | op::SET_CONTEXT_REG | op::SET_UCONFIG_REG => {
                let space = match opcode {
                    op::SET_CONFIG_REG => RegSpace::Config,
                    op::SET_SH_REG => RegSpace::Sh,
                    op::SET_CONTEXT_REG => {
                        graphics_only()?;
                        RegSpace::Context
                    }
                    _ => RegSpace::Uconfig,
                };
                let (&offset, values) = p.split_first().ok_or(malformed)?;
                if values.is_empty() {
                    return Err(malformed);
                }
                if offset >> 16 != 0 {
                    return Err(unsupported("register index"));
                }
                let (_, size) = space.bounds();
                if offset as usize + values.len() > size as usize {
                    return Err(Reason::RegisterRange { opcode });
                }
                if space == RegSpace::Sh {
                    for (register, &value) in (offset..).zip(values) {
                        if COMPUTE_REGISTERS.contains(&register) {
                            state.compute[(register - COMPUTE_REGISTERS.start) as usize] =
                                Some(value);
                        } else if register == waves::reg::COMPUTE_PGM_RSRC3 {
                            state.compute_rsrc3 = Some(value);
                        }
                    }
                }
                if let Some(regs) = self.regs.as_deref_mut() {
                    for (register, &value) in (offset..).zip(values) {
                        regs.write(space, register, value);
                    }
                }
                self.stats.register_writes += values.len() as u64;
                Op::SetRegisters {
                    space,
                    offset,
                    values: self.data(values),
                }
            }
            op::CLEAR_STATE => {
                graphics_only()?;
                exact(1)?;
                if p[0] != 0 {
                    return Err(unsupported("clear state command"));
                }
                if let Some(regs) = self.regs.as_deref_mut() {
                    regs.clear_context();
                }
                Op::ClearState
            }
            op::INDIRECT_BUFFER => {
                exact(3)?;
                let address = address(p[0], p[1])?;
                if !address.is_multiple_of(4) {
                    return Err(Reason::Misaligned { address });
                }
                // AMD's MEC requires VALID. The graphics PFP reserves the
                // same bit. Neither form changes VMID in this subset.
                let valid = match queue {
                    Queue::Graphics => 0,
                    Queue::Compute => 1 << 23,
                };
                if p[2] & valid != valid {
                    return Err(unsupported("buffer not valid"));
                }
                if p[2] & !(0xF_FFFF | (1 << 20) | valid) != 0 {
                    return Err(unsupported("indirect buffer control"));
                }
                let dwords = p[2] & 0xF_FFFF;
                return Ok(if p[2] >> 20 & 1 != 0 {
                    Next::Chain { address, dwords }
                } else {
                    Next::Call { address, dwords }
                });
            }
            op::SET_BASE => {
                // The compute queue's indirect dispatch carries its address.
                graphics_only()?;
                exact(3)?;
                if p[0] & 0xF != 1 {
                    return Err(unsupported("base index"));
                }
                let base = address(p[1], p[2])?;
                aligned(base, 4, 4)?;
                state.indirect_base[shader_type] = Some(base);
                return Ok(Next::Continue);
            }
            op::DISPATCH_DIRECT | op::DISPATCH_INDIRECT => {
                let (groups, initiator) = match (opcode, queue) {
                    (op::DISPATCH_DIRECT, _) => {
                        exact(4)?;
                        (Groups::Direct([p[0], p[1], p[2]]), p[3])
                    }
                    // Compute queue form: the argument address, then the
                    // initiator.
                    (_, Queue::Compute) => {
                        exact(3)?;
                        let args = aligned(address(p[0], p[1])?, 12, 4)?;
                        (Groups::Indirect(args), p[2])
                    }
                    // Graphics queue form: an offset from SET_BASE.
                    (_, Queue::Graphics) => {
                        exact(2)?;
                        let base = state.indirect_base[shader_type]
                            .ok_or(Reason::MissingState { what: "SET_BASE" })?;
                        let args = base
                            .checked_add(u64::from(p[0]))
                            .ok_or(Reason::AddressOverflow)?;
                        (Groups::Indirect(aligned(args, 12, 4)?), p[1])
                    }
                };
                if initiator & initiator::COMPUTE_SHADER_EN == 0 {
                    return Err(unsupported("compute shader disabled"));
                }
                // Without FORCE_START_AT_000 the groups start at the
                // COMPUTE_START_* registers, which the subset doesn't model.
                if initiator & initiator::FORCE_START_AT_000 == 0 {
                    return Err(unsupported("start offset"));
                }
                if initiator & !initiator::SUPPORTED != 0 {
                    return Err(unsupported("dispatch initiator"));
                }
                let lo = state.register(reg::COMPUTE_PGM_LO, "COMPUTE_PGM_LO")?;
                let hi = state.register(reg::COMPUTE_PGM_HI, "COMPUTE_PGM_HI")?;
                let threads = [
                    state.threads(reg::COMPUTE_NUM_THREAD_X, "COMPUTE_NUM_THREAD_X", opcode)?,
                    state.threads(reg::COMPUTE_NUM_THREAD_Y, "COMPUTE_NUM_THREAD_Y", opcode)?,
                    state.threads(reg::COMPUTE_NUM_THREAD_Z, "COMPUTE_NUM_THREAD_Z", opcode)?,
                ];
                let shared_vgprs = state.compute_rsrc3.and_then(|value| {
                    waves::shared_vgpr_blocks(RegSpace::Sh, waves::reg::COMPUTE_PGM_RSRC3, value)
                });
                self.shader_work = true;
                self.stats.dispatches += 1;
                self.key(Kind::Compute);
                Op::Dispatch {
                    groups,
                    shader: GuestVa(u64::from(hi & 0xFF) << 40 | u64::from(lo) << 8),
                    threads,
                    wave32: initiator & initiator::CS_W32_EN != 0,
                    shared_vgprs,
                }
            }
            op::INDEX_TYPE => {
                graphics_only()?;
                exact(1)?;
                if p[0] & !3 != 0 {
                    return Err(unsupported("index type control"));
                }
                state.index_type = Some(match p[0] & 3 {
                    0 => IndexType::U16,
                    1 => IndexType::U32,
                    2 => IndexType::U8,
                    _ => return Err(malformed),
                });
                return Ok(Next::Continue);
            }
            op::INDEX_BASE => {
                graphics_only()?;
                exact(2)?;
                state.index_base = Some(address(p[0], p[1])?);
                return Ok(Next::Continue);
            }
            op::INDEX_BUFFER_SIZE => {
                graphics_only()?;
                exact(1)?;
                state.index_count = Some(p[0]);
                return Ok(Next::Continue);
            }
            op::NUM_INSTANCES => {
                graphics_only()?;
                exact(1)?;
                state.instances = Some(p[0]);
                return Ok(Next::Continue);
            }
            op::DRAW_INDEX_AUTO
            | op::DRAW_INDEX_2
            | op::DRAW_INDIRECT
            | op::DRAW_INDEX_INDIRECT => {
                graphics_only()?;
                let (draw, initiator, source) = match opcode {
                    op::DRAW_INDEX_AUTO => {
                        exact(2)?;
                        let instances = state.instances.ok_or(Reason::MissingState {
                            what: "NUM_INSTANCES",
                        })?;
                        (
                            Draw::Auto {
                                vertices: p[0],
                                instances,
                            },
                            p[1],
                            2,
                        )
                    }
                    op::DRAW_INDEX_2 => {
                        exact(5)?;
                        let (capacity, base, count) = (p[0], address(p[1], p[2])?, p[3]);
                        if count > capacity {
                            return Err(unsupported("index count beyond buffer size"));
                        }
                        let index = state
                            .index_type
                            .ok_or(Reason::MissingState { what: "INDEX_TYPE" })?;
                        let instances = state.instances.ok_or(Reason::MissingState {
                            what: "NUM_INSTANCES",
                        })?;
                        let indices = match count {
                            0 => None,
                            _ => Some(aligned(
                                base,
                                u64::from(count) * index.bytes(),
                                index.bytes(),
                            )?),
                        };
                        (
                            Draw::Indexed {
                                indices,
                                count,
                                index,
                                instances,
                            },
                            p[4],
                            0,
                        )
                    }
                    _ => {
                        exact(4)?;
                        if p[1] != 0 || p[2] != 0 {
                            return Err(unsupported("indirect draw register locations"));
                        }
                        let base = state.indirect_base[0]
                            .ok_or(Reason::MissingState { what: "SET_BASE" })?;
                        let args = base
                            .checked_add(u64::from(p[0]))
                            .ok_or(Reason::AddressOverflow)?;
                        if opcode == op::DRAW_INDIRECT {
                            (
                                Draw::Indirect {
                                    args: aligned(args, 16, 4)?,
                                },
                                p[3],
                                2,
                            )
                        } else {
                            let index = state
                                .index_type
                                .ok_or(Reason::MissingState { what: "INDEX_TYPE" })?;
                            let base = state
                                .index_base
                                .ok_or(Reason::MissingState { what: "INDEX_BASE" })?;
                            let count = state.index_count.ok_or(Reason::MissingState {
                                what: "INDEX_BUFFER_SIZE",
                            })?;
                            let indices =
                                aligned(base, u64::from(count) * index.bytes(), index.bytes())
                                    .map_err(|e| match e {
                                        // An empty bound index buffer can't serve any draw.
                                        Reason::AddressOverflow if count == 0 => {
                                            Reason::MissingState {
                                                what: "INDEX_BUFFER_SIZE",
                                            }
                                        }
                                        e => e,
                                    })?;
                            (
                                Draw::IndexedIndirect {
                                    args: aligned(args, 20, 4)?,
                                    indices,
                                    index,
                                },
                                p[3],
                                0,
                            )
                        }
                    }
                };
                if initiator & 3 != source {
                    return Err(unsupported("draw source select"));
                }
                if initiator >> 6 & 1 != 0 {
                    return Err(unsupported("opaque draw"));
                }
                if initiator != source {
                    return Err(unsupported("draw initiator"));
                }
                self.shader_work = true;
                self.stats.draws += 1;
                self.key(Kind::Graphics);
                Op::Draw(draw)
            }
            op::WRITE_DATA => {
                if p.len() < 4 {
                    return Err(malformed);
                }
                if p[0] >> 8 & 0xF != 5 {
                    return Err(unsupported("destination"));
                }
                // WR_ONE_ADDR writes every value to the same address.
                if p[0] >> 16 & 1 != 0 {
                    return Err(unsupported("one address"));
                }
                if p[0] != 5 << 8 {
                    return Err(unsupported("write control"));
                }
                let values = &p[3..];
                let dst = aligned(address(p[1], p[2])?, values.len() as u64 * 4, 4)?;
                self.record(dst)?;
                Op::WriteData {
                    dst,
                    values: self.data(values),
                }
            }
            op::WAIT_REG_MEM => {
                exact(6)?;
                if p[0] >> 4 & 3 != 1 {
                    return Err(unsupported("register wait"));
                }
                if p[0] >> 6 & 3 != 0 {
                    return Err(unsupported("operation"));
                }
                if p[0] & !0x17 != 0 || p[5] > 0xFFFF {
                    return Err(unsupported("wait control"));
                }
                let compare = match p[0] & 7 {
                    0 => Compare::Always,
                    1 => Compare::Less,
                    2 => Compare::LessEqual,
                    3 => Compare::Equal,
                    4 => Compare::NotEqual,
                    5 => Compare::GreaterEqual,
                    6 => Compare::Greater,
                    _ => return Err(malformed),
                };
                Op::Wait {
                    address: aligned(address(p[1], p[2])?, 4, 4)?,
                    compare,
                    reference: p[3],
                    mask: p[4],
                }
            }
            op::RELEASE_MEM => {
                exact(7)?;
                // BOTTOM_OF_PIPE_TS, EOP index 5. Other event stages, DMA
                // waits and GCR/cache operations need additional IR semantics.
                const BOTTOM_OF_PIPE_EOP: u32 = 0x28 | 5 << 8;
                if p[0] != BOTTOM_OF_PIPE_EOP {
                    return Err(unsupported("release event or cache control"));
                }
                let data_select = p[1] >> 29;
                if p[1] >> 16 & 3 != 0 {
                    return Err(unsupported("destination"));
                }
                if p[1] & !(7 << 29 | 7 << 24) != 0 || p[6] != 0 {
                    return Err(unsupported("release notification control"));
                }
                // An interrupt without data is immediate at EOP. With data,
                // the sole supported interrupt occurs after write confirmation.
                let interrupt = match (p[1] >> 24 & 7, data_select) {
                    (0, _) => false,
                    (1, 0) | (2, 1 | 2) => true,
                    _ => return Err(unsupported("interrupt select")),
                };
                let target = address(p[2], p[3])?;
                let write = match data_select {
                    0 => None,
                    1 => Some((aligned(target, 4, 4)?, u64::from(p[4]))),
                    2 => Some((
                        aligned(target, 8, 8)?,
                        u64::from(p[4]) | u64::from(p[5]) << 32,
                    )),
                    _ => return Err(unsupported("data select")),
                };
                if let Some((dst, _)) = write {
                    self.record(dst)?;
                }
                Op::Release {
                    event: p[0] & 0x3F,
                    write,
                    interrupt,
                }
            }
            op::EVENT_WRITE => {
                if p.len() != 1 {
                    return Err(unsupported("event with address"));
                }
                // AMD GFX10's addressless flushes have a fixed event index.
                // Match the full control word so sample, timestamp and MEC
                // offload modes never become an ordinary flush in the IR.
                const CS_FLUSH: u32 = builder::CS_PARTIAL_FLUSH | 4 << 8;
                const VS_FLUSH: u32 = builder::VS_PARTIAL_FLUSH | 4 << 8;
                const PS_FLUSH: u32 = builder::PS_PARTIAL_FLUSH | 4 << 8;
                let event = match p[0] {
                    CS_FLUSH => builder::CS_PARTIAL_FLUSH,
                    // VS/PS partial flush, or (index 0) VGT_FLUSH and the
                    // builder's color/depth metadata flushes.
                    VS_FLUSH
                    | PS_FLUSH
                    | 0x24
                    | builder::FLUSH_AND_INV_DB_META
                    | builder::FLUSH_AND_INV_CB_META => {
                        graphics_only()?;
                        p[0] & 0x3f
                    }
                    _ => return Err(unsupported("addressless event control")),
                };
                Op::Event { event }
            }
            op::ACQUIRE_MEM => {
                // The RDNA form: coherence control, size (2), base (2), poll
                // interval and GCR_CNTL. Its cache actions over its range are
                // one full memory barrier in command order, a superset of
                // them; anything else it could ask is refused.
                let &[control, size, size_hi, base, base_hi, poll, cache] = p else {
                    return Err(malformed);
                };
                if control != 0 {
                    return Err(unsupported("coherence control"));
                }
                if poll >> 16 != 0 {
                    return Err(unsupported("poll interval"));
                }
                if cache & !builder::ACQUIRE_CACHE != 0 {
                    return Err(unsupported("cache control"));
                }
                // All of memory, or a range inside the 48-bit address space
                // (256-byte units; an empty range acts on nothing).
                if [size, size_hi, base, base_hi] != builder::WHOLE_MEMORY {
                    let units = |lo, hi| u64::from(lo) | u64::from(hi) << 32;
                    let end = units(base, base_hi).checked_add(units(size, size_hi));
                    if end.is_none_or(|end| end > builder::ADDRESS_END_256) {
                        return Err(Reason::AddressOverflow);
                    }
                }
                Op::Acquire
            }
            op::DMA_DATA => {
                exact(6)?;
                let (control, command) = (p[0], p[5]);
                if control & (1 << 1 | 1 << 2) != 0 {
                    return Err(unsupported("indirect DMA address"));
                }
                if command >> 26 & 3 != 0 {
                    return Err(unsupported("register address space"));
                }
                // SAIC and DAIC keep the source or destination address fixed.
                if command >> 28 & 3 != 0 {
                    return Err(unsupported("no address increment"));
                }
                if !matches!(control >> 20 & 3, 0 | 3) {
                    return Err(unsupported("destination"));
                }
                let source = control >> 29 & 3;
                if source == 1 {
                    return Err(unsupported("source"));
                }
                if control & !(3 << 29) != 0 || command & !0x3FF_FFFF != 0 {
                    return Err(unsupported("DMA control"));
                }
                let bytes = u64::from(command & 0x3FF_FFFF);
                if bytes == 0 {
                    return Err(unsupported("zero bytes"));
                }
                let dst = range(address(p[3], p[4])?, bytes)?;
                let op = if source == 2 {
                    if !bytes.is_multiple_of(4) {
                        return Err(malformed);
                    }
                    Op::Fill {
                        dst: aligned(dst.start().0, bytes, 4)?,
                        value: p[1],
                    }
                } else {
                    Op::Copy {
                        src: range(address(p[1], p[2])?, bytes)?,
                        dst,
                    }
                };
                self.record(dst)?;
                op
            }
            _ => return Err(Reason::UnsupportedOpcode(opcode)),
        };
        reserve(&mut self.out.commands, 1, &mut self.stats.buffer_growths);
        self.out.commands.push(Command { at, op });
        Ok(Next::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_reuse_keeps_initialized_bytes_and_reads_only_the_requested_prefix() {
        use nw_memory::Protection;
        let memory = Memory::new(4096);
        let backing = memory.allocate(4096).unwrap();
        let base = GuestVa(0x1000);
        memory
            .map(
                ByteRange::new(base, 4096).unwrap(),
                backing,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let data: Vec<u8> = (0..1024).flat_map(|_| pm4::FILLER.to_le_bytes()).collect();
        memory.write_exact(base, &data).unwrap();
        let mut decoder = Decoder::new();
        for dwords in [64, 256, 1024] {
            decoder
                .decode(&memory, Queue::Graphics, base, dwords)
                .unwrap();
            let initialized = dwords as usize * 4;
            assert_eq!(decoder.scratch.len(), initialized);
            decoder.scratch.fill(0x5A);
            // Translation fails before copying anything. Reusing an initialized
            // prefix requires no zero-fill stores, regardless of its size.
            assert!(
                decoder
                    .decode(&memory, Queue::Graphics, GuestVa(0x3000), dwords)
                    .is_err()
            );
            assert!(decoder.scratch.iter().all(|&b| b == 0x5A));
            // A shorter successful read must not consume the retained tail:
            // 0x5A5A5A5A is not a supported PM4 header.
            let decoded = decoder.decode(&memory, Queue::Graphics, base, 1).unwrap();
            assert!(decoded.commands.is_empty());
            assert_eq!(decoded.buffers, [ByteRange::new(base, 4).unwrap()]);
            assert_eq!(decoder.scratch.len(), initialized);
            assert!(decoder.scratch[4..].iter().all(|&b| b == 0x5A));
            assert_eq!(decoder.stats().buffer_growths, 0);
        }
    }

    /// The merged interval set agrees with a naive list of every inserted
    /// range on random inserts and queries, including touching ranges.
    #[test]
    fn intervals_match_a_naive_model() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..200 {
            let mut set = Intervals::default();
            let mut naive: Vec<(u64, u64)> = Vec::new();
            for _ in 0..64 {
                let start = next(256);
                let range = ByteRange::new(GuestVa(start), 1 + next(16)).unwrap();
                let (s, e) = bounds(range);
                if next(2) == 0 {
                    set.insert(range);
                    naive.push((s, e));
                } else {
                    let expected = naive
                        .iter()
                        .filter(|&&(ns, ne)| ns < e && ne > s)
                        .map(|&(ns, _)| ns.max(s))
                        .min();
                    assert_eq!(set.overlap(range), expected);
                }
            }
            // Stored ranges stay disjoint and non-adjacent.
            let stored: Vec<_> = set.0.iter().collect();
            assert!(stored.windows(2).all(|w| w[0].1 < w[1].0));
        }
    }
}
