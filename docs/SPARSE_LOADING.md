# Sparse console LOAD storage

Implements the byte-storage stage of the [approved plan](SPARSE_LOADING_PLAN.md)
for #16. Builds on #49's container proof, #55's exact program sources and #56's
dynamic inspector. These dependencies remain separate PRs. #8 remains outside
this work. This component does not launch the target title or close #16.

## API and admission

`nw_loader::container::sparse` exposes three distinct boundaries:

1. `SparseModulePlan::new` consumes a borrowed `ProgramPayloads` and explicit
   `ModulePlacement`. It validates the supported console header tuple, LOAD byte
   layout, placement, entry declaration and descriptor policy. It is also a
   diagnostic layout when dynamic inspection will fail later.
2. `SparseProcessPlan::new` takes all `ModuleInput` buffers together, a backend
   and caller limits. It checks aggregate input sizes before retaining/parsing
   views, requires unique ordinals and exactly one main, rejects cross-module
   page collisions, and runs the same #56 inspector with shared process budgets.
   It neither discovers dependencies nor drops failed modules from the set.
3. `materialize` creates a fresh private canonical `Memory`. Only after every
   LOAD has been initialized, protected and accounted does it return
   `UnlinkedStorageImage`. It never converts to `LoadedProgram`, creates executable
   host memory, calls an initializer or invokes the CPU executor.

Callers keep immutable input buffers alive. There is no IO API or implicit reread;
an IO caller must also enforce the aggregate input limit before reading buffers.
Module ordinals, roles and unsigned biases are supplied explicitly. Metadata stays
in original coordinates, including TLS offsets and absolute symbol values.

The initial tuple is ELF64 little-endian x86-64, current ELF version, OSABI 9,
ABI version 2, zero processor flags and zero EI_PAD. Main/shared image types must
be `0xfe10`/`0xfe18`. The 16 KiB layout-page rule and lower-47-bit address policy
are explicit admission choices, not a complete console ABI. The old fixture
loader's SysV profile and 64 MiB limits are unchanged.

LOADs own exact disjoint byte ranges in declared order. Initialized prefixes must
have proven sources; zero tails begin at `filesz`. Empty LOADs own nothing. Main
entry must be nonzero in initialized executable bytes; shared entry can be absent.
File/VA holes and page padding have no backing or implicit readable zeros.
Within-module byte-disjoint segments may share a layout page, retaining an explicit
native-page-permission obligation; cross-module page-envelope unions may not overlap.

Declared permissions 0/X/R/RX/RW remain distinct from storage protections. None
becomes `Protection::None`; X/R/RX become Read storage; RW remains writable for
future relocation. The X case explicitly selects ELF's allowable readable-execute
interpretation for storage only. No host mapping is executable.

PT_DYNAMIC/TLS reuse the inspector and do not allocate another owner. A PHDR must
be unique, precede LOADs, describe the actual table and match its initialized source
translation. GNU_RELRO retains its range within the LOAD page union; only mapped
intersections may be sealed after future relocation. It does not create padding.
STACK retains policy/size without interpreting a guest address, and executable
stack requests reject. Notes, unwind and console parameters remain unresolved
and record whether their source bytes are available; console source owners
outside LOADs remain declared, unallocated obligations. Retained section fields
and strict reconstruction failures stay visible. Unknown kinds and missing source
bytes this stage consumes (LOAD prefixes, PHDR, DYNAMIC and TLS) reject. Layout
success is not startup.

## Budgets and ownership

The plan's maximum limits are enforced; callers may lower them but cannot raise
them. Logical storage is at most 512 MiB, with separate 1 GiB rounded-backing and
mapped-window caps. `nw_memory::initial_storage_cost` queries whole-backing,
offset-zero view cost through the host boundary; final statistics are compared once.
These quantities are not physical residency.

Dynamic record/symbol/relocation/string/array counts and copied reads are charged
before their dependent work. The parser is shared with standalone inspection;
its existing per-module maxima still apply. Workspace reservations refund on drop,
while work counts remain cumulative. Metadata keeps its output-capacity charges
alive, including the reservation vector itself. A failed process plan drops all
private reservations and never publishes an earlier module.

Accounted metadata workspace is capped at 256 MiB. Per-module source/layout
bookkeeping conservatively reserves 256 KiB before container parsing: at most 512
entries and 128 headers, simultaneous span normalization/coverage vectors, checked
segment/descriptor/page vectors, and materialized identity records. Another 2 KiB
per module covers process-vector capacity. Dynamic allocations are additionally
charged by element size and reserved capacity; bounded tag/identity trees reserve
512 bytes per dynamic slot. This is conservative requested-allocation accounting,
not an exact allocator, lock, fragmentation or RSS measurement. The single copy
scratch (at most 1 MiB) and logical backing allocations have separate bounds.

Each nonempty LOAD gets one BackingId and exact-length mapping. One reusable
buffer, sized to the largest initialized prefix up to 1 MiB and absent for pure
BSS, copies through proven sources and a canonical CPU lease. Each nonempty
chunk increments the backing version once; pure BSS retains initial version zero.
Aliases resolve the same backing identity, offset, bytes and versions.

`BuildError` preserves the build error and explicit cleanup outcome. `cleanup=None`
means finalization succeeded; a cleanup failure reports failed view/backing calls
or indeterminate ownership. `Memory::close_private` requires exclusive unpublished
ownership, attempts explicit cleanup, and never retries a consumed OS handle.
Backing identity is obtained before OS storage allocation, so exhaustion cannot
hide cleanup in a dropped intermediate owner. Ordinary Drop remains best effort;
call `UnlinkedStorageImage::close` when a checked cleanup result is needed.

The optional Host `fault-injection` feature is enabled only by a loader dev
dependency. It is deterministic and thread-local, with no environment switches.
Cleanup-fault tests intentionally suppress one OS call, leaving one known resource
unreleased until test-process exit. They assert the cleanup error and suppressed
call, not a false zero-resource conclusion from decremented logical counters.

## Explicit later allocation capacity

`SparseProcessPlan::with_memory_headroom(bytes)` admits extra logical allocation
capacity in the same canonical Memory for later owners such as stacks and TLS.
The default is zero, preserving exact LOAD-only capacity. Checked LOAD bytes plus
the requested headroom must fit the original caller's `Limits::logical`, which
is itself capped at 512 MiB. Calling it again replaces the previous request.
Overflow or exceeding that retained ceiling returns `Error::Limit` before storage
construction. `memory_headroom()` reports this declaration, not allocated bytes.

The check takes O(1) time and space and stores two machine words in the plan.
Materialization and diagnostic linking use the selected capacity without eagerly
allocating or mapping it. Initial LOAD costs, copied bytes, backing identities,
versions, permissions and cleanup are unchanged. This capacity does not reserve
virtual addresses or select a thread layout. Later owners still validate region
placement, rounded storage/window costs, canonical ownership and cleanup.
Initial rounded-backing and mapped-window limits continue to describe LOAD
preparation, not arbitrary future allocations. No policy or execution gate is
removed. In particular, a diagnostic link result is not an executable process.

Authored Model and Host checks cover zero default, exact fill and one-byte-over
refusal, lowered and hard ceilings, overflow, replacement and reset, cleanup,
and unchanged relocation/RELRO identities. Growth requests of 1 byte, 16 KiB
and 1 MiB retain identical initial counters and add exactly one backing only
when explicitly allocated. No guest code or real-file payload is needed by these
tests. This is an allocation interface fix, not a startup or ABI acceptance claim.

## Cost and authored evidence

For P headers, L LOADs, S normalized sources, F initialized bytes, M logical memory,
C=1 MiB and Q=sum ceil(F_i/C), new layout work is O(P + L log L + P log S + P log L)
with O(P + L) plan storage. Add the existing bounded inspector cost per module.
Materialization is conservatively O(F + M + (L + Q) log L + Q log S + K), K visited
source spans, with O(M + C + P + L) additional storage plus retained metadata.
No operation scans a file gap or guest-address gap. No repeated full MemoryStats
scan occurs inside the segment loop.

Deterministic growth assertions cover:

| Authored variation | Checked result |
| --- | --- |
| 2 / 8 / 64 modules | 4 / 16 / 128 mappings/backings; 10,242 / 40,968 / 327,744 logical bytes |
| 8 / 32 / 128 headers per module | Same storage counts; ignored NULLs add no owners |
| 4 KiB / 1 MiB / 65 MiB initialized segment | 2 / 2 / 66 total copy chunks with the fixed small code LOAD |
| Independent 4 KiB / 1 MiB / 65 MiB pure BSS | Zero data-copy chunks and version zero for that backing |
| File endpoint near 256 MiB and distant guest ranges | Only declared LOAD extents allocated; strict dense reconstruction stays rejected |

Tests on Model and Host check exact prefixes, header overlap, zero tails, holes,
None/X protections, shared pages, source immutability, aliases and exact versions.
They cover header/entry/alignment/overflow/descriptor failures, TLS/RELRO/section
obligations, console owners, aggregate budget equality and one-over rejection,
late failure refunds, and finalization failures. All inputs are locally authored.

Nine isolated compiled mutations were caught: hole allocation, absent-source zero
fill, omitted bias, duplicate TLS ownership, skipped aggregate budget, permission
widening, skipped final chunk, bypassed version increment and partial publication.
Independent review additionally reproduced malformed PHDR acceptance and verified
its correction. Its reservation-lifetime regression fails before the bookkeeping
fix and passes after it; that regression is retained in the suite.

Local acceptance uses the pinned Rust 1.98.1 toolchain: workspace format, check,
build, clippy with warnings denied, debug/release tests, synthetic compute-alias
replay and `--status`. Hosted Windows/Linux results are recorded on the PR's
actual head. GPU tests and target execution are separate, untested gates here.

## Remaining startup work

This establishes initial LOAD byte storage only. Required-module availability,
descriptor/entry ABI policy, symbol binding and relocation, thread-local storage,
initialization and required services remain open. Broader CPU/address-space design
and #46 lifetime/exit work must be reconciled before live process integration.
First controlled target instruction, first screen and gameplay have not occurred.
