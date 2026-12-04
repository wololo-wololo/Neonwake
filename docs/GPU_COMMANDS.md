# Guest GPU command decoding (NW-18)

`nw_gpu::decode::decode(memory, queue, root, dwords)` reads one submitted PM4
buffer from canonical guest memory, follows its indirect buffers and returns the
commands in the order the command processor would see them. It is written from
public AMD PM4 packet layouts; no further RPS5E code was imported for it.

Decoding is not execution. A `Decoded` value is neither submitted nor
GPU-complete; those states belong to the [scheduler](GPU_SCHEDULING.md).

`nw_gpu::decode::Decoder` decodes a stream of submissions with the same result
as `decode`, reusing its buffers between them. It also keeps a shadow register
file, a pipeline key for each draw and dispatch, and per-submission counters
(see "Shadow registers and pipeline keys" and "Decode cost" below). `decode`
is a one-shot `Decoder` without the shadow register file or keys, which it
couldn't return.

## Supported subset

| Packets | Result |
| --- | --- |
| `SET_CONFIG_REG`, `SET_SH_REG`, `SET_CONTEXT_REG`, `SET_UCONFIG_REG` | `SetRegisters`, checked against each space's size. Values are kept in `Decoded::data` and written to the shadow register file. |
| `CLEAR_STATE` with command zero | `ClearState`. Context registers become unwritten in the shadow; their defaults aren't guessed. Other registers are unaffected; push/pop are rejected. |
| `INDIRECT_BUFFER` | A call returns to the caller; a chain replaces the rest of the current buffer. Graphics reserves bit 23 (must be zero); compute requires that valid bit. Only size, chain and compute-valid controls are accepted. |
| `DISPATCH_DIRECT`, `DISPATCH_INDIRECT` | `Dispatch` with direct or indirect group counts, the program address from `COMPUTE_PGM_LO/HI`, the thread counts, wave32 and the `COMPUTE_PGM_RSRC3` shared-VGPR count (`None` when the submission did not write that register; see [WAVE_LOWERING.md](WAVE_LOWERING.md)). On the graphics queue an indirect dispatch takes an offset from `SET_BASE` (index 1); on the compute queue it carries the argument address itself, and `SET_BASE` is rejected. |
| `INDEX_TYPE`, `INDEX_BASE`, `INDEX_BUFFER_SIZE`, `NUM_INSTANCES`, `DRAW_INDEX_AUTO`, `DRAW_INDEX_2`, `DRAW_INDIRECT`, `DRAW_INDEX_INDIRECT` | `Draw` with its vertex, index and argument ranges. |
| `WRITE_DATA` to memory | `WriteData` |
| `DMA_DATA` memory copy or fill | `Copy` or `Fill` |
| `WAIT_REG_MEM` on memory | `Wait` with its compare function, reference and mask |
| `RELEASE_MEM` bottom-of-pipe event, index 5, with no data, 32-bit or 64-bit data | `Release`: no interrupt, interrupt-only without data, or interrupt after write confirmation with data. Cache/DMA-wait/notification extensions are rejected. |
| `EVENT_WRITE` addressless flush | CS partial flush (index 4) on either queue; VS/PS partial flush (index 4), and VGT flush and the color/depth metadata flush-and-invalidate events (`FLUSH_AND_INV_CB_META`, `FLUSH_AND_INV_DB_META`, index 0) on graphics. Sampling, timestamps, offload and other event types are rejected. |
| `NOP` carrying the builder's flip | `Flip`, graphics queue only: the host-defined flip packet of `nw_gpu::builder` (signature `NWFL`, display, buffer index, mode, argument). A signed NOP of any other length is `Malformed`. A flip is not shader work. |
| `ACQUIRE_MEM` (RDNA 7-dword form) with zero coherence control, a 16-bit poll interval, `GCR_CNTL` within `nw_gpu::builder::ACQUIRE_CACHE` (the GLM metadata, GLK scalar, GLV vector, GL1 and GL2 cache invalidations, the GL2 write-back, the GL1/GL2 range-only forms and the reverse order) and a coherence range that is all of memory (`WHOLE_MEMORY`) or lies inside the 48-bit address space | `Acquire`: one full memory barrier in command order, either queue. The range and cache actions are a subset of it, so they are not kept. Any other coherence control, cache bit (discards, unsequenced, forward order, physical addresses, instruction-cache invalidation, metadata and scalar write-backs, reserved bits) or poll-interval bit is `UnsupportedField`; a range past the address space is `AddressOverflow`. An empty range is accepted anywhere inside it, since the barrier is whole either way (the builder never writes one at a non-zero base). |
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
  controls, context load/shadow masks, state push/pop and acquire coherence
  controls and cache actions outside the modelled set are rejected.
  Accepted indirect draws use register locations zero.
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
most two buffers at once: one words buffer per call level, overwritten by the
next buffer at that level. `Decoded::buffers` keeps only each buffer's guest
range. One read buffer is reused for every fetch, and one span list for every
address translation. The read buffer retains its initialized high-water length:
only a newly grown tail is zero-filled, and each fetch reads and converts exactly
its requested prefix. Equal or smaller fetches avoid a redundant zero-fill pass;
they still require a complete successful canonical read before decoding.
A reused `Decoder` keeps its buffers at their largest size:
after a maximum-size submission, up to about 48 MiB of read and word buffers
(16 MiB each) plus the largest output.

## Shadow registers and pipeline keys

Every `SET_*_REG` value is written to a shadow of all four register spaces:
21,504 registers, 84 KiB of values plus a written bit each. The decoder reads
`COMPUTE_NUM_THREAD_*` and `COMPUTE_PGM_LO/HI` from it, and
`Decoder::register` returns a register's value at the end of a decode. Each
submission starts with every register unwritten, as before: a dispatch whose
program was set only by an earlier submission still fails with `MissingState`.

Registers are partitioned into groups, each with a dirty bit. A write marks its
group dirty if it changes a register's value or writes it for the first time.
Rewriting the current value does nothing. At each draw or dispatch the dirty
groups are rehashed and the key is updated. The key is the wrapping sum of every
group's hash, so a group's old hash is subtracted and its new one added.
`Decoder::pipeline_keys` lists the key of each draw and dispatch with its
command index. It is empty after a failed decode.

| Group | Registers (offsets in their space) |
| --- | --- |
| depth-stencil | context 0x000–0x01F, 0x10B–0x10E, 0x200–0x201, 0x203 |
| scissor | context 0x080–0x08D, 0x090–0x0D3 (window and per-viewport scissors, depth ranges) |
| viewport | context 0x10F–0x16E (16 viewport transforms) |
| clip-planes | context 0x16F–0x186 |
| blend | context 0x08E–0x08F, 0x105–0x108, 0x1E0–0x1E7, 0x202 |
| raster | context 0x204–0x20F, 0x280–0x2FF |
| pixel-interface | context 0x191–0x1C5 (pixel shader inputs and export formats) |
| render-targets | context 0x318–0x38F |
| ps/vs/gs/hs-program | SH: each stage's 64-register block except its user data (GS includes ES, HS includes LS) |
| ps/vs/gs/es/hs/ls-user-data | SH: each stage's 32 user-data registers, in four groups of 8 |
| compute-program | SH 0x200–0x23F |
| compute-user-data | SH 0x240–0x24F, in two groups of 8 |
| primitive | uconfig 0x240–0x25F (primitive type, index type, instances) |
| other | every remaining register, in its aligned 64-register chunk |

Ranges follow AMD's public GFX10 register map. A wrong boundary only moves a
register to another group: every register belongs to exactly one group, so the
key covers all state regardless. State that usually changes per draw (user
data, viewports) is in small groups, so a draw rehashes few registers. Unnamed
registers are chunked so a write to one rehashes at most 64 values.

A draw's key covers every register except compute SH registers. A dispatch's
key covers every register except context and graphics SH registers. Config and
uconfig registers count for both. An unwritten register hashes differently from
a written zero. Equal state gives equal keys. Different state gives different
keys up to 64-bit hash collisions, so a cache that must never alias two states
has to confirm a hit.

The key is deliberately conservative: it includes user data and surface
addresses, which a pipeline doesn't depend on. Narrowing it waits for the
binding model (#111's next slice), which decides what is bound per draw.

## Decode cost

`Decoder::stats` returns per-submission counters: wall time, packets, buffers,
dwords, draws, dispatches, register values written, groups rehashed and reused
buffer growths. Only the time is nondeterministic.

For G = 376 groups:

| Operation | Cost |
| --- | --- |
| Register value | O(1): one store, one compare and two bit sets |
| Draw or dispatch | O(G/64 + members of the dirty groups). A named group has at most 140 registers and a chunk at most 64. |
| `CLEAR_STATE` | O(G/64 + members of the touched context groups) |
| Start of a submission | O(G/64 + members of the groups the previous submission wrote), to unwrite them |
| `Decoder::new` | O(R) for R = 21,504 registers: one zeroed allocation. The unwritten state's group hashes are computed at compile time. |

The rehashing is bounded by the registers written since the last draw, times at
most 140, and by R.

In steady state a reused `Decoder` allocates nothing for register writes, draws
and dispatches. Commands, data, keys, buffer ranges and fetched words go into
buffers kept from the previous submission. A submission of one buffer without
memory writes still allocates five times, whatever its size: the mapping
snapshot, the span list, and one node each of the lease map, the fetched-backing
map and that backing's interval set. More fetched buffers and chains add map
and set nodes. `WRITE_DATA`, `DMA_DATA` and `RELEASE_MEM` destinations grow the
written-range sets, with amortized O(1) allocations per new disjoint range.

`Stats::buffer_growths` counts reallocations of the decoder's output, key, word
and read buffers. It is zero once the decoder has seen a submission with at
least as many dwords per call level, packets, values, draws and dispatches.
Process-wide allocations are counted by the test binary's allocator.

`tests/decode_cost.rs` checks the following:
- The one-shot decoder's output on 2,000 random authored submissions matches a
  digest recorded from the decoder before #111, strict failures included.
- A reused `Decoder` returns the same results and keys as a fresh one. This
  holds on that corpus and on 2,000 more submissions with chains, calls from
  called buffers, indirect draws and dispatches, DMA and releases.
- The counters of an authored frame are exact.
- A steady-state frame of 1,000, 4,000 or 16,000 draws makes the same five
  allocations, with no buffer growth.

`src/decode/state/tests.rs` checks that the incremental keys equal a full
recompute across 200,000 random writes, resets, clears and key reads.

The benchmark decodes an authored frame. Per draw it writes four pixel
user-data registers and issues `DRAW_INDEX_2`. It also changes blend every 4th
draw, the viewport every 16th and the pixel program every 64th, and dispatches
every 32nd. Run it in release:

```powershell
cargo test --release -p nw-gpu --test decode_cost -- --ignored --nocapture
```

These measurements are CPU-only, on an AMD Ryzen 5 7600 under Windows 11, in
release. Each value is the p50 of 500 decodes after 50 warm-up decodes. A
one-shot result is dropped after its time is taken, as in the pre-#111
benchmark. The pre-#111 decoder was built from the same benchmark with the
earlier source, and the two binaries ran one after the other, three times.
This table is the last pair of runs. Other work was running on the host, and
single runs varied by up to 1.5x.

| Draws (packets) | Before: one-shot | After: one-shot | After: reused `Decoder` | Allocations per frame: before / one-shot / reused |
| --- | --- | --- | --- | --- |
| 1,000 (2,364) | 100 µs | 93 µs | 57 µs (57 ns/draw) | 32 / 32 / 5 |
| 4,000 (9,442) | 373 µs | 334 µs | 229 µs (57 ns/draw) | 36 / 36 / 5 |
| 16,000 (37,754) | 1,220 µs | 1,154 µs | 914 µs (57 ns/draw) | 40 / 40 / 5 |

One-shot `decode` keeps no shadow register file and no keys, which it couldn't
return. It reads the compute registers it needs from a small per-submission
array, as before #111. Its allocations equal the pre-#111 counts, asserted by
`one_shot_decoding_builds_no_shadow`, and its time is at or below the old
decoder's. A reused `Decoder` costs about 24 ns per packet, also shadowing
every register and computing a key per draw, with 1.33 groups rehashed per draw
in this frame. Its allocations per frame no longer grow with the frame.

## Per-operation register authority (#142)

A draw or dispatch runs with the registers as they stood when the command
processor reached it, not with the submission's final values.
`nw_gpu::ordered::Ordered::new(&decoded)` indexes every `SetRegisters` value
once, by register, keeping each register's writes in command order.
`Ordered::register(command, space, offset)` then returns the value that
register held at `command`: the last write by an earlier command, or `None`
when there was none. A context register is unwritten again after a
`ClearState`, whose defaults are not guessed. Later writes never reach an
earlier command.

`Ordered::compute_launch(command)` gathers one dispatch's launch from that
view: program, groups, threads, wave size and shared-VGPR count (from the
`Dispatch` command), `COMPUTE_PGM_RSRC1` (float mode), and from
`COMPUTE_PGM_RSRC2` the user-SGPR count, the enabled workgroup-ID SGPRs, the
thread-ID VGPR count and the LDS size (512-byte blocks, as Mesa's public
gfx7+ compute code uses), plus each user-data word. Missing RSRC1, RSRC2 or
any user-data word the program receives fails with `MissingState`.
Scratch, trap handlers, exception enables, the thread-group-size SGPR,
`TIDIG_COMP_CNT` 3 and reserved bit 31 fail with `Unsupported`, as do RSRC1's
privileged, debug and user-debug modes and its reserved bits 28:27: each changes
the launch in a way nothing models yet. Field positions follow Mesa's public
gfx10.3 register database.

| Operation | Cost |
| --- | --- |
| `Ordered::new` | O(V log V) time and O(V) memory for V register values, plus O(C) for C commands |
| `Ordered::register` | O(log V) |
| `Ordered::compute_launch` | O(log V): at most 18 lookups |

Nothing is allocated per draw or dispatch, and a launch is a fixed-size
value. `src/ordered/tests.rs` compares every lookup with an in-order replay
on 300 random submissions (over a million lookups), including collisions,
clears and every space. It checks launch refusals and that a frame of
1,000, 4,000 and 16,000 dispatches with four user-data writes each indexes
exactly one entry per value. `tests/ordered.rs` decodes an authored
submission whose three dispatches change program, user data, threads, wave
size and launch inputs between them and checks each launch. Seven
deliberate mutations (lookup boundary, unstable sort, clear direction, axis
order, LDS granularity, clear scope, a dropped refusal) were each caught.

### Guest draws

`Ordered::graphics_launch(command)` gathers one draw's launch the same way
(`src/graphics.rs`, offsets from Mesa's gfx10.3 register database): the
passthrough NGG vertex program (`SPI_SHADER_PGM_*_ES`, `RSRC1/2_GS`,
`USER_DATA_GS`), the pixel program (`*_PS`), their wave sizes, the pixel
launch VGPRs, the interpolant and export counts, the linear color target,
the viewport and the intersection of every enabled scissor with the target,
and the cull state. The modelled shape is:

- `VGT_SHADER_STAGES_EN`: ES as the primitive shader and `PRIMGEN_EN`, no
  LS, HS, GS, VS, fast launch or `NO_MSG`. With `PRIMGEN_PASSTHRU_EN` the
  program is a passthrough vertex program; without it, a full NGG program
  (#88), whose stage `GraphicsLaunch::ngg` carries as `nw_gpu::ngg` decodes
  it from the NGG registers (each missing one named), LDS included;
- no scratch, trap or exception in either stage, and no LDS in a
  passthrough or pixel program;
- `SPI_PS_INPUT_ENA` equal to `SPI_PS_INPUT_ADDR`, among the perspective and
  linear centers and the x and y position, with at least one barycentric;
  `SPI_BARYC_CNTL` 0; each `SPI_PS_INPUT_CNTL_k` reading param k plainly;
  `NUM_INTERP` within the exported params;
- 32-bit ABGR color export to target 0 only, position export 4, no Z;
- one target: `CB_COLOR0` linear, `COLOR_8_8_8_8` UNORM in RGBA or BGRA
  order, pitch equal to its width (a multiple of 64), one sample, no
  compression, `ROUND_MODE` 0 (round to nearest, the UNORM conversion of
  `docs/GPU_SCHEDULING.md`, Guest draws) and `SIMPLE_FLOAT` 1 (the only
  value Mesa sets; what 0 changes is undocumented); `BLEND_CLAMP` and
  `BLEND_BYPASS` are accepted, as they act only on blending;
  `CB_TARGET_MASK` and `CB_SHADER_MASK` 0xF; ROP copy; no
  blending, depth, stencil, alpha-to-mask, MSAA, conservative raster or VRS;
- the viewport transform on every axis with D3D clip space and linear
  attribute clipping, pixel centers at .5, and every enabled scissor inside
  the viewport (the guest's guard band would otherwise show);
- triangle lists with `GE_MIN/MAX_VTX_INDX` 0 and ~0, no index offset or
  primitive restart, and 16- or 32-bit indices.

Every register read must have been written (a `ClearState` unwrites the
context registers, whose defaults are not guessed), and every other field
of a read register is refused by name (`Unsupported { field }`).
`src/graphics/tests.rs` checks the modelled launch, each refusal's name,
that later writes and cleared state do not reach a draw, that bits which
only shape waves leave the launch unchanged, and the scissor intersection.

Not modelled yet: indirect draws, 8-bit indices, other primitive types,
the full NGG outputs beyond slice 1 of the mesh lowering (#88: clip and cull
distances, point size and points, POS1-4, window-space positions, primitive
parameters and wave32, each refused by name), depth and stencil targets,
blending, MSAA, tiled
or compressed targets, other formats, more than one target, and subpixel
precision beyond the host's own. Triangle edge state must be explicitly
programmed with `PA_SC_EDGERULE.ER_TRI = 0xA` (left/top included, right/bottom
excluded), the RADV convention; other triangle masks refuse. Vulkan permits
implementation-dependent boundary ownership, so the exact pixel-center edge
oracle in `tests/draw.rs` is a device acceptance gate, not evidence for every
vendor. Cross-vendor boundary equivalence remains unverified.

`nw_gpu::authoring` builds the packets of these fixtures. It is shared with
the Vulkan executor's tests and holds only self-authored encodings of the
subset above.

## Evidence

`crates/nw-gpu/tests/decode.rs` covers every supported packet, each strict
failure and rejected field, call/chain/depth/cycle handling (including one
chained buffer called twice), both budgets at their boundaries, fetches after
shader work, and self-produced or self-modified commands. The interval set is
checked against a naive model on 12,800 random operations.

`crates/nw-gpu/tests/flip.rs` decodes the builder's flip between other
commands (an unsigned NOP of the same length stays skipped), refuses it on the
compute queue and at any other length, and fetches a called buffer after it,
since a flip is not shader work, and decodes every builder packet (each
event, the stall, and padding of 1 to 0x4001 dwords over a stale flip on both
queues) as its command, including the compute barrier (the compute partial
flush, then an acquire over all of memory or a range) on both queues.
`tests/event_modes.rs` pins the accepted event set over both queues, all 64
event types and all 16 indices. `tests/packet_modes.rs` pins the acquire:
every `GCR_CNTL` bit, coherence-control bit and poll-interval bit alone on
both queues, and ranges at and past the end of the address space.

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

`nw_gpu::ngg` decodes the NGG primitive-shader stage of a draw for #88, following
the [guest NGG contract](NGG_CONTRACT.md). The command decoder itself still keeps
no graphics register state:

- `NggRegisters::apply` folds the twenty registers below from `SetRegisters`
  commands and `CLEAR_STATE`. Fold only **graphics-queue** submissions: compute
  SH writes belong to another pipe.
- `CLEAR_STATE` puts every context register in a `Cleared` state that reads as
  its clear-state value (`NggRegister::clear_state`). SH and uconfig values are
  kept. See "Clear state" below.
- `NggStage::decode` validates the registers. A register never written nor
  cleared fails with `NggError::Missing`. A reserved, invalid or unmodelled
  value fails with `NggError::Unsupported`, which names the register, the field
  and its value. Nothing else is defaulted.

**Decoder and policy are separate.** The decoder stays true to the hardware: it
rejects only encodings that are reserved, invalid, or hardware state nothing
models. What the mesh lowering supports is the contract's v1 policy, and
`nw_shader::module_cache::check_mesh` enforces it with named errors. The policy
will widen as the lowering grows; the decode should not change with it.

Offsets and fields come from Mesa `mesa-25.2.0`
([`gfx103.json`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/mesa-25.2.0/src/amd/registers/gfx103.json)).
Their meanings come from Mesa's NGG programming at the same tag:

- radeonsi [`si_state_shaders.cpp`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/mesa-25.2.0/src/gallium/drivers/radeonsi/si_state_shaders.cpp) (`gfx10_shader_ngg`);
- radv [`radv_cmd_buffer.c`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/mesa-25.2.0/src/amd/vulkan/radv_cmd_buffer.c) (`radv_emit_vgt_shader_config_gfx6`) and [`radv_shader.c`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/mesa-25.2.0/src/amd/vulkan/radv_shader.c);
- [`ac_shader_util.c`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/mesa-25.2.0/src/amd/common/ac_shader_util.c).

| Register (space offset; byte address) | Decoded | Rejected by the decoder |
| --- | --- | --- |
| `SPI_SHADER_PGM_RSRC1_GS` (SH 0x08A; 0xB228) | `VGPRS`: (n + 1) × 8 in wave32, × 4 in wave64. `GS_VGPR_COMP_CNT`. `FLOAT_MODE`, `DX10_CLAMP`, `IEEE_MODE`, `FP16_OVFL` | `PRIV`; bits 22 and 28; wave32 `VGPRS` > 31 (more than 256 VGPRs) |
| `SPI_SHADER_PGM_RSRC2_GS` (SH 0x08B; 0xB22C) | `USER_SGPR` \| `USER_SGPR_MSB` << 5, at most 32. `ES_VGPR_COMP_CNT`. `LDS_SIZE` × 512 bytes, at most 64 KiB | `SCRATCH_EN`, `TRAP_PRESENT`, `EXCP_EN`, `OC_LDS_EN`, `SHARED_VGPR_CNT` |
| `SPI_SHADER_PGM_LO_ES` / `HI_ES` (SH 0x0C8 / 0x0C9; 0xB320 / 0xB324) | The merged program's address, bits 47:8 (contract §8) | `HI_ES` bits 8-31 |
| `VGT_SHADER_STAGES_EN` (context 0x2D5; 0x28B54) | `GS_W32_EN` (wave size), `GS_FAST_LAUNCH` = 1, `PRIMGEN_PASSTHRU_EN` / `_NO_MSG` | See below |
| `GE_CNTL` (uconfig 0x25B; 0x3096C) | `PRIM_GRP_SIZE`, `VERT_GRP_SIZE` (1-256), `BREAK_WAVE_AT_EOI` | 0 or > 256; bits 20-31 |
| `GE_NGG_SUBGRP_CNTL` (context 0x2D3; 0x28B4C) | `PRIM_AMP_FACTOR` (1-256), `THDS_PER_SUBGRP` (0-256, kept as written) | Out of range; bits 18-31 |
| `GE_MAX_OUTPUT_PER_SUBGROUP` (context 0x1FF; 0x287FC) | `MAX_VERTS_PER_SUBGROUP` (1-256) | Out of range; bits 10-31 |
| `VGT_GS_ONCHIP_CNTL` (context 0x291; 0x28A44) | `ES_VERTS_PER_SUBGRP`, `GS_PRIMS_PER_SUBGRP` (1-256), `GS_INST_PRIMS_IN_SUBGRP` (`GS_PRIMS` to 256) | Out of range |
| `VGT_PRIMITIVE_TYPE` (uconfig 0x242; 0x30908) | Every named `DI_PT_*` type | `NONE`, unused codes, `PATCH`, `TRI_WITH_WFLAGS`; bits 6-31 |
| `VGT_GS_OUT_PRIM_TYPE` (context 0x29B; 0x28A6C) | `OUTPRIM_TYPE` 0-3. `OUTPRIM_TYPE_1..3` are unused without per-stream types | `UNIQUE_TYPE_PER_STREAM`; other types; bits 6, 7, 14, 15, 28-30 |
| `VGT_PRIMITIVEID_EN` (context 0x2A1; 0x28A84) | `PRIMITIVEID_EN`, `DISABLE_RESET_ON_EOI`, `NGG_DISABLE_PROVOK_REUSE` | Bits 3-31 |
| `PA_CL_VTE_CNTL` (context 0x206; 0x28818) | The six `VPORT_*_ENA` and `VTX_XY_FMT` / `VTX_Z_FMT` / `VTX_W0_FMT` as flags. `PERFCOUNTER_REF` is not kept | Bits 6, 7, 12-31 |
| `PA_SU_SC_MODE_CNTL` (context 0x205; 0x28814) | `PROVOKING_VTX_LAST`; `POLY_MODE` with `POLYMODE_FRONT/BACK_PTYPE` in dual mode | `POLY_MODE` 2-3; types 3-7 in dual mode. Other fields are rasterizer state and aren't read |
| `PA_SC_MODE_CNTL_0` (context 0x292; 0x28A48) | `LINE_STIPPLE_ENABLE` | Nothing: the other fields are rasterizer state and aren't read |
| `PA_CL_VS_OUT_CNTL` (context 0x207; 0x2881C) | Every field: clip/cull distance enables, the `USE_VTX_*` flags, the misc and clip/cull vectors, side bus, cut flag, the rate-combiner bypasses | Bits 26 and 31 |
| `PA_CL_NGG_CNTL` (context 0x20E; 0x28838) | `VERTEX_REUSE_OFF`, `INDEX_BUF_EDGE_FLAG_ENA`, `VERTEX_REUSE_DEPTH` | Bits 10-31 |
| `SPI_VS_OUT_CONFIG` (context 0x1B1; 0x286C4) | `VS_EXPORT_COUNT`, `VS_HALF_PACK`, `NO_PC_EXPORT`, `PRIM_EXPORT_COUNT` | Bits 0 and 13-31 |
| `SPI_SHADER_IDX_FORMAT` / `POS_FORMAT` (context 0x1C2 / 0x1C3; 0x28708 / 0x2870C) | `IDX0_EXPORT_FORMAT`; `POS0..4_EXPORT_FORMAT` | Formats 5-15; `IDX` bits 4-31, `POS` bits 20-31 |

Only `SPI_SHADER_PGM_LO_ES` / `HI_ES` are read for the program address.
`SPI_SHADER_PGM_LO_GS` stays unknown (contract §8): which of the two a guest
driver writes for a merged NGG program is not established, and the contract
names `LO_ES`.

`VGT_SHADER_STAGES_EN` rejections:

- `PRIMGEN_EN` = 0, the legacy pipeline;
- tessellation: `LS_EN`, `HS_EN` and `DYNAMIC_HS`;
- `VS_EN`, `DISPATCH_DRAW_EN` and `NGG_WAVE_ID_EN`;
- fast launch 2 or 3;
- `ES_EN` other than 2 (ES_STAGE_REAL), or other than 0 with fast launch;
- `GS_EN` = 1 without fast launch: an API geometry shader. Its registers
  (`VGT_GS_INSTANCE_CNT`, `VGT_GS_MAX_VERT_OUT`, `VGT_ESGS_RING_ITEMSIZE`) aren't
  decoded, and the contract doesn't cover it;
- fast launch without `GS_EN`;
- passthrough with fast launch, and `NO_MSG` without passthrough.

### Clear state

Drivers skip register writes equal to the clear-state value: radeonsi's
`si_set_tracked_regs_to_clear_state` and `radeon_opt_set_context_reg`
([`si_gfx_cs.c`](https://gitlab.freedesktop.org/mesa/mesa/-/blob/mesa-25.2.0/src/gallium/drivers/radeonsi/si_gfx_cs.c)
lines 272-360). Treating cleared registers as missing would refuse every draw
of a normal stream. The hardware really holds the value after `CLEAR_STATE`,
since it loads the kernel's clear-state buffer. So a cleared context register
decodes to that value, and `NggStage::cleared` records which registers came
from clear state, for first-boot diagnostics.

**Source.** The values come from the amdgpu kernel's GFX10 table,
`drivers/gpu/drm/amd/amdgpu/clearstate_gfx10.h` (`gfx10_cs_data`). The header
was last changed at commit `1f43631be5f98738ecac57366745d78812638d0f`.
`gfx_v10_0.c` uses that table for every GFX10 and GFX10.3 part. The values were
cross-checked against Mesa's tracked list:

| Register | Clear-state value | Mesa tracked value |
| --- | --- | --- |
| `PA_SU_SC_MODE_CNTL` | 0x4 (`FACE`, not read) | 0x4 |
| `VGT_SHADER_STAGES_EN`, `GE_MAX_OUTPUT_PER_SUBGROUP`, `VGT_GS_ONCHIP_CNTL`, `VGT_GS_OUT_PRIM_TYPE`, `VGT_PRIMITIVEID_EN`, `PA_CL_VTE_CNTL`, `PA_SC_MODE_CNTL_0`, `PA_CL_VS_OUT_CNTL`, `PA_CL_NGG_CNTL`, `SPI_VS_OUT_CONFIG`, `SPI_SHADER_POS_FORMAT` | 0 | 0 |
| `GE_NGG_SUBGRP_CNTL` | 0 (a `HOLE` entry in the kernel table, written as 0) | 0 |
| `SPI_SHADER_IDX_FORMAT` | 0 | not tracked |

A stream that draws straight after `CLEAR_STATE` therefore decodes the legacy
pipeline (`VGT_SHADER_STAGES_EN` = 0) and is rejected as `PRIMGEN_EN`. A stream
that writes only the non-default registers decodes, with the rest marked
cleared. **The PS5's clear-state buffer contents are unverified until #19
captures them.**

### Module and former parts

`NggStage` is split in two. `NggStage::module` (`NggModule`) is what the
generated module depends on (contract §9.12). It holds:

- wave size, fast launch and passthrough;
- LDS bytes and the user SGPR count;
- both VGPR component counts and the float controls;
- the output primitive, the provoking vertex and the provoking-reuse bit;
- `PRIMITIVEID_EN` and `INDEX_BUF_EDGE_FLAG_ENA`, which decide what the
  program's v2/v3 inputs hold;
- `PA_CL_VS_OUT_CNTL`, the export configuration and the viewport-transform flags;
- the polygon mode and line stipple.

The rest is what the subgroup former and the draw need: the program address, the
VGPR count, `SubgroupLimits`, the input primitive, `DISABLE_RESET_ON_EOI`, vertex
reuse, and the cleared-register set.

**Inconsistency in the contract.** `NGG_DISABLE_PROVOK_REUSE` is listed as
module state in §9.12 but as former state in §7. It is kept in the module,
following §9.12. Keying on it at worst compiles one extra variant.

### Mesh lowering policy (`check_mesh`)

The stage reaches the compiler as `module_cache::Lowering::Mesh { ngg, mesh }`.
The key holds the module part and the mesh lowering only: keying on the subgroup
limits would compile identical modules twice. `ModuleCache::module` runs
`check_mesh`, then `check_mesh_lowering`, and caches nothing for a refused request
(see
[SHADER_COMPILER.md](SHADER_COMPILER.md#mesh-lowering-88-native-and-paired) for the
lowering and its slice-1 refusals).

`check_mesh` first requires the request to match the stage:

- a geometry translation (`Error::NggStage`);
- the stage's wave size (`Error::NggWaveSize`);
- the float mode of `RSRC1_GS` (`Error::NggFloatMode`);
- no more user-data SGPRs than `RSRC2_GS` loads (`Error::NggUserData`).

It then rejects, as `Error::MeshPolicy { field, value }`:

- `GS_FAST_LAUNCH` = 1 (§2.3);
- `GS_W32_EN` = 1 (§9.2);
- `OUTPRIM_TYPE` = `RECTLIST` (§9.9), and, in slice 1 of the lowering, point lists
  (`PA_SU_POINT_SIZE` = 0: the point-size register is not decoded);
- `POLY_MODE` ≠ fill (§9.9);
- `LINE_STIPPLE_ENABLE` (§9.10);
- `PRIM_EXPORT_COUNT` ≠ 0 (§9.8);
- any `POSn_EXPORT_FORMAT` other than `4COMP` or `NONE` (§9.8);
- `USE_VTX_RENDER_TARGET_INDX`, `USE_VTX_VIEWPORT_INDX`, `USE_VTX_EDGE_FLAG`,
  `USE_VTX_VRS_RATE` and `USE_VTX_LINE_WIDTH` (§9.8);
- `VS_HALF_PACK` (§9.8);
- an `IDX0_EXPORT_FORMAT` other than `1COMP` (§9.8);
- a `PA_CL_VTE_CNTL` that is neither Mesa's clip shape (`VTX_W0_FMT` and all six
  `VPORT_*_ENA`) nor its window shape (`VTX_XY_FMT` and `VTX_Z_FMT`) (§9.8).

### Decisions

- **Limits of 256.** Mesa's NGG workgroup holds at most 256 threads and 256
  output vertices (`ac_ngg_compute_subgroup_info`). Larger encodings are
  rejected, not clamped. The lower bound of 1 for `PRIM_AMP_FACTOR` and
  `MAX_VERTS_PER_SUBGROUP` is kept. A 0 can occur only on the API
  geometry-shader path, where a GS may emit nothing, and that path is rejected.
- **LDS.** `lds_bytes` is the encoded size, `LDS_SIZE` × 512. GFX10.3 rounds the
  allocation up to 1 KiB (`ac_shader_get_lds_alloc_granularity`). The host's
  workgroup memory uses the encoded size, which a correct guest program can't
  exceed.
- **No total SGPR count.** GFX10+ allocates SGPRs without a register field.
  radv writes `RSRC1.SGPRS` only before GFX10, so that field isn't read. The
  user SGPR count is what a translation's entry layout needs.
- **`SPI_SHADER_PGM_RSRC3_GS` and `RSRC4_GS` are not read.** Their fields are
  CU masks, wave limits, a FIFO depth and late allocation. Those choose where
  and how fast waves run, not what a program computes.
- **Scratch.** `SCRATCH_EN` is rejected, so guest programs that spill to
  scratch are refused. The shader census is expected to contain some.
- **Primitive types are data.** Every named input type decodes. Whether a type
  can be formed into subgroups is the former's decision.
- **The wave size type joins #89.** `ngg::WaveSize` matches #89's
  `waves::WaveSize`, and becomes a re-export of it once #89 merges.

### Costs and tests

`NggRegisters::apply` is O(1) per command. It checks each of the twenty
registers against the written range once, however long the range is. Folding
a submission therefore costs O(C) for C commands. `NggStage::decode` is O(1)
time and memory. `check_mesh` is O(s) for s initial SGPR entries, which the
strict compiler profile bounds. The cache-key field compares in O(1).

Tests:

- `src/ngg/tests.rs`:
  - each field at its boundaries;
  - every reserved bit and every unmodelled field, from the decoder's own tables
    and from literal lists;
  - every input and output type and every export format code;
  - the polygon modes and the viewport-transform flags;
  - register-range folding;
  - the clear-state values as literals;
  - cleared registers decoding to their values and being recorded, with writes
    overriding them and never-written registers staying missing.
- `tests/ngg.rs` decodes stages from authored PM4 streams, including across
  `CLEAR_STATE`, with a stream that relies on clear-state values, and with an
  API geometry shader.
- In `nw-shader`, `tests/module_cache.rs` checks:
  - each request mismatch;
  - each policy rejection, and the accepted alternatives;
  - that the key excludes the former's fields and distinguishes every module
    field.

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
is unverified. The restart value is not decoded yet, so the caller passes
it. It is compared with each raw index zero-extended to 32 bits, so for 8-
and 16-bit indices the caller passes it masked to the index width
(`VGT_MULTI_PRIM_IB_RESET_INDX & 0xFF` or `& 0xFFFF`).

Supported inputs are point, line and triangle lists, line and triangle
strips, and triangle fans. All other types are rejected by name
(`SubgroupError::Input`). `Former::new` also rejects, by field name:
wave32 and fast launch (also policy in `check_mesh`, but the former cannot
form them), `PRIM_AMP_FACTOR` ≠ 1, `INDEX_BUF_EDGE_FLAG_ENA` (contract
§2.1 marks the v3 edge-flag encoding as an inference), and
`DISABLE_RESET_ON_EOI` when the program receives primitive ids
(`PRIMITIVEID_EN` and `GS_VGPR_COMP_CNT` ≥ 2). EOI is read as end of
instance [inference: it matches `BREAK_WAVE_AT_EOI` and Vulkan's
per-instance `PrimitiveId` reset]. Contract §7's wording ("across draws")
is being corrected. Ids would then continue across instances, while
subgroups are formed per instance. Rejecting is safe under either reading.
`subgroups`
rejects an output type that isn't the input's class, an index slice that is
too short, and limits that cannot hold one primitive. `GS_EN` without fast
launch is rejected by the decoder.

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
  v2 holds the primitive id only when `PRIMITIVEID_EN` is set and
  `GS_VGPR_COMP_CNT` ≥ 2 (contract §2.1, §9.2;
  `primitive_id_needs_primitiveid_en`).
- **Provoking reuse.** With `NGG_DISABLE_PROVOK_REUSE`, each primitive's
  provoking vertex gets a new slot that never enters the reuse table
  (`unique_provoking_gives_each_provoking_vertex_its_own_slot`).
- **Vertex reuse.** With `VERTEX_REUSE_OFF`, every primitive corner gets its
  own slot, so V = P × corners
  (`vertex_reuse_off_gives_every_corner_its_own_slot`). Otherwise slots are
  shared within a subgroup. `VERTEX_REUSE_DEPTH` is not applied: it tunes
  the hardware's reuse window, and any slot assignment within the limits is
  valid (contract §7).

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
- Predication, conditional execution, queries and the rest of the packet
  set.
- Compute queue specifics beyond its indirect dispatch form and rejecting
  graphics-only packets.
- Fetching buffers after shader work (see "Fetch timing").
- Narrowing the pipeline key to pipeline state once the binding model is
  chosen, and confirming key hits in a pipeline cache (#111).
