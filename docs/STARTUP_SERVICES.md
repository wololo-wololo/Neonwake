# Startup service providers and guest clock (#67)

This document covers three #67 slices: the scoped provider registry with
import preflight (`nw_exec::services`), the guest clock model
(`nw_kernel::clock`), and argument/result marshalling over the coordinator's
checked service access. None of them binds a relocation, dispatches a real
import or changes the execution coordinator. None closes #67 or #16.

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
| `Buffer { len, null, write }` | A guest range the provider copies itself in bounded chunks. It is checked whole but never staged. |
| `Ret` | `Void` or `Int { width, signed }`. |

`Width::truncate` and `Width::sign_extend` implement the integer rule. Pointer
arguments declare nullability explicitly. They decode as full 64-bit guest
addresses, never truncated: null for `Null::Allowed` means no buffer, and null
for `Null::Rejected` is a guest error, never an empty success.
`Len::Fixed(n)` needs `1 <= n <= 64 KiB`. `Len::Arg(i)` names an unsigned
integer argument that holds the byte length, checked against the same 64 KiB
cap at call time. The fixed lengths and string maxima of one signature must
total at most `MAX_COPY` (64 KiB), so every registered signature can be called.
`Buffer` lengths are capped by `MAX_UNSTAGED` (64 MiB) instead, per argument
and per signature, and do not count toward `MAX_COPY`.
A signature has at most 16 arguments. Arguments after the sixth are stack
slots. FP and aggregate arguments are not declared yet. They come with the #63
executor.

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

## Argument and result marshalling

`services::decode(&mut ServiceAccess, &Signature, &Request)` decodes one import
call, `Args::write` writes its outputs and `Ret::reply` builds the
`Reply::Return { rax, rdx }`. Every result is
`Marshalled<T> = Result<Result<T, Fault>, Error>`:

- `Ok(Err(Fault { arg, error }))` is a guest-visible argument failure. The
  provider chooses the guest error code, for example an EFAULT-like value, and
  answers with `respond`. `Fault::arg` is the argument index. `ArgError` is
  `Null`, `Fault` (unmapped, not permitted or wrapping), `TooLarge` (a length
  above 64 KiB, or 64 MiB for a `Buffer`, or a call above `MAX_COPY` staged or
  `MAX_UNSTAGED` unstaged bytes) or `Unterminated`.
- `Err(Error)` is never a guest code. A failed range check is a guest fault
  only for `OutOfBounds`, `Permission` or `Overflow`. Any other check error
  (busy, poisoned, stale, closed) is a host-side error, and so is any copy
  that fails after its range check passed.
- What the provider does with `Err` depends on the error. `Memory(Busy)` before
  any write of the call is contention. The session is still live, so the
  provider may retry: it answers with `block` and decodes again in a later
  sealed epoch. Every other error, and any error after a write landed (the
  session has already failed), is answered with `Coordinator::abort`. This is
  narrower than docs/EXECUTION_COORDINATOR.md, which lets a service turn a
  copy failure before any write into a guest error code. Marshalling never
  does that for contention, because busy memory is not a bad guest pointer.

**Decoding** runs three passes, each in argument order, and the first failure
wins: (1) raw slots and nulls, (2) lengths against the caps, before any guest
memory is touched, (3) memory. Arguments 1 to 6 come from `Request.args`.
Arguments 7 and up are read with one checked copy from `[rsp + 8 + 8k]`. An
unreadable stack slot is the host failure `Error::Stack`, not a guest code:
the caller broke the ABI, and a native callee would fault. `Int` arguments,
length arguments included, are truncated or sign-extended by `Width`. A zero
length touches no memory at any non-null address. Null is still rejected where
declared. Inputs are checked for read permission and then copied into one
staging buffer that is reserved once. Outputs and `Buffer` arguments are
checked whole during decoding, for write permission where they are written,
and are not copied. So a provider sees a bad destination before it has side
effects. `Args::output_len(i)` is the declared length of a non-null output and
`None` for a null one. `Args::buffer(i)` is the checked `(address, len)` of a
non-null `Buffer`.

**Strings** are read in chunks that start at 64 bytes, never past the
declared maximum. A chunk that reaches unmapped or unreadable memory is
halved until it is readable, and the next chunk is twice the last one read.
So a string that ends just before a hole succeeds at any mapping granularity,
and one that runs into the hole is a `Fault`. No NUL within the maximum is
`Unterminated`, never a prefix, even when a NUL follows just past it.

**Outputs** are all or nothing. `Args::write` takes one slice per output
argument, in argument order. A slice may be shorter than the declared length,
like a short read. Only that prefix is written, and the bytes after it stay
unchanged. A null output takes an empty slice. A wrong slot count, or a slice
longer than declared (any bytes for a null output), is a provider bug. It
returns `Error::Host` before any write. Before the first write, `write` checks
every output prefix and every writable `Buffer` again, because a write-back
after a wait must revalidate. A guest fault writes nothing. A copy that fails
after the checks is a host failure. Once one write has landed, the
coordinator's service access also ends the session with `Error::Host`.
Overlapping outputs are written in argument order.

**Unstaged buffers.** A provider copies a `Buffer` itself through
`ServiceAccess::read`/`write`, in chunks it bounds (for example `MAX_COPY`).
It writes a buffer only after `Args::write` has succeeded, even with no
staged outputs (`write(access, &[])`), so every destination is checked before
the first write. A buffer that is written only in part follows the same rule
as a short output: the guest sees the length the provider returns.

**Provider obligations.** Decoding finds bad arguments before side effects.
The write-time recheck can still fault after a provider acted, for example on
a write-back after a wait in a later epoch. Before it replies with the fault
code, the provider must undo every side effect that can be undone, for
example by closing a handle or descriptor it just created. A side effect that
cannot be undone, such as a mutex that is now held, must be specified per
service.

**Results.** `Ret::reply(value)` zero- or sign-extends a narrow result to 64
bits and sets RDX to zero. `Void` returns zero.

## Caps and costs

| Operation | Cost | Cap, checked first |
| --- | --- | --- |
| `Registry::new` | O(P log P) key comparisons of names up to 255 bytes, O(P) memory, two fallible allocations | P <= 4,096. Names are 1 to 255 bytes. Signatures are checked in O(A), A <= 16. |
| Provider lookup | O(log P) key comparisons: two range searches and one version search | none |
| `preflight` | O(I log P) for I report symbols, O(I) output memory with fallible growth | I <= 262,144, the #62 default symbol cap |
| NID check | O(1), 11 bytes | none |
| `decode` | O(A + B) for A arguments and B bytes staged, plus O(log M + k) per range check over M mappings with k mappings crossed. A `Buffer` costs one check, not a copy. | A <= 16. Each staged length <= 64 KiB. Inputs, outputs and string maxima <= 64 KiB per call. `Buffer` lengths <= 64 MiB per call. All caps are checked before guest memory is touched. |
| String of L bytes | At most 2L + 64 bytes copied and O(log max) checks, next to a hole included | max <= 4 KiB |
| `Args::write` | O(A + B): one check per output prefix and writable buffer, then one write per output | as above |
| Provider `Buffer` copy | O(len) in chunks the provider bounds, one O(log M + k) check per chunk copy | len <= 64 MiB |
| `Ret::reply` | O(1) | none |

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

Marshalling memory per call is one staging buffer of at most 64 KiB, reserved
once with a fallible allocation, plus fixed arrays of 16 entries. String
copies were counted on the model port, with a 4 KiB maximum. These are
counts, not timings:

| String length | Bytes read | Range checks |
| --- | --- | --- |
| 0 | 64 | 1 |
| 10 | 64 | 1 |
| 100 | 192 | 2 |
| 1,000 | 1,984 | 5 |
| 4,095 | 4,096 | 7 |

A 299-byte string that ends one byte before a hole takes 15 checks.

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

The marshalling slice adds one signature-decoding unit test, the copy-cap and
`Buffer` signature cases, and 15 tests in `crates/nw-exec/tests/marshal.rs`. Every
marshalling case is a real import call through quiesce, seal, service and
resume, or abort, over the model port. They cover:

- per-width truncation and sign extension of 16 arguments with garbage upper
  bits, in registers and stack slots
- result extension by width and signedness
- stack slots that end exactly at a hole, and unreadable or wrapping stack
  slots, which give `Error::Stack` and never a guest code
- strings: null (rejected and allowed), empty, exactly at the maximum and one
  past it, crossing two mappings, ending just before a hole and running into
  it, read-only and inaccessible mappings, unmapped and wrapping addresses
- copied bytes and checks that grow with the string length, not its maximum,
  and at most 20 checks next to a hole
- a 100-byte string with its NUL at byte 150, which is `Unterminated`
- length relations: truncated length arguments, zero length at unmapped
  addresses, null at zero length, a length of exactly 64 KiB, a full 64-bit
  length, the per-buffer and
  per-call caps before any memory check, holes, wrapping, and permissions
- all-or-nothing outputs: an invalid second output writes nothing and returns
  the guest code, a write-back is rechecked against a later address space,
  and success is verified in guest memory (a fabricated success fails)
- a 10-byte write into a 4,096-byte output, which leaves bytes 10 and up
  untouched, and a write-back recheck that covers only the prefix
- output shape mismatches (missing or extra slots, overlong slices, bytes for
  a null output), which give `Error::Host` with nothing written
- a 1 MiB `Buffer`, 16 times `MAX_COPY`, filled in `MAX_COPY` chunks; the
  per-argument and per-call 64 MiB caps at equality and one above; read and
  write permission; and the write-time recheck of a writable buffer
- host copy and check failures (busy, poisoned, stale, host), which abort and
  never reach the guest as a code, including a failure after the first write
  landed, which ends the session
- fault order: nulls first, then caps, then memory, in argument order

The marshalling test binary passed 100 consecutive runs in debug and 100 in
release, each run with a 60-second timeout. Twenty-seven isolated marshalling
mutations were each caught, and the restored sources were byte-identical
(SHA-256) and passed afterwards:

- unsigned truncation removed, sign extension replaced by truncation, result
  sign extension removed
- null accepted where rejected
- stack slots read at `rsp`, an unreadable stack slot reported as a guest
  fault
- the length cap removed, the length cap off by one (`>=`), the per-call
  copy cap removed, the unstaged cap removed, a `Buffer` counted as staged,
  the signature copy cap removed
- an unterminated string returned as a prefix, no shrinking before a hole,
  strings read at their full maximum, the next chunk doubled from the old
  chunk instead of the last read
- an input copy failure reported as a guest fault, busy classified as a guest
  fault
- output checks skipped during decoding, `Buffer` write permission ignored
  during decoding, the write recheck skipped, the `Buffer` recheck skipped in
  `write`, a short output rechecked at its full length
- writes skipped (fabricated success), the output shape unchecked, the shape
  checked only for non-null outputs, short outputs rejected

For the registry and clock slices, twenty isolated mutations were each caught by at least one test, and the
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
- Data-object imports, FP and aggregate arguments, a handler table indexed by
  `ProviderId`, waits and CPU-time accounting are later slices. Marshalling
  has no dispatcher yet. Its tests act as the provider.
- Marshalling copies only through `ServiceAccess`, so it was exercised only on
  the model port. The real #64 port must classify range errors the same way.
- A guest that changes an input after decoding is not seen: inputs are staged
  once, at decode time.
- `nw-loader`'s `test-fixtures` feature exposes authored synthetic builders to
  other crates' tests. It is a dev-dependency feature only.

## Decisions made, and why

- **An unreadable stack-argument slot is a host failure (`Error::Stack`) that
  ends the session, not a guest error code.** Decision: host failure — because
  a native callee would fault on the same read before it could return a code,
  and the SysV psABI gives the caller no error path for its own argument
  area. #63's port must report the read failure, never a guest code.
  Implemented: `decode` reads stack slots with one checked read and returns
  `Error::Stack`; test
  `unreadable_stack_slots_are_a_host_failure_never_a_guest_code`.
- **Only `OutOfBounds`, `Permission` and `Overflow` from a range check are
  guest faults; any other port error is a host failure.** Decision: these
  three — because they are the errors that describe the guest's own range
  (unmapped, not permitted, wrapping); every other error describes host
  state. #64's port must report bad guest ranges with exactly these errors.
  Implemented: `checked` in `services/marshal.rs`; test
  `host_check_failures_are_never_guest_faults`.
- **A zero-length buffer at a non-null address touches no memory and is
  accepted even when that address is unmapped; null is still rejected where
  declared.** Decision: accept — because no byte is read or written, so
  there is no guest range to fault on, while a declared non-null rule is about
  the pointer, not the bytes. Implemented: the
  `len > 0` guards in `decode` and `Args::write`; tests
  `length_relations_are_capped_and_checked_before_use` and
  `a_zero_length_output_at_a_hole_is_written_without_touching_memory`.
- **Outputs are checked at decode time and again before writing.** Decision:
  check twice; if the recheck fails after a provider side effect, the provider
  undoes what it can (see Provider obligations) and replies with the fault
  code — because guest memory can change between decode and write, and a
  fault code is what a native callee would return after a failed copy-out.
  Each wait service states the side effects it cannot undo, for example a
  mutex that is still held. Implemented: `Args::write` rechecks every
  destination before the first write; tests
  `outputs_are_rechecked_before_the_first_write`,
  `outputs_are_written_all_or_nothing`.
- **Large guest buffers use `Buffer`, checked whole and copied by the provider
  in bounded chunks, capped at 64 MiB per call; staged arguments stay capped
  at 64 KiB per call.** Decision: these caps — because staging copies into
  host memory, so it must stay small, while chunked copies keep host memory
  bounded for large guest I/O. Implemented: `MAX_UNSTAGED`, `MAX_COPY`; tests
  `unstaged_buffers_are_checked_whole_and_copied_in_chunks`,
  `length_relations_are_capped_and_checked_before_use`.
- **`Memory(Busy)` from decoding is contention, not a guest error.** Decision:
  never a guest code; the provider blocks and retries, or aborts — because
  Busy describes another owner holding the backing, not the guest's range.
  #63's driver retries in a later sealed epoch. Implemented: `checked` passes
  Busy through as a host error; test
  `host_copy_failures_abort_and_never_become_guest_codes`.

The zero-length write path was mutation-checked in this revision: removing the
write-time `len == 0` skip fails
`a_zero_length_output_at_a_hole_is_written_without_touching_memory`, and
removing each decode-time `len > 0` guard fails a test; sources restored
exactly.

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
