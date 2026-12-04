# System-module lifecycle (#134)

Part of #67, launch gate L1. `nw_exec::services::modules` separates two kinds of
module lifecycle request that a title can import, and qualifies only the one
that the existing linked image can already answer. No console import is bound:
mapping exact imports and identifiers to these services is the private
requirement matrix's job.

## Services

Each service is its own catalog family, so a title may import any one of them
without the others.

| Service | Signature | Result |
| --- | --- | --- |
| `SystemModuleLoad` | `(u32 identifier) -> i32` | 0 after `SystemModules::load`; otherwise the run stops. |
| `SystemModuleUnload` | `(u32 identifier) -> i32` | 0 after `SystemModules::unload`; otherwise the run stops. |
| `ImageLoadStart` | six raw words `(u64, u64, u64, u32, u64, u64) -> i32` | Always stops the run; no argument is decoded. |
| `ImageStopUnload` | six raw words `(i32, u64, u64, u32, u64, u64) -> i32` | Always stops the run; no argument is decoded. |

The identifier is the low 32 bits of RDI; higher bits are undefined in System V
and ignored. A refusal ends the run with `Error::ModuleLifecycle(Refusal)`, the
session's primary cause, and never reaches the guest as a status code. As for
every host service stop, the session report invents no guest PC.
`Dispatcher::attach_system_modules(&Catalog, SystemModules)` accepts one table,
only if the catalog passed there issued it (`DispatchError::ModuleTable`
otherwise). The dispatcher keeps no catalog of its own, so this checks the
table against the catalog the caller passes; the caller must pass the catalog
its dispatcher providers came from.
Until a table is attached, every identifier is unqualified.

## Two operation classes

| Class | What the guest asks for | This profile |
| --- | --- | --- |
| System-module identifier | Make a module named by a numeric identifier usable. | Qualified only for an identifier the caller explicitly maps to a module the issuing `Catalog` already covers. |
| ELF image lifecycle | Load (and start) or stop (and unload) an image by path or handle in the running process. | Always refused. |

A system-module identifier is not an image. When its module's providers are
already in the catalog, they were linked with the main image (dependency-first
commit, #65), and host providers have no guest initializers. Activation
therefore loads, relocates, maps and initializes nothing: the once-only
initializer rule of [the initializer lifecycle](INIT_LIFECYCLE.md) is kept by
not running anything. Activation counts one guest reference.

An ELF image lifecycle request would publish new guest code into a running
process. That needs dependency-first commit of a new image, relocation against
the live namespace, constructor and finalizer order, dynamic TLS for an image
added after threads started, and safe retirement of code that other threads may
still execute. None of those has a qualified profile:
[guest loading](GUEST_LOADING.md) publishes one process image atomically,
[TLS lifecycle](TLS_LIFECYCLE.md) keeps dynamic TLS refused, and the initializer
lifecycle excludes dynamic load and unload. These requests stop the run.

## Contract

- **Table.** `SystemModules::new(&Catalog, &[SystemModule])` takes explicit
  `(identifier, Coverage)` pairs. Each coverage must be an exact module name
  and version that the catalog itself covers (`Catalog::covers`, the same
  check linking uses to accept a module import), otherwise `Uncovered(index)`.
  Two entries with one identifier, or two identifiers for one coverage, are
  rejected with both input indexes. At most 4,096 entries, checked before any
  allocation. Identifiers come from the caller's private requirement matrix;
  the repository declares none and never derives one from a name or NID.
- **Catalog identity.** The table records the catalog's process-unique
  generation. `issued_by(&Catalog)` must hold before an owner attaches the
  table, because coverage checked against one catalog says nothing about
  another.
- **Load.** A declared identifier increments its activation count and
  succeeds. An undeclared identifier is `Unqualified`. Count overflow is
  `Limit`, never a wrap.
- **Unload.** A declared identifier with an outstanding activation decrements
  it and succeeds. With none it is `Retirement`: the module's providers stay
  referenced by the linked image's static bindings, which the linked image
  retains with its catalog, so they are never retired, and an unbalanced
  release is not guessed into a success or an error code.
- **Images.** `image(Image::LoadStart | Image::StopUnload)` always refuses with
  `ImageLifecycle`. No path or handle is read or retained.
- **Evidence.** Every refusal is returned, and the first one is retained
  (`first_stop`) with its operation, reason and the raw identifier (zero for
  image operations). Later refusals never replace it. No refusal is a guest
  error code: the dispatcher ends the run with it as the session's primary
  cause (see [startup failure reports](STARTUP_FAILURE_REPORTS.md); host
  service stops carry no invented guest PC).

## Research

Public SDK declarations, used as research leads only and not as proof of the
target provider or version, describe a system-module activation call that
takes a narrow unsigned identifier and returns a 32-bit status, with zero for
success, and separate path-based image load/start and handle-based
stop/unload calls with argument vectors, flags, options and a result pointer.
Nothing is copied from them. The argument width and status convention are
declared by the `Service` signatures above and remain subject to private
confirmation for each bound import.

FreeBSD's runtime linker (BSD-licensed, used as a reference for semantics, not
code) counts references per loaded object and unloads an object only when its
last reference is released and no other loaded object depends on it. This
profile keeps that rule in its strongest form: objects linked at startup are
always referenced, so only guest-made activations are counted and released.

## Decisions

- Decision: system-module activation succeeds only for identifiers mapped to
  existing catalog coverage, because a provider the catalog does not cover has
  no qualified implementation (enforced by
  `undeclared_identifiers_never_succeed` and
  `building_requires_exact_coverage_and_unique_identity`).
- Decision: a release without an outstanding activation is a terminal
  refusal, not a success or an invented code, because static bindings still
  reference the providers and the console's code for an unbalanced release is
  unproven (enforced by `release_without_activation_is_refused_not_retired`).
- Decision: runtime ELF image load/start and stop/unload are refused, not
  modelled, because dependency commit, initializer order, dynamic TLS and
  retirement of executing code have no qualified profile; research them
  separately (enforced by `image_lifecycle_is_always_refused`).
- Decision: the first refusal is retained and never overwritten, because the
  first stop is the evidence a launch attempt needs (enforced by
  `first_refusal_is_retained`).
- Decision: a table is bound to one catalog generation, checked once when it
  is attached rather than on every call, because the call path (the
  dispatcher) does not own the catalog (enforced by
  `a_table_is_issued_by_exactly_one_catalog`).

## Costs

For S entries and C catalog coverage records: building is O(S log C) coverage
checks plus two in-place O(S log S) sorts, with O(S) memory in three fallible
allocations. Load, unload and activation queries are one O(log S) binary search
and O(1) arithmetic, with no allocation. Image refusals are O(1). There is no
recursion and no work proportional to guest input beyond the identifier.

The growth test builds and exercises tables of 1, 64 and 4,096 covered modules.
That is authored evidence of bounded behaviour, not a title result.

## Limits

- No console binding exists. Each bound import's argument width and status
  convention still needs private confirmation; a registered provider whose
  signature differs from the service's is rejected when building
  (`DispatchError::Signature`), never bound with a fallback.
- The dispatcher does not own its catalog, so tying the attached table to the
  dispatcher's own providers is the caller's duty (see above).
- Activation-count overflow (`Limit`) is covered by a unit test only; 2^32
  guest calls are not practical in a Machine session.
- Identifiers that map to supplied guest images (rather than catalog
  providers) are not qualified: their initializers already ran through the
  startup lifecycle, but activation of a guest image needs its own evidence.
- Whether the target calls any lifecycle import before its first frame is not
  established by this change; it needs a private run.
- Dynamic TLS, image unload and finalizer order stay refused.

## Dispatcher decisions

- Decision: one family per lifecycle service, because family completeness
  must not force a provider for an import a title never makes (enforced by
  `each_module_lifecycle_service_is_a_family_of_its_own`).
- Decision: the identifier is decoded as u32, because bits above the declared
  width are undefined in System V and the clang caller convention extends a
  narrower type to 32 bits (enforced by `the_identifier_is_the_low_32_bits`).
- Decision: image services are refused before decoding, because the
  operation always refuses and reads no argument, so it needs no guest
  access. The six words are raw integers, so decoding them could not fault
  either: placement is not observable, and `image_lifecycle_stops_the_run`
  enforces only the refusal, its operation and its stop code.
- Decision: a refusal is a terminal host stop, never a guest status, because
  no console code for these failures is proven (enforced by
  `undeclared_identifiers_stop_the_run` and
  `unbalanced_release_stops_instead_of_retiring`).

## Contained launcher configuration (#217)

`startup-run --deferred-stops --providers providers.txt --system-modules modules.txt main.bin`
selects an explicit activation table before the first initializer. For example,
an authored provider manifest covering `example` version 1 can be paired with:

```text
system-module 0x7 example 0x1
```

The ID is `0x` plus one to eight hex digits; the version uses one to four.
Names follow the provider manifest's printable-ASCII name rules. Blank lines,
whole-line `#` comments and CRLF are accepted. Unknown directives, extra fields,
non-ASCII bytes, duplicate IDs, duplicate coverage, missing coverage or a wrong
version refuse. Limits are 1 MiB, 65,536 lines and 4,096 entries, checked before
entry allocation. No implicit mappings exist.

The launcher builds and attaches the table using the resolver retained by the
linked image, rather than a reconstructed catalog. This activates only existing
host providers. It does not load ELF images, run new initializers, extend TLS,
or implement unload of code. An unknown ID or unbalanced unload remains the
first runtime stop. Public output reports only `system_modules: explicit|none`;
paths, module identities and import arguments remain private evidence.

The two-pass parser costs O(B + S log S + S log C), for B input bytes, S IDs and
C coverage records, with O(S) temporary storage and bounded name comparisons.
One bounded manifest buffer remains alive for the contained worker's lifetime,
matching the provider manifest's static-key ownership. Unit checks cover syntax,
bounds and exact coverage; authored command checks exercise activation balance,
missing configuration, unknown IDs, duplicate IDs and coverage mismatch with
pool/storage cleanup on each path.

Parser growth checks successfully activate and release all IDs at 1, 64 and
4,096 entries: 38, 2,432 and 155,648 input bytes respectively. Each input has
two bounded linear scans before the table's coverage checks and sorts; no
timing threshold makes the test dependent on host load.
