# Integration and coherent aliases

Plan (2 December 2026): preserve PRs #38-#44 with merge commits, compile their combined interfaces, fix presentation retirement, normalize alias output unions, then validate CPU/debug/release, actual GPU, mutation and repeated lifetime tests. Independent review precedes merging to main. No title execution is claimed.

## Research and contract

The canonical backing identity, version and GPU completion proof remain authoritative. Binding aliases must share one device representation. Overlapping declared write intervals are normalized to a disjoint canonical union before the strict memory publication API; holes are never published. Original GPU operation slices remain unchanged so repeated writes execute in order. CPU writes and mapping changes remain conservatively excluded while a backing has pending publication. Range-parallel scheduling is separate work.

[Khronos synchronization examples](https://docs.vulkan.org/guide/latest/synchronization_examples.html) specify execution and memory dependencies; a unified address does not remove these requirements on PC. [Presentation lifetime guidance](https://docs.vulkan.org/guide/latest/swapchain_semaphore_reuse.html) distinguishes rendering completion from presentation retirement. The check requires EXT swapchain maintenance1 and its instance dependencies. [Present fences](https://docs.vulkan.org/refpages/latest/refpages/source/VkSwapchainPresentFenceInfoKHR.html) permit resource retirement after their signal; they do not prove physical display timing. Every present is waited with a bounded timeout. Finalization must succeed before a pass; unknown completion retains resources.

## Bounds and cost

Alias admission retains the existing maximum of 64 bindings, 256 operations and bounded byte budget, checked before snapshots. Sorting is O(n log n); union construction is O(n) time and O(n) metadata, without scanning bytes. Snapshot copies retain the existing bounded sum of binding lengths; no additional content copy is introduced. Test 1, 8 and 64 bindings and overlapping, nested, adjacent and disjoint intervals.

Presentation remains a bounded authored scenario: three phases of three visible frames, bounded out-of-date retries and fixed window sizes. One reusable present fence is waited before reset, replacement or destruction. Serialized presentation is deliberately a correctness check, not a performance renderer.

The current per-resource Vulkan allocator remains bounded and accounts actual allocations. Production heap budgeting and allocator choice remain #13; allocation bytes are not labeled physical residency. Matrix loading/menu duration, memory budgets and blocker-link reporting remain #3 followups. These are not evidence of title readiness.
