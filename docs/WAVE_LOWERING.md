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
| `Paired` | compute, W = 64 on S = 32 | Two guest lanes per invocation | Yes, since WP3: a host workgroup of one 32-lane subgroup per guest wave |
| `QuadWave` | pixel | Each 2x2 quad is one guest wave | Yes, since WP4b (modules and authored draws; no guest draw path uses it yet) |
| `LaneWave` | hardware vertex, passthrough NGG | Each vertex is one guest wave | Yes, since WP4a (modules only; no guest draw uses it yet) |

Every module records its lowering: compute `Native` or `Paired`, vertex `LaneWave`
(since WP4a) and pixel `QuadWave` (since WP4b, below). Until WP4b pixel modules used a
per-lane subset that rejected lane operations and recorded no lowering.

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
  Passthrough NGG runs as a host vertex shader under `LaneWave` since WP4a;
  the caller chooses it from the guest registers (`TranslateOptions::ngg_passthrough`).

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
- wave64 on a 32-lane-only host selects `Paired`. Until WP3 a `Native { 64 }` module
  did not match and was skipped with `UnsupportedWave`; since WP3 the `Paired` module
  runs there (below).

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
- wave64 cases needed 64-lane subgroups (AMD). On a 32-lane host they were skipped until
  `Paired` (WP3).

### WP2 costs

- Prologue: O(1) per invocation (a multiply, an add, a compare, three divisions or
  remainders by constants, and selects).
- Each buffer or LDS store or LDS atomic in a partial group: three extra boolean
  operations and a status update. Groups of full waves emit none of it.
- Selection: O(1); host-shape and limit checks are fixed arithmetic.
- The host workgroup has `S * ceil(T / W)` invocations, so a partial last wave runs up
  to W - 1 idle lanes, as on the hardware.

## Work package 3 (WP3): paired compute (`Paired`)

WP3 runs guest wave64 compute on hosts whose subgroups have 32 lanes. Design: #8 part 3,
§8, §9.2, §9.3, §13 and §14.

**Mapping.** The host workgroup is `(32, ceil(T / 64), 1)`, one full 32-lane subgroup
per guest wave, with `REQUIRE_FULL_SUBGROUPS` and a required size of 32, as in WP2.
Invocation `j` of subgroup `g` carries two guest lanes, `j` (slot 0) and `j + 32`
(slot 1): guest threads `64 g + j` and `64 g + j + 32`. The prologue derives each slot's
presence and launch values as WP2 does for one lane. `WAVE_LAYOUT` checks
`SubgroupSize == 32`. `Native { 64 }` is unchanged and still preferred where the device
has 64-lane subgroups.

**Values.** The translator's IR has wave-uniform control flow
(`opt::uniform::uniform_values`). A wave-uniform value (scalar registers, constants,
ballots, lane reads, `ds_append`, scalar loads) is emitted once. A lane-varying value is
emitted once per slot: slot 0 keeps the value's id and slot 1 gets a second id, so
every lane-varying register exists twice. Phis are paired the same way. A per-lane
memory write (buffer, global, scratch, LDS or GDS store) is emitted per slot even when
its operands are wave-uniform, since its EXEC bit, presence and `add_tid` address are the
lane's. Barriers, the
subgroup barriers around LDS accesses and `ds_append` are emitted once per invocation,
which is once per guest wave.

**Lane operations.**
- `LaneId` is the slot's guest lane, `j + 32 s`. `add_tid` buffer addressing uses it too.
- A ballot is `(ballot(slot 0).x, ballot(slot 1).x)`: word 0 holds lanes 0-31 and word 1
  lanes 32-63.
- `InverseBallot` (a mask read as a lane condition, as for EXEC from a scalar register)
  reads the slot's guest-lane bit.
- A lane read or shuffle of guest lane `l < 64` shuffles both slots at host lane
  `l & 31` and keeps slot `l >> 5`'s value. A lane at or past 64 sets `UNDEFINED`, as in
  WP2. This general form is exact for every `l`. A wave-uniform lane read
  (`v_readlane`) costs two shuffles; a lane-varying shuffle is emitted per slot, so four.
  §9.3's half-local form needs one per slot. That optimisation needs a proof that a read stays in its
  half, and is deferred until measurement (WP6). DPP16, `v_permlane16`/`x16`,
  `ds_swizzle` and `ds_bpermute` are half- or row-local, so their source lane always lies
  in the reader's slot; they still use the general form.
- An LDS atomic is emitted once for both slots. The pending mask is the 64-bit guest
  ballot. The leader is its lowest guest lane, and the dword is read from the leader's
  slot. The leader's host invocation (`leader & 31`) loads and compare-exchanges a pointer
  built from that dword index, which every lane shares. The lanes of a dword fold their
  operations in guest-lane order (the project's model: the hardware leaves the order of
  one instruction's lanes on one address undefined), and each slot keeps the value its
  lane replaced. Turns
  between waves (`ordered_lds`) are per guest wave, as before.

**Refusals.** Under `Paired` the emitter fails with `Error::Unsupported` for a branch on
a lane-varying condition, or for a wave-uniform value with a lane-varying operand other
than a ballot's condition or a lane read's value. The translator never produces either.
The checks keep a hand-built function from splitting a guest wave's control flow across
the two slots. `Paired` for a wave32 function fails with `Error::WaveLowering`.

**Selection and devices.** `WaveLowering::implemented()` is true for `Paired`.
`run_compute` runs a module whose recorded lowering is the one selected: on a 32-lane
host, a `Paired` module runs and a `Native { 64 }` one is refused; on a host with 64-lane
subgroups, the reverse. The module cache already keys variants on the lowering.

### WP3 tests

- **Fixtures that cross the halves** (`testing::paired_waves`). Each runs two full waves
  of 64 (128 threads), with expected words worked out from the ISA without the compiler:
  - `ballots`: masks of lanes 32-63 only, 0-31 only, both halves, none, and the whole
    upper half, from `v_cmp`; each lane stores `v_mbcnt_lo/hi`, `s_bcnt1_i32_b64` and
    `s_ff1_i32_b64` of the mask;
  - `lane-reads`: `v_readlane` at lanes 0, 31, 32 and 63 and at a computed lane;
    `v_readfirstlane` with EXEC's first lane 37 and 63; `v_writelane` from one half into
    the other;
  - `dpp-rows`: DPP16 `row_shl`, `row_shr` (without bound_ctrl), `row_mirror` (rows 1 and
    3), `row_share` (banks 0 and 2), `row_xmask`, `quad_perm`, `row_ror` and
    `row_half_mirror`, in all four rows, so across lanes 15/16, 31/32 and 47/48;
  - `permlanes`: `v_permlane16_b32` and `v_permlanex16_b32`, and `v_permlanex16_b32`
    under even-lane EXEC, where an inactive source keeps the old value;
  - `swizzles`: `ds_swizzle_b32` in bit and quad mode, and `ds_bpermute_b32` of lanes
    `l + 17` and `63 - l`;
  - `shared-dword`: LDS atomics where lanes `2k - 1` and `2k` share dword `k`, so lanes 31
    and 32 share one: `ds_add_rtn_u32`, `ds_wrxchg_rtn_b32`, a `ds_cmpst_rtn_b32` chain
    in which lane `2k` matches only after lane `2k - 1` swapped, and `ds_add_rtn_u32` by
    lanes 0, 31, 32 and 63 only; then each lane reads its dword. The return values
    follow the lane-order model above;
  - `split-exec`: buffer stores under EXEC of the upper half only, the lower half only,
    and lanes 0, 31, 32 and 63, and a VALU write under lanes 0-15 and 48-63.
- **Interpreter:** each fixture matches its expected words.
- **Uniform stores:** a wave64 store of an SGPR constant under constant EXEC through an
  ADD_TID V# writes all 64 lanes' words; with 40 threads and EXEC forced on it writes
  lanes 0-39 and reports `ABSENT_ACCESS`. The test checks that the IR classifies the
  store as wave-uniform. (Independent review found that `Paired` first emitted such a
  store in slot 0 only.)
- **Modules:** every wave64 fixture (these, the partial-wave ones and the integer ones)
  emits under `Paired` with `LocalSize (32, ceil(T / 64), 1)` and passes `spirv-val` for
  Vulkan 1.3. The new fixtures also pass under `Native { 64 }`. A wave32 function is
  refused. A lane-varying branch condition and a lane-varying `v_readlane` index, written
  into a function by hand, are refused under `Paired` and accepted under `Native`.
- **Cache:** a `Paired` variant is distinct from the `Native { 64 }` one and is reused.
- **Device:** the device tests lower each module with the lowering the device selects.
  Every wave64 compute case now runs on a 32-lane host and must match. The device check
  runs a `Paired` module on a 32-lane-only device and refuses it on a 64-lane one. The
  paired-fixture test fails if a device that selects `Paired` skips a program, and says
  so when no device selected it.

**WP3 limits.**
- Only compute is paired. Graphics wave64 keeps the per-lane subset (WP4).
- Every lane-varying register is held twice. Register pressure and occupancy are not
  measured (WP6).
- Lane reads always use two shuffles; the half-local form is not implemented.
- Only one 32-lane device was run. `Native { 64 }` on AMD hardware is not exercised, so
  both lowerings have not been compared on the same programs on hardware.
- A nonzero `WorkgroupId` is still not exercised.

### WP3 costs

- The prologue computes launch values twice: O(1) per invocation.
- A lane-varying operation costs two host operations; a wave-uniform one costs one.
- Ballot: two subgroup ballots. Wave-uniform lane read: two shuffles, an `and` and a
  select. Lane-varying shuffle (DPP, permlane, swizzle, bpermute): four shuffles.
- LDS atomic: per distinct dword, a constant number of ballots and shuffles, and per
  lane folded two shuffles. Each lane is folded once per attempt, so an instruction costs
  O(64 + d) for `d` distinct dwords (retries aside), as for `Native { 64 }`.
- Emission stays linear in the function: each value is emitted at most twice.
- Selection, the device check and the cache key: unchanged O(1).

## Work package 4a (WP4a): vertex waves (`LaneWave`) and passthrough NGG

WP4a runs vertex programs as one-lane guest waves and adds passthrough NGG as a host
vertex shader. Design: #8 part 4 (passthrough NGG, Lane-wave). The pixel half of WP4
(`QuadWave`) is not part of it.

**Lane-wave.** Each host vertex invocation is a guest wave whose only lane is lane 0.
This is the interpreter's one-lane `Machine`, so a module and the interpreter agree
whatever the host packs into a subgroup. The guest hardware can also launch a wave that
holds only one vertex (its primitive degenerate on that vertex), so each vertex's result
is one the console could give. A program whose per-vertex results do not depend on
packing therefore gets the console's results. A program whose results do depend on
packing, for example through `v_readfirstlane` of a per-vertex value, gets the one-lane
result. That is not detected or reported. Lane operations take their lane-0 meaning:

| Operation | Lane-wave value |
|---|---|
| `LaneId` | 0 |
| `Ballot(c)` | `(c ? 1 : 0, 0)` |
| `InverseBallot(lo, hi)` | bit 0 of `lo` |
| `ReadLane` / `Shuffle(v, l)` | `v` when `l` is 0. Otherwise 0, and `status::ABSENT_LANE` is set. Translation masks a lane to the wave, as the guest does, so `l` is below W; a hand-built `l` at or past W reads lane 0 and sets the flag, as in every graphics module |

The module declares no `GroupNonUniform` capability and no maximal-reconvergence mode.
The prologue reads no subgroup built-in and has no `WAVE_LAYOUT` check. A device needs
no vertex-stage subgroup support to run it. `run_graphics` checks the vertex module
against the vertex stage only and the pixel module against the fragment stage only.
`wave::select` already chose `LaneWave` for a hardware vertex stage; it is now
implemented, and `vulkan-info` reports it so.

The optimizer folds each lane operation of a vertex function to the values above
(`opt::lanes::single_lane`, run in place of `project_lane_masks` for
`Stage::Vertex`). An optimised vertex function is valid only as a one-lane wave. A read
of a nonzero lane is kept, so the emitter flags it. Two new folds evaluate a 64-bit
value built from two constant words, and a word of a 64-bit constant. Without them an
EXEC computed from launch counts stays symbolic.

**Passthrough NGG.** A guest NGG program with `PRIMGEN_PASSTHRU_EN` shades one vertex
per lane and exports the primitive the hardware gave it. Under Lane-wave such a vertex
is a host vertex invocation. `TranslateOptions::ngg_passthrough(PassthroughLaunch)`
gives it a launch of one wave with one vertex and one primitive. The register layout
follows the NGG contract of #88:

| Register | Value |
|---|---|
| s2 `gs_tg_info` | `1 << 12 \| 1 << 22`: one vertex, one primitive, wave 0 |
| s3 `merged_wave_info` | `1 \| 1 << 8 \| 1 << 28`: one vertex, one primitive, wave 0 of 1 |
| s8 and up | user data (`USER_SGPR`) |
| v0 | the launch primitive (`SystemValue::NggPrimitive`) |
| v5 | vertex index |
| v8 | instance index, when `ES_VGPR_COMP_CNT` is 3 |
| s0, s1, s4-s7, v1-v4, v6, v7, v8 below count 3 | `SystemValue::Unprovided` |

The host has no value for an `Unprovided` register, so a module that still reads one
after optimisation is refused (`Error::Unsupported`). The emitter emits nothing for
two things, because the host draw allocates the vertex and assembles the primitive:
- `s_sendmsg GS_ALLOC_REQ` (message 9). Any other message is refused.
- The primitive export (target 20).

They may be dropped only when they describe exactly the launch. `Error::Passthrough`
names the rule that fails:
- the primitive export's x component is the unmodified `NggPrimitive`;
- it is one done dword (enable x only, not compressed, `done`);
- it is in the entry block, with EXEC folded to true;
- there is exactly one;
- nothing else reads `NggPrimitive`;
- `GS_ALLOC_REQ` is sent exactly once, in the entry block, with M0 folded to one
  vertex and one primitive (`1 | 1 << 12`, `spirv::PASSTHROUGH_ALLOC`);
- a function without `NggPrimitive` sends no `GS_ALLOC_REQ`. It has no primitive
  export either: an export of anything else fails the first rule.

**One-lane functions.** `single_lane` marks the function `one_lane`. The interpreter
refuses to run such a function with more than one lane, and the emitter refuses it
under any lowering but `LaneWave`. Translating with `optimize = false` keeps a vertex
function valid for any packing, as the packed interpreter test does.

**User data base.** A passthrough launch has user data from s8. `module_cache::plan`
now accepts user data in consecutive SGPRs from any one base register (s0 for the
other launches), and passes that base to resource planning. It still refuses gaps,
duplicates, mixed bases and VCC. `ngg_passthrough` returns `None` for more than 63
user SGPRs (`USER_SGPR` with its MSB), so user data ends at s70, below VCC.

The caller must draw so that the host vertex index equals the guest's v5, with the
primitive topology and connectivity the guest gave. The caller also decides from the
guest registers that a program is passthrough; the emitter checks only the code.

**Not in WP4a.**
- `QuadWave` for pixel shaders.
- Non-passthrough NGG, which is #88's mesh path.
- WP5 (`Native`/`Paired` inside mesh shaders).
- WP6 optimisations.
- Wiring a guest draw to `ngg_passthrough`. No guest draw path exists yet.
- The launch primitive's flags (null primitive, edge flags). The program exports them
  unmodified, so they are the draw's: the caller's host draw must reproduce them.

### WP4a tests

- **Interpreter.** The authored passthrough program and two hardware vertex programs run
  as one-lane waves. Their position and attribute 0 equal the triangle's hand-written
  values, and the primitive export is the launch primitive. The probe program computes
  five values that are 0 in a one-lane wave:
  - the EXEC population minus 1;
  - `v_mbcnt`;
  - `v_readfirstlane` of the vertex index, XOR the index;
  - v8;
  - a guarded region's count minus 1.

  The probes are added into attribute 0. The same program packed three vertices to a
  wave changes only the probed components.
- **Optimisation.** No lane operation and no `Unprovided` value is left in the
  passthrough function, and its primitive export's EXEC is the constant 1. Without
  optimisation the probes' lane operations reach the emitter and still give 0. A read
  of lane 5 is kept and gives 0.
- **Modules.** Vertex modules declare no capability 61-68 and no execution mode 6023.
  Each passthrough rule has a test that breaks it and checks the reason, as do a read
  of v2 and message 2. A passthrough program reading user data s9 plans with base 8
  and two words. The interpreter refuses an optimised vertex function in a
  three-lane wave.
- **SPIR-V validation** (ignored by default): every vertex fixture validates for
  Vulkan 1.3.
- **Device** (ignored by default): each fixture is drawn with the existing pixel module
  and compared, word for word, with the plain vertex program's targets:
  - passthrough;
  - the probes at wave32 and wave64, optimised and not.

  The status must be `[0, 0]`. The lane-5 read gives the same targets and status
  `[ABSENT_LANE, 0]`. A read of lane 64 is masked to the wave, as on the guest, so it
  reads lane 0: its targets differ (the vertex index is added) and its status is
  `[0, 0]`. The interpreter gives the same exports.

### WP4a costs

- `single_lane`: O(n) time and O(n) memory for n values. It adds at most two values per
  lane operation.
- The passthrough check: O(n) time, O(1) memory.
- Emission: each lane operation is O(1) host operations, with no subgroup operation.
  The prologue is O(1).
- The two folds are O(1) per value.

## Work package 4b (WP4b): pixel quads (`QuadWave`)

WP4b runs pixel programs with each 2x2 quad as one guest wave. Design: #8 part 3
(§10.2-10.4, Quad-wave) and part 4.

**Quad-wave.** Each quad is a guest wave of W lanes. Lanes 0-3 are its four
invocations, helpers included, in `SubgroupLocalInvocationId & 3` order: lane
`(x & 1) + 2 * (y & 1)` for the pixel at (x, y), the guest's quad order. Lanes 4 and
up are absent. This is the interpreter's four-lane `Machine`, with
`SystemValue::HelperInvocation` per lane. The console can launch a wave that holds a
single quad, so each pixel's result is one the console could give. A program whose
per-pixel results do not depend on how quads are packed into waves gets the console's
results, except where a helper stores to memory (below). One whose results do depend on it, for example a ballot count across quads,
gets the one-quad result. That is not detected or reported.

| Operation | Quad-wave value |
|---|---|
| `LaneId` | `SubgroupLocalInvocationId & 3` |
| `Ballot(c)` | quad lane k's `c` in bit k of the low word (four `OpGroupNonUniformQuadBroadcast`); high word 0 |
| `InverseBallot(lo, hi)` | bit `LaneId` of `lo` |
| `ReadLane` / `Shuffle(v, l)` | quad lane `l`'s `v` for `l` below 4 (four quad broadcasts, then a select on `l`, so a lane that differs between invocations, such as a DPP `quad_perm`, needs no dynamic broadcast). For `l` from 4 to W - 1: 0, and `status::ABSENT_LANE` is set. A hand-built `l` at or past W reads lane 0 and sets the flag, as in every graphics module |
| `SystemValue::HelperInvocation` | the `HelperInvocation` built-in (Volatile), as 1 or 0 |
| status | each invocation reports the OR of its quad's four status words |

**Initial EXEC.** On the console a pixel wave starts with EXEC set for the covered
pixels; helpers join only when the program enables them (`s_wqm`), and its exports
then run under the saved live mask. `TranslateOptions::with_user_data` now gives pixel
options `InitialExec::NotSystem(HelperInvocation)`, so EXEC starts with the lanes that
are not helpers. Other stages keep `InitialExec::All`.

`emit_pixel` refuses a function not translated that way (`Error::PixelExec`,
`Function::live_pixel_exec`), so options built by hand cannot let helpers into ballots,
lane reads or EXEC counts unnoticed.

**Status.** A helper invocation's stores and atomics have no effect, so a failure only
a helper sees (for example a helper's lane read past the quad) would be lost. Before
the status flush each invocation ORs its quad's four status words. The OR is
idempotent, and every launched quad has a live invocation to report it. The device test
compares the status with each program's expected bits; the interpreter itself reports
no `ABSENT_LANE` (a read past the quad gives 0 there).

Helpers differ from the guest in two more places:
- **Writes.** On the guest a helper lane whose EXEC bit is set (whole-quad mode)
  performs buffer stores; on the host its stores have no effect. A buffer store with a
  helper's EXEC bit set therefore sets the new `status::HELPER_WRITE` (128), and the
  run's results must not be used. Compilers leave whole-quad mode before stores, so
  this is not expected in practice. It is not exercised yet: graphics modules bind no
  guest memory.
- **Unwritten targets.** A helper writes no target, on the guest too, even when its
  EXEC bit was set at the last valid-mask export. A target a helper leaves unwritten
  does not set `UNDEFINED`; only a written pixel's does.

**Lane reads past the quad.** Any read of lanes 4 and up sets `ABSENT_LANE`, whatever
EXEC is and whether the result is used: DPP row shifts, row broadcasts and
`ds_swizzle` patterns that reach past lane 3, as wave reductions use, report it. Such
programs are refused at run time rather than given another wave's lanes.

**Quad-uniform values.** The emitter treats a value as wave-uniform when the guest
does, and branches on it. Under Quad-wave that is quad-uniform control flow only if
the value is identical in the quad's four invocations. This holds for every value
today: user data, quad ballots and quad broadcasts are. It also covers the emitter's
own loop-limit exit and unreachable-block exit, which hold the status OR. Future pixel
scalar memory loads must keep it, for example by broadcasting one invocation's result.

**Module.** The module declares `GroupNonUniform`, `GroupNonUniformQuad` and
`QuadControlKHR` (`SPV_KHR_quad_control`), and the execution modes
`MaximallyReconvergesKHR`, `QuadDerivativesKHR` and `RequireFullQuadsKHR`:
- `RequireFullQuadsKHR` launches all four invocations of every quad, helpers included,
  so lanes 0-3 always exist;
- `QuadDerivativesKHR` makes quad operations and derivatives need only quad-uniform
  control flow. The guest's branches are on wave-uniform values, and a wave is a quad,
  so the host's control flow is quad-uniform wherever a quad operation is emitted
  (given quad-uniform values, below). The emitter's own per-invocation branches, around
  stores, exports, status writes and demotion, hold no lane operation.

The prologue reads only `SubgroupLocalInvocationId`. There is no `WAVE_LAYOUT` check and
no required subgroup size: any fragment subgroup size runs the module, as selection
already assumed. Demotion stays the last thing the module does, after the status
flush.

**Device.** `run_graphics` runs a pixel module only where `wave::select` picks
`QuadWave` for the fragment stage: fragment subgroup support with BASIC and QUAD
operations, `shaderMaximalReconvergence`, `shaderQuadControl`,
`shaderDemoteToHelperInvocation` and `fragmentStoresAndAtomics`. It enables
`VK_KHR_shader_quad_control` with `shaderQuadControl`; otherwise it fails with
`Error::UnsupportedWave`. A vertex module not lowered as `LaneWave` or a pixel module
not lowered as `QuadWave` fails with `Error::GuestInterface`.
`nw_vulkan::gpu::Features` gains `quad_control`.

**Not in WP4b.**
- LDS accesses with `addtid` (`ds_write_addtid_b32` / `ds_read_addtid_b32`, VGPR
  offload): WP4c lowers them to private memory.
- Scalar memory loads in pixel modules: graphics modules bind no guest memory yet.
- Implicit-LOD sampling: graphics modules bind no images yet.
- Depth exports, sample-rate shading, variable rate shading and ordered pixel
  operations.
- Packing several quads into one guest wave.
- WP5 and WP6 (WP6 below).

### WP4b tests

`nw_shader::testing::quad_waves` has eight authored pixel programs in the shapes
compilers emit. Each saves the live mask, enables helpers with `s_wqm`, computes in
whole-quad mode and exports under the live mask. Every value is an integer function of
the fragment coordinate, so a helper's inputs are known:
- **derivatives**: DPP `quad_perm` reads of the horizontal and vertical neighbour and of
  the quad's top-left pixel (fine and coarse derivative operands), then, with only the
  live pixels, the diagonal neighbour without `bound_ctrl`, which keeps the old value
  where that neighbour is a helper;
- **ballots**: a `v_cmp` ballot with `v_mbcnt`, `s_bcnt1`, `s_ff1` and `s_quadmask`,
  `v_readfirstlane` (the first live pixel) and `v_readlane` of lane 2 (a helper's value
  when that pixel is not covered);
- **branches**: an `if` on a quad-varying ballot (`s_and_saveexec`,
  `s_cbranch_execz`) holding a quad read and an EXEC count, and a loop whose trip count
  differs between pixels and between quads, reading a neighbour's counter each turn;
- **waterfall**: a `v_readfirstlane` waterfall loop over per-pixel keys;
- **spill**: an SGPR spilled with `v_writelane` to lane 37 (wave64) or 21 (wave32) and
  reloaded with `v_readlane`; the optimizer forwards it, so no absent lane is read;
- **lane-two**: `v_readlane` of lanes 2 and 3;
- **absent-lane**: `v_readlane` of lane 5;
- **helper-absent**: `ds_bpermute_b32` where live pixels read their own lane and helpers
  read lane 5, so only helpers read an absent lane;
- **wqm-export**: target 1 exported under the live mask, then the final valid-mask
  export of target 0 still in whole-quad mode. Helpers leave target 1 unwritten, which
  must not set `UNDEFINED`.

- **Interpreter** (`tests/quad_waves.rs`): every program, at wave32 and wave64, runs on
  five quads as one four-lane wave for each of the 15 helper patterns that leave a live
  pixel. Each written word is checked against a closed-form model of the program
  computed from the pixel positions alone. The models differ between quads and helper
  patterns.
- **Modules**: each program lowers to a pixel module that records `QuadWave`, declares
  capabilities 61, 68 and 5087, execution modes 5088, 5089 and 6023 and the
  extension, decorates `HelperInvocation` Volatile, and reads no `SubgroupSize`. The
  spill leaves no read of a lane past the quad. Pixel options start EXEC with the live
  pixels; other stages with every lane. A pixel function translated with
  `InitialExec::All` is refused with `Error::PixelExec`.
- **SPIR-V validation** (ignored by default): every quad module validates for Vulkan
  1.3.
- **Device** (ignored by default): `quad_waves_match_the_interpreter_per_quad` draws
  each program at wave32 and wave64 over the existing triangle. Pixels clearly inside
  the triangle must be written and pixels clearly outside must not. For every quad the
  device launched, the written pixels are its live ones and the others its helpers;
  each written pixel must equal the interpreter's four-lane run of that quad, word for
  word. The pixel status must be 0, or `ABSENT_LANE` for absent-lane and
  helper-absent. For helper-absent only helpers read an absent lane, so the device
  reports what a helper saw. Each draw covers 359 quads, 55 of them with helpers.
- The existing triangle and vertex-wave device tests run the graphics pixel program as
  `QuadWave`. Their `WAVE_LAYOUT` skips are removed: a pixel module no longer depends
  on the subgroup size.

### WP4b costs

- Emission: a ballot is four quad broadcasts, four shifts and four ORs; a lane read or
  shuffle is four quad broadcasts, four compares and four selects; the exit adds four
  quad broadcasts and ORs. Each is O(1) host operations. The prologue is O(1).
- The interpreter oracle runs one four-lane `Machine` per quad: O(q * n) time for q
  quads and n executed values.
- No new optimizer pass.

## Work package 4c (WP4c): `addtid` lane slots

Compilers offload VGPRs to LDS with `ds_write_addtid_b32` and `ds_read_addtid_b32`.
Lane `i` of the guest wave accesses the dword at `K + 4i`, where the key `K` is
`M0[15:0]` plus the instruction's offset, so each lane stores and reloads its own value.
The translator already lowers both to `LdsLoad` / `LdsStore` at that address.

**Compute.** Nothing changes. LDS is the workgroup's memory, and under `Paired` the
`LaneId` of slot `s` is guest lane `j + 32s`, so the guest lane addresses the dword.
The new `addtid` fixture checks this on the interpreter and on the device.

**Pixel (`QuadWave`).** A quad is its own guest wave. It has no LDS to share with the
other quads of the guest's pixel wave, so the emitter gives each key one private dword
per invocation (`spirv/lane_slots.rs`):

| Rule | Why |
|---|---|
| Every `LdsLoad` / `LdsStore` reads or writes one dword at `K + 4 * LaneId`, with `K` a constant. The address is evaluated over constants, `LaneId`, `IAdd`, `IMul`, `Shl` by constants and `And` of constants (an unoptimised `M0 & 0xFFFF`). | Each lane then touches only its own dword at that key. |
| Two different keys are at least `4 * wave_size` bytes apart. | On the guest the whole wave (64 or 32 lanes) touches `K .. K + 4 * wave_size`; closer keys would let one lane read another lane's dword. |
| The last key's range ends within 64 KiB. | The range a guest workgroup can address. The program's own LDS allocation is not known here, so a key past a smaller allocation keeps values the guest would drop. |
| Every key is stored somewhere. | A slot starts at zero; a key only loaded would read that instead of what the guest's LDS holds. This does not prove that a store precedes each load. |
| No LDS atomics, `ds_append`/`ds_consume` or workgroup barriers. | They stay compute-only (`Error::Unsupported`). |

Anything else fails with `Error::LaneSlots` and the reason; no pixel LDS is lowered
another way.

- **Variables.** Each key is a function-storage `u32` variable declared in the entry
  block, zero-initialised as the interpreter's LDS starts. A load reads it in every lane,
  as an `LdsLoad` does, and the result is merged by EXEC as before. A store writes it
  where the lane's EXEC bit is set. No workgroup memory is declared
  (`Interface::lds_bytes` stays 0), and the subgroup LDS barriers that
  `insert_lds_barriers` placed emit nothing.
- **Helpers.** A helper's store takes effect in its own slot, as on the guest, so a
  reloaded value that feeds a derivative carries the helper's value. Such a store is
  not a `HELPER_WRITE`: it has no effect outside the invocation.
- **Oracle.** The function keeps its `LdsLoad` / `LdsStore`, so the interpreter runs real
  LDS for the quad's four-lane wave; only the emitter maps them to slots. A key that is
  only loaded is rejected. A load that precedes a store of its key on some path reads 0
  in both; on the guest that read is undefined, and it is not reported. In the captured
  programs every `addtid` key is stored (aggregate census, not published).

**SGPR spills past the quad.** Spills to lanes 4 and up are forwarded by the optimizer
(WP4b). The new `spill-branch` fixture keeps the reload behind a quad-divergent `if`
that clobbers the scalar, and no lane read is left.

### WP4c tests

- `quad_waves` gains two programs, run like the others on the interpreter (5 quads, 15
  helper patterns, wave32 and wave64, against closed-form models) and on the device:
  - **lane-slots**: in whole-quad mode every lane stores its id at key `0x40` and x + y
    one wave of dwords further; the live pixels then overwrite their first slot. After
    the registers are cleared, whole-quad mode reloads both slots and reads the
    horizontal neighbour's first slot and the vertical neighbour's second with DPP
    (derivative operands). A helper neighbour's slot holds what the helper stored.
  - **spill-branch**: an SGPR spilled to lane 37 (wave64) or 21 (wave32) and reloaded
    after a quad-divergent `if`.
- `pixel_addtid_slots_are_private`: the lane-slots function keeps two `LdsLoad` and three
  `LdsStore`; its module declares no workgroup variable, no control barrier and two slot
  variables.
- `pixel_lds_that_slots_cannot_hold_is_rejected`, at wave32 and wave64:
  - keys exactly one wave apart are lowered;
  - a range ending exactly at 64 KiB is lowered;
  - keys closer than that, a range past 64 KiB, M0 from a pixel's value, a `ds_write_b32`
    at a per-pixel address, a `ds_read_b64` and a key that is only loaded each fail
    with `Error::LaneSlots`;
  - an LDS atomic fails with `Error::Unsupported`.
- `stages_reject_operations_of_other_stages`: a pixel `ds_read_b32` at a per-pixel
  address is `Error::LaneSlots`; LDS in a vertex module stays `Error::Unsupported`.
- `paired_waves::addtid` (wave64, two waves, 1 KiB of LDS): two keys per wave, a masked
  overwrite of lanes 0, 31, 32 and 63, reloads of both slots, and `ds_read_b32` of lane
  `63 - l`'s first slot and lane `l ^ 32`'s second. It runs on the interpreter, through
  spirv-val, and on the device as `Paired`.

### Fixtures closing earlier gaps

The fixtures part 4 §20 adds to the test plan, and the WP2/WP3 gaps, now run on the
interpreter, through spirv-val and on the device:
- **Nonzero `WorkgroupId`** (`wave64_groups_past_the_first_have_their_workgroup_id`,
  device only): wave64 workgroups of 96 threads (a full wave and a half-present one),
  dispatched three times. Each thread stores `1000 * WorkgroupId + tid` plus its wave's
  EXEC count at `96 * WorkgroupId + tid`, checked against closed-form values. On a 32-lane
  host it runs `Paired`.
- **DPP reading an absent source lane** (`partial_waves::dpp_absent`, at 20, 40, 48 and
  W + 8 threads): `row_shl:1` with and without `bound_ctrl`, so the last present lane reads
  the first absent one. That lane is inactive: it reads 0 with `bound_ctrl`, and the
  destination keeps its value without it.
- **Wave64 reduction across the halves** (`paired_waves::reduction`): `row_shr` DPP scans
  of each row, a `v_permlanex16_b32` join of the rows in each half, and `v_readlane` of
  lanes 31 and 63 for the half totals.
- **Count-based EXEC at n = 1 and n = 64** (`count_based_exec_covers_one_and_sixty_four`,
  interpreter): the passthrough prologue on the guest's packed wave enables lane 0 only
  for n = 1 and every lane for n = 64 (a shift of 0), for both counts independently. Under
  `LaneWave` the count is always 1.
- **Kill then derivatives** (`quad_waves::kill_diagonal`): the pixel at odd x and odd y is
  killed the way compilers lower a discard. Its live bit is cleared and whole-quad mode
  re-entered, so it keeps computing for its neighbours. Then quad reads of all three
  neighbours and the live count. On the device the killed pixel is demoted and writes
  nothing; its neighbours read its values.
- The pixel `addtid` round trip, the spill past the quad across a branch, the Paired
  `addtid` round trip and the per-quad waterfall are above or in WP4b.

Still not covered, because graphics modules bind no images or guest memory and the
draw harness has one triangle: implicit-LOD sampling, a pixel scalar load that needs a
quad-lane-0 broadcast, and two primitives in one draw. The NGG program with LDS, a
barrier and `v_mbcnt` belongs to the mesh lowering (WP5).

### WP4c costs

- Planning: O(v + k log k) for v values and k distinct keys. The address walk is
  memoised per (value, depth) and bounded at 16 operations deep, so a value shared by
  several addresses is walked once per depth.
- Emission: one variable per key; a load is one `OpLoad`, a store a guarded `OpStore`.
  No barriers. Each pixel invocation holds k extra private dwords.

## Work package 5 (WP5): waves inside mesh shaders (not done here)

WP5 lowers guest waves inside the mesh workgroups that #88 builds for non-passthrough
NGG. The mesh emitter and its selection (`mesh::select_mesh`,
`module_cache::check_mesh_lowering`) exist only in #88's open pull requests, which
are not merged. There `Native` is the only candidate, and `Paired` is refused with
`MeshLowering`. So a wave64 NGG program has no lowering on a 32-lane host.

`Paired` inside a mesh workgroup reuses this branch's pieces: two host subgroups per
guest wave, cross-half lane reads through workgroup memory, and a guest thread
`W * wave + lane` whose slot is unchanged. It also changes #88's launch layout and
allocation barriers. Our passthrough NGG launch values (WP4a) and #88's NGG launch
contract describe the same registers in different types, so those have to be
reconciled first. A trial merge shows the two designs overlap in 8 files. WP5 is
therefore left for after #88 merges, together with its owner, rather than built here
on unmerged branches. Until then, wave64 NGG programs other than passthrough are
rejected on a 32-lane host. They are not run incorrectly.

## Work package 6 (WP6): measured optimisations

Part 3 leaves the optimisations to measurement. The measurements use the authored
fixtures and an aggregate translation census of the target title's captured pixel
programs (not published: counts only, nothing about a program). No GPU timing was
taken: no pixel program of that capture emits yet, because the float model refuses
their transcendental and rounding operations, so a frame time would not mean anything.

**Lane-mask projection for wave64 (done).** `opt::lanes::project_lane_masks` returned
early for any wave other than 32, so in wave64 every `InverseBallot` of mask arithmetic
stayed: under `QuadWave` a ballot of four quad broadcasts, under `Paired` two subgroup
ballots. A wave64 mask is two words, each its own arithmetic. Now word 0 is projected over
the ballots' word 0 and word 1 over their word 1, and the lane takes `select(lane < 32,
word 0, word 1)`. When both words are the same arithmetic, CSE merges them and the select
folds. A mask of constant words (0, all ones) becomes `lane >= 32` or a constant. The
pass is O(n) when every inverse ballot is projected: a projected or rejected (value,
word) is not walked again. A candidate that fails part way leaves the words it walked
uncached, so the worst case is O(n * c) for c inverse ballots. Measured:
- census, wave64 pixel programs: `InverseBallot` values left after optimisation fall
  from 269 to 184. Ballots stay at 6,807 of 6,809. Their predicates are compares under
  EXEC, and their words feed `s_wqm` and `s_quadmask` arithmetic (shifts and ORs), which
  projection does not express;
- authored fixtures: 33 to 31 inverse ballots, the same module sizes. They are written to
  observe masks.
- `wave64_lane_masks_project_word_by_word` checks that no ballot or inverse ballot is
  left and that all 64 lanes match. Every interpreter fixture still matches with and
  without optimisation, and every device fixture still matches.

**Not done, with the measurement that decides it:**
- *Quad-mask form of whole-quad mode.* The 6,807 pixel ballots above feed `s_wqm` and
  `s_quadmask` shift arithmetic. Under `QuadWave` each costs four quad broadcasts plus
  shifts and ORs. A quad-any lowering would remove most of them, but needs a new IR
  operation or an emitter pattern for the WQM arithmetic. It is worth doing once pixel
  programs emit and a frame can be timed. Until then it would be an unmeasured change.
- *Half-local one-shuffle lane reads (§9.3).* Every `Paired` lane-varying shuffle costs
  four host shuffles where two suffice for DPP, permlane, swizzle and `ds_bpermute`, whose
  source lies in the reader's half. Applying it needs the translator to mark those
  shuffles as half-local, so the emitter does not have to prove it. Deferred until wave64
  compute is timed on a 32-lane host.
- *Reduction recognition.* The case it is for, a whole-wave reduction feeding one
  atomic in a pixel shader, does not occur in the capture (part 4 §18.4); `Paired` runs
  compute reductions as written.
- *Split, register pressure and occupancy.* Not measured; they need device profiling of
  real dispatches.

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

## Validation (WP3)

Windows, pinned toolchain, final source:
- **Formatting and lint:** `cargo fmt --check` and Clippy with `-D warnings` are clean.
- **Workspace tests:** debug and release each pass 613 tests, 0 failures. 52 hardware
  and SDK tests are ignored by default.
- **CLI checks:** the replay fixture and `--status` pass. `vulkan-info` reports wave64
  compute as `Paired`, implemented, on the device below.

Hardware runs used an RTX 5090 with driver 617.42 (Vulkan 1.4.351), implicit layers
disabled and Khronos validation enabled:
- **SPIR-V validation:** 29 tests pass in debug and in release. They include every wave64
  fixture under `Paired`, and the new fixtures under `Native { 64 }` too.
- **nw-vulkan and nw-replay with ignored tests included:** 123 tests pass in debug and in
  release, none ignored.
- **Guest compute tests:** no case is skipped. WP2 skipped 199 cases on this device,
  all wave64: WP1's 133 and the 66 partial-wave ones. All of them now run paired and
  match. All seven paired fixtures run paired and match.

Twenty-two mutations were applied one at a time. A test failed for each of the 21 that
one device can observe:
- the ballot's second word taken from slot 0;
- a lane read keeping the wrong slot, ignoring bit 5 of the lane, or reading only slot 0's
  operands;
- slot 1's own-lane mask bit, `LaneId`, launch values or presence taken from slot 0;
- slot 1's buffer stores dropped;
- uniform per-lane writes emitted in slot 0 only;
- LDS atomic results swapped between slots, or the compare value read from the data;
- `add_tid` using the host lane;
- `WAVE_LAYOUT` expecting 64-lane subgroups;
- lane-varying branch conditions or uniform operands accepted;
- `Paired` emitted for wave32, or sized as `(64, waves, 1)`;
- `Paired` not marked implemented;
- the cache reusing a variant across lowerings;
- the device tests lowering wave64 natively everywhere.

Shuffling the guest lane instead of `lane & 31` is undefined in SPIR-V for ids of 32 and
above, and this device returns the masked lane. It is recorded, not counted as caught.
The sources were byte-identical afterwards.

An independent review found one blocker, which is fixed: a store with wave-uniform
operands was emitted for slot 0 only. Its other fixes are included:
- the shuffle and LDS atomic costs are corrected;
- the paired device test fails if a device that selects `Paired` skips a program;
- the same-address lane order is described as the project's model;
- a compare-swap chain covers the joint atomic's compare value.

These are authored and structural checks. They are no evidence about the target title.
Not tested: AMD hardware (`Native { 64 }` and its comparison with `Paired`), other 32-lane
vendors, Linux hardware runs, nonzero workgroup ids, and register pressure.

## Validation (WP4a)

Windows, pinned toolchain, source `cd7226b9`:
- **Formatting and lint:** `cargo fmt --check` and Clippy with `-D warnings` are clean.
- **Workspace tests:** debug and release each pass 636 tests, 0 failures. 54 hardware
  and SDK tests are ignored by default.
- **CLI checks:** the replay fixture and `--status` pass. `vulkan-info` reports vertex
  `LaneWave` as implemented at wave32 and wave64.

Hardware runs used an RTX 5090 with driver 617.42 (Vulkan 1.4.351), implicit layers
disabled and Khronos validation enabled:
- **nw-shader with ignored tests included** (SPIR-V validation among them): 306 tests
  pass in debug and in release.
- **nw-vulkan and nw-replay with ignored tests included:** 124 tests pass in debug and in
  release, none ignored, none skipped. `vertex_waves_draw_the_plain_triangle` draws every
  vertex fixture; `guest_triangles_match_the_interpreter` still passes with the plain
  vertex module now lowered as `LaneWave`.

Mutations were applied one at a time, each after a baseline run that had to pass, with
the sources restored from Git afterwards. Of 33, 31 are caught and 2 are equivalent:
- lane id, ballot word, inverse-ballot word and lane-0 read in `single_lane`, and
  `single_lane` on every stage;
- lane id, ballot word, lane read and `ABSENT_LANE` in the emitter;
- the subgroup prologue or maximal reconvergence emitted for vertex;
- each passthrough rule (modified, misplaced, conditional, repeated or re-read
  primitive; export format; `GS_ALLOC_REQ` count, block and M0; a message without the
  primitive);
- `merged_wave_info` with no vertex, v8 loaded below count 3, v2 provided;
- `one_lane` not set, and the interpreter's guard removed;
- the planner ignoring or refusing the user data base; user data allowed past 63 words;
- either new fold removed.

Two mutations first survived and gained tests: a primitive export and a `GS_ALLOC_REQ`
behind a branch. The equivalent ones: the `stage_supports` message guard, which
the emitter repeats, and the old "export without a launch primitive" arm, which the
first passthrough rule already covers (it was removed). An earlier mutation run without
the SDK environment failed its validation tests for every mutation; it is not counted.

An independent review found no blockers. Its fixes are included: the `GS_ALLOC_REQ`
rule, a passthrough reason for each rule with exact-message tests, the `one_lane`
marker, chain-free lane-read replacement, the user SGPR bound, the vertex lane-read
tests and the qualified table row.

These are authored and structural checks. They are no evidence about the target title,
and no guest draw uses `ngg_passthrough` yet. Not tested: other GPUs and Linux hardware
runs, indexed draws and vertex reuse, instance counts above 1, and a guest pixel module
under `QuadWave` (WP4b).

## Validation (WP4b)

Windows, pinned toolchain, source `2759dbf1`:
- **Formatting and lint:** `cargo fmt --check` and Clippy with `-D warnings` are clean.
- **Workspace tests:** debug and release each pass 642 tests, 0 failures. 55 hardware
  and SDK tests are ignored by default.
- **CLI checks:** the replay fixture and `--status` pass. `vulkan-info` reports pixel
  `QuadWave` as implemented at wave32 and wave64.

Hardware runs used an RTX 5090 with driver 617.42 (Vulkan 1.4.351), implicit layers
disabled and Khronos validation enabled:
- **nw-shader with ignored tests included** (SPIR-V validation among them): 312 tests
  pass in debug and in release.
- **nw-vulkan and nw-replay with ignored tests included:** 125 tests pass in debug and in
  release, none ignored, none skipped. `quad_waves_match_the_interpreter_per_quad` draws
  all nine quad programs at wave32 and wave64; each draw covers 359 quads, 55 of them
  with helpers.

Mutations were applied one at a time, each after a baseline run that had to pass, with
the sources restored from Git afterwards. Of 22, 21 are caught:
- lane id `& 1`, the launched mask, the ballot's lane, shift and high word, the lane
  read's lane and its value past the quad, `ABSENT_LANE`;
- the quad status OR, the helper flag inverted, `HelperInvocation` not Volatile;
- `RequireFullQuadsKHR` or `QuadDerivativesKHR` not declared, lane operations rejected
  in pixel modules;
- pixel EXEC starting with every lane, the `PixelExec` guard removed or always passed,
  helpers counted as writing targets;
- `QuadWave` not implemented, the quad control feature or extension not enabled.

The survivor drops the `HELPER_WRITE` flag: no test runs a pixel buffer store, because
graphics modules bind no guest memory yet.

An independent review found no blockers. Its fixes are included: the `PixelExec`
guard, helpers excluded from unwritten-target checks (with the wqm-export fixture),
`HELPER_WRITE`, the explicit lowering check in `run_graphics`, and the documentation of
the status, lane reads past the quad and quad-uniform values.

These are authored and structural checks. They are no evidence about the target title,
and no guest draw path uses Quad-wave yet. Not tested: other GPUs (AMD's 64-lane fragment
subgroups among them) and Linux hardware runs, helper buffer stores, pixel exits through
the loop limit or an unreachable block, DPP row operations past the quad, and packing
several quads into one wave.

## Validation (WP4c and WP6)

Windows, pinned toolchain, source `d451e067`:
- **Formatting and lint:** `cargo fmt --check` and Clippy with `-D warnings` are clean.
- **Workspace tests:** debug and release each pass 653 tests, 0 failures. 56 hardware
  and SDK tests are ignored by default.
- **CLI checks:** the replay fixture and `--status` pass.

Hardware runs used an RTX 5090 with driver 617.42 (Vulkan 1.4.351), implicit layers
disabled and Khronos validation enabled:
- **nw-shader with ignored tests included** (SPIR-V validation among them): 323 tests
  pass in debug and in release.
- **nw-vulkan and nw-replay with ignored tests included:** 126 tests pass in debug and in
  release, none ignored. `quad_waves_match_the_interpreter_per_quad` draws all twelve
  quad programs at wave32 and wave64, 359 quads per draw. The Paired `addtid` and
  reduction fixtures, the absent-lane DPP fixture and the nonzero-`WorkgroupId` dispatch
  run on the same device.

Mutations were applied one at a time, each after a baseline run that had to pass, with
the sources restored from Git afterwards and the tree checked clean. Of 23, 22 are
caught:
- slot emission: the store's EXEC guard removed, every access using slot 0, helper slot
  stores suppressed, pixel LDS refused by the stage check, the pixel LDS barrier
  emitted;
- slot planning: the lane stride, access width, key spacing, the 64 KiB bound (ignoring
  the wave, and rejecting a range that ends exactly there), keys only loaded accepted,
  `Shl` or `IMul` dropping the lane term, an `AND` of constants not a key, atomics
  accepted by the plan;
- projection: wave64 not projected, the high word projected from word 0, the lane
  select inverted, the ballot's word ignored, the early return skipping the selects, and
  the check or the projection of a word following word 0.

The survivor drops the slots' zero initializer. Keys that are only loaded are rejected,
so the initial value is read only by a load that precedes every store of its key on
some path. On the guest that read is undefined, so no defined program can tell the
difference.

An independent review found no blockers. Its fixes are included:
- keys that are only loaded are rejected;
- the address walk is memoized, so planning is O(v + k log k);
- an `AND` of constants is evaluated;
- projection complexity is documented as O(n · c) in the worst case;
- the 64 KiB bound is documented as the address space;
- the boundary case, planner unit tests, and wave64 masks whose words differ or are
  swapped.

The review's suggestion of a default-run structural test of the emitted slot code was
not taken up. Wrong slot emission is caught by the device test above, which the
mutations show, but not by tests that run without a GPU.

These are authored and structural checks. They are no evidence about the target title.
No captured pixel program of the target title emits yet, so WP6 has no frame timing. Not tested:
other GPUs and Linux hardware runs, implicit-LOD sampling, a pixel scalar load needing a
quad broadcast, two primitives in one draw, and waves inside mesh shaders (WP5).
