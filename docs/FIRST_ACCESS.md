# First-access backing (#4 / NW-03)

Implementation and evidence, 2 December 2026. Depends on the scheduling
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

Integration note for #39/#41 (`rust/nw-19-failure-paths`, `rust/nw-19-presentation`,
not merged here): their `Gpu::drop` destroys objects with `Object::destroy`
directly. After this work every destroy path must go through `Gpu::destroy_object`,
which keeps `AllocationUsage` exact; a direct call leaves freed memory counted and
the allocation-count check too strict. Rebase or merge those branches accordingly.

## Implemented contract

`Memory::snapshot_mappings(limit)` captures sorted mapping handles, canonical
backing IDs, offsets and permissions under the metadata lock. It refuses pending
mapping construction/protection edits, shutdown and count overflow before copying
metadata. A snapshot pins the complete table, including unmapped holes. Map/unmap
and protect return Busy while any snapshot exists; allocation of an unmapped
backing is still allowed. Shutdown closes new admission but returns Busy until
the snapshots retire, even when no byte leases exist. Snapshots have unique diagnostic versions and retain
the owning memory session. They do not acquire byte-access rights or hold locks
across calls. Content ownership remains in the existing read/publication leases.

`Scheduler::submit_first_access(required_ranges, Walk, output)` freezes at most
63 mappings, validates every byte of each declared read range, and admits every
readable mapped range even when the caller supplied no range hints. Crossing
adjacent mappings is supported; holes and protected views have distinct errors.
The output is an exact writable eight-byte range: result then atomic counter.
Existing scheduler bounds and version checks apply before creating Vulkan work.

Readable aliases share canonical buffer windows and one immutable GPU byte arena.
Each table row is six little-endian u32 words: guest start low/high, exclusive
end low/high, arena word offset, read permission. Rows are sorted by guest start.
No host or Vulkan address enters this table.

The table is generation-aware through the snapshot and the leases, not through
words the GPU reads. A read lease proves its mapping, generation included, live;
the snapshot keeps every entry, holes and protected rows included, live until
completion; and building the table checks that each readable row has the binding
of exactly its range, so its bytes come from that row's mapping and generation.
Nothing in the table can go stale during the epoch, so the shader has no
generation to compare: the rows no longer carry the two generation words, which
nothing read. Read leases alone would not be enough: they cover only readable
rows, so without the snapshot pin a hole or protected row could be remapped while
the GPU still reports it as invalid.
Protected mappings retain a non-readable row without uploading inaccessible bytes.
Padding between canonical intervals has no guest translation; it cannot turn a
hole into valid zero-filled guest memory. Mapping lengths, guest starts and backing
offset differences satisfy the current word-oriented scheduler restrictions.

The hardware consumer is an authored 3D bounding-box tree, not a console BVH
decoder or an implementation of title ray tracing. Nodes contain two u64 child
addresses, three unsigned minimum coordinates, three maximum coordinates, a u32
payload and tag (branch=0, leaf=1). A point query uses `(selector,selector,selector)`.
The shader loads all 12 words via checked guest-address translation, evaluates
boxes on the GPU, and traverses children using a bounded explicit stack. Nodes
can cross mapping boundaries and the 32-bit address boundary. Address zero is
valid when mapped. Carry, range end, permissions and alignment are checked before
every load. There is no shaderInt64, BDA or descriptor-indexing requirement.

The first matching leaf writes its exact payload and performs one `atomicAdd` on
the counter. No-hit and traversal-limit results are that query's answer: the
token's status reports `NoHit`, `TraversalLimit` (step cap) or `TraversalDepth`
(stack cap), its output is cancelled
unpublished, and the scheduler and guest memory stay usable. Invalid address,
permission and alignment results are unbacked guest accesses, which invalidate
the run, so they still shut the scheduler and memory down, as does a malformed
node. No fallback leaf value is published. The scheduler keeps the latest 1,024
(`MAX_WALK_OUTCOMES`) such outcomes, so memory stays bounded and `status` costs
O(log k), k <= 1,024. A token whose outcome was evicted reports `StaleToken`
rather than a guessed status. Invalid
addresses and denied access cannot be hidden by Vulkan robust-access values.
This operation is admitted only through the first-access path and is the sole
operation in that epoch. The immutable arena is a read snapshot; generic pointer
stores and reading a GPU-modified arena in later operations require further
compiler/memory integration. No broader coherence is inferred from this consumer.

The table, arena, staging, descriptors and mapping snapshot use NW-21's existing
completion/publication/retirement path. The table lease moves into submitted
ownership, stays live through delayed completion, and remains quarantined on
unknown submission. Known rejection unwinds it. Every completed batch destroys
all GPU representations; the next submission starts cold and rematerializes them.
This is complete eviction between epochs, not a selective resident cache. Readable
source bytes and output publications exclude conflicting CPU access while live.
Failure closes memory before discarding completed invalid output, and never retries
GPU work. Publication does not depend on guest workers releasing a mapping lock.

## Costs, limits and measurements

For M mappings, R declared ranges, B canonical-window bytes and V visited nodes:
snapshot is O(M) time/storage. Declared coverage is O(R log R + M) time and O(R)
memory: the ranges are sorted once and swept with the sorted mappings in one pass,
reporting the lowest uncovered address. It is followed by O(M log M + B)
grouping/snapshot work.
Each GPU word lookup is O(log M); traversal is O(V log M), with 12 word loads per
node. The stack is fixed at 32 entries, enough for 31 branch levels, and V <= 1,024.
A deeper walk reports `TraversalDepth` and a cyclic one `TraversalLimit`; each has
its own result code. No recursion, host retry loop or per-page graph speculation exists.

Limits: M <= 63 (one of 64 scheduler bindings is reserved for output), R <= 64,
sum of readable mapping lengths plus the output binding <= 8 MiB, and sum of
canonical window lengths <= 8 MiB. Aliases count toward the admission input bound
but share representation bytes. Requirements do not permit reducing the unknown
pointer reachable set. Excessive mapped memory returns Capacity before dispatch;
raising these bounds for real workloads needs measured resource and performance
evidence. The scheduler retains its 64-batch / 512-MiB maximum logical limits.

For T table bytes, O output-group bytes, R read-only groups and W output groups,
logical admission charges 4B + 2O + 3T + 60 bytes (#43 charges a readback only
for groups that publish output), excluding bounded metadata and driver padding.
Actual Vulkan payloads use 2R+3W+4 allocations: upload and device buffers per
group, a readback per output group, an arena, a table, an error buffer and its
readback. `AllocationUsage` reports actual requested Vulkan
allocation sizes (including resource requirement padding), device-local allocation
bytes, allocation count, high-water mark and cumulative uploads. Counts update in
O(1) on allocation/destruction. maxMemoryAllocationCount is checked before
allocation against this device's own count; the limit is the physical device's,
and drivers may count other logical devices in the process against it, so the
check cannot promise success, and a failed allocation is returned as an error.
They cover owned Vulkan allocations, not driver-private allocations or process RAM.

`resident_bytes` is explicitly unavailable. Portable Vulkan provides no exact
physical residency query; memory-budget estimates are not substituted for it. This
is an evidence limit for title memory/performance gates, not a claim that backing
can be skipped. Successful complete non-sparse binding/upload and exact output
checks establish accessible bytes for these accepted workloads.

Measured on RTX 5090 / driver 617.42, Vulkan 1.4.351, before merging #43's
fixes (every group then had a readback):

| Data input | Upload bytes, including output/table | Live allocated bytes | Device-local bytes | Allocations |
| ---: | ---: | ---: | ---: | ---: |
| 65,536 | 65,616 | 262,336 | 131,136 | 10 |
| 262,144 | 262,224 | 1,048,768 | 524,352 | 10 |
| 1,048,576 | 1,048,656 | 4,194,496 | 2,097,216 | 10 |

Measured on RTX 4070 Ti SUPER / driver 621.24 after merging them; the read-only
data group no longer has a readback, and table rows have six words, not eight:

| Data input | Upload bytes, including output/table | Live allocated bytes | Device-local bytes | Allocations |
| ---: | ---: | ---: | ---: | ---: |
| 65,536 | 65,600 | 196,784 | 131,136 | 9 |
| 262,144 | 262,208 | 786,608 | 524,352 | 9 |
| 1,048,576 | 1,048,640 | 3,145,904 | 2,097,216 | 9 |

The same post-merge allocation/upload counts were independently reproduced on
RTX 5090 / driver 617.42 at integration source `175c72c0`.

Every case reads the sentinel at the end of the allocation, matches its exact
payload and counter=1, and retires to zero live allocations/bytes. These are size
and operation-count measurements, not timing or frame-rate claims.

## Validation and integration evidence

Source revision and test totals are recorded with the implementation PR. Toolchain:
Rust 1.98.1, Windows x64, Vulkan SDK/validation 1.4.363.1. GPU tests explicitly enable
the same core/synchronization validation and negative controls as NW-21. The new
shader uses only Shader capability and literal LocalSize 1,1,1. Like the others, it
is built with the [development guide](NEONWAKE_DEVELOPMENT.md)'s command, run in
`crates/nw-vulkan/shaders` with Vulkan SDK 1.4.363.0 (shaderc v2026.4), then
validated with SPIRV-Tools v2026.4:

```powershell
glslc --target-env=vulkan1.3 -O -o residency.comp.spv residency.comp
spirv-val --target-env vulkan1.3 residency.comp.spv
```

The binary first committed here was built without `-O`; it is rebuilt with it, and
the same command reproduces the committed binary byte for byte.

Final source revision `bca5b405af80f2e377223a670b2571712049621a` passes:

| Check | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Workspace debug | 354 | 0 | 13 |
| Workspace release | 354 | 0 | 13 |
| Vulkan + replay debug, including hardware | 62 | 0 | 0 |
| Vulkan + replay release, including hardware | 62 | 0 | 0 |

Formatting, check, warnings-denied Clippy, build, CPU/GPU replay and status smoke
checks pass. All seven SPIR-V files validate; the new binary reproduces exactly.
The 13 hardware tests excluded from ordinary runs are explicitly included in the
GPU runs. Repeated stress and Windows/Linux CI results are attached to the PR;
earlier interrupted stress is not counted as a complete run.

```powershell
$env:CARGO_INCREMENTAL = "0"
$env:VK_LAYER_PATH = Join-Path $env:VULKAN_SDK "Bin"
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo test -p nw-vulkan -p nw-replay --locked -- --include-ignored --test-threads=1
cargo test -p nw-vulkan -p nw-replay --release --locked -- --include-ignored --test-threads=1
cargo test -p nw-vulkan --test residency --locked -- --include-ignored --test-threads=1 --nocapture
```

Hardware cases prove remote GPU-loaded child pointers, 3D box selection, a leaf
more than 2 MiB from the root, virtual aliases, eight full eviction/rebuild epochs,
unmap/remap/backing replacement and exactly one atomic increment per successful
dispatch. Separate cases cover adjacent mappings, address zero, 32-bit carry,
near-u64-limit addresses, invalid addresses, protected views, misalignment,
cycles, a walk with no hit, and the exact stack bound: 31 branch levels reach
their leaf and 32 report `TraversalDepth`. Eleven real Vulkan preparation fault points release all allocations
(pipelines are created once per device, so they are not preparation points).
Pure state tests prove delayed completion, full descriptor coverage, snapshot
immutability, unrelated new-map exclusion, rollback and unknown-submit quarantine.

Six temporary mutations were detected: early table release, partial backing,
mutable mapping snapshots, shutdown clearing a pinned table, omitted allocation
retirement accounting, and a wrong GPU result. Address/lifetime mutations ran only against CPU models; GPU mutations
changed an in-bounds result or diagnostic accounting. Originals were restored
before complete validation and stress.

Historical `SynchronizeBda` at `c4b95202` walks existing cached buffers in queued
mapped intervals; that is not proof of materializing an arbitrary first-access
pointer target. No numeric historical prefetch-window threshold was established
by this inspection. The tests report their actual 2-MiB distance instead of claiming
an unverified comparison. No historical code was copied into this implementation.

#19/#21 must use this complete-range/table ownership contract when lowering dynamic
guest pointers, with strict unsupported handling beyond the implemented subset.
They must not replace guest shaders with this authored traversal. #5 owns wider
alias overwrite/concurrency policy and native CPU coherence; #6 owns image formats
and publication. Noncoherent host-visible hardware and a second GPU vendor remain
untested here. No private title inputs were used and no game was launched. Required
dependency reviews and integrated title gates remain open.

Status eviction is conservative: after an outcome is evicted, every token at or
below that token is stale, including older successful tokens. Publication counts
remain exact and separate from the private token frontier. A final permitted visit
that empties the traversal stack is NoHit; TraversalLimit requires pending work.
