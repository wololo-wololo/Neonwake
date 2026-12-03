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

**Key.** `ProviderKey<'a>` is the #62 `Identity` without its private ranks:
module name, library name, NID, raw module version and raw library version.
Providers hold `ProviderKey<'static>`; preflight builds the same type borrowed
from the report, so there is one key type. Module and library names are 1 to 255
bytes. NIDs must pass nw-loader's `linkage::is_nid`: exactly 11 bytes of the
identity alphabet, the same check symbol decoding uses, so a provider cannot
declare a NID that no import could carry (`RegistryError::Nid`). Versions must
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

`Width::truncate` and `Width::sign_extend` implement the integer rule. Pointer
arguments declare nullability explicitly. The marshalling slice will decode them
as full 64-bit guest addresses, never truncated: null for `Null::Allowed` means
no buffer, and null for `Null::Rejected` is a guest error, never an empty
success. Argument decoding is not in this slice, because it has no caller yet.
`Len::Fixed(n)` needs `1 <= n <= 64 KiB`. `Len::Arg(i)` names an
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
symbol whose identity kind is neither `STT_FUNC` nor `STT_NOTYPE` gives `Kind`.
Some toolchains leave undefined function symbols untyped, so `STT_NOTYPE` imports
are accepted for function providers. Object, TLS and other kinds are rejected
until data-object imports have their own contract. The kind is read from the
decoded #62 identity. If anything is blocked,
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
| NID check | O(1), 11 bytes | none |

The import cap is compared with the report's exact symbol count before any
classification. These timings are from two runs of a throwaway, uncommitted
release-build harness on one development machine, where every import binds.
They are not a benchmark:

| Providers | Imports | Registry build (noise) | Preflight | Per import |
| --- | --- | --- | --- | --- |
| 64 | 4,096 | 10-16 us | 0.47 ms | 114 ns |
| 512 | 32,768 | 13-24 us | 7.4 ms | 224-226 ns |
| 4,096 | 262,144 | 144 us | 80-81 ms | 303-309 ns |

The registry build column is dominated by fixed overhead and timer noise. It is
not even monotonic between the two smaller sizes, so read it only as "well under
a millisecond". Per-import preflight time grows with log P and cache size, not
linearly with P.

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
monotonic time is exactly `tsc_hz` ticks. `ns_to_ticks` and `ticks_to_ns` both
floor and reject overflow. For example, one tick at 3 Hz is 333,333,333 ns. The
flooring is monotonic, and `ticks_to_ns(ns_to_ticks(x)) <= x`. Relative
deadlines use the kernel's `Services::deadline_after` directly. It rejects
overflow and never saturates, and an infinite guest timeout must reach the
kernel wait as `None`. `wall_deadline(wall_ns)` converts an absolute wall time
to a monotonic deadline once. Before a wall origin is set it is `NotStarted`,
never an implied zero offset. A wall time that has already passed becomes the
current instant. `rdtscp()` returns the `Tsc` reading and `TSC_AUX` (0) for a
translated `RDTSCP`; a translated `RDPID` returns the same `TSC_AUX`. Readings
take `&self`. Only the bootstrap mutates the start
mark and the wall offset. All clock operations are O(1).

## Evidence

All of the following were run on Windows: formatting check, all-target Clippy
with warnings denied (host and the `x86_64-unknown-linux-gnu` target), and
workspace debug and release tests. Linux tests were not run locally. The tests
are 12 registry/preflight tests, 2 of them end to end over real `LinkageReport`s,
and 7 clock tests. They cover:

- a missing required provider, trap and unsupported status
- duplicate keys
- module and library version mismatch
- weak trap binding and unresolved weak imports
- `STT_NOTYPE` acceptance and object/TLS rejection
- linkage-outcome passthrough
- NID validation
- output order and ids that are identical across 64 registration permutations
- name, signature, provider-count and import-count caps at equality and one above
- 32-bit truncation with garbage upper bits
- redacted diagnostics
- an authored importer and guest exporter (`ExactCandidate` skipped), with a weak,
  a defined, a required, an untyped, a missing and an object import, through
  the real container, sparse plan, #62 report and preflight path
- the clock domain table, process-start exclusion and `NotStarted` wall deadlines
- TSC and frequency agreement over 5 seconds, and flooring of inexact tick lengths
- conversion overflow at the boundaries
- wall changes that leave monotonic time and deadlines unchanged
- monotonic readings that never go backward and repeat exactly over 200 manual steps
- the real clock

Twenty isolated mutations were each caught by at least one test, and the
restored source passed afterwards. The mutations were:

- trap bound for a required import
- version mismatch reported as missing
- library version ignored
- duplicate accepted
- ambiguous treated as guest-supplied
- import cap off by one
- kind check removed
- `STT_NOTYPE` rejected
- truncation removed
- unresolved weak skipped
- adapter ignores definitions
- adapter ignores the identity kind
- NID not validated
- tick conversion wraps
- `ticks_to_ns` rounds up (`div_ceil`)
- process start not excluded
- `set_wall` advances the monotonic clock
- expired wall deadline not clamped to now
- unset wall offset treated as zero
- CPU time faked from monotonic time

The independent review found four of these surviving the first revision: the
adapter's definition and kind projections, the unset wall offset and `div_ceil`.
They are caught now. CI and contributor review are still required.

## Limits

- Every undefined symbol counts as an import, even one with `relocation_uses == 0`.
  The report does not show that relocation counts cover runtime lookup.
- Dependency (`DT_NEEDED`/module import) requirements are not checked against
  the registry. A missing symbol already blocks.
- Data-object imports, FP and aggregate arguments, argument decoding, handlers,
  marshalling, waits and CPU-time accounting are later slices.
- `nw-loader`'s `test-fixtures` feature exposes authored synthetic builders to
  other crates' tests. It is a dev-dependency feature only.

## Decisions made, and why

- **Weak imports with no provider are blocked, never bound to null.** Decision:
  block, with an explicit `DiagnosticTrap` as the only opt-in — because #62
  leaves weak policy unverified and a silent null binding would change guest
  control flow without evidence. A trap is not ELF null resolution: it gives
  the symbol a non-null address, so guest code that guards a call with
  `if (&sym)` takes the call path and stops at the trap, where an ELF null would
  skip it. That stop is visible, which is the fail-closed outcome. #65's weak
  policy may add null binding later as a per-import choice backed by evidence.
  Implemented: `classify` in `services/preflight.rs` binds a trap only for a
  weak import; tests `weak_imports_may_bind_a_trap_but_never_an_invented_null`
  and `real_report_binds_services_and_skips_guest_and_defined_symbols`.
- **Versions match exactly.** Decision: exact match — because no
  version-compatibility data exists, and a range would accept an unverified ABI.
  A range needs #65's version policy and evidence first. Implemented: the
  registry key includes both versions; test
  `versions_match_exactly_in_both_namespaces`.
- **Unreferenced undefined symbols are still required** (see Limits). Decision:
  required — because relocation counts do not show runtime lookup, so
  `relocation_uses == 0` does not prove a symbol is unused. Implemented:
  `preflight` never reads `relocation_uses`; test
  `real_report_blocks_missing_required_and_non_function_imports` asserts zero
  uses for both blocked imports, and
  `real_report_binds_services_and_skips_guest_and_defined_symbols` asserts zero
  uses for two imports that are still bound to implemented providers.
- **Absolute wall-clock waits are converted to a monotonic deadline once, at
  wait start; later `set_wall` calls do not move them.** Decision: convert once,
  rather than follow wall changes (POSIX) or reject absolute waits — because it
  keeps every deadline in the one monotonic domain the kernel waits on, needs no
  rescan of waiters on `set_wall`, and only the bootstrap sets the wall offset,
  so no startup wait can observe the difference. Rejecting would block guests
  that use absolute timed waits for no gain. Implemented:
  `GuestClock::wall_deadline`; test
  `wall_changes_never_move_monotonic_time_or_deadlines`.
- **The virtual TSC is read through #63's translator.** Decision: #63 translates
  `RDTSC`/`RDTSCP` into a `Tsc` read; native pass-through is not used — because
  the guest must see exactly `tsc_hz` ticks per monotonic second, which the host
  TSC does not guarantee. `RDTSCP` returns `TSC_AUX` = 0 in ECX — because the
  coordinator models no guest CPU placement, 0 is a valid CPU number, and the
  host value would expose host CPU layout and vary between runs. `RDPID`
  reads the same `TSC_AUX` MSR, so #63 must translate it to the same constant,
  never pass it through. Implemented: `clock::TSC_AUX` and
  `GuestClock::rdtscp` in `nw-kernel`; test
  `tsc_and_reported_frequency_agree_by_construction`. The translator's
  `RDTSC`/`RDTSCP`/`RDPID` lowering uses these; it lands with the #63 native
  import path.
- **Undefined `STT_NOTYPE` imports are treated as functions for provider
  binding.** Decision: function — because assemblers and linkers commonly emit
  undefined references as `STT_NOTYPE`, and a provider binding is a function
  entry. Object, TLS and other kinds still block, since they need data
  placement. Implemented: `STT_NOTYPE`/`STT_FUNC` check in `classify`; tests
  `guest_supplied_definitions_and_linkage_failures_are_not_service_bindings`
  and `real_report_binds_services_and_skips_guest_and_defined_symbols`.

The new code of this revision was mutation-checked and restored exactly:
`TSC_AUX` 1, `rdtscp` reading monotonic nanoseconds instead of ticks, and
preflight skipping unreferenced imports each failed a test. The earlier
decisions are covered by the mutation list in Evidence.
