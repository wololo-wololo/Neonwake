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
| `CLEAR_STATE` | `ClearState`. Compute (SH) registers are unaffected. |
| `INDIRECT_BUFFER` | A call returns to the caller; a chain replaces the rest of the current buffer. |
| `SET_BASE` (index 1), `DISPATCH_DIRECT`, `DISPATCH_INDIRECT` | `Dispatch` with direct or indirect group counts, the program address from `COMPUTE_PGM_LO/HI` and the thread counts. |
| `INDEX_TYPE`, `INDEX_BASE`, `INDEX_BUFFER_SIZE`, `NUM_INSTANCES`, `DRAW_INDEX_AUTO`, `DRAW_INDEX_2`, `DRAW_INDIRECT`, `DRAW_INDEX_INDIRECT` | `Draw` with its vertex, index and argument ranges. |
| `WRITE_DATA` to memory | `WriteData` |
| `DMA_DATA` memory copy or fill | `Copy` or `Fill` |
| `WAIT_REG_MEM` on memory | `Wait` with its compare function, reference and mask |
| `RELEASE_MEM` with no data, 32-bit or 64-bit data | `Release`, with any interrupt request kept |
| `EVENT_WRITE` without an address, `ACQUIRE_MEM` | `Event`, `Acquire` |
| `NOP`, type-2 filler, `CONTEXT_CONTROL`, `PFP_SYNC_ME` | No command |

`Op::accesses()` lists every fixed guest range a command reads or writes. A
dispatch's program has no fixed length here, so only its start is reported.

## Strict failures

Every other packet, and every unsupported field value, fails with a `Reason` and
the buffer and dword offset of the packet. Nothing is skipped. In particular:

- **GPU-time decisions:** `SET_PREDICATION` and `COND_EXEC` depend on memory
  values when the GPU runs, so they are unsupported, as are timestamps in
  `RELEASE_MEM` and register-space waits and writes.
- **Missing state:** a dispatch without its program registers, a draw without an
  index type or instance count, and an indirect command without `SET_BASE` fail
  with `MissingState`. Defaults are not guessed.
- **Graphics-only packets** on a compute queue fail with `WrongQueue`.
- **Draw initiators** must select the right index source; opaque draws and index
  counts beyond the declared buffer size are rejected.

## Fetch timing

Command memory is read once, when `decode` runs. The caller must therefore decode
a submission only at its fetch point: after any earlier GPU work that writes its
command buffers has published to canonical memory. Within one submission:

- fetching a buffer from bytes an earlier packet writes fails with
  `GpuProducedCommands`;
- writing bytes of a buffer that was already fetched fails with `WritesCommands`.

So a submission is never decoded from bytes the GPU might not see. Supporting
GPU-produced command buffers needs execution-time fetch and is not implemented.

## Limits and cost

| Limit | Value |
| --- | --- |
| Call depth | 1: the submitted buffer may call, a called buffer may only chain. This matches the command processor's two buffer levels. |
| Chains | A chain back to a buffer already chained to is a `ChainCycle`. |
| Dwords fetched per submission | 4,194,304 (16 MiB), checked before each read |
| Buffers per submission | 4,096, checked before each read |
| Buffer size | The packet's 20-bit size field, so under 1,048,576 dwords |

For D fetched dwords, B buffers and W written ranges, decoding takes
O(D + (B + W) log(B + W)) time and O(D) memory. Fetched and written ranges are
kept as merged interval sets: each overlap query is O(log n) and each insert is
amortized O(log n). Register writes cost O(1) per value. There is no recursion:
nested buffers use an explicit stack.

The tests count rather than time the growth: 16, 256 and 4,096 register packets
give exactly that many commands and data values from one buffer.

## Evidence

`crates/nw-gpu/tests/decode.rs` covers every supported packet, each strict
failure, call/chain/depth/cycle handling, both budgets at their boundaries and
self-produced or self-modified commands. The interval set is checked against a
naive model on 12,800 random operations. 21 deliberate mistakes were made in
the decoder, one at a time, and a test failed for each.

## Not done yet

- Connecting decoded commands to synthetic replay, then to the runtime's
  submission and flip imports.
- Fetching GPU-produced command buffers after their dependencies.
- Predication, conditional execution, queries, flips and the rest of the packet
  set.
- Compute queue specifics beyond rejecting graphics packets.
