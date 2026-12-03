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
| `Native { subgroup }` | compute | One guest lane per invocation, host subgroup = guest wave | Yes, as before WP1 (guest local size, `local_index`-checked layout) |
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
- **Geometry (NGG), hull, domain.** Rejected as not designed here. The mesh path for NGG
  is #88; passthrough NGG as a host vertex shader is a later #8 package.

A wave size other than 32 or 64 is reported before the stage.

The device facts are backend-neutral (`nw_shader::wave::DeviceWaves`). `nw-vulkan` fills
them from its profile.

Selection decides the lowering only. Module-level needs (SHUFFLE, 64-bit integers,
float controls, limits) are checked after emission, as before. In WP1 the workgroup
limits still apply to the guest local size, which is what `Native` emits. WP2 moves them
to the host shape `(S, waves, 1)` and into selection.

`run_compute` selects for the device and runs a module only if its recorded lowering is
the one selected. Otherwise it fails with `Error::UnsupportedWave`.

Selection requires `computeFullSubgroups` (mandatory in Vulkan 1.3), but WP1 neither
enables the feature nor sets `REQUIRE_FULL_SUBGROUPS` on the pipeline. `Native` still
relies on the module's `local_index` layout check (`status::WAVE_LAYOUT`). WP2 enables
both when it derives lane identity from the subgroup built-ins.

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
the rejection. Compute workgroup limits are still read from `VkPhysicalDeviceLimits`
when a module runs. WP2 adds them to the profile when it moves the limits into selection.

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
