# Static TLS plan and thread pool (#66, slices 1-2)

Implementation contract, 2 December 2026. This covers the first two slices of
[#66](https://github.com/wololo-wololo/Neonwake/issues/66): a pure static TLS
layout planner and a bounded pool of per-thread TLS blocks and guest stacks on
`nw-memory`. Entry ABI, initializer order, TLS relocations, template snapshots
after relocation, dynamic TLS and coordinator integration are later slices. Nothing
here runs guest code, and none of it changes the
[fixture TLS block](EXECUTION_BOUNDARY.md#tls-instruction-refinement).

## Planner: `nw_exec::tls::StaticTlsPlan`

`StaticTlsPlan::new(&[&dynamic::Tls], TlsLayout, TlsCaps)` consumes the loader's
checked PT_TLS descriptors (`Metadata::tls()`); it does not define its own. The
module is `#![forbid(unsafe_code)]` and never touches memory.

Offsets follow the public x86-64 ELF TLS Variant II rule (static blocks below the
thread pointer `tp`, TCB at `tp`). The code was written from that rule; no donor
code was copied, and FreeBSD rtld was not re-checked for this slice:

- `off_1 = round_up(mem_1, align_1)`, `off_{m+1} = round_up(off_m + mem_{m+1}, align_{m+1})`;
- module m's block is `[tp - off_m, tp - off_m + mem_m)`;
- `tp` is aligned to the largest module and TCB alignment, so every block is aligned;
- static TLS bytes = `round_up(off_K, alignment)`, which is also `tp`'s offset in a
  thread block. A thread block is `[static TLS | TCB | DTV]`.

`TlsModuleId { index, generation }` is the identity: index i+1 for input position i
(0 is the DTV generation word) and the plan's process-unique generation. `tp_offset`
and `template_bytes` check both in O(1); an id from another plan, index 0 or an index
past the plan returns `StaleModule`. No lookup scans modules.

Rejections, all before any allocation: caps above their hard bounds or exceeded
(`Limit`); zero or non-power-of-two alignment (`Alignment`); `init > mem`
(`TemplateSize`); `p_vaddr % p_align != 0` (`Misaligned`); arithmetic overflow
(`Overflow`); inconsistent TCB layout (`Layout`). Nothing is clamped.

**First-profile decisions:** `p_vaddr % p_align != 0` rejects. FreeBSD's
`tls_init_offset` handling of a misaligned first byte is a later slice if a module
needs it. ELF allows `p_align` 0 for "no constraint"; this profile rejects it so a
descriptor is never silently reinterpreted. Use 1.

### `TlsLayout` is a parameter, not a decision

`TlsLayout { tcb_bytes, tcb_align, self_pointer, dtv_pointer }` gives the TCB size,
the `tp` alignment, the TCB offset of the word that holds `tp` (so `mov rax, fs:0`
yields `tp`) and the TCB offset of the word that holds the DTV address. `None`
omits that word; with `dtv_pointer: None` no DTV is built. The DTV, if any, follows
the TCB: word 0 is the plan generation, word m is module m's block address.
Validated: nonzero TCB, words 8-byte aligned and inside the TCB, distinct.

**[WOLOLO] Pending joint #63/#64/#66 decision:** the real TCB size and offsets,
whether a DTV exists and its format, the errno/handle words, and the native
thread-pointer mechanism for an exact-native profile. Tests use several layouts on
purpose; no donor offset is used as console truth.

## Pool: `nw_exec::tls::ThreadPool`

`ThreadPool::new(memory, plan, templates, PoolConfig { base, slots, stack_bytes,
guard_bytes })` creates every slot up front: one guest stack backing and one thread
block backing per slot, both mapped read-write. Slot i occupies
`[base + i*stride, base + (i+1)*stride)` as `guard | stack | guard | block`, so each
stack has an unmapped gap on both sides and the next slot begins with its own lower
gap. Holes cost no backing and resolve `OutOfBounds`. Sizes are multiples of the
loader's `LAYOUT_PAGE` (16 KiB); `base` is aligned to that or the plan alignment.

`templates[i]` must have exactly module i's initialized length. Missing, extra or
wrongly sized templates return `Template`; zeroes are never substituted.

Creation publishes nothing until every slot is mapped and a mapping-table read
shows the window holds only the pool's own mappings, so every guard gap is a hole.
Any failure unmaps and frees everything already created. If cleanup also fails the
result is `Rollback { cause, cleanup }`; the leftovers stay owned by `Memory` until
its shutdown. They never become a usable pool.

`start()` takes the lowest free slot (64-bit busy mask), copies the shared block
image (templates, explicit zero tail and padding, DTV generation), patches the
`tp`-dependent words (self-pointer, DTV address, DTV entries) and writes the whole
block in one `write_exact`. Only then does it mark the slot busy and return a
`ThreadBlock { tp, block, stack }`. A failed write leaves the slot free. The zero
fill is explicit on every start, so a reused slot never relies on fresh-backing
zeroes. `exit(block)` checks the slot's start token (process-unique) and returns
the slot; a block from another pool or an earlier start returns `StaleThread`.
`close()` returns `Busy` while a thread is running, then releases every region.
A failed release is kept and retried by the next `close()`.

The thread pointer is a guest address (`GuestVa`), never a host pointer. No host
FS/GS register is read or written. Guest RSP is a guest address inside `stack`.

### Why a pool mapped up front (design gap G7)

`Memory::map` returns `Busy` while a mapping snapshot is pinned, and a checked
execution session keeps one pinned. So stacks and TLS blocks must exist before the
address space is frozen. **[WOLOLO]** whether this bounded pool is acceptable as the
first gate, and who owns a later quiesce/unpin/edit/refreeze transition (#64) that
heap/VM services and threads beyond the pool will need.

## Caps

| Cap | Value | Checked |
| --- | --- | --- |
| TLS modules K | 256 (`MAX_TLS_MODULES`) | before module work |
| Static TLS bytes per thread S | 1 MiB (`MAX_STATIC_TLS_BYTES`), padding included | during the O(K) pass, before allocation |
| Module / TCB alignment | 64 KiB (`MAX_TLS_ALIGNMENT`) | per module, before allocation |
| TCB bytes | 16 KiB (`MAX_TCB_BYTES`) | before module work |
| Thread slots T | 64 (`MAX_THREAD_SLOTS`, the coordinator participant limit) | before allocation |
| Stack per slot | 16 KiB granularity, <= 16 MiB (`MAX_STACK_BYTES`); default 1 MiB | before allocation |
| Guard per side | >= 16 KiB, <= 16 MiB | before allocation |
| Mapping-table read | 65,536 mappings | creation only |

Callers may pass lower `TlsCaps`, never higher. The `Memory` budget is charged by
each allocation; exhausting it part way rolls back.

## Costs

| Operation | Time | Memory |
| --- | --- | --- |
| `StaticTlsPlan::new` | O(K) | O(K) |
| `tp_offset`, `template_bytes` | O(1) | none |
| `ThreadPool::new` | O(S+K) image, 2T allocate+map, O(M) table read, O(log M + T) gap count | O(S+K) host image; O(T(S+K+stack)) guest bytes reserved |
| `start` | O(S+K) copy + one O(log M) checked write | O(S+K) transient |
| `exit` | O(1) | none |
| `close` | O(T) releases | none |

M is the number of existing mappings. Measured counts, Host backend, Windows, 16 KiB
stacks, modules of 64 bytes (48 initialized, alignment 16), DTV layout:

| K modules | block bytes | T threads | backings / mappings | logical bytes | rounded / mapped bytes | start writes / bytes |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 144 | 1 / 8 / 64 | 2 / 16 / 128 | 16,528 / 132,224 / 1,057,792 | 20,480 / 163,840 / 1,310,720 | 1 / 8 / 64 writes; 144 / 1,152 / 9,216 bytes |
| 16 | 1,224 | 1 / 8 / 64 | 2 / 16 / 128 | 17,608 / 140,864 / 1,126,912 | 20,480 / 163,840 / 1,310,720 | 1 / 8 / 64 writes; 1,224 / 9,792 / 78,336 bytes |
| 256 | 18,504 | 1 / 8 / 64 | 2 / 16 / 128 | 34,888 / 279,104 / 2,232,832 | 36,864 / 294,912 / 2,359,296 | 1 / 8 / 64 writes; 18,504 / 148,032 / 1,184,256 bytes |

Every count is linear in T, and each start writes exactly one block. The test
`costs_scale_linearly_in_threads_and_template_bytes` asserts these formulas on both
backends and returns to baseline stats after `close`.

## Evidence

Unit tests in `crates/nw-exec/src/tls/tests.rs` and `tls/pool/tests.rs`:

- planner: nonzero offsets, mixed alignments (1 to 4,096), zero-memory module, empty
  plan, no-DTV layout, every rejection, caps checked before work, stale/forged ids,
  and 20,000 generated inputs compared with an independent u128 ceiling-division
  oracle (reaching acceptance and all five descriptor rejections);
- pool, each on the Model and Host backends: exact template bytes, zero tails,
  padding, self-pointer and DTV checked from the descriptors rather than the pool's
  image; 2, 3, 17 and 64 host threads writing their TLS and stacks concurrently with
  no cross-visibility; guard gaps unmapped on both sides (reads/writes fail, straddling
  writes change nothing); a foreign mapping in a gap or a stack rejects with baseline
  stats; slot exhaustion and a budget that runs out mid-creation; invalid configs and
  templates before allocation; an injected failure at every allocate/map step rolls
  back to baseline; failing cleanup reports `Rollback`; an injected write failure
  publishes nothing; a failed close step is retried; a scribbled, reused block is
  fully rewritten; a block from another pool is stale; a different `TlsLayout` moves
  the words without changing the pool.

The pool tests (including the 64-thread isolation test) passed 100 consecutive runs
in debug and 100 in release on Windows. Ten deliberate breaks were each caught and
then restored exactly: skipped block rewrite on reuse, no module-id generation check,
wrong offset formula order, no rollback, missing upper guard gap, publishing before
the write, accepting misaligned descriptors, accepting a stale thread token, skipping
the guard-gap check and skipping the final static-size rounding.

Failure injection wraps the memory service in the test only, through a private
`Port` trait implemented by `Memory`. There is no production failure knob.

## Limits

- Templates are supplied by the caller. Snapshotting relocated template bytes from
  canonical memory, all-or-fail, is the #65 joint slice; until then tests use
  authored templates with no relocations inside them.
- TLS relocations (DTPMOD64/DTPOFF64/TPOFF64) are not applied. The plan exposes
  `module_id` and `tp_offset` for #65. **[WOLOLO/#65]** DTPMOD value =
  `TlsModuleId::index`, kinds 17/18 counted as TLS, templates snapshotted after
  relocation and before the first thread.
- Dynamic TLS (modules loaded after threads start, `__tls_get_addr` growth) is not
  supported; a later slice must reject it before publication.
- A reused slot's stack is not cleared on start: that would cost O(stack) per start.
  Fresh stacks are zero. Guest code must not depend on stale stack contents.
- `nw-memory` has no address reservation. The gap check proves the guard gaps are
  holes when the pool is created; the window's owner must not map into it before the
  address space is frozen.
- Dropping a `ThreadPool` without `close` leaves its regions to `Memory::shutdown`.
- Entry context, RSP alignment and argument blocks are slice 3; initializer order is
  slice 4; coordinator integration and concurrent lifecycle repetition are slice 6.
- Linux was checked with Clippy only; the pool tests have not been run on Linux.

## Decisions needing wololo's agreement

1. **[WOLOLO]** TCB/DTV offsets, DTV format, errno/handle words and the native tp
   mechanism (#63/#64). Kept as `TlsLayout`.
2. **[WOLOLO]** The up-front bounded pool as the first gate versus #64's refreeze
   transition, and who owns refreeze.
3. **[WOLOLO/#65]** TLS relocation interface and template snapshot timing (above).

Decisions taken here without waiting: reject `p_vaddr % p_align != 0` and `p_align`
0; one backing per thread block and one per stack; 16 KiB guard minimum; caps above.
