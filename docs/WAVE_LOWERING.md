# Guest wave modes and wave lowering

Issue: [NW-07 #8](https://github.com/wololo-wololo/Neonwake/issues/8). The design and
its evidence are in that issue's research comments (parts 1-4). This document records
what is implemented, in work-package order, and its exact limits.

## Scope of work package 1 (WP1)

WP1 is plumbing. It does not change how any module that runs today is emitted or run.

1. **Guest wave mode per stage** is decoded from register values (`nw_gpu::waves`).
   Dispatches also carry the program's wave-shared VGPR count.
2. **Translation refuses wave-shared VGPRs** (`TranslateOptions::shared_vgpr_blocks`). No
   lowering models them.
3. **Selection** is one pure function: `nw_shader::wave::select` maps (stage, guest wave,
   device facts) to a wave lowering, or to a rejection that names every failed constraint.
4. **Device profile.** `nw_vulkan::Details` records the facts selection needs.
   `vulkan-info` prints each device's selection matrix.
5. **Cache key and interface.** `Lowering::Compute` carries the selected wave lowering.
   The module's `Interface` records it together with the host subgroup size the pipeline
   must require. A module lowered for one lowering never serves another.

## Register fields

Source: Mesa's register database for gfx10.3, `src/amd/registers/gfx103.json`, read
through a public mirror on 3 December 2026. The KytyPS5 fork reads the same wave bits
(#8 part 4, §19). Offsets are dword offsets within the register space that `nw_gpu`
names.

| Register | Space, offset | Field | Bits | Meaning |
|---|---|---|---|---|
| `COMPUTE_DISPATCH_INITIATOR` | packet payload | `CS_W32_EN` | 15 | Compute runs in wave32 (already decoded) |
| `COMPUTE_PGM_RSRC3` | SH `0x228` | `SHARED_VGPR_CNT` | 3:0 | Wave-shared VGPR blocks |
| `VGT_SHADER_STAGES_EN` | context `0x2D5` | `HS_W32_EN` | 21 | Hull/LS-HS stage runs in wave32 |
| | | `GS_W32_EN` | 22 | Geometry stage (ES-GS, NGG primitive shaders) runs in wave32 |
| | | `VS_W32_EN` | 23 | Hardware vertex stage runs in wave32 |
| `SPI_PS_IN_CONTROL` | context `0x1B6` | `PS_W32_EN` | 15 | Pixel stage runs in wave32 |
| `SPI_SHADER_PGM_RSRC2_PS` | SH `0x00B` | `SHARED_VGPR_CNT` | 31:28 | |
| `SPI_SHADER_PGM_RSRC2_VS` | SH `0x04B` | `SHARED_VGPR_CNT` | 31:28 | |
| `SPI_SHADER_PGM_RSRC2_GS` | SH `0x08B` | `SHARED_VGPR_CNT` | 31:28 | |
| `SPI_SHADER_PGM_RSRC2_HS` | SH `0x10B` | `SHARED_VGPR_CNT` | 31:28 | |

LLVM's `AMDGPUUsage` documents the compute field. Its unit is blocks of 8 VGPRs, values
0-15 apply only to wave64, and it must be 0 in wave32. The graphics fields are taken to
have the same unit [inference]. A clear wave32 bit means wave64.

**What is not decoded.** The draw decoder does not read context registers, and
`CLEAR_STATE` resets them to driver-chosen defaults that it does not model. Draw-time
graphics state is #19's work. WP1 provides the field decoders that work calls. It does
not attach a wave mode to `Op::Draw`.

A dispatch's `shared_vgprs` is `None` when `COMPUTE_PGM_RSRC3` was not written earlier in
the same submission. Its value is then unknown. A caller must refuse such a dispatch,
never compile it as 0.

## Lowerings and selection

| Lowering | Stage | Host shape | Implemented |
|---|---|---|---|
| `Native { subgroup }` | compute | One guest lane per invocation, host subgroup = guest wave | Yes; since WP2 a host workgroup of one full subgroup per guest wave |
| `Paired` | compute, W = 64 on S = 32 | Two guest lanes per invocation | No (WP3) |
| `QuadWave` | pixel | Each 2x2 quad is one guest wave | No (WP4) |
| `LaneWave` | hardware vertex | Each vertex is one guest wave | No (WP4) |

Graphics modules are still emitted with the pre-WP4 per-lane subset. Their interface
records no wave lowering, and `run_graphics` is unchanged.

Selection tries the candidates in order and picks the first whose constraints all hold.

- **Compute.**
  - `Native(S = W)` needs W in `[minSubgroupSize, maxSubgroupSize]`.
  - `Paired(S = 32)` needs W = 64 and 32 in that range.
  - Both also need: `subgroupSizeControl` and `computeFullSubgroups`; compute in
    `requiredSubgroupSizeStages` and in the subgroup-supported stages; BASIC and BALLOT
    operations; and `shaderMaximalReconvergence`.
- **Pixel → `QuadWave`.**
  - Needs fragment in the subgroup-supported stages and the QUAD operation.
  - Needs `shaderMaximalReconvergence`, `shaderQuadControl`,
    `shaderDemoteToHelperInvocation` and `fragmentStoresAndAtomics`.
  - The fragment stage's subgroup size is not a constraint.
- **Hardware vertex → `LaneWave`.** Needs nothing from subgroups. `select` takes the
  guest hardware stage: an NGG program that shades vertices is a geometry-stage program.
- **Geometry (NGG), hull, domain.** Rejected by `select`. An NGG program lowered to a
  mesh shader (#88) is selected by `mesh::select_mesh`: `Native` with the guest's
  size under the mesh stage's bits (`stages::MESH` in the subgroup and required-size
  stages, size control, full subgroups, BASIC and BALLOT, maximal reconvergence).
  `Paired` is not a candidate: the mesh emitter refuses it
  (`module_cache::Error::MeshLowering`). A 32-lane-only device thus rejects wave64
  NGG naming `SubgroupSize(64)`. See
  [SHADER_COMPILER.md](SHADER_COMPILER.md#mesh-lowering-88-slice-1-native).
  Passthrough NGG as a host vertex shader is a later #8 package.

A wave size other than 32 or 64 is reported before the stage.

The device facts are backend-neutral (`nw_shader::wave::DeviceWaves`). `nw-vulkan` fills
them from its profile.

Selection decides the lowering only. Module-level needs (SHUFFLE, 64-bit integers,
float controls, LDS and binding limits) are checked after emission, as before. In WP1
the workgroup limits applied to the guest local size; WP2 moved them to the host shape
`(S, waves, 1)` and into selection (below).

`run_compute` selects for the device and runs a module only if its recorded lowering is
the one selected. Otherwise it fails with `Error::UnsupportedWave`.

Selection requires `computeFullSubgroups` (mandatory in Vulkan 1.3). WP1 neither
enabled the feature nor set `REQUIRE_FULL_SUBGROUPS`; WP2 does both, and derives lane
identity from the subgroup built-ins.

**Behaviour.**
- wave32 on NVIDIA and AMD selects `Native { 32 }`, as the device check required before.
- wave64 on AMD selects `Native { 64 }`.
- wave64 on a 32-lane-only host selects `Paired`. A `Native { 64 }` module therefore does
  not match and is still skipped with `UnsupportedWave`, as before WP1.

## Profile additions

| Fact | Vulkan source |
|---|---|
| `computeFullSubgroups` | `VkPhysicalDeviceVulkan13Features` |
| `subgroupBroadcastDynamicId` | `VkPhysicalDeviceVulkan12Features` |
| `shaderQuadControl` | `VK_KHR_shader_quad_control` |
| `meshShader` | `VK_EXT_mesh_shader` |
| `subgroupQuadOperationsInAllStages` | `VkPhysicalDeviceVulkan11Properties` (recorded; Quad-wave does not need it) |
| Mesh limits: invocations, output vertices, output primitives, shared memory | `VkPhysicalDeviceMeshShaderPropertiesEXT` (recorded for #88) |

`vulkan-info` prints these facts and a `waves` array per device. Each row gives a stage
and guest wave size, then either the selected lowering and whether it is implemented, or
the rejection. Since WP2 the profile also records the compute workgroup limits
(`maxComputeWorkGroupSize`, `maxComputeWorkGroupInvocations`,
`maxComputeWorkgroupSubgroups`), and compute rows are for a 1024-thread workgroup.

## Tests

- **Register decoding.** Each wave bit and each shared-VGPR field is checked against
  values worked out by hand. Neighbouring bits must not affect a result.
- **Dispatch.** A dispatch carries its `COMPUTE_PGM_RSRC3` count, and the count is `None`
  when the register was not written.
- **Selection,** against synthetic profiles shaped like the device rows of #8 part 2:
  - NVIDIA: size 32 only;
  - AMD: 32-64, both with and without fragment in the required-size stages;
  - Intel: 8-32;
  - no size control, no full subgroups, no reconvergence, no quad control;
  - a device whose minimum is 64.

  Each rejection is checked for the constraints it names.
- **Translation** refuses any nonzero shared-VGPR count, in wave32 and in wave64, and an
  unknown count (`None`). The constructors of `TranslateOptions` set `Some(0)`, since they
  describe authored programs. Guest work must take the count from its register state.
- **Cache.** The same code and options under another wave lowering fail to lower, and
  the cached `Native` module is never returned for them. Wave32 options under
  `Native { 32 }` are a separate variant.
- **Emission** refuses a compute lowering it does not implement.

## Costs

Every new operation is O(1) time and memory:
- register-field decoding;
- selection, which has at most two candidates and a fixed set of constraints;
- the extra profile queries;
- the extra cache-key field, which compares in O(1).

The per-address variant scan is unchanged: O(k) for k variants.

## Work package 2 (WP2): partial waves and lane identity (`Native`)

WP2 changes how every compute module is emitted and run. Design: #8 part 3, §9.1, §9.2,
§9.4 and §13.

**Model.** A compute workgroup of T threads in guest waves of W lanes has
`ceil(T / W)` waves. Every lane of every wave exists. Guest thread `f = W * g + j` is
lane `j` of wave `g`. A lane with `f >= T` is *absent*:
- its EXEC bit starts clear;
- its launch values (local id, local index, global id) are 0, and its workgroup id and
  wave number are those of its wave. The hardware leaves them undefined; #8 part 3 §9.2
  suggested `WorkgroupId * (X, Y, Z)` for the global id, but 0 throughout is simpler and
  the translator never reads a global id or local index;
- it takes part in ballots, `s_cbranch_exec*` tests and lane reads, as on the hardware.
  For example, a guest loop that shifts EXEC until it is empty runs W iterations whatever
  T is;
- a buffer or LDS store or an LDS atomic it makes with its EXEC bit set (the guest
  forced EXEC on) is not performed. Its address and data would come from launch state
  that the hardware has but the host does not model. The device sets
  `status::ABSENT_ACCESS` (64); the interpreter sets `Machine::absent_access`. Loads have
  no side effect, so they are performed with the lane's registers (for example
  `ds_read_addtid` or a `v_mbcnt`-addressed load under forced EXEC) and not reported.
  `ds_append`/`ds_consume` take one wave-wide count and no EXEC operand, so they are not
  gated.

**Mapping (`Native { S = W }`).** The host workgroup is `(S, ceil(T / W), 1)`
(`wave::host_local_size`), recorded as `Interface::host_local_size`. The guest shape
stays in `Interface::local_size`. The pipeline enables `computeFullSubgroups` and sets
`REQUIRE_FULL_SUBGROUPS` with the required size S. With full subgroups of size S, the
workgroup's `S * ceil(T / W)` invocations are exactly `ceil(T / W)` subgroups, so
`(SubgroupId, SubgroupLocalInvocationId)` is a dense index of them. The relevant valid
usage: with `REQUIRE_FULL_SUBGROUPS` and a required size, X must be a multiple of that
size (X = S); the flag needs `computeFullSubgroups` and a compute (or mesh/task) stage;
the required size must be a power of two in `[minSubgroupSize, maxSubgroupSize]`, and
the workgroup at most `maxComputeWorkgroupSubgroups` subgroups of it. Selection checks
the device facts and limits; the Khronos validation layer checks the pipelines in every
device test. The prologue derives the guest
thread, its presence and its launch values from those two built-ins and `WorkgroupId`.
Modules no longer use `LocalInvocationId`, `GlobalInvocationId` or
`LocalInvocationIndex`. The `WAVE_LAYOUT` check reduces to `SubgroupSize == W`.

**Initial EXEC.** `InitialExec::compute(W, T)` selects one of two translations:
- `All` when T is a multiple of W. EXEC starts as the constant all-ones, so folding and
  descriptor resolution are exactly as before WP2.
- `Present` when the last wave is partial. EXEC starts as `LanePresent != 0`, a new
  compute-only system value. Entry EXEC is then not a constant, so resource planning
  treats it as unknown, as it already did for `NotSystem`.

Translating every compute program with `Present` was tried first. It broke folding of
the entry mask and descriptor-phi splitting, so programs that resolve their descriptors
today would no longer resolve. `Function::partial_waves` records the choice. The
emitter refuses a partial group with an `All` translation (`Error::PartialWave`), and
the translator refuses `Present` for graphics stages.

**Lane reads.** In compute, a lane read inside the wave always reads that lane, absent
or not. An absent lane's registers hold what the program wrote under forced EXEC;
unwritten registers read 0 (`OpConstantNull`, as in the interpreter). A lane at or past
W sets `status::UNDEFINED`. `status::ABSENT_LANE` is now graphics-only: there the host
packs vertices and pixels into subgroups, and a lane it did not launch has no value.

**Selection and limits.** `wave::select` takes the thread count. It rejects compute
outside 1..=1024 threads (`Rejection::Threads`) and checks each candidate's host
workgroup against `maxComputeWorkGroupSize`, `maxComputeWorkGroupInvocations` and
`maxComputeWorkgroupSubgroups` (`Constraint::WorkgroupSize`, `WorkgroupInvocations`,
`WorkgroupSubgroups`). The device profile now records those limits. `run_compute` no
longer checks them separately, so a workgroup that does not fit now fails with
`UnsupportedWave`, which names the constraint, instead of `UnsupportedDevice`. Before
selecting, `run_compute` requires the interface's host shape to be the one
`host_local_size` gives (`GuestInterface` otherwise). The `vulkan-info` compute rows are
for a 1024-thread workgroup.

### WP2 tests

- **Interpreter fixtures** (`testing::partial_waves`), each with expected words worked
  out without the compiler, at wave32 and wave64:
  - `local-ids` for shapes (8,8,1), (4,4,4), (5,5,5) and (7,3,2): each thread stores its
    packed local id at its own flattened index;
  - `absent-ids` for (3,1,1), (4,4,4), (5,5,5) and (7,3,2): each thread reads its
    wave's last lane's ids with `v_readlane`, which are 0 when that lane is absent;
  - `scan`, the compiler's inclusive-scan idiom (forced EXEC, `v_mbcnt`,
    `ds_bpermute` steps, the wave total read from lane W - 1), for T in
    {1, 4, 33, 40, 63, 64, 65, 100, 125};
  - `exec-loop` for the same T: W iterations whatever T is;
  - `ballot-count` for the same T: a `v_cmp` under forced EXEC counts W lanes, because
    absent lanes vote too;
  - T in {1000, 1024} for the three above as well: 32 waves of wave32, the most a
    32-lane host runs in one workgroup;
  - `wave-ids` and `lds-group` for T in {1, 40, 100, 1000, 1024}: each thread's
    `s_get_waveid_in_workgroup`; LDS shared by several waves, the last partial, with an
    `s_barrier` and an LDS atomic counter that only present lanes increment;
  - `absent-store`, `absent-lds` and `absent-load` for T in {1, 20, W - 1, W + 8,
    3W + 1} (one wave, and several with the last partial): absent lanes' buffer stores,
    LDS stores and LDS atomics are not performed and the run reports them; their loads
    are performed and not reported.
- **Modules** of every fixture declare `LocalSize (W, ceil(T / W), 1)`, use
  `WorkgroupId`, `SubgroupSize`, `SubgroupId` and `SubgroupLocalInvocationId`, and none
  of built-ins 27, 28 and 29. They pass `spirv-val` for Vulkan 1.3.
- **Initial EXEC:** `All` for full groups, with no `LanePresent` read; `Present` for
  partial ones. A full-wave translation of a partial group is refused, as is `Present`
  for a vertex program.
- **Selection:** host shapes, per-candidate workgroup limits (an AMD-shaped device with
  512 invocations selects `Paired` for a 1024-thread wave64 group), the thread range.
- **Device:** every fixture runs on the device and must match its expected words and
  status. The device check rejects an inconsistent host shape. A one-subgroup device
  rejects a two-wave wave32 group but runs a one-wave wave64 group.
- The interpreter now gives each wave its wave id (`SubgroupId`), local index and
  global id, as the emitter does, and the harness checks that a run's thread count
  matches its shape.
- Existing device tests changed meaning: `lane_mask` in a 4-thread wave32 group now
  succeeds (absent lane 5 reads 0), and a lane read past the wave sets `UNDEFINED`.

**WP2 limits.**
- `InitialExec` is the caller's choice. It must match the workgroup the module is
  emitted for (`InitialExec::compute(W, T)`); a mismatch fails emission with
  `Error::PartialWave` rather than running absent lanes.
- Every device test dispatches one workgroup, so a nonzero `WorkgroupId` is not
  exercised. DPP reading an absent source lane is not tested; absent lanes are inactive
  lanes there, as for any lane with EXEC clear.
- Absent-lane values on the hardware are undefined. The model fixes them so the
  interpreter and the device agree; no guest program should depend on them.
- wave64 cases need 64-lane subgroups (AMD). On a 32-lane host they are skipped until
  `Paired` (WP3).

### WP2 costs

- Prologue: O(1) per invocation (a multiply, an add, a compare, three divisions or
  remainders by constants, and selects).
- Each buffer or LDS store or LDS atomic in a partial group: three extra boolean
  operations and a status update. Groups of full waves emit none of it.
- Selection: O(1); host-shape and limit checks are fixed arithmetic.
- The host workgroup has `S * ceil(T / W)` invocations, so a partial last wave runs up
  to W - 1 idle lanes, as on the hardware.

## Validation (WP1)

Windows, pinned toolchain, run on the final source:
- **Formatting and lint:** `cargo fmt --check` and Clippy with `-D warnings` are clean.
- **Workspace tests:** debug and release each pass 602 tests, 0 failures. 47 hardware
  and SDK tests are ignored by default.
- **CLI checks:** the replay fixture and `--status` pass.

Hardware runs used an RTX 5090 with driver 617.42, implicit layers disabled
(`VK_LOADER_LAYERS_DISABLE=~implicit~`) and Khronos validation enabled:
- **SPIR-V validation:** 27 tests pass in debug and in release.
- **nw-vulkan and nw-replay with ignored tests included:** 120 tests pass in debug and in
  release, none ignored.
- **Guest compute tests:** the 133 wave cases skipped on this device are the same set
  that main `7c0b7a00` skips. WP1 changes no hardware behaviour.

Fifteen mutations were applied one at a time, and a test failed for each:
- the emitter accepting any lowering;
- a cache key that ignores the lowering;
- the candidate order;
- a subgroup size required for Quad-wave;
- full subgroups not required;
- nonzero or unknown shared VGPRs translated;
- the device check skipping the selection comparison or `implemented()`;
- a wrong profile feature;
- graphics modules recording a compute lowering;
- an unwritten `COMPUTE_PGM_RSRC3` decoded as 0;
- swapped stage bits;
- a wrong graphics field;
- the register space ignored.

An independent review found no blockers. Its fixes are included:
- an unknown shared-VGPR count is refused;
- a test now covers the `implemented()` check;
- shared-VGPR decoding is scoped to the SH register space;
- the hardware-stage meaning of `select` and the `computeFullSubgroups` limit are
  documented.

These are authored and structural checks. They are no evidence about the target title.
Not tested: AMD hardware, and devices without quad control, mesh shading or
`computeFullSubgroups`.

## Validation (WP2)

Windows, pinned toolchain, final source:
- **Formatting and lint:** `cargo fmt --check` and Clippy with `-D warnings` are clean.
- **Workspace tests:** debug and release each pass 609 tests, 0 failures. 49 hardware
  and SDK tests are ignored by default.
- **CLI checks:** the replay fixture and `--status` pass.

Hardware runs used an RTX 5090 with driver 617.42 (Vulkan 1.4.351), implicit layers
disabled and Khronos validation enabled:
- **SPIR-V validation:** 28 tests pass in debug and in release, including every
  partial-wave module.
- **nw-vulkan and nw-replay with ignored tests included:** 121 tests pass in debug and in
  release, none ignored.
- **Partial-wave fixtures on the device:** all 66 wave32 cases run and match, including
  1024-thread groups of 32 subgroups. All 66 wave64 cases are skipped (no 64-lane
  subgroups on this device). The other 133 skipped cases are exactly WP1's set.

Twenty-two mutations were applied one at a time. A test failed for each of the 21 that
one device can observe:
- presence off by one, in the emitter and in the interpreter;
- absent-lane writes performed, LDS writes not gated, or the gate skipped for every group;
- absent loads gated and reported;
- absent launch values not zero; local y derived with a division;
- out-of-wave compute lane reads not flagged;
- a full-wave translation accepted for a partial group, or chosen for one;
- partial groups testing EXEC through the entry mask; graphics translated with absent
  lanes;
- the interpreter not reporting absent accesses, dropping absent lanes from ballots,
  dropping a group's report, or giving every wave id 0;
- the host workgroup set to the guest thread count;
- selection ignoring the subgroup limit or the thread count;
- the device check skipping the host-shape comparison;
- `computeFullSubgroups` not enabled (reported by validation).

Dropping `REQUIRE_FULL_SUBGROUPS` is not observable on a device that already runs full
subgroups. It is recorded, not counted as caught. The sources were byte-identical
afterwards.

An independent review found no blockers. Its fixes are included: absent-lane loads are
performed and not reported; new fixtures cover LDS writes, several waves, LDS across a
partial last wave, 1000 and 1024 threads and wave ids; the interpreter gives each wave
its id; and the docs were corrected.

These are authored and structural checks. They are no evidence about the target title.
Not tested: AMD hardware (wave64 `Native`), nonzero workgroup ids, DPP reading an absent
lane, Linux hardware runs.
