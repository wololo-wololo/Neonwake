# First-access backing (#4 / NW-03)

Research and implementation plan, 2 December 2026. Depends on the scheduling
contract in PR #43, preserved on its original branch. This branch is based on main
through that dependency; no dependency PR is merged by this work.

## Decision and sources

Guest addresses are keys into canonical mappings, never Vulkan device addresses.
The initial policy freezes the complete bounded mapping table for an epoch and
backs every readable mapped byte before executing GPU-computed loads. Aliases use
one canonical byte representation. Unmapped holes and protected views remain
errors; they are not zero-filled valid memory. Unknown reachability selects the
whole mapped set, not a guessed prefetch prefix. Inputs exceeding the enforced
limits fail before submission. No failed dispatch is automatically replayed.

Primary sources checked before implementation:

- [Buffer device address](https://docs.vulkan.org/guide/latest/buffer_device_address.html):
  Vulkan addresses belong to Vulkan buffers and need explicit feature/allocation
  setup. Use a portable checked table plus storage-buffer offsets initially; this
  avoids exposing host addresses or requiring descriptor indexing/shaderInt64.
- [Robustness](https://docs.vulkan.org/guide/latest/robustness.html): robust access
  is a safety behavior, not proof that valid guest bytes exist. Perform explicit
  translation, permissions and bounds checks, with distinct guest-address errors.
- [Memory allocation](https://docs.vulkan.org/spec/latest/chapters/memory.html)
  and [vkAllocateMemory](https://docs.vulkan.org/refpages/latest/refpages/source/vkAllocateMemory.html):
  allocations are initially uninitialized; upload every readable mapped byte.
  Account actual allocation requirements, enforce allocation-count limits, and
  distinguish these from logical payload sizes and OS physical residency.
- [Limits](https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceLimits.html):
  keep storage ranges, descriptor counts, push constants and workgroup counts
  within the existing declared profile. Bound mapping counts and traversal steps.
- [Submission](https://docs.vulkan.org/refpages/latest/refpages/source/vkQueueSubmit2.html)
  and [synchronization](https://docs.vulkan.org/spec/latest/chapters/synchronization.html):
  upload dependencies precede compute; completion, readback and publication use
  NW-21. Keep table versions and ownership through completion, including quarantine.
- [Memory budget](https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceMemoryBudgetPropertiesEXT.html):
  heap usage is an estimate, budget is a changing guideline. Neither is exact
  physical residency. Report unavailable residency honestly instead of relabeling
  allocated bytes as resident bytes.

## Steps and acceptance

1. Add a bounded immutable mapping snapshot lease to canonical memory. Mapping,
   unmapping and protection changes fail Busy while it exists. CPU byte ownership
   remains the scheduler's responsibility; snapshots do not create Rust references
   over externally mutable memory.
2. Build an ordered guest-address table and canonical byte arena. Validate complete
   declared ranges, cover every readable mapping for unknown pointer reachability,
   and retain the table lease through real GPU completion.
3. Use a bounded authored pointer/tree traversal as the hardware consumer of this
   contract. Query-dependent child selection and pointer loads execute on the GPU.
   Publish its leaf value and exactly one atomic increment only on successful
   traversal. Invalid address, permission, alignment and traversal-limit failures
   are distinct and never reported as successful fallback data.
4. Prove cold distant loads, aliases, remote tree nodes, complete descriptor ranges,
   full representation eviction/rematerialization, unmap/remap and backing reuse.
   Cover rollback, stale mappings, no replay, busy admission and completion retention.
   Measure three increasing input sizes, uploads and actual Vulkan allocated bytes.
5. Run CPU/model tests separately from shader validation and actual GPU tests;
   debug/release, 100 stress repetitions, mutation checks and Windows/Linux CI.

The table/requirement contract is intended for #19/#21. The authored traversal is
an acceptance consumer, not a guest shader compiler or a console BVH format.
Native CPU interception, wider alias concurrency (#5), image conversion (#6),
guest command/shader integration and target-title gameplay remain separate gates.
No private dump data is required for these public correctness fixtures.

## Concurrent PRs

#38-#41 remain at their previously inspected heads. #42/#43 have no independent
reviews and are not merged here. #41's finalization finding remains open. Review
and merge cannot be substituted with author self-approval. The new implementation
must reuse existing Vulkan ownership and submission code rather than fork it.
