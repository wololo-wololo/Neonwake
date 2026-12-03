# Checked linkage preflight

`container::linkage::LinkageReport::new(&plan, limits)` analyzes the supplied
`SparseProcessPlan` without rereading input, materializing storage or modifying
Memory. It implements the next #16 milestone described in
[the research plan](LINKAGE_PREFLIGHT_PLAN.md), building on #58/#56/#55/#49.
It does not close #16, authorize a merge, or change #8.

## Result contract

The report borrows the exact checked plan. Its public indexes identify positions
in `plan.modules()`; caller-provided module ordinals remain in each placement.
Declaration record indexes identify the inspector's name table, grouped by tag,
not raw PT_DYNAMIC record ordinals. Repeated DT_NEEDED positions retain their
within-tag order. Attributes and every sparse descriptor/reconstruction/section
obligation remain available through `report.plan()`.

The newer console namespace profile requires strict three-part symbol names,
minimal u16 local-ID tokens, and exact module/library/NID/kind/version candidate
keys. IDs resolve only within the declaring module and correct import/export
direction. Versionless and kindless prefix searches diagnose mismatches without
creating fallback bindings. Legacy or unqualified identities remain explicit
unsupported outcomes. SHN_UNDEF, guest values, absolute values and TLS offsets
remain distinct; no placement bias is applied.

Local, hidden and internal definitions cannot become cross-module candidates.
Undefined local/hidden/internal symbols cannot acquire external candidates;
protected undefined symbols have unsupported import policy. Weak/global and
protected-definition attributes remain on candidates. Duplicate candidates stay
ambiguous, and a missing weak definition never becomes an invented zero pointer.
An exact candidate is **not a resolved binding**. Console attribute, weak,
interposition and version-compatibility policy remain unverified.

Dependency candidates use separate console-module and DT_NEEDED/SONAME
namespaces, exact byte names and raw module versions. No basename aliases, path
searches or HLE registry are introduced. Candidate ranges retain ambiguous
providers without expanding a Cartesian graph. Cycles need no traversal because
this report records declarations, not closure or constructor order. A supplied
subset always has unknown input completeness.

Relocation requirements are counted in one pass by their distinct kind. Symbol
references increment their already-classified symbol's usage; DTPMOD64 symbol zero
remains a current-module identity requirement. No relocation writes, TLS module
IDs, TCB/DTV, initializer calls, host pointers or executable conversion exist.
`Ok(report)` means classification completed. Linking, TLS and execution remain
not performed. Existing CLI behavior and exit codes are unchanged.

## Resource and algorithm contract

All caller limits are capped by defaults: 16,384 declaration/attribute records,
262,144 symbols, 1,000,000 relocations, 64 MiB additional requested workspace and
256 MiB charged name work across the supplied set. #58's limits still apply.
Admission counts precede allocation and name access. Six fallible vector
reservations reuse the inspector's lifetime ledger; the temporary local-ID index
refunds after decoding, while retained report arrays remain charged until drop.
Allocation and late-analysis failures refund reservations without resetting work.
The allowance accounts requested vector capacity, not allocator overhead or RSS.

Names are borrowed. Name work conservatively charges declaration lengths and
three passes over symbol names before decoding; comparisons charge each byte
pair before reading it. `Usage::string_comparisons` counts byte-slice comparisons,
not scalar sort/search decisions. Sorting uses an iterative fallible heapsort,
and grouped ranges use binary searches. A single sorted export index supports
exact and prefix diagnostics without allocating lists per import.

Module and library declaration names are sorted once across the supplied set and
replaced by integer ranks held in the temporary local-ID index: equal bytes share
a rank, so identity keys compare (family, module rank, library rank, NID bytes,
kind, versions) and only NIDs are compared as bytes per symbol comparison. An
import name that no export declares holds a rank no candidate has. Shared module
and library names therefore cost no name work in the symbol sort or searches,
which keeps the default symbol cap reachable within the default name allowance.

For D declarations of maximum name length L, N symbols with NIDs of length at
most 11, I imports, R relocations and W charged linear name work, time is
O(W + D log D · L + N log N · NIDlen + I log N + R), with O(D + N) additional
workspace. The maximum 64 modules contribute only a bounded linear admission
pass. There is no import-times-export or relocation-times-export scan, recursion,
guest-address-hole allocation, second string-table parser or new dependency.

## Acceptance

Implementation `1d361914` passed pinned Rust 1.98.1 formatting, workspace
check/build, all-target Clippy with warnings denied, debug/release tests and
synthetic replay/status smoke checks. Debug and release each passed 565 tests,
with 43 existing hardware tests ignored. No GPU or target execution was attempted.

The 23 new tests exercise the complete authored-container -> checked metadata ->
sparse plan -> linkage path, as well as an independent sorting/range oracle and
all 65,536 u16 ID encodings. Coverage includes namespace direction and identity,
versions/kinds, visibility/weak ambiguity, absolute/TLS values, all admitted
relocation kinds, dependency ordering/cycles, redaction, immutable Memory
bytes/versions/topology/permissions, every limit at equality and one below demand,
aggregate admission, allocation denial and reservation lifetimes.

| Modules | Symbols including null entries | Relocations | Import lookups | String comparisons | Charged name bytes | Peak workspace bytes |
| --- | --- | --- | --- | --- | --- | --- |
| 2 | 18 | 16 | 8 | 89 | 1,684 | 4,592 |
| 8 | 1,032 | 256 | 128 | 17,456 | 97,000 | 241,088 |
| 64 | 262,144 | 8,190 | 4,095 | 8,633,179 | 37,776,104 | 60,830,720 |

These cases give every export a distinct NID under shared 20-byte module and
21-byte library names, use six vector allocations each and run at default limits.
Before name ranking, the same cases charged 7,754, 1,517,722 and 745,562,738
name bytes (236, 52,101 and 25,896,144 comparisons), so the largest case was
denied at 2.8 times the 256 MiB allowance while under the symbol cap. Ranking
reproduced outcomes, candidate ranges and their order exactly across 5,000
randomized supplied sets with name collisions, versions, kinds, weak and
visibility cases. A separate 1,000,000-relocation case retains one symbol
lookup. Common-prefix/non-UTF-8 names and shuffled distinct keys are tested
separately.

Thirteen isolated compiled mutations were caught: omitted module/library/version/
kind keys, wrong declaration direction, definition-by-value, hidden export
leakage, duplicate overwrite, weak-to-success substitution, disabled name/allocation
caps, removed RELRO obligation and raw identity Debug output. Restored source
passed before mutation runs; only isolated copies were changed.

An independent reviewer approved `1d361914` with no remaining required findings,
reran debug/release linkage tests and reproduced the growth counts. Their separate
compiled reservation-lifetime mutation failed two behavioral tests; the restored
copy passed. Hosted CI must additionally pass on the final PR head, and contributor
review is still required. This is linkage evidence, not first-launch evidence.
