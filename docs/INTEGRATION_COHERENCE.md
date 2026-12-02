# Integration and coherent aliases

Plan (2 December 2026): preserve PRs #38-#44 with merge commits, compile their combined interfaces, fix presentation retirement, normalize alias output unions, then validate CPU/debug/release, actual GPU, mutation and repeated lifetime tests. Independent review precedes merging to main. No title execution is claimed.

## Research and contract

The canonical backing identity, version and GPU completion proof remain authoritative. Binding aliases must share one device representation. Overlapping declared write intervals are normalized to a disjoint canonical union before the strict memory publication API; holes are never published. Original GPU operation slices remain unchanged so repeated writes execute in order. CPU writes and mapping changes remain conservatively excluded while a backing has pending publication. Range-parallel scheduling is separate work.

[Khronos synchronization examples](https://docs.vulkan.org/guide/latest/synchronization_examples.html) specify execution and memory dependencies; a unified address does not remove these requirements on PC. [Presentation lifetime guidance](https://docs.vulkan.org/guide/latest/swapchain_semaphore_reuse.html) distinguishes rendering completion from presentation retirement. The check requires EXT swapchain maintenance1 and its instance dependencies. [Present fences](https://docs.vulkan.org/refpages/latest/refpages/source/VkSwapchainPresentFenceInfoKHR.html) permit resource retirement after their signal; they do not prove physical display timing. Every present is waited with a bounded timeout. Finalization must succeed before a pass; unknown completion retains resources.

## Bounds and cost

Alias admission retains the existing maximum of 64 bindings, 256 operations and bounded byte budget, checked before snapshots. Sorting is O(n log n); union construction is O(n) time and O(n) metadata, without scanning bytes. Snapshot copies retain the existing bounded sum of binding lengths; no additional content copy is introduced. Test 1, 8 and 64 bindings and overlapping, nested, adjacent and disjoint intervals.

The integrated GPU replay generation delta adds one canonical version snapshot
per submission: O(B log M) time and O(B) storage for B backings and M mappings,
plus an O(B) comparison. The fixture's 256-record cap bounds both before execution;
unchanged backings and external CPU writes do not enter a submission's delta.

Presentation remains a bounded authored scenario: three phases of three visible frames, bounded out-of-date retries and fixed window sizes. One reusable present fence is waited before reset, replacement or destruction. Serialized presentation is deliberately a correctness check, not a performance renderer.

The current per-resource Vulkan allocator remains bounded and accounts actual allocations. Production heap budgeting and allocator choice remain #13; allocation bytes are not labeled physical residency. Matrix loading/menu duration, memory budgets and blocker-link reporting remain #3 followups. These are not evidence of title readiness.

## Acceptance mapping for #5

| Requirement | Evidence |
| --- | --- |
| One backing identity and ordered content/mapping generations | Existing `nw-memory` tests, first-access mapping epochs and new once-per-backing version assertion |
| CPU A to GPU B to CPU A; overlapping GPU views | `overlapping_aliases_publish_once_preserve_holes_and_refresh_cpu_writes` runs the model/host-memory backends; the separately ignored GPU variant uses the same independent byte oracle |
| Shared-page nonoverlap and newer writes | Two rounds overwrite through the CPU alias, execute overlapping/nested GPU operations, compare both complete aliases and check untouched holes |
| In-flight ownership and concurrency | Pending leases/unmap return Busy; existing scheduling tests run independent backings concurrently and reject conflicting same-backing admission |
| Retirement, eviction and remap | Each batch retires all device representations; second round rematerializes current CPU bytes. Remapping a fresh backing at the same VA rejects old handles, starts zeroed, and executes a fresh GPU transform. Existing first-access tests cover full arena eviction/rematerialization |

This completes the demonstrated bounded alias publication gap. It does not expose
arbitrary native CPU pointers, implement range-parallel same-backing scheduling,
or establish interactive-title coherence. Guest command/shader integration and
required dependency reviews remain open; #5 is not auto-closed.

## Validation

Runtime source revision `de0220c2`, followed by Linux-only lint correction
`02075dac`, combines these unchanged PR heads: #38 `c0cd9a20`, #39
`ddba80a2`, #40 `4e8ddc98`, #41 `0d1bdd52`, #42 `16647e56`, #43 `899002de` and #44
`4356e890`. Main base is `7023775a`. Toolchain: pinned Rust 1.98.1.

Windows debug and release workspace suites each pass 420 tests, with 19 hardware
tests excluded by default. Separate Vulkan/replay debug and release suites each
pass 81 tests, zero failures or ignores, including all 19 hardware tests. GPU:
NVIDIA RTX 5090, driver 617.42, Vulkan 1.4.351. The host-visible noncoherent path and
a second vendor remain untested. All seven unchanged SPIR-V files validate for
Vulkan 1.3. CPU replay, GPU replay and the presentation CLI return success; GPU
replay publishes four completed packets with exact oracle bytes.

Hardware acceptance explicitly uses `VK_LOADER_LAYERS_DISABLE=~implicit~` and the
Khronos validation layer. The initial presentation run with installed implicit
overlays produced validation errors and is not counted as a pass. The clean
configuration retains core/synchronization validation and its negative controls.

Five deliberate mutations are rejected by regression tests: unnormalized overlaps,
a missing publication tail, shifted hole readback, skipped finalization and a
discarded presentation-wait error. Sources are restored after each mutation.

Growth counts for 1, 8 and 64 overlapping bindings: 1 canonical buffer; 1, 8 and 64
publication parts covering exactly 16, 44 and 268 unique bytes, respectively. The
union scan is linear after the existing sort. No shader binaries or dependencies
were added for these fixes.

The 100-repetition sweep covers 15 memory, loader, execution, Vulkan and replay
test executables. Its completed counts and final cross-platform CI links are
recorded in the integration PR completion report; a running sweep is not evidence
of a pass. Raw logs remain ignored locally. The repeated Windows binaries use
runtime source `de0220c2`; `02075dac` only removes a Linux lint annotation.

Commands (logs stay local):

```powershell
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo test -p nw-vulkan -p nw-replay --locked -- --include-ignored --test-threads=1
cargo test -p nw-vulkan -p nw-replay --release --locked -- --include-ignored --test-threads=1
cargo run --locked -p neonwake -- replay fixtures/synthetic/compute-alias.nwfix
cargo run --locked -p neonwake -- replay-gpu fixtures/synthetic/compute-alias.nwfix --device 0
cargo run --locked -p neonwake -- vulkan-present
cargo run --locked -p neonwake -- --status
```

No target-title code was executed. The startup gate still requires verified module
container parsing, dynamic imports/relocations/TLS coverage, services and a
command-driven containment harness before a diagnostic title launch. Private
inventory findings are not published in this document.
