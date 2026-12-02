# Checked linkage preflight for #16

Implementation and acceptance are recorded in [LINKAGE_PREFLIGHT.md](LINKAGE_PREFLIGHT.md).
The dated research and scope decisions below remain the planning baseline.

Research and implementation plan, 2 December 2026. **Planning only; no runtime
code changed.** Baseline: #58 `019e43fccc0d07caec3d948c1006862b4ee9b0f5`, containing
#56 `5b6b0b73`, #55 `e29d7e48` and #49 `ebaf148a`; main remains `d03380da`.
#58 is open, its Windows/Linux CI passed, and Joao's review is pending. Recheck
the reviewed heads before implementation. This document does not modify #58 or
authorize any merge. #8 remains with Claude/Fable.

## Decision

The next implementable startup blocker is **checked linkage requirements and
provider identity**, between sparse LOAD planning and relocation application.
Build a bounded, non-executing linkage preflight over #58's checked metadata.
Its result identifies which supplied guest definitions are exact declaration
candidates and which requirements are missing, ambiguous or unsupported.

It must not call a candidate a valid runtime binding. Public evidence does not
yet establish the complete console version, attribute, interposition or weak
binding policy. The first deliverable does not write relocations, allocate TLS,
invoke initializers, select host service addresses or publish a linked image.
Those operations require this information and additional semantic evidence.

The practical outcome is a production-checked requirement report that replaces
the current private research script's candidate matching. It provides concrete
inputs to the next service/provider and relocation work, without extending the
fixture linker into an incompatible console profile.

## Evidence and work selection

| Candidate next work | Current evidence | Decision |
| --- | --- | --- |
| Linkage requirements/provider identities | #56 retains names, raw namespace records, attributes, symbols and relocations; #58 exposes them per placed module. No console consumer checks their relationships. | Implement next |
| Full relocation writer | The fixture linker supports bare names and a narrow symbol/relocation subset. Real provider selection, weak behavior and TLS module semantics are not established. | Design after preflight; do not copy fixture resolution |
| Required-module availability | Some supplied inputs remain unavailable; declared requirements also lack supplied providers. Static declarations cannot settle all dynamically loaded requirements. | Preserve explicit external blockers; do not infer missing binaries from every missing provider |
| Parameter/unwind/entry policy | #58 retains unresolved obligations; no complete entry ABI is established. | Separate research before executable preparation |
| CPU address-space/TLS architecture | Logical GuestVa is not a host pointer, and the executor still admits authored fixtures only. | Must be researched before native placement, thread pointers or real execution; preflight makes no such commitment |
| First screen/GPU portability | No target instruction or live target submission has been demonstrated. | Separate gates; #8 stays untouched |

Read-only reassessment of the existing checked private inventories corroborates
the presence of scoped import identities, candidate guest definitions, weak
symbols, absent providers, namespace attributes and TLS relocation requirements.
Exact version-field equality does not turn those candidates into ABI proof.
Original private binaries were not reopened or executed for this research.
Input identities, names, counts, paths and detailed candidate results stay in
ignored local evidence; they are not public test fixtures.

The current `crates/nw-loader/src/link.rs` is an authored SysV fixture contract:
one process-wide bare-name export map, duplicate rejection, a narrow symbol set,
explicit fixture import tokens and kinds 1/6/8. It resolves even unused undefined
symbols under that profile. Neither those limits nor those policy choices should
be silently broadened for console loading.

## Semantic evidence and unresolved questions

- The [ELF dynamic-linking specification](https://gabi.xinuos.com/elf/08-dynamic.html)
  describes ordered DT_NEEDED dependencies and breadth-first symbol lookup.
  Names can be SONAMEs or paths. This supports retaining order and provenance;
  it does not prove that the console uses the same lookup scope.
- The [ELF symbol specification](https://gabi.xinuos.com/elf/05-symtab.html)
  distinguishes binding, visibility, undefined/absolute values and TLS offsets.
  Its link-editor strong/weak rules must not be presented as a complete runtime
  policy. Preserve those distinctions rather than choosing a provider by name
  or nonzero value alone.
- Pinned public [shadPS4 namespace declarations](https://github.com/shadps4-emu/shadPS4/blob/a866d8cae6ee863ca5f49b366c553a7fb70c0cb4/src/core/module.h)
  describe module name-offset/minor/major/ID fields and library name-offset/version/ID
  fields. Its [module reader](https://github.com/shadps4-emu/shadPS4/blob/a866d8cae6ee863ca5f49b366c553a7fb70c0cb4/src/core/module.cpp)
  corroborates the three-part name and short ID alphabet, but leaves attributes
  unsupported. This is older-console compatibility evidence, not a next-generation
  ABI oracle or an implementation to copy.
- The repository's [historical declarations](https://github.com/wololo-wololo/Neonwake/blob/c4b95202ba1e07071efaee85168bcecb76af253f/src/loader/elf.h)
  identify the newer namespace tag family already retained by #56. Historical
  symbol registrations are research leads, not verified Rust services.
- Pinned [FreeBSD runtime lookup](https://github.com/freebsd/freebsd-src/blob/82417258d8a5f5999655b13b26f4e55aed31141c/libexec/rtld-elf/rtld.c)
  contains explicit dynamic-weak and lookup-scope policy. Its
  [AMD64 relocation implementation](https://github.com/freebsd/freebsd-src/blob/82417258d8a5f5999655b13b26f4e55aed31141c/libexec/rtld-elf/amd64/reloc.c)
  also makes TLS-specific choices. These counterexamples rule out treating
  generic ELF names or one relocation formula as sufficient console semantics.
- The [x64 relocation table](https://docs.oracle.com/cd/E19120-01/open.solaris/819-0690/chapter6-62988/index.html)
  separates absolute, relative, global-data and jump-slot expressions, and treats
  TLS separately. Arithmetic and application belong to a later reviewed profile.

These are references for facts and limitations. No third-party implementation,
platform SDK, firmware or proprietary input is to be copied into the implementation
or public fixtures. No external crate,
decoder or service dependency is proposed. References accessed through GitHub's
contents API are pinned to the same commits as the links above.

## Proposed API and ownership

Add a sibling `container::linkage` module, leaving the fixture `link.rs` alone.
Names below describe the intended boundary, not existing APIs:

- `LinkageReport<'plan>` borrows a `SparseProcessPlan`, retaining module ordinals,
  checked metadata and placement provenance. It owns bounded indexes/outcomes,
  not copies of all strings, source buffers, symbols or relocations.
- `ModuleDeclarations` separates module exports/imports, library exports/imports,
  DT_NEEDED, SONAME and original-filename records. Original filenames are never
  automatic identity aliases, paths to open, or requiredness evidence.
- `SymbolRequirement` references the original module/symbol ordinal, exact raw
  name, symbol kind/binding/visibility and its decoded declaration key, if supported.
- `CandidateSet` is a reference to a grouped index range with a count, not a copied
  list per importing symbol. Multiple candidates never become “first one wins.”
- `RelocationRequirements` counts/classifies original records by what they require:
  no symbol, ordinary symbol, TLS module identity, or unsupported semantic policy.
  It does not contain patch bytes or resolved native addresses.

`Ok(report)` means analysis of the declared subset completed, not successful
linking. Keep distinct outcomes for declaration decoding, candidate availability,
version comparison, binding policy, input completeness, descriptor obligations,
relocation readiness, linking and execution. There is no `ready` boolean and no
conversion to `LoadedProgram`, `UnlinkedStorageImage` or an execution plan.

All #58 obligations survive in the report. If the caller only supplies an admitted
subset, label it a supplied-set analysis with input completeness unknown. Never
infer that omitted/unavailable inputs were unnecessary. If an explicit inventory
is later supplied, every unavailable slot must remain an unresolved outcome; do
not catch a failed module, discard it and describe the remainder as complete.
The initial API consumes an already checked plan and does not add a new file IO
or manifest parser. Existing inspection CLI results and exit codes stay unchanged.

## Identity and declaration contract

1. Reuse `PlannedModule::metadata()`, `Metadata::names()/record_name()`,
   `symbols()/symbol_name()`, `attributes()` and `relocations()`. No second dynamic
   tag parser, string-table reader, container decoder or hash-chain lookup.
2. Initially analyze the newer `0x61000043/45/47/49` namespace family. Keep the
   family in every decoded declaration; older-family records remain explicitly
   unsupported by this linkage profile even though #56 can inspect them.
   Preserve #56's existing mixed-family and duplicate-ID rejection.
3. Decode structural fields using checked masks/shifts: low 32 bits name offset
   already validated by #56; high 16 bits module-local ID; middle 16 bits raw
   version. Expose a proposed module minor/major decomposition separately from
   the library's 16-bit version, retaining the original bits and evidence level.
4. An external scoped name in the first profile is exactly three nonempty fields:
   opaque 11-byte NID, library ID token and module ID token, separated by two `#`
   bytes. NID characters use the documented 64-character alphabet; treat the NID
   as exact bytes, without hashing, decoding to a number or recovering a function
   name. No UTF-8 conversion, trimming, case folding, Unicode normalization or
   bare-name fallback.
5. ID tokens use `A-Z a-z 0-9 + -` in that order, one to three characters, numeric
   value at most 65535. Require minimal encoding (`A` is zero; multi-character
   leading `A` rejects this profile). Check multiply/add before narrowing. This
   is an explicit strict encoding profile, not a claim that every possible
   console producer must use it.
6. IDs are local to the declaring module and direction. An undefined import
   resolves its ID tokens only against that module's import declarations;
   an externally visible definition uses export declarations. Never search an
   export table as a fallback for a missing import ID, or compare numeric IDs
   from two different modules as global identity.
7. Index the qualified candidate key by namespace family, exact module/library
   name bytes, their raw version fields, NID bytes and symbol kind. Preserve a
   second grouping that omits versions solely to report version discrepancies;
   it must never supply a fallback binding. Exact version equality is a
   comparison result, not a compatibility verdict or permission to write a GOT.
8. Use `st_shndx`, not `st_value != 0`, to distinguish definitions. Preserve
   ordinary guest values, SHN_ABS values and TLS offsets as different categories;
   do not add placement bias to any value in this milestone. Definitions at zero
   are not automatically undefined. Local/hidden/internal definitions are not
   cross-module export candidates; protected definitions retain their special
   policy obligation. No NOTYPE-to-FUNC/OBJECT coercion is assumed.
9. Keep weak/global attributes on candidates. Zero candidates for a weak import
   means `unresolved-weak-policy`, not a fabricated zero pointer. A unique weak
   definition is still only a candidate; mixed/duplicate weak/strong definitions
   remain unselected until runtime precedence is justified. Same-name unqualified
   symbols are retained as unsupported identities, not silently discarded from
   coverage totals or inserted into a process-wide bare-name map.
10. Preserve every recognized attribute record and its origin. Attribute flag
    meaning, ID association and compatibility remain policy-unverified unless a
    later independently reviewed format contract proves them. Do not copy a
    public emulator's warning-and-continue behavior into a successful binding.

## Dependencies, candidates and relocation requirements

Keep DT_NEEDED order and namespace-needed-module declarations as **separate**
requirement streams. Correlate with exact inspected identities/SONAMEs only where
the same declaration namespace permits it. A path-looking dependency is an opaque
byte string here; basename matching, path traversal, host library search and guessed
file suffixes are outside scope. A future explicit caller alias catalog must have
its own provenance/ambiguity contract; it cannot assert ABI compatibility.

Build one index of supplied module declarations. Report zero/one/multiple exact
candidates for each requirement and preserve duplicates' original positions.
One module can be referenced repeatedly without being loaded repeatedly. Cycles
are representable; use an iterative visited traversal for any diagnostic graph,
not recursive loading. Ambiguous edges must not be expanded into an unbounded
Cartesian graph. This graph describes declarations, not constructor order or
proven dynamic dependency closure.

Build the export index once, then classify each import once. Retain origin and
candidate reasons such as missing declaration, missing supplied provider,
version mismatch, incompatible symbol kind, nonexportable visibility, ambiguity,
unsupported identity and unverified policy. No missing provider is assumed to
require a particular binary: a later real HLE service may satisfy it, after ABI
and behavior are implemented and reviewed. A historical registration or a service
name alone never satisfies it. No arbitrary host pointer/import-token registry
is added in this phase.

Make one linear pass over #56's already-checked relocation records, looking up
per-symbol outcomes by index. NONE and RELATIVE need no external symbol lookup;
64/GLOB_DAT/JUMP_SLOT retain the relevant ordinary-symbol requirement; DTPMOD64
retains a TLS-module requirement, including its symbol-zero current-module case.
No TLS ID is assigned from a module ordinal. Do not merge distinct relocation
semantics or reuse a generic “symbol plus addend” operation. Do not follow init
array words or treat their current values as callable pointers.

The exit gate is complete, deterministic classification of the supported supplied
metadata, with explicit blockers. Even a synthetic all-candidates-present result
does not pass the linking, TLS, executable-ABI or startup gates.

## Admission budgets and algorithm

Keep #58's 64-module, 8192-header, aggregate input/storage and metadata caps. The
new stage performs no source rereads, backing allocation or memory writes. Proposed
additional caps are independently reducible by callers:

| Resource | Initial bound and accounting |
| --- | --- |
| Declaration/attribute records examined | 16,384, within the existing aggregate dynamic-record cap |
| Symbols / relocations examined | 262,144 / 1,000,000, using existing metadata counts before allocation |
| Dependency requirements / graph edges | At most 16,384 declarations; deduplicated unique-candidate edges cannot exceed their count |
| Candidate-index entries | At most one per eligible definition, plus a bounded secondary index; no import × export allocation |
| Additional retained plus temporary workspace | 64 MiB conservative requested-allocation cap; charge vector capacities, outcome arrays, interned-name indexes and sorting/graph workspace before reserve |
| Name decoding and comparisons | 256 MiB cumulative bytes examined, including repeated suffix references and comparison work; no unbounded repeated string scan |
| Referenced name length | Preserve #56's 4096-byte bound; scoped symbol grammar has its narrower bound |
| Public diagnostic detail | Counts and bounded stable reasons; never dump every name/address on an error |

The 64 MiB allowance is additional to retained #58 metadata, not a replacement
for its 256 MiB cap or a physical-RAM promise. Track simultaneous lifetimes.
Every reservation rolls back on failure; temporary workspace refunds on drop and
retained output/index capacity stays charged until the report is dropped. Use
fallible reservations. No process cap may reset for each module. If an array size
or work limit is exceeded, return an explicit limit error rather than a partial
report labeled complete.

Let V be modules, D declarations, N symbols, I imports, R relocations, E unique-candidate
dependency edges and W actual bytes examined in decoding and
comparison. Use bounded byte-slice references or interned IDs, sorted indexes and
binary searches; grouped candidate ranges avoid copying all matches per request.
Aim for O(W + (D + N) log(D + N) + I log N + R + V + E) time and
O(D + N + V + E) additional metadata, not O(I × N) lookup or O(R × N) resolution.
W is explicitly charged, so long common prefixes and repeated string suffixes are
not hidden as constant-time comparisons. Use an iterative bounded sort/merge or a
fallible indexed comparison routine that can stop before exceeding W; do not hide
an error in an infallible comparator or continue comparing after budget exhaustion.
No recursion proportional to dependency depth, hashing with unbounded adversarial
chains, or scan proportional to file/guest-address holes is needed.

Before implementation merges, an independent reviewer must verify these bounds
against actual container sizes, allocation lifetimes and duplicate-heavy cases.

## Implementation sequence

1. **Typed declarations and authored codec oracle.** Add the linkage module and
   immutable declaration references over #56 metadata. Implement explicit family,
   ID-token and name-shape checks, preserving all unsupported records. No provider
   selection, new input parser or change to #58 materialization.
2. **Bounded supplied-provider indexes.** Index module/library identities, versions
   and export keys once. Add exact candidate grouping and declaration dependency
   outcomes, with missing/ambiguous/unsupported policy represented explicitly.
3. **Per-symbol and relocation requirement report.** Classify each import once;
   summarize relocation requirements by original symbol index. Carry #58's
   unresolved input/descriptor/native-page status forward. Add redacted summaries
   and Debug output; raw names remain available only by explicit library access.
4. **Adversarial and cost acceptance.** Run the authored suite, isolated mutations,
   workspace gates and independent correctness/security/cost review. Submit a
   focused unmerged PR after rechecking #58's actual reviewed revision.

Keep commits small enough for review. Each stage adds its behavioral tests with
the code; no temporary fake-binding stub is part of an intermediate public API.

## Required acceptance tests

- Authored identity oracle with different local IDs for the same external
  identity, and identical IDs for different identities. Wrong import/export
  direction, missing IDs, old/new/mixed families, duplicate identities, nonminimal
  encodings, invalid characters, empty/extra separators and u16 boundaries.
- Equal NID with different module, library, kind or raw version must not silently
  match. Include long names with common prefixes, string suffix aliases and raw
  non-UTF-8 declaration bytes without normalization or quadratic rescanning.
- Definitions at value zero, SHN_ABS zero, ordinary guest values and TLS offsets
  remain distinct. Test local/global/weak and all admitted visibility values;
  hidden/internal exports are unavailable externally, protected/weak policies stay
  explicit, and NOTYPE never silently becomes a function.
- Missing strong, missing weak, unique candidate, duplicate strong, duplicate weak
  and mixed weak/strong cases. A second candidate must change the outcome to
  ambiguous rather than be overwritten. Version equality and known spelling alone
  must not change policy-unverified into a successful binding.
- DT_NEEDED order, duplicate references, cycles, diamonds, disconnected supplied
  modules, ambiguous providers, SONAME/path mismatch and unavailable/omitted input
  scope. Missing binary requiredness and dynamic loading remain unknown; no guessed
  file search or “not required” decision.
- Ordinary-symbol versus RELATIVE/NONE versus TLS relocation requirements; repeated
  relocation references reuse one symbol outcome. Symbol-zero TLS stays current
  module identity pending, never ordinal-as-TLS-ID. No constructors run.
- Unknown attribute interpretation blocks binding readiness even when a guest
  candidate exists. A descriptor/native-page/section obligation from #58 remains
  present; later reporting cannot erase it.
- Equality and one-over cases for every count, workspace and work-byte cap; many
  individually small modules exceeding a process cap; denial instrumentation
  proving reserve/copy/comparison stops before crossing its allowance. Retained
  reservations survive successful return and refund on drop; late failure refunds
  all workspace without resetting cumulative work.
- Source bytes, checked metadata, existing materialized Memory bytes, permissions,
  topology and content versions unchanged before/after success and every failure.
  The new API has no reference permitting writes to that Memory.
- Redaction: malformed names and path-like dependency strings never appear in
  Debug/errors/public summaries. Checked-subset analysis cannot become an exit-0
  startup claim; existing CLI reconstruction behavior stays unchanged.
- Growth at 2/8/64 modules, 8/128/4096 symbols and proportionally growing repeated
  relocations, plus maximum admitted counts. Assert allocation/comparison/lookup
  counts, with duplicate-heavy candidate groups and independently varied string
  lengths. Timing may supplement counts but must not be a flaky acceptance gate.
- Isolated compiled mutations must catch omitted namespace/version/type keys,
  wrong local-ID scope, definition-by-nonzero-value, hidden export leakage,
  weak-to-zero substitution, duplicate overwrite, per-relocation full searches,
  budget reset/refund mistakes, obligation removal and sensitive-name output.

Implementation acceptance uses pinned Rust 1.98.1: fmt, workspace check/build,
all-target clippy with warnings denied, debug/release tests, synthetic replay and
status smoke checks; hosted Windows/Linux CI must test the actual final head.
New concurrency/timing tests, if introduced, require CONTRIBUTING's repetitions.
This plan adds neither concurrency nor GPU work by default. Keep CPU tests, GPU
acceptance and target execution results separate.

## Follow-up gates and distance to first launch

After this preflight, choose the next demonstrated requirement from its report.
A real binding/relocation plan needs a supported console namespace/version/attribute
policy, provider scope and weak/interposition semantics, checked bias and signed
addend arithmetic, TLS module identity semantics and exact unresolved failure rules.
Actual patching must be a separate private-publication operation through canonical
Memory, preserving aliases/versions and #58's explicit cleanup diagnostics. Applying
RELRO must protect only owned intersections, not page padding or copied backings.

Per-thread TLS layout/TCB/DTV, process arguments and parameter ABI, constructor
ordering and required services require further evidence. CPU/address-space research
can proceed alongside this preflight; resolve that architecture before selecting
native placement or thread-pointer layout, and
reconcile #46's lifetime/exit work before execution. Do not let another diagnostic
milestone silently freeze those decisions.

There is still no demonstrated first target instruction, title-owned screen or
gameplay. #58 establishes initial LOAD storage; the proposed next step establishes
trustworthy linkage requirements. Neither supplies missing services or completes
launch. Current evidence supports these dependency gates, not a launch percentage
or calendar ETA. No merge or #8 work is authorized by this plan.
