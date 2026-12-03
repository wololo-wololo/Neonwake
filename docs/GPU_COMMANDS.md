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
is a one-shot `Decoder`.

## Supported subset

| Packets | Result |
| --- | --- |
| `SET_CONFIG_REG`, `SET_SH_REG`, `SET_CONTEXT_REG`, `SET_UCONFIG_REG` | `SetRegisters`, checked against each space's size. Values are kept in `Decoded::data` and written to the shadow register file. |
| `CLEAR_STATE` with command zero | `ClearState`. Context registers become unwritten in the shadow; their defaults aren't guessed. Other registers are unaffected; push/pop are rejected. |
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
release. Each value is the p50 of 500 decodes after 50 warm-up decodes. The
pre-#111 decoder was built from the same benchmark with the earlier source, and
the two binaries ran one after the other. Of three alternating runs, this table
is the quietest. Other work was running on the host, and the slower runs were up
to 1.5x slower.

| Draws (packets) | Before: one-shot | After: reused `Decoder` | After: one-shot | Allocations per frame: before → reused |
| --- | --- | --- | --- | --- |
| 1,000 (2,364) | 97 µs (97 ns/draw) | 62 µs (62 ns/draw) | 216 µs | 32 → 5 |
| 4,000 (9,442) | 429 µs (107 ns/draw) | 244 µs (61 ns/draw) | 562 µs | 36 → 5 |
| 16,000 (37,754) | 1,325 µs (83 ns/draw) | 1,021 µs (64 ns/draw) | 2,238 µs | 40 → 5 |

A reused `Decoder` costs about 26 ns per packet. It is faster than the old
one-shot decoder while also shadowing every register and computing a key per
draw, with 1.33 groups rehashed per draw in this frame. Its allocations per
frame no longer grow with the frame. Without the keys, the same decoder took
about 34 ns per draw on a previous revision; the keys roughly double that.

One-shot `decode` is about 1.7–2.2x slower than before. Each call grows every
buffer from empty, as before, and also allocates the shadow and the key list.
Its extra time grows with the frame; first-touch page faults on the fresh
buffers are the likely cause, but this hasn't been profiled. No runtime caller
uses it, and per-frame callers keep a `Decoder`.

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

## Not done yet

- Connecting decoded commands to synthetic replay, then to the runtime's
  submission and flip imports.
- Fetching GPU-produced command buffers after their dependencies.
- Predication, conditional execution, queries, flips and the rest of the packet
  set.
- Compute queue specifics beyond its indirect dispatch form and rejecting
  graphics-only packets.
- Fetching buffers after shader work (see "Fetch timing").
- Narrowing the pipeline key to pipeline state once the binding model is
  chosen, and confirming key hits in a pipeline cache (#111).
