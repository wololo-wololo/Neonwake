# Checked dependency coverage (#128)

This implements the contract in [the plan](DEPENDENCY_COVERAGE_PLAN.md) for the
non-executing diagnostic linker. It decides which dependency declarations an
explicit, implemented service catalog may stand in for, refuses mixed claims, and
reports aggregate counts. It does not qualify any provider family, prove a console
ABI mapping or authorize execution. All fixtures are authored and synthetic.

## Implemented contract

`nw_exec::services::catalog::Catalog::new` takes three separate dependency
declarations besides its registry and handler table:

- `Coverage { module, version }`: console module coverage. It admits only a
  newer-family `ModuleImport` with exactly these name bytes and this raw version.
  Each entry needs at least one implemented provider in that exact module/version
  scope. It never admits a `DT_NEEDED`, even with identical bytes.
- `ElfCoverage { soname, modules }`: ELF coverage. It admits only a `DT_NEEDED`
  whose bytes equal `soname`. Every associated module/version must itself be
  declared `Coverage`. An empty association, an undeclared association, a
  repeated association in one entry or a duplicate SONAME refuses construction
  with `Identity`. It never admits a `ModuleImport`, even with identical bytes.
  The association is checked for consistency only; the public code never infers
  it from names, suffixes, filenames or symbols.
- `GuestNeeded { soname, module, version }`: a `DT_NEEDED` satisfied by a supplied
  guest module that declares no `DT_SONAME`. For one report, it admits a
  `DT_NEEDED` record with exactly `soname` only when the declaring module itself
  has a newer-family `ModuleImport` of exactly `module`/`version` whose outcome is
  `ExactCandidate`, and that single candidate's module declares no `DT_SONAME`.
  An exact outcome already means exactly one supplied module exports that
  identity. Every other case, including no import, an import from another module,
  another version, an ambiguous export or a SONAME on the exporter, is not
  supplied and remains `MissingDependency`. Original-filename records are never
  consulted. Construction refuses with `Conflict` when the SONAME is also ELF
  coverage or the module identity is also catalog `Coverage` (both would claim
  one dependency), and with `Identity` for a duplicate or empty name. Two
  SONAMEs may name one identity; each still needs its own `DT_NEEDED` record.

Names are 1 to 255 bytes (`MAX_NAME`). Each list holds at most `MAX_PROVIDERS`
(4,096) entries, and all ELF associations together at most 4,096. Counts are
checked before the workspace charge, and the charge before any allocation.

### Mixed claims

`Resolver::check_guests` runs on the linkage report before TLS preparation and
before any guest storage exists. Beside the existing symbol conflict, it refuses
with `Conflict` when the catalog claims (by module coverage, ELF coverage or a
guest-needed SONAME) any dependency declaration whose outcome shows the supplied
guest set also provides it: `ExactCandidate`, `AmbiguousCandidates` or
`VersionMismatch`. It also refuses with `Conflict` when a supplied module
provides a name the catalog claims, even if nothing imports it: a newer-family
module export whose exact module/version is catalog `Coverage` (so ELF coverage
associated with that module cannot stand in for a guest export either), or a
`DT_SONAME` that ELF coverage or a guest-needed entry names. This mirrors the
construction refusal of `Coverage` beside a guest-needed identity. A catalog entry
can therefore never be silently ignored because a guest candidate won first, and
coverage is never a fallback for an ambiguous or other-version guest. Wrong
versions, ambiguity, partial service families and unsupported identity families
refuse exactly as before. Coverage admits only the declaration; every imported
symbol must still bind to an implemented, signature-exact provider or a unique
guest definition.

### Resolver interface

The `nw_loader` `services::Resolver` trait gained a lifetime-bound associated
type `Guests<'r>`. `check_guests(&'r self, &'r report) -> Result<Guests<'r>, Error>`
computes per-report facts once. The link gate then calls
`supplies(&guests, &report, dependency_index)` for each `MissingProvider`
dependency. `supplies` answers `false` for any other outcome or index. The
catalog's `GuestFacts<'r>` borrow the report and catalog that produced them, so
they cannot outlive either (a compile-fail example checks this). Its `supplies`
also ignores facts from another live report, compared by pointer identity, and
from another catalog, compared by generation, even one with identical content.
`NoServices` uses `()` and supplies nothing. This design replaces a per-call
module scan (quadratic in duplicated `DT_NEEDED` records) with one linear pass.

`services::summarize(&report, &resolver, &guests)` counts, with the gate's
dependency rule and strict service binding's rule: `MissingProvider` dependency
records not supplied; undefined non-null symbol requirements with neither an exact
guest candidate nor a resolver provider; and requirements the resolver binds.

## Private manifest

`nw_exec::services::manifest::parse(text: &'static [u8], workspace)` builds a
`Catalog` through the constructor above, so status, signature, complete-family
and coverage checks still apply. The manifest selects existing implemented
services by name and never contains behavior. Real provider identities are
private evidence and belong only in an ignored local manifest, never in the
repository. Catalog keys are `'static`; `startup-check` leaks its one bounded
manifest buffer for the short-lived worker process's lifetime.

### Syntax

ASCII text. Lines end with LF; one CR immediately before LF is removed, and a CR
anywhere else, including at the end of a final line without LF, refuses. Fields
are separated by runs of spaces or tabs, and leading or trailing blanks are
ignored. A line is blank, a whole-line comment whose first field starts with `#`,
or one directive:

```text
service <Service> <module> <module-version> <library> <library-version> <nid>
object <Object> <module> <module-version> <library> <library-version> <nid>
module <module> <version>
elf <soname> <module> <version> [<module> <version> ...]
guest-needed <soname> <module> <version>
```

- `<Service>` is a stable repository name from `Service::name`, which is the
  variant name: `FileOpen`, `FileClose`, `FileRead`, `FilePread`, `FileSeek`,
  `FileStat`, `PathStat`, `EventCreate`, `EventSignal`, `EventWait`,
  `EventClose`, `MutexCreate`, `MutexLock`, `MutexTrylock`, `MutexUnlock`,
  `MutexClose`, `ThreadCreate`, `ThreadExit`, `ThreadJoin`, `ThreadDetach`,
  `ThreadSelf`, `KeyCreate`, `KeyDelete`, `KeySetValue`, `KeyGetValue`,
  `ErrnoLocation`, `PosixClockGettime`, `StaticTlsGetAddr`, `CxaExitRegister`,
  `CxaExitFinalize`, `PosixOpen`, `PosixClose`, `PosixRead`, `PosixPread`,
  `PosixLseek`, `ThreadExitHookSet`, `SystemModuleLoad`, `SystemModuleUnload`,
  `ImageLoadStart`, `ImageStopUnload`, `UserInitialize`, `UserInitial`,
  `UserList`, `InputInitialize`, `InputOpen`, `InputClose`, `InputRead`,
  `AudioOutOpen`, `AudioOutOutput`, `AudioOutClose`, the memory family
  ([direct memory](DIRECT_MEMORY.md)): `DirectAllocate`, `DirectAllocateMain`,
  `DirectRelease`, `DirectSize`, `VirtualReserve`, `DirectMap`,
  `DirectMapTyped`, `FlexibleMap`, `FlexibleMapNamed`, `MemoryUnmap`,
  `MemoryProtect`, `MemoryTypeProtect`, `VirtualQuery`, the process parameter
  getter `ProcessParameters`, the 20 offline
  network services ([offline network services](NETWORK_SERVICES.md#services),
  `Service::NETWORK`), the save-data memory family
  ([content and save services](CONTENT_SAVE_SERVICES.md#services),
  `Service::SAVE_DATA`: `SaveDataInitialize`, `SaveDataTerminate`,
  `SaveDataMemorySetup`, `SaveDataMemoryGet`, `SaveDataMemorySet`), and the 15
  support services ([support imports](SUPPORT_IMPORTS.md#services),
  `Service::SUPPORT`). Matching is exact and case-sensitive.
- `<Object>` is `StackGuard` or `ProcessName`, a catalog-owned
  [runtime data object](RUNTIME_DATA_IMPORTS.md). Objects need explicit initial
  values from `manifest::parse_with(text, workspace, values)`; plain `parse`
  supplies none, so an object directive then refuses as a catalog error. Object
  and service directives share the entry limit and one duplicate-key space.
- Versions are `0x` followed by one to four hexadecimal digits (`0x102`).
- A NID is exactly 11 identity-alphabet bytes (`is_nid`).
- Names are 1 to 255 printable non-blank bytes. Any other byte, including
  non-ASCII UTF-8, NUL or a CR inside a line, refuses the line.

An authored example with synthetic names:

```text
# files family in one exact scope
service FileOpen module 0x102 library 0x7 ABCDEFGHIJK
service FileClose module 0x102 library 0x7 BCDEFGHIJKL
service FileRead module 0x102 library 0x7 CDEFGHIJKLM
service FilePread module 0x102 library 0x7 DEFGHIJKLMN
service FileSeek module 0x102 library 0x7 EFGHIJKLMNO
service FileStat module 0x102 library 0x7 FGHIJKLMNOP
service PathStat module 0x102 library 0x7 GHIJKLMNOPQ
module module 0x102
elf libmodule.so module 0x102
guest-needed libcompanion.so companion 0x1
```

Refusals are `ManifestError::Line { line, refusal }` with a 1-based line number
(0 for the byte cap) and one of `Encoding`, `Directive`, `Arity`, `Service`,
`Name`, `Version`, `Nid`, `Duplicate` or `Limit`; or `ManifestError::Catalog`
with the constructor's typed error. Neither carries manifest bytes. A duplicate
service key, module coverage, ELF SONAME, guest-needed SONAME or association
within one ELF entry refuses at the earliest line that repeats an earlier one.
Inline comments are not supported; trailing fields are an arity error.

Limits: at most 1 MiB (`MAX_MANIFEST_BYTES`, checked first), 65,536 lines,
4,096 entries per directive and 4,096 ELF associations. Line, entry and
association caps are checked by an allocation-free counting pass before any
entry storage is reserved. An empty or comment-only manifest is a valid empty
catalog that supplies nothing.

## Startup check

`neonwake startup-check --providers <manifest> <main> [companions...]` is
described in [the startup attempt](STARTUP_ATTEMPT.md). The worker reads and
parses the manifest before any module input, links with the catalog and a
diagnostic service-entry base, and reports aggregate counts only: dependency
records missing before and after coverage, unresolved undefined symbol
requirements after guest and catalog lookup, catalog-bound symbol requirements,
raw attributes and unresolved weak records, plus the independently evaluated
[attribute and weak gates](ATTRIBUTE_WEAK_POLICY.md). Running it with manifests that add
one family at a time gives a per-family trend without publishing identities.

## Costs

For P providers, C module coverages, E ELF coverages with A associations,
G guest-needed entries, D dependency records, S symbols and B manifest bytes,
with every name comparison bounded by 255 bytes:

| Operation | Time | Memory |
| --- | --- | --- |
| `Catalog::new` | O(P log P + C log P + E log E + A log(A + C) + G log(G + C + E)) | O(P + C + E + A + G), charged before allocation |
| `check_guests` | O(S log P + N log(C + E + G)) for N >= D declaration records (N <= 16,384) | O(G) facts, inside the charge |
| `supplies` | O(log C), or O(log E + log G) | none |
| link dependency gate | O(D) `supplies` calls | none |
| `summarize` | O(D log(C + E + G) + S log P) | none |
| `manifest::parse` | O(B + N log N) for N entries | O(N + A) |

The manifest is scanned twice; the second scan parses. Duplicate detection sorts
in place. `startup-check` adds one bounded manifest read, one `check_guests` and
one `summarize` pass over its diagnostic report; the existing factor-of-two
preflight rebuild is unchanged. Facts use one 64-bit importer mask per distinct
guest-needed identity, which is valid because the sparse plan admits at most 64
modules; a larger module index refuses with `Limit` rather than aliasing.

Release measurements of `manifest::parse` with one singleton clock family and its
coverage per module scope, Windows x64 on the development machine:

| Scopes | Bytes | Charged catalog workspace | Elapsed |
| ---: | ---: | ---: | ---: |
| 64 | 4,652 | 7,744 | 137 µs |
| 512 | 38,180 | 61,952 | 313 µs |
| 4,096 | 313,172 | 495,616 | 2,489 µs |

Workspace is accounted capacity, not RSS. Timings are informative only.

## Validation

Authored tests cover both namespace directions with identical name bytes, exact
bytes and versions, guest/catalog conflicts for exact, ambiguous and other-version
module and ELF claims, unimported guest exports and SONAMEs that the catalog
claims, ambiguity without fallback, partial families, every ELF and guest-needed
construction refusal, the SONAME-less rule and each of its refusal conditions,
facts from another report, plan or catalog, summary counts, a loader gate probe
that proves resolver refusals occur with no storage phase, the manifest
accept/reject table with line numbers and limits, and `startup-check` with and
without a manifest. Compiled mutations of each new rule are caught; see the pull
request.

## What is not proven

- No real provider family is qualified. Binding a real identity to an existing
  service still needs that family's ABI evidence (#130-#141).
- A successful strict diagnostic link for the target profile also needs the
  [attribute and weak policy](ATTRIBUTE_WEAK_POLICY.md) (#129); coverage does not
  interpret either.
- The relation between a SONAME and a module is the private manifest's claim with
  its own evidence. The structural pairing observed in the inputs is a lead, not
  a format contract, and the code does not infer it.
- The service base is an explicit diagnostic choice inside the unused first
  4 GiB slot, not a proven retail address. Service entries are reserved guest
  identities, not executable thunks.
- The fourth inventoried input's requiredness remains an open question.
