# Canonical CPU provider continuation (#64)

3 December 2026. Baseline: checked epochs at 4c8edfea plus accepted main
5b36deef. Read CPU_EPOCH_PLAN.md, CPU_EPOCHS.md and EXECUTION_COORDINATOR.md.
The issue's researched native ownership contract remains the full acceptance
scope; the implementation is split into independently testable changes.

## Findings and selected implementation

The accepted coordinator already owns participant quiescence and service
transitions. Its ModelPort selects one representative alias, increments versions
per checked write and cannot represent general alias windows. CpuEpoch supplies
the required canonical ownership and conservative seal without new unsafe code.
The actual execution whitelist still uses a host stack and a one-way import-frame
copy. An ownership adapter alone cannot make arbitrary guest stack/data operands
canonical, nor can metadata validation grant a callable native pointer.

Implement a separate CheckedCanonicalPort in nw-exec over CpuEpoch. Tag its
evidence explicitly, reject ExactNative, retain the frozen snapshot, preserve
alias permissions and check the same canonical Memory for thread pools. CPU
access is single-mapping; service copies retain the existing complete-range
checked-copy semantics. Share frozen-range validation with the model rather
than invent a second translation tree. Consuming seal publishes once per
writable backing. A failed checked seal closes memory and the port; this is
distinct from native quarantine because no pointer escapes. Busy admission
leaves the sealed phase available for a deliberate retry.

Service version reports describe CPU seal time only. GPU inputs must be acquired
from current canonical memory after services. A GPU phase must block CPU/service
readmission, run driver polling outside the coordinator lock, and require fresh
healthy, fully drained scheduler state after publication. An old CpuVisible
token is insufficient. Reuse the scheduler and its poll path; finish remains
terminal shutdown. Unknown completion or publication failure stays terminal.

Refreeze must occur only with all participants stopped and no lent access.
Retained live-frame/code identities cannot be invalidated by an unrestricted
callback. First admit topology edits only with an empty roster, including blocked
participants; preserve external pins. Issue fresh space/epoch identities and
never silently resume after a failed edit/refreeze. A native lifetime capability
requires its own stronger proof before these checked-only drop rules can apply.

Implement a bounded, non-executing native page-layout planner over frozen
canonical mappings. Prove complete page coverage, consistent backing offsets,
permissions and checked sizes; reject partial pages, holes and incompatible
adjacent segments without rounding guest permissions. Return metadata, never a
pointer or claim of successful OS placement. Windows placeholder replacement
requires an exactly owned extent; page-aligned replacements waive the ordinary
64 KiB view alignment, but reservation envelopes still need the OS granularity.
No foreign mapping may be replaced. Use actual host parameters when executing a
future placement plan; authored planner tests use explicit parameters.

## Sources and proof boundaries

- [MapViewOfFile3](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile3)
  and [VirtualAlloc2](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualalloc2):
  exact owned placeholder replacement, reservation and page alignment.
- [Vulkan invalidate](https://docs.vulkan.org/refpages/latest/refpages/source/vkInvalidateMappedMemoryRanges.html):
  invalidation needs a preceding device completion dependency, even after CPU seal.
- Existing canonical memory, code pins, executor whitelist and scheduler source
  are authoritative for implementation. No donor source is copied.

Canonical native stack execution, all native alias phase protections, native
late-writer retention and instruction-specific cross-page/atomic semantics need
separate implementation and evidence. The checked provider and page planner do
not satisfy those gates. TLS loads must not retain stale cached values if the
admitted access profile gains in-epoch TLS writers. Keep unsupported execution
explicit; no title execution or throughput claim follows from authored tests.

## Validation and costs

Test both Model and Host storage: overlapping/disjoint aliases, readonly aliases,
fresh identities, pins, service copies, once-per-epoch versions, failed admission,
terminal abort, stale/foreign capabilities, stack-frame canonical claims and
refreeze. Test GPU pending/failure/publication separately and an actual Vulkan
CPU-write -> GPU-transform -> CPU-read exact-byte oracle, without terminal finish
between phases. Mutate guards and confirm behavioral tests fail; repeat threaded
and shutdown cases 100 times. Run pinned Rust 1.98.1 workspace debug/release,
format/check/build/Clippy/replay/status and independent code/cost review.

Admission retains the existing O(M log M + B) epoch algorithm and O(M+B)
metadata, bounded at 4096 mappings. Access is O(log M + bytes), service range
validation O(log M + K), seal O(B). Native planning should scan ordered mappings
in O(M) time/O(M) metadata rather than enumerate potentially enormous page sets.
Exercise 1/8/64 aliases and three working-set sizes with deterministic counts;
report allocations as allocations, never residency.
