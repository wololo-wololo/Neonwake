# Issue #22: GPU scheduling, visibility and deferred lifetime

Status: **implementation present; see [GPU scheduling](GPU_SCHEDULING.md) for the
implemented contract, validation and remaining integration limits**. The design
below preserves the original researched plan and is not itself a test report.
Research snapshot: 2 December 2026. Issue: [NW-21 / #22][issue22].
Base: `7023775a05be69b57e6090d82ba952889a84fba7` (`main`).

## 1. Decision and completion boundary

Build a bounded, single-queue scheduler that connects canonical guest memory to
actual Vulkan execution. Its first vertical slice is:

**CPU writes alias A -> GPU reads and modifies that backing -> actual completion
-> CPU reads the result through alias B.**

Prove ownership, visibility and retirement before increasing concurrency. Then
cover every #22 acceptance path: compute-to-compute, compute-to-draw,
image-to-CPU and producer-to-indirect commands, including failures and reuse.
Do not stop at a successful buffer copy or a model-only completion token.

This enables correct streaming, GPU-generated work, CPU/GPU state exchange and
long sessions. It does not by itself establish target boot, correct guest shader
translation, image formats, input/audio, progression, saves or playable frame
delivery. Those remain governed by [PLAYABILITY.md](PLAYABILITY.md).

The decisions below are proposed Neonwake architecture informed by public sources
and repository inspection. They are not claims about unobserved target workloads.
No private title files were opened, no title was launched, and no new GPU or
runtime tests were executed in this planning pass. No completion gate is newly
passed by this document.

## 2. Baseline, dependencies and teammate coordination

The issue lists #3, #18 and #20 as dependencies. They gate integrated acceptance;
independent synthetic scheduler development can begin now.

| Area | Inspected state | Consequence for #22 |
| --- | --- | --- |
| `nw-memory`, [memory contract](MEMORY_CONTRACT.md) | Canonical backing IDs, mapping generations, whole-backing content versions, CPU leases and staged publication | Reuse this authority. Never add another authoritative byte store in replay or the scheduler. |
| Publication | One external producer per backing; a submitted token survives owner drop as pending; maximum 1,024 pending publications | Publication reserves memory but does not prove Vulkan completion. Multiple GPU operations need an explicit ownership epoch. |
| `nw-vulkan/src/gpu.rs` on main | One-check resource owner, one fence, submit followed immediately by a wait; conservative retention on unknown completion | Useful tested primitives, not an asynchronous lifetime manager. Extract reusable ownership carefully rather than duplicating it. |
| Device creation | Enables synchronization2 and dynamic rendering; discovery checks timeline support, but this creation path does not enable it | Explicitly query and enable timeline semaphore support before using a timeline. Capability reporting alone is insufficient. |
| `nw-replay` | Independent model storage; no `nw-memory` dependency | Connect real replay to canonical memory and preserve the old model only as an independent oracle. |
| `nw-gpu` / #19 | Bounded packet framing, not a complete queue interpreter | Host-authored operations can prove #22 first. Guest waits, cache operations and release events require separately evidenced translation. |
| #21 | Guest compiler vertical slice still incomplete | Use self-authored shaders for scheduler tests; do not make those tests depend on completed guest compilation. |
| #42 / #17 | Open, reviewed-ready loader/execution contribution at `16647e56`; includes nonblocking shared `try_lease_read` | Reuse after integration. If needed earlier, isolate this small API with its tests and review; do not copy the whole loader branch. |
| #36 / #37 | Object-count budgeting and coarse version/invalidation follow-ups | Bound scheduler objects now. Keep whole-backing versions initially; these issues remain visible rather than being silently declared solved. |

Joao owns the current #20 backend and #3 replay work. Open PR snapshot:

| PR | Head | Work to preserve |
| --- | --- | --- |
| [#38][pr38] | `c0cd9a20899fa12269c37f13e9f543c512790270` | Per-submission replay generation reporting, including partial failure |
| [#39][pr39] | `ddba80a2c4f466e6525297a6dc5e51a38fce0c7f` | Vulkan allocation/submit/wait failure injection and cleanup checks |
| [#40][pr40] | `4e8ddc9810c3891198b0ac51e58bcb134c1eccec` | Sanitized playability evidence matrix |
| [#41][pr41] | `0d1bdd52cca1803dfee4fabcc2ae096be5357b0e` | Presentation, resize/minimize/restore and readback; stacked on #39 |

Proposed division: our #22 work owns admission, canonical-memory handoff,
completion states and retirement; Joao's backend remains the Vulkan resource and
presentation implementation. Jointly review the narrow submit/poll/readback/error
interface before the backend refactor. This is a proposed division, not a claim
that new assignments have been agreed. No messages or assignments were changed.

At the inspected #41 head, `Presenter::run` returns success statistics before
`Drop` performs its last `device_wait_idle`; that failure cannot change the returned
result. Require fallible finalization before reporting success. Presentation
retirement also needs its own proof, not an assumption that a render fence covers
presentation. Keep that correction with the presentation work. #40 and #41 both
change CLI integration, so reconcile their final merged interfaces before adding
new scheduler commands. Recheck all heads before implementation integration.

## 3. Research findings that determine the design

### Ordering and barriers

Single-queue submission order defines synchronization scopes; it does not itself
establish execution or memory dependencies. Timeline values cannot substitute for
the required barriers between dependent operations. RAW and WAW hazards require
memory dependencies; WAR needs execution ordering. [S1][sync]

Use synchronization2 and an explicit resource-access record per operation. Begin
with conservative, valid scopes on the selected graphics/compute queue, then
narrow only with evidence. Never infer the consuming stage from a buffer's name.
The initial supported access matrix is based on Khronos examples [S2][examples]:

| Producer | Consumer | Required stage/access pair, abbreviated |
| --- | --- | --- |
| Compute storage write | Compute storage read/write | `COMPUTE_SHADER/SHADER_WRITE -> COMPUTE_SHADER/SHADER_READ|SHADER_WRITE` as applicable |
| Compute storage write | Vertex fetch | `COMPUTE_SHADER/SHADER_WRITE -> VERTEX_ATTRIBUTE_INPUT/VERTEX_ATTRIBUTE_READ` |
| Compute storage write | Shader storage/uniform read | Actual consuming shader stage with `SHADER_READ` or `UNIFORM_READ` |
| Compute-generated arguments | Indirect draw/dispatch | `COMPUTE_SHADER/SHADER_WRITE -> DRAW_INDIRECT/INDIRECT_COMMAND_READ` |
| Copy into a buffer | Shader access | `COPY/TRANSFER_WRITE -> actual shader stage/required shader access` |
| Color attachment write | Image copy | `COLOR_ATTACHMENT_OUTPUT/COLOR_ATTACHMENT_WRITE -> COPY/TRANSFER_READ`, with the image transition |
| Readback copy | Host read | `COPY/TRANSFER_WRITE -> HOST/HOST_READ`, then completion wait and cache handling |

Use the full `VK_PIPELINE_STAGE_2_*_BIT` / `VK_ACCESS_2_*_BIT` constants in code.
A resource consumed both indirectly and by a shader needs both scopes. A broad
memory barrier does not perform an image layout transition. Track layouts by
image generation, aspect, mip and layer. A transition from `UNDEFINED` discards
previous contents; use it only when those contents are genuinely disposable.
Keep queue-family indices explicit; the first scheduler uses one family and
does not manufacture ownership transfers. [S3][imagebarrier]

### Completion tokens

Enable the timeline feature in device creation, not only discovery [S4][timelinefeature].
Use one device-signaled retirement timeline per scheduler/device epoch. Signal at
`ALL_COMMANDS` initially so the token covers the whole batch; semaphore stage masks
limit the signal/wait scopes [S5][submitinfo].

Opaque tokens carry device epoch, queue identity and monotonic value. Only a
successful driver observation of the matching device timeline can advance GPU
completion. A newer counter can be observed on the next poll; never interpret a
failed query's output [S6][counter]. Do not expose host signaling of this timeline
as a shortcut for cancellation or guest events. Model tokens must be distinguishable
from production completion evidence.

Check timeline overflow and `maxTimelineSemaphoreValueDifference` before admission
[S7][timelineproperties]. Do not submit a wait whose required signal can only be
issued later behind that wait on the same queue. Guest dependency resolution must
reject a cycle or remain pending outside the Vulkan queue, with bounded storage.

### Unified-memory semantics on PCs

Preserve one logical backing with explicit RAM/VRAM representations. An integrated
GPU or `HOST_COHERENT` allocation does not remove ownership or execution-order
requirements. Start with staged uploads/readbacks for both UMA and discrete GPUs;
zero-copy or imported host memory is a later measured optimization with a separate
lifetime and coherence proof. Never reinterpret guest virtual addresses as host
or Vulkan device addresses.

For host uploads: write the staging bytes, flush noncoherent memory, then submit.
Unmapping is not a flush. Cache operations cover complete noncoherent atoms, so
independent live slices must not accidentally share an atom. [S8][flush]

For readback: device write -> host-read memory barrier -> device signal -> host
wait -> noncoherent invalidate -> read -> canonical publication. Invalidation
alone does not wait for the GPU, and invalidating unflushed host-written bytes can
destroy their validity. Keep upload and readback ownership disjoint. [S9][invalidate]

The aligned flush/invalidate offset is allocation-relative, not slice-relative.
Compute checked floor/ceil bounds using the reported `nonCoherentAtomSize`; the
range must remain mapped and within the allocation. A final range reaching the
allocation end has a special size rule. `VK_WHOLE_SIZE` is valid only when its
mapping-end requirements are met. Test nonzero slice offsets and non-atom-sized
allocation tails, not merely whole allocations at offset zero. [S10][mappedrange]

### Failure and lifetime

Timeout is an observation that the wait did not complete, not cancellation
[S11][wait]. Retain all possibly in-use objects and publication authority. Do not
retry a possibly executed dispatch: atomics and other side effects could run twice.

Distinguish specific submission failures. `vkQueueSubmit2` returning host/device
out-of-memory guarantees unchanged referenced resource/synchronization state for
that call; device loss has different semantics. This can justify rolling back a
definitely unsubmitted batch, but not earlier successful batches. [S12][queuesubmit]

Device loss makes pending results untrustworthy. Vulkan permits certain cleanup
decisions using `DEVICE_LOST` as equivalent to success for pending/in-use state;
this is not evidence that output bytes are correct. Stop the scheduler epoch,
fail the guest session, and use a separately reviewed destruction path. Do not
publish unknown bytes, continue from stale RAM, or call every failure a mandatory
permanent leak. Unknown completion without that proof remains quarantined until
completion or process teardown. [S13][device]

Descriptor pools cannot reset until their sets' uses complete [S14][descriptorpool].
Command pools cannot reset while their buffers are pending [S15][commandpool].
Track these alongside buffers, images, views, pipelines, staging and mapping leases;
Rust scope exit or a decoded submission count is not a retirement condition.

Presentation is a separate lifetime domain. A render-completion fence does not
prove that a present operation consumed its wait semaphore. Use the supported WSI
completion mechanism, such as correctly managed per-image reuse or present fences,
and retain that distinction in shutdown. Do not route all WSI retirement through
the scheduler timeline. [S16][presentreuse]

### Validation is necessary but incomplete

The current validation documentation identifies limitations for memory aliasing,
indirectly accessed buffers, precise descriptor use and host memory races.
Therefore a clean validation log cannot prove the central unified-memory contract.
Use exact-output oracles and explicit ownership/lifetime assertions as well.
Record validation-layer versions and settings, and recheck their limitations when
running the suite. [S17][syncval]

## 4. Proposed architecture and invariants

Start with a safe scheduling module in `nw-vulkan` and a narrow backend interface
for submit, observe completion, readback and finalization. Keep its state model
testable with a deterministic fake backend and no Vulkan instance. Confine unsafe
resource operations to the existing backend ownership layer. Add `nw-memory` as
the canonical-memory dependency; `nw-memory` must not depend on Vulkan. Extract a
separate scheduler crate only if the real consumer boundary justifies it.

The integration contract, with names illustrative rather than existing APIs:

| Record | Required data/authority |
| --- | --- |
| Access intent | Backing ID, backing byte interval, mapping generation, expected content version, read/write kind, consuming stage/access and representation |
| Image intent | Image generation, aspect/mip/layer, prior/next layout and link to backing/format representation |
| Prepared batch | Bounded operations, validated dependencies, owned input snapshots, CPU leases/publications, staging and resource references |
| Submitted batch | Opaque completion token, immutable command/descriptor state, retained publications and last-use references |
| Retirement record | Last device use plus any remaining CPU readback/publication or presentation obligation |
| Result | Distinct admission, submission, GPU completion, publication and finalization outcomes; partial failure remains observable |

Required invariants:

1. Aliases resolve through backing identity and offset, not just guest VA or Vulkan
   handle. Remapping a VA never revives an old mapping or representation generation.
   A barrier does not copy bytes between independent buffer/image representations.
   A read must use the current representation or an explicitly completed transfer/
   conversion from it; a stale cached representation cannot satisfy the access.
2. Read-only inputs stay pinned through device consumption in the conservative
   baseline. A backing that is both input and output has one exclusive publication
   owner, not a conflicting read lease plus publication.
3. Every resource needed by a submitted batch has an owning reference until its
   actual last use completes. Readback staging additionally survives CPU copying.
4. No successful guest completion event is emitted before the visibility required
   by that event is established. Decoder progress, accepted submission, GPU completion
   and CPU visibility remain distinct reported states.
5. Unknown pointers, missing backing and unsupported accesses fail explicitly before
   submission. A declared descriptor list is not proof of all GPU-computed accesses;
   #4 must establish the reachable backing set before such workloads are admitted.
6. There are no waits, callbacks, driver calls or file operations while canonical
   memory metadata locks are held. No waiting operation retains a CPU lease that
   its producer needs to finish.
7. Versions and live object counts never wrap. Every admission path reserves its
   complete bounded host/device resources or fails without submitting partial work.

```mermaid
stateDiagram-v2
    [*] --> Prepared: validate and reserve
    Prepared --> Cancelled: never submitted
    Prepared --> Submitted: queue accepts batch
    Submitted --> Submitted: timeout, retain ownership
    Submitted --> GpuComplete: matching device evidence
    GpuComplete --> CpuVisible: invalidate and publish required outputs
    CpuVisible --> Retired: all remaining uses complete
    Prepared --> Failed: admission or known submit failure
    Submitted --> Terminal: device loss or unresolved completion failure
    GpuComplete --> Terminal: readback or publication failure
```

Read-only batches can skip publication. Resource retirement can precede unrelated
CPU work only where its own last-use proof permits it. The diagram does not imply
that a presented image has finished presentation at `GpuComplete`.

### Admission and the existing publication API

The existing API cannot acquire a publication while a read lease on the same
backing is held. Use this explicit baseline protocol for read/modify/write:

1. Resolve and normalize a bounded access set. Merge aliases by backing ID and
   classify each backing as read-only or potentially written. Validate permissions,
   ranges, generations, formats and resource counts before allocating driver objects.
2. Reserve staging/descriptor/command capacity before taking memory ownership. Under
   a temporary read lease, snapshot every input byte needed from an output backing
   and record its version. Release that lease.
3. Acquire all final ownership nonblockingly in ascending backing-ID order. For an
   output, reserve publication with the captured expected version; a concurrent CPU
   change in the snapshot gap must produce `Conflict`. For a read-only input, retain
   a read lease and snapshot its bytes. Validate every referenced mapping generation,
   including aliases not used to acquire the representative backing lease.
4. On `Busy`, conflict, stale mapping or failure, drop all unsubmitted reservations
   and release credits. Retry only through bounded backpressure outside memory locks;
   never spin while retaining a subset of the batch's backings.
5. Allocate/record using the reserved capacity. Transfer publication authority into
   the submitted-batch owner before invoking the driver. If actual submission is
   known not to have happened, explicitly cancel; otherwise preserve the authority.
6. Observe completion, validate readback lengths and expected identities, publish
   outputs, then emit the appropriate successful guest completion. Release input
   leases and retirement records only after their individual obligations finish.

This is not a new guarantee of an atomic snapshot across unrelated backings.
Guest ordering must establish any required cross-resource consistency.

Begin with one contiguous output interval per backing. For disjoint outputs, add
a small bounded range-set publication extension when implementing that fixture:
reserve once per backing, validate sorted/nonoverlapping intervals and all lengths
before copying, preserve holes, keep exclusion until all copies finish, and advance
the whole-backing version once. Check every alias's permission/generation. Do not
write a bounding interval containing stale or unproduced holes. An unimplemented
range-set case remains unsupported, not silently widened. Add this to the memory
contract with model/host differential tests before using it asynchronously.

Publication across different backings is not assumed atomic. Prepare/validate all
readbacks before publishing any, retain a precise per-output outcome, and do not
signal the batch's successful guest completion until every required output is
visible. A publication failure terminates the session; already published outputs
are reported rather than falsely rolled back. If a demonstrated guest operation
requires atomic multi-backing visibility, that requires a separately proven group
commit, not an inferred property of a loop of `publish` calls.

### GPU chains and CPU access

Keep the current one-producer-per-backing rule initially. Multiple operations
within a bounded ownership epoch may consume prior GPU outputs with barriers,
then publish final bytes once. Do not reacquire publication for every dispatch.
For the cross-submission tests, an epoch may own a bounded, fully prepared chain of
queue submissions: retain its publication through the final timeline value, and
distinguish intermediate GPU progress from CPU visibility. Reserve the complete
chain's resources before its first submission; a halfway capacity failure must not
leave an unsatisfiable wait. This exercises real GPU-to-GPU dependencies without
inserting a CPU readback between every producer and consumer.
Across epochs touching an owned backing, finish and publish the preceding epoch
before admitting the dependent one. Disjoint backings can remain in flight.

This is intentionally conservative and may stall or transfer too much. It is an
initial correctness baseline, not the final performance design. Later GPU-resident
chains must carry authority and dirty state explicitly across submissions, with
publication at observed CPU access/guest release boundaries. They must pass the
same byte and lifetime tests and measured playability budgets before replacement.

Whole-backing content versions remain correct but coarse (#37). Keep precise
declared write intervals for publication and image subresources for layout tracking;
do not confuse either with fine-grained versioning. Begin hazard tracking per
canonical backing, conservatively ordering aliases, with a bounded access-set size.
Avoid per-frame scans of every allocated backing and invalidate only representations
whose tracked backing version changed, albeit conservatively at whole-backing scope.

### Threading, shutdown and cancellation

One worker owns queue submission, command/descriptor mutation and retirement.
Use a bounded inbox. Admission never blocks while holding canonical ownership;
the worker must continue polling completions when a later batch is blocked.
Use the existing lock order: address-space metadata -> backing access in ID order
-> view/storage. A scheduler lock must not introduce the reverse path. Invoke
guest notifications outside memory and scheduler locks.

Provide fallible `finish`/`shutdown`: stop admission, cancel never-submitted batches,
drain or diagnose submitted work with bounded waits, finish publication and resource
destruction, collect validation errors, then return status. `Drop` is a last-resort
safety path and cannot establish successful finalization. Keep the instance,
loader and callback storage alive as long as quarantined device objects need them.
Quarantine consumes existing credits and stops further admission; it must not
become an unbounded allocation path through repeated retries or device creation.

After device loss, keep the canonical session closed while retiring failed
publications under a proven no-further-access condition; cancellation must not
reopen stale data to guest code. Failure cleanup and successful memory publication
are separate operations. Process teardown is the fallback for unresolved ownership,
not an automatic device-recreation-and-resume policy.

## 5. Implementation sequence and gates

Each row is a small series of focused commits. Commit meaningful working progress
with its tests and AI-assistance disclosure. Do not collapse the work into a large
backend rewrite.

| Step | Work | Gate before moving on |
| --- | --- | --- |
| 0. Contract fixtures | Freeze access records, state transitions, budgets, error classes and the teammate interface. Add fake-backend tests and an acceptance checklist linked to #22. | Tests distinguish accepted, submitted, GPU-complete, CPU-visible and retired; impossible transitions fail. |
| 1. Memory admission | Implement bounded multi-backing admission, read/modify/write snapshot-version check, rollback and canonical alias resolution. Reuse nonblocking shared leases; add bounded range-set publication with its fixture. | Model and host memory agree; races/conflicts preserve bytes; no partial ownership is retained while waiting. |
| 2. Actual round trip | Reuse backend allocation/upload/readback primitives; enable a single queue timeline; connect one authored compute batch to the same canonical memory object. | CPU alias A -> GPU mutation -> CPU alias B exact bytes, guard bytes unchanged, real completion evidence, validation active. |
| 3. All ordering paths | Implement access-derived barriers and image layout tracking. Add chained compute, compute/draw, generated indirect arguments and basic color-image readback/publication. | All four #22 ordering requirements pass exact-output checks; variants span both command buffers and submissions. |
| 4. Deferred retirement | Add bounded in-flight batches, pooled staging/descriptors/commands, per-resource last use and CPU-publication retention. Start with disjoint concurrent epochs. | Delayed completion, rapid reuse, alias remap and unmap attempts cannot reuse or free live objects. |
| 5. Failure and shutdown | Extend #39 injection coverage across admission, submit, poll/wait, invalidate, publication and finalization. Implement terminal device epoch handling. | Every failure has an observable non-success result, balanced reservations or explicit quarantine, and no deadlock or duplicate execution. |
| 6. Replay integration | Preserve #38 generation reporting and #40 evidence statuses; route a real replay through canonical memory and the scheduler. Integrate finalized #19/#21 operations when available. | Replay reports actual submitted/completed/published work and preserves partial failure; no Vec-only or host-authored result is mislabeled guest execution. |
| 7. Stress and review | Run the complete matrix below, scaling evidence and independent cost/safety review. Recheck backend/presentation integration and all issue dependencies. | Publish sanitized evidence; close #22 only when its full requirements pass. Missing hardware/integration stays untested. |

The first implementation commit should be step 0's state/ownership tests and
minimal safe model. The first hardware milestone is step 2. Steps 3-7 are required
completion work, not optional follow-ups after declaring the round trip successful.

Multiple Vulkan queues and queue-family ownership transfers are deferred until the
single-queue suite passes. Add them only for measured benefit, with explicit guest
dependency preservation, release/acquire barriers and deadlock tests. Serializing
guest queues must not hide an unsupported wait/signal semantic.

## 6. Test and evidence matrix

| Requirement | Essential adversarial cases | Pass evidence |
| --- | --- | --- |
| Canonical visibility | CPU A -> GPU B -> CPU A; partial overlaps; disjoint aliases in the same page; readonly mapping; stale mapping/version; concurrent CPU mutation in snapshot gap | Exact bytes and version changes; unrelated bytes unchanged; rejected operations submit nothing |
| Compute -> compute | RAW, WAW and WAR; multiple producers; in-batch and cross-submission chains | Deterministic reference output, emitted dependency records and no unexpected validation messages |
| Compute -> draw | Generated vertex data and shader-consumed storage; correct consumer stages | Offscreen image bytes match an authored oracle, not only a screenshot |
| Producer -> indirect | GPU writes bounded draw and dispatch arguments; zero-work and maximum permitted arguments; canary outputs | Actual indirect execution yields expected bytes; argument and backing limits checked before untrusted work |
| Image -> CPU | Basic color image, known byte packing, partial rectangle/mip/layer, untouched sentinels, image also consumed on GPU | Correct layout transitions, completed copy and exact guest-visible bytes; #6 remains responsible for target tiling/format conversions |
| Noncoherent cache handling | Nonzero staging offsets, atom boundaries, allocation tail, overflow, shared-atom rejection, coherent and noncoherent selections | Aligned-range model tests plus actual noncoherent hardware path where exposed; coherent-only hardware cannot prove that path |
| Deferred lifetime | Hold completion, saturate pools, wrap staging ring, reset descriptor/command pool, unmap/protect/free attempts, reuse VA with new generation | No premature mutation/free; expected Busy/backpressure; credits return exactly once after safe retirement |
| Completion authority | Duplicate/stale/foreign-epoch token, regressing fake counter, overflow, dropped owner, failed counter query, timeout then later completion | No invented completion, double publish or early release; pending operations remain observable |
| Failures | Each allocation/record/flush/submit/wait/invalidate/publication/finalize failure; OOM vs device lost; panic/worker exit; shutdown with CPU waiter | Exact status and resource accounting; no continued guest execution on uncertain data; no swallowed finalization error |
| Deadlock resistance | Two batches acquire reversed alias sets; CPU thread waits on GPU output; full inbox while completion is pending; same-queue wait cycle | Bounded progress/cancellation with deterministic scheduling controls, not timing luck |
| Long-running reuse | Fixed seeded sequences of aliasing, writes, reads, remaps and cancellation; repeated equivalent workloads | Stable live-object high-water marks after warm-up; zero unexpected retained operations, validation errors or byte mismatches |

For missing-barrier mutations, require the dependency oracle or validation
negative control to detect the defect; do not assume undefined hardware behavior
must produce different pixels every run. Mutate stale-version acceptance, early
retirement, missing invalidation calls and swallowed finalization errors separately.
Each must break a corresponding deterministic check. Never execute knowingly
unsafe lifetime mutations on the driver; intercept those through the fake backend.

Preserve the existing backend validation negative control. Required validation
missing or silently disabled is an unavailable/untested result, never Pass. Run
positive GPU cases with zero unexpected diagnostics; keep expected negative-control
messages separate. Hardware tests use self-authored bounded workloads, no deliberate
GPU hang or arbitrary guest shader. Model-injected device loss is not evidence of
recovery from a real driver loss.

Run all affected thread/timing tests at least 100 times as required by
[CONTRIBUTING.md](../CONTRIBUTING.md). Use deterministic handshakes for held completion
and cancellation rather than sleep-based tests. Validate on Windows and Linux;
record the GPU, driver, API, memory types, atom size, timeline limits, validation
version/settings and enabled features. Obtain a second GPU vendor before broadening
hardware claims; UMA/discrete and noncoherent coverage are separate dimensions.

Before a runtime PR, run the pinned toolchain and the CI checks:

```powershell
$env:CARGO_INCREMENTAL = "0"
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo run --locked -p neonwake -- replay fixtures/synthetic/compute-alias.nwfix
cargo run --locked -p neonwake -- --status
```

Add exact commands for the new scheduler fixtures and ignored GPU tests when they
exist; no invented CLI command is claimed to run today. Report CPU model/host tests,
shader validation, actual GPU execution, guest replay and title runs separately.
Normal CI skips GPU tests. Record exact revision, toolchain, expected/actual bytes
or counts, pass/fail/untested rows and outstanding limits.

## 7. Bounds and algorithm costs to prove

Enforce configurable limits for operations/accesses per batch, in-flight batches,
staging bytes, descriptors, command buffers, image subresources, retained resources
and retry attempts. Reserve pending capacity as well as committed capacity. Reject
overflow, oversize and unsupported feature/format requests before allocation or
guest-controlled recording. Scheduler limits do not fix #36's global object-count
gap; do not claim a whole-process budget from local credits.

Let A be accesses in a batch, M mappings, R tracked live resources, B transferred
bytes, and K records newly eligible for retirement. Target costs:

| Operation | Planned bound |
| --- | --- |
| Mapping resolution and access normalization | O(A log M + A log A) time, O(A) metadata; count split segments in A |
| Backing lookup / conservative hazard update | O(A log R) time using ordered maps, O(R + A) retained metadata |
| Upload/readback/publication | O(B) time and bounded O(B) staging; account every copy rather than hiding it in metadata cost |
| Queue append / completed-prefix removal | O(1) append and O(K) batch removal; resource-map updates add O(log R) each |
| Image subresource state | Bounded explicit entries, with limits checked before expanding mip/layer ranges |

Reference-counted resources shared across batches retire after their maximum last
use, not simply the first batch referencing them. Avoid scanning every live object
on each poll; store retirement ownership in completion order. If a ring/pool adds
fragmentation or a linear search, document and enforce its bound before acceptance.

Measure at least three increasing sizes independently, for example 16/64/256
accesses and 4/16/64 in-flight fixture batches, with declared synthetic budgets.
These are test sizes, not asserted title requirements or final defaults. Report
lookup/comparison counts, allocations, copies, staging padding, live/pending objects
and bytes. Timings are supplementary. Include contention and high-water behavior,
not just an empty scheduler. Obtain independent algorithm/unsafe-code review before
merge as CONTRIBUTING requires.

## 8. What especially matters for the target title

The target's actual queue topology, access patterns, formats, atomic usage and
working-set sizes have not been established by this research. Do not infer them
from the title's identity or from a successful synthetic frame. Before translating
an unknown synchronization packet or choosing a title-specific shortcut, collect
private evidence and reduce the relevant semantics to a self-authored fixture.

Priorities for private integration evidence, in order:

1. **Correct state transfer.** Determine which CPU reads and guest release/wait
   events require GPU-written bytes. Compare the same backing through every used
   alias and representation. False completion can corrupt simulation state even
   when rendering looks plausible.
2. **Streaming and reuse.** Exercise the fixed demanding route and transitions;
   measure outstanding work, remaps, buffer/image replacement and peak live storage.
   An old resource must never become the new object's data through VA reuse.
3. **GPU-generated work and image publication.** Inventory demonstrated indirect
   arguments, pointer-derived backing and image/buffer aliases. Connect #4-#6,
   #19 and #21 explicitly. Unknown swizzles, compression, depth/MSAA/metadata and
   cache semantics remain blockers, not zero-filled or skipped output.
4. **No lost or repeated side effects.** Test required atomics/events and failure
   boundaries without replaying uncertain dispatches. Native CPU accesses must
   participate in ownership; #17's bounded fixture executor is not already a
   general fault-mediated coherent CPU address space.
5. **Responsive, sustained execution.** Measure queue wait time, ownership stalls,
   upload/readback volume, staging pressure, pending depth and retirement latency.
   Optimize the largest measured blocker while preserving the same correctness
   oracle. Never use global idle waits per frame as the intended final design.
6. **Endurance and trustworthy recovery.** Run the actual gameplay/save/resume
   scenarios, not only replay loops. A terminal scheduler error must stop the run
   clearly; it must not be hidden by restarting counters or presenting old frames.

Use the existing frozen scenario/profile protocol in [PLAYABILITY.md](PLAYABILITY.md):
three fresh starts, progression and save/relaunch/load cycles, cold/warm runs,
three 30-minute interactive runs and a two-hour session. Its initial performance
gates include 30 FPS, frame-time p95 <= 40 ms / p99 <= 66.7 ms, no active-gameplay
interval above 250 ms, and input-response p95 <= 150 ms. These are acceptance
targets, not measured capability. Declare memory budgets per tested profile.

All title launch, control and test input must use command tools. Keep identifying
paths, captures, title data and private research in ignored local locations; public
reports use neutral scenario IDs and self-authored fixtures. Keep unknown coverage
visible. Passing #22 is necessary infrastructure, not a promise of flawless play.

## 9. Research sources and follow-up checks

Primary sources were consulted on 2 December 2026. Links using `latest` and `main`
are moving documents; record the actual SDK/layer revision in implementation
evidence and recheck relevant valid-usage rules when the backend changes. No
external implementation code was copied for this plan.

- [S1: Vulkan synchronization and submission order][sync]
- [S2: Khronos synchronization examples][examples]
- [S3: Image barrier scopes, layouts and queue-family ownership][imagebarrier]
- [S4: Timeline feature query and enablement][timelinefeature]
- [S5: Semaphore submission signal/wait stage scopes][submitinfo]
- [S6: Timeline counter queries][counter]
- [S7: Timeline value-difference limit][timelineproperties]
- [S8: Host flush semantics and atom effects][flush]
- [S9: Invalidate semantics and device-to-host dependency chain][invalidate]
- [S10: Mapped range alignment and allocation-end rules][mappedrange]
- [S11: Timeline host waits and timeout behavior][wait]
- [S12: Queue submission, failure guarantees and pending command buffers][queuesubmit]
- [S13: Lost-device semantics and destruction][device]
- [S14: Descriptor-pool reset lifetime][descriptorpool]
- [S15: Command-pool reset lifetime][commandpool]
- [S16: Presentation semaphore reuse][presentreuse]
- [S17: Synchronization validation features and limitations][syncval]

Remaining research before dependent implementation: refresh merged teammate APIs;
specify the bounded range-set publication change; verify the selected host's memory
types/timeline capabilities; establish guest release/wait/cache semantics from
permitted evidence; define image format conversions with #6; and validate native
CPU ownership interception before admitting uncontrolled native accesses. None of
these unknowns prevents the safe synthetic state model from being implemented first.

[issue22]: https://github.com/wololo-wololo/Neonwake/issues/22
[pr38]: https://github.com/wololo-wololo/Neonwake/pull/38
[pr39]: https://github.com/wololo-wololo/Neonwake/pull/39
[pr40]: https://github.com/wololo-wololo/Neonwake/pull/40
[pr41]: https://github.com/wololo-wololo/Neonwake/pull/41
[sync]: https://docs.vulkan.org/spec/latest/chapters/synchronization.html
[examples]: https://docs.vulkan.org/guide/latest/synchronization_examples.html
[imagebarrier]: https://docs.vulkan.org/refpages/latest/refpages/source/VkImageMemoryBarrier2.html
[timelinefeature]: https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceTimelineSemaphoreFeatures.html
[submitinfo]: https://docs.vulkan.org/refpages/latest/refpages/source/VkSemaphoreSubmitInfo.html
[counter]: https://docs.vulkan.org/refpages/latest/refpages/source/vkGetSemaphoreCounterValue.html
[timelineproperties]: https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceTimelineSemaphoreProperties.html
[flush]: https://docs.vulkan.org/refpages/latest/refpages/source/vkFlushMappedMemoryRanges.html
[invalidate]: https://docs.vulkan.org/refpages/latest/refpages/source/vkInvalidateMappedMemoryRanges.html
[mappedrange]: https://docs.vulkan.org/refpages/latest/refpages/source/VkMappedMemoryRange.html
[wait]: https://docs.vulkan.org/refpages/latest/refpages/source/vkWaitSemaphores.html
[queuesubmit]: https://docs.vulkan.org/refpages/latest/refpages/source/vkQueueSubmit2.html
[device]: https://docs.vulkan.org/spec/latest/chapters/devsandqueues.html#devsandqueues-lost-device
[descriptorpool]: https://docs.vulkan.org/refpages/latest/refpages/source/vkResetDescriptorPool.html
[commandpool]: https://docs.vulkan.org/refpages/latest/refpages/source/vkResetCommandPool.html
[presentreuse]: https://docs.vulkan.org/guide/latest/swapchain_semaphore_reuse.html
[syncval]: https://github.com/KhronosGroup/Vulkan-ValidationLayers/blob/main/docs/syncval_usage.md
