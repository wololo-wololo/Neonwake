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
| `Event`, `Acquire` | None: every operation already waits on the conflicting accesses before it, and batches publish in order |
| `Wait` | The batch is flushed and published, then the condition is checked on canonical memory. A false condition is `WaitUnsatisfied`: nothing on this queue can make it true. |
| `Draw` | `Ordered::graphics_launch` gives the modelled graphics state (see "Guest draws" below); both programs are compiled through `ModuleCache` and their descriptors read like a dispatch's, and the draw becomes `Operation::GuestDraw`. Indirect draws, incomplete triangles and a target the programs also bind are refused. A draw with no vertices or instances does nothing. |
| `Flip` | The batch is flushed and published, then the caller's display performs the flip (`execute_presenting`'s `present`) before any later command runs. Reported in `Report::flips`. A display refusal is `Error::Flip`; `execute` has no display and refuses every flip (`Unsupported`). |

Authority is per operation. Register state comes from the command's own
position. Code and descriptor words are read only after every earlier
command that writes them has published: the batch is flushed first when it
writes the code range or any descriptor word the materializer read. Work the
scheduler still holds when `execute` starts (an earlier batch that timed
out, or another caller's) is published first. When a command is refused, the
batch before it is still published, as the command processor would have
executed it. Nothing after it runs. A refusal the GPU detects (`GuestStatus`,
`GuestGroups`) cancels its whole batch, so `Error::Schedule` and
`Error::Timeout` name the batch's first command: every command before the
error's `command` is published and none from it on.

Batches follow the scheduler's limits (256 operations, 64 bindings). A
command joins a batch only while its summed bindings stay within 8 MiB; a
command that needs more (a draw into a display-sized target) gets a batch of
its own, up to the 64 MiB admission limit.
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

The smallest exact draw: an NGG passthrough vertex program and a pixel
program drawing triangle lists into one linear 8-bit RGBA or BGRA target,
with no depth, stencil, blending or MSAA. `nw_gpu::graphics` reads that
state from the registers as they stood at the draw and refuses every field
outside it by name (`docs/GPU_COMMANDS.md`, Guest draws).
`Operation::GuestDraw { draw }` indexes a `GuestDraw`: both stages' modules,
control words and buffer bindings, the target binding and size, the Vulkan
viewport and scissor, cull state, vertex and instance counts and an optional
16- or 32-bit index binding. The driver records it with `draw.rs`:

1. The pipeline is made once per batch for each module pair and cull state,
   after `guest::graphics_support` and the descriptor limits accept both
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
right and bottom edges of every draw's scissor (`schedule::draw_extent`), and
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
`scissored` and `empty scissor` cases of
`guest_draws_write_exactly_the_covered_pixels`.
Rejected: per-target intermediates (memory grows with the draw count),
tiling the draw (it would run the vertex program, which can write memory,
more than once) and writing the target directly as a storage image (the
target is guest bytes in a buffer, and the conversion must be the host's own
exact one, below).

Decision: a covered pixel converts each 32-bit float export (the modelled
`SPI_SHADER_32_ABGR` format) to UNORM8 as D3D11 functional spec 3.2.3.6
FLOAT -> UNORM states: NaN gives 0, values clamp to [0, 1] (+inf to 255,
-inf and -0.0 to 0), and c * 255 rounds to the nearest integer. The
primary sources agree on the rule but not on exactness:
- Vulkan, "Conversion from Floating-Point to Normalized Fixed-Point": clamp
  to [0, 1], then either of the two nearest integers; implementations
  "should round to nearest", must be exact on integers, and NaN is not
  specified.
- D3D11 3.2.3.6 (which D3D12 keeps): NaN to 0, clamp, c * 255, add 0.5 and
  truncate, within 0.6 ULP (`D3D11_FLOAT32_TO_INTEGER_TOLERANCE_IN_ULP`).
- AMD documents no CB conversion arithmetic in the RDNA ISA guides; the
  export only selects the format (`SPI_SHADER_COL_FORMAT`). Mesa's radeonsi
  (`si_state.c`, `si_initialize_color_surface`) sets `CB_COLOR0_INFO.ROUND_MODE`
  to 0 (round) for UNORM, SNORM and SRGB and to 1 (truncate) for float and
  integer formats, citing the register spec, and sets `SIMPLE_FLOAT` for
  every target.
`resolve.comp` computes the nearest integer exactly in integer arithmetic,
which every source allows (Vulkan's either neighbour, D3D's 0.6 ULP). Ties
cannot be told apart: the only float whose product with 255 is a half
integer is 0.5 (an exact (2k + 1) / 510 needs 255 | 2k + 1 with 2k + 1 below
510), and 127.5 gives 128 rounding half up (D3D) and half to even alike. A
`ROUND_MODE` of 1 is refused by name (`nw_gpu::graphics`), because the rule
it selects is not this one, and so is a `SIMPLE_FLOAT` of 0, because Mesa
always sets 1 and what 0 changes is undocumented; `BLEND_CLAMP` and
`BLEND_BYPASS` act only on blending, which is off. Enforced by `float_colors_convert_to_unorm8_by_the_documented_rule`:
79 values (every k/255 and (k + 1/2)/255 near 0, 127.5 and 255 with their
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

Cost: a batch whose draws' scissors reach W by H pixels holds one
16-byte-per-pixel color image and one 2-byte-per-pixel depth image, 18·W·H
bytes in all, O(W·H) memory per batch however many draws it has (before:
36 bytes a pixel per draw). A draw with an S-pixel scissor clears, draws and
resolves O(S) pixels on the GPU, and its host work is O(1) beyond the
dispatch path's (one descriptor set for the resolve). The target itself is a
binding, charged five times its 4·W·H bytes like any output. A 3840x2160
batch charges about 315 MB (166 MB for the target, 149 MB for the images),
so it needs a scheduler budget near the 512 MiB maximum; a 1920x1080 one
about 79 MB. That is about 38 bytes a pixel, so a 64 MiB budget (the replay
tool's and the nw-exec service tests') draws at most about 1.7 million
pixels a batch: a caller that draws display-sized frames passes a budget up
to `MAX_BUDGET`.

`tests/draw.rs` (GPU, validation and synchronization validation on) draws an
authored rectangle as two triangles with an authored passthrough vertex
program that reads positions from a buffer by vertex index, and a pixel
program that interpolates its color. It checks exact pixels for listed,
instanced and 16- and 32-bit indexed draws, RGBA and BGRA targets, clamped
colors, a scissor away from the origin, zero instances and all four cull
and face combinations, the UNORM8 conversion of 79 boundary values, and
1024x1024, 1920x1080 and 3840x2160 targets. It checks
command order: positions and indices written by `WRITE_DATA` in the same
batch just before the draws that read them, writes around the draws, a
second draw over the first, and a flip in the same command buffer showing
them. It reads 100 frames concurrently without a torn frame (a frame whose
batch admission meets the reader's lease, `Memory(Busy)`, has published
nothing and is submitted again; without that retry the test failed 10 of
100 runs before this change and 7 of 100 after it), and checks
refusals: 8-bit indices, an incomplete triangle, a target bound as a
program buffer (exactly or in part) and missing state. All six tests pass
on both local devices (NVIDIA RTX 4070 Ti SUPER and the AMD iGPU).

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

#38-#41 are merged into `main`, and this branch merges them:

- **Report format (#38):** GPU replay fills each submission's `generations`
  as CPU replay does: the backings whose canonical version changed during it,
  with the new version. `GpuEvidence::generations` still records every
  backing's version after each submission.
- **One fault-injection mechanism (#39):** `gpu::injected(Call)` is the only
  one. `gpu::FAULT` holds a `Fault`: `Fault::Call(call, result)` fails the
  next call of that kind once, as #39's tests use it, and `Fault::Nth { at,
  count }` counts every call and fails call `at` with
  `ERROR_OUT_OF_DEVICE_MEMORY`, as the scheduler's tests use it. The former
  `schedule_driver::checkpoint()` sites became `Call::Allocate` (already at
  that point), `Call::Flush`, `Call::Invalidate`, `Call::Descriptor` and, after
  a real submission in `Gpu::enqueue`, `Call::Submitted`, whose failure still
  means an unknown outcome. #39's `Call::Submit` fails before submitting, so it
  isn't reused there.
- **Unknown completion (#41):** `Gpu::mark_unknown` also sets `uncertain`, so a
  later `completed` can't declare the device idle, and `wait_idle` keeps
  `in_flight` set for an uncertain submission. `Gpu::enqueue` is separate from
  the synchronous submit helper, and draw recording shares the existing
  image/pipeline helpers.

Rendering completion is not presentation completion. The CLI keeps #40's
`matrix` and #41's `vulkan-present` beside `replay-gpu`. #42's identical nonblocking read-lease API is already included
here as the small prerequisite; its loader/executor changes remain on that PR.
Independent review of costs, unsafe ownership and integration is required before
merge. Required missing evidence must remain visible rather than closing #22 by
claiming title playability.
