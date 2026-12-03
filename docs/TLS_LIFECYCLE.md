# Static TLS plan, thread pool and entry context (#66, slices 1-3)

Implementation contract, 2 December 2026. This covers the first three slices of
[#66](https://github.com/wololo-wololo/Neonwake/issues/66): a pure static TLS
layout planner, a bounded pool of per-thread TLS blocks and guest stacks on
`nw-memory`, and the initial guest entry context checked against an authored ABI
oracle. Initializer order, TLS relocations, template snapshots after relocation,
dynamic TLS and coordinator integration are later slices. Nothing
here runs guest code, and none of it changes the
[fixture TLS block](EXECUTION_BOUNDARY.md#tls-instruction-refinement).

## Planner: `nw_exec::tls::StaticTlsPlan`

`StaticTlsPlan::new(&[&dynamic::Tls], TlsLayout, TlsCaps)` consumes the loader's
checked PT_TLS descriptors (`Metadata::tls()`); it does not define its own. The
module is `#![forbid(unsafe_code)]` and never touches memory.

Offsets follow the public x86-64 ELF TLS Variant II rule (static blocks below the
thread pointer `tp`, TCB at `tp`). The code was written from that rule and checked
against FreeBSD rtld amd64 `calculate_tls_offset`; no donor code was copied:

- `off_m` is the smallest offset `>= off_{m-1} + mem_m` (with `off_0 = 0`) such that
  `(off_m + p_vaddr_m) % align_m == 0`. For an aligned image this is
  `round_up(off_{m-1} + mem_m, align_m)`; for a misaligned one the block keeps the
  image's residue, `(tp - off_m) % align_m == p_vaddr_m % align_m`, as rtld's
  `res -= (res + tlspoffset) & (align - 1)` does;
- module m's block is `[tp - off_m, tp - off_m + mem_m)`;
- `tp` is aligned to the largest module and TCB alignment, so every block has its
  image's alignment residue;
- static TLS bytes = `round_up(off_K, alignment)`, which is also `tp`'s offset in a
  thread block. A thread block is `[static TLS | TCB | DTV]`.

`TlsModuleId { index, generation }` is the identity: index i+1 for input position i
(the DTPMOD value) and the plan's process-unique generation. `tp_offset`
and `template_bytes` check both in O(1); an id from another plan, index 0 or an index
past the plan returns `StaleModule`. No lookup scans modules.

Rejections, all before any allocation: caps above their hard bounds or exceeded
(`Limit`); non-power-of-two alignment (`Alignment`); `init > mem`
(`TemplateSize`); arithmetic overflow (`Overflow`); inconsistent TCB layout
(`Layout`). Nothing is clamped.

**First-profile decisions:** a misaligned image (`p_vaddr % p_align != 0`) is placed
as FreeBSD rtld places it, not rejected — because valid ELF allows it and rtld's
offset term keeps the image's residue, so guest code that relies on it sees the same
addresses. Implemented in `StaticTlsPlan::new`; tests
`misaligned_images_follow_rtld_calculate_tls_offset` and the oracle test, which now
generates misaligned images. rtld uses `p_offset`, which ELF requires to be congruent
to `p_vaddr` modulo `p_align`; the loader's descriptor carries `p_vaddr`. `p_align` 0
is treated as 1: ELF defines both as "no constraint", so this normalizes rather than
reinterprets. Non-power-of-two alignment still rejects.

### `TlsLayout`: a parameter with a decided first-profile value

`TlsLayout { tcb_bytes, tcb_align, self_pointer, dtv_pointer }` gives the TCB size,
the `tp` alignment, the TCB offset of the word that holds `tp` (so `mov rax, fs:0`
yields `tp`) and the TCB offset of the word that holds the DTV address. `None`
omits that word; with `dtv_pointer: None` no DTV is built. The DTV, if any, follows
the TCB, 8-byte aligned, in the FreeBSD rtld amd64 format (`rtld-elf` `allocate_tls`):
word 0 is the plan generation, word 1 the highest module index (K), and word m + 1
module m's block address, so K + 2 words.
Validated: `tcb_align` a power of two and at least 16 (amd64 `TLS_TCB_ALIGN`, so
`tp` and every TCB word are always aligned whatever the modules need), nonzero TCB,
words 8-byte aligned, inside the TCB and distinct.

**First-profile layout decisions.** Tests still use several layouts on purpose,
and no donor offset is treated as console truth:

- **`TlsLayout::FREEBSD_AMD64`: a 24-byte TCB aligned to 16, self word at
  offset 0, DTV word at offset 8, FreeBSD rtld DTV format.** Because Variant II
  requires `fs:0` to yield `tp`, and the guest runtime is a FreeBSD-derived
  amd64 ELF runtime: FreeBSD `sys/x86/include/tls.h` defines `struct tcb {
  tcb_self; tcb_dtv; tcb_thread; }`, `TLS_TCB_SIZE = sizeof(struct tcb)` and
  amd64 `TLS_TCB_ALIGN` 16. The `tcb_thread` word at 16 starts zero and belongs
  to the guest's own thread library. Implemented: the constant in
  `crates/nw-exec/src/tls.rs`; tests `freebsd_amd64_layout_matches_struct_tcb`
  and `freebsd_amd64_layout_writes_only_self_and_dtv_words`.
- **No emulator-written errno or handle words.** errno and thread handles belong
  to the guest's libc and thread library (FreeBSD keeps errno in the thread
  library's per-thread record, reached through the TCB). Writing guessed words
  would plant false console truth; a word is added to `TlsLayout` only when a
  loaded module is shown to read it before its own thread setup. Implemented:
  `TlsLayout` has no such field, and
  `freebsd_amd64_layout_writes_only_self_and_dtv_words` checks the thread
  word stays zero.
- **No host FS/GS in any profile, ExactNative included.** Every FS-relative
  operand becomes a checked access at `tp + displacement` from the participant
  context. Windows offers no supported way to set a thread's FS base, and GS is
  the host TEB, so a native thread-pointer register would not be portable.
  Implemented: `ThreadBlock::tp` is a `GuestVa` and the pool reads and writes
  guest memory only through `nw-memory`; nothing in `tls` touches FS/GS.

## Pool: `nw_exec::tls::ThreadPool`

`ThreadPool::new(memory, plan, templates, PoolConfig { base, slots, stack_bytes,
guard_bytes })` creates every slot up front: one guest stack backing and one thread
block backing per slot, both mapped read-write. Slot i occupies
`[base + i*stride, base + (i+1)*stride)` as `guard | stack | guard | block`, so each
stack has an unmapped gap on both sides and the next slot begins with its own lower
gap. Holes cost no backing and resolve `OutOfBounds`. Sizes are multiples of the
loader's `LAYOUT_PAGE` (16 KiB); `base` is a multiple of
`max(LAYOUT_PAGE, plan alignment)`.

`nw-memory` has no address reservation, so the window must not overlap any other
planned placement. A window overlapping the fixture runtime's TLS range
`[0x6000_0000, nw_exec::SERVICE)` is rejected with `Config`; other placements
(loaded modules, future heap/VM windows) are the caller's responsibility until #64
provides placement.

`templates[i]` must have exactly module i's initialized length. Missing, extra or
wrongly sized templates return `Template`; zeroes are never substituted.

Creation publishes nothing until every slot is mapped and a mapping-table read
shows the window holds only the pool's own mappings, so every guard gap is a hole.
On failure, `ThreadPool::new` returns `PoolCreateError`. Its `error()` reports the
original error, or `Rollback { cause, cleanup }` when cleanup also failed. The
error retains every unfinished backing/mapping record: `pending_regions()` counts
them and `retry_cleanup()` retries without waiting. After the blocking mapping
snapshot or backing lease is released, finish cleanup before retrying pool
creation at the same addresses. Successfully released records are removed; an
unmapped backing whose free failed stays owned for the next attempt. This costs
O(T) metadata traversal and at most 2T unmap/free calls per retry, with O(T)
retained metadata for at most 128 regions. Memory's tree operations add
O(T(log M + log B)) for M mappings and B backings, plus host release costs.

No failed construction becomes a usable pool. Dropping `PoolCreateError` makes one
best-effort cleanup attempt; if that is still blocked, the resources remain in
`Memory` until shutdown. Dropping the error does not prove rollback completed.
There is deliberately no automatic conversion that discards cleanup ownership
into the Copy TLS `Error`. Callers that abort the whole memory may report
`error()` explicitly; callers that continue must retain and retry the owner.

`start()` takes the lowest free slot (64-bit busy mask), copies the shared block
image (templates, explicit zero tail and padding, DTV generation), patches the
`tp`-dependent words (self-pointer, DTV address, DTV entries) and writes the whole
block in one `write_exact`. Only then does it mark the slot busy and return a
`ThreadBlock { tp, block, stack }`. A failed write leaves the slot free. The zero
fill is explicit on every start, so a reused slot never relies on fresh-backing
zeroes. `exit(block)` checks the slot's start token (process-unique) and returns
the slot; a block from another pool or an earlier start returns `StaleThread`.
`close()` returns `Busy` while a thread is running, then releases every region.
A failed release is kept and retried by the next `close()`. Dropping the pool is
best effort: with no running thread it closes and ignores errors; with a running
thread (whose block may still be in use) it releases nothing and leaves the regions
to `Memory::shutdown`. Call `close()` to see errors.

The thread pointer is a guest address (`GuestVa`), never a host pointer. No host
FS/GS register is read or written. Guest RSP is a guest address inside `stack`.

### Why a pool mapped up front (design gap G7)

`Memory::map` returns `Busy` while a mapping snapshot is pinned, and a checked
execution session keeps one pinned. So stacks and TLS blocks must exist before the
address space is frozen. **Decision: the bounded pool is the first gate** — because
it needs no new `nw-memory` API, its 64 slots match the coordinator's participant
limit, and every stack and block is mapped and checked before guest code runs.
Threads beyond the pool fail with `Exhausted` (`ThreadPool::new`, test
`slot_and_budget_exhaustion_start_no_thread`). **Decision: #64 owns the later
quiesce/unpin/edit/refreeze transition** that heap/VM services and threads beyond
the pool will need — because mapping and freeze state live in `nw-memory`. That
transition must require a sealed epoch and reject capabilities of the old space as
stale; the pool keeps working unchanged across it.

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
| `tp_offset`, `template_bytes`, `relocation_value` | O(1) | none |
| `ThreadPool::new` | O(S+K) image, 2T allocate+map, O(M) table read, O(log M + T) gap count | O(S+K) host image; O(T(S+K+stack)) guest bytes reserved |
| `start` | O(S+K) copy + one O(log M) checked write | O(S+K) transient |
| `exit` | O(1) | none |
| `close` | O(T) releases | none |

M is the number of existing mappings. Measured counts, Host backend, Windows, 16 KiB
stacks, modules of 64 bytes (48 initialized, alignment 16), DTV layout:

| K modules | block bytes | T threads | backings / mappings | logical bytes | rounded / mapped bytes | start writes / bytes |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 152 | 1 / 8 / 64 | 2 / 16 / 128 | 16,536 / 132,288 / 1,058,304 | 20,480 / 163,840 / 1,310,720 | 1 / 8 / 64 writes; 152 / 1,216 / 9,728 bytes |
| 16 | 1,232 | 1 / 8 / 64 | 2 / 16 / 128 | 17,616 / 140,928 / 1,127,424 | 20,480 / 163,840 / 1,310,720 | 1 / 8 / 64 writes; 1,232 / 9,856 / 78,848 bytes |
| 256 | 18,512 | 1 / 8 / 64 | 2 / 16 / 128 | 34,896 / 279,168 / 2,233,344 | 36,864 / 294,912 / 2,359,296 | 1 / 8 / 64 writes; 18,512 / 148,096 / 1,184,768 bytes |

Every count is linear in T, and each start writes exactly one block. The test
`costs_scale_linearly_in_threads_and_template_bytes` asserts these formulas on both
backends and returns to baseline stats after `close`.

## Evidence

Unit tests in `crates/nw-exec/src/tls/tests.rs` and `tls/pool/tests.rs`:

- planner: nonzero offsets, mixed alignments (1 to 4,096), `p_align` 0 equal to 1,
  zero-memory module, empty plan, no-DTV layout, every rejection (including
  `tcb_align` below 16, which would otherwise leave `tp % 8 == 3`), caps checked
  before work, stale/forged ids, and 20,000 generated inputs compared with an
  independent u128 oracle (reaching acceptance, more than 300 plans with misaligned
  images, and all four descriptor rejections);
- pool, each on the Model and Host backends: exact template bytes, zero tails,
  padding, `tp % 16 == 0`, self-pointer and every DTV word, with offsets recomputed
  from the descriptors rather than taken from the plan or the pool's image; 2, 3, 17 and 64 host threads writing their TLS and stacks concurrently with
  no cross-visibility; guard gaps unmapped on both sides (reads/writes fail, straddling
  writes change nothing); a foreign mapping in a gap or a stack rejects with baseline
  stats; slot exhaustion and a budget that runs out mid-creation; invalid configs and
  templates before allocation; an injected failure at every allocate/map step rolls
  back to baseline; failing cleanup reports `Rollback`; an injected write failure
  publishes nothing; a failed close step is retried; a scribbled, reused block is
  fully rewritten; a block from another pool is stale; a different `TlsLayout` moves
  the words without changing the pool; neighbours ending exactly at the window start
  or starting exactly at its end are accepted, and one-byte overlaps at either edge
  rejected; windows over the fixture TLS range reject; a pinned mapping snapshot
  fails creation with `Memory(Busy)`, rolled back, and a retry succeeds; dropping an
  idle pool releases everything, dropping one with a running thread releases nothing.

The pool tests (including the 64-thread isolation test) passed 100 consecutive runs
in debug and 100 in release on Windows. Eighteen deliberate breaks were each caught
and then restored exactly: skipped block rewrite on reuse, no module-id generation
check, wrong offset formula order, no rollback, missing upper guard gap, publishing
before the write, accepting misaligned descriptors (a rejection since replaced by
rtld placement), accepting a stale thread token,
skipping the guard-gap check, skipping the final static-size rounding, the gap
check's lower boundary (`<= start` to `< start`), its upper boundary (`< end` to
`<= end`), DTV entries off by one, a missing DTV max-index word, dropping the
16-byte `tcb_align` minimum, not normalizing `p_align` 0, not rejecting the fixture
window, and a `Drop` that does not close.

Failure injection wraps the memory service in the test only, through a private
`Port` trait implemented by `Memory`. There is no production failure knob.

## Limits

- Templates are supplied by the caller. Snapshotting relocated template bytes from
  canonical memory, all-or-fail, is the slice shared with #65; until then tests use
  authored templates with no relocations inside them.
- TLS relocations are computed here and applied by #65. **Decision:** the
  supported kinds are the general/local-dynamic pair DTPMOD64 (16) and DTPOFF64
  (17) and the initial-exec offset TPOFF64 (18). As FreeBSD rtld amd64
  `reloc_non_plt`: DTPMOD64 adds `TlsModuleId::index` to the word in place and
  DTPOFF64 adds `value + addend` (`TLS_DTV_OFFSET` 0), both with rtld's unsigned
  wraparound; TPOFF64 replaces the word with `value + addend - tp_offset`. Where
  rtld would silently compute an offset outside the block, a target outside
  `[0, memory_bytes]` rejects with `Relocation`. Every other psABI TLS kind
  (19-23, including DTPOFF32 and TPOFF32, and the TLSDESC family 34-36) is
  `TlsKind::Unsupported`, a typed outcome distinct from `NotTls`, so the linker
  rejects it instead of treating it as an ordinary relocation. Templates are
  snapshotted after relocation and before the first thread — because the index
  is already the 1-based module number rtld uses, and relocations can write into
  the TLS init image, so a snapshot taken before them would start threads with
  unrelocated bytes. Implemented: `TlsKind::of` and
  `StaticTlsPlan::relocation_value(kind, id, value, addend, in_place)` (tests
  `tls_relocation_kinds_are_supported_unsupported_or_not_tls`,
  `tls_relocation_values_follow_rtld_amd64`, which includes nonzero and
  wrapping in-place words); `ThreadPool::new` copies the templates into its
  block image once, so every thread starts from the bytes passed at creation.
  Interface for #65: the loader's linkage report classifies kinds with
  `TlsKind::of` semantics (it counts only 16 today) and blocks `Unsupported`, its
  relocator stores `relocation_value` for each supported kind with the word it
  read in place, and it finishes before `ThreadPool::new`.
- Dynamic TLS (modules loaded after threads start, `__tls_get_addr` growth) is not
  supported; a later slice must reject it before publication.
- A reused slot's stack is not cleared on start: that would cost O(stack) per start.
  Fresh stacks are zero. Guest code must not depend on stale stack contents.
- `nw-memory` has no address reservation. The gap check proves the guard gaps are
  holes when the pool is created; the window's owner must not map into it before the
  address space is frozen.
- Dropping a `ThreadPool` with a running thread, or after a failed release, leaves
  its regions to `Memory::shutdown`.
- Initializer order is slice 4; coordinator integration and concurrent lifecycle
  repetition are slice 6. Entry-context limits are in the entry section below.
- Linux was checked with Clippy only; the pool tests have not been run on Linux.

## Entry context: `ThreadPool::prepare_entry` (slice 3)

`pool.prepare_entry(&thread, &EntryRequest { target, kind, args, block })`
turns a running thread from this pool into the argument and stack part of the
initial guest state for the SysV x86-64 guest ABI
([execution boundary](EXECUTION_BOUNDARY.md)): entry PC, RDI, RSI, RDX, RCX, R8,
R9, RSP, the thread pointer (FS base) and the stack frame. It runs nothing. The
module (`tls/entry.rs`) is `#![forbid(unsafe_code)]`. A thread from another pool
returns `StaleThread`.

The rest of the psABI entry state is the `GuestCaller`'s (#63's) job, not part of
the context: RFLAGS.DF clear, MXCSR `0x1F80`, x87 control word `0x37F`, RBP 0 for
a process entry (outermost frame) and AL (vector-register count) for a varargs
call. No consumer needs them as values yet, so they are documented, not exposed.

`prepare_entry` takes `&mut ThreadBlock` and the `EntryContext` keeps that
borrow: a thread has at most one live context, and cannot `exit` while it
exists. A second simultaneous context on the same thread does not compile (a
`compile_fail` doctest on `prepare_entry` proves it), because both frames would
be written at the same stack end. It builds only an **outermost** entry on an
idle stack. Nested entries (callbacks into guest code while guest frames are live,
which must start below the caller's RSP - 128 red zone) are a later slice.

The frame ends exactly at the stack's end and is written in one `write_exact`.
Stacks are whole layout pages, so the end is always 16-byte aligned; this is a
`debug_assert` in `prepare_entry` and a pool test
(`every_stack_ends_on_a_layout_page`), not a rounding step. Two entry kinds, both
from the public AMD64 psABI:

- **`EntryKind::Call`** pushes `RETURN_SENTINEL`, so `(rsp + 8) % 16 == 0`
  (RSP is 8 mod 16 at a function's first instruction). The sentinel is
  `0x8000_0000_0000_0000`: non-canonical under both 48- and 57-bit addressing, so
  it is never a mapped guest address and a native `ret` to it faults.
- **`EntryKind::Process`** (psABI 3.4.1, process initialization) pushes no return
  address: `rsp % 16 == 0` and `[rsp]` is argc. It requires an argument block.
  psABI passes an exit function in RDX; the caller supplies it as
  `Arg::Value`.

**Argument block (`ArgBlock { argv, envp, auxv }`), from low to high
addresses:** argc; one pointer per argv string; 0; one pointer per envp string; 0;
the auxv `(type, value)` pairs; `(0, 0)`; the argv then envp strings, each
NUL-terminated; zero padding to a multiple of 16. The block always starts
16-byte aligned (right after the sentinel for a call). Strings must not contain
NUL and auxv types must be nonzero (`Entry`), because the terminators are added
here. Each register is `Arg::Value(u64)` or the guest address of the block,
argv, envp or auxv (`Arg::Block`, `Argv`, `Envp`, `Auxv`). So both
"argc/argv on the stack" (psABI process entry) and "pointer to the block in a
register" conventions can be expressed without choosing one here. A block
register without a block, or a process entry without a block, returns `Entry`.

Checks, in order and before any write: the thread is running in this pool; the
string and auxv counts (O(1)); the summed string lengths against the byte cap
(O(count), before reading any string byte); then the NUL scan, so it never reads
more than the cap; the whole frame against the frame cap; the frame against the stack window
(`Stack` if `rsp` would fall below the stack's start, so it never reaches the
guard gap). Arithmetic is checked. A failed write returns the memory error and
no context; `write_exact` changes no byte on failure.

`GuestCaller::run(&EntryContext) -> Result<u64, nw_exec::Error>` is the interface
#63's CPU bridge implements: run from the context until the guest returns to the
sentinel or exits, returning RAX. This slice has no production implementation;
the tests use a model caller that reads guest memory only.

| Cap | Value | Checked |
| --- | --- | --- |
| argv + envp strings | 1,024 (`MAX_ENTRY_STRINGS`) | before any per-string work |
| auxv pairs | 64 (`MAX_ENTRY_AUXV`), terminator excluded | before any per-string work |
| Frame bytes (sentinel, block, strings, padding) | 64 KiB (`MAX_ENTRY_FRAME_BYTES`) | strings during the pass, frame before encoding |
| Frame within the stack | stack length, 16 KiB minimum | before encoding |

**Cost:** O(n + b) time and O(n + b) transient host memory for n argv, envp and
auxv entries and b string bytes, that is, linear in the frame bytes, plus one
O(log M + frame) checked write for M mappings. Nothing is allocated in guest
memory: the stack already exists in the pool. Exactly one write per prepare, of

`frame = (8 if call) + round_up(8 * (argc + envc + 2 * auxc + 5) + Σ(len + 1), 16)`

bytes. Three sizes from the tests: a call with no block writes 8 bytes; the
hand-checked block below writes 96 bytes (process) or 104 (call); 1,024
one-byte (empty) strings and 64 auxv pairs write 10,296 bytes (call).

**Evidence** (`crates/nw-exec/src/tls/entry/tests.rs`; every test uses only
guest memory and a model `GuestCaller`, no native execution):

- exact bytes and registers against a hand-written oracle (`argv = ["a", "bc"]`,
  `envp = ["X=1"]`, one auxv pair: 80 bytes of words, 9 string bytes, 7 padding
  bytes) for both kinds and both memory backends;
- an independent oracle that lays the block out top-down (strings first) compared
  byte for byte, with the stack below RSP left untouched, for string lengths
  covering every residue mod 16 three times, 0 to 2 auxv pairs and 0 or 1 envp
  string, in both kinds: RSP is 0 mod 16 (process) or 8 mod 16 (call) every time;
- every cap at its limit accepted and one over rejected (`Limit`), the frame cap
  reached by words when the strings alone fit, a string over the byte cap that
  also contains a NUL (`Limit`: the cap is checked before the scan), NUL inside a
  string, auxv type 0,
  a block register or process entry without a block (`Entry`), each leaving the
  stack unchanged;
- a frame exactly the stack's size accepted with RSP at the stack's start; 8
  more bytes (the sentinel) or one more string byte return `Stack`;
- the self-pointer read back through guest memory at `tp` equals `tp` (a
  scribbled one is reported by the model), and a foreign thread is `StaleThread`;
- an injected write failure returns the error, writes nothing and publishes no
  context; the retry writes once;
- 64 threads preparing contexts concurrently (both kinds, four times each),
  then every frame and self-pointer re-read as its owner's, on both backends;
- the FreeBSD amd64 start mapping (decision 1 below): RDI = block address =
  RSP + 8, 16-byte aligned, `RSP = ((RDI - 8) & !0xF) + 8`, RSI = the exit value,
  argc read at RDI;
- a `compile_fail` doctest: two live contexts on one thread do not compile; the
  same calls one after the other do.

All eight original entry tests (including the 64-thread test) passed 100 consecutive runs
in debug and 100 in release on Windows, every exit code 0. Sixteen deliberate
breaks were each caught and then restored exactly: no sentinel pushed, block padded
to 8 instead of 16, envp register off by one word, auxv register off by one word,
no auxv terminator, no string NUL, string cap off by one, no stack-window check, no
stale-thread check, a failed write ignored, interior NUL accepted, auxv type 0
accepted, block register past argc, a process entry without a block accepted, the
NUL scan moved before the byte cap, and the context holding the thread by `&`
instead of `&mut` (caught by the `compile_fail` doctest).

**Limits:**

- Only integer argument registers. No XMM arguments, stack-passed arguments,
  varargs or aggregate returns; a call needing them is not expressible here.
- auxv values are caller-supplied integers. auxv entries that point at data in
  the information block (for example a random-bytes or file-name entry) are not
  supported.
- The entry PC is not checked; admitting it as a callable target is #63's job.
- Process parameters and SDK metadata are not parsed; the caller provides the
  block contents.
- The red zone (128 bytes below RSP) is inside the stack only if the frame leaves
  room; the guard gap below the stack catches deeper writes.
- Outermost entries only, on an idle stack; nested callback entries are a later
  slice.
- The context is not yet bound to a coordinator participant (slice 6).

**Decisions for this slice:**

1. **Process entry: the FreeBSD amd64 start, `EntryRequest::freebsd_amd64_process`.**
   A call entry with the argument block's address (argc word) in RDI, the exit
   procedure in RSI and the other argument registers 0, so RSP + 8 is the block
   and `RSP = ((RDI - 8) & !0xF) + 8`. Because the guest runtime is a
   FreeBSD-derived amd64 ELF runtime and its own startup code expects what
   FreeBSD produces (checked against that source). This combines two FreeBSD
   paths: the stack shape is the kernel's start without rtld (`exec_setregs`:
   RDI = the argc word = RSP + 8), and the exit procedure in RSI is rtld's
   handoff (`rtld_start`). FreeBSD's amd64 `crt1` reads only RDI (the argument
   block) and RSI (the exit procedure) at entry, so for the guest's startup
   code the combination is equivalent to either path. psABI process entry
   stays available as `EntryKind::Process` but is not the default. Implemented in `tls/entry.rs`; test
   `call_entry_with_block_in_rdi_matches_the_freebsd_amd64_start`. A variant with
   argc at `[rsp]` and RSP ≡ 8 mod 16 stays inexpressible: neither psABI form
   puts it there.
2. **Return recognition: `RETURN_SENTINEL` (`0x8000_0000_0000_0000`) and a checked
   compare, `EntryContext::is_return(target, rsp_after)`, before the
   derived-code lookup of every `RET` or indirect target; a return also needs a
   balanced stack.** Because a fault-based trap would need native fault
   recovery, which the #17 boundary does not do (native faults end the worker),
   while a compare is O(1) and deterministic. `is_return` is `Ok(true)` only for
   a call entry's sentinel with the stack pointer after the pop equal to the
   entry RSP + 8; the sentinel with any other stack pointer is the typed fault
   `UnbalancedReturn`, never a clean return. Implemented:
   `EntryContext::is_return`, used by the model caller; test
   `only_the_sentinel_of_a_call_entry_is_a_return` (balanced, three unbalanced
   stack pointers, other targets, a process entry). Interface for #63: its RET
   and indirect dispatch calls `is_return` with the popped target and the RSP
   after the pop, and stops on a non-canonical target rather than masking or
   translating it. Only under that rule does the non-canonical sentinel make a
   missed compare fault instead of running guest bytes.
3. **Process parameters and SDK metadata are parsed by #65, not here.** Because
   they live in the container metadata that `nw-loader` (#65's area) already
   decodes; this module takes finished values as `ArgBlock` and parses nothing.
   Implemented: `tls/entry.rs` has no loader dependency.

Each new behaviour was mutation-checked and restored exactly: RDI as `Argv`
instead of `Block`, a process instead of a call entry, the exit value dropped,
`is_return` ignoring the entry kind, and `is_return` true for any target each
failed a test. The balanced-stack rule was checked the same way: no stack
check, a check against RSP instead of RSP + 8, and an unbalanced return
reported as `Ok(false)` instead of `UnbalancedReturn` each failed a test.

## Decisions made, and why

1. **TCB/DTV layout: `TlsLayout::FREEBSD_AMD64` (24-byte `struct tcb`, self
   word at 0, DTV word at 8, FreeBSD rtld DTV format); no errno/handle words; no
   host FS/GS in any profile.** Variant II and FreeBSD `sys/x86/include/tls.h`
   fix those words; anything else would be guessed console truth; Windows has no
   supported FS-base setter. Implemented in `tls.rs`, tested by
   `freebsd_amd64_layout_matches_struct_tcb` and
   `freebsd_amd64_layout_writes_only_self_and_dtv_words`. Kept as a parameter so
   a proven word is a value change.
2. **The up-front bounded pool is the first gate; #64 owns a later refreeze
   transition.** The pool needs no new `nw-memory` API and matches the 64-slot
   roster; mapping and freeze state are `nw-memory`'s. Implemented by
   `ThreadPool`; `slot_and_budget_exhaustion_start_no_thread`.
3. **TLS relocations: kinds 16/17 (general/local dynamic) and 18 (initial exec)
   with rtld amd64 values, DTPMOD64/DTPOFF64 added to the in-place word and
   TPOFF64 replacing it; other TLS kinds a typed `Unsupported`; out-of-block
   targets reject; templates snapshotted after relocation, before the first
   thread.** This matches rtld, and relocations may write into the init image
   (above). Implemented by `TlsKind`, `TlsRelocation` and `relocation_value`,
   tested by `tls_relocation_kinds_are_supported_unsupported_or_not_tls` and
   `tls_relocation_values_follow_rtld_amd64`; applying them is #65's.
4. **Misaligned TLS images are placed with rtld's `calculate_tls_offset` rule,
   not rejected.** Valid ELF allows them and the block keeps the image's
   residue. Implemented in `StaticTlsPlan::new`; tests
   `misaligned_images_follow_rtld_calculate_tls_offset` and
   `planner_matches_independent_oracle_on_generated_inputs`.
5. **Entry convention, return sentinel and parameter parsing (entry section).**
   The FreeBSD amd64 start as `EntryRequest::freebsd_amd64_process`; returns
   recognised by `EntryContext::is_return(target, rsp_after)` before any
   derived-code lookup;
   #65 parses process parameters; a sentinel return with an unbalanced stack is
   `UnbalancedReturn`. Tested by
   `call_entry_with_block_in_rdi_matches_the_freebsd_amd64_start` and
   `only_the_sentinel_of_a_call_entry_is_a_return`.

Also decided in this slice: treat `p_align` 0 as
1; `tcb_align` at least 16; one backing per thread block and one per stack; 16 KiB
guard minimum; reject the fixture TLS range; caps above.

Each new behaviour was mutation-checked and restored exactly: TCB size 24 to
32, DTV word 8 to 16, kind 17 unclassified, DTPMOD off by one, TPOFF64 sign
flipped, and the block-range check widened to `tp_offset`. Every mutation
failed at least one test. The review revision was checked the same way: the
in-place word ignored for DTPMOD64 or DTPOFF64, added for TPOFF64, kind 21 or 36
treated as not TLS, and the offset residue computed without `p_vaddr` or with
its sign flipped; each was caught and the source restored exactly.
