# Bounded startup admission attempt

On Windows x64, build `neonwake`, then run:

```text
neonwake startup-check [--providers <manifest>] [--program-name <argv0>] <main-file> [companion-files...]
```

This command checks how far the supplied files reach in the existing diagnostic
loader. It does not execute guest instructions. The separate, explicitly selected
`startup-run --deferred-stops` diagnostic executes them under deferred stops; see
[BOUNDED_STARTUP.md](BOUNDED_STARTUP.md). A successful worker protocol is
distinct from a successful game launch: the public command returns 3 (untested)
for every completed admission result, including a successfully linked diagnostic
image. Zero or more than 16 inputs returns usage error 2. Other hosts explicitly
report unsupported containment. `--providers` and `--program-name` are recognized
only before the first input, each at most once and in either order; each needs a
value and at least one input must follow. Otherwise usage error 2. The program
name must be at most 4,096 printable ASCII bytes; an empty name is explicit
and gives an empty process name, as an empty `argv[0]` does in the FreeBSD CRT.

The parent launches its own installed executable through
[`nw_host::worker`](WORKER_CONTAINMENT.md), with a 60-second observation deadline
and 4 KiB retained output per stream. The internal worker mode is a read-only,
non-executing implementation detail, not a supported standalone command or an
authentication boundary. The installed executable and directory must be trusted.
Windows process creation and scheduling have no hard real-time guarantee.

Relative input and manifest paths become lexical absolute paths before
forwarding; all opens and parsing occur only in the worker. The worker opens at most 16 regular files
read-only, checks the combined metadata size against 512 MiB before allocating
file buffers, retains each handle and reads at most its admitted size plus one.
A changed byte count refuses the attempt. This does not claim an atomic snapshot
of files concurrently modified by another process. Retain private before/after
fingerprints when reporting a real-file attempt.
The `input_bytes` count is the metadata size admitted so far, not a byte-read
counter. A refusal while checking a later file retains the preceding size sum.

Input zero is main; the rest are companions. Diagnostic placements use disjoint
4 GiB-spaced biases, checked by `SparseProcessPlan`, with the model memory backend.
These are explicit diagnostic choices, not a proven retail address layout. The
worker uses existing default process, linkage and materialization limits without
raising them, supplies no guessed TLS adapter, and does not reinterpret unknown
attributes or weak-symbol policy. It closes any successful diagnostic image before
reporting the remaining execution-policy gate.

## Provider manifests

Without `--providers`, the worker supplies no external providers and links exactly
as before. With it, the worker first opens the manifest read-only, requires a
regular file, checks its metadata size against its own 1 MiB cap (separate from
the 512 MiB module input cap and not counted in `input_bytes`), reads at most
that size plus one byte and refuses a changed byte count. It then parses the
manifest strictly into an implemented catalog, as described in
[dependency coverage](DEPENDENCY_COVERAGE.md), before any module input is opened.
Linking uses `link_diagnostic_with_services` with no TLS adapter and service
entries at the explicit diagnostic base `0x10000000`, inside the first 4 GiB slot
that holds no module; the loader still refuses any overlap with module pages.
The manifest buffer is leaked for the worker's lifetime because catalog keys are
`'static`. A manifest names real provider identities and must stay private; it
is never echoed, and no line number or field reaches the output.

Manifest failures report phase `providers` with reason `manifest-unavailable`,
`regular-file-required`, `manifest-limit`, `manifest-size-changed`,
`manifest-refused` (syntax, limits, duplicates) or `catalog-refused` (a catalog
construction rule such as an incomplete family, undeclared coverage or a
conflicting association). A catalog that conflicts with the supplied guests is
reported by the link as `services-refused`.

The manifest may also name [runtime data objects](RUNTIME_DATA_IMPORTS.md).
With any manifest the worker fills 64 stack-guard bytes from the host system
random generator after reading it and before parsing it, and passes `--program-name` as the explicit `argv[0]`; it never derives one from
an input path. Without `--program-name`, a process-name object refuses as
`catalog-refused`; a failed random draw reports `entropy-unavailable` before any
module input. Objects are laid out at the explicit diagnostic base `0x20000000`,
also inside the first 4 GiB slot, and allocated only if one binds.

The parent requires normal observed exit 0, no termination request, both output
streams closed, zero discarded bytes, empty stderr, and one exact versioned
160-byte `NWSTART5` record with checked codes, a provider flag matching the request,
an attribute gate code in byte 11, program-name/entropy flags in bytes 12–13,
an admission preview code in byte 14, a weak gate code in byte 15, and bounded,
mutually consistent counts (for example,
uncovered records never exceed missing ones, preflight weak rows never exceed the
unresolved, catalog-bound and proven-absent rows together, admitted attribute
records equal raw ones exactly when the gate is `admitted`, and weak bound and
blocked counts are zero unless the strict plan was evaluated, that is, unless the
weak gate is `classified` or `absent-weak-use`). The record
passes only from the worker to its own parent, which is the same executable, so
the weak gate keeps the 112-byte `NWSTART3` size and version. It never echoes arbitrary worker
output or OS error text. The JSON contains only the admission phase, reason,
aggregate counts, provider mode (`none` or `manifest`), `guard_entropy`
(`host` only after a successful host draw, else `none`), `program_name` (`explicit` or `none`,
never the name), cleanup result and explicit zero guest instructions. Names,
paths, addresses, registers, hashes and input bytes are not emitted. Deadline,
abnormal exit and incomplete protocol remain distinct failures to obtain evidence.

The counts are `modules`, `input_bytes`, `missing_dependency_records` (missing
providers before coverage), `raw_attribute_records`, `unresolved_weak_records`,
`uncovered_dependency_records` (missing-provider records the catalog does not
supply), `unresolved_symbol_requirements` (undefined, non-null requirements with
no exact guest candidate and no catalog provider, including weak and unsupported
rows), `catalog_bound_symbol_requirements` (catalog services),
`support_bound_symbol_requirements` (the catalog-bound requirements whose
provider is a [support service](SUPPORT_IMPORTS.md), never more than the
catalog-bound ones), and `catalog_bound_object_requirements` (catalog data
objects). The remaining summary counts use the link's own coverage and
service-binding rules. Without a manifest, or when the catalog refuses
the guest set as a conflict, no coverage applies: uncovered equals missing and no
symbol is catalog- or support-bound. Counts stay zero for a phase that was not reached.

The [attribute and weak policy](ATTRIBUTE_WEAK_POLICY.md) is reported from the
link's own classifiers, independently of the dependency gate: `attribute_gate`
(`admitted`, `not-evaluated` or the first refusal code), `admitted_attribute_records`,
`weak_gate`, `weak_bound_records` (weak definitions, weak-involved exact
candidates and catalog-bound weak references), `weak_absent_records`
(proven-absent weak functions resolving to zero) and `weak_blocked_records` (weak
rows still refused). `weak_gate` is `classified` when the strict binding plan
classified every row and every relocation use of a proven-absent weak symbol is
one the link admits; `absent-weak-use` when such a use would be refused (the
counts are kept); `weak-binding-limit` or `weak-binding-allocation` when the
strict plan itself refused, with bound and blocked counts unknown and reported as
zero; and `not-evaluated` when an earlier phase stopped. A refused weak
classification is therefore never read as "no weak rows". The worker refuses
with `linkage-invariant` if the strict plan and the coverage summary disagree on
proven-absent rows; the proven-absent count itself comes from the coverage
summary and is reported with every gate, so that record still decodes. A link that passes the dependency gate and then refuses an
attribute reports reason `attributes-refused`; one that refuses an absent-weak
use reports `patches-refused`.

The [startup owner's](STARTUP_OWNERSHIP.md) admission rules are projected onto the
declared layout before linking, because the real inputs cannot link yet:
`admission_preview` (`within-profile`, `code-limit`, `split-code`, a
`parameter-*` refusal or `not-evaluated`), `executable_loads` and `executable_bytes` (initialized bytes of
executable LOADs), and the main module's `process_parameter_bytes` and
`relocated_parameter_fields` (both zero when absent or refused). The preview uses
the default code limits. It is not admission: final views, live permissions,
relocated values, catalog tokens, pool placement and capacity need a linked image,
and the diagnostic link here is still closed before any execution gate.

## Work and memory bounds

For `M` files and `B` total input bytes, input handling is O(M + B) time and
O(M + B) storage, with M <= 16 and B <= 512 MiB checked before file-sized
allocations. Each file gets one reserved buffer, plus one byte for growth
detection. Plans borrow these buffers. Inspecting counts makes one linear pass
over the retained module, dependency and symbol records. A manifest adds an
O(B) read of at most 1 MiB, its parse and catalog construction (see
[the costs](DEPENDENCY_COVERAGE.md#costs)), and one guest check and summary pass.
The admission preview reparses each input's headers and reads at most two 64 KiB
parameter envelopes per module, then makes one pass over LOADs and one
relocation scan per envelope.

The command inherits the loader's bounded metadata inspection, sorted linkage
indexes, strict binding and relocation costs; see
[`LINKAGE_PREFLIGHT_PLAN.md`](LINKAGE_PREFLIGHT_PLAN.md) and
[`SPARSE_LOADING.md`](SPARSE_LOADING.md). It builds a report for diagnostics, drops it,
then the existing linker rebuilds its own preflight once. This is a fixed factor
of two rather than a nested graph traversal. Input buffers, process metadata and
linking workspace can coexist, so 512 MiB is an input cap, not a total RSS claim.
The supervisor adds bounded capture and linear encoded-argument/drained-byte work.

Authored end-to-end fixtures check missing dependencies, privacy, unchanged input,
oversized and missing files, relative paths and successful diagnostic linking at
1, 4 and 16 modules with exact input byte counts. Manifest fixtures check module
then ELF coverage clearing a missing dependency with a catalog-bound service,
guest/catalog conflicts, typed and redacted manifest and catalog refusals before
module input, oversized and missing manifests, and flag usage errors. Linking success must still
refuse execution. The worker tests separately prove deadline, abnormal-exit,
output-bound and retirement behavior. Neither fixture category proves game startup.

## Remaining first-launch gates

The bounded real-file attempt stops at `missing-dependency` before storage
allocation or guest execution. Input fingerprints remain unchanged. The supplied
set's attribute records are all admitted and its weak rows are classified
independently (see [the policy](ATTRIBUTE_WEAK_POLICY.md)); the two unresolved weak
references stay refused until their provider scopes are supplied or implemented. No stopping guest PC
exists for this result.

| Gate | Evidence still required |
| --- | --- |
| Runtime dependency closure | Supplied matching images or qualified exact module/library/version provider families, followed by every required imported symbol's behavior. A matching symbol hash alone does not grant module coverage. Explicit module, ELF and SONAME-less coverage can now be declared in a private manifest ([dependency coverage](DEPENDENCY_COVERAGE.md)); it does not qualify any family. |
| Linking policy | Observed attribute combinations and demonstrated weak cases are interpreted ([#129](ATTRIBUTE_WEAK_POLICY.md)); weak references in unsupplied scopes, TLS and relocations still need their providers; retain exact plan and provider identity through preparation. |
| Runtime ownership | Transfer/share the exact TLS plan generation and retained service catalog into the thread pool and dispatcher; preserve storage ownership and final RELRO mapping boundaries. |
| Executable admission | Derive initialized executable extents from final mappings; resolve the current aggregate 64 MiB Machine code limit with bounded evidence. Diagnostic linked storage has no executable capability. |
| Initial thread and companions | Prove the required TCB fields and caller-specific companion arguments. Existing static negative TLS offsets and local fallback behavior do not prove a full TCB or every caller. Every TCB/DTV word except the psABI self word now stops with `tls-unproven-tcb-word`. Constructor registers are only the supplied values. See [the ABI research](STARTUP_ABI_RESEARCH.md) and [the field status](STARTUP_TCB_ARGUMENT_EVIDENCE.md#implemented-admission-and-remaining-blockers-140). |
| Constructors and services | Qualify process exit callbacks, thread-destructor registration and process-parameter access by exact provider and verified semantics. Authored C++ callback support alone does not admit the target provider. Run only after prior gates and retain the first real unsupported instruction/import. |
| Guest graphics submission | Connect decoded PM4 state to retained shader, binding and attachment identities under a sealed canonical epoch. Existing authored scheduling and fixed offscreen draws are not this connection. |
| Mesh and wave support | Reconcile launch records, subgroup formation, bound storage and pipelines; supply the required Paired wave64 mesh path on subgroup-32 hardware. Native-only mesh and separate #8 fixtures do not establish the combined path. |
| Presentation | Consume the completed guest color buffer and version with correct swapchain ownership and retirement. The [presentation side](GUEST_PRESENTATION.md) captures the exact published version and retires flips through present fences, but only authored buffers have been presented. A title frame still needs the decoded display calls (#141), guest submissions (#142) and startup. A host-authored presentation check does not prove a guest frame. |

The graphics survey covers the #8/#88 stack and #15 optimizations. At the reviewed
heads, #96 `661b0e7a` fixes wave-count bounds and allocation symmetry but remains
Native-only mesh; #95 `f8c5b778` supplies separate subgroup formation; #93
`0610e686` fixes malformed register indexing. #92 `39147106` validates authored
host pipeline work, and #106 adds authored wave/quad behavior. Cache and
descriptor-ring PRs #114, #116, #118 and #119 do not create a guest submission or
presentation caller. #120 `a13dc1fd` retains the upload path after a host-import
experiment. #122 `e2f4b687` adds reusable decoding, state shadows and pipeline keys;
its returned result has final state and releases command leases. It still needs
an ordered submission adapter retaining the exact state and canonical ownership
for each operation. A cache key cannot replace that authority. Coordinate changes
to those interfaces with their owners; do not infer a target frame from those tests.

After the first real frame, shader calls, required image formats and atomics,
ray traversal, input, audio, saves/progression, loading and endurance still need
workload-driven evidence. They are separate from initial CPU entry and must not
be counted as satisfied by merging startup PRs.
