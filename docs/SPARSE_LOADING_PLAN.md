# Sparse console loading plan for #16

Research and implementation plan, 2 December 2026. **No implementation in this
change.** Baseline: #56 documentation head `5b6b0b73`, reviewed source/tests
`bed5e49a`, containing #55 `e29d7e48`, #49 `ebaf148a` and main `d03380da`.
Those three PRs remain open; #46 (`7b8fcae4`) remains a separate draft runtime
integration. Recheck their heads and acceptance before implementing or merging.
#8 belongs to Claude/Fable and is outside this plan.

## Decision and deliverable

Add a separate, non-executing sparse console load profile to `nw-loader`. It
consumes #55's proven program sources and #56's checked dynamic metadata; it
does not reconstruct a dense ELF or broaden the existing authored `Image` API.
First produce checked segment/placement plans. Then materialize an explicitly
supplied module set into a fresh private canonical `nw_memory::Memory`.

Here, **sparse** means allocation follows actual segment memory extents. Neither
logical file gaps nor gaps between guest addresses get a backing allocation or
an implicit zero mapping. It does not mean demand paging, deferred BSS ownership,
fixed host addresses, or sparse virtual memory inside one large segment.

The result is an **unlinked storage image**, never a runnable process. All admitted
segment bytes and zero tails must be correct before returning it; unresolved
program/ABI/service requirements remain explicit. A diagnostic byte layout may
be useful even when process preparation is blocked. It must not be named or
reported as a complete console load, successful startup, or dependency closure.

```mermaid
flowchart LR
    S[Proven program sources] --> P[Checked sparse layout]
    P --> M[Private canonical storage]
    M --> U[Unlinked storage image]
    U -. separate work .-> L[Linking and TLS]
    L -. separate gates .-> E[CPU execution and services]
```

## Research findings and existing boundaries

| Existing component | Reuse | Gap this plan must address |
| --- | --- | --- |
| `container.rs`, `container/payload.rs` | Checked envelope, owner/digest relationships, immutable source spans, normalized header overlap | Container parsing does not validate console OSABI/type/flags as a load profile |
| `container/programs.rs` (#55) | Exact range reads; coverage separate from strict reconstruction | Program address/flags/alignment are internal; full header profile facts are not retained in its public view |
| `container/dynamic/` (#56) | Bounded metadata checks, standard guest-VA translation, redacted outcomes | Its result is a subset, with unresolved program semantics and raw namespace attributes |
| `Image` and `link.rs` | Validation order and private-publication pattern | Sectionless SysV fixtures, 64 MiB limits, entry required for every module, narrow symbols/relocations; unsuitable for console input |
| `nw-memory` | Canonical backing IDs, checked mappings/copies/leases, versions, cleanup and statistics | Loader must supply complete budgets and placement; existing backend is already sparse |
| `nw-host` | Page-file/memfd backing, host-selected alias views, actual protection and rounded-extent accounting | Host mapping granularity differs from guest layout; no fixed guest-address backend is implied |
| `nw-exec` | Existing authored execution boundary remains intact | General CPU pointers/control flow, entry ABI, TLS and services remain separate work |

The current materializer allocates a backing for each segment, maps it RW, copies
initialized bytes, applies fixture relocations, then protects nonwritable segments.
It already publishes only after success, but caps process memory through
`budget.min(MAX_MEMORY_BYTES)`. Increasing that constant or copying the fixture
linker would change the wrong contract. `Memory::with_backend` itself accepts an
explicit logical budget and already supports multiple modules sharing one space.

`ProgramPayloads::read_exact` costs O(log S + K + B) for S source spans, K visited
spans and B copied bytes, preflighting coverage before touching output. Empty
reads prove no source. The plan should retain these properties, not replace them
with direct physical offsets or reopen input files between validation and copying.

## Semantic evidence and design consequences

1. [ELF program loading](https://gabi.xinuos.com/elf/07-pheader.html) distinguishes
   file offset, virtual address and memory extent. A LOAD's initialized prefix is
   followed by its declared zero tail. Preserve that distinction and reject
   `filesz > memsz`, overflow, conflicting ownership and unsupported permissions.
   Segment alignment and page congruence are separate checks. Its permission
   table includes no-access and execute-only segments; the latter permits an
   explicitly selected read/execute interpretation. Source inspection is not
   guest permission to read those bytes.
2. [ELF header](https://gabi.xinuos.com/elf/02-eheader.html) permits zero entry when
   no entry point exists and reserves OS-specific image types. A shared module's
   absent entry must not inherit the fixture main-image rule. Class/machine checks
   alone cannot accept an OS-specific executable ABI.
3. LLVM's public [PS5 linker driver](https://github.com/llvm/llvm-project/blob/f97eb307103e6dcdd78b7ec20872ccb8109f5da9/clang/lib/Driver/ToolChains/PS4CPU.cpp)
   selects 16 KiB common/max layout pages, SysV hashes, eager PLT binding and
   read-only dynamic metadata. It also relies on platform layout scripts. This
   supports an explicit 16 KiB layout profile and retaining post-link protection
   obligations; it is not a complete console loader specification. No LLVM code
   or platform scripts are copied or added as dependencies.
4. [ELF dynamic linking](https://gabi.xinuos.com/elf/08-dynamic.html) separates
   placement, relocation and transfer of control. #56's raw pointers are module
   coordinates, not already-biased host addresses. Initializers must not be called
   during materialization, and their array words must not be guessed executable
   before relocation.
5. [LSB program headers](https://refspecs.linuxbase.org/LSB_4.1.0/LSB-Core-generic/LSB-Core-generic/progheader.html)
   define GNU_RELRO as a post-relocation protection range. It is not a second
   byte owner. This does not establish identical semantics for the distinct
   console RELRO owner accepted by #49's container map.
6. [MapViewOfFile](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile)
   and [VirtualProtect](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualprotect)
   impose host mapping/protection granularity. Existing host-selected views can
   preserve exact logical bounds without native guest-VA identity. A future
   [MapViewOfFile3](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile3)
   design would require separate reservation/placeholder proofs.

The historical public header at `c4b95202` declares executable/shared types
`0xfe10/0xfe18` and FreeBSD OSABI 9; its parser distinguishes ABI versions 0/2.
This is compatibility evidence, not an oracle for process behavior. The proposed
first console byte-layout profile admits only the next-generation tuple
OSABI=9, ABI version=2, x86-64 ELF64 little-endian, current ELF version, zero
processor flags and these two types. Role must agree with the type. Other tuples
remain unsupported. Check padding/reserved fields under an explicit documented
policy; do not silently rewrite headers to satisfy `Image::parse`.

## Proposed API and state separation

Names below describe the proposed boundary, not existing exported APIs:

- `SparseModulePlan<'a>` owns its `ProgramPayloads<'a>` and checked immutable
  segment descriptors. Each descriptor retains program ordinal, logical-file
  range, unbiased guest range, alignment, declared permissions and zero-tail size.
  The caller keeps immutable source buffers alive; do not introduce a
  self-referential owner/view struct or cache facts keyed only by a path.
- `ModulePlacement` is explicit input: stable local ordinal, main/shared role and
  unsigned load bias. Exactly one main image in a process plan; a standalone
  shared-module inspection is allowed. No filename inference, dependency search,
  implicit module substitution, or ASLR implementation in this stage.
  Failure of any supplied module prevents publishing that supplied set; do not
  silently remove it and return the remainder. Even a fully materialized supplied
  set makes no claim that all required or dynamically loaded modules were supplied.
- `SparseProcessPlan<'a>` consumes the checked module plans, validates aggregate
  limits and placement, and retains per-gate outcomes. It owns no guest storage.
- `UnlinkedStorageImage` owns one private `Memory` plus module/segment identities,
  backing offsets and checked declarations. No conversion to `LoadedProgram`,
  `nw-exec::Plan`, native entry pointer or executable code is provided.

Keep distinct statuses for source availability, byte-layout validity, dynamic
inspection, unresolved descriptors, storage materialization, linking, execution
and strict reconstruction. There is no single `ready` boolean. Dynamic inspection
failure can leave a diagnostic layout report, but cannot produce the combined
unlinked-storage result in the first profile. Other unresolved descriptors remain
blockers to complete process preparation even if LOAD bytes are materialized.

Retain the strict `reconstruction_status()` exactly, including unsupported sections,
missing non-owner sources and dense-file limits. A new component status must not
turn existing `inspect-module`/`inspect-dynamic` failure into exit 0. If a separate
`plan-load` command is added, publish its own narrowly defined report and keep
unresolved process requirements visible with a non-success overall result.

## Layout algorithm

1. Retain needed ELF facts once in the existing checked container parser: OSABI,
   ABI version, type, processor flags, entry and section-state fields. Add a narrow
   read-only accessor or internal facts object to #55; never create a second
   container parser. Preserve existing inspection acceptance for profiles that
   remain unsupported by the new load planner.
2. Select the explicit console byte-layout profile and validate all headers before
   allocation. Preserve original ordinals. Check nonempty LOAD order and disjoint
   byte ownership; empty LOADs own no addresses and cannot hide another interval.
   The supported declared permissions are None, X, R, RX and RW (0, 1, 4, 5, 6).
   Reject W-only, WX, RWX and unknown bits as unsupported in this initial profile.
   Keep declared flags distinct from the host storage protection below; do not
   inherit the fixture parser's narrower permission list.
3. For each admitted LOAD, check file/memory ends and integer conversions before
   narrowing. Require complete initialized source coverage, including headers
   embedded in a LOAD. Obtain a range-only coverage check by reusing #55's source
   union; do not read into a whole-segment temporary Vec merely to prove coverage.
   Zero tails start exactly at `filesz`; missing initialized bytes never become BSS.
4. Validate `p_align` as 0/1 or a power of two, file/VA congruence, and 16 KiB
   layout-page congruence independently. The 16 KiB rule comes from the explicit
   compiler-backed profile, not the container block size or host page size.
   Bias must preserve both page and segment alignment. Compute every final range
   using checked addition. Reject null/low-page mappings and ranges outside the
   deliberately bounded lower-47-bit guest address profile; this is an admission
   policy, not a claim about all console virtual addresses.
5. Sort final segment intervals once across modules and reject collisions, including
   code/data/TLS-template overlaps that imply two different LOAD owners. Count a
   TLS/program descriptor contained inside a LOAD as a descriptor, not a new owner.
   Record page envelopes without mapping their padding. Within a module, disjoint
   byte ranges may share a layout page: retain a page-boundary obligation, preserve
   exact mapping permissions and do not union flags, map logical padding or
   duplicate any guest byte. Independent host views can incur separate page
   rounding costs; charge those costs rather than hiding them.
   Independent host-selected views can represent those byte ranges for checked
   memory access; this does not prove a future native guest-page layout. Across
   modules, reject overlapping page envelopes to avoid silently sharing module
   reservation space. Check the per-module page-envelope union, not one interval
   spanning all its holes. Unresolved page permission combinations block native
   process preparation, not the explicitly limited byte-storage projection.
6. A main entry must be nonzero and point into initialized executable bytes after
   checked bias. A shared entry may be absent; if nonzero, validate its extent in
   the same manner. This is a declared address check, not an instruction audit.
   Keep #56 metadata in unbiased coordinates and associate it with the module;
   apply bias at the load/link boundary once. TLS symbol offsets and SHN_ABS values
   are not ordinary addresses and must not be blindly rebased.
7. Record the descriptor decisions below and run the existing dynamic inspector
   against the same immutable source view. Do not copy its symbol/relocation parser.
   Preflight all process limits and reserve the metadata workspace before expensive
   inspection. Return a plan only with explicit status for every required gate.

The initial placement policy is caller-selected biases, not a search across guest
address holes. A later address-space allocator can consume these checked intervals.
Do not precommit to native host placement, stack/heap windows or TLS thread-pointer
layout before the broader CPU design is reviewed.

## Descriptor policy

| Program/header information | Sparse storage behavior | Remaining obligation |
| --- | --- | --- |
| PT_LOAD | One canonical owner per nonempty disjoint segment; initialized prefix plus zero tail | Final runtime guest permissions/CPU accesses |
| PT_NULL | Ignore undefined remaining fields | None |
| PT_DYNAMIC | Validate through #56 in its containing initialized LOAD; no second allocation | Linking and namespace semantics |
| PT_TLS | Retain checked template range, size and alignment; no second mapping of its source | Per-thread copies, zero tail, TCB/DTV and TLS relocations belong to the TLS stage |
| PT_PHDR | Check declared program-table extent and same-source relation when present; no extra owner | Entry/auxiliary information policy |
| PT_GNU_RELRO | Check bias/end and coverage by that module's LOAD page-envelope union; distinguish mapped-byte intersections from unmapped page padding | Retain exact declared range; protect mapped intersections only after relocation; no rounded permission union or invented padding source |
| PT_GNU_STACK | Retain declared stack policy; reject unsupported executable-stack request in supported process profile | No stack allocation in this stage |
| PT_NOTE / PT_GNU_EH_FRAME | Retain source availability and unresolved semantics; no inferred allocation | Notes/unwind requirements must be resolved before executable preparation |
| Console parameter descriptors | Retain availability and unresolved policy even when covered by a LOAD | Validate process/module parameter layouts and entry usage separately |
| Console DYNLIBDATA / RELRO / COMMENT / LIBVERSION | Preserve #49/#55 ownership evidence and facts; do not reinterpret a source owner as a LOAD | A nonempty memory declaration outside admitted LOADs blocks complete load planning until its semantics are established |
| Unknown kind / required absent bytes | Explicit unsupported/unavailable result | No guessed skip or fabricated success |
| Retained section fields | Preserve unresolved status; this byte-layout operation does not consume section tables | Prove later required metadata through supported sources or keep preparation blocked |

“Unresolved” is not a not-required determination. A plan may describe the supported
LOAD projection, but the report must state when it cannot account for all declared
memory or process metadata. No malformed required descriptor is turned into a
successful process plan by filtering it out. The first implementation need not
invent note, process-parameter or unwind parsers to claim a larger milestone.

## Canonical materialization and failure handling

After all layout, source, metadata and budget preflights, construct a new private
`Memory::with_backend`. Never append into an already running process in this stage.
Allocate exactly `memsz` logical bytes for each admitted LOAD, map its exact guest
extent with temporary RW access, and copy initialized data in a fixed 1 MiB scratch
buffer through `ProgramPayloads::read_exact` and canonical memory writes/leases.
Use the existing storage zero-initialization guarantee for BSS and test it on both
backends; do not make a second zero Vec proportional to BSS. Skip zero-length
copy operations because the memory API intentionally rejects empty ranges.

Finalize None LOADs to `Protection::None`; their backing still owns the initialized
bytes, but guest-memory reads/writes must fail. Inspect/link metadata through its
immutable source view, not by making that guest mapping readable. R/RX LOADs use
Read storage. X uses Read storage under the explicit ELF-allowable RX interpretation;
retain X as the original declaration, and require the later CPU policy to choose
and enforce exact versus allowable guest access. Never expose a host executable
mapping. Writable LOADs stay writable for later relocation;
RELRO sealing remains a separate post-link step. If protection subranges are
introduced, their mappings must share the original segment's BackingId and offsets,
not copy data to replacement backings. Count every alias window and never widen a
neighbor's effective permissions to make a host API succeed.

All consumers resolve the same canonical identities and content versions.
Initialization writes advance versions through the existing API; do not bypass it
with native pointer writes or direct Vulkan uploads. With one fixed chunk size and
one backing per segment, tests can check the exact number of version increments.
Pure zero-tail storage starts at its backend's initial version; zero initialization
does not pretend a CPU/GPU publication occurred. No GPU submission or live mapping
snapshot is created during this private build.

On any reserve/allocation/map/read/write/protection failure, discard the entire
private builder, mappings, backings and metadata reservations. Do not return its
Memory, an earlier module, or a partial-success count as a loaded result. The
existing memory/host failure paths and owner drops are the starting point, not
proof of a complete loader rollback campaign. Cleanup failures must remain errors;
best-effort Drop is not evidence that an OS resource was successfully released.
Distinguish ordinary build failure with successful cleanup from OS cleanup failure:
the former must release all resources; the latter must report unresolved resource
ownership/leak evidence and terminate the build, never claim zero live OS resources
or restored physical usage. Current host logical counters can decrease before an
OS unmap/close succeeds, so counters alone cannot prove cleanup. Preserve the
original build error together with the cleanup outcome. Do not retry a consumed
OS handle unsafely or reuse a possibly live host address range.
Introduce only the narrow test/finalization support needed to prove cleanup, not
a second generic storage backend. No leaked builder handle may escape before commit.

This is atomic publication of a new storage image. It is not rollback of writes
to a preexisting live process, incremental loading/unloading, or an executable
process-publication contract. Before such integration, reconcile #46's lifetime
fixes and unresolved process-exit evidence against the then-current main.

## Admission budgets and cost model

Proposed initial limits, to enforce and measure during implementation:

| Resource | Bound / accounting |
| --- | --- |
| Modules / headers | 64 supplied modules; 128 headers/module and 8,192 total |
| Container / logical source extent | Keep #55's separate 256 MiB/module caps unchanged |
| Retained input buffers | 512 MiB aggregate, checked before reading/retaining another input; no implicit rereads |
| Logical LOAD storage | 512 MiB aggregate, caller may request less; sum unique owners, not VA span |
| Scratch copy | One 1 MiB reusable buffer, including short final chunks |
| Dynamic data | Keep #56 per-module maxima; process caps of 16,384 dynamic records, 262,144 symbols, 1,000,000 combined relocations, 16 MiB strings |
| Metadata workspace | 256 MiB peak aggregate allowance, including parser temporaries, output vectors, terminator indexes, sorts and retained plans; count bytes using checked sizes |
| Metadata reads | 256 MiB aggregate copied inspection bytes, including repeated reads and templates |
| Initial arrays | 65,536 entries/array as #56; 262,144 entries/process |
| Mappings / protection slices | 8,192 initial mappings; any later splitting must fit a separately declared bound |
| Host storage and mapped windows | Separate 1 GiB caps for rounded backing extents and summed mapped-view extents, reducible by the caller; preflight backend rounding/window costs, then compare actual MemoryStats |

The process cap is not 64 times every module cap. Admission must happen **before**
allocations/copies, not by inspecting all modules and summing their allocations
afterward. If #56 needs a lower remaining allowance, add an internal budget-aware
entry point to the same parser; keep its existing API/default limits unchanged.
Charge each count/read/output reservation at the point where its size is known,
refund transient workspace on release, retain charges for live results, and roll
back reservations on rejection. No second dynamic-tag pre-parser.

Reserve vector capacity, retained source-span metadata and bounded tree nodes,
not just live record lengths. The workspace budget is conservative accounted
allocation, not an exact allocator/RSS measurement; document any allocator
overhead separately and keep the node/count bounds enforced.

Host rounding is queried through the existing memory/host boundary; add a small
read-only allocation-cost query if needed. Compare aggregate actual stats once
after building, or use maintained counters: rescanning O(L) MemoryStats after every
segment would introduce avoidable O(L²) work. Do not hard-code Windows granularity
in the loader or call rounded/mapped extents “resident bytes.” Input, metadata,
logical backing and mapped virtual extents are different budgets; 512 MiB is not
a total-process physical RAM guarantee or a gameplay memory requirement.

For P total headers, L admitted loads, S normalized source spans, F initialized
bytes, M segment memory bytes, C=1 MiB and Q=sum ceil(F_i/C) over initialized
segment prefixes, new layout work is O(P + L log L + P log S + P log L) with
O(P + L) plan storage. Add the independently documented #56 inspection cost once
per module under aggregate budgets. Materialization uses O(F + M +
(L + Q) log L + Q log S + K) conservative time, K total visited source spans,
and O(M + C + P + L) additional storage plus retained metadata. Range containment
uses sorted interval unions; do not scan every LOAD for every descriptor.
Host page protection/initialization may scale with pages touched; this is included
in the conservative M term, never advertised as constant-time allocation.

No scan/allocation is proportional to a file hole, guest-address gap, or highest
guest address. No input-controlled recursion, page-by-page layout loop or pairwise
module-overlap search is needed. Measure counts at three increasing sizes; timing
may supplement them but must not be a flaky pass/fail criterion.

## Implementation sequence and acceptance

1. **Facts and single-module plan.** Retain checked header facts in #49/#55 and add
   the separate profile and source-backed segment plan. Preserve all old APIs,
   errors and existing authored fixture limits. Add an exact authored descriptor
   oracle, role/entry cases and source/coordinate failures. No backing allocation.
2. **Aggregate placement and budgets.** Add explicit placements, global collision
   checks, descriptor outcomes, remaining-budget propagation into #56 and bounded
   metadata ownership. Verify rejection before large work, error reservation
   release and no invalid-plan allocation. No dependency discovery or binding.
3. **Private sparse materialization.** Reuse Memory/Host, bounded copy chunks and
   canonical protections. Validate both Model and Host, exact bytes/versions,
   accounting and every failure phase. Return only an unlinked storage type.
4. **Report, review and acceptance.** Add a redacted diagnostic report if useful,
   retain strict reconstruction and all unresolved preparation blockers. Run the
   required workspace gates, independent code/security/cost review and deliberate
   mutations on isolated copies. Hosted CI must test the actual final head after
   GitHub service recovery. Keep component evidence separate from target execution.

Required authored tests (no private-derived fixtures):

- Exact initialized bytes, header overlap, BSS and pure-BSS segments; no permission
  or address access to logical holes and mapping padding. Source bytes unchanged.
- File offsets, physical container offsets and guest VAs deliberately different;
  highest file endpoint near #55's cap with little actual payload; giant guest
  gaps with small segments; a declared segment extent above the old 64 MiB limit.
- Empty LOAD before/inside/beside another interval, adjacent extents, overflow,
  unsupported flags/type/ABI, non-power alignment, valid/invalid 16 KiB congruence,
  within-module shared pages, cross-module page conflicts and biased byte collision.
- None/X/R/RX/RW permission cases: initialize before sealing, None access denied,
  X retained as declared and stored read-only under the explicit policy; adjacent
  byte ranges on a shared layout page keep distinct logical access. Reject any
  protection algorithm that widens None or writable access across a boundary.
- Main/shared entry differences; TLS descriptors share template source without
  duplicate backing; entry/init metadata remains uncalled; no host executable view.
- GNU_RELRO byte intersections/page-padding/protection obligations and distinct console-owner cases;
  missing process/unwind/note bytes stay unresolved/blocked. Strict reconstruction
  failure remains visible even when the LOAD projection succeeds.
- Budget equality and one-over cases for every cap; many small modules exceeding
  an aggregate cap; allocation-denial instrumentation proving no premature large
  reserve, copy or guest allocation on an over-budget request.
- Inject each materialization phase failure, including a late chunk and final
  protection. With successful cleanup, assert no returned image, no externally
  changed Memory, zero live builder handles/views/backings and restored accounting.
  Separately inject OS cleanup failures: assert error plus explicit unreleased or
  indeterminate OS-resource outcome, no success/reuse claim, and both build/cleanup
  diagnostics retained. Do not use decremented logical counters as the OS oracle.
- After success, create an alias through the same Memory, verify exact backing ID,
  offset and version, write through it and observe the original bytes. Drop leases
  before topology/protection changes. No GPU-only “copy” can substitute for this.
- Growth: 2/8/64 modules, 8/32/128 headers, 4 KiB/1 MiB/65 MiB initialized data,
  and independently varied large BSS/gaps. Check exact backing/mapping counts,
  logical/rounded/window bytes, copied/zero bytes and chunk/version counts.
- Mutations must catch: densifying a hole, filling absent input with zero, omitted
  bias/overflow check, copied TLS ownership, skipped aggregate budget, permission
  widening, unchecked last chunk, bypassed canonical write/version and early return
  of a partial image. Isolate mutated sources from clean acceptance runs.

Existing thread/timing tests are not new evidence for loader concurrency. If new
concurrent ownership tests are introduced, follow CONTRIBUTING's repeated-run rule.
GPU tests are necessary only if GPU code/contracts change; this plan does not
authorize changes to #8 or shader/Vulkan implementation.

## Remaining startup distance

This stage closes the gap between proven input ranges and correctly owned initial
LOAD storage. It does not close #16. Complete process preparation still needs
required-module availability, program-parameter/unwind policy, scoped symbol
binding, relocation arithmetic, TLS/initialization semantics and required services.
Broader CPU/address-space architecture must be decided before freezing native
placement or thread-pointer layout. First controlled execution, first title-owned
screen, input and playable progression are later, separately evidenced milestones.

No target instruction, launch, performance or gameplay result is claimed by this
plan. The dependency list has substantial engineering gates; a calendar ETA or
percentage-to-launch is not supported by the current evidence.
