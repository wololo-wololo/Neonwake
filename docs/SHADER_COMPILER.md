# Shader compiler integration

`nw-shader` adapts RPS5E's pure shader library at
`22e26be3326a3d06fe1f5dd937a0fa8fcf996196`. The
[reuse review](RPS5E_REUSE.md) records the source inventory, alternatives and
remaining subsystem candidates. It also covers
[earlier sources](RPS5E_REUSE.md#earlier-sources). This implements part of NW-20 (#21).

## Pipeline and review entry points

1. `src/memory.rs`: capture canonical code bytes; validate the declared compiler
   profile and budgets; reject raw opcodes; supply an immutable `CodeSource`.
2. `src/program.rs` and `src/cfg/`: decode reachable code, resolve supported calls
   and jump tables, build the CFG and structured control flow.
3. `src/translate/` and `src/ssa/`: model registers, EXEC, rounding and side effects;
   construct SSA and verify types, structure and dominance.
4. `src/opt/`: optimize, then verify SSA again. Runtime memory accesses remain
   symbolic. Reads from the explicitly captured code object can be folded.
5. `src/resources/`: construct descriptor value graphs, plans and binding layouts;
   materialize per-launch descriptor values using captured data.
6. `src/interp/` and `src/testing.rs`: a CPU reference interpreter and
   instruction builders for synthetic regression tests.

Paths above are relative to `crates/nw-shader`. Most of the
pure library is kept because analyses, lowering and resource planning share
internal models. Unused modules and passes were removed.
SPIR-V lowering is Neonwake's own; see [below](#spir-v-lowering).

## Canonical memory boundary

Use `memory::Snapshot::capture(&memory, mapping, range)` to obtain code or descriptor
bytes. Capture holds a shared read lease while copying bytes and recording backing version,
then releases it. Compilation holds no lease and cannot mutate live guest memory.
Snapshot identity includes the original mapping generation, byte range, canonical
backing ID and content version. A write through any alias invalidates that version.
Unmap/remap at the same address invalidates the mapping even if bytes are unchanged.

Snapshots are at most 1 MiB, dword aligned, and wholly inside one mapping.
Cross-mapping captures fail rather than combining different instants or acquiring
leases in an unsafe order. Independent code and descriptor captures are not an
atomic multi-object snapshot. Captures can share a backing with other reads.
A thread that holds an exclusive lease on a backing must not capture from it.

`Snapshot::is_current` rechecks mapping identity, read permission and backing
version. This is an advisory cache check, not authorization to submit: later writes
can happen immediately after it returns. A future executor must establish the
publication/lease lifetime through submission and track all code/descriptor inputs.
Compiling an older immutable snapshot is intentional and remains possible.

`memory::compile` accepts at most 16,384 code-object dwords (64 KiB) and 1,024
control-flow instructions. Extended computed-target programs are checked before
each CFG build. It requires wave32 or wave64, a known count of no wave-shared VGPRs (`shared_vgpr_blocks` is `Some(0)`), strict MODE-write handling, all
modeled float rules, and no fast transcendental/native-FTZ/host-float shortcuts.
Unsupported named instructions still fail during translation. SSA is verified
before and after optimization. The returned `program` is the initially decoded
entry segment; `compiled.structured` includes resolved CFG extensions.

`memory::materialize` reads descriptors exclusively from its supplied immutable
snapshot, requires sufficient user-data words, and fails if any requested dword
is missing, even if a low-level fallback could supply zero. A descriptor address
does not prove residency or grant access to runtime data. Device binding and
reachable-memory validation remain the future executor's responsibility.

The exported low-level models and helper APIs operate on trusted inputs for
research and synthetic tests. They are not a fully sandboxed hostile-input
compiler. `memory::compile` also has these limits:

| Limit | Value | When it is checked |
| --- | --- | --- |
| Nested selections and loops | 512. A loop can use two levels, and deep loops usually reach the IR limit first | Loops are checked before lowering, and all nesting before translation |
| Control-flow blocks | 8,192, including the comparisons that jump tables expand to. Repeated targets in a table are only compared once | Before the blocks are built. Optional block copies also stop here |
| Values the structurizer's dispatches and guards will add to the IR | 1,048,576 (`MAX_LOWERED_VALUES`). Going over it returns `CfgError::TooComplex` | While lowering, before each dispatch or guard is built. A dispatch that would be nested too deeply returns `TooDeep` before it is built |
| IR values before optimization, plus the operands of SSA phis | 1,048,576. Translation stops above it, and SSA construction before adding a phi would reach it | After each translated instruction, and before SSA construction adds each phi. Constants for missing initial values can be added afterwards |
| Descriptor phi splitting | 10,001 splits (the pass stops once it has made more than 10,000), and the IR value limit above | Before each split. When either is reached, the remaining reads are left unsplit. Phis in loop headers are never split: see below |
| Plain masked-select walks | 16 steps per instruction, and at least 262,144 in each round | When this runs out, the remaining selects that need a plain walk are kept. This is always correct, but less optimized |

`memory::compile`, `ShaderResourcePlan::extract` and `memory::materialize` run
their recursive work on a separate thread with a 1 GiB stack, because long
chains of values don't fit on an ordinary one. Tests use 1 MiB caller stacks and
chains of 16,000 instructions. The other low-level functions recurse on their
caller's stack, so use them only with trusted input.

Resource planning and materialization have no separate size limits. Their
walks remember their results, and repeated work is grouped by structure, so
their cost grows roughly in line with the program. Two walks have budgets that
give a conservative answer when they run out: the address range of a FLAT
access (the full range) and descriptor descriptions in errors (cut at 4 KiB).

Descriptor phi splitting never splits a phi in a loop header. The copy for an
edge reads that edge's operand where the image is read, and an operand set by a
later iteration may have changed by then: after the loop, it holds the last
iteration's value. Earlier versions did this and read the wrong descriptor. A
read through such a phi is left unsplit, so resource planning rejects it
instead of binding the wrong descriptor.

Tests check that time or counted work grows roughly in line with program size
for long arithmetic, call, mask and FLAT sequences, nested branches, jump
tables, phi chains, uniformity, descriptor splitting and resource planning.
Each optimization that was rewritten for this is compared with its earlier
version on many generated programs. This doesn't prove that every accepted
program compiles in linear time. Nested loops grow faster because each one can
add flags, but the limits above bound them. A program whose jump tables point
past its decoded end is decoded and its control flow analysed again for each of
up to 64 extensions. The largest such program tested took 1.2 s to compile in a
release build.

No environment variable changes the result. A future persistent cache must still
include `module_cache::COMPILER_VERSION`, all semantic options and backend
capabilities in its key.

**Module cache.** `module_cache::ModuleCache` keeps lowered modules (and their
resource plans) by code address. A module is a pure function of the code bytes,
the `TranslateOptions` and the lowering (stage, workgroup size, LDS, or, for the
mesh lowering, the module part of a draw's NGG stage and its `MeshLowering`), so each
address holds one code `Snapshot` and the variants compiled from it, reused while
the snapshot is current and the caller's mapping is its own. After a code write,
an alias write to the backing or a remap, the code is captured again: unchanged
bytes revalidate every variant without compiling, and changed bytes, or another
range at the address, evict them all. A failed compilation caches nothing, and
options without a dense, unique user-data prefix starting at s0 (s8 for a
geometry translation, whose s0-s7 are NGG system SGPRs) and ending before VCC are
rejected (`module_cache::plan`). Canonical module planning treats raw
entry EXEC words as unknown: a partial wave must not prune a live resource branch
or supply a guessed descriptor base. A compute caller chooses `TranslateOptions::initial_exec`
with `InitialExec::compute(W, T)` for the workgroup it lowers: a full-wave translation
of a group whose last wave is partial fails emission (`Error::PartialWave`). Unevaluable branch conditions retain both
bindings; unresolved resource addresses fail explicitly. The legacy research
planner retains its separate initial-mask model. A module holds no descriptor words: buffer bases,
user data and table words come from the run's control binding, and each V# base
is checked against the bound one, so new descriptors keep the module and are
resolved by `memory::materialize` or the resource materialization cache, which
misses on any changed word. A lookup takes O(k * o) time for k variants and o
option entries (bounded by the strict compiler profile), or O(n + k * o) after
invalidation for n code bytes, plus compilation on a miss. Retention defaults to
128 variants; `with_capacity` sets the limit and zero disables retention. At
capacity, a new variant still compiles and returns its correct result without
being retained. `clear` releases retained entries; caller-held modules remain
valid. Failed first compilations retain no source. Retained space is bounded by
capacity times the compiler-bounded source, module and plan sizes; this is not a
physical-residency measurement. The cache is in memory only, and a persistent one
would also need device capabilities in its key.

**Compiler version.** Each variant's key also holds `COMPILER_VERSION`, so a
module is never reused by a compiler that would produce a different one. Bump it
in any change that can change, for the same code bytes, options and lowering, the
decoded program, the IR, the resource plan, the emitted SPIR-V or its interface,
or that rejects input that used to compile. Only a change with identical output
for everything that compiled before, rejecting only input that already failed,
needs no bump. In one process the version is constant; it
matters to any cache that outlives the process, which must key on it too.

**Compile measurements.** `ModuleCache::module_measured` is the same lookup as
`module`, also returning a `Measurement`: whether it was a hit, a revalidation
or a compilation (warm or cold), its total and re-capture time, and on a
compilation the `Stages`: decode, IR, planning and SPIR-V emission times, the
guest instruction count, the IR's blocks and instructions before and after
optimization, and the module's words. The IR and planning times include
starting the large-stack thread each runs on, which dominates for small
shaders; `phases` is the compiler's own `translate::PHASES` time without it. It
adds O(1) clock reads per stage; `module` adds no clock reads to the compiler's
own phase timings and allocates nothing more. The
guest Vulkan runs report the driver's pipeline creation time (layouts, shader
modules and `vkCreate*Pipelines`, with no `VkPipelineCache`) as `pipeline`.
Print the reports for the authored fixtures with:

```powershell
cargo test -p nw-shader --release --locked --test module_cache -- --ignored --nocapture compile_stage_report
cargo test -p nw-vulkan --release --locked --test guest -- --ignored --nocapture compile_and_pipeline_creation_report
```

The second runs each fixture twice on each device and checks the compute
results. Its driver times include the validation layer's work, and a faster
repeat comes from the driver's own cache, not Neonwake's.

**Mesh requests.** `Lowering::Mesh { ngg, mesh }` carries `nw_gpu::ngg::NggModule`
and a `mesh::MeshLowering`: the wave lowering and the waves per subgroup, which fix
the host subgroup size, the local size `[W, waves, 1]`, the declared output limits
and `T_max = waves * W`. Subgroup limits and the input primitive type only shape
the subgroups the host forms, so they stay out of the key. `module_cache::check_mesh`
keeps two kinds of check apart:

- **Request match:** a geometry translation in the stage's wave size and
  `RSRC1_GS` float mode, reading no more user SGPRs than `RSRC2_GS` loads, with
  exactly the launch registers of `TranslateOptions::ngg` (`Error::NggLaunch`).
- **The contract's v1 policy:** fast launch, wave32, `RECTLIST`, polygon mode,
  line stipple, per-primitive or half-packed parameters, compressed or partial
  position formats, an index export format other than 1COMP, the per-vertex
  layer, viewport, edge flag, VRS rate and line width, and viewport-transform
  shapes other than Mesa's two (§9.8 lists the export and transform rules).
  Slice 1 of the lowering also refuses, by register field, what it has no
  lowering and fixture for yet: the window-space transform
  (`PA_CL_VTE_CNTL` 0x300), pos0 other than 4COMP, pos1-pos4, clip and cull
  distances, point size, the kill flag, and the misc and clip/cull vectors, and
  point lists (`PA_SU_POINT_SIZE`, value 0: the register a point's size comes
  from is not decoded).

The policy lives here, and not in the register decoder, because it widens as the
lowering grows while the decoder stays true to the hardware. Then
`check_mesh_lowering` accepts `Native` with the stage's wave size and, for a
wave64 stage, `Paired` (`select_mesh`'s candidates; `Error::MeshLowering` names
any other lowering) and 1..=256/W
waves (`Error::MeshWaves`). A refused request caches nothing. See
[GPU_COMMANDS.md](GPU_COMMANDS.md#ngg-stage-registers) and
[NGG_CONTRACT.md](NGG_CONTRACT.md).

**Compile jobs.** `compile_jobs::SharedModuleCache` shares a `ModuleCache` between
threads (#15). `request` returns a `Ticket`: ready at once for a retained, current
module, else a handle on the one compile job of its key (code bytes and range,
options, lowering). Concurrent requests for a key join that job, and every
requester receives the same module or the same `JobError`; `poll` reports
`Ready`, `Pending` or `Failed` without blocking, and `wait` never returns a
placeholder. A fixed pool of workers runs queued jobs in the background, so a
request made early progresses before its wait; a waiter whose job is still queued
runs it itself, so a wait never queues behind other jobs (zero workers run every
job on the first waiter). A job compiles the bytes its requesters captured; a
request that captures other bytes is another job. After compiling, the job
recaptures its code without waiting and retains the result only if the bytes are
unchanged, as a lookup revalidates; changed bytes, a backing busy with a writer,
or newer code already retained make it stale, and it is not published. An older
capture never evicts code retained from a newer capture of the same backing.
Dropping the last ticket for a queued job cancels it and removes it from the
worker queue. `shutdown` (and drop) fails new requests and queued jobs
with `ShutDown`, releases retained modules and joins the workers; a running job
still delivers its result. A compiler panic fails its job with `Panicked`. One
mutex guards all state, with a condition variable per job and one for the
workers; memory leases and compilation never run under it, so there is no lock
order to follow. `request` takes a waiting read lease, so like `module` it must not
run while the thread holds an exclusive lease on the code's backing; jobs only try
leases, so `wait` and `shutdown` are safe under any lease. A current hit
takes O(k * o) under the lock plus one lease; otherwise a request captures in
O(n) outside it and takes O(n + (k + j) * o + j * n) under it for j pending jobs
at the address. Queue insertion, claim and cancellation take O(log q) for q
queued jobs. A finished job wakes only its own requesters. Retention keeps
the `ModuleCache` capacity. Invalid compiler inputs never become jobs.
At most 128 distinct jobs can be live per cache, including finished jobs
held by tickets. Hits and joins can still succeed at that limit. A new job
returns `AtCapacity` until a ticket is collected or dropped.

## SPIR-V lowering

`spirv::emit_compute(function, plan, local_size, lds_bytes)` (`src/spirv/`) lowers
verified compute SSA to a SPIR-V 1.6 module for Vulkan 1.3, and
`spirv::emit_vertex(function, plan)` and `spirv::emit_pixel(function, plan)` lower
vertex and pixel SSA (see Graphics stages). It was written for Neonwake from
the SPIR-V specification. Neither the upstream `ps5gpu` emitter nor `rspirv` is used,
so it adds no dependency and no imported code.

**Supported:** scalar 32- and 64-bit integer and boolean arithmetic, comparisons,
selects, phis, register windows (`Pick`), and building, splitting and bitcasting
vectors; lane masks, 32-bit lane reads and shuffles, and the lane id; user data;
compute system values; the vertex and pixel inputs and exports of Graphics stages;
raw buffer loads and stores of 1 to 4 dwords; LDS reads and writes of bytes,
half-words and 1 to 4 dwords; 32-bit LDS atomics, `ds_append` and `ds_consume`;
`s_barrier`; scalar loads that the host performs or that read a planned buffer; and
exact f32 operations, including integer software arithmetic (see Floats). Everything
else returns `Error::Unsupported` and is never lowered approximately. This includes
the other float operations, f16 and f64, vector arithmetic (the interpreter computes
only its first component), 16-bit integers, sub-dword and formatted buffer accesses,
scalar loads from device addresses, 64-bit LDS atomics, GDS, images and buffer
atomics. Vulkan allows bit reversal, bit-field and find-bit operations on 32-bit
integers only, so 64-bit forms are rejected, except a 64-bit bit count, which is
split.

**Waves.** Each invocation runs one guest lane, so the host subgroup must be the
guest wave. The pipeline requires a subgroup size equal to the wave size
(`subgroupSizeControl`). That is the `Native` wave lowering. The module's
`Interface::wave_lowering` records it, and `nw_shader::wave::select` decides per
device which lowering a program needs (see [WAVE_LOWERING.md](WAVE_LOWERING.md)). A
module runs only where its lowering is the one selected. A compute module's host
workgroup is one full subgroup per guest wave, and the prologue derives each guest
lane's thread, presence and launch values from `SubgroupId` and
`SubgroupLocalInvocationId`. Lanes past the workgroup's threads exist, start with EXEC
clear and have launch values 0 (see WAVE_LOWERING.md, WP2). A subgroup of another size
sets `WAVE_LAYOUT`. In a graphics stage, a lane read from a lane the guest wave doesn't
have sets `ABSENT_LANE`. Modules declare `MaximallyReconvergesKHR`
(`VK_KHR_shader_maximal_reconvergence`), so lanes that leave a divergent selection
run its merge together, as in the interpreter, and a later lane operation sees the
whole wave. A lane read, whose lane is a guest value rather than a constant, lowers
to a subgroup shuffle like a shuffle, since `OpGroupNonUniformBroadcast` takes a
non-constant lane only with `subgroupBroadcastDynamicId`; so do the LDS atomics'
broadcasts. Modules that use them need the device's subgroup shuffle support
(`Interface::shuffle`). The lane-id builtin must be scalar u32; other result types
are rejected before module creation.

**Graphics stages.** A vertex module's guest program reads the vertex and instance
index, exports `pos0` to `Position` and `exp paramN` to a `u32x4` output at location
N (`Interface::params`). A pixel module reads the fragment coordinate, the
perspective and linear barycentrics (`BaryCoordKHR` and `BaryCoordNoPerspKHR`, whose
second and third components are the guest's i and j, the weights of vertices 1 and
2), and attribute parameters: attribute N's P0 is vertex 0's channel of the
per-vertex `u32x4` input at location N, and P10 and P20 are vertex 1's and 2's less
vertex 0's with the software f32 subtract (`VK_KHR_fragment_shader_barycentric`,
`Interface::barycentric`). Attribute N reads the vertex module's param N; mapping
them through the guest's `SPI_PS_INPUT_CNTL` registers is the scheduler's work. `exp
mrtN` writes a `u32x4` output at location N (`Interface::targets`), the raw bits of
the 32-bit ABGR export format. An export writes all four components (partly enabled
exports are rejected) for the lanes whose EXEC is set, so a target keeps the last
such export. The last valid-mask (VM) export captures pixel coverage independently
of DONE. A pixel whose EXEC was clear at that VM export is demoted to a helper
invocation (`shaderDemoteToHelperInvocation`) and writes no target. Emission
rejects a vertex shader without DONE POS0 or a pixel shader without DONE and VM;
a path that skips a required export sets `UNDEFINED` before status publication. A vertex lane, or a written pixel, that leaves one of the module's
outputs unwritten sets `UNDEFINED`: Vulkan leaves that output undefined, while the
guest's holds whatever its export buffer did. Integer builtin fragment inputs are
flat; the per-vertex inputs are not interpolated. The modules' buffers are at set 0
for a vertex and set 1 for a pixel module (`Interface::descriptor_set`), so the pair
shares one pipeline layout, and their status words need stores in those stages
(`vertexPipelineStoresAndAtomics`, `fragmentStoresAndAtomics`). Rejected: LDS,
barriers, compute system values, compressed or partly enabled exports, depth
(`mrtz`) and other targets, attributes 32 and up, f16 interpolation and the other
pixel system values. `run_graphics` also needs the device's color attachment and
interface component limits to cover each stage, including its built-ins. Distinct
fragment output locations plus the fragment status buffer must also fit
`maxFragmentCombinedOutputResources`.

A vertex module is a one-lane guest wave per vertex (`LaneWave`,
`docs/WAVE_LOWERING.md`): lane operations take their lane-0 meaning, the module
uses no subgroup operation and has no `WAVE_LAYOUT` check, so any host packing
runs it. Passthrough NGG programs are vertex modules too
(`TranslateOptions::ngg_passthrough`, user data from s8); the emitter drops their
`GS_ALLOC_REQ` and their primitive export only when both describe exactly the
one-vertex, one-primitive launch (`Error::Passthrough` otherwise).

A pixel module runs each 2x2 quad as one guest wave (`QuadWave`,
`docs/WAVE_LOWERING.md`): lanes 0-3 are the quad's invocations, helpers included
(`RequireFullQuadsKHR`), and lanes 4 and up are absent. Ballots and lane reads are
quad broadcasts, `HelperInvocation` gives the guest's initial EXEC, and each
invocation reports its quad's status. The module needs quad operations and
`shaderQuadControl` in the fragment stage, but no subgroup size, and has no
`WAVE_LAYOUT` check. Results that depend on packing several quads into one wave
get the one-quad result. Per-vertex inputs are read one
element at a time: the AMD driver tested crashes in `vkCreateGraphicsPipelines`
when a module loads a whole per-vertex array, with or without validation.

**Undefined results and loops.** A lane that computes a division by zero (the
divisor is replaced by one), a shift by at least the width or a bit field past 32
bits sets `UNDEFINED`, and so does reaching an unreachable block, where the
invocation returns. The interpreter stops at each of these. It also stops at some
cases the shader does not flag: such an operation in an arm that only other lanes
took (it computes pure arms for every lane, and the lane discards the value),
non-uniform lane-read indices, and its own step limit. Undefined SSA values read as
zero, as in the interpreter. Each invocation may start `spirv::MAX_LOOP_ITERATIONS`
(2^20) loop iterations in total; at the next one it sets `LOOP_LIMIT` and returns.
This bounds the run time of guest loops but does not make it short: a large loop
body in many workgroups can still exceed the driver's timeout. Loop headers that end
in a conditional branch, which the translator never builds, are rejected with
`Error::Unstructured`.

**Resources.** Set 0 holds storage buffers of 32-bit words:

| Binding | Contents |
| --- | --- |
| 0 | Status word, the user-data words, the base (low, high) the host bound for each buffer, then the flattened resource table words the module reads |
| 1 + i | Plan buffer `i`, word `k` being bytes `4k..4k+4` after its V# base |

Each buffer access uses the dense binding that the resource plan gives its pc;
anything else returns `Error::Unplanned`. Range checks use the descriptor the
program computes at run time, with the same rules as `interp::buffer`: the four
OOB_SELECT modes, swizzling, ADD_TID and the dropped low bits of dword accesses.
The shader also checks that the bound base equals the V# base, and that each
in-range access is inside the bound buffer. Instead of skipping such an access, it
sets a `spirv::status` bit. A run whose status isn't zero didn't run the guest
program, and its results must not be used.

**Scalar loads.** A scalar load that the resource plan gives a flattened-table slot
(`ResourceBinding::FlattenedSlot`) was performed by the host when it materialized
the dispatch's resources, so the shader reads the word from
`ResourceSnapshot::flattened_resource_table`, which the control binding holds
(`Interface::table_words`, `run_compute`'s `table`). An `s_buffer_load` the host
doesn't perform reads its planned buffer binding with `interp`'s rule: the dword at
`(base & !3) + offset` if the offset is aligned and `offset + 4` is within
`records` bytes, or `records * stride` with a stride (checked in 32 bits as
`offset / stride + ceil((offset % stride + 4) / stride) <= records`), else 0. The
bound base must equal the V# base and be dword aligned, or the shader sets
`BINDING_BASE`. Loads are wave-uniform, so they ignore EXEC. A scalar load from
an address only the device knows (`ResourceBinding::DeviceAddress`) returns
`Error::Unplanned`, until modules bind the device-address table. Because the
address computation is still lowered, a program with `s_load` needs `shaderInt64`.

`emit_compute` first runs `ssa::verify` and checks each operation's operand types,
including buffer accesses, so a function built or edited outside the translator is
rejected (`Error::Invalid` or `Error::Unsupported`) instead of lowered to invalid
SPIR-V. A lane read past the wave sets `UNDEFINED` in compute (`ABSENT_LANE` in a
graphics stage) and reads lane 0. In a vertex module lanes 1 to W - 1 are absent:
a read of one gives 0 and sets `ABSENT_LANE`.

`guest::run_compute` binds guest memory: bindings with the same base, length and
words share one host buffer, so a store through one is seen through the other, and
any other overlap between bindings is rejected with `Error::GuestInterface`.
`binding::run_compute_batch` binds the same layout through a
`VK_EXT_descriptor_buffer` ring, many dispatches per submission, without
creating a descriptor set per dispatch; the emitted modules are unchanged (see
[GPU scheduling](GPU_SCHEDULING.md)).

**Floats.** The IR's float operations are exact IEEE: round to nearest even,
denormals kept, and `interp` computes them with Rust's f32 operations. The
translator already turns the guest's MODE (denormal flushing, DX10 clamp, NaN
quieting) into explicit operations. A module that uses f32 declares the
`RoundingModeRTE` and `SignedZeroInfNanPreserve` execution modes for 32 bits,
reported as `Interface::float32`. The runner checks these device features.
Addition, subtraction and multiplication use integer bits throughout, so they
need no optional `shaderDenormPreserveFloat32` feature and cannot be contracted
or flushed by the host. `Interface::denorm_preserve32` is false. Multiplication
explicitly requires `shaderInt64` for the exact 24-by-24-bit significand product;
the interface records that requirement and the runner checks it. Add/subtract
need only 32-bit integer arithmetic. This is the same lowering on every vendor;
there is no approximate native-arithmetic fallback.

The integer path aligns significands with guard, round and sticky bits,
normalizes by the most significant set bit and rounds once to nearest even.
Subnormal output is shifted with a sticky bit before that rounding, including
results that round up to the smallest normal. Overflow produces signed infinity;
exact opposite-sign cancellation produces +0, -0 + -0 produces -0, and a
multiply's zero has the XOR of its operand signs. NaNs and invalid arithmetic
are selected explicitly; the translator still owns guest source-order payload
selection and IEEE_MODE quieting. Every emitted shift is bounded below its
integer width, including discarded select arms. The host float-control
requirements follow the [Khronos float controls specification](https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceFloatControlsProperties.html);
integer operations and bitcasts follow [SPIR-V](https://registry.khronos.org/SPIR-V/specs/unified1/SPIRV.html).

Other lowered operations include negation and absolute value on the sign bit, so a
NaN keeps its payload; floor, ceiling, truncation and round-to-even, where a
denormal input gets the result its sign gives, such as -1 for floor of a negative
one, without the device rounding it; every comparison, on the bits (NaNs
unordered, the zeros equal, other values ordered by their sign and magnitude), so
a denormal compares as itself; minimum and maximum with `interp`'s rule (a NaN
operand yields the other, and -0 < +0), also on the bits; conversions from 32-bit
integers with round to nearest even;
and conversions to 32-bit integers, where NaN or a truncated value outside the
integer's range sets `UNDEFINED` and converts 0; and `fma` on the bits, rounded
once: the exact 48-bit product and the addend share a 64-bit word, the larger's
leading bit at bit 62, and the smaller is jammed only below bit 47, so a
cancellation moves the leading bit at most one place and the sticky bit stays
below the rounding bits; infinity times zero and infinities of opposite signs are
invalid (0xFFC00000), and a NaN operand returns quieted, a's before b's before
c's (the translator's guest NaN rules apply on top). Rejected: division, square
root, reciprocals, exponentials, logarithms, sines and cosines, which Vulkan
computes within some ULPs; `ldexp`, whose overflow Vulkan
leaves undefined; round-toward-zero conversions, since Vulkan allows the
`FPRoundingMode` decoration only on 16-bit results; and width conversions.

**LDS.** The dispatch's LDS allocation (`lds_bytes`, at most `spirv::MAX_LDS_BYTES`)
is a zero-initialized workgroup array of `lds_bytes / 4` words
(`shaderZeroInitializeWorkgroupMemory`), declared only if the program uses LDS and
reported as `Interface::lds_bytes`. Accesses follow `interp`: a dword past the
allocation reads 0 and a store to it is dropped, reads ignore EXEC, and a byte or
half-word store replaces only its bits with an atomic compare-exchange loop, so other
lanes' bytes of the same dword survive and a byte several lanes store is one lane's.
`s_barrier` lowers to a workgroup control barrier with acquire-release
workgroup-memory semantics. Each LDS store has a subgroup control barrier before and
after it: the guest wave runs in lockstep, so the wave's earlier reads must not see
it and its later reads must. The runner rejects allocations above the device's
`maxComputeSharedMemorySize`, or devices without
`shaderZeroInitializeWorkgroupMemory`, with `UnsupportedDevice`.

**LDS atomics.** An `LdsAtomic` with a 32-bit operation (swap, compare-swap,
add, subtract, reverse subtract, signed and unsigned min and max, and, or, xor,
inc, dec, mask-or, clamped subtract, wrap, and the float `ds_cmpst_f32`,
`ds_add_f32` and `ds_min_f32`/`ds_max_f32`) follows `interp`:
active lanes whose dword lies inside the allocation apply it in lane order, each
getting the value it replaced, and other lanes get 0. A wave's entire instruction
has one order across addresses, matching the wavefront-wide global LDS order
described by the [AMDGPU GFX10-GFX11 memory model](https://llvm.org/docs/AMDGPUUsage.html#memory-model-gfx10-gfx11).
For a multiwave workgroup, a finite loop gives each subgroup one turn in subgroup-id
order; every invocation meets a workgroup barrier before the phase and after each
turn, outside the selected subgroup's branch. No subgroup spins waiting for another.
Other LDS observers therefore cannot see a partly completed instruction. The lanes
of the dword (grouped by the lowest pending lane, one group per dword) fold their
operations, broadcast lane by lane, from the dword's value, and the lowest lane
stores the result with a compare-exchange. Its retained retry is conservative:
the ordered phase prevents other waves from contending with it. `LdsAppend` (`ds_append`,
`ds_consume`) is one atomic add or subtract by the wave's lowest launched lane
(EXEC doesn't matter, as in `interp`), whose
old value every lane gets; a counter past the allocation is untouched and reads 0.
Subgroup barriers before and after each order it with the wave's other LDS
accesses. In a multiwave workgroup, atomic and append sites need the same
all-invocation reachability proof as a workgroup barrier, including loop-limit
exits; optional sites, sites following or inside loops, and sites bypassed by
an exit fail with `Error::SkippableAtomic`. Singlewave sites keep the existing
lowering without these workgroup barriers or restrictions. The float operations
keep `interp`'s rules on the bits alone, so they need no float controls:
`ds_cmpst_f32` compares as floats (+0 equals -0, a NaN equals nothing, denormals
as themselves); `ds_add_f32` flushes denormal operands and sums to zeros of their
sign as the float mode says, adds with the software f32 add (an invalid sum is
0xFFC00000) and returns a NaN operand quieted, the data's first; `ds_min_f32` and
`ds_max_f32` order denormals as zeros of their sign, with positive ones just above
+0, keep the data on a tie for min, yield the other operand for a NaN one and
return a signaling NaN quieted. 64-bit atomics, which would need LDS aliased as
64-bit words (`VK_KHR_workgroup_memory_explicit_layout`) and
`shaderSharedInt64Atomics`, are rejected.

**Limits.**

- Within one instruction, SPIR-V doesn't define the order of different lanes'
  stores to the same dword, while the interpreter stores in lane order.
- Vulkan requires every invocation of the workgroup to reach each `s_barrier`. The
  interpreter instead releases a barrier when the other waves have ended. So
  `emit_compute` lowers a barrier only if every invocation reaches it: its block
  must dominate every reachable exit (a guest return, an unreachable block, or
  a loop header's injected iteration-limit return), and
  no loop may run before it or around it, since the `LOOP_LIMIT` bound returns.
  Anything else fails with `Error::SkippableBarrier` rather than risking a hang or
  device loss. This also rejects a barrier in one branch when another branch
  loops forever and eventually returns at the loop limit. This rejects valid
  guest programs with loops before a barrier.
- No test catches a missing subgroup barrier around LDS stores: devices tested so
  far keep a subgroup in lockstep without them.
- An arithmetic NaN's payload is not defined by the IR. The translator quiets NaN
  results explicitly, so translated programs match `interp` bit for bit, but SSA
  that skips that, such as the add of `v_mad_f32`, may differ in a payload.
- Software add/subtract/multiply uses substantially more instructions than native
  float arithmetic. Instruction growth and exact output are tested; sustained
  title-shader performance is unmeasured. An optimized native path would need
  explicit device capability selection and independent exactness validation.
- Buffers are declared `Aliased` but not `Coherent`. Communication between
  invocations through buffers during one dispatch is not claimed.
- A loop header that holds a store and ends in a conditional branch is rejected
  with `Error::Unstructured`.
- No test triggers `WAVE_LAYOUT`: a device that honours the required subgroup size
  never sets it.
- Only the check harness in `nw-vulkan` (`guest::run_compute`) runs modules. It
  copies buffers from host vectors. Binding canonical guest memory through the
  scheduler is later work.

**Cost.** Emission takes O(v + b) time and memory for v values and b blocks, plus a
constant number of instructions per buffer, scalar or LDS dword, lane read, loop
header, float arithmetic, rounding, minimum or maximum, float-to-integer conversion, LDS atomic
and return. Verification also constructs dominators, and barrier validation costs
O(e log b + k*x) time for e edges, k synchronization sites and x exit sites, including loop
headers, with O(v + b + e) memory. A register window costs O(w) selects for w registers. At run time, an
LDS atomic costs O(a) broadcasts and folds for a active lanes per attempt, and one
compare-exchange per dword updated and attempt. Multiwave ordering adds O(s) turn
and barrier steps per invocation for s subgroups; s is at most 32, checked by the
1024-invocation workgroup limit before emission. Its emitted loop has constant size
across increasing workgroup sizes (`multiwave_atomic_synchronization_is_bounded`).
In a release build, chains of 1,000,
2,000, 4,000 and 8,000 instructions emitted 6,504, 11,504, 21,504 and 41,504 words
in 0.16, 0.25, 0.49 and 1.0 ms. Ids are checked against SPIR-V's universal bound
(`Error::TooLarge`). `module_size_grows_linearly_with_the_program`
checks the word counts.

Software float arithmetic has a substantial constant cost: for 1, 10
and 100 raw SSA operations, add emits 1,126 / 7,255 / 68,545 SPIR-V words,
subtract 1,131 / 7,305 / 69,045, multiply 1,091 / 6,644 / 62,174, and fused
multiply-add 1,620 / 11,862 / 114,282. Each additional operation costs 681, 686,
617 and 1,138 words respectively, including explicit exceptional handling. `portable_arithmetic_has_fixed_cost_and_no_native_float_operations`
checks this linear growth and absence of native float arithmetic/denormal capability.
These are emitted-code costs, not GPU timing or throughput measurements.

**Tests.** `tests/spirv.rs` checks module structure, rejections (including operand
types without the interpreter's meaning) and growth. Its
ignored tests run `spirv-val --target-env vulkan1.3` on every fixture, and on
every float program, after checking that it declares the float controls (the
float LDS atomics, on the bits alone, declare none) and has no native float
arithmetic or denormal capability.
`nw-vulkan/tests/guest.rs` has these ignored GPU tests:

- Twelve integer fixtures (`testing::int_programs`), compared with expected values
  computed per wave without the compiler. The nine without LDS run 64 invocations:
  one full wave64, or two wave32 waves; the three LDS fixtures run one wave32's lanes.
  The interpreter checks the same expectations, running two wave32 waves as a
  workgroup that shares memory. `int-ops` covers most
  integer operations, including high multiplies, find-bit, bit fields, carries, a
  shuffle, a register window and a 64-bit multiply-add; `two-exit-loop` has a loop
  merge with a phi, and `nested-break` breaks from an arm of an inner loop.
  `lds-exchange` stores and reads dwords, bytes, sign-extended half-words and
  dwords past a 256-byte allocation, against a byte model of the rules above.
  `lds-forms` covers zero-initialized LDS, a 64-bit store, a half-word store with
  lanes masked off by EXEC, unsigned half-word and signed byte reads, and a
  two-dword read whose address wraps.
  `lds-atomics` applies every integer atomic to dwords all lanes share, so each
  lane's result depends on the lanes before it, adds and swaps at addresses from
  the input that spread lanes over sixteen dwords, half of them past the
  allocation, and also covers an address past the allocation, lanes masked off by EXEC, two appends and a consume, an append
  past the allocation and a readback, against a sequential model.
  `scalar-loads` reads an `s_load` the host performed, and `s_buffer_load`s from
  their buffer: at a constant offset, and with offsets from a VGPR past the end,
  past 2^32, across a record's end with an 11-byte stride, inside a 2-byte
  stride's records only because they span more than 2^32 bytes, and unaligned
  where those records would cover it.
- `testing::float_programs`: 33 programs (add, subtract, multiply, minimum,
  maximum, the four roundings, four conversions, 14 comparisons, an add with
  negated absolute operands, a clamped multiply, and `ds_add_rtn_f32`,
  `ds_min_rtn_f32`, `ds_max_rtn_f32` and `ds_cmpst_rtn_f32` applied to a dword
  per lane) over 64 lanes: 32 edge cases (signed zeros, a denormal and its
  negation, ties, integers that round to even, the integer limits, infinities,
  quiet, signaling and payload NaNs), each met by its neighbour both ways round,
  and 32 designed pairs (denormal and zero ties, a quiet or signaling NaN with a
  number both ways round, two signaling NaNs, infinities with numbers, an
  invalid product, sums that are denormal, zero or overflow, addition ties), at
  wave32 and wave64, in the default MODE (denormals flushed, DX10 clamp), with
  input denormals kept but results flushed, and in IEEE mode with denormals,
  compared bit for bit with the interpreter, NaN payloads included. The LDS
  programs check the returned old value too.
- `portable_float_arithmetic_matches_native_oracle`: 45,494 pairs per add/subtract/
  multiply (136,482 exact results for one supported wave), using every edge pair,
  every finite exponent near cancellation/rounding distances, explicit multiplication
  halfway/underflow/overflow cases and 16,384 fixed-seed full-bit random pairs.
  The independent oracle uses native CPU f32 arithmetic, plus guest NaN
  source-order/quiet rules. `UnsupportedDevice` fails this test; only an unsupported
  wave size is skipped. Buffers/status and synchronization-validation messages
  are checked on every dispatch.
- `fused_multiply_add_matches_native_oracle`: `v_fma_f32` over 140,288 triples
  in IEEE mode: every edge triple; 4,096 random products with the negated
  rounded product as addend, so the result is the product's exact rounding
  error; addends every third exponent below and above products near 1, of both
  signs; and 16,384 full-bit random triples. Every lane must match the
  interpreter bit for bit, and where no operand is a NaN the interpreter must
  match the CPU's correctly rounded `f32::mul_add`.
- Negation and absolute value, which the translator folds into integer operations,
  through an SSA edit, against the sign bit flipped or cleared.
- Each edge case converted alone to a signed and an unsigned integer through an SSA
  edit that skips the translator's clamp: `UNDEFINED` exactly for NaN and for
  values out of range.
- Every lane stores a different byte to one LDS byte; the result must be one lane's.
- `lds_atomics_are_one_step_per_wave`: 256 invocations add 1 to one of two LDS
  dwords (by lane bit 5, so a wave64 updates both, one group led by lane 32), 20
  times per device; each 32 lanes must get a contiguous run of old values and each
  sum must be 128.
- `lds_atomic_address_groups_preserve_one_wave_order`: 256 invocations, with
  alternating waves visiting two counters in opposite lane-address order. Each
  wave contributes equally to both, so its returned predecessor count must agree
  across addresses. The unchanged emitter failed this oracle on actual GPU before
  adding ordered phases; the interpreter passes it.
- `ordered_lds_appends_keep_each_waves_result`: multiwave append and consume
  phases retain each wave's own returned counter value.
- `guest_triangles_match_the_interpreter`: `testing::graphics_programs` draws one
triangle, its three vertices at different w, onto three `R32G32B32A32_UINT` 64x64
targets. The vertex program picks each vertex's position and attribute by its index;
the pixel program reads attribute 0's P0, P10 and P20, interpolates one channel with
the perspective and one with the linear barycentrics through the fused
`v_interp_p1/p2_f32`, exports raw parameters of a denormal and a large channel, the
barycentrics and fragment coordinate, exports its first target again with EXEC
narrowed to j < 0.3, and keeps only pixels with i < 0.6. Each written pixel is
replayed on the interpreter with the barycentrics and coordinate the device gave it,
and every target must match bit for bit, as the last export with the lane's EXEC
set. Pixels clearly inside the triangle and the kept region must be written, and
those clearly outside or killed must leave every target clear. The device's
perspective and linear i and j must be within 0.01 of the CPU's, at wave32 and
wave64 per device. `graphics_pixel_program_writes_kills_and_overwrites` checks the
pixel program's interpreter run, including the kill and the narrowed export, against
values computed in the test.
- `lds_across_waves`: a 64-invocation workgroup (two wave32 waves, or one wave64)
  exchanges LDS values across three `s_barrier`s, 20 times per device. On the CPU,
  `ComputeRun::run_group` runs the same program as an interpreter wave group.
- A buffer-mode matrix: eight V# variants, each on the load and the store side,
  over one full wave of each size, compared word for word with the interpreter.
- Aliased bindings: the load and store V#s name one guest buffer; both bindings
  read back the interpreter's result. Partially overlapping bindings are rejected.
- Negative runs that must set `BINDING_RANGE`, `BINDING_BASE` (also for scalar
  loads, with a moved and an unaligned base); a lane read of an absent lane in a
  4-thread group, which succeeds and reads 0; a lane read past a full wave
  (`UNDEFINED`);
  `UNDEFINED` (a shift by a guest value, made by editing the SSA) and
  `LOOP_LIMIT` (an endless guest loop).

```powershell
cargo test -p nw-shader --locked --test spirv -- --include-ignored
cargo test -p nw-vulkan --locked --test guest -- --include-ignored --test-threads=1
```

A device that can't require the wave size for compute, or lacks maximal
reconvergence or `computeFullSubgroups`, reports `Error::UnsupportedWave`, and the test prints an explicit skip.
The same happens where selection picks a lowering other than the module's.
NVIDIA devices only have 32-lane subgroups, so selection picks `Paired` for wave64,
and the device tests lower wave64 modules that way there (`docs/WAVE_LOWERING.md`,
WP3). A device whose subgroup size range includes 64 runs them as `Native { 64 }`. `neonwake vulkan-info` reports each
device's `required_size_stage_bits` and its wave-lowering row (`waves`).
The float tests also skip a program on a device without the float controls it
needs (`Error::UnsupportedDevice`). The portable arithmetic oracle treats that as
a failure. On RTX 5090 / driver 617.42, all 29 float programs now run at wave32
in default and IEEE mode, including add/subtract/multiply despite the device
reporting no f32 denormal preservation. The separate native-CPU arithmetic oracle
passes all 136,482 exact results. Since WP3 the wave64 float programs run there
paired; a second vendor, and wave64 on 64-lane subgroups, remain untested. `vulkan-info` reports float controls.
Hardware checks retain Khronos synchronization validation and disable implicit
layers with `VK_LOADER_LAYERS_DISABLE=~implicit~`. Authored shader evidence does
not establish target-title playability.

### Mesh lowering (#88: `Native` and `Paired`)

`spirv::emit_mesh` lowers a geometry (NGG primitive shader) function to a
`VK_EXT_mesh_shader` module (`MeshEXT`, SPIR-V 1.6), one workgroup per subgroup the
host forms. It implements `docs/NGG_CONTRACT.md` §9 under the `Native` wave model
of [WAVE_LOWERING.md](WAVE_LOWERING.md): the host subgroup is the guest wave (W =
64), the local size is `[W, waves, 1]`, guest thread `t = W * SubgroupId +
SubgroupLocalInvocationId`, and a subgroup of T < T_max threads runs partial waves
whose lanes past T are absent, exactly as a partial compute workgroup.

Under `Paired` (wave64 on a 32-lane device, WP3's compute model) the local size is
`[32, waves, 1]`: one host subgroup per guest wave still, each invocation j
carrying guest threads `t0 = 64 * SubgroupId + j` (slot 0) and `t0 + 32` (slot 1).
The emitter's Paired machinery does the rest: lane-varying values, the launch
VGPRs included, are emitted once per slot, and per-lane writes, exports included
(their EXEC bit is lane-varying), once per slot for the slot's thread; ballots and
lane reads combine the two slots; a branch on a lane-varying value is refused.
The mesh state that is per thread is per slot: the `exp prim` value, the pos0 and
parameter "written" flags and the usability word, which each slot publishes, so
all T_max words are written before the final barrier. What is per wave or per
workgroup is emitted once per invocation: GS_ALLOC_REQ is recorded by guest lane
0 (slot 0 of host lane 0) (contract §9.4), each `s_barrier` and the module's two
barriers are one `OpControlBarrier` covering both slots (§9.6), and
`OpSetMeshOutputsEXT` keeps its uniform count. The launch record, `T_max` and the
outputs are those of `Native`; only the host subgroup size and local size differ.

**Launch values.** `TranslateOptions::ngg` maps user data to s8+, s2 to
`GsTgInfo`, s3 to `MergedWaveInfo` and v0..v8 to `NggVgpr(k)`, with initial EXEC
the present lanes. The module reads them from a launch buffer (binding
`FIRST_BUFFER_BINDING + buffers`, `MeshInterface::launch_binding`) holding one
record per workgroup, record `WorkgroupId.x`. `mesh::LaunchLayout` is the layout,
register-major so a wave's lanes read consecutive words:

| Word | Value |
|------|-------|
| 0 | `gs_tg_info` (s2) |
| 1 | T, the subgroup's threads |
| 2 + w | `merged_wave_info` (s3) of wave w, w < waves |
| 2 + waves + k * T_max + t | v_k of thread t, k < 9 |

The draw path writes the subgroup former's values verbatim; a VGPR of an absent
lane reads 0. The module computes record words in 32 bits, so
`LaunchLayout::max_workgroups_per_dispatch` = `floor((2^32 - 1) / words())`
bounds one dispatch: the draw path splits dispatches against it, as it must
against `maxMeshWorkGroupCount`. s0-s1 and s4-s7 are not modelled (the contract leaves them to the
driver) and read as uninitialised registers do.

**Module shape.** The guest program becomes a SPIR-V function `guest`, every exit
of which returns, called once from `main`:

1. `OpSetMeshOutputsEXT(n, n)` with `n = min(T, T_max)`, in uniform control flow
   before anything is written, so every export writes its slot in place (§9.5).
   Thread 0 stores zeros to the four allocation words, then an entry workgroup
   barrier (`AcquireRelease | WorkgroupMemory`) publishes them before any wave
   runs (§9.3).
2. `guest()`. `s_sendmsg GS_ALLOC_REQ` is recorded by lane 0 of the sending wave
   (the message is scalar and control flow is wave-uniform): an atomic count of
   requests and atomic stores of `M0[10:0]` and `M0[22:12]`, and, if the wave has
   already executed an export instruction (a private flag every export sets,
   whatever EXEC holds), the order word. `exp pos0` writes `Position[t]` and records whether pos0 was
   exported without a NaN component; `exp paramN` writes `u32x4` location N at slot
   t; `exp prim` keeps its value in a private variable (§9.4, §9.7, §9.8). Any
   other message or export target is refused (`Error::Unsupported`).
3. Each invocation publishes whether vertex slot t is usable, then the final
   workgroup barrier (§9.6). Nothing written by another subgroup is read before it.
4. After the barrier the allocation is read once and checked; the no-message
   passthrough mode allocates the input counts from s2 (§9.4). Thread t writes
   primitive slot t: the indices of `exp prim` fields 0/10/20 (9 bits), rotated
   `(a, b, c) -> (c, a, b)` (a line's ends swapped) when the last vertex provokes,
   and `CullPrimitiveEXT` for a null primitive, a slot at or past P, a missing
   export, a corner at or past V, or a corner without a usable position (§9.7,
   §9.10). A culled slot's indices are 0.
5. The status is flushed to the control word once.

**Diagnostics.** Status bits name what the guest did wrong, and the workgroup's
primitives are culled instead of drawing garbage: `MESH_ALLOCATION` (a second
request, no request without `PRIMGEN_PASSTHRU_NO_MSG`, counts above T,
exactly one zero count, or a request after an export of the same wave),
`MESH_INDEX` (a live primitive naming a vertex at or
past V), `MESH_LAUNCH` (a record whose T does not need exactly the module's
waves), `UNDEFINED` (an allocated vertex without its pos0 or parameter export),
and the compute bits such as `ABSENT_ACCESS`.

Recorded deviation from contract §9.4: an export by one wave before another
wave's request is not detected. The waves' relative order is not observable
without a barrier between them, and adding one would change the guest's
synchronisation; only the same wave's order is checked, which needs none.

**Requirements.** `Interface::mesh_requirements` gives `mesh::MeshRequirements`,
the fields of `nw_vulkan::mesh::Requirements` (#92): local size, T_max output
vertices and primitives, 4 components per parameter, 16 bytes per vertex output
(pos0 and each parameter) and 4 per primitive, shared memory `LDS + 4 * (4 +
T_max)`, a required subgroup size of W with full subgroups, BASIC and BALLOT (and
SHUFFLE when used), and maximal reconvergence. `mesh::select_mesh` picks the
lowering against `DeviceWaves` with the mesh stage's bits, from compute's
candidates: `Native` with W, then for wave64 `Paired`, else a rejection naming
the constraints each candidate fails. So a 32-lane-only device (the RTX 5090
and the RTX 4070 Ti SUPER) runs a wave64 program as `Paired`, never as a
module for a size it cannot run. `nw_vulkan::mesh::Requirements` converts from
`MeshRequirements` (`From`), field for field. No workgroup variable of a mesh
module has an initializer, the guest LDS included: it is undefined at launch
(contract §9.3), unlike the compute path's zero-initialised LDS. So
`MeshRequirements::zero_initialize_workgroup_memory` is false.

**Decisions.**

- Decision: one module per wave count (`T_max = waves * W`), not one at 256
  threads — because the local size and the declared output limits are fixed at
  compile time, and a 256-thread module would run up to three idle subgroups and
  declare four times the outputs for a one-wave subgroup; the draw path groups
  subgroups by `ceil(T / W)`. Enforced by the `MESH_LAUNCH` fixture and the
  cache-key test.
- Decision: the epilogue reads the allocation only after the final barrier and
  publishes usability before it — because only then has every wave sent its
  request and exported its vertices. Enforced by running every module with its
  subgroups in both orders.
- Decision: NaN positions and unexported positions cull the primitives that name
  them — because the hardware culls them (§9.7) and a mesh shader would draw them.
  Enforced by the `nan-position` and `unexported-parameter` fixtures.
- Decision: slice 1 refuses the outputs it has no fixture for by name in
  `check_mesh` rather than emitting them unverified — because a wrong clip distance
  or point size is a silent rendering error.
- Decision: point lists are refused (`PA_SU_POINT_SIZE`) rather than drawn with a
  `PointSize` of 1.0 — because the guest's size comes from that register, which is
  not decoded, and a mesh point without a `PointSize` write has an undefined size
  (or needs `maintenance5`). Enforced by the policy and `check_mesh_lowering`
  tests.
- Decision: the allocation words are zeroed by thread 0 behind an entry barrier,
  and the guest LDS has no initializer, not `OpConstantNull` initializers
  (contract §9.3) — because an initializer needs
  `shaderZeroInitializeWorkgroupMemory`, which the mesh gate does not request,
  and the contract leaves the guest's LDS undefined at launch. `usable` needs
  no zeroing: each of the T_max invocations stores its own word before the
  final barrier and the epilogue reads only words below T_max after it.
  Enforced by the evaluator, which fails on a read of an unwritten workgroup
  word without an initializer (allocation words, `usable` and guest LDS
  alike), by `request-at-start-from-wave-1`, whose wave 1 requests before any
  guest barrier and runs first in the reversed order, and by a test that finds
  no initialised workgroup variable in any fixture's module.
- Decision: a request after an export of the same wave is detected with a
  per-invocation private flag, not a per-wave "requested" flag checked at each
  export — because only one wave requests, so a "requested" flag would flag every
  export of the other waves; the export flag is set at every export instruction
  whatever EXEC holds, so it is uniform in the wave and needs no
  synchronisation. Enforced by the `export-before-request` fixture, and by
  `export-before-request-without-lane-0`, where the recording lane 0 has EXEC
  clear at every export of its wave.
- Decision: `Paired` mesh reuses WP3's slot pairing (two guest lanes per
  invocation, one 32-lane subgroup per guest wave), not two host subgroups per
  guest wave — because it is the lowering compute already runs and validates on
  32-lane devices, it halves the invocations (four waves fit the RTX 4070 Ti
  SUPER's 128 mesh invocations, which `Native` at 256 would not), and it keeps
  the launch record, the allocation words and both barriers unchanged: no lane
  read crosses a subgroup. Enforced by every fixture executed under `Paired` at
  subgroup size 32 in both subgroup orders, and by the Vulkan gate test that
  converts each fixture's requirements.
- Decision: per-thread mesh state is per slot and declared twice only under
  `Paired`; a `Native` module is byte-identical to before — because sharing one
  `exp prim` or usability variable between the slots would lose slot 0's
  primitive to slot 1's, and a `Native` change would invalidate cached modules
  (`COMPILER_VERSION` is unchanged). Enforced by the fixture outputs (a mutation
  sharing the variables culls or misindexes the upper half) and by comparing every
  fixture's `Native` words before and after the change.

**Costs.** Emission is O(n + p) for n SSA values and p exported parameters; the
prologue and epilogue are a constant number of instructions (three corners at
most). A module declares T_max vertices and primitives and O(T_max) words of
workgroup memory beyond the LDS. Per invocation, the epilogue is O(1); the launch
record is `2 + waves + 9 * T_max` words.

**Tests.** `testing::ngg` holds authored NGG programs (no title code): workgroup
thread ids from the wave index and `v_mbcnt`, LDS and `s_barrier` across waves,
GS_ALLOC_REQ with counts other than the launched ones, null primitives, each output
primitive type with the first and the last vertex provoking, waves with no vertices
or primitives, partial waves, NaN and ±infinity positions, a missing parameter,
invalid allocations (two requests, none, no vertices, requested vertices or
primitives above T through a wrapping delta, a request after the wave's exports),
a request with lane 0's EXEC bit clear, one from wave 1 and one from wave 1
before any barrier (M0 from s2), a late request whose lane 0 exported nothing,
the no-message
passthrough at 256 vertices and primitives (9-bit counts), a mismatched launch and
the `T = T_max - W` boundary. param0.z is v5 of each wave's last lane, so an absent
lane that read the record's junk instead of 0 shows. `tests/mesh.rs`
runs them in the interpreter against expectations worked out from the formation,
lowers them, validates every module with `spirv-val` (Vulkan 1.3, ignored without
the SDK), and executes every module with `tests/mesh/eval.rs`, a SPIR-V evaluator
that runs one subgroup at a time between barriers in lockstep over structured
control flow, in both subgroup orders, comparing the outputs with the interpreter's.
The evaluator enforces the rules the module relies on: an unwritten workgroup word
without an initializer is undefined and fails when read; every barrier orders
workgroup memory at its own scope; `OpSetMeshOutputsEXT` is called once, by every
invocation, with uniform counts, before any output store, and no store reaches a
slot at or above its count.
Rejection tests cover each refused message, export, policy field, lowering and wave
count, an exit before the barrier, and `select_mesh` on a 32-lane-only device.
Targeted mutations of the emitter (dropped or moved barriers, barrier scope and
semantics, `OpSetMeshOutputsEXT` after `guest`, swapped connectivity fields, wrong
rotation, null bit, NaN test, implicit allocation and its count width, lane 0
recording, request, order and launch checks, culled indices, usability, launch
record offsets and absent lanes, the entry zeroing, output counts, the wave-count
check) are each caught. Every fixture also runs as `Paired` at host subgroup size
32, and mutations of the slot mapping (slot 1 on slot 0's thread, one shared
private export state) are caught; a wave-uniform export is performed in both
slots.

**Limits.** No device available runs a wave64 `Native` mesh module (the 32-lane
NVIDIA devices); `Paired` is what they run. The draw path that forms subgroups and
binds the launch buffer, the slice-1 refusals above, primitive parameters and
window-space positions are later work.

## Tests and limits

`tests/canonical_memory.rs` tests alias invalidation, immutable captured bytes,
remapping, permissions, bounds, missing descriptors/user data, compiler budgets,
strict options and wave32/64 divergent loops with independent expected outputs.
The loop shaders are compiled through canonical snapshots and interpreted in the
synthetic machine. This proves compiler-input integration, not canonical runtime
load/store execution. The interpreter's sparse, zero-filling fixture memory is
deliberately confined to the reference harness and is never the guest memory owner.

Imported unit and integration tests cover graph/SSA invariants, branch selections,
loops, EXEC masks, cross-lane operations, rounding, computed jumps and
optimization. The imported MODE-register tests were removed, and need to be rewritten.
`tests/limits.rs` tests the limits above. Optimized and unoptimized results are compared, and selected tests
also compare independent expected values or a direct control-flow oracle.

Texture upload, runtime RT structures, console equivalence and target-title
performance are not established. Guest compute runs on a device only through the
check harness above.
Low-level lenient MODE behavior remains available for upstream regression
experiments; the canonical-memory entry point always rejects it.

Next: scalar loads through the device-address table, 64-bit LDS atomics, GDS, the
other float operations Vulkan doesn't compute exactly, vertex fetch and pixel
buffers in graphics stages, and binding guest memory through the scheduler.
