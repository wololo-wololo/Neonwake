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
| `DISPATCH_DIRECT`, `DISPATCH_INDIRECT` | `Dispatch` with direct or indirect group counts, the program address from `COMPUTE_PGM_LO/HI`, the thread counts, wave32 and the `COMPUTE_PGM_RSRC3` shared-VGPR count (`None` when the submission did not write that register; see [WAVE_LOWERING.md](WAVE_LOWERING.md)). On the graphics queue an indirect dispatch takes an offset from `SET_BASE` (index 1); on the compute queue it carries the argument address itself, and `SET_BASE` is rejected. |
| `INDEX_TYPE`, `INDEX_BASE`, `INDEX_BUFFER_SIZE`, `NUM_INSTANCES`, `DRAW_INDEX_AUTO`, `DRAW_INDEX_2`, `DRAW_INDIRECT`, `DRAW_INDEX_INDIRECT` | `Draw` with its vertex, index and argument ranges. |
| `WRITE_DATA` to memory | `WriteData` |
| `DMA_DATA` memory copy or fill | `Copy` or `Fill` |
| `WAIT_REG_MEM` on memory | `Wait` with its compare function, reference and mask |
| `RELEASE_MEM` bottom-of-pipe event, index 5, with no data, 32-bit or 64-bit data | `Release`: no interrupt, interrupt-only without data, or interrupt after write confirmation with data. Cache/DMA-wait/notification extensions are rejected. |
| `EVENT_WRITE` addressless flush | CS partial flush (index 4) on either queue; VS/PS partial flush (index 4), and VGT flush and the color/depth metadata flush-and-invalidate events (`FLUSH_AND_INV_CB_META`, `FLUSH_AND_INV_DB_META`, index 0) on graphics. Sampling, timestamps, offload and other event types are rejected. |
| `NOP` carrying the builder's flip | `Flip`, graphics queue only: the host-defined flip packet of `nw_gpu::builder` (signature `NWFL`, display, buffer index, mode, argument). A signed NOP of any other length is `Malformed`. A flip is not shader work. |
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

- `VGT_SHADER_STAGES_EN`: ES as the primitive shader, `PRIMGEN_EN` and
  `PRIMGEN_PASSTHRU_EN`, no LS, HS, GS, VS, fast launch or `NO_MSG`;
- no scratch, trap, exception or LDS in either stage;
- `SPI_PS_INPUT_ENA` equal to `SPI_PS_INPUT_ADDR`, among the perspective and
  linear centers and the x and y position, with at least one barycentric;
  `SPI_BARYC_CNTL` 0; each `SPI_PS_INPUT_CNTL_k` reading param k plainly;
  `NUM_INTERP` within the exported params;
- 32-bit ABGR color export to target 0 only, position export 4, no Z;
- one target: `CB_COLOR0` linear, `COLOR_8_8_8_8` UNORM in RGBA or BGRA
  order, pitch equal to its width (a multiple of 64), one sample, no
  compression; `CB_TARGET_MASK` and `CB_SHADER_MASK` 0xF; ROP copy; no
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
non-passthrough NGG (#88), depth and stencil targets, blending, MSAA, tiled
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
queues) as its command. `tests/event_modes.rs` pins the accepted
event set over both queues, all 64 event types and all 16 indices.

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

## Not done yet

- Connecting decoded commands to synthetic replay, then to the runtime's
  submission and flip imports.
- Fetching GPU-produced command buffers after their dependencies.
- Predication, conditional execution, queries and the rest of the packet
  set.
- Compute queue specifics beyond its indirect dispatch form and rejecting
  graphics-only packets.
- Fetching buffers after shader work (see "Fetch timing").
