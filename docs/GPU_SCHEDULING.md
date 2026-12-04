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

Read-only groups are always uploaded, never imported as host memory.
[Host memory import](HOST_MEMORY_IMPORT.md) records the #111 measurements and
that decision. The import code is compiled only for that measurement, so the
scheduler cannot import. `AllocationUsage::imported_bytes` counts imports, and
a hardware test asserting that it stays zero is a tripwire for wiring one in.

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

The persistent command pool, timeline, and the three compute pipelines and fetched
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

- 1-64 bindings and 1-256 operations per admission; at most 64 MiB of summed
  binding bytes and of canonical buffer windows (8 MiB for a residency walk), room
  for a 3840x2160 8-bit draw target and its programs' buffers while every local
  buffer stays within the 2^27-byte minimum `maxStorageBufferRange`. A word
  operation's slice is at most 65535 * 256 bytes, one dispatch. Word-aligned
  ranges are required.
- Configurable 1-64 in-flight batches and logical budget up to 512 MiB. The budget
  charges upload and device representations plus a CPU snapshot of each backing
  group (3x its bytes), a device and CPU readback only for groups with output
  (2x more), and additional image/indirect-guard storage. Read-only groups are
  neither read back nor charged for it. Driver padding, metadata, resident and
  committed memory are not inferred from these logical counters.
- At most 64 publication intervals per backing; overlapping output declarations
  are normalized to their disjoint canonical byte union. Original operation views
  are retained, so overlapping writes execute in order and holes stay unchanged. The existing memory service's 1,024-publication cap also applies.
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

## Resource binding without per-dispatch allocation (#111)

`nw_vulkan::binding` binds translated modules' resources with O(1) host work
per dispatch and no descriptor pool or set created per dispatch. The #22
driver above still uses per-dispatch pools; moving it is a follow-up.

**Measurement.** The ignored `binding::measure` test records 4,096 dispatches.
Each dispatch has a distinct control record and a disjoint data range within
one of 64 buffers. Each model prepares 16 user-data words and its shader reads
the first word from the chosen transport, then writes the output and status.
One execution of each model checks every status and output word with zero
core or synchronization validation messages, including teardown. The timing
pass measures recording only, with validation disabled. Pools and command
buffers created by one run are freed before the next.

Release build of `67c636ac` on Windows x64, NVIDIA GeForce RTX 5090 (driver
617.42, Vulkan 1.4.351). Median of nine runs with the minimum in parentheses,
in nanoseconds per dispatch.

| Model | ns per dispatch |
| --- | ---: |
| New pool and set per dispatch | 669.4 (652.1) |
| Bindless array, update-after-bind, partially bound, push base | 144.9 (142.9) |
| Bindless array with pushed user data | 150.5 (148.4) |
| `VK_EXT_descriptor_buffer` | 128.8 (128.0) |
| Descriptor buffer with pushed user data | 151.7 (149.5) |

Earlier timings used overlapping writable ranges without a dependency and the
push variants read control-buffer words. They are excluded. The corrected
measurement covers one discrete GPU and is sensitive to host load.

**Decision.** Use descriptor buffers with user data in the control record.
This keeps the translated modules' set layout of a control binding followed
by plan buffers. The descriptor-buffer path recorded about 5.2 times faster
than per-dispatch pools and 11% faster than the bindless array in this workload.
Pushing user data added a command while the control record still held status.
`run_compute_batch`'s GPU test enforces the unchanged layout by running an
emitter-lowered module through the ring.

**Profile gate.** Devices without the selected binding model receive an
explicit error. `binding::check`
needs Vulkan 1.3, `bufferDeviceAddress`, `VK_EXT_descriptor_buffer` with
`descriptorBuffer`, at least one (resource) descriptor-buffer binding, and
`maxResourceDescriptorBufferRange` and
`resourceDescriptorBufferAddressSpaceSize` covering the ring. A device that
fails returns `Error::UnsupportedBinding(rejection)` naming the first missing
item. Only `check` creates the `Supported` proof that
`Features::descriptor_buffer` needs, so no device enables the model without
passing a gate. The proof does not name its device; the caller pairs it with
the device whose profile it checked, as `run_compute_batch` does. `the_gate_names_the_first_missing_requirement` enforces each
rejection. The measured device passes.

**Decision: fixed-size records retired by timeline value** — because
completion is in submission order on the single queue, so a FIFO of records
tagged with the submission's timeline value frees exactly the completed ones,
in O(1) each, as the scheduler's `poll` retires its prefix. A record holds one
dispatch's control words, at `minStorageBufferOffsetAlignment`, and its
descriptor set, at `descriptorBufferOffsetAlignment`. When every record is
live, the runner waits for the oldest value. It retires the waited prefix
before reusing records. The prefix test separately waits on an older value
after a later submission has finished, and checks that the wait reports only
the older value.

**Runner.** `binding::run_compute_batch` runs one emitter-lowered compute module
once per dispatch, each with its own user data, table and buffers. Buffers are
packed into one host buffer at aligned offsets; descriptors address ranges of it
and of the persistently mapped, host-coherent control and descriptor buffers.
Each submission binds the descriptor buffer once and sets one offset per
dispatch, then a shader-write to host-read barrier, and signals the next
timeline value; its command buffer is a sealed batch retired by that value.
Bindings of one dispatch may not alias (`Error::GuestInterface`).
The runner consumes authored snapshots and accepts only compute modules.

Costs: per dispatch O(b + c) host time for b bindings and c control words, all
bounded by the module's interface: one fixed-size `vkGetDescriptorEXT` per
binding, one control-word copy, one offsets command and the dispatch. Ring
reservation and retirement are O(1). Device memory is O(r (b + c)) for r
records, plus the packed buffers; host memory is O(d (b + c) + w) for d
dispatches and w buffer words, because every dispatch's inputs, statuses and
outputs are kept. Admission sorts the guest ranges of each dispatch to check
aliasing, so total batch host time is O(d (b log b + c) + w). A submission
adds one command buffer.

**Evidence.** `batched_dispatches_rebind_through_the_descriptor_ring` runs 256
dispatches of the `int_ops` fixture with random inputs through 16 records, 4
per submission on the RTX 5090: 64 submissions, 60 waits, 240 record reuses and
768 descriptor writes. Every third dispatch binds its output
away from its V# base, so its status must be `BINDING_BASE` and its output
untouched; this checks each status is read from its own record after
retirement. Every other dispatch's output equals the interpreter's with a zero
status. Validation reports zero messages. The authored tests also check ring
wraparound, initialized host mappings, mapped lengths and invalid batch inputs.
`records` is at most `binding::MAX_RECORDS` (65,536).

**Limits.** Synchronization validation has blind spots for accesses through
descriptor buffers. Disjoint ranges, barriers, the waited prefix and exact
output tests provide independent checks. The corrected benchmark leaves AMD,
graphics, images, samplers and RenderDoc capture outside its coverage. The
runner's wait and submit failures follow the existing `Gpu` error and
quarantine policy. Those failure paths lack dedicated fault injection here.

## Ordered guest submissions (#142)

`nw_vulkan::submission::Executor::execute(&mut scheduler, &decoded)` (or
`execute_presenting`, which also performs flips through a display) runs one
[decoded](GPU_COMMANDS.md) submission on the scheduler's queue against
canonical memory, in command order. It replaces none of the contract above.
It adds two operations and the code that turns commands into them:

- `Operation::Guest { launch }` runs a translated guest compute module. Its
  `GuestLaunch` holds the module (`Arc<Lowered>`), its control words, the
  binding of each module buffer and direct or indirect groups. Each module
  buffer is bound as an exact descriptor range of its group's buffer. A
  range the device can't bind at its V# base (offset not a multiple of
  `minStorageBufferOffsetAlignment`) is refused. Indirect groups are checked
  on the GPU by `guard.comp`'s new mode 2 (each axis at most 65,535) and read
  as the dispatch executes. The host-visible control buffer is read after
  completion: a nonzero status (`GuestStatus`) or rejected indirect groups
  (`GuestGroups`) cancel the batch unpublished, like a walk outcome, and
  leave the scheduler and memory usable.
- `Operation::Write { target, data }` writes `WRITE_DATA` and release values
  with `vkCmdUpdateBuffer`, using a transfer-write scope.

For each command, the executor:

| Command | Execution |
| --- | --- |
| `SetRegisters`, `ClearState` | None. `nw_gpu::ordered::Ordered` answers each later command's register state. |
| `Dispatch` | `Ordered::compute_launch` gives the state when the command processor reached it. The wave lowering is selected for the device, so wave64 is `Paired` on a 32-lane device and `Native` on a 64-lane one. The code is compiled through `ModuleCache`, and descriptors are read from canonical memory (`nw_shader::memory::materialize_with`). V# ranges and indirect arguments become bindings. |
| `WriteData` | `Write` |
| `Release` with data | The batch is flushed and published, then `Write`: publication across backings is not atomic, so whoever sees the release value already sees every earlier output |
| `Copy`, `Fill` | The existing `Copy` and `Fill` |
| `Release` interrupt | Reported in `Report::interrupts` once its batch, and so all earlier work, has published |
| `Event`, `Acquire` | None: every operation already waits on the conflicting accesses before it, and batches publish in order. So every command after an `Acquire` sees every write before it, which is one full memory barrier in command order: a superset of any range or cache action the packet names. Every access the executor runs is tracked by canonical backing, aliases included (device-address and other untracked accesses are refused), so no write escapes that order. |
| `Wait` | The batch is flushed and published, then the condition is checked on canonical memory. A false condition is `WaitUnsatisfied`: nothing on this queue can make it true. |
| `Draw` | `Ordered::graphics_launch` gives the modelled graphics state (see "Guest draws" below); both programs are compiled through `ModuleCache` and their descriptors read like a dispatch's, and the draw becomes `Operation::GuestDraw`. Indirect draws, incomplete triangles and a target the programs also bind are refused. A draw with no vertices or instances does nothing. |
| `Flip` | The batch is flushed and published, then the caller's display performs the flip (`execute_presenting`'s `present`) before any later command runs. Reported in `Report::flips`. A display refusal is `Error::Flip`; `execute` has no display and refuses every flip (`Unsupported`). |

Authority is per operation. Register state comes from the command's own
position. Code and descriptor words are read only after every earlier
command that writes them has published: the batch is flushed first when it
writes the code range or any descriptor word the materializer read. That
check compares canonical backing bytes, which each binding records when it
is bound, so a write through one alias flushes a read through another; it
scans at most `MAX_BINDINGS` bindings. Work the
scheduler still holds when `execute` starts (an earlier batch that timed
out, or another caller's) is published first. When a command is refused, the
batch before it is still published, as the command processor would have
executed it. Nothing after it runs. A refusal the GPU detects (`GuestStatus`,
`GuestGroups`) cancels its whole batch, so `Error::Schedule` and
`Error::Timeout` name the batch's first command: every command before the
error's `command` is published and none from it on.

Batches follow the scheduler's limits (256 operations, 64 bindings). A
new binding joins an existing batch only while its summed bindings stay
within 8 MiB. A command that needs more (a display-sized target) starts a
new batch, up to the 64 MiB admission limit. Later commands may reuse exact
already-bound ranges in that batch; another new range beyond the batching
threshold causes a flush.
An exactly repeated range shares one binding, and its write intent is
merged. A range partially overlapping one already bound flushes the batch
first, because the scheduler rejects overlapping outputs. Each batch is
admitted only after the previous one published. It snapshots canonical
bytes at admission, so a later batch can't read stale input.

Caches stay subordinate to canonical ownership. `ModuleCache` revalidates
code against canonical memory on every lookup. Each batch creates its own
pipeline per distinct module and keeps the module's `Arc` until it retires.
The pipeline is retired with the batch's other objects, after completion
(`retained_device_objects` returns to 0). Persistent pipeline caching is
#15's work (#118).

Decision: every module buffer is bound writable. The resource plan has no
per-buffer write flag, and a guest program may write any buffer it binds.
Unchanged bytes are published back, and the scheduler's version check
catches concurrent CPU writes. A read-only guest mapping therefore fails at
admission. Narrowing this needs write intent from the plan. Enforced by
`validate_operations` refusing a guest buffer binding without write.

Decision: descriptors are read live through a recording reader, not from a
snapshot. The executor knows the reads' execution point (everything earlier
has published or is checked against the batch's outputs), and a snapshot
would need the descriptor range before planning finds it. Enforced by
`ordered_dispatches_use_their_own_state_hazards_and_indirect_arguments`,
whose V#s change between dispatches.

Limits refused explicitly in this slice: images, samplers, device-address
(FLAT) accesses, deferred or bindless tables, candidate buffers, zero-length
V#s, misaligned binding offsets, `TG_SIZE_EN`/scratch/trap launches,
workgroups of more than 2^32 threads (`Wave`), draws outside the modelled
shape below, and aliased overlapping outputs across backings (scheduler
`Invalid`).

Cost, for C commands, V register values and b bindings in a batch: O(V log V)
to index the registers, O(log V) per launch, O(log b) per bound range, plus
compilation on a cache miss and the scheduler's admission per batch. A
dispatch allocates its control words and binding list, which are needed for
its operation.

`tests/submission.rs` (GPU, validation and synchronization validation on)
runs an authored frame. A `WRITE_DATA` writes the input. Three dispatches
change V#s and an addend between them: B is written then read, and A is
read then written by a later dispatch. The third dispatch takes its groups
from arguments a `WRITE_DATA` in the same submission wrote. A release
interrupt comes last. The frame runs at wave64 and wave32 on both local
devices and checks every output. The tests also check that a reused
program hits the cache and changed code recompiles, and these refusals:
an unsatisfied wait after earlier work published, rejected indirect groups
that leave nothing published and the scheduler usable, and missing launch
state after earlier work published. Eight deliberate mutations were each
caught: guest buffer accesses or indirect reads dropped from barrier
tracking, a wrong update-write stage (caught by synchronization
validation), inverted status check, no flush before a refusal, a shifted
workgroup-ID SGPR, an unknown shared-VGPR count, and a V# extent that
ignored stride.

The independent review added three checks, each with its mutation caught: a
release write publishes in its own batch after the earlier work (the frame
reports two tokens), a GPU-detected refusal names the batch's first command,
work the scheduler still held is published before `execute` reads memory
(`work_the_scheduler_still_holds_publishes_before_memory_is_read`), and a
thread count that would wrap to 64 is refused rather than wrapped.

### Guest draws

The bounded draw profile: an NGG passthrough vertex program and a pixel
program drawing triangle lists into one linear 8-bit RGBA or BGRA target,
with no depth, stencil, blending or MSAA. `nw_gpu::graphics` reads that
state from the registers as they stood at the draw and refuses every field
outside it by name (`docs/GPU_COMMANDS.md`, Guest draws).
`Operation::GuestDraw { draw }` indexes a `GuestDraw`: both stages' modules,
control words and buffer bindings, the target binding and size, the Vulkan
viewport and scissor, cull state, vertex and instance counts and an optional
16- or 32-bit index binding. The driver records it with `draw.rs`:

1. The pipeline is made once per batch for each module pair and cull state,
   after `guest::graphics_support` (for a mesh module, `mesh::check` and
   `guest::mesh_pixel_support`) and the descriptor limits accept both
   modules with the features enabled at device creation. It retires with
   the batch.
2. The draw renders into the batch's `R32G32B32A32_UINT` color image (the
   raw bits of the pixel program's export) and `D16` image, over a render
   area equal to its scissor, which the load op clears to 0 and depth 1.0.
   Every fragment writes depth 0 (test `ALWAYS`, viewport depth range 0..0),
   so depth 0 marks the pixels the draw covered.
3. `resolve.comp` samples both images over the scissor rectangle (8x8
   groups) and writes each covered pixel's converted bytes into the target.
   Uncovered pixels keep their bytes.
4. Vertex and pixel buffers use a `VERTEX_SHADER | FRAGMENT_SHADER` storage
   scope (`GraphicsReadWrite`), indices an `INDEX_INPUT` scope (`IndexRead`),
   and the target a compute scope. Each draw's control buffers join the
   batch's statuses.

Decision: a batch's draws share one color and one depth image, sized to the
right and bottom edges of referenced, validated draws' scissors. Admission
stores this checked extent in `Plan`; budget accounting and allocation use
the same value. Unused draw records cannot select image allocations, and
the resolve reads them as sampled images rather than through buffer copies.
The images are not guest bytes, so they are kept out of the binding limit
and charged once per batch to the scheduler's logical budget (18 bytes a
pixel); the budget, not a pixel cap, bounds a target. Each draw's first
barrier discards the images (`UNDEFINED`) after the previous resolve's reads
(compute source stage), and its last makes its writes visible to the
resolve's sampled reads. At 1024x1024, 1920x1080 and 3840x2160, a second
draw into the target with an offset scissor reuses the images in the same
batch, and every pixel is exact; a further draw into a small target joins
that batch at 1024x1024 (4 MiB) and starts its own after a display-sized
target (over the 8 MiB batching limit). An empty scissor records no resolve,
and the draw after it still reuses the images. Enforced by
`display_sized_targets_are_drawn_exactly` (batch counts asserted) and the
`scissored`, `empty scissor` and `culled reuse` cases of
`guest_draws_write_exactly_the_covered_pixels`.
Rejected: per-target intermediates (memory grows with the draw count),
tiling the draw (it would run the vertex program, which can write memory,
more than once) and writing the target directly as a storage image (the
target is guest bytes in a buffer, and the conversion must be the host's own
explicit conversion profile, below).

Decision: a covered pixel converts each 32-bit float export (the modelled
`SPI_SHADER_32_ABGR` format) to UNORM8 as D3D11 functional spec 3.2.3.6
FLOAT -> UNORM states: NaN gives 0, values clamp to [0, 1] (+inf to 255,
-inf and -0.0 to 0), and c * 255 rounds to the nearest integer. The
following public API and driver references inform this selected profile:
- [Vulkan fixed-point conversion](https://docs.vulkan.org/spec/latest/chapters/fundamentals.html#fundamentals-fixedfpconv): clamp
  to [0, 1], then either of the two nearest integers; implementations
  "should round to nearest", must be exact on integers, and NaN is not
  specified.
- [D3D11 3.2.3.6](https://microsoft.github.io/DirectX-Specs/d3d/archive/D3D11_3_FunctionalSpec.htm#FLOATtoUNORM): NaN to 0, clamp, c * 255, add 0.5 and
  truncate, within 0.6 ULP (`D3D11_FLOAT32_TO_INTEGER_TOLERANCE_IN_ULP`).
- AMD documents no CB conversion arithmetic in the RDNA ISA guides; the
  export only selects the format (`SPI_SHADER_COL_FORMAT`). Mesa's radeonsi
  (`si_state.c`, `si_initialize_color_surface`) sets `CB_COLOR0_INFO.ROUND_MODE`
  to 0 (round) for UNORM, SNORM and SRGB and to 1 (truncate) for float and
  integer formats, citing the register spec, and sets `SIMPLE_FLOAT` for
  every target.
`resolve.comp` computes the nearest integer exactly in integer arithmetic,
which fits the cited API rounding allowances. Those APIs do not specify the
console's fixed-function arithmetic; this is a deterministic implementation
profile, not evidence of exact console pixel agreement. Ties
cannot be told apart: the only float whose product with 255 is a half
integer is 0.5 (an exact (2k + 1) / 510 needs 255 | 2k + 1 with 2k + 1 below
510), and 127.5 gives 128 rounding half up (D3D) and half to even alike. A
`ROUND_MODE` of 1 is refused by name (`nw_gpu::graphics`), because the rule
it selects is not this one, and so is a `SIMPLE_FLOAT` of 0, because Mesa
always sets 1 and what 0 changes is undocumented; `BLEND_CLAMP` and
`BLEND_BYPASS` act only on blending, which is off. Enforced by `float_colors_convert_to_unorm8_by_the_documented_rule`:
1555 values (every k/255 and (k + 1/2)/255 across all 256 output levels with their
one-ulp neighbours, 0.5, 1/510, 2^-9, denormals, zeros, infinities, NaNs and
out-of-range values) through flat channels, compared with an independent
f64 reference that rounds half to even; and by the `CB_COLOR0_INFO
ROUND_MODE` and `SIMPLE_FLOAT` cases of `src/graphics/tests.rs`. Unverified: no real AMD
hardware output was compared; a CB that computed c * 255 + 0.5 in float32
could differ by one within D3D's tolerance next to a half integer.

Decision: coverage comes from a depth image rather than from comparing the
color with its clear value, because a program may export any bits,
including the clear value. Enforced by `guest_draws_write_exactly_the_covered_pixels`,
whose cull cases leave every sentinel pixel unchanged.

Decision: the guest's `FACE` maps directly to Vulkan's front face (0 to
counter-clockwise, 1 to clockwise), the inverse of RADV's mapping of
Vulkan's front face to `FACE`; both work in y-down framebuffer coordinates. Enforced by the four cull cases of
`guest_draws_write_exactly_the_covered_pixels`.

Decision: a draw writes its target with the resolve dispatch, so a target
a program also binds as a buffer is refused (`Resources`): the two writes
would have no defined order. Enforced by `draws_outside_the_modelled_shape_are_refused`.

Decision: a draw of a vertex count that is not a multiple of 3 is refused,
because whether the guest runs the vertex program for the vertices of an
incomplete triangle is not modelled, and the program can write memory.
Enforced by `draws_outside_the_modelled_shape_are_refused`.

A 32-bit index binding requires the device's `fullDrawIndexUint32`
feature. Index bytes may come from an earlier GPU command, so the feature
check covers any value the draw can read from the binding.

The batch holds one color and one depth image: 18 logical bytes per pixel
of its combined validated scissor extent, O(W*H) memory independent of draw
count. This is a logical charge, not physical allocation or residency.
Each draw resolves O(S) scissor pixels; raster candidate work also scales
with triangles and instances, and vertex work with vertices and instances.
Each stage binds at most 32 buffers. Dependency planning retains one access
kind per canonical group, so duplicate descriptors do not multiply barriers.
The resolve adds constant host descriptor work per draw.

A batch admits up to 2,097,152 vertex/index items, counting instances, and
67,108,864 triangle/scissor pixel candidates before culling or coverage.
These independent work caps remain unchanged when bindings grow to 64 MiB.
An over-budget draw refuses before shader compilation; cumulative work is
checked before staging backing data. These are bounds, not timing guarantees.

Output bindings are charged five times their length, in addition to shared
images and controls. A 3840x2160 target therefore charges about 315 MB
(166 MB for the target and 149 MB for the images), while 1920x1080 charges
about 79 MB. Callers need an adequate explicit budget, up to MAX_BUDGET
(512 MiB); a 64 MiB budget does not admit a full 1080p or 4K frame.

#### Full NGG programs as mesh draws (#88)

A draw whose vertex program is a full (non-passthrough) NGG program, with
the stage `GraphicsLaunch::ngg` decodes, runs as mesh draws:

1. The executor first asks the scheduler whether the device draws mesh
   shaders (`VK_EXT_mesh_shader` with `meshShader` enabled), then forms the
   draw's subgroups with `nw_gpu::ngg::subgroup`, instance by instance, from
   its indices (read on the host once every earlier writer in the batch has
   published; the draw binds no index buffer) and `nw_shader::mesh::select_mesh`
   picks `Native` or `Paired` for the device.
2. Consecutive subgroups with the same wave count form a run. Each run is
   one `GuestDraw` whose `GuestMesh` holds one `LaunchLayout` record per
   subgroup, lowered with `Lowering::Mesh` for that wave count. Every run's
   module then passes `mesh::check` against the device's queried profile
   before admission (`Error::Mesh`, naming the rejected limit, feature or
   missing subgroup operation bits).
3. The driver splits a run's records into chunks of at most
   min(`maxMeshWorkGroupCount[0]`, `maxMeshWorkGroupTotalCount`, 2^27 bytes
   of records) workgroups, each uploaded to a launch buffer of its own and
   bound at the module's launch binding, so a chunk's word indices start at
   0 and stay below `LaunchLayout::max_workgroups_per_dispatch`. Each chunk
   is a `vkCmdDrawMeshTasksEXT` into the same shared color and depth images
   in one pass, which the same resolve converts.
4. The stage's buffers use a `MESH_SHADER_EXT | FRAGMENT_SHADER` storage
   scope (`MeshReadWrite`).

Before binding a command, the builder checks its expanded operation count,
aggregate work and logical byte cost. Run 257 refuses before record construction.
A valid command that exceeds the remaining batch allowance publishes the accepted
prefix and starts a fresh batch. An intrinsically oversized command refuses after
that prefix publishes. Shared byte accounting includes canonical window holes,
provisional write intent, stage controls, launch records and combined scratch
extent. Repeated stage references count as one exact binding. No payload copies
or publication reservations are made by this estimate.

Each mesh draw holds one canonical shader read lease across its wave-count cache
variants, after prior writers publish and before new bindings commit. The lease
also blocks alias writers, so every run uses one code generation and resource plan.

The byte preflight costs O(B log B + O + R) time and O(B) metadata per attempt,
at most two attempts; B <= 64 unique bindings and O <= 256 prior operations.
Repeated prefix scans can total O(O squared) within a batch. Those enforced
bounds avoid another mutable cost cache. Initialized launch records per builder
batch are bounded by 75,890,688 bytes, with one equally bounded command being
formed alongside it; capacity rounding and compiler allocations are separate.
See SERVICE_INTEGRATION_REVIEW.md for the exact-source checks and limits.

Decision: a draw splits into runs of consecutive subgroups with the same
wave count, instance-major, because Vulkan orders a mesh draw's primitives
by workgroup and then primitive index, and the draws of a batch in
submission order: the guest's primitive order is kept, while a module
lowered for the widest subgroup would run idle waves. Enforced by
`full_ngg_programs_draw_exact_pixels_as_mesh_draws` (a rectangle drawn last
in a second run stays on top; run counts asserted).
Decision: the work bounds charge a mesh draw `T_max` vertex items and
primitives per workgroup (what its module may output), so they hold before
the records are built. Enforced by the incremental `draw_work` checks in
the executor and `validate_draw_work`.
Decision: a device without `VK_EXT_mesh_shader` refuses a full NGG draw as
`Error::Mesh` naming the extension, before any subgroup is formed; the
mesh gate reads the subgroup operations each device reports, not a
recorded profile. Enforced by
`the_mesh_gate_uses_each_devices_queried_subgroup_operations` and the AMD
iGPU's refusal in the draw tests.

What slice 1 of the mesh lowering does not model is refused by name before
anything runs: clip and cull distances, point size and point lists, POS1-4,
window-space positions, primitive parameters and wave32
(`full_ngg_draws_outside_slice_one_are_refused_by_name`).

Cost: subgroup formation is O(n) per instance for n indices; a run's records
are 2 + waves + 9·waves·64 words per subgroup, O(T) per workgroup, bounded
by the draw work limit, and charged to the batch budget. Host work beyond
that is one host-visible launch buffer and descriptor set per chunk.

The author reported exact mesh outputs on an RTX 4070 Ti SUPER with the
`Paired` lowering and a named extension refusal on an AMD integrated GPU.
These are component-branch results. Integrated-tree hardware evidence and
unverified paths are recorded in `SERVICE_INTEGRATION_REVIEW.md`.

`tests/draw.rs` (GPU, validation and synchronization validation on) draws an
authored rectangle as two triangles with an authored passthrough vertex
program that reads positions from a buffer by vertex index, and a pixel
program that interpolates its color. It checks exact pixels for listed,
instanced and 16- and 32-bit indexed draws, RGBA and BGRA targets, clamped
colors, a scissor away from the origin, zero instances and all four cull
and face combinations, the UNORM8 conversion of 1555 boundary values, and
1024x1024, 1920x1080 and 3840x2160 targets. It checks
command order: positions and indices written by `WRITE_DATA` in the same
batch just before the draws that read them, writes around the draws, a
second draw over the first, and a flip in the same command buffer showing
them. It reads 100 frames concurrently without a torn frame. A nonblocking
`Memory(Busy)` refusal must leave scheduler statistics and pending publication
unchanged before one fixture retry with the reader gated; runtime operations
are not retried. It also checks refusals: 8-bit indices, an incomplete triangle, a target bound as a
program buffer (exactly or in part) and missing state. The author reported
passing the nine passthrough cases on an NVIDIA RTX 4070 Ti SUPER and AMD
integrated GPU with core and synchronization validation. Mesh cases and
capability refusals are described above. Integrated-tree acceptance is recorded
separately in `SERVICE_INTEGRATION_REVIEW.md`.

Before the shared images, ten deliberate mutations were each caught: the
vertex stage dropped from the graphics storage scope and a shader scope for
index reads (both by synchronization validation), the copy-to-resolve
barrier never reaching compute (synchronization validation), the front face
inverted, depth cleared to the covered value, the resolve status ignored,
the target alias check dropped, 16- and 32-bit indices swapped
(validation), the viewport's y flipped, and the guard-band refusal inverted
(`src/graphics/tests.rs`). The copy barrier and the status are gone.

With them, ten more were each caught: rounding by truncation, NaN giving
255 and the below-2^-9 cutoff moved up one exponent (all three by
`float_colors_convert_to_unorm8_by_the_documented_rule`), the pass's first
barrier without the compute source stage (synchronization validation in
the three tests with two draws in a batch), the images' read barrier aimed
at the fragment stage (synchronization validation), the image extent taken
from the scissor's size without its offset (validation, the `scissored`
case), the 8 MiB batching limit applied to a command's own batch (the
3840x2160 draw refused), the `ROUND_MODE` refusal dropped
(`src/graphics/tests.rs`), a word operation's slice allowed one 256-byte
block past one dispatch (`word_slices_fit_one_dispatch`) and a walk
admitted up to 64 MiB (`a_walk_keeps_its_eight_mib_admission_bound`).

## Integration with concurrent work

The integration branch combines Joao's #38-#41 and #42-#44 with merge commits,
preserving their authors and failure coverage. CPU and GPU replay use #38's v2
changed-backing generation schema; GPU entries exclude external CPU writes and
retain completed writes on partial failure. #40 matrix and #41 presentation CLI
commands coexist with GPU replay and authored guest execution.

Presentation now uses explicit retirement fences and fallible finalization.
Rendering completion alone is not presentation retirement. The identical #42
read-lease API is shared with the loader and executor. See
[integration and coherent aliases](INTEGRATION_COHERENCE.md) for combined evidence,
limits and remaining integration gates. Independent cost/ownership review is
required before main merge; title playability remains unverified.

The integrated failure mechanism lives in `gpu::FAULT`: named `Fault::Call`
failures, counted `Fault::Nth` failures, and invalid timeline `Fault::Counter`
samples share one test-only state. `injected` covers allocation, flush, invalidate,
descriptor setup, submission/wait and presentation/finalization. `Submitted`
occurs after a real enqueue and preserves unknown-completion quarantine; it is
separate from the pre-submit failure. No environment variable enables injection.
A raw completion sample below the last observation or above the last accepted
submission quarantines the device before it can clear its in-flight state.

Rendering completion is not presentation completion. `Scheduler::set_observer`
reports each publication with the canonical version it created for every output
backing, so a consumer such as a guest flip (#144,
[GUEST_PRESENTATION.md](GUEST_PRESENTATION.md)) can read exactly that version
before any later publication. `Scheduler::set_cancellation_observer` reports, in
the same order, each submission cancelled without publishing because of its walk
or guest outcome, so a consumer waiting for it learns the outcome even after
`status` has forgotten it. The CLI keeps #40's `matrix` and #41's
`vulkan-present` beside `replay-gpu`. #42's identical nonblocking read-lease API
is already included here as the small prerequisite; its loader/executor changes
remain on that PR. Independent review of costs, unsafe ownership and
integration is required before merge. Required missing evidence must remain
visible rather than closing #22 by claiming title playability.
