# Runtime data imports (#130)

This is the implemented contract for binding undefined `STT_OBJECT` imports to
storage that a catalog owns. The research and the measurements that motivated
it are in [the plan](RUNTIME_DATA_IMPORTS_PLAN.md). Binding an object is a link
result, not a title startup or playability claim. No guest instruction runs.

## What binds

A requirement is an object candidate when it is undefined, strong, blocked only
by `MissingProvider`, of symbol kind `OBJECT` (1) and in the newer identity
family. A requirement with a supplied guest definition or exact guest candidate
keeps binding to that guest storage exactly as before; the catalog never
replaces it. Weak object references, other families, `TLS` symbols and every
other kind stay refused.

Only two object kinds have established semantics
(`nw_exec::services::catalog::DataObject`):

| Kind | Storage | Initial value |
| --- | --- | --- |
| `StackGuard` | 64 bytes, 8-byte aligned, writable | 64 caller-supplied random bytes whose first 8 bytes are not all zero |
| `ProcessName` | one 8-byte pointer, 8-byte aligned, writable | the guest address of an owned NUL-terminated copy of the basename (after the last `/`) of an explicit caller-supplied `argv[0]` |

The sizes, alignment and initialization follow the FreeBSD definitions cited in
the plan; they are recorded choices, not a console ABI proof. The catalog never
invents a value. `ObjectValues { guard, argv0 }` supplies both explicitly, and
a missing value, a zero first guard word, an `argv[0]` with a NUL byte
(`Unsupported`) or one longer than 4,096 bytes (`Limit`) refuses construction.
Every other object, including any whose provider, size or meaning is unknown,
has no kind and stays `MissingProvider`: nothing is zero-filled, guessed or
derived from a name.

## Catalog and manifest

`Catalog::with_objects(entries, values)` adds at most one exact key per kind.
Refusals: more than two entries, or accounted catalog workspace above the cap
passed in, the same cap as `Catalog::new` (`Limit`); an invalid module, library
or NID, a second key for one kind or a repeated key (`Identity`); a key that is
also a service key (`Conflict`). It mints a new generation, so tokens from the earlier
catalog are stale. Object tokens and service tokens are separate spaces:
`Catalog::index` refuses an object token and `Catalog::object` refuses a
service token. `find_object` returns a token only for the exact key, kind
`OBJECT` and the newer family; another version of the same key is
`VersionMismatch`. A guest that defines or exactly exports a claimed object key
conflicts, as for services.

The private manifest gains one directive, parsed by
`manifest::parse_with(text, workspace, values)`:

```text
object <Object> <module> <module-version> <library> <library-version> <nid>
```

`<Object>` is `StackGuard` or `ProcessName`. Object and service directives share
the entry limit and one duplicate-key space. `manifest::parse` is
`parse_with` with no values, so any object directive then refuses as a catalog
error. Real identities stay in ignored local manifests.

## Loader contract

The services `Resolver` exposes object declarations through default methods
(`object_count`, `object`, `find_object`, `object_index`), so resolvers without
objects are unchanged. A declaration (`ObjectDecl`) has a size, a power-of-two
alignment of at most 4,096 and an initializer: exact bytes of exactly that size,
or one 8-byte, 8-aligned guest pointer to an offset inside another declaration
of the same resolver. Declarations that no key exports (the process-name string)
are internal.

`summarize`, which `startup-check` uses for its counts, applies the same rules
as binding: an object row counts as bound only with a valid token and an
importer size of 0 or exactly the declaration's; a claimed row the link would
refuse counts as unresolved.

`Layout::with_objects(base)` gives an explicit region base, aligned to the
16 KiB layout page. When a catalog declares objects and a base is set, the
loader lays all declarations out in index order at their alignments, rounds the
region to the layout page and refuses (`Layout`) a zero size, a bad alignment
or initializer, an end above 2^47, or any overlap with reserved ranges, the
service-entry range or module pages. More than 64 declarations or 64 KiB of
laid-out bytes is `Limit`. These checks run before any storage exists.

Binding then gives every object candidate that the resolver claims one
`Resolution::Object { slot, address, size }`:

- every importer of one key, in any module, receives the same guest address;
- an importer symbol size of 0 is accepted (it gives no evidence); a nonzero
  size different from the declaration refuses with `Signature`;
- a claimed object with no region refuses with `Layout`; a token from another
  catalog or generation refuses with `Identity`.

Relocations against an object target are restricted (`patches::Error::ObjectUse`):
`R_X86_64_GLOB_DAT` writes S (its addend is ignored, as the ABI defines);
`R_X86_64_64` writes S + A only when 0 <= A < size, a pointer inside the
object. `JUMP_SLOT`, `COPY`, relative, TLS and every other kind refuse. A host
pointer, service entry or function token is never written as an object address.

## Storage

The region is allocated only if at least one object actually binds. It is one
canonical backing, mapped read-write at the region base, and written with
canonical `Memory::write_exact` (the path relocation patches use) after the
linked image's other storage is reserved and before TLS and relocation patches.
Layout freezes each resolver declaration once. Binding and storage creation
use those same sizes, alignments, and initializers. Pointer initializers
are checked against the exact target declaration before storage exists.
Declaration metadata is charged to the workspace. The extra backing, mapping,
mapped-view and logical bytes are charged against the existing mapping,
window and capacity limits before allocation; `memory_capacity` is raised only
within `logical_limit`. `LinkedImage::object_storage()` exposes the range,
backing and mapping; `object_target(address)` maps an address back to its
slot and token. The storage lives exactly as long as the image: a failure at
any later phase, and `close`, release it with the image.

Pointer initializers are written as the guest address of their target, never
as a host address. Guest writes after linking (for example the CRT replacing
the process name) go to the same canonical backing and are ordinary canonical
memory versions.

## Startup check

`neonwake startup-check [--providers <manifest>] [--program-name <argv0>] ...`
draws 64 guard bytes from the host system random generator
(`nw_host::entropy::fill`, `BCryptGenRandom` with the system-preferred RNG)
whenever it reads a manifest, and passes `--program-name` as `argv[0]`. The object region base is the explicit
diagnostic address `0x20000000`, in the same unused first slot as the service
entries. The record becomes `NWSTART4`, with `catalog_bound_object_requirements`,
`guard_entropy` (`host` only after a successful draw, else `none`; a failed
draw reports `entropy-unavailable`) and `program_name` (`explicit` or `none`).
The program name itself is never echoed. See [the startup attempt](STARTUP_ATTEMPT.md).

## Costs

For S symbols, J declarations (J <= 64), K object keys (K <= 2), R relocations
and B laid-out bytes (B <= 64 KiB): catalog construction is O(K log K + A) for
an `argv[0]` of A bytes; layout validation is O(J + M + V) for M module page
ranges and V reserved ranges;
binding adds O(S log K); patch planning stays O(R log R); `object_target` is
O(log J); initialization writes O(J + B). One backing and one mapping are added
only when something binds.

## Validation

Authored fixtures, with no private bytes, cover: three importers in different
modules sharing one address, on the model and host backends; guard bytes and
the process-name string read back through canonical memory with the pointer
holding the string's guest address; storage lifetime with fault injection at
every later phase; `GLOB_DAT` and in-range `R_X86_64_64` admitted, out-of-range
addends, `JUMP_SLOT` and other kinds refused; weak, wrong-kind and other-family
object imports refused; importer size 0 or exact accepted, otherwise refused;
stale and foreign tokens refused before storage; summary counts equal to what
the link binds; the region's mapping and logical bytes refused at exactly one
below their limits, with no storage left; region placement, alignment,
overlap with reserved, service and module ranges; invalid declarations; catalog
refusals for missing or zero values, duplicate kinds or keys, service-key
conflicts and the workspace cap; manifest object directives; and `startup-check` refusing objects
without `--program-name`, counting them with it, and reporting no guard draw
for a manifest it could not read.

## What is not proven

- Neither object's size, alignment, lifetime or writer is observed on the
  console; the FreeBSD definitions are a recorded choice. An importer that
  declares a different nonzero size refuses.
- The guard's randomness is only as good as the caller's source. The console
  firmware's source and the value's timing relative to guest constructors are
  not established.
- The process-name value depends on an explicit `argv[0]`; the authentic
  console argument vector is not established
  ([startup arguments](STARTUP_TCB_ARGUMENT_EVIDENCE.md)).
- Objects with unknown semantics, copy relocations and object kinds other than
  the two above stay refused.
- The object base is a diagnostic choice, not a retail address layout.
