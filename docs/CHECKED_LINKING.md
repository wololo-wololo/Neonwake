# Checked diagnostic linking (#65)

This adds non-executing preparation over the checked sparse process plan and
linkage preflight. It resolves the admitted supplied definitions, calculates
bounded patches, writes fresh private canonical memory, captures relocated TLS
templates and seals exact RELRO intersections before returning an image.
It does not establish target-title compatibility or authorize execution.
Research and primary semantic sources are in [the plan](CHECKED_LINKING_PLAN.md).

## APIs and retained ownership

- `SparseProcessPlan::link_diagnostic` admits ordinary guest-only linking.
- `link_diagnostic_with_tls` retains a scalar resolver and its post-relocation
  initialized templates. `nw_exec::linking::StaticTls` owns the exact
  `StaticTlsPlan` and supplied-module to minted `TlsModuleId` map.
- `link_diagnostic_with_services` additionally retains an immutable catalog,
  explicit service-entry layout, used entry tokens and their catalog generations.
  `nw_exec::services::catalog::Catalog` owns its issuing Registry and validates
  concrete Service handlers without starting a dispatcher or host reader thread.

Every entry point consumes a fresh `SparseProcessPlan`. A previously returned
`UnlinkedStorageImage` can expose Memory clones and is deliberately not accepted
as private construction. The returned `DiagnosticLinkedImage` retains source
metadata, definition provenance, adapters, templates, layout and unverified
policy gates. No initializer, guest code, module resolver or service handler is
invoked by relocation. Custom safe resolver traits provide
diagnostic semantic data only; implementing one cannot grant execution authority.

Definition indexes are observational data tied to the retained plan, not callable
capabilities. Service targets borrow their exact catalog and carry generation
checked tokens. A token from a closed image cannot select a handler in another
catalog, even when the numeric entry address or sorted slot is reused.

## Explicit supported policies

The strict diagnostic binding policy uses exact newer namespace module/library/
NID/kind/version identities, unique strong external candidates and local binding
of defined symbols. Section/category distinguishes definitions from undefined
symbols; zero and SHN_ABS remain valid values. Protected/hidden/internal/local
definitions retain their local identity; export eligibility is inherited from
checked preflight. Default-visible definitions bind locally under this named
no-interposition diagnostic choice. Only the demonstrated weak cases and the two
observed library-attribute combinations are admitted; see
[attribute and weak policy](ATTRIBUTE_WEAK_POLICY.md). Other weak cases,
ambiguity, unsupported identity families and every other dynamic attribute
reject preparation. Every undefined symbol and dependency declaration is
checked, including unused ones.

The ordinary arithmetic profile implements NONE, ABS64=S+A, GLOB_DAT=S,
eager JUMP_SLOT=S+A and RELATIVE=B+A, with checked signed addends and u64 results.
ABS is never rebased. Destinations are checked writable eight-byte LOAD extents;
text, overlapping/composed writes, narrow relocations and resolver execution are
unsupported. Service ABS64/JUMP_SLOT addends must be zero so they cannot redirect
one entry identity into another; GLOB_DAT still ignores its addend.

TLS admits DTPMOD64, DTPOFF64 and TPOFF64. Symbol-zero DTPMOD64 selects the current
module; other TLS records require a resolved defining TLS symbol. Kinds 17/18
require nonzero symbol indexes in the inspector and have distinct preflight
counters. The adapter delegates arithmetic and generation checks to the existing
static TLS plan. `CommonSubset` requires old word zero for kinds 16/17 and addend
zero for 16; `FreeBsdAmd64` selects the documented in-place unsigned additions.
TPOFF64 replaces its word. Both are explicit diagnostic profiles, not console
producer compatibility claims. Offset plus addend must fit the declared block.
TLS IDs are minted by that exact plan, not derived from supplied-module ordinals.

The concrete service catalog requires implemented status, a matching handler and
exact signature. Complete abstract families must use one module/library/version
scope: the families of `catalog::family` (files; events; mutexes; the
combined threads/keys/errno family; the POSIX clock; static TLS; process
exit; the POSIX-convention files (open, close, read, pread, lseek); the
teardown hooks (thread teardown and module cleanup; [THREAD_EXIT_HOOK.md](THREAD_EXIT_HOOK.md)); each of the
four [module lifecycle](MODULE_LIFECYCLE.md) services; local users; input
devices; audio output ports (open, output, close); process argument getters (`ProcessArgc`, `ProcessArgv`); kernel-status files; queued-read commands; GPU submission and display; microsecond sleep; event queues; see STARTUP_SERVICES.md). Mixed
guest/catalog candidates reject. Family completeness compares one fixed-width
service bit set per scope against a compile-time table, O(1) per group; a build
assertion fails if `Service::ALL` stops being dense or outgrows that width, so a
new service cannot overflow it; a variant left out of `Service::ALL` is
refused with `Limit`, never wrapped onto another service's bit nor looked up
past the table. Each
family is named by one of its own members (its leader), not a hand-picked
number, so branches adding families cannot collide; the build assertion also
fails if a leader is outside its family. This conservative policy does not prove a
console ABI mapping. Finding one service never supplies an entire dependency
implicitly. A catalog admits a missing dependency only through separate explicit
declarations: exact console module coverage for a newer module import, exact
SONAME ELF coverage (associated with declared module coverage) for a `DT_NEEDED`,
or a checked SONAME-less supplied-module association. Neither namespace covers
the other, and catalog coverage of a dependency that the supplied guests also
provide refuses as a conflict before storage. See
[dependency coverage](DEPENDENCY_COVERAGE.md). No allocator, FILE-object or
other service family is synthesized from names or a NID.

Service entries are reserved guest dispatch identities with a 16-byte stride.
They are not host pointers, executable thunks or mapped backing. Bounds check the
lower 47-bit address domain, owned LOAD pages (including padding) and explicitly
reserved future stack/TLS/other regions. Only bound slots produce service targets.
Later runtime placement and translation must honor the retained entry layout.

## Private publication and memory

The builder creates the final view partition directly, one canonical backing per
LOAD. View offsets retain exact ownership; no file/VA holes or padding become
backing. The initialized prefix is copied through those views. All TLS old words
are sampled and all final patch values are staged before the first relocation
write. Relocations publish ordered canonical versions, then TLS initialized
templates are captured, then every final declared permission and RELRO protection
is applied. No-access LOAD templates can therefore be captured before sealing.

RELRO uses the union of each module's declared intervals intersected with its
owned LOAD bytes. Empty intervals do not create extra views. Split views share
the original BackingId and preserve offsets and zero-fill. Actual OS windows are
charged with backing offsets, including Windows allocation-granularity prefixes.
No temporary whole-LOAD view is retired through drop-based unmap during linking.

Any failure returns no image and explicitly closes private storage. Primary and
OS cleanup failures remain distinct. Failure instrumentation covers construction,
TLS calculation/capture, each patch, final protection and publication, plus
actual host create/map/protect failures and suppressed cleanup operations.

Final byte permissions are not native page admission. A new sub-page RELRO split
can introduce incompatibility absent from the original sparse obligation list;
later native preparation must inspect the final mapping table. Original process
parameters, program semantics, section/native obligations, constructor ordering
and execution gates remain unresolved. Initialization-array metadata still
describes pre-relocation values; a later initialization driver must read linked
canonical bytes rather than treat those stored values as final targets.

Explicit [later allocation headroom](SPARSE_LOADING.md#explicit-later-allocation-capacity)
can be selected on the sparse plan before linking. It stays within the retained
logical ceiling and does not allocate storage, supply a dependency, qualify raw
attributes, transfer TLS/catalog identities or discharge an execution gate.

## Costs and validation

Incremental binding is O(S + S log P), patch planning O(R log R), and writes
O(R log M + W), in addition to the reused bounded preflight and source-copy work.
S counts symbols, P service providers, R relocations, M mapped intervals, and W
copied/staged bytes. RELRO unions are sorted once per module and searched against
disjoint LOADs. TLS preparation and template capture are linear in descriptors
and initialized template bytes. Catalog validation is O(P log P + C log P) for
C module coverage declarations, plus the ELF and guest-needed terms in
[dependency coverage](DEPENDENCY_COVERAGE.md#costs), with exact bounded key
comparisons and no recursion.

Preparation has a separately enforced 512 MiB maximum accounted workspace budget,
8,192 mappings and 1 GiB mapped-window budget; callers may lower them. Accounting
includes conservative prior inspection/preflight peaks, binding/patch capacity,
partitions, copy scratch, templates and adapter/catalog capacity. These are
accounted capacity bounds and OS window bytes, not RSS or physical residency.
Source limits remain 64 modules, 262,144 aggregate symbols and 1,000,000 records.

Model growth checks cover 2/8/64 modules independently of relocation count. The
2-module, 1,000,000-record case accounts 113,587,956 workspace bytes and six final
views. The 64-module, 65,536-record case accounts 24,457,624 bytes and 192 views.
The oracle checks counts and first/last relocation values per module; it does not
compare every output byte at those sizes. Reported timings include checked sparse
planning and linking, exclude authored fixture generation and close, and are not
Host-backend, TLS/catalog scaling or title-throughput evidence.

Independent review
approved runtime `8c5d3138` and test-only delta `426adaaf`; the two earlier TLS
findings were corrected in `f27d132e` with independent regressions. Fifteen
compiled mutations are caught at `426adaaf`, and restored-source tests pass.
The first zero-definition mutation selection only exercised the importer
classification; broadening to the existing patch-plan test caught the blocked
provider result. That initial selection is preserved and is not counted as a
passing mutation check. No third-party implementation code or private input was
copied; the references are semantic sources and all fixtures are authored.

Clean source/test revision `bde07dce` passes the Windows pinned Rust 1.98.1 matrix:
format, workspace check/build, Clippy with warnings denied, debug and release
tests with `nw-exec/gpu`, the native failure feature, synthetic replay and status.
Debug/release each pass 949 tests with zero failures and 60 existing tests ignored;
native failure-boundary checks pass 89 with one timing test ignored. No new GPU
hardware or target execution acceptance is claimed. A fresh 100-repetition sweep
of three selected loader/exec invocations completes 300 processes and 2,600 tests
with zero failures/ignores, including the million-record growth case each time.
Source head, clean tree and compiler-artifact executable hashes remain unchanged.
Hosted Windows/Linux CI must pass at the published head before acceptance.

This work depends on the unmerged #64 PR #87. The linked diagnostic subset does
not close #65 or #16: target namespace/attribute/interposition compatibility,
complete required service ABI mapping, final native-page layout, executable
service-token translation, constructor/process entry orchestration and actual
target startup/playability remain separate gates. #8 is unchanged.
