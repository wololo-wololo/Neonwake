# Startup service providers and guest clock (#67)

This document covers two non-executing #67 slices: the scoped provider registry
with import preflight (`nw_exec::services`), and the guest clock model
(`nw_kernel::clock`). Neither slice runs a service, writes guest memory, binds a
relocation or changes the execution coordinator. Neither closes #67 or #16.

## Provider registry

A `Provider` is immutable metadata: a `ProviderKey`, a declared `Signature` and a
`Status`. `Registry::new` sorts providers by key and returns `ProviderId` indexes
into that table. A provider is never a host function pointer. A later
marshalling slice will add a dense handler table indexed by `ProviderId`.

**Key.** The key is the #62 `Identity` without its private ranks: module name,
library name, NID, raw module version and raw library version. Versions must
match exactly. No version-range or compatibility policy is implied. Keys with
the same names and NID at different versions are distinct providers. An
identical key registered twice is rejected as `Duplicate(first, second)` with
the input indexes. Registration order never changes ids, lookups or output.

**Status.** `Implemented` providers bind. `DiagnosticTrap` providers bind only
weak imports, and calling one must stop with a diagnostic, never return a value.
`Unsupported` providers never bind. This keeps the distinction between real and
stub providers without a success stub.

**Signature.** Arguments are System V integer-class slots:

| Kind | Rule |
| --- | --- |
| `Int { width, signed }` | Widths 8/16/32/64. Bits above the width are undefined in System V, so they are truncated, or sign-extended for signed values. They are never validated or rejected. |
| `In { len, null }` | A guest pointer to bytes the provider reads. |
| `Out { len, null }` | A guest pointer the provider writes, all or nothing. |
| `Str { max, null }` | A NUL-terminated guest string of at most `max` bytes, terminator included. |
| `Ret` | `Void` or `Int { width, signed }`. |

Pointers are full 64-bit guest addresses (`GuestVa`) and are never truncated.
Null handling is explicit per argument: `Null::Allowed` decodes to `None`, and
`Null::Rejected` decodes to `ArgError::Null`, which is a guest error and never an
empty success. `Len::Fixed(n)` needs `1 <= n <= 64 KiB`. `Len::Arg(i)` names an
unsigned integer argument that holds the byte length. The marshalling slice must
check that value against the same 64 KiB cap at call time. A signature has at
most 16 arguments. Arguments after the sixth are stack slots, and declaring them
does not mean they can run yet. FP and aggregate arguments are not declared yet.
They come with the #63 executor.

## Import preflight

`preflight(&Registry, &LinkageReport)` reuses the #62 report. It does not parse
anything again. For each entry of `report.symbols()`:

| Report entry | Preflight result |
| --- | --- |
| Defined symbol, null symbol, `ExactCandidate` | Not a service import. A guest module supplies it. |
| `MissingProvider` (global import) | Required. It binds to an `Implemented` provider, otherwise it is blocked. |
| `UnresolvedWeakPolicy` (weak import) | Optional. It binds to an `Implemented` or `DiagnosticTrap` provider, otherwise it is blocked as `UnresolvedWeak`. |
| Any other outcome on an undefined symbol | Blocked as `Linkage(outcome)`, because a provider cannot fix it. |

When a lookup misses, the reason is `Missing` if no provider has the names and
NID, and `VersionMismatch` if one does at another version. A trap provider for a
required import gives `Trap`. An `Unsupported` provider gives `Unsupported`. A
symbol that is not a function (`STT_FUNC`) gives `Kind`. If anything is blocked,
the result is `Err(PreflightError::Blocked(list))`. The list holds every blocked
import, ascending by requirement index, and no partial bindings are returned. On
success the result holds the bindings, ascending by requirement index. A
binding's position is its dense import id for O(1) dispatch later. Diagnostics
contain only indexes and reason enums, never guest names.

## Caps and costs

| Operation | Cost | Cap, checked first |
| --- | --- | --- |
| `Registry::new` | O(P log P) key comparisons of names up to 255 bytes, O(P) memory, two fallible allocations | P <= 4,096. Names are 1 to 255 bytes. Signatures are checked in O(A), A <= 16. |
| Provider lookup | O(log P) key comparisons: two range searches and one version search | none |
| `preflight` | O(I log P) for I report symbols, O(I) output memory with fallible growth | I <= 262,144, the #62 default symbol cap |
| `Arg::decode` | O(1) | none |

The import cap is compared with the report's exact symbol count before any
classification. Measured in a release build on one development machine, with
one throwaway timing run that is not committed. Every import binds:

| Providers | Imports | Registry build | Preflight | Per import |
| --- | --- | --- | --- | --- |
| 64 | 4,096 | 20.5 us | 1.03 ms | 252 ns |
| 512 | 32,768 | 22.1 us | 12.1 ms | 368 ns |
| 4,096 | 262,144 | 235.8 us | 134.9 ms | 514 ns |

Per-import time grows with log P and cache size, not linearly with P.

## Guest clock

`GuestClock::new(services, tsc_hz)` derives every domain from
`Services::now()`. It reuses the kernel's real (`Instant`) or manual clock and
the kernel deadline functions. It has no clock of its own.

| Domain | Definition | Unset/unsupported |
| --- | --- | --- |
| `Monotonic` | `Services::now()` in nanoseconds. All deadlines are in this domain. | It is `Overflow` once it passes u64 nanoseconds (584 years). |
| `ProcessElapsed` | Monotonic minus the mark taken by `mark_process_start` at the first guest entry, so it excludes loader work. | `NotStarted` before the mark. A second mark is `AlreadyExists`. |
| `Wall` | Monotonic plus an offset in nanoseconds since the Unix epoch. `set_wall` changes only the offset. | `NotStarted` until the bootstrap supplies it. It is never a fabricated epoch. |
| `ThreadCpu`, `ProcessCpu` | Not available. nw-kernel has no per-thread running-time accounting. | Always `UnsupportedService`. They are never approximated with elapsed time. |
| `Tsc` | `floor(monotonic_ns * tsc_hz / 1e9)` in u128 | `Overflow` when it is not representable. |

`tsc_frequency()` returns the same `tsc_hz` (a `NonZeroU64`), so one second of
monotonic time is exactly `tsc_hz` ticks. The flooring conversion is monotonic,
and `ticks_to_ns(ns_to_ticks(x)) <= x`. `ns_to_ticks`, `ticks_to_ns` and
`us_to_ns` reject overflow, and `ns_to_us` floors. `deadline_after` rejects
overflow and never saturates. An infinite guest timeout must reach the kernel
wait as `None`. `wall_deadline(wall_ns)` converts an absolute wall time to a
monotonic deadline once. A wall time that has already passed becomes the
current instant. Readings take `&self`. Only the bootstrap mutates the start
mark and the wall offset. All clock operations are O(1).

## Evidence

All of the following were run on Windows: formatting check, all-target Clippy
with warnings denied (host and the `x86_64-unknown-linux-gnu` target), and
workspace debug and release tests. The tests were 10 registry/preflight tests
and 7 clock tests. They cover:

- a missing required provider, trap and unsupported status
- duplicate keys
- module and library version mismatch
- weak trap binding and unresolved weak imports
- non-function and linkage-outcome passthrough
- output order and ids that are identical across 64 registration permutations
- name, signature, provider-count and import-count caps at equality and one above
- 32-bit truncation with garbage upper bits, and pointer nullability
- redacted diagnostics
- the clock domain table and process-start exclusion
- TSC and frequency agreement over 5 seconds
- conversion overflow at the boundaries
- wall changes that leave monotonic time and deadlines unchanged
- monotonic readings that never go backward and repeat exactly over 200 manual steps
- the real clock

Fifteen isolated mutations were each caught by at least one test, and the
restored source passed afterwards. The mutations were:

- trap bound for a required import
- version mismatch reported as missing
- library version ignored
- duplicate accepted
- ambiguous treated as guest-supplied
- import cap off by one
- kind check removed
- truncation removed
- unresolved weak skipped
- tick conversion wraps
- process start not excluded
- wall offset added to monotonic deadlines
- expired wall deadline not clamped to now
- CPU time faked from monotonic time
- microsecond conversion wraps

CI and an independent review are still required.

## Limits

- `preflight` has no end-to-end test with a real `LinkageReport`. The report can
  only be built from an authored container, and that builder exists only in
  nw-loader's private tests. The adapter is a field-by-field projection. The
  classification it feeds is tested directly.
- Every undefined symbol counts as an import, even one with `relocation_uses == 0`.
  The report does not show that relocation counts cover runtime lookup.
- Dependency (`DT_NEEDED`/module import) requirements are not checked against
  the registry. A missing symbol already blocks.
- Data-object imports, FP and aggregate arguments, handlers, marshalling, waits
  and CPU-time accounting are later slices.

## Decisions needing wololo's agreement

- **[WOLOLO/#65]** Weak imports with no provider are blocked and never bound to
  null. ELF would resolve them to zero, but #62 leaves weak policy unverified. A
  provider author can register a `DiagnosticTrap` to allow one explicitly.
- **[WOLOLO/#65]** Versions match exactly. A compatibility range needs #65's
  version policy first.
- **[WOLOLO/#65]** Unreferenced undefined symbols are still required (see Limits).
- **[WOLOLO]** Absolute wall-clock waits are converted to a monotonic deadline
  once, at wait start, and later `set_wall` calls do not move them. POSIX
  realtime waits would follow the change. The alternative is to reject absolute
  wall waits in v1.
- **[WOLOLO/#63]** The virtual TSC assumes #63 translates `RDTSC`/`RDTSCP` into a
  `Tsc` read. Native pass-through needs an invariant host TSC reported as
  `tsc_hz`. The `TSC_AUX` value is still open.
- **[WOLOLO]** Should nw-loader expose its authored container builder behind a
  test feature so that other crates can test against real reports?
