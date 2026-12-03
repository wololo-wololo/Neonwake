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
the reported stress anomaly remain open; #5 is not auto-closed.

## Review-driven corrections

Every original alias is revalidated under the canonical backing reservation,
including fully covered write aliases omitted from the normalized output union.
Packet lowering rejects source/target overlap across the entire canonical transfer
before submitting any chunk; authored cross-chunk copy/dispatch fixtures expose the
previous corruption. Combined source/target parts are capped at 64 before the
check, which sorts the S+T canonical intervals by backing and start and sweeps
once: O((S+T) log M + (S+T) log(S+T)) time, O(S+T) metadata. The 1/8/32-part
growth cases take 2/16/64 sweep steps; 33+33 parts reject before the sweep. A
seeded test compares the sweep with the former pairwise check on 20,000 cases.
High guest addresses use checked canonical-offset arithmetic.

Vulkan batches retain owner identity and lifecycle state. Only explicitly observed
completion permits readback/retirement; impossible timeline observations quarantine
the device before it becomes idle. Mapping guards unmap on every transfer error.
Presentation waits even the last out-of-date retry, rejects use after unknown work,
and supports repeated clean finalization. Full-frame verification disables clipping.
Once render/present fences establish retirement, finalization releases the swapchain,
surface and window before finishing the device. A later device-finalization error
still fails the check; it does not retroactively make those retired owners pending.
This differs from main's conservative retention on every finalization error.
The merged named/counted fault injector cannot supply synthetic completion proofs.

Three compute pipelines and one draw pipeline persist per device. A transform/draw
pair adds six transient objects: the 1/8/64-pair test observes differences of 0/42/378
objects relative to one pair. Read-only groups omit readback allocation and copies;
ordinary logical admission charges 3B+2W bytes plus operation extras, where B is all
group bytes and W is output-group bytes. First-access additionally charges its atlas,
table and guard. Its declared-range sweep is O(R log R + M), with R<=64 and M<=63.
Six-word address rows are checked against the pinned mappings that supplied bytes.
Walk outcomes retain at most 1,024 entries; older token status is conservatively
stale. Misses never increment publication counts. Exhausting the final visit with
an empty stack is NoHit; pending work is TraversalLimit. See FIRST_ACCESS.md.

The native audit module alone owns translation bytes and patch offsets, and patches
only fixed bridge targets. Worker TLS uses generation-checked mapping leases; its
read-modify-write operation holds one exclusive lease. Busy cleanup retains up to 64
mapping/backing owners and their worker slots, recording whether unmap already
succeeded. Retryable close releases code only after TLS cleanup; a native close
failure remains terminal. Pending TLS ownership costs O(P) storage and
O(P(log M + log B)) cleanup for P<=64 pending workers, mappings M and backings B.
Tests at 1/8/64 pinned exits retain exactly 64/512/4,096 TLS bytes before returning
to baseline. An externally retired identity is completed cleanup, never permission
to touch a replacement at the same address. Dropping a blocked runtime can leave
TLS retained until shared Memory shutdown; callers should release pins and retry.

## Validation

Pre-main validation source `175c72c04ab4ab4fa1d9eaece909eeb65e26c5f8` combines #38 `c0cd9a20`,
#39 `ddba80a2`, #40 `4e8ddc98`, #41 `0d1bdd52`, #42 `67dad47b`, #43 `374117b0`
and #44 `31ea293d`, preserving their commits and authors through merge ancestry.
Merge `8b01947a01679ce5153e9e90a1c691ce3c938418` incorporates reviewed main
`f00508b3`, including the separately merged #38-#41. It preserves the stricter
matrix evidence checks, early surface-support check and thread quit requests.
#42-#44 were subsequently merged into main `38b9c62`; merge `40ba502`
incorporates that accepted dependency history and the additional CPU/GPU
publication-backing comparison. Both reviewers approved the resolution.
Toolchain: pinned Rust 1.98.1.
This integration does not automatically close issues.

At `175c72c`, Windows debug and release workspace suites each pass 435 tests, with 36 hardware
tests excluded by default. Separate Vulkan/replay debug and release suites each
pass 108 tests with zero failures or ignores, including all 36 hardware tests.
Formatting, check/build, all-target Clippy and Linux-target Clippy pass. GPU:
NVIDIA RTX 5090, driver 617.42, Vulkan 1.4.351. Noncoherent host-visible memory and
a second vendor remain untested. All seven SPIR-V files validate for Vulkan 1.3;
the four updated binaries reproduce with the documented optimized glslc command.
CPU replay, GPU replay, presentation and status CLI checks pass. GPU replay publishes
four completed packets with exact oracle bytes and no validation errors.

After merging main, source `8b01947` passes 437 workspace tests in both debug and
release (36 hardware tests excluded by default) and 110 Vulkan/replay tests in
each mode with all hardware tests included, zero failures/ignores. Formatting,
Windows/Linux all-target Clippy, build, CPU/GPU replay, presentation and status
checks pass. Both independent reviewers also approved the merge resolution.
[Windows and Ubuntu CI](https://github.com/wololo-wololo/Neonwake/actions/runs/46886561315)
passes at that source revision, including debug/release tests.
At `8b01947`, another 100 repetitions of the changed presentation and matrix
suites pass 1,800 tests across 200 processes, zero failures/ignores.

At `40ba502`, the only code delta from `8b01947` is an equivalent CLI exit-helper
call and the strengthened existing replay assertion. Replay debug/release each
pass 39 tests with hardware included; seven CLI tests and Windows/Linux all-target
Clippy pass. The strengthened actual-GPU replay oracle passes 100 separate process
repetitions with four concurrent processes, zero failures.

Hardware acceptance explicitly uses `VK_LOADER_LAYERS_DISABLE=~implicit~` and the
Khronos validation layer. An earlier run with installed implicit overlays produced
validation errors and is not counted as a pass. Core/synchronization validation and
negative controls remain enabled in the clean configuration.

Sixteen compiled mutations are caught: missing all-view permission validation,
packet-wide overlap rejection, last out-of-date retirement, cached completion bound,
regressing/future timeline bounds, alias union normalization, publication tail,
hole readback, finalization, presentation-wait error propagation, retained TLS owner,
old TLS identity cleanup, generation-checked TLS read, publication count, and exact
budget miss classification. Each mutated source and shader is restored afterward.

At `175c72c`, the completed fresh 100-repetition sweep of 18 executables
passed 21,500 tests across 1,800 processes (four concurrent), zero failures/ignores.
An earlier parallel sweep ended one replay process abruptly during the cross-chunk
overlap test without a Rust panic or Vulkan diagnostic; that script did not record
the exit code. This failed run is excluded from passing evidence. The exact test
then passed 100 separate process repetitions, and the full fresh sweep passed.
The original exit remains unexplained; neither successful retry proves its cause.
Keep this anomaly open for follow-up before accepting the integration for main.

Independent code/cost and unsafe-boundary reviews approved source `175c72c`
in separate sessions using the installed review/Rust skills. The reviews found and
rechecked the fixes above; they do not substitute for full acceptance reviews of
every dependency PR. Main merge remains gated by CONTRIBUTING.md. A Linux lint
expectation failed on earlier integration revisions and was corrected; a validation
run interrupted by an external checkout switch is excluded from evidence.

Commands (raw logs stay ignored locally):

```powershell
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --target x86_64-unknown-linux-gnu --locked -- -D warnings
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
inventory findings are not published in this document. Authored fixture success
does not establish menu, gameplay, fidelity or performance readiness.
