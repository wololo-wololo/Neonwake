# Guest GPU command decoding (NW-18)

`nw_gpu::decode::decode(memory, queue, root, dwords)` reads one submitted PM4
buffer from canonical guest memory, follows its indirect buffers and returns the
commands in the order the command processor would see them. It is written from
public AMD PM4 packet layouts; no further RPS5E code was imported for it.

Decoding is not execution. A `Decoded` value is neither submitted nor
GPU-complete; those states belong to the scheduler (NW-21,
[#22](https://github.com/wololo-wololo/Neonwake/issues/22)).

## Supported subset

| Packets | Result |
| --- | --- |
| `SET_CONFIG_REG`, `SET_SH_REG`, `SET_CONTEXT_REG`, `SET_UCONFIG_REG` | `SetRegisters`, checked against each space's size. Values are kept in `Decoded::data`. |
| `CLEAR_STATE` | `ClearState`. Compute (SH) registers are unaffected. |
| `INDIRECT_BUFFER` with its valid bit set | A call returns to the caller; a chain replaces the rest of the current buffer. |
| `DISPATCH_DIRECT`, `DISPATCH_INDIRECT` | `Dispatch` with direct or indirect group counts, the program address from `COMPUTE_PGM_LO/HI`, the thread counts and wave32. On the graphics queue an indirect dispatch takes an offset from `SET_BASE` (index 1); on the compute queue it carries the argument address itself, and `SET_BASE` is rejected. |
| `INDEX_TYPE`, `INDEX_BASE`, `INDEX_BUFFER_SIZE`, `NUM_INSTANCES`, `DRAW_INDEX_AUTO`, `DRAW_INDEX_2`, `DRAW_INDIRECT`, `DRAW_INDEX_INDIRECT` | `Draw` with its vertex, index and argument ranges. |
| `WRITE_DATA` to memory | `WriteData` |
| `DMA_DATA` memory copy or fill | `Copy` or `Fill` |
| `WAIT_REG_MEM` on memory | `Wait` with its compare function, reference and mask |
| `RELEASE_MEM` with no data, 32-bit or 64-bit data | `Release`, with an unconditional interrupt request kept |
| `EVENT_WRITE` without an address, `ACQUIRE_MEM` (RDNA 7-dword form) | `Event`, `Acquire` |
| `NOP`, type-2 filler, `CONTEXT_CONTROL`, `PFP_SYNC_ME` | No command. The last two are graphics queue only. |

`Op::accesses()` lists every fixed guest range a command reads or writes. A
dispatch's program has no fixed length here, so only its start is reported.

## Strict failures

Every other packet, and every unsupported field value, fails with a `Reason` and
the buffer and dword offset of the packet. Nothing is skipped, and every packet
except `NOP` must have its exact payload length. In particular:

- **GPU-time decisions:** `SET_PREDICATION` and `COND_EXEC` depend on memory
  values when the GPU runs, so they are unsupported, as are timestamps in
  `RELEASE_MEM` and register-space waits and writes.
- **Missing state:** a dispatch without its program registers, a draw without an
  index type or instance count, and an indirect command without `SET_BASE` fail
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

So a submission is never decoded from bytes the GPU might not see. This is
strict: a graphics submission that chains to its next buffer after a draw is
rejected today. Lifting it needs execution-time fetch, which is not
implemented.

## Limits and cost

| Limit | Value |
| --- | --- |
| Call depth | 1: the submitted buffer may call, a called buffer may only chain. This matches the command processor's two buffer levels. |
| Chains | A chain back to a buffer (address and size) already chained to at the same call level is a `ChainCycle`. Each call starts a new level, so calling one chained buffer twice is fine. |
| Dwords fetched per submission | 4,194,304 (16 MiB), checked before each read |
| Buffers per submission | 4,096, checked before each read |
| Buffer size | The packet's 20-bit size field, so under 1,048,576 dwords |

For D fetched dwords, B buffers and W written ranges, decoding takes
O(D + (B + W) log(B + W)) time. Fetched and written ranges are kept as merged
interval sets: each overlap query is O(log n) and each insert is amortized
O(log n). Register writes cost O(1) per value. There is no recursion: nested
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

40 deliberate mistakes were made in the decoder, one at a time, and a test
failed for each. They include every check named above, each payload length,
each field width and each queue restriction.

Measured on Windows x86-64 in release, with n disjoint writes followed by n - 1
calls (so B = W = n), best of 20 runs:

| n | Dwords | Time | Per packet |
| --- | --- | --- | --- |
| 256 | 2,300 | 87 µs | 170 ns |
| 1,024 | 9,212 | 441 µs | 215 ns |
| 4,096 | 36,860 | 1,805 µs | 220 ns |

The time per packet grows by about 30% over a 16 times larger input, as the
log factor predicts, not by 16 times.

## Not done yet

- Connecting decoded commands to synthetic replay, then to the runtime's
  submission and flip imports.
- Fetching GPU-produced command buffers after their dependencies.
- Predication, conditional execution, queries, flips and the rest of the packet
  set.
- Compute queue specifics beyond its indirect dispatch form and rejecting
  graphics-only packets.
- Fetching buffers after shader work (see "Fetch timing").
