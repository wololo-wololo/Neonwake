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
//!   ([`Reason::GpuProducedCommands`], [`Reason::WritesCommands`]) rather than
//!   decoded from bytes the GPU might not see.
//! - Packets whose effect depends on GPU-time memory values (predication,
//!   conditional execution) and every packet outside the subset are rejected
//!   with a reason code, never skipped.
use crate::{Packet, pm4, pm4::op};
use nw_memory::{ByteRange, GuestVa, Memory};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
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
    pub const fn bounds(self) -> (u32, u32) {
        match self {
            Self::Config => (0x2000, 0x0C00),
            Self::Sh => (0x2C00, 0x0400),
            Self::Context => (0xA000, 0x0400),
            Self::Uconfig => (0xC000, 0x4000),
        }
    }
}

/// Registers the decoder itself reads, as offsets in their space.
pub mod reg {
    pub const COMPUTE_NUM_THREAD_X: u32 = 0x207;
    pub const COMPUTE_NUM_THREAD_Y: u32 = 0x208;
    pub const COMPUTE_NUM_THREAD_Z: u32 = 0x209;
    pub const COMPUTE_PGM_LO: u32 = 0x20C;
    pub const COMPUTE_PGM_HI: u32 = 0x20D;
}

const COMPUTE_REGISTERS: Range<u32> = reg::COMPUTE_NUM_THREAD_X..reg::COMPUTE_PGM_HI + 1;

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
    /// Wrong payload length or a reserved value.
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
    AddressOverflow,
    Misaligned {
        address: u64,
    },
    EmptyBuffer,
    CallDepth,
    ChainCycle {
        address: u64,
    },
    /// Over [`MAX_SUBMISSION_DWORDS`] or [`MAX_BUFFERS`].
    Budget,
    /// A buffer would be fetched from bytes an earlier packet writes.
    GpuProducedCommands {
        address: u64,
    },
    /// A packet writes bytes of a buffer that was already fetched.
    WritesCommands {
        address: u64,
    },
}

/// A fetched command buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub range: ByteRange,
    pub words: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub buffers: Vec<Buffer>,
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
    pub const fn bytes(self) -> u64 {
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
        interrupt: bool,
    },
    Event {
        event: u32,
    },
    /// Cache acquire; ordering only.
    Acquire,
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
/// Cost: O(D log B + W log W) time and O(D) memory for D fetched dwords, B
/// buffers and W written ranges; D and B are capped before anything is read.
pub fn decode(memory: &Memory, queue: Queue, root: GuestVa, dwords: u32) -> Result<Decoded, Error> {
    let mut d = Decoder {
        memory,
        buffers: Vec::new(),
        fetched_dwords: 0,
        fetched: Intervals::default(),
        written: Intervals::default(),
        chains: BTreeSet::new(),
        state: State::default(),
        commands: Vec::new(),
        data: Vec::new(),
    };
    let first = d
        .fetch(root.0, dwords)
        .map_err(|reason| Error { at: None, reason })?;
    // Explicit stack: guest input never controls recursion.
    let mut stack = vec![Frame {
        buffer: first,
        position: 0,
    }];
    while let Some(frame) = stack.last_mut() {
        let words = &d.buffers[frame.buffer].words;
        if frame.position == words.len() {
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
            crate::packet_at(words, frame.position).map_err(|e| fail(Reason::Framing(e)))?;
        frame.position += 1 + packet.payload.len();
        let next = d
            .state
            .packet(
                queue,
                &packet,
                &mut d.commands,
                &mut d.data,
                &mut d.written,
                &d.fetched,
                at,
            )
            .map_err(fail)?;
        match next {
            Next::Continue => {}
            Next::Call { address, dwords } => {
                if stack.len() > MAX_CALL_DEPTH {
                    return Err(fail(Reason::CallDepth));
                }
                let buffer = d.fetch(address, dwords).map_err(fail)?;
                stack.push(Frame {
                    buffer,
                    position: 0,
                });
            }
            Next::Chain { address, dwords } => {
                // A chain never returns, so the rest of this buffer is unused.
                // Revisiting a target can only loop until the budget runs out.
                if !d.chains.insert((address, dwords)) {
                    return Err(fail(Reason::ChainCycle { address }));
                }
                let buffer = d.fetch(address, dwords).map_err(fail)?;
                if let Some(top) = stack.last_mut() {
                    *top = Frame {
                        buffer,
                        position: 0,
                    };
                }
            }
        }
    }
    Ok(Decoded {
        buffers: d.buffers,
        commands: d.commands,
        data: d.data,
    })
}

struct Frame {
    buffer: usize,
    position: usize,
}

enum Next {
    Continue,
    Call { address: u64, dwords: u32 },
    Chain { address: u64, dwords: u32 },
}

struct Decoder<'m> {
    memory: &'m Memory,
    buffers: Vec<Buffer>,
    fetched_dwords: usize,
    fetched: Intervals,
    written: Intervals,
    chains: BTreeSet<(u64, u32)>,
    state: State,
    commands: Vec<Command>,
    data: Vec<u32>,
}

impl Decoder<'_> {
    fn fetch(&mut self, address: u64, dwords: u32) -> Result<usize, Reason> {
        if dwords == 0 {
            return Err(Reason::EmptyBuffer);
        }
        if !address.is_multiple_of(4) {
            return Err(Reason::Misaligned { address });
        }
        let range = range(address, u64::from(dwords) * 4)?;
        let total = self.fetched_dwords + dwords as usize;
        if total > MAX_SUBMISSION_DWORDS || self.buffers.len() == MAX_BUFFERS {
            return Err(Reason::Budget);
        }
        if let Some(address) = self.written.overlap(range) {
            return Err(Reason::GpuProducedCommands { address });
        }
        let mut bytes = vec![0; dwords as usize * 4];
        self.memory
            .read_exact(range.start(), &mut bytes)
            .map_err(|error| Reason::Memory { address, error })?;
        let words = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| u32::from_le_bytes(b))
            .collect();
        self.fetched_dwords = total;
        self.fetched.insert(range);
        self.buffers.push(Buffer { range, words });
        Ok(self.buffers.len() - 1)
    }
}

/// Disjoint, merged half-open guest ranges.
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

fn address(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | u64::from(hi & 0xFFFF) << 32
}

#[derive(Default)]
struct State {
    /// The SH registers the decoder reads, COMPUTE_NUM_THREAD_X through
    /// COMPUTE_PGM_HI. Others are only passed on as commands.
    compute: [Option<u32>; COMPUTE_REGISTERS.end as usize - COMPUTE_REGISTERS.start as usize],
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

    #[allow(clippy::too_many_arguments)]
    fn packet(
        &mut self,
        queue: Queue,
        packet: &Packet<'_>,
        commands: &mut Vec<Command>,
        data: &mut Vec<u32>,
        written: &mut Intervals,
        fetched: &Intervals,
        at: Location,
    ) -> Result<Next, Reason> {
        if pm4::packet_type(packet.header) == 2 {
            return Ok(Next::Continue);
        }
        let opcode = pm4::opcode(packet.header);
        let p = packet.payload;
        let malformed = Reason::Malformed { opcode };
        let exact = |n: usize| if p.len() == n { Ok(()) } else { Err(malformed) };
        let graphics_only = || match queue {
            Queue::Graphics => Ok(()),
            Queue::Compute => Err(Reason::WrongQueue { opcode }),
        };
        let mut record = |range: ByteRange| match fetched.overlap(range) {
            Some(address) => Err(Reason::WritesCommands { address }),
            None => {
                written.insert(range);
                Ok(())
            }
        };
        let op = match opcode {
            op::NOP | op::CONTEXT_CONTROL | op::PFP_SYNC_ME => {
                if opcode == op::CONTEXT_CONTROL {
                    graphics_only()?;
                }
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
                let (&first, values) = p.split_first().ok_or(malformed)?;
                if values.is_empty() {
                    return Err(malformed);
                }
                let offset = first & 0xFFFF;
                let (_, size) = space.bounds();
                if offset as usize + values.len() > size as usize {
                    return Err(Reason::RegisterRange { opcode });
                }
                if space == RegSpace::Sh {
                    for (i, &value) in values.iter().enumerate() {
                        let register = offset + i as u32;
                        if COMPUTE_REGISTERS.contains(&register) {
                            self.compute[(register - COMPUTE_REGISTERS.start) as usize] =
                                Some(value);
                        }
                    }
                }
                let start = data.len();
                data.extend_from_slice(values);
                Op::SetRegisters {
                    space,
                    offset,
                    values: start..data.len(),
                }
            }
            op::CLEAR_STATE => {
                graphics_only()?;
                Op::ClearState
            }
            op::INDIRECT_BUFFER => {
                exact(3)?;
                if p[0] & 3 != 0 {
                    return Err(Reason::Misaligned {
                        address: address(p[0], p[1]),
                    });
                }
                let address = address(p[0], p[1]);
                let dwords = p[2] & 0xF_FFFF;
                return Ok(if p[2] >> 20 & 1 != 0 {
                    Next::Chain { address, dwords }
                } else {
                    Next::Call { address, dwords }
                });
            }
            op::SET_BASE => {
                exact(3)?;
                if p[0] & 0xF != 1 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "base index",
                    });
                }
                let base = address(p[1], p[2]);
                aligned(base, 4, 4)?;
                self.indirect_base[(packet.header >> 1 & 1) as usize] = Some(base);
                return Ok(Next::Continue);
            }
            op::DISPATCH_DIRECT | op::DISPATCH_INDIRECT => {
                let (groups, initiator) = if opcode == op::DISPATCH_DIRECT {
                    exact(4)?;
                    (Groups::Direct([p[0], p[1], p[2]]), p[3])
                } else {
                    exact(2)?;
                    let base = self.indirect_base[(packet.header >> 1 & 1) as usize]
                        .ok_or(Reason::MissingState { what: "SET_BASE" })?;
                    let args = base
                        .checked_add(u64::from(p[0]))
                        .ok_or(Reason::AddressOverflow)?;
                    (Groups::Indirect(aligned(args, 12, 4)?), p[1])
                };
                if initiator & 1 == 0 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "compute shader disabled",
                    });
                }
                let lo = self.register(reg::COMPUTE_PGM_LO, "COMPUTE_PGM_LO")?;
                let hi = self.register(reg::COMPUTE_PGM_HI, "COMPUTE_PGM_HI")?;
                let mut threads = [0; 3];
                for (t, (r, what)) in threads.iter_mut().zip([
                    (reg::COMPUTE_NUM_THREAD_X, "COMPUTE_NUM_THREAD_X"),
                    (reg::COMPUTE_NUM_THREAD_Y, "COMPUTE_NUM_THREAD_Y"),
                    (reg::COMPUTE_NUM_THREAD_Z, "COMPUTE_NUM_THREAD_Z"),
                ]) {
                    *t = self.register(r, what)? & 0x3FF;
                }
                Op::Dispatch {
                    groups,
                    shader: GuestVa(u64::from(hi & 0xFF) << 40 | u64::from(lo) << 8),
                    threads,
                }
            }
            op::INDEX_TYPE => {
                graphics_only()?;
                exact(1)?;
                self.index_type = Some(match p[0] & 3 {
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
                self.index_base = Some(address(p[0], p[1]));
                return Ok(Next::Continue);
            }
            op::INDEX_BUFFER_SIZE => {
                graphics_only()?;
                exact(1)?;
                self.index_count = Some(p[0]);
                return Ok(Next::Continue);
            }
            op::NUM_INSTANCES => {
                graphics_only()?;
                exact(1)?;
                self.instances = Some(p[0]);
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
                        let instances = self.instances.ok_or(Reason::MissingState {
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
                        let (capacity, base, count) = (p[0], address(p[1], p[2]), p[3]);
                        if count > capacity {
                            return Err(Reason::UnsupportedField {
                                opcode,
                                field: "index count beyond buffer size",
                            });
                        }
                        let index = self
                            .index_type
                            .ok_or(Reason::MissingState { what: "INDEX_TYPE" })?;
                        let instances = self.instances.ok_or(Reason::MissingState {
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
                        let base = self.indirect_base[0]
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
                            let index = self
                                .index_type
                                .ok_or(Reason::MissingState { what: "INDEX_TYPE" })?;
                            let base = self
                                .index_base
                                .ok_or(Reason::MissingState { what: "INDEX_BASE" })?;
                            let count = self.index_count.ok_or(Reason::MissingState {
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
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "draw source select",
                    });
                }
                if initiator >> 6 & 1 != 0 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "opaque draw",
                    });
                }
                Op::Draw(draw)
            }
            op::WRITE_DATA => {
                if p.len() < 4 {
                    return Err(malformed);
                }
                if p[0] >> 8 & 0xF != 5 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "destination",
                    });
                }
                let values = &p[3..];
                let dst = aligned(address(p[1], p[2]), values.len() as u64 * 4, 4)?;
                record(dst)?;
                let start = data.len();
                data.extend_from_slice(values);
                Op::WriteData {
                    dst,
                    values: start..data.len(),
                }
            }
            op::WAIT_REG_MEM => {
                exact(6)?;
                if p[0] >> 4 & 1 == 0 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "register wait",
                    });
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
                    address: aligned(address(p[1], p[2]), 4, 4)?,
                    compare,
                    reference: p[3],
                    mask: p[4],
                }
            }
            op::RELEASE_MEM => {
                exact(7)?;
                let data_select = p[1] >> 29;
                if data_select != 0 && p[1] >> 16 & 3 != 0 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "destination",
                    });
                }
                let target = address(p[2], p[3]);
                let write = match data_select {
                    0 => None,
                    1 => Some((aligned(target, 4, 4)?, u64::from(p[4]))),
                    2 => Some((
                        aligned(target, 8, 8)?,
                        u64::from(p[4]) | u64::from(p[5]) << 32,
                    )),
                    _ => {
                        return Err(Reason::UnsupportedField {
                            opcode,
                            field: "data select",
                        });
                    }
                };
                if let Some((dst, _)) = write {
                    record(dst)?;
                }
                Op::Release {
                    event: p[0] & 0x3F,
                    write,
                    interrupt: p[1] >> 24 & 7 != 0,
                }
            }
            op::EVENT_WRITE => {
                if p.len() != 1 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "event with address",
                    });
                }
                Op::Event { event: p[0] & 0x3F }
            }
            op::ACQUIRE_MEM => {
                if p.is_empty() {
                    return Err(malformed);
                }
                Op::Acquire
            }
            op::DMA_DATA => {
                exact(6)?;
                let (control, command) = (p[0], p[5]);
                if command >> 26 & 3 != 0 {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "register address space",
                    });
                }
                if !matches!(control >> 20 & 3, 0 | 3) {
                    return Err(Reason::UnsupportedField {
                        opcode,
                        field: "destination",
                    });
                }
                let bytes = u64::from(command & 0x3FF_FFFF);
                if bytes == 0 {
                    return Ok(Next::Continue);
                }
                let dst = range(address(p[3], p[4]), bytes)?;
                let op = match control >> 29 & 3 {
                    0 | 3 => Op::Copy {
                        src: range(address(p[1], p[2]), bytes)?,
                        dst,
                    },
                    2 => {
                        if !bytes.is_multiple_of(4) {
                            return Err(malformed);
                        }
                        Op::Fill {
                            dst: aligned(dst.start().0, bytes, 4)?,
                            value: p[1],
                        }
                    }
                    _ => {
                        return Err(Reason::UnsupportedField {
                            opcode,
                            field: "source",
                        });
                    }
                };
                record(dst)?;
                op
            }
            _ => return Err(Reason::UnsupportedOpcode(opcode)),
        };
        commands.push(Command { at, op });
        Ok(Next::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
