# Checked program payload inspection (#17)

Research and implementation plan, 2 December 2026. Depends on the module-container
reader introduced in #49. This change inspects initialized program-file bytes;
it does not authenticate, load or execute console modules.

## Research and contract

The [ELF header](https://gabi.xinuos.com/elf/02-eheader.html) and
[section rules](https://gabi.xinuos.com/elf/03-sheader.html) distinguish absent
tables from extended numbering. Zero section count alone cannot establish absence.
The [program loading contract](https://gabi.xinuos.com/elf/07-pheader.html)
separates initialized file bytes from memory zero tails. A file-range view must
never synthesize missing metadata or authorize execution.

[LSB program headers](https://refspecs.linuxbase.org/LSB_4.1.0/LSB-Core-generic/LSB-Core-generic/progheader.html)
define PT_GNU_RELRO as a region that may become read-only after relocation. It is
a non-owning file-range descriptor here, distinct from PT_SCE_RELRO's container
ownership. No guest protection change is implemented.

The [public format writer](https://github.com/ps5-payload-dev/sdk/blob/6dfb63e80473652badecb1bbe56897a884fd0733/samples/install_app/make_fself.py)
can clear section count while retaining other section fields. It emits data rows
for a fixed owner list, not every program descriptor. These are format facts;
no implementation or fixtures are copied from that GPL-3.0 source.

## Implementation plan

1. Reuse one checked immutable source map for strict reconstruction and a typed
   program-range view. Preserve envelope, references, owners, digests, physical
   and logical overlap, trailer and header-agreement validation.
2. Admit GNU_RELRO as a non-owner. Report missing known non-owning ranges as
   unavailable in the new view; strict reconstruction still requires all ranges.
3. Keep section fields uninterpreted in the new zero-count program profile.
   Nonzero section counts remain unsupported; retained fields mean unresolved,
   never absent. Do not follow section pointers or rewrite headers.
4. Bound program inspection to 256 MiB logical extents without dense allocation.
   Keep 64 MiB reconstruction and guest-memory limits unchanged. Reads preflight
   complete source coverage before touching caller storage; gaps and BSS fail.
5. Add redacted program coverage to inspect-module while preserving its strict
   success/exit contract. Partial availability never becomes full mapping success.
6. Validate authored exact bytes, failure atomicity, overlaps, limits, malformed
   inputs, mutations and increasing sizes. Require independent code/cost review.

No new dependency, unsafe code, guest mapping, console linking, decryption or
execution is planned. All private observations remain ignored and are not fixtures.

## Interface and limits

`Container::program_payloads()` returns a separate borrowed `ProgramPayloads`
view. `programs()` preserves program ordinal, kind, logical file extent and checked
coverage. Empty ranges are covered vacuously and prove no readable bytes.
`read_exact(file_offset, output)` checks the complete requested range before any
write; an error leaves output unchanged. Adjacent proven sources can be read in
one operation. Physical metadata, file padding, BSS and missing descriptors never
become initialized bytes. Debug formatting excludes payloads and coordinates.
`source_spans()` counts spans after normalization, so a data span that contains
a header region counts once.

`reconstruction_status()` reports eligibility for the existing strict supported
profile. Only `Container::payloads()` can obtain the dense reconstruction type.
Its 64 MiB limit and complete program coverage requirement remain. The borrowed
view has a separate 256 MiB logical program-file endpoint cap, independent of the
256 MiB physical input cap. No dense image or guest memory is allocated by inspection.

The CLI adds `program_payloads` only after successful structural parsing. Its
aggregate counts exclude empty ranges. `checked` means common provenance checks
passed, not that every declared non-owner range is present. `not-attempted` means
no view passed those checks. Unresolved sections and missing ranges retain the
strict top-level error, null logical file size and nonzero exit. Existing
authentication, ABI and execution fields retain their meanings.

Validation order now checks common provenance before strict reconstruction gates.
An input with several defects can therefore report a different first error; it
cannot become mapped through that change. GNU_RELRO is newly recognized, so a
fully covered authored descriptor can now pass mapping without a separate owner.

For E entries, P programs, S source spans and B compared bytes, construction is
O(E log E + P log E + B) time and O(E + P) metadata. Header overlaps are compared
then normalized; a coverage union supports O(log S) preflight. Reading R bytes
over K source spans costs O(log S + K + R), with no allocation beyond caller
storage. CLI reads at most 256 MiB plus a sentinel; dense reconstruction remains
O(F + E) time and O(F) output storage, F <= 64 MiB. No operation scans virtual gaps.

## Acceptance evidence

Runtime implementation `bdd899dd`; final source/test revision `ee964dd0` adds the
independent byte oracle. Windows Rust 1.98.1 workspace debug and release each pass
483 tests with zero failures and 25 existing hardware tests ignored. Formatting,
workspace check/build, all-target Clippy with warnings denied, and replay/status
smoke checks pass. This CPU inspection change adds no GPU acceptance evidence.

The container suite passes 20 tests. An independent exact-byte oracle exercises
411,840 reads, including header/data overlaps, boundaries, empty reads, holes and
unchanged output on failure. Eleven isolated compiled defects are caught: missing
coverage preflight, missing owner checks, GNU_RELRO treated as owner, ignored
header conflicts, false section absence, removed inspection cap, one-past-source
acceptance, fabricated missing bytes, writes before rejection, memory/file length
confusion and partial CLI success. Mutation sources use a separate ignored copy;
clean-source acceptance never runs against them.

Independent review approved correctness, security, API boundaries and algorithm
costs at `bdd899dd`, then confirmed the oracle-only change at `ee964dd0`.
The reviewer also caught an inverted preflight condition in a separate scratch
copy. Source provenance does not establish authentication or executable ABI.

| Authored program count | Retained normalized spans |
| --- | --- |
| 8 | 10 |
| 32 | 34 |
| 128 | 130 |

Exact-read growth cases copy 4,096 / 65,536 / 1,048,576 / 67,112,960 bytes with
three retained spans each. The largest uses real authored source bytes, passes
bounded inspection, and still exceeds strict reconstruction's limit. No large
logical hole is allocated as part of these reads.

Complete module reconstruction, console ABI/linking, imports/TLS, required services,
native startup and target-title playability remain separate gates. This change
references #17 and closes neither #17 nor the integrated #16 contract. It depends
on #49 acceptance; no prerequisite PR is merged by this work.
