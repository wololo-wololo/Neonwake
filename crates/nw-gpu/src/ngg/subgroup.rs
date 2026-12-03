//! Host-side NGG subgroup formation (#88): what the guest geometry engine
//! does before it launches an NGG primitive shader.
//!
//! [`subgroups`] assembles a draw's input primitives from its index stream,
//! packs them into subgroups within the guest's decoded limits and the
//! host's thread cap, and synthesises each subgroup's launch inputs: the
//! `gs_tg_info` (s2) and `merged_wave_info` (s3) SGPRs and the v0-v8 launch
//! VGPRs, laid out as `docs/NGG_CONTRACT.md` §1, §2 and §9.2 record.
//!
//! Subgroups are formed for one instance. Every instance reads the same
//! indices, starts with an empty reuse table and restarts its primitive
//! ids, so every instance has the same subgroups. The instance is therefore
//! a dispatch dimension: each subgroup is launched once per instance, and
//! [`Subgroup::launch_vgprs`] takes the instance id.
//!
//! Cost: O(n) expected time for n indices, whatever the instance count;
//! O(1) memory besides the subgroup being built (at most 256 vertices and
//! primitives). Vertex reuse uses a 512-entry linear-probe table cleared in
//! O(1) per subgroup by a generation stamp. A lookup is O(1) expected and
//! at most 256 probes (adversarial collisions), because at most 256 entries
//! are live, so the worst case is still O(n) with a constant factor of 256.

use super::{
    InputPrimitive, NggStage, OutputPrimitive, Passthrough, ProvokingVertex, SubgroupLimits,
    WaveSize,
};
use crate::decode::IndexType;

/// Lanes per wave: wave64 only (contract §9.2).
const WAVE: u32 = 64;
/// Mesa's NGG workgroup bound (contract §6).
const MAX_THREADS: u16 = 256;

/// Where a draw's vertex ids come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexSource<'a> {
    /// No index buffer: the vertex id of the n-th vertex is n.
    Auto,
    /// `bytes` starts at the draw's first index and holds at least `count`
    /// little-endian indices of `index` size.
    ///
    /// `restart` is the primitive restart value, or `None` when restart is
    /// off. It is compared with each raw index, zero-extended to 32 bits, so
    /// for 8- and 16-bit indices the caller passes the value already masked
    /// to the index width (`VGT_MULTI_PRIM_IB_RESET_INDX & 0xFF` or
    /// `& 0xFFFF`); a wider value never matches. Nothing decodes
    /// `VGT_MULTI_PRIM_IB_RESET_EN`/`_INDX` yet, so this is the caller's
    /// responsibility.
    Indexed {
        bytes: &'a [u8],
        index: IndexType,
        restart: Option<u32>,
    },
}

/// One draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawInput<'a> {
    pub source: IndexSource<'a>,
    /// Vertices (indices) per instance.
    pub count: u32,
    /// Instances to dispatch each subgroup for. 0 forms nothing; what the
    /// guest hardware does with `NUM_INSTANCES = 0` is unverified.
    pub instances: u32,
}

/// The stage values subgroup formation reads, and nothing else: the input
/// and output primitive types, the provoking vertex, the subgroup limits
/// and the launch-VGPR shape. Kept apart from the rest of [`NggStage`] so
/// that the former depends on no module-key field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Former {
    pub input: InputPrimitive,
    pub output: OutputPrimitive,
    pub provoking: ProvokingVertex,
    pub limits: SubgroupLimits,
    /// `PRIMGEN_PASSTHRU_EN`: v0 holds the packed primitive.
    pub passthrough: bool,
    pub gs_vgpr_components: u8,
    pub es_vgpr_components: u8,
    /// `VGT_PRIMITIVEID_EN.PRIMITIVEID_EN`: v2 holds the primitive id
    /// (with `GS_VGPR_COMP_CNT` ≥ 2, contract §2.1).
    pub primitive_id: bool,
    /// `VGT_PRIMITIVEID_EN.NGG_DISABLE_PROVOK_REUSE`: each primitive's
    /// provoking vertex gets a slot no other primitive uses (contract §7).
    pub unique_provoking: bool,
    /// `PA_CL_NGG_CNTL.VERTEX_REUSE_OFF`: every primitive corner gets its
    /// own slot.
    pub vertex_reuse_off: bool,
}

impl Former {
    /// The former's values of `stage`, or the stage field the former
    /// cannot form subgroups for. O(1). Rejected:
    /// - wave32 (contract §9.2) and fast launch (§2.3);
    /// - `PRIM_AMP_FACTOR` ≠ 1 (an NGG VS, §6);
    /// - `INDEX_BUF_EDGE_FLAG_ENA`: the edge flags' v3 encoding is an
    ///   inference in the contract (§2.1);
    /// - `DISABLE_RESET_ON_EOI` when the program receives primitive ids
    ///   (`PRIMITIVEID_EN` and `GS_VGPR_COMP_CNT` ≥ 2). EOI is read as end
    ///   of instance [inference: it matches `BREAK_WAVE_AT_EOI` and Vulkan's
    ///   per-instance `PrimitiveId` reset; contract §7's "across draws" is
    ///   being corrected]. Ids would then continue across instances, while
    ///   subgroups are formed per instance. Rejecting is safe under either
    ///   reading: a set bit that changes the ids is never emulated wrongly.
    pub fn new(stage: &NggStage) -> Result<Self, SubgroupError> {
        let reject = |field, value| Err(SubgroupError::Stage { field, value });
        let module = &stage.module;
        if module.wave != WaveSize::Wave64 {
            return reject("GS_W32_EN", 1);
        }
        if module.fast_launch {
            return reject("GS_FAST_LAUNCH", 1);
        }
        if stage.limits.amplification != 1 {
            return reject("PRIM_AMP_FACTOR", u32::from(stage.limits.amplification));
        }
        if module.index_buffer_edge_flags {
            return reject("INDEX_BUF_EDGE_FLAG_ENA", 1);
        }
        if module.primitive_id && module.gs_vgpr_components >= 2 && stage.primitive_id_no_reset {
            return reject("DISABLE_RESET_ON_EOI", 1);
        }
        Ok(Self {
            input: stage.input,
            output: module.output,
            provoking: module.provoking,
            limits: stage.limits,
            passthrough: module.passthrough != Passthrough::Off,
            gs_vgpr_components: module.gs_vgpr_components,
            es_vgpr_components: module.es_vgpr_components,
            primitive_id: module.primitive_id,
            unique_provoking: module.provoking_reuse_disabled,
            vertex_reuse_off: stage.vertex_reuse_off,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubgroupError {
    /// A stage field outside what the former models, with its value.
    Stage { field: &'static str, value: u32 },
    /// An input primitive type the former does not assemble.
    Input(InputPrimitive),
    /// `VGT_GS_OUT_PRIM_TYPE` is not the input's primitive class; without a
    /// geometry shader the program exports the primitives it is given.
    OutputMismatch {
        input: InputPrimitive,
        output: OutputPrimitive,
    },
    /// One primitive needs `vertices` slots but a subgroup takes at most
    /// `vertex_limit` vertices and `primitive_limit` primitives.
    PrimitiveDoesNotFit {
        vertices: u16,
        vertex_limit: u16,
        primitive_limit: u16,
    },
    /// The index buffer holds fewer than `count` indices.
    IndexBufferTooSmall { needed: u64, available: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Topology {
    List,
    Strip,
    Fan,
}

/// What lane synthesis needs from the stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Launch {
    passthrough: bool,
    corners: u8,
    gs_components: u8,
    /// v2 holds the primitive id when `gs_components` ≥ 2.
    primitive_id: bool,
    es_components: u8,
}

/// One subgroup of an instance: ES vertex slots, primitives as slot
/// triples, and the launch inputs derived from them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subgroup {
    first_primitive_id: u32,
    vertices: Vec<u32>,
    primitives: Vec<[u8; 3]>,
    launch: Launch,
}

impl Subgroup {
    /// The instance-relative primitive id of the first primitive; the
    /// others follow consecutively.
    pub fn first_primitive_id(&self) -> u32 {
        self.first_primitive_id
    }

    /// The guest vertex id (index value) of each ES slot, in slot order.
    pub fn vertices(&self) -> &[u32] {
        &self.vertices
    }

    /// Each primitive's vertex slots in assembly order; entries past the
    /// primitive's vertex count are 0.
    pub fn primitives(&self) -> &[[u8; 3]] {
        &self.primitives
    }

    /// Threads launched: max(V, P), contract §6 (no geometry shader, so
    /// the outputs equal the inputs).
    pub fn threads(&self) -> u32 {
        self.vertices.len().max(self.primitives.len()) as u32
    }

    /// Wave64 waves: ⌈threads / 64⌉, at most 4.
    pub fn waves(&self) -> u32 {
        self.threads().div_ceil(WAVE)
    }

    /// s2: V << 12 | P << 22, ordered wave id 0 (contract §9.2).
    pub fn gs_tg_info(&self) -> u32 {
        (self.vertices.len() as u32) << 12 | (self.primitives.len() as u32) << 22
    }

    /// s3 of wave `wave`, which must be below [`Self::waves`]: its vertex
    /// and primitive counts, its index and the wave count (contract §9.2).
    /// A later wave of a subgroup with P > V + 63 counts 0 vertices.
    pub fn merged_wave_info(&self, wave: u32) -> u32 {
        debug_assert!(wave < self.waves(), "wave {wave} of {}", self.waves());
        let in_wave = |total: usize| {
            (total as u32)
                .saturating_sub(wave.saturating_mul(WAVE))
                .min(WAVE)
        };
        in_wave(self.vertices.len())
            | in_wave(self.primitives.len()) << 8
            | (wave & 0xF) << 24
            | self.waves() << 28
    }

    /// Primitive `p` in `exp prim` form (contract §4): 9-bit slots at bits
    /// 0, 10 and 20; edge flags and the null bit 0. Unused corners are 0.
    /// The passthrough v0 value. `None` past the last primitive.
    pub fn export_primitive(&self, p: usize) -> Option<u32> {
        self.primitives.get(p).map(|&slots| pack_export(slots))
    }

    /// Launch VGPRs v0-v8 of subgroup thread `thread` in instance
    /// `instance` (contract §2, §9.2). GS part, thread < P: v0 = vtx0 |
    /// vtx1 << 16 (or the passthrough export), v1 = vtx2 (0 in passthrough),
    /// v2 = primitive id (with `PRIMITIVEID_EN`), v3 = 0 (no GS instancing;
    /// edge flags 0), v4 = 0
    /// (adjacency only). ES part, thread < V: v5 = vertex id, v6-v7 = 0,
    /// v8 = `instance`. Registers above `GS_VGPR_COMP_CNT` /
    /// `ES_VGPR_COMP_CNT`, and every register of a thread past the counts,
    /// are 0.
    pub fn launch_vgprs(&self, thread: u32, instance: u32) -> [u32; 9] {
        let mut v = [0; 9];
        let t = thread as usize;
        let Launch {
            passthrough,
            gs_components,
            primitive_id,
            es_components,
            ..
        } = self.launch;
        if let Some(&slots) = self.primitives.get(t) {
            let [a, b, c] = slots;
            if passthrough {
                v[0] = pack_export(slots);
            } else {
                v[0] = u32::from(a) | u32::from(b) << 16;
                if gs_components >= 1 {
                    v[1] = u32::from(c);
                }
            }
            if primitive_id && gs_components >= 2 {
                v[2] = self.first_primitive_id.wrapping_add(thread);
            }
        }
        if let Some(&vertex) = self.vertices.get(t) {
            v[5] = vertex;
            if es_components >= 3 {
                v[8] = instance;
            }
        }
        v
    }
}

/// Slots in `exp prim` form (contract §4).
fn pack_export([a, b, c]: [u8; 3]) -> u32 {
    u32::from(a) | u32::from(b) << 10 | u32::from(c) << 20
}

/// An assembled input primitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Primitive {
    corners: [u32; 3],
    id: u32,
}

/// Primitive assembly for one run between restarts. The order is Vulkan's
/// provoking-first order; with the last vertex provoking, that triple
/// rotated cyclically so the provoking vertex is last (see the decision in
/// `docs/GPU_COMMANDS.md`).
#[derive(Clone, Copy, Debug)]
struct Assembler {
    topology: Topology,
    corners: u8,
    last: bool,
    /// List: the collected vertices. Strip: the last two. Fan: the first
    /// and the previous.
    run: [u32; 3],
    /// Vertices since the run started (list: since the last primitive).
    len: u32,
}

impl Assembler {
    fn restart(&mut self) {
        self.len = 0;
    }

    fn push(&mut self, v: u32) -> Option<[u32; 3]> {
        let n = u32::from(self.corners);
        self.len += 1;
        match (self.topology, n) {
            (Topology::List, _) => {
                self.run[self.len as usize - 1] = v;
                (self.len == n).then(|| {
                    self.len = 0;
                    self.run
                })
            }
            (Topology::Strip, 2) => {
                let line = [self.run[0], v, 0];
                self.run[0] = v;
                (self.len >= 2).then_some(line)
            }
            (Topology::Strip, _) => {
                let [a, b, _] = self.run;
                let odd = self.len >= 3 && (self.len - 3) & 1 == 1;
                self.run = [b, v, 0];
                (self.len >= 3).then_some(match (odd, self.last) {
                    (false, _) => [a, b, v],
                    (true, false) => [a, v, b],
                    (true, true) => [b, a, v],
                })
            }
            (Topology::Fan, _) => {
                let [first, prev, _] = self.run;
                if self.len == 1 {
                    self.run[0] = v;
                }
                self.run[1] = v;
                (self.len >= 3).then_some(if self.last {
                    [first, prev, v]
                } else {
                    [prev, v, first]
                })
            }
        }
    }
}

const TABLE: usize = 512;

/// Guest index → slot for the subgroup being built. Linear probing over 512
/// entries with at most 256 live; `stamp` invalidates every entry at once.
struct ReuseTable {
    entries: Box<[(u32, u32, u8); TABLE]>,
    stamp: u32,
}

impl ReuseTable {
    fn new() -> Self {
        Self {
            entries: Box::new([(0, 0, 0); TABLE]),
            stamp: 1,
        }
    }

    fn clear(&mut self) {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.entries.fill((0, 0, 0));
            self.stamp = 1;
        }
    }

    /// The live entry for `key`, or the free index where it would go.
    fn probe(&self, key: u32) -> Result<u8, usize> {
        let mut i = (key.wrapping_mul(0x9E37_79B9) >> (32 - 9)) as usize;
        for _ in 0..TABLE {
            let (k, stamp, slot) = self.entries[i];
            if stamp != self.stamp {
                return Err(i);
            }
            if k == key {
                return Ok(slot);
            }
            i = (i + 1) & (TABLE - 1);
        }
        // At most 256 of the 512 entries are live: a subgroup holds at most
        // 256 vertices, and the table is cleared for each subgroup.
        unreachable!("reuse table full")
    }

    fn insert(&mut self, at: usize, key: u32, slot: u8) {
        self.entries[at] = (key, self.stamp, slot);
    }
}

#[derive(Clone, Copy, Debug)]
enum Indices<'a> {
    Auto,
    Indexed {
        bytes: &'a [u8],
        size: usize,
        restart: Option<u32>,
    },
}

/// The subgroups of one instance of a draw, in draw order. Built by
/// [`subgroups`]; each is dispatched for every instance in
/// `0..`[`Self::instances`].
pub struct Subgroups<'a> {
    indices: Indices<'a>,
    count: u32,
    instances: u32,
    launch: Launch,
    provoking: usize,
    unique_provoking: bool,
    vertex_reuse_off: bool,
    vertex_limit: usize,
    primitive_limit: usize,
    assembler: Assembler,
    table: ReuseTable,
    /// The next index to read.
    position: u32,
    primitive_id: u32,
    /// A primitive that did not fit the previous subgroup.
    pending: Option<Primitive>,
}

/// Validates the former and draw, and returns the subgroups of one
/// instance. O(1): formation happens as the iterator is consumed.
///
/// `max_threads` is T_max: the most threads (and so output vertices and
/// primitives) a host mesh workgroup takes for this program (contract
/// §9.5). Each subgroup holds V ≤ min(`ES_VERTS_PER_SUBGRP`,
/// `VERT_GRP_SIZE`, `MAX_VERTS_PER_SUBGROUP`, T_max) vertices and P ≤ min(
/// `GS_PRIMS_PER_SUBGRP`, `PRIM_GRP_SIZE`, T_max) primitives, so its thread
/// count max(V, P) ≤ T_max and ≤ 256. A primitive that does not fit starts
/// the next subgroup; none is dropped.
pub fn subgroups<'a>(
    stage: &Former,
    draw: DrawInput<'a>,
    max_threads: u16,
) -> Result<Subgroups<'a>, SubgroupError> {
    let (topology, corners) = match stage.input {
        InputPrimitive::PointList => (Topology::List, 1),
        InputPrimitive::LineList => (Topology::List, 2),
        InputPrimitive::LineStrip => (Topology::Strip, 2),
        InputPrimitive::TriList => (Topology::List, 3),
        InputPrimitive::TriStrip => (Topology::Strip, 3),
        InputPrimitive::TriFan => (Topology::Fan, 3),
        other => return Err(SubgroupError::Input(other)),
    };
    let output = match corners {
        1 => OutputPrimitive::PointList,
        2 => OutputPrimitive::LineStrip,
        _ => OutputPrimitive::TriStrip,
    };
    if stage.output != output {
        return Err(SubgroupError::OutputMismatch {
            input: stage.input,
            output: stage.output,
        });
    }
    let limits = &stage.limits;
    let threads = max_threads.min(MAX_THREADS);
    let vertex_limit = limits
        .vertices
        .min(limits.group_vertices)
        .min(limits.output_vertices)
        .min(threads);
    let primitive_limit = limits.primitives.min(limits.group_primitives).min(threads);
    // A primitive's distinct slots: with reuse, repeated indices share one,
    // but a primitive with distinct indices needs all of them.
    if vertex_limit < u16::from(corners) || primitive_limit == 0 {
        return Err(SubgroupError::PrimitiveDoesNotFit {
            vertices: u16::from(corners),
            vertex_limit,
            primitive_limit,
        });
    }
    let indices = match draw.source {
        IndexSource::Auto => Indices::Auto,
        IndexSource::Indexed {
            bytes,
            index,
            restart,
        } => {
            let size = index.bytes();
            let needed = u64::from(draw.count) * size;
            if (bytes.len() as u64) < needed {
                return Err(SubgroupError::IndexBufferTooSmall {
                    needed,
                    available: bytes.len() as u64,
                });
            }
            Indices::Indexed {
                bytes,
                size: size as usize,
                restart,
            }
        }
    };
    let last = stage.provoking == ProvokingVertex::Last;
    Ok(Subgroups {
        indices,
        // No instance, nothing to form.
        count: if draw.instances == 0 { 0 } else { draw.count },
        instances: draw.instances,
        launch: Launch {
            passthrough: stage.passthrough,
            corners,
            gs_components: stage.gs_vgpr_components,
            primitive_id: stage.primitive_id,
            es_components: stage.es_vgpr_components,
        },
        provoking: if last { usize::from(corners) - 1 } else { 0 },
        unique_provoking: stage.unique_provoking,
        vertex_reuse_off: stage.vertex_reuse_off,
        vertex_limit: usize::from(vertex_limit),
        primitive_limit: usize::from(primitive_limit),
        assembler: Assembler {
            topology,
            corners,
            last,
            run: [0; 3],
            len: 0,
        },
        table: ReuseTable::new(),
        position: 0,
        primitive_id: 0,
        pending: None,
    })
}

impl Subgroups<'_> {
    /// The draw's instance count: the instance ids each subgroup is
    /// dispatched for are `0..instances()`.
    pub fn instances(&self) -> u32 {
        self.instances
    }

    /// The next primitive, or `None` at the end of the indices. O(1)
    /// amortised per index read.
    fn next_primitive(&mut self) -> Option<Primitive> {
        while self.position < self.count {
            let i = self.position;
            self.position += 1;
            let vertex = match self.indices {
                Indices::Auto => i,
                Indices::Indexed {
                    bytes,
                    size,
                    restart,
                } => {
                    // In range: `subgroups` checked count × size ≤ len.
                    let at = i as usize * size;
                    let raw = match size {
                        1 => u32::from(bytes[at]),
                        2 => u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]])),
                        _ => u32::from_le_bytes([
                            bytes[at],
                            bytes[at + 1],
                            bytes[at + 2],
                            bytes[at + 3],
                        ]),
                    };
                    if restart == Some(raw) {
                        self.assembler.restart();
                        continue;
                    }
                    raw
                }
            };
            if let Some(corners) = self.assembler.push(vertex) {
                let id = self.primitive_id;
                self.primitive_id += 1;
                return Some(Primitive { corners, id });
            }
        }
        None
    }

    /// Adds `primitive` to `subgroup` if it fits, else leaves both as they
    /// were and returns false.
    fn try_add(&mut self, subgroup: &mut Subgroup, primitive: Primitive) -> bool {
        let n = usize::from(self.launch.corners);
        let own =
            |j: usize| self.vertex_reuse_off || (self.unique_provoking && j == self.provoking);
        // Dry run: new slots this primitive needs.
        let c = primitive.corners;
        let new = (0..n)
            .filter(|&j| {
                own(j)
                    || (self.table.probe(c[j]).is_err() && !(0..j).any(|k| !own(k) && c[k] == c[j]))
            })
            .count();
        if subgroup.vertices.len() + new > self.vertex_limit
            || subgroup.primitives.len() >= self.primitive_limit
        {
            return false;
        }
        let mut slots = [0u8; 3];
        for j in 0..n {
            // Fits in u8: vertex_limit ≤ 256, and this slot is below it.
            let next = subgroup.vertices.len() as u8;
            slots[j] = if own(j) {
                subgroup.vertices.push(c[j]);
                next
            } else {
                match self.table.probe(c[j]) {
                    Ok(slot) => slot,
                    Err(at) => {
                        self.table.insert(at, c[j], next);
                        subgroup.vertices.push(c[j]);
                        next
                    }
                }
            };
        }
        subgroup.primitives.push(slots);
        true
    }
}

impl Iterator for Subgroups<'_> {
    type Item = Subgroup;

    fn next(&mut self) -> Option<Subgroup> {
        let mut subgroup = Subgroup {
            first_primitive_id: 0,
            vertices: Vec::with_capacity(self.vertex_limit),
            primitives: Vec::with_capacity(self.primitive_limit),
            launch: self.launch,
        };
        self.table.clear();
        loop {
            let Some(primitive) = self.pending.take().or_else(|| self.next_primitive()) else {
                return (!subgroup.primitives.is_empty()).then_some(subgroup);
            };
            if subgroup.primitives.is_empty() {
                subgroup.first_primitive_id = primitive.id;
            }
            if !self.try_add(&mut subgroup, primitive) {
                // `subgroups` checked that one primitive fits an empty
                // subgroup, so this one is not empty.
                debug_assert!(
                    !subgroup.primitives.is_empty(),
                    "primitive fits no subgroup"
                );
                self.pending = Some(primitive);
                return Some(subgroup);
            }
        }
    }
}

#[cfg(test)]
mod tests;
