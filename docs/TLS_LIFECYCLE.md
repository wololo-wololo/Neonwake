# Static TLS plan, thread pool, entry context and guest threads (#66, slices 1-3 and 6)

3 December 2026: guest-thread TLS loads now read canonical memory on every load,
including between imports/polls. Another participant can write a TLS alias in
the same epoch. Earlier per-epoch cache descriptions and cached-load timings
below describe historical behavior; see [CPU_PROVIDER.md](CPU_PROVIDER.md).

Implementation contract, 2 December 2026. This covers slices 1-3 and 6 of
[#66](https://github.com/wololo-wololo/Neonwake/issues/66): a pure static TLS
layout planner, a bounded pool of per-thread TLS blocks and guest stacks on
`nw-memory`, the initial guest entry context checked against an authored ABI
oracle, and [guest threads](#guest-threads-nw_execthreadguestthread-slice-6)
that run as coordinator participants on their own slot. Initializer order, TLS
relocations, template snapshots after relocation and dynamic TLS are other
slices. Only the guest-thread section runs guest code, and none of it changes the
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
- **No emulator-written errno or handle words in the TCB.** errno and thread handles belong
  to the guest's libc and thread library (FreeBSD keeps errno in the thread
  library's per-thread record, reached through the TCB). Writing guessed words
  would plant false console truth; a word is added to `TlsLayout` only when a
  loaded module is shown to read it before its own thread setup. Implemented:
  `TlsLayout` has no such field, and
  `freebsd_amd64_layout_writes_only_self_and_dtv_words` checks the thread
  word stays zero. The #67 `ErrnoLocation` word is outside the TCB: an
  8-byte word after each slot's TLS block (`ThreadBlock::errno`,
  `ERRNO_BYTES`), zeroed at every start and written only by the guest.
- **No host FS/GS in any profile, ExactNative included.** Every FS-relative
  operand becomes a checked access at `tp + displacement` from the participant
  context. Windows offers no supported way to set a thread's FS base, and GS is
  the host TEB, so a native thread-pointer register would not be portable.
  Implemented: `ThreadBlock::tp` is a `GuestVa` and the pool reads and writes
  guest memory only through `nw-memory`; nothing in `tls` touches FS/GS.

## Initial-thread TCB admission (#140)

The layout above is a parameter for authored work. It is not proof of the
console TCB. Only one TCB field has independent public evidence: the
[x86-64 psABI](https://gitlab.com/x86-psABIs/x86-64-ABI) TLS model requires
`%fs:0` to hold the thread pointer itself, so a load of tp + 0 yields tp.
The static TLS blocks below tp also follow public specifications. Their
offsets come from the Variant II rule. Each template's initialized bytes and
zero tail come from PT_TLS `p_filesz`/`p_memsz`
([gABI program header](https://gabi.xinuos.com/elf/07-pheader.html)). Module
identities are minted by the plan and checked by generation. The DTV pointer,
the thread-library word, the DTV itself and any errno word are donor layout
choices with no console evidence.

`TcbGuard` turns that into a first-stop refusal. Every `ThreadPool` records
its slots' tp geometry and guarded extent: the bytes at and above each tp
that the plan writes (TCB, DTV padding and DTV). `ThreadBlock::tcb` and
`Entry::tcb` carry the guard. Each Machine memory access checks it in O(1),
including operand, stack, atomic and vector accesses and accesses by a
constructor or callback. The only admitted access is an 8-byte read of a
slot's tp + 0, and only when the layout's self word is at 0. Any other read,
write or atomic that overlaps any slot's extent fails before memory is
touched, including another live thread's words. The error is
`Error::Tls(tls::Error::UnprovenTcb)` (`tls-unproven-tcb-word`). This covers
FS-relative operands and the same words reached through the loaded self
pointer. The static TLS service, errno word and stacks lie outside the extent.

Service copies through guest pointers are checked the same way. Starting a
pool thread binds the pool's guard to its coordinator with `bind_pool`.
Session roots and created threads are started this way. A second, different
pool is `StaleCapability`. `ServiceAccess::read`/`write` then refuse an
overlap before copying, so a guest cannot pass a TCB word to an output
parameter or an input buffer. `ServiceAccess::check` refuses the same words,
so a service that checks every output before writing never leaves a partial
result on them. Only
the pool's own block write (`write_block`) fills those words. An `Entry`
built without a pool (the fixture page or authored registers) carries
`TcbGuard::NONE`, because no emulator-written TCB exists there. The same
holds for `Machine::step` with authored `Registers`. The native fixture
runtime does not use the guard: it admits only FS displacements from -64 to
-8, which lie below tp.

Admitting another word is a deliberate code change. It needs the evidence
listed in [the TCB and argument evidence gates](STARTUP_TCB_ARGUMENT_EVIDENCE.md).
Guest-owned initialization of a word, such as a thread library storing its
own record, is also refused until that word's meaning and owner are proven.

Tests: `tcb_guard_refuses_every_unproven_control_word_of_every_slot` compares
every address around four slots and every access width against a
brute-force oracle. It covers the exact first profile, a wider TCB and a
non-zero self word. The `initial_abi` Machine tests use both canonical
backends to cover the self word, a static TLS read through it, the DTV and
thread words, narrow, straddling and write accesses, created threads reading
another thread's words, service copies, a reserved thread's block write and
a constructor refused before the entry. Cost: one division and a constant
number of comparisons per guest memory access or service copy, with no
allocation. The guard adds 40 bytes to each `Registers`, `Entry`,
`ThreadBlock`, `ThreadPool` and coordinator state. It also adds 40 bytes to
the Machine's per-step scalar copy and each saved callback frame.

## Canonical execution update (3 December 2026)

`GuestThread` is portable and `run_machine` consumes the existing owner through
`Machine`, preserving participant-before-slot cleanup on success, explicit exit,
failure and cancellation. The legacy Windows fixture runtime is unchanged.
`run_initialized` adds explicit scalar constructor calls on that same owner before
entry; see [INIT_LIFECYCLE.md](INIT_LIFECYCLE.md). These are authored execution
capabilities, not a linked target startup profile.

The pool now rounds TLS+errno backings and mappings to `LAYOUT_PAGE` (16 KiB).
Every start clears the complete padding as well as TLS, TCB, DTV and errno.
`ThreadBlock::block()` keeps its logical length. Full owned pages are charged to
Memory; guard gaps remain unmapped. This makes pooled threads representable by the
native canonical provider without weakening its partial-page checks. Costs below
from the original pool implementation are historical where explicitly marked.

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
image (templates, explicit zero tail and padding, DTV generation, and the zeroed
errno word after the block), patches the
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

The following table is historical, before page-rounded TLS+errno storage. The
current test still measures 1/8/64 threads and 1/16/256 modules, now charging and
copying 16/16/32 KiB per thread block respectively (including errno and padding).
With a 16 KiB stack, total backing bytes per thread are 32/32/48 KiB. Mapping and
backing counts remain two per thread; each start remains one checked block write.
These are allocation/copy counts, not physical-residency or throughput results.

| K modules | historical block bytes | T threads | backings / mappings | historical logical bytes | historical rounded / mapped bytes | historical start writes / bytes |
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
  repetition are slice 6 (see Guest threads). Entry-context limits are in the entry section below.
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
- A context is bound to a coordinator participant only through a guest thread (slice 6, below).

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

## Guest threads: `nw_exec::thread::GuestThread` (slice 6)

Before admission/reservation or any TLS/frame write, `GuestThread::start` and
`GuestThread::start_reserved` require the pool's
canonical `Memory` identity to match the coordinator's port. `ModelPort` compares
the shared address-space owner in O(1); clones match, independently created
memories do not even when their guest VA layouts coincide. A mismatch is
`StaleCapability`; ports that cannot prove identity default to
`UnsupportedProfile`. Rejection consumes no participant or pool slot and cannot
overwrite another address space's same-address TLS. This check grants no byte
access: existing epoch leases and range/permission checks still govern writes.

A guest thread is one pool slot (TLS block and guest stack) bound to one
coordinator `Participant` and run on the native runtime (Windows x64 only,
like `Runtime`). The module (`src/thread.rs`) is `#![forbid(unsafe_code)]`.

```rust
let thread = GuestThread::start(&coordinator, &pool, &request, tag)?; // pool: Arc<Mutex<ThreadPool>>
let (id, tp, stack, entry) = (thread.id(), thread.tp(), thread.stack(), thread.entry());
let exit: Exit = thread.run(&runtime); // runs on the calling host thread
// exit.tag, exit.result: Result<u64, Error>, exit.value(): Option<u64>
```

- **`start`** admits a participant (`Coordinator::enter`), takes the pool's
  lowest free slot and writes its whole TLS block (`ThreadPool::start`'s image,
  explicit zero tail, self word, DTV) and then the entry frame
  (`prepare_entry`: the sentinel for a call entry) in two checked writes
  through `Participant::write`. Nothing runs yet. Every error (admission
  `Busy`/`Limit`/`Cancelled`/`Closed`, `Tls(Exhausted)`, a request rejected
  after the slot was taken such as `Tls(Stack)`, a write error `Memory(..)`)
  returns the slot and exits the participant.
- **`start_reserved(coordinator, &mut sealed, pool, request, tag)`** is the
  same start for a thread created by a service (#67 `ThreadCreate`): it takes
  a reserved participant (`Coordinator::reserve`) and writes the TLS block and
  entry frame through `Coordinator::service` inside the creator's sealed
  epoch. The thread runs from the next `resume`. Errors return the slot and
  exit the participant, as for `start`.
- **`run`** hands the thread itself to `Runtime::run_entry` as its
  participant view and runs on the calling host thread: the entry's PC and
  argument registers; FS-relative loads read `tp + displacement` (decision 3);
  every import is a coordinator request whose frame copy is written at
  `[entry.rsp - 16, entry.rsp)` on the slot's canonical stack, right under the
  entry's return target; the stack claim is the slot's `entry.rsp`. On a clean
  native return the run reads `[entry.rsp]` back through the participant and
  accepts it only if `Entry::is_return(target, entry.rsp + 8)` is true, then
  returns RAX. The runtime ends the run by exiting its participant, which for
  a guest thread is its `Drop`: the participant leaves the roster, then the
  slot is returned, before `run` returns.
- **Every path releases.** `run` on success, error or cancellation; a thread
  dropped without `run`, or unwound through by a panic, exits its participant
  (so the session never sees `ParticipantLost`) and frees its slot in `Drop`.
  A panic inside guest services is already caught by the runtime (sticky
  `ImportPanic`).
- **Exit hook for #67.** `Exit { tag, result }` is returned after the slot is
  free. `tag` is the creator's (the #67 thread handle); `Exit::value()` is
  `Some(rax)` only for a clean return. The owner (the driver that holds #67's
  `Waits`) calls `waits.exit(handle, value)` with it; the probe forwards exits
  through an `mpsc` channel as that driver would. Services wiring (thread
  create/join imports) lands with #67's dispatcher.
- **Concurrency.** Up to 64 guest threads (the pool and participant limit),
  each its own participant, slot and stack claim. The driver's
  quiesce/seal/service/resume covers all of them; `Coordinator::cancel` stops
  all (each `Exit` is `Err(Cancelled)`, nothing is readmitted, a later `start`
  is `Cancelled`).

`Entry` (`tls::Entry`, from `EntryContext::entry()`) is the context's plain
register values (PC, RSP, arguments, tp, return target) for a runner that owns
the thread itself; `EntryContext::is_return` delegates to `Entry::is_return`.
`ThreadPool::start_by` and `prepare_entry_by` (crate-internal) are `start` and
`prepare_entry` with the single write done by a caller-supplied writer; the
`Memory` versions call them, so every existing pool and entry test covers the
shared code. `nw_exec::Error::Tls(tls::Error)` carries pool and entry errors
other than memory ones (decision 10).

**Costs.** `start`: O(P) admission scan (P <= 64), O(1) slot pick (busy mask),
O(S + K) block image copy plus one O(log M + S + K) checked write, O(n + b)
frame encoding plus one checked write; the pool lock is held for the two
writes. `run`: the per-import and poll costs of `run_participant` are
unchanged (O(1) on the participant side plus the coordinator's phase
transfer), plus clearing the 57-entry TLS cache after each import and slow
poll. A TLS load is O(1): the first load of a displacement in each CPU epoch
takes the coordinator lock for one 8-byte checked port read (O(log M + log B)),
every later one in that epoch reads the run's cache with no lock. The return
check is one 8-byte read. Exit: O(1) participant exit, O(1) slot release, and
the stack claim's O(log R) removal from a set of at most R = 64 live runs
(bounded, so O(1)). No guest memory is allocated or mapped per thread, and no
host thread is spawned per run.

**Performance** (`nw-exec-probe threads-bench`, release, Windows 11, AMD
Ryzen 7 9800X3D (8 cores, 16 hardware threads), best of five, other agents'
builds running; test `guest_thread_benchmark`, ignored by default). A TLS load
loop is `L: mov rax, fs:[-8]; dec rdi; jnz L`, 200,000 loads per thread, all
threads concurrent; "per thread" is wall time / loads per thread, "aggregate"
is wall time / all loads:

| Measurement | Before (every load through the coordinator lock; a worker spawned per run) | After (per-epoch cache; run on the calling thread) |
| --- | --- | --- |
| TLS load, 1 thread | 118 ns | 77 to 79 ns |
| TLS load, 16 threads, per thread / aggregate | 2,556 ns / 160 ns | 232 to 236 ns / 14.5 to 14.8 ns |
| TLS load, 64 threads, per thread / aggregate | 10,477 ns / 164 ns | 790 to 794 ns / 12.4 ns |
| Start, run (one TLS load) and exit of one thread | 63,449 ns | 595 to 636 ns |

Before, 64 threads cost 89x the single-thread per-load time and the
aggregate stayed at the single-lock rate (about 160 ns per load whatever the
thread count): every load serialized on the coordinator mutex. After, the
aggregate scales with the hardware threads (12.4 ns at 64 threads against
78 ns alone, 6.3x on 8 cores); per-thread time at 16 and 64 threads is the
16 hardware threads being shared, not a lock. The remaining ~77 ns per load is
the translated helper call (saving every volatile register and the full
FXSAVE state), unchanged by this slice.

**Decisions:**

1. **Decision: the native frame stays on the calling thread's host stack; the
   slot's canonical guest stack holds the entry's return target and the
   import frame copy** — because the #17 native runtime executes translated
   code with the host RSP, and running it on a guest-memory stack needs that
   stack's guest address to be its host address (ExactNative placement, #64),
   which the CheckedTranslated model port does not provide. This is the
   smallest correct step: the one-way copy now targets the thread's own
   canonical stack (`entry.rsp - 16`, so `Request::rsp + 16` is the
   sentinel), not a caller-chosen window, and the return target is read from
   it. The copy is removed when #64 places stacks natively. Implemented:
   `Runtime::run_entry`; probe `threads` checks `request.rsp == entry.rsp -
   16`, the range, and the sentinel at `rsp + 16` for every import.
2. **Decision: block and frame are written through the participant** —
   because a running session's epoch holds the port's leases on every
   backing, so a plain `Memory` write would be `Busy`, and a write outside the
   epoch would bypass sealing. Implemented: `GuestThread::start` with
   `start_by`/`prepare_entry_by`.
3. **Decision: a guest thread's FS load reads `tp + displacement` through
   `Participant::read` once per displacement and CPU epoch, then from a
   per-run cache cleared after every import and every slow poll** — because
   the thread pointer is a guest value and guest access goes through the
   epoch, and because measured, reading every load under the coordinator-wide
   mutex serialized all threads (table above: 64 threads at 89x the
   single-thread cost, against the review's 2x / 200 ns threshold). The cache
   is coherent: only a sealed epoch's services write guest TLS (no admitted
   instruction stores through FS, and other participants' native code writes
   only their own host stacks), a sealed epoch needs every running
   participant parked, and a participant parks only inside an import call or
   a slow poll, after both of which the cache is cleared. A fast poll means no
   stop was requested, so no epoch can have ended. A miss's errors are the
   port's, unchanged. The translator's admitted range (`-64..=-8`) is
   unchanged, so the cache has one entry per displacement (57). Implemented:
   `runtime::thread_tls` and `State::tls_cache`, cleared in `import` and
   `poll`; probe cases `tls-cache`: the echo thread's second import of each
   pair receives the word the first import's service wrote (read right after
   that import, with the driver waiting for the request so the poll in
   between takes its fast path), a thread held at a back-edge poll sees a
   word another thread's service wrote, and two displacements in one epoch
   are two entries.
4. **Decision: a clean return is accepted only if `Entry::is_return` accepts
   `[entry.rsp]`; any other target is `Stack`; the balance is the
   translator's invariant, not observed** — because the guest RSP is a host
   value in this profile and `audit` admits `RET` only at stack depth 0, so
   `rsp_after` is `entry.rsp + 8` by construction and `UnbalancedReturn`
   cannot arise on this path. The call keeps the argument so #63's
   derived-code dispatch, which will observe RSP, uses the same check; the
   guest-visible return slot is the canonical one, which a service may
   write. Implemented and documented in `runtime::returned`; probe case
   `return-slot`.
5. **Decision: the native runtime runs only call entries; a process entry is
   `UnsupportedProfile`** — because a process entry has no return target and
   must not return, while the native frame ends with a return. Implemented
   at the start of `run_thread` (the participant exits first).
6. **Decision (failure policy): a checked guest fault ends only its thread**
   — because the coordinator's failure table treats a checked access error as
   an operation error, not a session failure. The thread's `Exit` is
   `Err(Memory(..))`, its participant exits, its slot is freed, and the other
   threads and the session go on; the owner decides whether the contained
   process ends (#66's initializer rule terminates it on failed startup). A
   native fault ends the worker process (#17 fatal categories, tested by
   `actual_native_faults_have_stable_categories_and_do_not_escape_worker`).
   Cancellation ends every thread with `Cancelled`; a failed or closed
   session ends them with `Closed`; neither is a guest exit value, so
   `Exit::value()` is `None` and the owner must not call `Waits::exit` with an
   invented value. The #67 owner decides to end the contained process on any
   such fault (STARTUP_SERVICES.md, threads: "a guest fault aborts the
   process").
7. **Decision: the exit hook is the returned `Exit`, delivered after
   release** — because #67's `Waits` is owned by the driver (mutated in sealed
   epochs), so a guest thread's host thread cannot call it directly; returning
   the value after the slot is free means a joiner woken by it can start a
   new thread in that slot at once.
8. **Decision: `start` runs on the creator's thread and the participant is
   running from then on** — because `enter` is the only admission and a
   running participant must reach a safepoint before quiescence completes:
   the creator must hand the thread to its host thread before the driver
   quiesces (otherwise quiescence times out). Spawning from inside a service
   (`Reply::Spawn`) is #67's.
9. **Decision: a guest thread runs on the calling host thread; fixture runs
   keep their 1 MiB `guest-fixture` worker** — because the guest thread
   already has its own host thread (the caller made one to run it), so a
   second, scoped worker only added a spawn and join per run (63 us of the
   64 us start-to-exit cost above). The run state is thread-local and set
   only while the guest frame runs; if the calling thread is already running
   guest code (`STATE` set), the run falls back to the worker. A guard clears
   the state if the run unwinds, so a later run on the same thread is not
   `Reentry`. The calling thread's stack holds the native frame (at most the
   red zone, one stack slot and the import or poll helper's frame), so any
   ordinary Rust thread stack suffices. Implemented: `Runtime::execute`;
   the 1,000-reuse and concurrency cases run every thread this way.
10. **Decision: a guest-memory failure is `Error::Memory` whichever layer
    reports it** — because a participant write already fails with
    `Memory(..)`, while the pool's own range arithmetic surfaced as
    `Tls(Memory(..))`, so callers had to match two variants for one cause.
    `From<tls::Error>` maps `tls::Error::Memory(e)` to `Error::Memory(e)` and
    everything else to `Tls(..)`. Implemented in `lib.rs`; test
    `tls_memory_errors_are_memory_errors`.

**Evidence** (Windows x64, `nw-exec-probe threads 100` under the process
supervisor, test `guest_threads_are_participants_with_their_own_slots_repeat_100_times`;
each round runs every case, on the Model backend):

| Proof | Result |
| --- | --- |
| 1, 8 and 64 concurrent guest threads, each looping over 4 imports, then `mov rax, fs:[-8]` | Each returns its own `0x5eed.. | tag`, which the driver wrote at `tp - 8` before the last reply; `Exit::value()` equals it |
| Every import of every thread | `rsp` = entry RSP - 16 inside its own stack; `[rsp + 16]` = sentinel; `[tp - 16]` = template; `[tp - 8]` = 0 at the first import (explicit zero tail); `[tp]` = tp |
| Stacks of concurrent threads | Pairwise disjoint |
| Cancel all: 64 threads served for 3 epochs, then `cancel` | All 64 `Err(Cancelled)`; no session failure; a later `start` is `Cancelled`; pool empty |
| 8 threads, one loading `fs:[-64]` (below its block, in the guard gap) | That one `Err(Memory(..))`; the other seven return their values; no session failure |
| TLS cache: 6 echoed imports; a thread spinning on its TLS word set by another thread's service; `fs:[-16]` + `fs:[-8]` in one epoch | Each import sees the previous service's word; the spinner returns 7; the sum is the template |
| One slot reused 1,000 times (round 1; 20 in later rounds) | Same `tp` every time; zero tail rewritten; every exit frees the slot; memory statistics back to baseline after close |
| A service overwrites the entry's return slot | `Err(Stack)` |
| A started thread dropped; a second start on a full pool; a request rejected after the slot pick (argument block larger than the stack); a process entry | Slot freed, no `ParticipantLost` (the next quiesce succeeds); `Tls(Exhausted)`; `Tls(Stack)`, slot free, the next start takes the same slot; `UnsupportedProfile` |

Every space closes with no session failure, an empty pool and memory
statistics equal to the baseline. The whole probe process (100 rounds each)
passed 100 consecutive runs in release and 100 in debug on Windows, each run
under a 120 s timeout, every exit code 0, for the first version and again
after the review fixes. Worst run after the fixes: 3.2 s release, 5.3 s debug
(first version: 37.5 s release while a workspace build ran alongside, 6.3 s
debug).

Mutations, each caught and then restored exactly. First version (fourteen):
TLS block not written at start, entry frame not written, TLS load off by 8,
TLS load with its sign flipped, frame copy 16 bytes below the entry, return
target not checked, process entry admitted, `run` not freeing the slot,
release not exiting the participant (`ParticipantLost`), `Exit::value()` on a
failure, the slot freed before the run (caught by the running-slot check
added for it, after it first survived), a failed pool write ignored (pool
unit tests), the balanced-return offset changed to +16, and TLS loads read
from `Memory` instead of the participant (`Busy` under the epoch). Review
revision (ten): a request rejected after the slot pick keeping the slot, the
cache not cleared after an import (survived until the echo case read right
after the import with the driver waiting for the request), the cache not
cleared after a slow poll, one cache entry for every displacement (survived
until the two-displacement case), `Tls(Memory)` kept by the conversion, the
drop not freeing the slot, the drop not exiting the participant, a start
failure before the frame keeping its participant (`QuiescenceTimeout`), the
TLS load sign flipped and the return target not checked (both still caught
after the restructuring).

**Limits:**

- The native frame is still on the host stack (decision 1): guest code cannot
  address its own stack through the canonical copy, stack arguments past the
  seventh are not visible, and any stack local whose address the guest
  passes to an import is a host address until #64's native placement.
- TLS loads are 8-byte, `fs:[-64..=-8]` only (the #17 translator); `fs:0` and
  stores are not admitted yet. A TLS store, once admitted, must update or
  clear the cache.
- Guest callbacks (`Reply::Callback`, EXECUTION_COORDINATOR.md) run on the
  participant's host stack below its frames, like the frame copy; nested
  entries on the guest stack wait for #64. No `Reply::Spawn`; thread
  creation from a guest import is #67's dispatcher.
- Threads beyond the pool need #64's refreeze (see the pool decision).
- The benchmark covers one machine under load from other builds.
- Linux builds without the `thread` module (no native runtime).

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
6. **Guest threads (slice 6, guest-thread section).** The native frame stays
   on the host stack and the slot's canonical stack holds the return target
   and import frame copy; block and frame written through the participant;
   FS loads through `Participant::read` once per displacement and epoch,
   then from a cache cleared whenever the thread may have parked; returns
   checked with `Entry::is_return` on `[entry.rsp]` (balance by the
   translator's invariant); call entries only; a checked guest fault ends
   only its thread; the exit hook is the returned `Exit`; runs on the calling
   host thread; guest-memory failures are always `Error::Memory`.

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

The explicitly registered canonical static address provider is documented in
[STATIC_TLS_SERVICE.md](STATIC_TLS_SERVICE.md). It resolves current-thread
static module addresses without interpreting guest DTV contents.
