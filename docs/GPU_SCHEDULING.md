# GPU scheduling and publication (#22 / NW-21)

Implemented for bounded, self-authored work on one Vulkan queue. This is the
canonical-memory integration of the existing backend, not a guest command decoder,
guest shader compiler or target-title playability claim. The original
[research plan](ISSUE_22_IMPLEMENTATION_PLAN.md) records the source-backed choices.

NW-03 extends this contract with [first-access backing](FIRST_ACCESS.md): frozen
mapping-table epochs, full bounded mapped-byte materialization and checked GPU
pointer traversal. Its hardware evidence, limits and allocation accounting are
reported separately below that contract; the NW-21 results here remain historical.

## Interface and ownership

`nw_vulkan::schedule::Scheduler` takes the same `nw_memory::Memory` used by its
consumer, an explicit discovered device index, an in-flight batch limit and a
logical byte budget. It requires the validation layer and the existing Vulkan
profile, and enables timeline semaphores in device creation. One caller owns it
through `&mut self`; no background thread or hidden async runtime is created.
The caller drives progress with nonblocking `poll`. No admission path waits for
another backing while retaining a subset of a batch's ownership.

Bindings contain a real mapping handle, exact byte range and write intent.
Admission acquires nonblocking read leases, groups aliases by canonical backing,
snapshots input bytes, and then reserves version-checked publications for output
backings. Inputs to the same output backing release their read leases before the
version-checked reservation. Concurrent CPU changes in that gap cause conflict.
Failure rolls back all never-submitted ownership. Mapping generations remain pinned.

GPU representations are private to each batch and shared by that batch's aliases.
Only declared output ranges are published; gaps in the private buffer are not
guest-visible storage. Read-only input leases and all output publications stay
owned through actual completion. Disjoint output ranges share one publication and
one version increment per backing. Cross-backing publication is not an atomic
transaction; failure closes guest memory before cleanup and never claims rollback.

Supported authored operations are bounded word transforms, add/xor/multiply, fill,
nonoverlapping copy, a 64x64 RGBA8 draw using three fetched vertices, and guarded
indirect draw/dispatch. The guard checks GPU-generated argument bounds before
indirect execution; invalid arguments issue zero indirect work and fail publication.
This is validation of a deliberately small operation vocabulary, not a compiler
for arbitrary guest shaders. Required unknown behavior is rejected explicitly.

Each operation is recorded in its own command buffer and `VkSubmitInfo2` batch.
The batch chain is submitted in one `vkQueueSubmit2` call. Access-derived barriers
order compute, copy/fill, vertex fetch, indirect fetch and image-to-buffer writes
across these batches. Tracking is conservative per canonical backing and retains
all reader scopes until the next writer. The selected queue's prior timeline value
is waited on at ALL_COMMANDS; the final batch signals the new value at ALL_COMMANDS.
There are no forward same-queue waits or host signals on this retirement timeline.
Guest queue/wait/cache decoding remains #19; replay rejects queues other than zero.

## Completion, retirement and failure

Opaque tokens contain an instance epoch and timeline value. A token from another
scheduler is rejected. Accepted submissions, uncertain submission attempts, observed
GPU completion and CPU publication have separate counters. In particular, a failed
enqueue with unknown outcome does not increment the accepted-submission count.

`poll` observes the device timeline, invalidates completed readback memory, verifies
guard results and output extents, publishes exact canonical ranges, and retires
resources. It rejects impossible future/regressing observations. Guest processing
or successful command recording cannot advance GPU completion. Caller-visible
success requires all required outputs to have been published and retirement checks
to have succeeded.

The persistent command pool, timeline, and the two compute pipelines and fetched
draw pipeline (with their layouts and shaders) are created once per device and
outlive every batch. Each sealed batch owns command buffers, buffers/memory,
staging, descriptor pools/sets and image/view resources. Resources are destroyed
only after completion, or when submission definitely never happened. Descriptor storage cannot be reused
while live. In-flight count and byte credits return after retirement, and a
diagnostic accessor counts retained batch objects independently of scheduler credits.

The initial implementation uses separate staging allocations and per-dispatch
descriptor pools, not a shared staging ring or a descriptor cache. No pipeline,
layout or shader is created per batch: a dispatch adds one command buffer and
one descriptor pool, and a draw adds one command buffer and its image, memory and
view. The persistent command pool can recycle freed command-buffer storage. This
conservative variant of plan step 4 eliminates shared-atom staging races and gives
explicit ownership for every descriptor allocation. Pooling, caching and resident
chains are measured optimizations under #13/#15, not prerequisites for correctness
of this lifetime contract, nor a claim about title frame times.

All staging allocations are mapped in full. Flush/invalidate ranges use checked
allocation-relative atom alignment and the allocation-tail exception, based on the
reported `nonCoherentAtomSize` and actual allocation size. Transfers happen before
the HOST_READ dependency and final signal; CPU access happens after observed
completion. Coherent memory still uses the ordering protocol. Independent allocations
do not share a staging atom; finer suballocation would need a new ownership proof.

Known submit OOM rolls back just the rejected batch. Timeout retains pending work
and can be polled again. Query/device loss, invalid readback, publication failure or
teardown failure closes the memory session and stops admission. Completed invalid
outputs can be cancelled and retired only after closing guest access. Unknown or
later device uses remain quarantined, with the instance/loader and mapping leases
kept alive. Dropping the scheduler is never a completion or cancellation signal.
Unresolved quarantine lasts until process exit; automatic device restart/resume
is unsupported. No uncertain dispatch is retried. After an unknown submission
outcome the device is never treated as idle, even when its timeline reaches the
last accepted value: device finish reports `CompletionUnknown` and drop leaks it.

`finish` stops admission, polls, returns Timeout while work remains, and performs
fallible device-idle and destruction before returning success. Validation messages
from destruction are included. Repeated finish is safe. Callers must inspect its
result. Lock order remains address-space metadata -> backing access -> storage;
no driver call, wait or external notification runs under those locks.

## Actual Vulkan replay

```powershell
cargo run --locked -p neonwake -- vulkan-info
cargo run --locked -p neonwake -- replay-gpu fixtures/synthetic/compute-alias.nwfix --device 0
```

The existing fixture parser and authored packet/shader definitions are reused.
Initial definitions are imported once into canonical host memory. The old Vec
memory remains the CPU interpreter's independent oracle, not mutable GPU truth.
Private initialization/oracle views occupy nonoverlapping address-space gaps and
cannot make an undeclared guest address valid. Guest mapping permissions are
checked before work is split at source/destination mapping boundaries.

Each authored packet executes through the scheduler before the next dependent
packet or external write. This deliberately conservative replay path exercises
real copies, dispatches and fill commands, including adjacent mappings and aliases.
It does not translate PM4 or guest ISA. Unknown packets, unsupported capabilities,
oversized work, overlapping GPU copy ranges and unsupported alignment fail clearly.

Reports identify `synthetic-vulkan`, the device/API/driver, accepted/uncertain/GPU
complete/CPU-visible counts, per-submission canonical generations, exact output
comparison and partial failures. Canonical versions increment per backing per
publication, whereas the old CPU oracle increments per span: their bytes, not
their version arithmetic, are the differential oracle. Missing versions after a
terminal memory failure remain unavailable; stale Vec versions are not substituted.
Application caches are absent and driver cache state is explicitly unmeasured.
Public reports contain no device UUIDs or private input paths.

For `compute-alias.nwfix`, expected and actual output bytes match the existing
hand-authored oracle. Four packets are accepted, four GPU-complete and four
CPU-visible. Canonical submission versions are `[2,3]`, then `[3,5]`; final live
batch/byte credits are zero. Changing the first required-work count to three
reports failure after its two completed packets, retains their evidence and stops
before the second submission.

## Enforced limits and costs

Limits are synthetic safety bounds, not asserted target-title requirements:

- 1-64 bindings and 1-256 operations per admission; at most 8 MiB of summed binding
  bytes and of canonical buffer windows. Word-aligned ranges are required.
- Configurable 1-64 in-flight batches and logical budget up to 512 MiB. The budget
  charges upload and device representations plus a CPU snapshot of each backing
  group (3x its bytes), a device and CPU readback only for groups with output
  (2x more), and additional image/indirect-guard storage. Read-only groups are
  neither read back nor charged for it. Driver padding, metadata, resident and
  committed memory are not inferred from these logical counters.
- At most 64 publication intervals per backing; overlapping output declarations
  are rejected. The existing memory service's 1,024-publication cap also applies.
- Timeline values cannot wrap or exceed the device's maximum outstanding value
  difference. No unbounded retries, command recording or queue inbox exists.
- Replay retains its 16 MiB file/backing and 256-record bounds and shared byte-work
  budget. Scheduler limits may reject a larger otherwise-valid synthetic fixture.

For A bindings, M mappings, O operations, G backing groups and B transferred bytes:
admission is O(A log M + A log A + O log G + B), with bounded access kinds per
operation. Metadata is O(A + O), backing storage O(B). Each poll retires K completed
prefix entries and performs their readbacks/publications; no scan of unrelated
allocations is needed. Batch resources use a BTreeMap, so sealing/retiring costs
O(log Q + R), for Q <= 64 live batches and R created/destroyed objects. The
diagnostic retained-object count scans at most Q entries, outside normal polling.

Logical credit growth tests measure 4/16/64 batches: respectively 4/16/64 driver
prepares and retirements, 1,280/5,120/20,480 peak logical bytes, then zero live
credits/publications. Operation tests at 16/64/256 transforms generate exactly
16/64/256 dependency records with a fixed 16-byte input. No timing threshold is
used to claim this algorithmic bound. #36's global object-count issue and #37's
coarse whole-backing versions remain separate.

## Validation and reproduction

The implementation was developed on Windows x64, Rust 1.98.1, NVIDIA GeForce RTX
5090, driver 617.42, Vulkan API 1.4.351. The validation layer is from Vulkan SDK
1.4.363.1, with core validation, synchronization validation and shader-access
heuristics requested. Existing negative controls must detect their known hazards
before the acceptance harness reports a pass. GPU validation is not enabled by
silently overriding a failed setup.

The new shaders (`guard.comp`, `schedule.comp`, `schedule.vert`) are built like the
existing ones, with the [development guide](NEONWAKE_DEVELOPMENT.md)'s command:
`glslc --target-env=vulkan1.3 -O` from Vulkan SDK 1.4.363.0 (shaderc v2026.4),
then `spirv-val --target-env vulkan1.3` (SPIRV-Tools v2026.4, `ef96ed76`). The
same SDK reproduces the existing binaries byte-for-byte. They use only the Shader
capability; the compute workgroups use literal LocalSize. Shader sources and
binaries are self-authored and committed together.

With a local SDK, set `VK_LAYER_PATH` to its `Bin` directory on Windows for that
command session. A copy-only SDK installation is sufficient; no registry or global
PATH changes are needed. Reproduction commands:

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
cargo test -p nw-vulkan --locked bounded_growth -- --nocapture
cargo run --locked -p neonwake -- replay fixtures/synthetic/compute-alias.nwfix
cargo run --locked -p neonwake -- replay-gpu fixtures/synthetic/compute-alias.nwfix --device 0
```

Hardware tests cover compute-to-compute across command/submission batches,
compute-generated vertices and indirect draw arguments, indirect dispatch, image
publication, guard bytes, unmap while pending, independent backings in flight,
100 reuse epochs on one device, and invalid indirect arguments without publication.
A hardware test checks that extra dispatches and draws add only their per-batch
objects. Six injected preparation failures exercise real Vulkan resources,
including a mapped upload failure. An injected invalidate failure after actual completion
closes guest memory and retires completed resources. An injected unknown result
for a real submission keeps the device quarantined. Model tests additionally
cover unknown submission, device/query loss, truncated output, stale tokens,
capacity, reversed/contended backing acquisition, teardown failure and shutdown.
Injected device loss is not evidence of recovery from a real driver loss.

Six temporary mutations were each detected by the corresponding tests: premature
completion, stale version acceptance, early retirement, incorrect atom alignment,
swallowed finalization failure and missing hazard dependencies. Only CPU/model
tests ran against unsafe lifetime/order mutations; originals were restored before
GPU stress. Test results and CI revision are recorded with the implementation PR.

Final local source revision `a56c1aacc0962ce944e2e340595c3713c5a188c4`:

| Check | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Workspace debug | 349 | 0 | 8 |
| Workspace release | 349 | 0 | 8 |
| Vulkan + replay, debug, including hardware tests | 54 | 0 | 0 |
| Vulkan + replay, release, including hardware tests | 54 | 0 | 0 |

Formatting, check, build, warnings-denied Clippy and all six SPIR-V validations
passed. The three new SPIR-V binaries reproduce byte-for-byte from their sources.
The eight hardware tests excluded from ordinary workspace runs were explicitly
included in both GPU runs above; they are not missing acceptance results.

At source revision `1bcbb4f6`, all seven memory/Vulkan/replay test executables ran
100 times with ignored hardware tests included, serially: 700 executable runs,
9,200 passed tests, zero failures or ignored tests. Each repetition includes 100
reuse epochs on one persistent scheduler/device. The later source change only
rejects invalid scheduler configuration before device creation, with an additional
CPU-only test; final debug/release and GPU checks above include that change.

This GPU exposes no noncoherent host-visible memory type. Actual noncoherent
hardware and a second GPU vendor therefore remain untested. Alignment/tail/overflow
rules and the production cache-call path are tested separately. Validation has
alias/host-access blind spots; exact byte comparisons and ownership tests remain
necessary. No private title data was used and no game was launched. Actual guest
commands/shaders, first-access residency, broader alias/image conversions,
native CPU interception and all title gameplay/performance gates remain #4-#6,
#17/#19/#21 and the [playability contract](PLAYABILITY.md).

## Integration with concurrent work

The inspected heads of Joao's #38-#41 are recorded in the research plan. None was
merged or overwritten here. The GPU report adds its own canonical execution evidence
without changing the existing CPU submission schema; reconcile with #38's final
report format on integration. #39's failure work and this scheduler's fault tests
must both remain. `Gpu::enqueue` is separate from the existing synchronous submit
helper, and draw recording shares the existing image/pipeline helpers.

This PR has one fault-injection mechanism, the test-only counter in
`schedule_driver::checkpoint()`: every call counts, and call number `at` fails
with `ERROR_OUT_OF_DEVICE_MEMORY`. #39 (`ddba80a2`, unmerged) adds another one,
`gpu::injected(Call)`, which fails the next call of a named kind once. Whichever
merges second must fold the two into #39's, keeping both kinds of test:

1. Move the counter into #39's `FAULT` in `gpu.rs` as a second mode, for example
   `Option<Fault>` with `Fault::Call(Call, vk::Result)` and `Fault::Nth(at,
   count)`. `injected(call)` counts every call and, in `Nth` mode, fails call
   `at` with `ERROR_OUT_OF_DEVICE_MEMORY`.
2. Replace each `checkpoint()` call with `injected(..)`: `Gpu::allocate` uses
   #39's existing `Call::Allocate`, which is at the same point, and must not
   call both; the flush in `upload` and the invalidate in `download` use new
   `Call::Flush` and `Call::Invalidate`; the descriptor pool and update in
   `check::record_dispatch` use a new `Call::Descriptor`.
3. `Gpu::enqueue`'s check after a real submission becomes a new
   `Call::Submitted`, whose failure keeps today's meaning: an unknown result
   (`ERROR_UNKNOWN`) for work that was submitted. #39's `Call::Submit` fails
   before submitting, so it can't be reused here.
4. Delete `checkpoint()` and its thread-local, and make the scheduler fault tests
   set `Fault::Nth` and read the count back from it.

#41's presentation lifetime and fallible-finalization findings remain with that
PR. Rendering completion is not presentation completion. #40/#41 CLI changes need
normal merge review. #42's identical nonblocking read-lease API is already included
here as the small prerequisite; its loader/executor changes remain on that PR.
Independent review of costs, unsafe ownership and integration is required before
merge. Required missing evidence must remain visible rather than closing #22 by
claiming title playability.
