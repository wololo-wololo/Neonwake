# Checked bindings and relocations (#65)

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
- [FreeBSD amd64 rtld](https://github.com/freebsd/freebsd-src/blob/main/libexec/rtld-elf/amd64/reloc.c)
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
