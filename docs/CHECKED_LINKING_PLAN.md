# Checked bindings and relocations (#65)

Implemented diagnostic scope and validation are recorded in
[CHECKED_LINKING.md](CHECKED_LINKING.md). The research decisions below precede
and explain those changes; compatibility and execution gates remain explicit.

Research started 3 December 2026 on 66234f6c, including accepted main 80b7bbcf
and the reviewed #64 dependency. This plan precedes implementation. No target
execution or private source bytes are included. #8 is independent work.

## Existing boundaries

The source/metadata/sparse/linkage layers already establish byte provenance,
bounded storage and exact candidate indexes. Reuse them without reparsing ELF.
An ExactCandidate is availability evidence, not policy acceptance. In particular,
defined default-visible globals can be preemptable even when preflight classifies
them as Definition. Registry preflight likewise does not create executable HLE
targets. ProviderId is meaningful only within its issuing Registry.

UnlinkedStorageImage exposes Memory and can have external clones. Consuming it
cannot prove transaction privacy. New preparation must consume a SparseProcessPlan,
keep its Memory private through staging/application/protection, and return an
image only after all required work succeeds. Retain primary and cleanup failures.
The image remains non-executing; linking does not discharge unresolved descriptor,
process-parameter, initialization, provider-closure or CPU compatibility obligations.

## Evidence and policy

- [ELF symbols](https://gabi.xinuos.com/elf/05-symtab.html): section/category,
  binding and visibility matter independently of numerical value. TLS values are
  offsets; absolute symbols do not acquire a load bias. Zero is a valid definition.
- [ELF relocation](https://gabi.xinuos.com/elf/06-reloc.html): destination VA,
  explicit addend and relocation type are distinct. Reject overlapping/composed
  destinations until their profile semantics are implemented.
- [ELF dynamic linking](https://gabi.xinuos.com/elf/08-dynamic.html): relocation
  precedes program transfer; dependency declarations are not initialization order.
- [AMD64 relocation table](https://docs.oracle.com/cd/E19120-01/open.solaris/819-0690/chapter6-62988/index.html)
  defines each width/formula. Do not silently narrow overflowing writes.
- [FreeBSD amd64 rtld](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/libexec/rtld-elf/amd64/reloc.c)
  cross-checks the existing TLS contract: DTPMOD64 adds the defining module ID to
  the old word; DTPOFF64 adds symbol offset and explicit addend to the old word;
  TPOFF64 replaces the word with the signed TP-relative displacement. This is a
  selected compatibility profile, not proof of all console behavior. Eager PLT
  resolution differs from its preliminary lazy GOT rebasing.

Use explicit named profiles rather than hidden environment selection. The initial
strict profile accepts exact namespace/module/library/NID/kind/version matches,
unique strong candidates, and explicit local/protected binding. Unproven weak,
interposition, version-range and attribute policies remain typed blockers. No
bare-NID lookup, missing-to-zero substitution, generic callback or trap counts as
successful linking. Default-visible self definitions require a documented explicit
no-interposition profile decision, not an inference from Definition.

HLE admission must preserve an exact immutable registry, implemented status,
validated signature and ownership family. Guest/HLE conflicts reject unless the
chosen profile explicitly decides them. A public caller-chosen integer is not a
proven service entry. Allocator/object families cannot mix implicitly.

## Implementation sequence

1. Pure checked relocation arithmetic with explicit resolved value category and
   width. Separate ordinary, relative and TLS operations. Independent boundary
   oracles cover signed addends, zero definitions, ABS, overflow and kind mismatch.
2. Binding plan over borrowed preflight indexes, with bounded typed blockers and
   provenance. Cache symbol resolutions once, not once per relocation. Preserve
   unresolved policy and dependency completeness as separate readiness states.
3. Patch plan over checked LOAD extents. Require every target to fit its declaring
   module's writable range; reject text relocations and overlapping writes.
   Charge staging/metadata before allocation. TLS patch resolution lives in an
   nw-exec adapter consuming StaticTlsPlan/TlsModuleId, avoiding a loader->exec
   dependency cycle and vector-index-derived IDs. Retain exact plan identity.
4. Private process construction, all patches, then RELRO and final permissions.
   RELRO protects owned intersections only; splits preserve backing identity and
   offsets and must not expose unrelated bytes. Publish no partial image. All
   failed construction paths explicitly close private storage and retain cleanup
   diagnostics. No initializers or guest calls occur during preparation.
5. Exec integration retains the service catalog and TLS plan with the linked
   image. Snapshot TLS templates after relocation, before thread initialization.
   Report unresolved process parameters and required services explicitly. A later
   startup diagnostic requires the additional CPU/TLS/entry/service gates.

## Validation and cost requirements

Use authored containers through the existing parser and preflight, not invented
success objects. Check guest and service targets, scope/version/type conflicts,
weak/default/protected/hidden behavior, provider lifetime, stale identities,
TLS defining-module selection, exact alias bytes/versions and RELRO protections.
Inject every allocation/write/protection/publication failure; verify no escaped
image and both primary/cleanup failures. Compile deliberate mutations of scope,
definition-at-zero, TLS owner, overflow, write coverage and publication ordering.

Target O(I log N + R log R + R log M + W) incremental work over reused indexes,
where I imports, N candidates, R relocations, M LOADs and W staged bytes. Metadata
and patch storage are bounded before allocation. Measure 2/8/64 modules with
independent relocation growth; no input-controlled recursion or per-relocation
full-provider scans. Preserve Rust 1.98.1 and add no dependency without justification.
Run formatting, workspace check/build/Clippy, debug/release, mutation checks and
exact-head Windows/Linux CI. Independent correctness/cost review precedes acceptance.

## Outstanding research before the integrated preparation API

Pin semantic source snapshots; reconcile the old private inventory with current
typed APIs without publishing identities. Finalize the supported namespace and
attribute policy, HLE target/catalog identity, private builder hook, RELRO split
transaction and TLS adapter with independent review. Implement arithmetic only
after its own formulas are settled; it cannot represent completion of #65 alone.

## Formula decision for the first implementation slice

The checked metadata reader currently admits NONE, ABS64, GLOB_DAT, JUMP_SLOT,
RELATIVE and DTPMOD64 only. Keep that admission unchanged. The ordinary arithmetic
kernel computes ABS64 and eager JUMP_SLOT as S+A, GLOB_DAT as S (ignoring A), and
RELATIVE as B+A; NONE writes nothing. S is a category-checked resolved value, not
an unresolved symbol or raw host callback. TLS kinds must never enter this kernel.
All ordinary results must fit u64 mathematically; signed addends do not wrap.
This is stricter than unchecked C arithmetic. Narrow relocations remain unsupported
until the metadata profile and independent oracle are extended together.

FreeBSD source snapshot SHA256:
`baa1ef40a4a6bb9d4cdb55fa48e046e37872174186deda93295495113788686b`.
It is a semantic comparison only; no source is copied or translated into runtime
code. The existing TLS module remains the sole owner of its selected formulas.
Independent review has confirmed the additional default-symbol preemption and
registry-local ProviderId hazards; integrated binding must address both.

## Private storage implementation decision

Create the final RELRO view partition initially, retaining one canonical backing
per LOAD. Copy initialized prefixes through those views, apply all patches, then
seal the RELRO intersections. Do not retire temporary whole-LOAD mappings through
ordinary `Memory::unmap`: its drop-based host retirement cannot report OS cleanup
failure. Direct partition construction avoids that failure channel and temporary
double mapping costs. Charge each actual host window using its backing offset;
Windows allocation granularity can make disjoint guest slices map overlapping host
windows. Such windows do not grant guest ownership of their prefixes. Checked
byte permissions do not discharge the retained native page-permission gate.

The first writing entry point is explicitly diagnostic. It rejects unresolved
dependencies even without symbol uses, all uninterpreted dynamic attributes,
TLS and external services. It consumes fresh source plans and never accepts a
previously published Memory. The retained console binding-policy gate remains
unverified. A later adapter must return only loader-requested scalar values and
retain the issuing TLS/catalog owner, never receive mutation capabilities or
provide arbitrary relocation destinations.

## TLS adapter profile decision

The exec adapter owns `StaticTlsPlan` and an explicit supplied-module to minted-ID
map. Two named diagnostic arithmetic profiles make the unresolved producer
convention visible: `CommonSubset` requires old word zero for DTPMOD64/DTPOFF64
and addend zero for DTPMOD64; `FreeBsdAmd64` selects the pinned helper's in-place
unsigned addition. Neither asserts console compatibility. TPOFF64 replaces its
word with the bounded symbol offset plus signed addend minus the defining TLS
module's TP distance. The existing helper owns both calculation and generation
checks. Admit only kinds 17/18 additionally in the inspector, require nonzero
STT_TLS symbols, retain PLT and writable eight-byte extent checks, and keep every
other TLS form unsupported. This explicitly supersedes the first arithmetic
slice's decision to leave 17/18 inspection unchanged.

## Service adapter implementation decision

The diagnostic service path will own an immutable Registry plus concrete Service
catalog, verify implemented status and exact signatures before any guest storage,
and reject mixed guest/catalog candidates. Require complete declared abstract
object families (files, events, mutexes, threads, keys, errno) within one exact
module/library/version scope; this is a conservative diagnostic policy, not an
inference that console ABIs follow those groups. Dependency coverage is a separate
explicit manifest, checked even for zero-use imports, never inferred from one
matching function. Unknown ABI families cannot be synthesized from a NID.

Loader-owned service entry slots are guest dispatch tokens, not host pointers or
executable code. A supplied layout must reserve them against LOAD pages and
explicit future stack/TLS/other regions. The image retains that layout and the
exact catalog owner. Catalog tokens carry a fresh generation and reject use with
another catalog; equal providers in one catalog use the same entry slot. Runtime
translation of these tokens and future layout admission remain explicit gates.
No public custom resolver trait can claim console/ABI readiness by implementation
alone; all extension-produced diagnostic images retain the unverified policy gate.
