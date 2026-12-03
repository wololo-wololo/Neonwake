# Neonwake: playing the target title with Rust

The primary goal is to make the target title playable on Windows x86-64 PCs through
a Rust-based PS5 translation layer. Every milestone serves this single-title goal;
general-purpose compatibility is outside scope. The [playability contract](PLAYABILITY.md)
defines completion: interactive gameplay, progression, reliable save/load, required
fidelity, responsive controls and sustained performance on a documented host profile.

Revised 1 December 2026. Build the runtime, guest GPU front end, shader compiler,
memory model and Vulkan backend in Rust. Use direct Vulkan through ash. Preserve
KytyPS5 only as historical research/comparison material; no C++ production bridge.

The active tree contains a status/inspection CLI, CPU memory contracts, bounded
RDNA instruction decoding and a bounded PM4 command decoder, not an executable translation layer. The
historical import is preserved at `c4b95202ba1e07071efaee85168bcecb76af253f`.
No title boot, GPU fidelity, FPS or hardware requirement is established.

## Architecture and evidence

The [research and architecture](RUST_ARCHITECTURE.md)
contains the source-backed decision, alternatives and contracts. The
[issue reevaluation](ISSUE_REEVALUATION.md)
maps every previous issue. The Rust reset is the active implementation direction.
Key external foundations are [ash](https://github.com/ash-rs/ash),
[Rust's unsafe-code rules](https://doc.rust-lang.org/reference/behavior-considered-undefined.html),
[Vulkan synchronization](https://docs.vulkan.org/guide/latest/synchronization_examples.html),
[subgroups](https://docs.vulkan.org/guide/latest/subgroups.html), and
[opaque host acceleration structures](https://docs.vulkan.org/guide/latest/extensions/ray_tracing.html).
Rust improves host structure; it does not supply guest GPU semantics or prove speed.

## Acceptance sequence

1. Establish Cargo/CI, strict fixtures and canonical memory/service contracts.
2. Independently prove a self-authored guest execution boundary and headless ash
   compute/raster. Neither proves title compatibility.
3. Implement bounded guest commands, the Rust ISA compiler and ordered scheduling;
   join them in a guest compute/triangle replay with complete backing and aliases.
4. Add required image publication, waves and demonstrated shader/format semantics.
5. Implement correct software RT and verified hardware ray-query translation;
   integrate the actual title boot-to-scene path with input/audio/I/O services.
6. Pass every [playability gate](PLAYABILITY.md), including real gameplay progression,
   save/relaunch/load, cold/warm performance, input latency and interactive endurance.
   Promote measured optimization whenever it blocks these gates; a replay or stable
   scene alone cannot establish playability.

No GPU hardware is needed to start parser/IR/state-model work. Actual GPU execution
and private title evidence remain separate gates. Missing inputs mean untested.

## Work items

The [RPS5E reuse review](RPS5E_REUSE.md) adds an implementation source for NW-18 and
NW-20: packet framing, instruction decoding, CFG/SSA translation, optimization and
resource planning are present with synthetic tests and canonical-memory snapshots.
Neither issue is complete. NW-18 still needs queue semantics. NW-20 lowers an
integer compute subset to SPIR-V and runs it on devices in
checks, with LDS, 32-bit LDS atomics, barriers, scalar loads and exact f32
arithmetic, and a guest vertex and pixel pair that draws a triangle; inexact
float operations and graphics memory access remain.
Its adoption table also maps later loader, wave, texture and RT candidates to the
existing issues; these candidates do not change their acceptance gates.

NW-21 (#22) implements [bounded GPU scheduling and publication](GPU_SCHEDULING.md)
from its [researched plan](ISSUE_22_IMPLEMENTATION_PLAN.md): canonical-memory
ownership, actual timeline completion, exact publication, deferred retirement and
Vulkan replay. See the contract for hardware evidence and integration limits;
synthetic completion does not establish title playability.

#144 adds [guest presentation](GUEST_PRESENTATION.md): a scheduler publication
observer, a display model that captures each flip at its exact canonical version
and keeps buffers in use until they are replaced, and a window screen that retires
flips through present fences. Authored buffers only; no title frame is claimed.

NW-03 (#4) adds [bounded first-access backing](FIRST_ACCESS.md): frozen mapping
epochs, complete readable mapped-byte materialization, checked GPU pointer loads,
and actual cold BVH/alias/remap/atomic checks. This remains a bounded authored
consumer; guest command/shader integration and title residency/performance gates
are explicitly separate.

NW-16 (#17) now has a [checked synthetic ELF64 loader](GUEST_LOADING.md) using the
canonical memory service, with alias/publication tests, bounded ELF64 relocations
and named imports between explicit modules in one process image. It establishes
initialized CPU storage. The [Windows fixture executor](EXECUTION_BOUNDARY.md) adds
audited native execution, ABI/register checks, callbacks, isolated TLS, native fault
categories and controlled worker shutdown. Console formats, general instruction and
service coverage and integrated title startup remain separate; no title boot is claimed.

### M0 - Rust foundation and replay

- [ ] [NW-01 #2](https://github.com/wololo-wololo/Neonwake/issues/2) — Establish the fresh Rust workspace and reproducible baseline
- [ ] [NW-02 #3](https://github.com/wololo-wololo/Neonwake/issues/3) — Build strict Rust diagnostics and a versioned replay harness
- [ ] [NW-17 #18](https://github.com/wololo-wololo/Neonwake/issues/18) — Build the Rust guest memory and kernel service contract
- [ ] [NW-19 #20](https://github.com/wololo-wololo/Neonwake/issues/20) — Build the Rust ash Vulkan backend and first headless frame

### M1 - Rust execution and graphics correctness

- [ ] [NW-03 #4](https://github.com/wololo-wololo/Neonwake/issues/4) — Guarantee first-access guest backing in the Rust GPU memory model
- [ ] [NW-04 #5](https://github.com/wololo-wololo/Neonwake/issues/5) — Implement canonical backing and coherent aliases in Rust
- [ ] [NW-05 #6](https://github.com/wololo-wololo/Neonwake/issues/6) — Publish Rust GPU image writes to guest memory and aliases
- [ ] [NW-06 #7](https://github.com/wololo-wololo/Neonwake/issues/7) — Support demonstrated GPU-selected shader calls in the Rust compiler
- [ ] [NW-07 #8](https://github.com/wololo-wololo/Neonwake/issues/8) — Preserve guest wave semantics in Rust shader lowering
- [ ] [NW-08 #9](https://github.com/wololo-wololo/Neonwake/issues/9) — Validate required narrow image atomic semantics in Rust
- [ ] [NW-09 #10](https://github.com/wololo-wololo/Neonwake/issues/10) — Validate Rust compressed textures, mip tails and raw aliases
- [ ] [NW-16 #17](https://github.com/wololo-wololo/Neonwake/issues/17) — Prove Rust guest loading and the x86-64 execution boundary
- [ ] [NW-18 #19](https://github.com/wololo-wololo/Neonwake/issues/19) — Decode guest GPU commands and queues in Rust
  - Bounded packet subset decoded into ordered commands with guest ranges, strict reason codes and fetch limits ([details](GPU_COMMANDS.md)). Replay and runtime connection, GPU-produced command buffers and predication remain.
- [ ] [NW-20 #21](https://github.com/wololo-wololo/Neonwake/issues/21) — Build the Rust guest ISA to SPIR-V compiler vertical slice
- [ ] [NW-21 #22](https://github.com/wololo-wololo/Neonwake/issues/22) — Implement Rust GPU scheduling, visibility and deferred lifetime

### M2 - Target-title gameplay, fidelity and playability

- [ ] [NW-10 #11](https://github.com/wololo-wololo/Neonwake/issues/11) — Establish Rust software RT and validated Vulkan ray-query equivalence
- [ ] [NW-11 #12](https://github.com/wololo-wololo/Neonwake/issues/12) — Extend Rust RT only for a demonstrated unsupported workload
- [ ] [NW-15 #16](https://github.com/wololo-wololo/Neonwake/issues/16) — Make the target title playable: gameplay, saves, progression and sustained performance

### M3 - Measured Rust performance

- [ ] [NW-12 #13](https://github.com/wololo-wololo/Neonwake/issues/13) — Coordinate Rust memory budgets without losing guest data
- [ ] [NW-13 #14](https://github.com/wololo-wololo/Neonwake/issues/14) — Reuse Rust RT preparation only with complete input generations
- [ ] [NW-14 #15](https://github.com/wololo-wololo/Neonwake/issues/15) — Bound Rust shader and pipeline compilation stalls

## Priorities, ownership and limits

P0 is foundational work or the next demonstrated blocker to playing the target title. P1 contains subsequent
semantic coverage and fidelity; promote it when evidence makes it the next blocker.
P2 is measured optimization; promote it when a measured failure blocks the playability
contract. M3 work can therefore be required before M2 playability acceptance.
Dependencies describe acceptance, not scheduling of
independent fixture development. Unknown guest behavior remains explicitly unsupported.

Suggested two-person split: runtime/memory for wololo-wololo; compiler/backend for
Joaovitor404silva, subject to availability. Current issue assignments are retained;
ownership of new blockers is recorded explicitly. No collaborator access is changed. Both review
the memory/submission interface. This is a work split, not automated agent delegation.

A full rewrite is substantially larger than patching KytyPS5 and initially loses
inherited compatibility. Re-estimate only after guest execution and guest-rendered
vertical slices. No calendar or performance promise is justified yet.

Use only "the target title" publicly. Keep captures and identifying details local.
No missing valid memory, skipped work, disabled required RT, omitted image writes,
fake-success imports or unsupported semantics can count as a fidelity pass.
