# Support imports (#139)

This adds the first qualified providers for the support imports of the target
title that no other launch family owns (`nw_exec::services::support`). The
research, the classification of every residual row and the deferred families
are in [the plan](SUPPORT_IMPORTS_PLAN.md). All tests are authored, with
synthetic keys.

These providers do **not** show that the target title starts or reaches its
first interactive screen. A bound import is only an admitted, qualified
service. Whether the title's calls take the qualified paths is L2/L4 evidence.

## Rules

- Every provider reads and writes canonical guest memory through the sealed
  epoch's `ServiceAccess`. Its effects are ordinary guest writes, with the
  ownership and content versions of any other service. No host pointer reaches
  the guest.
- A guest pointer that a native implementation would dereference and that
  cannot be accessed ends the session with the memory error, as a native fault
  would. It is never answered with a code.
- A provider that writes finishes all of its reads, then checks its whole
  destination, then writes, so an inaccessible pointer never leaves a partial
  result. Any failure after the first write (for example contention that the
  check cannot exclude) ends the session as a host failure.
- Scans read forward in page-bounded chunks. A chunk that cannot be read whole
  is reread byte by byte, so no byte past the one a native scan stops at
  decides the outcome.
- A copy of at most 64 KiB reads its entire source before writing. Larger
  copies inspect the frozen canonical ranges before choosing a direction.
  Disjoint backing ranges copy forward, contiguous aliases use backing
  offsets, and an alias-free union of overlapping guest ranges uses guest
  address order. Other complex canonical overlaps stop before writing.
- A path whose result the public sources do not agree on stops the session
  with `UnsupportedProfile` (first-stop refusal). No code is guessed for it.
- No provider blocks, waits for time or holds a wait token. Each call answers
  in the epoch it is made in.

## Services

`Service::SUPPORT` lists 15 abstract services, kept apart from the core,
network and save-data service lists, so their indices stay unchanged.
The manifest selects them by name like any other service (`Service::each()`
covers all four lists). Binding a console identity to one is the private
manifest's decision. None of them shares state, so each is its own
single-service catalog family. A compile-time assertion keeps the service
count within the two-word family mask.

| Family | Service | Signature | Behaviour |
| --- | --- | --- | --- |
| C runtime | `MemCopy` | `(dst, src, n) -> dst` | `memcpy`, copied as `memmove` |
| | `MemFill` | `(dst, byte, n) -> dst` | `memset` with the low byte |
| | `StrLength` | `(s) -> length` | `strlen` |
| | `StrCompare` | `(a, b) -> sign` | `strcmp` |
| | `StrCompareBounded` | `(a, b, n) -> sign` | `strncmp` |
| | `StrCopyBounded` | `(dst, src, n) -> dst` | `strncpy`, padded with NUL to `n` |
| | `StrAppendBounded` | `(dst, src, n) -> dst` | `strncat`, always terminated |
| | `StrFind` | `(haystack, needle) -> match or 0` | `strstr` |
| | `StrToUnsignedLong` | `(s, end, base) -> value` | `strtoul` in the "C" locale |
| C++ runtime | `PureVirtualCall` | `() -> never` | ends the session |
| Random | `RandomBytes` | `(buf, size) -> status` | fills `size <= 64` bytes |
| Real-time clock | `RtcCurrentTick` | `(out) -> status` | current tick |
| | `RtcCurrentClock` | `(out, zone minutes) -> status` | current date at an explicit offset |
| | `RtcDateToUnix` | `(date, out) -> status` | date record to Unix seconds |
| | `RtcUnixToDate` | `(date, seconds) -> status` | Unix seconds to a date record |

## Behaviour

### C runtime

The string primitives follow ISO C11 7.24 and 7.22.1.4.

- Comparisons return the difference of the first differing bytes, compared as
  unsigned bytes. Only the sign is specified, and callers may rely only on it.
- `StrCopyBounded` reads the source up to `n` bytes, checks all `n` destination
  bytes, then copies and pads. `StrAppendBounded` finds the destination's end,
  reads at most `n` source bytes, checks the appended bytes and the terminator,
  then writes them. With `n` = 0 it touches neither string, as FreeBSD's
  `strncat` does.
- `StrFind` is Knuth-Morris-Pratt over the streamed haystack. An empty needle
  returns the haystack. A needle longer than `MAX_NEEDLE` (64 KiB) stops the
  session instead of growing host memory with guest input.
- `StrToUnsignedLong` skips C-locale white space, accepts one sign, and accepts
  a `0x`/`0X` prefix only before a hexadecimal digit (otherwise the subject is
  `0`). Base 0 detects the radix; bases 2 to 36 are accepted. A negative
  subject is negated in unsigned arithmetic. On overflow it returns `u64::MAX`
  and writes `ERANGE` (34) into the calling thread's errno word, the word that
  `ErrnoLocation` returns. Success leaves errno untouched. Without a subject,
  the end pointer receives the original string. Any other base stops the
  session, because its console result is not verified.
- Overlapping arguments, which ISO C leaves undefined, are not refused. The
  copies take the `memmove` direction.

### C++ pure-virtual handler

The Itanium C++ ABI handler never returns. `PureVirtualCall` ends the session
with the new `Error::PureVirtualCall` (code `pure-virtual-call`) before any
argument is decoded.

### Random bytes

The bytes come from an entropy source installed explicitly on the dispatcher
(`Dispatcher::install_entropy`, once). Without one, the call stops the session;
it never answers with invented bytes. The sources agree on a non-null buffer
of at most 64 bytes, answered with 0. A size of 0 answers 0 without drawing
entropy. A null buffer and an oversized request have conflicting codes in the
sources, so they stop the session. A source that fails ends the session with a
host failure. No production entropy source is wired into a startup path yet.

### Real-time clock

- A tick is microseconds since 0001-01-01 00:00:00 UTC in the proleptic
  Gregorian calendar. The Unix epoch is tick 62,135,596,800,000,000. The last
  representable tick is the end of year 9999.
- The date record is 16 bytes: six little-endian `u16` fields (year, month,
  day, hour, minute, second) and a `u32` microsecond field at offset 12.
- The current time is the session's explicit `GuestClock` wall domain (an
  explicit offset on the session's monotonic clock). A wall clock that was
  never set stops the session; the host wall clock and time zone are never
  read. Ticks past year 9999 would stop the session too, but a 64-bit
  nanosecond wall time cannot reach them.
- `RtcCurrentClock` adds the explicit offset in minutes. Local-time and
  daylight-saving rules are not applied, because time-zone conversion belongs
  to the kernel clock scope.
- `RtcDateToUnix` answers `0x80B50002` for a null date or output, then
  validates year 1..=9999 (`0x80B50008`), month (`0x80B50009`), day of that
  month (`0x80B5000A`), hour (`0x80B5000B`), minute (`0x80B5000C`), second
  (`0x80B5000D`) and microsecond (`0x80B5000E`) in that order. Fractions of a
  second are truncated.
- Paths with conflicting or unverified results stop the session: a null
  output for the current-time queries, a date before 1970, a negative Unix
  time, a Unix time of 2^32 seconds or more, and a null date for
  `RtcUnixToDate`.

## Sources

Behaviour was graded on agreement between independent sources. No code was
copied.

- ISO C11 and FreeBSD libc manual pages for the string primitives and
  `ERANGE`;
- the Itanium C++ ABI for the pure-virtual handler;
- shadPS4 (GPL-2.0-or-later) and fpPS4 (LGPL-2.1) for the random and clock
  libraries of this console generation;
- PPSSPP (GPL-2.0-or-later) and Vita3K (GPL-2.0), whose earlier
  console clock libraries share the tick epoch, record layout and codes.

Where they disagree, the path is refused, as listed above.

## startup-check

The worker record is now the 120-byte `NWSTART4`
([STARTUP_ATTEMPT.md](STARTUP_ATTEMPT.md)). It adds
`support_bound_symbol_requirements`: the catalog-bound symbol requirements
whose provider is a `Service::SUPPORT` service. They are counted by the link's
own binding rules (`services::summarize_classified`), so the count never
exceeds `catalog_bound_symbol_requirements`. It is 0 without providers. A
`NWSTART3` record is refused.

## Costs

For a call over n guest bytes (h haystack and m needle bytes for `StrFind`):

- `MemCopy`, `MemFill`, `StrCopyBounded`: O(n) byte work,
  O(min(n, 64 KiB)) payload memory, at most one guest read and write per
  chunk. Larger copies also check the existing frozen address table, with
  M mappings and S spans touched by the two ranges. The two-single-mapping
  case takes O(log M) time and needs no metadata allocation. Split ranges
  take O(log M + S log S) time and O(S) metadata at worst. The port caps the
  frozen mapping count before enumerating it.
- `StrLength`, `StrCompare(Bounded)`, `StrAppendBounded`,
  `StrToUnsignedLong`: O(n) time, one 4 KiB buffer, one guest read per page
  (two accesses per byte where a page is only partly accessible).
- `StrFind`: O(h + m) time and O(m) memory with m <= 64 KiB: the pattern
  plus one `usize` per byte, at most 576 KiB. No input is quadratic.
- `RandomBytes` and the clock services: O(1). The date conversion is a binary
  search over at most 10,000 years, O(log 10,000). At most one 16-byte guest
  read and one guest write of at most 64 bytes.
- Catalog validation keeps its existing bounds; the family checks cost
  O(|ALL| + |NETWORK| + |SUPPORT|) per family. `summarize_classified` adds one
  resolver lookup and one classification per unresolved symbol, O(S) for S
  symbols.

The guest controls n, as with a native call. The host cost per byte is a
bounded constant, and guest-dependent host allocations are capped (64 KiB
copy chunk, bounded frozen mapping metadata, and 576 KiB for the needle
and its table).

## Validation

Authored tests in `services/support_tests.rs` run real participant threads
over the model-port coordinator:

- exact bytes written by every copy, fill and string service, against
  independent oracles (slice search, a separate `strtoul`, generated inputs);
- a fault on any source or destination writes nothing, including faults past
  the first 64 KiB chunk, and errno stays untouched when the end pointer
  faults;
- overlapping copies larger than a chunk match `memmove` in both directions,
  including disjoint guest aliases on overlapping backing bytes. A small
  swap through split aliases succeeds, and a larger swap is refused without
  changing the backing.
- scans that end at the last mapped byte succeed, also in a mapping shorter
  than a page;
- the needle cap, unsupported bases and every refused random and clock path
  stop the session;
- 20,000 generated ticks against an independent civil-date formula, field
  validation order, and round trips between dates and Unix time;
- entropy is drawn only from the installed source, and never for size 0;
- each service binds alone and by manifest name;
- eight concurrent callers each get their own answers.

`startup-check` tests check the new count with and without a support binding,
and the record decoder refuses inconsistent and old-version records.

See the pull request for compiled mutations, 100-repetition runs and the
private before/after aggregate counts on the real inputs.

## What is not proven

- No console result here is a hardware measurement. The values are
  agreements between independent public sources.
- Local time, network time, RFC 3339 text, the heap, formatted output,
  process parameters, diagnostics, kernel queries and the families proposed
  for other issues stay unresolved. Their imports still block a strict link.
- Whether the target title takes only the qualified paths is L2/L4 evidence.
