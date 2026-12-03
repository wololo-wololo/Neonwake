# Guest GPU command decoding (NW-18)

`nw_gpu::decode::decode(memory, queue, root, dwords)` reads one submitted PM4
buffer from canonical guest memory, follows its indirect buffers and returns the
commands in the order the command processor would see them. It is written from
public AMD PM4 packet layouts; no further RPS5E code was imported for it.

Decoding is not execution. A `Decoded` value is neither submitted nor
GPU-complete; those states belong to the [scheduler](GPU_SCHEDULING.md).

## Supported subset

| Packets | Result |
| --- | --- |
| `SET_CONFIG_REG`, `SET_SH_REG`, `SET_CONTEXT_REG`, `SET_UCONFIG_REG` | `SetRegisters`, checked against each space's size. Values are kept in `Decoded::data`. |
| `CLEAR_STATE` with command zero | `ClearState`. Compute (SH) registers are unaffected; push/pop are rejected. |
| `INDIRECT_BUFFER` | A call returns to the caller; a chain replaces the rest of the current buffer. Graphics reserves bit 23 (must be zero); compute requires that valid bit. Only size, chain and compute-valid controls are accepted. |
| `DISPATCH_DIRECT`, `DISPATCH_INDIRECT` | `Dispatch` with direct or indirect group counts, the program address from `COMPUTE_PGM_LO/HI`, the thread counts and wave32. On the graphics queue an indirect dispatch takes an offset from `SET_BASE` (index 1); on the compute queue it carries the argument address itself, and `SET_BASE` is rejected. |
| `INDEX_TYPE`, `INDEX_BASE`, `INDEX_BUFFER_SIZE`, `NUM_INSTANCES`, `DRAW_INDEX_AUTO`, `DRAW_INDEX_2`, `DRAW_INDIRECT`, `DRAW_INDEX_INDIRECT` | `Draw` with its vertex, index and argument ranges. |
| `WRITE_DATA` to memory | `WriteData` |
| `DMA_DATA` memory copy or fill | `Copy` or `Fill` |
| `WAIT_REG_MEM` on memory | `Wait` with its compare function, reference and mask |
| `RELEASE_MEM` bottom-of-pipe event, index 5, with no data, 32-bit or 64-bit data | `Release`: no interrupt, interrupt-only without data, or interrupt after write confirmation with data. Cache/DMA-wait/notification extensions are rejected. |
| `EVENT_WRITE` addressless flush | CS partial flush (index 4) on either queue; VS/PS partial flush (index 4) and VGT flush (index 0) on graphics. Sampling, timestamps, offload and other event types are rejected. |
| `ACQUIRE_MEM` (RDNA 7-dword form, all zero payload) | Ordering-only `Acquire`; cache/range actions are not modelled. |
| `NOP`, type-2 filler, `CONTEXT_CONTROL` with zero payload, `PFP_SYNC_ME` | No command. The last two are graphics queue only; context load/shadow changes are rejected. |

`Op::accesses()` lists every fixed guest range a command reads or writes. A
dispatch's program has no fixed length here, so only its start is reported.

## Strict failures

Every other packet, and every unsupported field value, fails with a `Reason` and
the buffer and dword offset of the packet. Nothing is skipped, and every packet
except `NOP` must have its exact payload length. In particular:

- **GPU-time decisions:** the predicate bit on any type-3 header, `SET_PREDICATION` and `COND_EXEC` depend on memory
  values when the GPU runs, so they are unsupported, as are timestamps in
  `RELEASE_MEM` and register-space waits and writes.
- **Missing state:** a dispatch without its program registers, a draw without an
  index type or instance count, and a graphics indirect command without `SET_BASE` fail
  with `MissingState`. Defaults are not guessed.
- **Graphics-only packets** on a compute queue fail with `WrongQueue`.
- **Draw initiators** must select the right index source; opaque draws and index
  counts beyond the declared buffer size are rejected.
- **Dispatch initiators** must enable the shader and set `FORCE_START_AT_000`,
  because `COMPUTE_START_*` isn't modelled. Only `ORDER_MODE` and `CS_W32_EN`
  may also be set. Thread counts must be 1 to 65,535 with no partial group.
- **Fields that change what memory is touched** are rejected rather than
  approximated: `WRITE_DATA` to one address, `DMA_DATA` without address
  increment, register address spaces or zero bytes, a register index in
  `SET_*_REG`, a `WAIT_REG_MEM` operation other than a plain wait, conditional
  release interrupts, and address bits above 47.
- **Unmodelled addressing/state:** indirect DMA source/destination offsets,
  nonzero indirect-draw register destinations, indirect-buffer VMID and other
  controls, context load/shadow masks, state push/pop and acquire cache/range
  fields are rejected. Accepted indirect draws use register locations zero.
- **Discarded controls:** header filter controls, extra index/draw modes,
  write-confirm/engine/cache controls and DMA synchronization modes are rejected.
  Waits use the plain memory-space form; their poll interval is a scheduling
  hint, not a change to the comparison. Release interrupt timing is determined
  by whether a write is present, and no context/notification payload is accepted.

## Fetch timing

Command memory is read once, when `decode` runs. The caller must therefore decode
a submission only at its fetch point: after any earlier GPU work that writes its
command buffers has published to canonical memory. Within one submission:

- fetching a buffer from bytes an earlier packet writes fails with
  `GpuProducedCommands`;
- writing bytes of a buffer that was already fetched fails with `WritesCommands`;
- fetching any buffer, called or chained, after a dispatch or draw fails with
  `FetchAfterShaderWork`. A shader may write any memory, and which memory isn't
  known until it has been compiled and run.

Hazards use canonical backing identity and byte offsets, including nonzero
offset aliases and ranges crossing several mappings. The complete mapping table
is frozen for the decode. Each fetched mapping retains a nonblocking read lease;
earlier command backings cannot change through CPU aliases or GPU publication
while later buffers are fetched. Contention fails with `Busy`, without waiting
while holding other leases. Missing mappings and inaccessible command bytes or
write destinations fail explicitly. All guards are released on return or error.

This establishes a coherent decode-time snapshot, not an execution reservation.
The returned IR holds no leases: integration must provide ordering and ownership
when it later executes the commands. A graphics submission that chains to its next buffer after a draw is
rejected today. Lifting it needs execution-time fetch, which is not
implemented.

## Limits and cost

| Limit | Value |
| --- | --- |
| Call depth | 1: the submitted buffer may call, a called buffer may only chain. This matches the command processor's two buffer levels. |
| Chains | A chain back to a buffer (address and size) already chained to at the same call level is a `ChainCycle`. Each call starts a new level, so calling one chained buffer twice is fine. |
| Dwords fetched per submission | 4,194,304 (16 MiB), checked before each read |
| Buffers per submission | 4,096, checked before each read |
| Indirect buffer size | The packet's 20-bit size field, so under 1,048,576 dwords; the submitted root instead uses the total dword cap |
| Complete mapping table | 65,536 entries, checked before enumeration |
| Translated mapping spans | 65,536 cumulatively across fetches and writes, charged before each span |

For M mappings, D fetched dwords, B buffers, W written ranges and S translated
mapping spans, decoding takes O(M + D + (B + W) log M + S log S) time and
O(M + D + S) memory. Translation starts with a binary search and walks only the
touched views. Fetched and written offsets are kept in merged interval sets per
backing: each overlap query is O(log n) and each insert is amortized O(log n).
Register writes cost O(1) per value. There is no recursion: nested
buffers use an explicit stack, and each level keeps its own chain targets.

Memory is the commands and data produced, which are O(D), plus the words of at
most two buffers at once: a buffer's words are dropped once it has been decoded,
and `Decoded::buffers` keeps only each buffer's guest range. One read buffer is
reused for every fetch.

## Evidence

`crates/nw-gpu/tests/decode.rs` covers every supported packet, each strict
failure and rejected field, call/chain/depth/cycle handling (including one
chained buffer called twice), both budgets at their boundaries, fetches after
shader work, and self-produced or self-modified commands. The interval set is
checked against a naive model on 12,800 random operations.

On the author's pre-review revision, 40 deliberate mistakes were made in the decoder, one at a time, and a test
failed for each. They include every check named above, each payload length,
each field width and each queue restriction.

Measured on Windows x86-64 in release, with n disjoint writes followed by n - 1
calls (so B = W = n), best of 20 runs:

| n | Dwords | Time | Per packet |
| --- | --- | --- | --- |
| 256 | 2,300 | 87 µs | 170 ns |
| 1,024 | 9,212 | 441 µs | 215 ns |
| 4,096 | 36,860 | 1,805 µs | 220 ns |

Those timings describe the author's pre-canonical-hazard revision. The corrected
translation path additionally has deterministic growth checks for 256, 1,024 and
4,096 adjacent views: respectively 256/1,024/4,096 translated spans and retained
read leases, copying 1,024/4,096/16,384 bytes. Both new budgets are checked at
their boundary. Fragmented ranges cannot multiply decode work without consuming
the cumulative span budget.

Review regressions in `tests/canonical_memory.rs`, `tests/packet_modes.rs` and
`src/decode/memory/tests.rs` cover both alias hazard directions, distinct backing
identities, nonzero offsets, adjacent disjoint ranges, cross-view copies and
writes, holes, permissions, busy writers and guard release. Sixteen additional
mutations were caught: guest-VA hazard keys, dropped backing offsets, missing
write permission, early lease release, missing span cap, ignored predication,
indirect DMA acceptance, the wrong graphics valid bit, header/write/index/draw/DMA
controls, release cache/notification fields and event controls. The two alias and
six packet-mode regression tests failed before their respective fixes. Separate
release and event regressions also failed before their fixes; the event matrix
checks both queues, all 64 event kinds and all 16 event indices.

Packet field semantics were checked against AMD's public
[command builder](https://github.com/GPUOpen-Drivers/pal/blob/dev/src/core/hw/gfxip/gfx9/gfx9CmdUtil.cpp)
and [packet layouts](https://github.com/GPUOpen-Drivers/pal/blob/dev/src/core/hw/gfxip/gfx9/chip/gfx9_plus_merged_f32_pfp_pm4_packets.h).
The fixes use independently written checks and authored fixtures.

## NGG stage registers

`nw_gpu::ngg` decodes the NGG primitive-shader stage of a draw for #88. The
decoder itself still keeps no graphics register state. `NggRegisters::apply`
folds its `SetRegisters` commands and `CLEAR_STATE` into the eleven registers
below, and `NggStage::decode` validates them. `CLEAR_STATE` makes the context
registers missing, because their defaults are chosen by the driver. SH and
uconfig values are kept. A register that is missing fails with
`NggError::Missing`. A value outside the subset fails with
`NggError::Unsupported`, which names the register, the field and its value.
Nothing is defaulted.

Offsets and fields come from Mesa's
[`gfx103.json`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/main/src/amd/registers/gfx103.json).
Their meanings come from Mesa's NGG programming: radeonsi
`gfx/si_state_shaders.cpp` (`gfx10_shader_ngg`), radv `radv_cmd_buffer.c`
(`radv_emit_vgt_shader_config_gfx6`), radv `radv_shader.c` and
`ac_shader_util.{c,h}`.

| Register (space, offset; byte address) | Decoded | Rejected |
| --- | --- | --- |
| `SPI_SHADER_PGM_RSRC1_GS` (SH 0x08A; 0xB228) | `VGPRS`: (n + 1) × 8 in wave32, × 4 in wave64. `GS_VGPR_COMP_CNT` | `PRIV`; bits 22 and 28; wave32 `VGPRS` > 31 (more than 256 VGPRs) |
| `SPI_SHADER_PGM_RSRC2_GS` (SH 0x08B; 0xB22C) | `USER_SGPR` \| `USER_SGPR_MSB` << 5, at most 32. `ES_VGPR_COMP_CNT`. `LDS_SIZE` × 512 bytes, at most 64 KiB | `SCRATCH_EN`, `TRAP_PRESENT`, `EXCP_EN`, `OC_LDS_EN`, `SHARED_VGPR_CNT` |
| `VGT_SHADER_STAGES_EN` (context 0x2D5; 0x28B54) | `GS_W32_EN` (wave size), `GS_EN`, `GS_FAST_LAUNCH` = 1, `PRIMGEN_PASSTHRU_EN`/`_NO_MSG` | `PRIMGEN_EN` = 0 (legacy pipeline); `LS_EN`, `HS_EN`, `DYNAMIC_HS` (tessellation); `VS_EN`, `DISPATCH_DRAW_EN`, `NGG_WAVE_ID_EN`; fast launch 2 or 3; `ES_EN` other than 2 (ES_STAGE_REAL), or other than 0 with fast launch; fast launch without `GS_EN`; passthrough with `GS_EN` or fast launch, or `NO_MSG` without passthrough; bits 27-31 |
| `GE_CNTL` (uconfig 0x25B; 0x3096C) | `PRIM_GRP_SIZE`, `VERT_GRP_SIZE` (1-256), `BREAK_WAVE_AT_EOI` | 0 or > 256; bits 20-31 |
| `GE_NGG_SUBGRP_CNTL` (context 0x2D3; 0x28B4C) | `PRIM_AMP_FACTOR` (1-256), `THDS_PER_SUBGRP` (0-256, kept as written) | out of range; bits 18-31 |
| `GE_MAX_OUTPUT_PER_SUBGROUP` (context 0x1FF; 0x287FC) | `MAX_VERTS_PER_SUBGROUP` (1-256) | out of range; bits 10-31 |
| `VGT_GS_ONCHIP_CNTL` (context 0x291; 0x28A44) | `ES_VERTS_PER_SUBGRP`, `GS_PRIMS_PER_SUBGRP` (1-256), `GS_INST_PRIMS_IN_SUBGRP` (`GS_PRIMS` to 256) | out of range |
| `VGT_PRIMITIVE_TYPE` (uconfig 0x242; 0x30908) | Every named `DI_PT_*` type | `NONE`, unused codes, `PATCH`, `TRI_WITH_WFLAGS`; bits 6-31 |
| `VGT_GS_OUT_PRIM_TYPE` (context 0x29B; 0x28A6C) | `OUTPRIM_TYPE` 0-3. `OUTPRIM_TYPE_1..3` are unused without per-stream types | `UNIQUE_TYPE_PER_STREAM`; other types; bits 6, 7, 14, 15, 28-30 |
| `PA_CL_VTE_CNTL` (context 0x206; 0x28818) | Clip (`VTX_W0_FMT` and all six `VPORT_*_ENA`) or window (`VTX_XY_FMT`, `VTX_Z_FMT`) positions. `PERFCOUNTER_REF` is ignored | Any other combination; bits 6, 7, 12-31 |
| `PA_SU_SC_MODE_CNTL` (context 0x205; 0x28814) | `PROVOKING_VTX_LAST` | Nothing: the other fields are rasterizer state |

Decisions:

- **Limits of 256.** Mesa's NGG workgroup holds at most 256 threads and 256
  output vertices (`ac_ngg_compute_subgroup_info`). Larger encodings are
  rejected, not clamped.
- **No total SGPR count.** GFX10+ allocates SGPRs without a register field.
  radv writes `RSRC1.SGPRS` only before GFX10, so that field isn't read. The
  user SGPR count is what a translation's entry layout needs.
- **`SPI_SHADER_PGM_RSRC3_GS` and `RSRC4_GS` are not read.** Their fields are
  CU masks, wave limits, a FIFO depth and late allocation. Those choose where
  and how fast waves run, not what a program computes.
- **Primitive types are data.** Every named input type decodes. Whether a type
  can be lowered is for the mesh lowering to decide.
- **The wave size type joins #89.** `ngg::WaveSize` matches #89's
  `waves::WaveSize`, and becomes a re-export of it once #89 merges.

The stage reaches the compiler as `module_cache::Lowering::Mesh { ngg }`. Every
field is part of the variant key. `ModuleCache::module` checks that the
translation is a geometry stage in the stage's wave size
(`Error::NggStage`/`Error::NggWaveSize`). It then fails with
`Error::MeshNotImplemented` until #88's lowering exists, and caches nothing.

Costs: `NggRegisters::apply` is O(1) per command. It checks each of the eleven
registers against the written range once, however long the range is.
Folding a submission therefore costs O(C) for C commands. `NggStage::decode`
is O(1) time and memory. The new cache-key field compares in O(1).

Tests: `src/ngg/tests.rs` checks each field at its boundaries, every reserved
bit and unmodelled field, every input and output type code, every
viewport-control combination and register-range folding. `tests/ngg.rs`
decodes stages from authored PM4 streams, including across `CLEAR_STATE`. In
`nw-shader`, `tests/module_cache.rs` checks the request and that every field
makes a distinct key.

## NGG subgroup formation

`nw_gpu::ngg::subgroup` is the host side of the geometry engine for #88's
mesh path (`docs/NGG_CONTRACT.md` §1, §2, §6, §7, §9.2 and §9.11).
`Former::new` copies the formation fields out of an `NggStage`.
`subgroups(&former, draw, max_threads)` then returns an iterator over the
subgroups of one instance. For each input primitive, in order, it assigns
ES vertex slots and packs the primitive into a subgroup. Each `Subgroup`
holds its vertex ids, its primitives as slot triples and its first
primitive id. It derives `gs_tg_info` (s2), the `merged_wave_info` (s3) of
each wave, the `exp prim` value, and the v0-v8 launch VGPRs of each thread
for a given instance id (`launch_vgprs(thread, instance)`).

The draw is an index slice (8, 16 or 32 bits, little-endian, at least
`count` indices) or an auto draw, plus an instance count. An instance count
of 0 forms nothing; what the guest hardware does with `NUM_INSTANCES = 0`
is unverified. The restart value and `NGG_DISABLE_PROVOK_REUSE` are not
decoded yet, so the caller passes them. The restart value is compared with
each raw index zero-extended to 32 bits, so for 8- and 16-bit indices the
caller passes it masked to the index width
(`VGT_MULTI_PRIM_IB_RESET_INDX & 0xFF` or `& 0xFFFF`). Supported inputs are point, line and triangle lists, line and
triangle strips, and triangle fans. All other types are rejected by name
(`SubgroupError::Input`). So are wave32, fast launch, `GS_EN`,
`PRIM_AMP_FACTOR` ≠ 1, an output type that isn't the input's class, an
index slice that is too short, and limits that cannot hold one primitive.

Decisions:

- **Limits.** A subgroup holds V ≤ min(`ES_VERTS_PER_SUBGRP`,
  `VERT_GRP_SIZE`, `MAX_VERTS_PER_SUBGROUP`, T_max) vertices and P ≤
  min(`GS_PRIMS_PER_SUBGRP`, `PRIM_GRP_SIZE`, T_max) primitives, with T_max
  capped at 256. Because: threads are max(V, P) for an NGG VS (contract §6),
  so T ≤ T_max holds by construction. Packing is greedy. The primitive that
  doesn't fit starts the next subgroup; none is dropped
  (`vertex_limit_breaks_before_the_primitive_that_does_not_fit`,
  `random_draws_match_the_reference`).
- **Vertex order.** With the first vertex provoking, primitives use
  Vulkan's vertex order: triangle i of a strip is (i, i+1+i%2, i+2−i%2) and
  of a fan (i+1, i+2, 0). With the last vertex provoking, that triple is
  rotated cyclically so the provoking vertex v_{i+2} is last: (i+i%2,
  i+1−i%2, i+2) and (0, i+1, i+2). Lines and lists keep their order.
  Because: radv relies on the hardware for provoking-vertex correctness, so
  the GE must present the provoking vertex where `PROVOKING_VTX_LAST` reads
  it, and a cyclic rotation keeps the winding [inference]. The mesh
  lowering's rotation (contract §9.10) then works on this order. The test
  oracle builds Vulkan's triple and rotates it
  (`provoking_last_puts_the_provoking_vertex_last`,
  `random_draws_match_the_reference`).
- **Restart** ends assembly for every type. An incomplete list primitive is
  dropped. Primitive ids keep counting across restarts and start again at 0
  for each instance, as Vulkan's `PrimitiveId` does
  (`restart_ends_the_run_and_keeps_counting_ids`).
- **Instances are a dispatch dimension.** Subgroups are formed once, for
  one instance, and each is dispatched once per instance. Only the ES
  instance id (v8) depends on the instance. Because: every instance reads
  the same indices, starts with an empty reuse table and restarts its
  primitive ids, and no primitive spans two instances, so every instance
  forms the same subgroups. The cost no longer depends on the instance
  count (`instances_are_a_dispatch_dimension`: a quad drawn u32::MAX times
  forms one subgroup). No subgroup holds two instances, which is valid
  with or without `BREAK_WAVE_AT_EOI`. Limit: a tiny instanced mesh uses
  few lanes per subgroup (a quad uses 4 of 64). Packing several instances
  per subgroup waits for performance data from the lowering.
- **Unloaded and unknown VGPRs are 0.** This covers registers above
  `GS_VGPR_COMP_CNT` or `ES_VGPR_COMP_CNT`, the user VGPRs v6-v7, v3 (no GS
  instancing; edge flags only matter in polygon mode, which the mesh path
  rejects), v4 (adjacency only) and the `exp prim` edge and null bits.
  `PRIMITIVEID_EN` is not decoded, so v2 holds the id whenever
  `GS_VGPR_COMP_CNT` ≥ 2.
- **Provoking reuse.** With `unique_provoking`, each primitive's provoking
  vertex gets a new slot that never enters the reuse table
  (`unique_provoking_gives_each_provoking_vertex_its_own_slot`).

- **Broken invariants fail, not hang.** A reuse-table probe stops after
  512 entries (`unreachable!`: at most 256 are live), and a subgroup that
  would be yielded empty fails a debug assertion.

Costs: `Former::new` and `subgroups` are O(1). Iterating a draw is O(n)
expected time for n indices, whatever the instance count; each launch
value is O(1). Memory is O(1) besides the
subgroup being built, which holds at most 256 vertices and 256 primitives.
Vertex reuse is a 512-entry linear-probe table with at most 256 live
entries. A generation stamp clears it in O(1) per subgroup. A lookup is O(1)
expected and at most 256 probes, so adversarial indices still cost O(n).
The ignored `formation_throughput` test (release) measured 14-15 ns per
primitive on a triangle-list grid at 10K, 100K and 1M indices.

## Not done yet

- Connecting decoded commands to synthetic replay, then to the runtime's
  submission and flip imports.
- Fetching GPU-produced command buffers after their dependencies.
- Predication, conditional execution, queries, flips and the rest of the packet
  set.
- Compute queue specifics beyond its indirect dispatch form and rejecting
  graphics-only packets.
- Fetching buffers after shader work (see "Fetch timing").
