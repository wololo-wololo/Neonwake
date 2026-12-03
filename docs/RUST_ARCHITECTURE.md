# Fresh Rust runtime: research and architecture

The primary goal is to make the target title playable on Windows x86-64 PCs through
a Rust-based PS5 translation layer. This architecture serves that single-title goal;
general-purpose compatibility is outside scope. The [playability contract](PLAYABILITY.md)
is the integrated acceptance standard, including gameplay progression, save/load,
responsive input, fidelity and sustained performance. Synthetic and replay results
are intermediate evidence only.

Decision date: **1 December 2026**. Status: selected implementation direction, not a
validated emulator. The user selected a fresh Rust runtime, with KytyPS5 retained in
Git history. The bootstrap CLI, instruction/packet inspection, and
[CFG/SSA shader pipeline](SHADER_COMPILER.md) are implemented. GPU emission and
execution remain separate gates.

The [RPS5E reuse review](RPS5E_REUSE.md) records a pinned Rust reference and the
shader compiler and PM4 components now adapted into this workspace. Reusing these components keeps
the Rust direction and canonical-memory contract; it does not adopt that project's
runtime globals, memory ownership, compatibility claims or GPU fallback policies.

## Decision and difference from KytyPS5

Build the runtime and graphics stack in Rust. Use Vulkan directly through `ash`.
Develop the guest execution path and standalone GPU replay path independently, then
join them through explicit submission and memory contracts. Do not retain a C++
renderer, shader translator or loader as a hidden production dependency.

This changes architecture, not just syntax: one canonical guest-backing model;
typed addresses and generation-tagged handles; explicit GPU completion ownership;
an emulator-specific shader IR; bounded command decoding; and strict failure on
unsupported work. Preserve useful public behavior/tests from the reference, with
notices when adapting code. A new Rust tree is not a claim of clean-room provenance.

The old import remains at `c4b95202ba1e07071efaee85168bcecb76af253f`, based on upstream
`86a5da13e483b4f7dd506f7a8332dc714fe66dca`. Its baseline build and title execution were
not established by the earlier static audit. A reference CI run was still in progress
when checked during this research. No baseline GPU result or title capture was supplied.

## What the code audit actually establishes

These are static observations at the pinned upstream revision, not measured title bugs.
All links remain useful after removal of the local implementation.

| Observation | Consequence for the new design |
| --- | --- |
| [GuestGpu](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/graphics/guest_gpu/graphicsRun.h) borrows command spans and distinguishes guest processing from native completion. | Model command-fetch lifetime and GPU completion separately; neither enqueue nor decode means execution has finished. |
| [Kernel memory](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/kernel/memory.cpp#L805) reaches into renderer caches. | Give the memory service a backend-neutral publication interface, rather than coupling kernel types to Vulkan objects. |
| [LoadBdaDword](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/graphics/shader/recompiler/backend/spirv/spirvEmitterMemory.cpp#L183) returns placeholders when host backing is absent. | Guarantee valid reachable backing before first access; a later fault record cannot repair an already consumed value. |
| [Pipeline cache](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/graphics/host_gpu/renderer/pipeline/pipelineCache.cpp#L330) can remember a skipped dispatch. | Compiler results must distinguish ready, pending and unsupported; no successful null pipeline. |
| [Texture cache](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/graphics/host_gpu/renderer/cache/textureCache.cpp#L733) already has compressed/raw alias conversion. | Transfer regression expectations; do not describe that feature as absent or transplant a suspected defect without reproduction. |
| [RT recognition](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/graphics/shader/recompiler/ir/passes/RayQueryTraversal.cpp) and [RT preparation](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/src/graphics/host_gpu/renderer/rayTracing.cpp) are separate. | Recognized shaders are not proof that host RT executed; count the selected path at dispatch. |

## Technology choices and alternatives

The decisions in the last column are engineering judgments, not benchmark results.
Version numbers on live documentation can change. Pin actual selected releases and
transitive dependencies in Cargo.lock when implementation starts; check extension
coverage and license notices at those revisions.

| Candidate | Verified capability | Decision for Neonwake |
| --- | --- | --- |
| [RPS5E](https://github.com/keklick1337/rps5e/tree/22e26be3326a3d06fe1f5dd937a0fa8fcf996196) | Rust RDNA decoder, CFG/SSA, optimization, resource planning and synthetic interpreter; GPL-2.0-only. | Adapted as `nw-shader` behind canonical memory snapshots; PM4 definitions in `nw-gpu`. [Provenance and further candidates](RPS5E_REUSE.md). |
| [ash](https://github.com/ash-rs/ash) | Rust Vulkan bindings, typed Vulkan handles and extension interfaces. | Selected. We need direct control of allocations, barriers, BDA, subgroups and RT. Unsafe calls stay in a small audited backend. |
| [wgpu](https://github.com/gfx-rs/wgpu), [feature documentation](https://docs.rs/wgpu/latest/wgpu/struct.Features.html#associatedconstant.EXPERIMENTAL_RAY_QUERY) | Portable Rust API; current native features include experimental ray queries and other advanced features. | Not the primary emulation backend. This is not a claim that wgpu lacks RT. Proving guest aliasing, synchronization and shader behavior through its abstraction adds an unneeded constraint for the first backend. |
| [Vulkano](https://vulkano.rs/) | Safe Vulkan wrapper with compile-time and runtime validity checks. | Viable alternative for a spike, but prefer a single application-owned resource and synchronization model to layering emulator ownership over wrapper ownership. No measured speed claim. |
| [gpu-allocator](https://github.com/Traverse-Research/gpu-allocator) | Rust allocator with Vulkan support. | Initial allocator candidate. Validate BDA allocation flags, alignment, dedicated allocations and budget accounting before adoption. It does not implement guest alias coherence. |
| [rspirv](https://docs.rs/rspirv/latest/rspirv/) | SPIR-V module builder, parser and grammar representation. | Not used. `nw-shader::spirv` encodes the words it needs directly from the SPIR-V specification, so no grammar or library is a dependency. Neither supplies a guest ISA compiler. |
| [Naga](https://github.com/gfx-rs/wgpu/tree/trunk/naga) | Shader translation infrastructure in the wgpu repository. The older standalone repository is archived. | Not a guest RDNA decoder. Optional for helper shaders only after exact capability checks. |
| [rust-gpu](https://github.com/Rust-GPU/rust-gpu) | Rust shader compilation infrastructure. | Optional later for authored helper kernels. It does not translate guest machine shaders; do not make a custom shader toolchain a bootstrap prerequisite. |
| [SPIRV-Tools](https://github.com/KhronosGroup/SPIRV-Tools) | Validator, optimizer and standalone tools; validation is explicitly incomplete. | Run a pinned `spirv-val` as a development tool. Validation is necessary but does not establish semantic equivalence. Prefer a tool invocation initially to a runtime native-library dependency. |
| [winit](https://github.com/rust-windowing/winit) | Rust window/event handling. | Candidate presentation shell after headless rendering; avoid rebuilding the inherited launcher first. |
| [goblin](https://github.com/m4b/goblin), [object](https://github.com/gimli-rs/object) | Object/binary parsing. | Evaluate one for standard ELF parsing, with separate checked console-format interpretation. Neither is a guest executable loader or decryption solution. |
| [iced-x86](https://github.com/icedland/iced) | x86/x64 decoding and encoding. | 1.21.0 decoder and instruction info adopted behind a private `nw-exec` adapter (#63, [CPU decoder](CPU_DECODER.md)). Encoder/block encoder remain candidates for validated rewriting/trampolines once a patch strategy is admitted. Not a full CPU emulator. |

Cargo replaces CMake for the active implementation. A C++/Rust bridge using Corrosion
and cbindgen was evaluated for a graphics-only migration; the full Rust decision
removes the need for that bridge. OS, Vulkan and optional third-party native interfaces
still require explicit ABI boundaries. Do not add a C++ compiler dependency merely to
reuse the old renderer.

## Module ownership

Introduce modules when they have real work and tests; do not pre-create empty crates.

| Planned boundary | Owns | Must not own |
| --- | --- | --- |
| `nw-host` | OS mappings, executable memory, fault/trampoline boundary, platform handles | Guest semantics hidden in OS wrappers |
| `nw-memory` | Guest VA mappings, canonical backing identity, per-backing content versions, CPU/GPU publication | Vulkan device/queue handles |
| `nw-loader` / `nw-runtime` | Checked image loading, relocations/imports, guest ABI, threads/TLS, kernel services, I/O | Graphics caches or host shader compilation |
| `nw-gpu` | PM4/queue decoding, registers, ordered GPU operations and dependency declarations | Host-pointer serialization |
| `nw-shader` | ISA decode, guest semantic IR, lowering, SPIR-V, capability requirements | Runtime memory mutation during compilation |
| `nw-vulkan` | Device, allocations, resources, descriptors, scheduling, completion, pipelines, RT and presentation | Guest kernel state |
| `nw-replay` | Versioned synthetic fixtures, private capture ingestion, deterministic comparison and telemetry | Implicit game distribution |
| `neonwake` | CLI/configuration and lifecycle orchestration | Claims of compatibility based on a successful launch |

```mermaid
flowchart TD
  L[Rust loader and runtime] --> M[Canonical guest memory service]
  L --> G[Rust guest GPU command processor]
  R[Synthetic or private replay] --> G
  G --> S[Rust guest shader compiler]
  G --> V[Rust Vulkan backend via ash]
  S -->|SPIR-V and resource requirements| V
  V <-->|leases, generations, publication| M
  V --> P[GPU completion and presentation]
  H[Historical KytyPS5 revision] -.->|separate comparisons only| R
```

## Guest CPU execution is an early feasibility gate

Target Windows x86-64 first; keep pure Rust parser/IR tests portable and add Linux
x86-64 execution later. Do not promise ARM or macOS guest execution through this
design. Guest instructions can only run natively where host ISA, memory layout and
privilege assumptions permit it. Unsupported instructions need validated rewriting
or an explicitly scoped interpreter; Rust itself does not solve CPU translation.

Start with a legally shareable, self-authored unencrypted guest fixture. Validate
ELF/program-header bounds, overflow, segment overlap, protections, entry point,
relocations and imported symbol resolution. Treat console container support and each
nonstandard relocation as separate evidence-driven work. No success stubs for unknown
imports; report the first missing service with a stable identifier.

The reference uses separate System V and Microsoft x64 ABIs. Rust exposes
[`sysv64` and `win64` conventions](https://doc.rust-lang.org/reference/items/external-blocks.html),
but calling convention support is only one part of correctness. Test register and
vector preservation, stack alignment/red zone, callbacks, return values, TLS and
exceptions crossing host/guest transitions. No Rust panic or foreign unwind may cross
an unsupported boundary. Keep faults separate from normal callbacks and do not
allocate, invoke Vulkan or acquire arbitrary locks inside a fault handler.

The initial runtime needs only observed imports plus synthetic kernel primitives:
mapping/direct-memory aliases, threads, TLS, mutex/events/time, filesystem reads and
submission/flip entry points. Add audio, input, async I/O and title services before
claiming boot-to-scene completeness. Work on standalone GPU replay need not wait for
the entire runtime, but it must use the same memory and submission contracts.

## Memory contract: the main correctness constraint

Define distinct `GuestVa`, `BackingId`, `MappingGeneration`, `ByteRange`, `ResourceId`
and `SubmissionId` types. Resolve VA ranges to canonical backing plus offset. A
remapped VA or reused resource slot receives a new generation. CPU and GPU writes
update the same range ownership model; alias views do not have independent truth.

Do not expose a Rust `&mut [u8]` while guest code, another CPU mapping or a GPU can
access that storage. `Arc`, `Mutex`, raw pointers and `UnsafeCell` do not by themselves
make those external accesses safe. Use short validated copies for parser inputs and
explicitly synchronized mapping leases for live storage. Model CPU-allowed,
GPU-pending and publication transitions. The Rust reference explicitly rules out
data races and invalid aliasing even in
[`unsafe` code](https://doc.rust-lang.org/reference/behavior-considered-undefined.html).

Host [buffer device addresses](https://docs.vulkan.org/guide/latest/buffer_device_address.html)
are not guest addresses. Translate guest addresses through a generation-aware table.
Known descriptor ranges must be backed before submit. For GPU-generated pointer
chains, start with complete backing of the relevant mapped allocations/heaps, rather
than a few speculative pages. Measure committed/resident cost. If the reachable set
cannot be bounded and the valid mapped set cannot be backed, fail the workload
explicitly; do not use zero reads, truncate ranges or promise transparent recovery.

Unknown access discovered after execution invalidates the run. Arbitrary dispatch
replay is unsafe for atomics and external writes unless transactional isolation or
idempotence is proved. Paged VRAM oversubscription is not the first milestone.

Each representation (raw guest bytes, linear buffer, tiled/decoded image, host AS)
records backing range, format/layout, content generation, producer and completion
token. Downloads merge only produced bytes and cannot overwrite a newer CPU write.
An image-to-CPU transition must serialize/retile the guest-visible bytes; a screenshot
or linear color copy is not enough. Keep compressed blocks, mip tails, depth/stencil,
MSAA and metadata observable where required. Unsupported representation publication
must be explicit.

Start with one device queue and a conservative ordered scheduler. Derive barriers
from actual read/write ranges, image layouts and stage/access requirements using
[Khronos synchronization guidance](https://docs.vulkan.org/guide/latest/synchronization_examples.html).
Timeline completion governs deferred destruction, staging reuse and mapping release.
CPU object drop is not GPU completion. Noncoherent host mappings require aligned
flush/invalidate handling. Cross-queue ownership and overlap come only after this
model passes; device-idle on every draw is a diagnostic fallback, not the target.

## Guest commands and shader translation

Decode bounded PM4/register streams in Rust into explicit operations: draw, dispatch,
copy, acquire/release, wait, signal, query and flip. Preserve ordering, indirect
arguments and GPU-produced command buffers. Validate recursion, lengths and address
arithmetic. Owned snapshots are suitable for immutable synthetic inputs, but blindly
copying indirect buffers at enqueue can change guest fetch timing. Retain mappings
and fetch at the defined execution point after dependencies; record how replay
reconstructs those writes. Unsupported packets fail with a bounded diagnostic.

Shader pipeline: guest ISA bytes -> decoded instructions -> CFG/semantic IR ->
structured control flow and resource lowering -> SPIR-V -> validator -> Vulkan.
The IR must retain scalar/vector registers, EXEC/VCC masks, wave mode, divergence,
LDS, memory scope/order, descriptor interpretation, floating-point controls and
call/return state. Begin with a tiny compute program and then vertex/fragment
programs. A host-authored triangle proves the backend; a guest-translated triangle
proves a different, later gate.

AMD's public [RDNA 2 ISA guide](https://docs.amd.com/v/u/en-US/rdna2-shader-instruction-set-architecture)
is a starting reference, not a complete specification of console packets, descriptors
or proprietary BVH layouts. Keep an evidence table for each implemented opcode and
encoding; classify documentation, controlled test and inference separately.

Wave32/64 semantics must be explicit. Query
[subgroup stage/size support](https://docs.vulkan.org/guide/latest/subgroups.html)
and only select compatible host execution. A wave64 cannot simply be split across
two unrelated wave32 subgroups while preserving all cross-lane operations. If a
logical-wave lowering is unimplemented or invalid for a graphics stage, reject that
profile. Test divergence, helper invocations, lane order and both halves of masks.

For GPU-selected shader calls, use a proven finite target set lowered to GPU
selection of translated callees. Unknown targets remain unsupported until an
interpreter/linking design is justified. Never specialize a runtime-selected target
from stale CPU data. Narrow atomics require exact signedness, old-value return,
wraparound and shared representation; packed-word CAS is conditional on proof that
neighboring accesses remain coherent.

Shader cache keys include code bytes/hash, compiler/IR version, guest wave mode,
descriptor specialization, semantic options and the required device profile. Host
pipeline caches additionally include device/driver identity and cache UUID. Mutable
guest descriptors must not silently become constants. Offline compilation can run
in workers; the first dependent operation still waits for the required program.

## Ray tracing: preserve semantics before acceleration

First implement the needed guest traversal/intersection behavior in translated
compute/shader code and compare it with independent synthetic ray expectations.
Then add `VK_KHR_acceleration_structure` and `VK_KHR_ray_query` for proven equivalent
patterns. A ray-query path does not inherently require a ray-tracing pipeline/SBT;
query the actual extension dependencies and feature bits.

Vulkan acceleration structures are
[implementation-dependent opaque objects](https://docs.vulkan.org/guide/latest/extensions/ray_tracing.html).
Guest BVH bytes cannot be passed directly as a Vulkan AS. Decode supported guest
geometry/instances, construct host BLAS/TLAS, maintain primitive and instance identity,
and invalidate mirrors on all relevant mutations. Unknown layouts, procedural geometry,
side effects or early-exit semantics retain correct software execution or explicit
unsupported status. "RT off" is not a fidelity fallback.

Compare hit/miss, IDs, distances, barycentrics, masks, transforms, ties, any-hit effects
and refits where applicable. Hardware traversal may choose different equal-distance
candidates; document what guest semantics permit before accepting a tolerance.
Record recognized shaders, actual hardware executions, software executions and
rejection reasons separately. Hardware/software agreement alone is not console fidelity.

## Validation and feasibility experiments

Capability discovery must produce a machine-readable profile rather than a GPU
model allowlist. The first proposed backend profile is Vulkan 1.3 with explicitly
enabled synchronization2, timeline semaphores, dynamic rendering and BDA; check
shaderInt64 if the emitted address arithmetic uses it. Query descriptor indexing
features individually, storage/attachment format support and limits, shader atomics,
float controls, subgroup operations/size/stages and alignment requirements. Enable
only what the selected lowering uses. RT adds ray-query/AS features and their
dependencies after the non-RT profile passes. These are proposed implementation
profiles, not verified minimum requirements for the target title.

Guest descriptors need their own checked decoding, bounds and generation tracking.
Initially materialize explicit descriptor sets with stable resource retention;
bindless indexing is enabled only with the exact nonuniform/update-after-bind
features needed by the chosen representation. Do not equate guest descriptor layouts
with Vulkan descriptor memory or assume a native texture format preserves every
guest operation. Include clip-space/depth conventions, interpolation, sample masks,
blend/logic operations and raster state in the first graphics-state conformance set.

| Experiment | Passing evidence | If it fails |
| --- | --- | --- |
| Host/guest execution boundary | Self-authored guest maps, relocates, calls imports/callbacks, exercises TLS and exits with exact values | Fix runtime/ABI before claiming title boot; GPU replay can continue independently. |
| Vulkan capability probe | Explicit feature/format/limit report, buffer copy/readback, offscreen compute and raster, clean validation | Narrow supported profile or implement a proven lowering; no nominal Vulkan-version shortcut. |
| Memory and queue model | Cold pointer chain, alias writes, CPU publication, remap/reuse and exactly-once atomics | Block shader/RT integration using those paths; never mask the result with warm caches. |
| Guest compiler vertical slice | Guest compute output and guest triangle match independent expected results and validate as SPIR-V | Reduce the subset and inspect the first divergent IR/pass. |
| RT translation | Software reference and enabled hardware path agree on controlled rays; unsupported patterns remain visible | Retain correct software path; performance and new layout work remain separate. |
| Integrated title replay | Complete local dependencies, no skipped required work, first divergent pass identified | Missing input means untested; missing semantics gets a focused blocker. |
| Target-title playability | All [playability gates](PLAYABILITY.md): progression, save/relaunch/load, trusted fidelity, cold/warm frame pacing, input latency, three 30-minute runs and a two-hour session within memory budgets | Missing or failing gates block the playable claim; track the next gameplay blocker and limit claims to tested coverage. |

CPU CI: formatting/lints, parsers, address/range properties, memory-state tests,
semantic IR tests and malformed-input fuzzing. Use Miri only on suitable pure Rust
models; it does not validate Vulkan or live guest execution. GPU CI/local runs: pinned
validation layers, synthetic readbacks, synchronization validation and per-feature
pass/fail/skip counts. Test a second GPU vendor before broadening support claims.

Performance measurements must name resolution/settings, CPU/GPU/driver, cold/warm
cache state and identical workload. Record p50/p95/p99 frame times, translation and
driver compile time, uploads/downloads, host/device memory, and actual RT paths.
Allocator suballocation is useful ([Khronos memory guide](https://docs.vulkan.org/guide/latest/memory_allocation.html)),
but stable guest backing, mirrored images, staging and BLAS/TLAS may multiply storage.
Do not derive minimum VRAM or FPS from console memory capacity or a language choice.

## Scope, staffing and stopping criteria

The full rewrite adds loader/ABI, kernel, command processor and shader compiler work
that the former incremental plan reused. It is substantially larger and may initially
lose all inherited compatibility. There is no credible completion date until the
first guest execution and guest-rendered vertical slices pass. With two contributors,
one can own runtime/memory and one compiler/backend; review shared contracts together
and avoid simultaneous rewrites of every subsystem.

Keep P0 focused on those slices and the next proven blocker to playing the target title. Conditional image/RT
issues can close as not required with evidence, but baseline Rust implementations
cannot be declared complete because the old implementation passed. Delay pipeline,
RT and residency optimizations until the relevant output is correct, then promote
them whenever measured performance blocks the playability contract. Required input,
audio, persistence, progression and I/O services are integration blockers owned by
NW-15, not optional post-rendering polish. If complete
backing is infeasible, the guest ISA cannot be translated faithfully, or the execution
boundary fails, record a design revision before spending effort on later polish.

The [roadmap](ROADMAP.md) and [issue reevaluation](ISSUE_REEVALUATION.md) turn these
experiments into dependencies and acceptance gates. All public artifacts use only
"the target title"; proprietary captures and identifying details remain local.
