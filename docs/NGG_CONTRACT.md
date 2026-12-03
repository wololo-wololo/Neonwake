# Guest NGG primitive-shader contract (#88)

This note records what the guest hardware gives an NGG primitive shader and what
the shader must do in return. It is the input to the mesh lowering of
[#88](https://github.com/wololo-wololo/Neonwake/issues/88). Passthrough NGG as a host
vertex shader stays in [#8](https://github.com/wololo-wololo/Neonwake/issues/8).

## Scope and sources

The target is GFX10.3 (RDNA2) NGG. That the guest GPU follows the GFX10.3 layout is an
**inference**. The public Mesa layout below is the implementation profile; authored
fixtures check that profile, not console equivalence. Guest-specific observations
and inventories remain in ignored local research.

Only public sources are used. All line numbers refer to these pinned versions:

| Tag | Source | Commit |
|---|---|---|
| `M` | Mesa `mesa-25.2.0` (gitlab.freedesktop.org/mesa/mesa) | `0b97dcdd9424fce130054e1972a610b765644003` |
| `L` | LLVM `llvmorg-20.1.0` (github.com/llvm/llvm-project) | `24a30daaa559829ad079f2ff7f73eb4e18095f88` |
| `V` | Vulkan-Docs `v1.4.369` (github.com/KhronosGroup/Vulkan-Docs) | `33d3353757d83d6aca683120114fe74cc4eaf8fb` |
| `S` | SPIRV-Registry (github.com/KhronosGroup/SPIRV-Registry) | `4850aa65be3d4089381edb757b4a309a77032085` |

Abbreviations: `regs` = `M:src/amd/registers/gfx103.json`; `args` =
`M:src/amd/common/nir/ac_nir_lower_intrinsics_to_args.c`; `ngg` =
`M:src/amd/common/nir/ac_nir_lower_ngg.c`; `ngg_gs` = `…/ac_nir_lower_ngg_gs.c`;
`ngg_ms` = `…/ac_nir_lower_ngg_mesh.c`; `prerast` = `…/ac_nir_prerast_utils.c`;
`radv_args` = `M:src/amd/vulkan/radv_shader_args.c`; `si_args` =
`M:src/gallium/drivers/radeonsi/si_shader_args.c`; `si_state` =
`M:src/gallium/drivers/radeonsi/si_state_shaders.cpp`.

The AMD RDNA2 ISA PDF could not be fetched from this environment, so ISA facts are
taken from LLVM's selection patterns and Mesa's code generator. The KytyPS5 fork was
used only for design comparison, as #88 requires. No title code or captured data is
used here.

Terms: a **subgroup** is the NGG workgroup the geometry engine (GE) forms. A
**thread** is a subgroup-relative invocation index, `wave_index × wave_size + lane`.

## 1. System SGPRs

A merged ES/GS (NGG) program starts with 8 system SGPRs. User SGPRs start at s8
(`radv_args:566-570`; `si_args:304-321`).

| SGPR | Content (GFX10/10.3 NGG) | Source |
|---|---|---|
| s0–s1 | `SPI_SHADER_USER_DATA_ADDR_LO/HI_GS` (driver-defined pointer) | `si_args:306`; `radv_args:561` |
| s2 | `gs_tg_info` (subgroup totals) | `radv_args:746-750`; `si_args:310-311` |
| s3 | `merged_wave_info` (this wave) | `radv_args:753`; `si_args:315` |
| s4 | tess off-chip offset | `radv_args:754` |
| s5 | scratch offset (GFX10/10.3) | `radv_args:759` |
| s6–s7 | unused | `radv_args:762-763` |

**`merged_wave_info` (s3):**

| Bits | Field | Source |
|---|---|---|
| 7:0 | input vertices in this wave (lanes `< n` hold a vertex) | `ngg:155-158` (`is_subgroup_invocation_lt_amd`, base 0) |
| 15:8 | input primitives in this wave | `ngg:160-164` (base 8), `ngg:176-179` (`ubfe 8,8`) |
| 23:16 | legacy-GS wave id; not read by Mesa for NGG | `args:365-368` |
| 27:24 | wave index within the subgroup | `args:96-100` |
| 31:28 | number of waves in the subgroup | `args:118-126` |

**`gs_tg_info` (s2):**

| Bits | Field | Source |
|---|---|---|
| 11:0 | ordered wave id | `args:228-229` |
| 20:12 | input vertices in the subgroup (9 bits, ≤ 256) | `args:217-218` |
| 30:22 | input primitives in the subgroup (9 bits) | `args:220-221` |

Mesa takes the GS_ALLOC_REQ counts from `gs_tg_info` (`ngg:1581-1590`). A lowering
must also preserve counts that a program computes or broadcasts through LDS; it
cannot identify the counts only by the register carrying them.

- **Decision:** the former always fills s2 and s3 consistently for every wave, as the
  hardware would. Subgroup shapes follow the guest's own decoded `GE_CNTL` /
  `VGT_GS_ONCHIP_CNTL` / `GE_NGG_SUBGRP_CNTL` limits (§6). Because: whatever
  subgroup assumption the guest program makes then holds by construction, with no
  analysis of where the program reads its counts from.

## 2. Launch VGPRs

### 2.1 GS part: v0–v4

The GS VGPRs always occupy v0–v4, and the ES VGPRs follow at v5. This holds on
GFX10–11 (`radv_args:799-812`; `si_args:357-368`). `GS_VGPR_COMP_CNT` only selects
how many are *initialised*. If vertex offsets 4/5 are used, it is ignored and v0–v4
are loaded (`si_state:1467-1484`).

| VGPR | Non-passthrough (`PRIMGEN_PASSTHRU_EN = 0`) | Passthrough (`= 1`) | Loaded when `GS_VGPR_COMP_CNT ≥` |
|---|---|---|---|
| v0 | vtx0 [15:0], vtx1 [31:16] | packed primitive, already in `exp prim` format (§4) | 0 |
| v1 | vtx2 [15:0], vtx3 [31:16] | — | 1 |
| v2 | primitive id | primitive id | 2 |
| v3 | GS invocation id [4:0]; VS edge flags [10:8] | same | 3 |
| v4 | vtx4 [15:0], vtx5 [31:16] (adjacency) | — | (offsets 4/5 used) |

Sources:

- vertex fields: `ngg:119-134` (16-bit `ubfe` non-passthrough; `ubfe 10·v, 9` passthrough);
- v0 passthrough is the export value: `args:223-226`;
- primitive id: `args:416-431` (NGG VS reads `gs_prim_id`);
- invocation id: `args:276-279`;
- edge flags at v3 bits 8–10: `M:src/gallium/drivers/radeonsi/si_nir_lower_abi.c:537-545`.

Vertex fields are subgroup-relative vertex slots: thread indices of the ES thread
that holds the vertex. Mesa uses them directly as LDS vertex indices and exporter
thread ids (`ngg:111-114`, `ngg:542-549`).

### 2.2 ES part (API VS): v5 onwards

The ES part runs on GFX10–11 under NGG (`radv_args:148-186`; `si_args:113-118`; the
comment at `si_state:655-660`).

| VGPR | Content | Loaded when `ES_VGPR_COMP_CNT ≥` |
|---|---|---|
| v5 | vertex id | 0 |
| v6 | user VGPR | 1 |
| v7 | user VGPR (NGG); VS primitive id only on legacy VS | 2 |
| v8 | instance id | 3 |

- Mesa reads v5 as `vertex_id_zero_base` (`args:385-389`). Whether the guest's vertex
  id already includes the base vertex is **unknown**; it comes from #19's draw decode,
  never from a guess.
- A program reading instance id needs `ES_VGPR_COMP_CNT = 3` (`si_state:663-669`).
- Field locations: `SPI_SHADER_PGM_RSRC1_GS` (`0x00B228`), `GS_VGPR_COMP_CNT` bits [30:29];
  `SPI_SHADER_PGM_RSRC2_GS` (`0x00B22C`), `USER_SGPR` [5:1] with `USER_SGPR_MSB` [27]
  as bit 5 of the count, `ES_VGPR_COMP_CNT` [17:16], `LDS_SIZE` [26:19] (`regs`).
  `LDS_SIZE` is in 512-byte units (`lds_encode_granularity = 128 × 4` on GFX7+,
  `M:src/amd/common/ac_gpu_info.c:1121`); GFX10.3 rounds the allocation to 1 KiB
  (`:1122`).

### 2.3 Fast launch

`VGT_SHADER_STAGES_EN.GS_FAST_LAUNCH` is bits [20:19] (`regs`).

- Mesa uses fast launch only for API mesh shaders: mode 1 on GFX10.3, mode 2 on GFX11+
  (`M:src/amd/vulkan/radv_cmd_buffer.c:2867-2871`; `M:src/amd/common/ac_gpu_info.c:1808`).
- In mode 1, "every lane's VGPRs are initialized to the same input vertex index", which
  is used as the workgroup index. `THDS_PER_SUBGRP` is left at 0
  (`M:src/amd/vulkan/radv_shader_info.c:757-781`; `M:src/amd/vulkan/radv_shader.c:1644-1645`).
- The mesh VGPRs are v0 = vertex id, then user, user and instance (`radv_args:247-258`).
  Mode 2 instead packs local ids into v0.
- **Decision:** the mesh path accepts `GS_FAST_LAUNCH = 0` only. Mode 1 is a compute-like
  launch with no index-buffer connectivity, so it gets a separate fixture before support.
  Mode 2 is not GFX10.3. Any non-zero value is rejected, with the value named.

## 3. GS_ALLOC_REQ

| Item | Value | Source |
|---|---|---|
| Message | `s_sendmsg` ID 9, `MSG_GS_ALLOC_REQ`, GFX9+ | `L:llvm/lib/Target/AMDGPU/SIDefines.h:453`; `L:llvm/docs/AMDGPU/gfx10_msg.rst:65`; `M:src/amd/common/ac_shader_util.h:26` |
| M0 [10:0] | vertex count for the subgroup | `prerast:861-869` |
| M0 [22:12] | primitive count for the subgroup | same |
| Who sends | exactly one wave per subgroup; Mesa uses wave 0 | `prerast:848-852`; `ngg_gs:755-768` ("otherwise the HW hangs") |
| Zero rule | if either count is 0, both must be 0; 0 vertices with primitives > 0 can hang | `prerast:851`; `ngg_gs:809-810`; `ngg_ms:657-659` |
| Order | before any `exp pos/param/prim` of the subgroup | `ngg:461` (step 3 precedes the exports); `ngg_gs:812-824` [ordering stated by Mesa's structure, not a quoted rule] |
| Bound | ≤ launched threads: one thread exports at most one vertex and one primitive [inference from Mesa's sizing comment] | `M:src/amd/common/ac_shader_util.c:894-902` |

Some workarounds and features do not apply to GFX10.3:

- **Navi1x (GFX10.1):** all waves must be launched before the message, so ACO emits
  `s_barrier` first (`M:src/amd/compiler/instruction_selection/aco_select_nir.cpp:1292-1297`).
- **GFX10:** a subgroup with no output must still export one degenerate primitive
  (`prerast:806-845`; `ac_gpu_info.c:1274`).
- **Navi23+:** passthrough may omit the message (`PRIMGEN_PASSTHRU_NO_MSG`, bit 26;
  `ac_gpu_info.c:1280`). The mode is selected from the decoded guest register.

**EXEC idiom pitfall.** `s_lshr_b64 exec, -1, 64 − n` uses only shift bits [5:0].
LLVM selects `srl x, (and y, 63)` to `S_LSHR_B64` without the mask
(`L:llvm/lib/Target/AMDGPU/AMDGPUInstructions.td:284-287` `csh_mask_64`;
`L:llvm/lib/Target/AMDGPU/SOPInstructions.td:783-785`).

- With n = 0 the shift is 64 & 63 = 0, and all lanes are enabled.
- Mesa avoids the problem in wave64 by building the mask with `s_bfe_u64 -1, n << 16`.
  Its size field is 7 bits, so n = 0 and n = 64 are both exact; wave32 uses
  `s_bfm_b64` (`M:src/amd/compiler/instruction_selection/aco_isel_helpers.cpp:603-641`).
- Waves whose vertex or primitive count is 0 are normal: a subgroup launches
  max(V, P, …) threads (`M:src/amd/common/ac_shader_util.c:904-909`; [inference: Mesa's
  sizing rule, not a hardware statement]), so every wave
  past ⌈V/64⌉ has a vertex count of 0 whenever P > V + 63, which vertex reuse makes
  common.
- **Decision:** the lowering emulates `s_lshr_b64` exactly (shift amount & 63), and the
  former imposes no count constraint. Because: real hardware launches such waves, so a
  program that is correct on hardware already handles n = 0, and exact semantics keep
  it correct. No idiom recognition or proof obligation is needed on this path.

## 4. Primitive export (`exp prim`)

- Target 20 (`ET_PRIM`, GFX10+; `SIDefines.h:1005`). One dword, written with `done`
  (`prerast:226-231`). The format is `SPI_SHADER_IDX_FORMAT` (`0x028708`) [3:0]; Mesa
  uses 1 component.
- Thread t's export defines output primitive t, for t < allocated primitives
  (`ngg_gs:382-400`).

Layout on GFX10/10.3 (`prerast:755-776`; edge-bit mask `M:src/amd/common/ac_shader_util.c:1216-1221`):

| Bits | Field |
|---|---|
| 8:0 | vertex 0 slot |
| 9 | edge flag 0 |
| 18:10 | vertex 1 slot |
| 19 | edge flag 1 |
| 28:20 | vertex 2 slot |
| 29 | edge flag 2 |
| 31 | null primitive (not rasterised) |

- Points use vertex 0 and lines vertices 0–1. The vertex count per primitive comes from
  the output primitive type, `VGT_GS_OUT_PRIM_TYPE` (`0x028A6C`) [5:0]:
  `POINTLIST=0`, `LINESTRIP=1`, `TRISTRIP=2`, `RECTLIST=3` (`regs`).
- Slots name vertices exported by threads of the same subgroup (`ngg_gs:279-283`;
  `ngg:542-554`).
- Mesa's mesh lowering clamps slots to `num_vtx − 1` and maps the API cull flag to bit
  31 (`ngg_ms:766-800`).
- The vertex order is the rasterisation order: winding, and the provoking vertex
  (`ngg_gs:285-301`).

## 5. Position and parameter exports

| Target | Meaning | Source |
|---|---|---|
| 12–15, 16 | `pos0`–`pos3`, `pos4` (GFX10+) | `SIDefines.h:1001-1004` |
| 32–63 | `param0`–`param31` | `SIDefines.h:1008-1009` |

- Thread t's `pos`/`param` exports define output vertex t, for t < allocated vertices.
- Exporting threads must be compact: no gaps (`ngg_gs:795-799`, "NGG hardware requires
  that the invocations that export vertices are packed").
- Formats and count (`regs` unless noted):
  - `SPI_SHADER_POS_FORMAT` (`0x02870C`): 4 bits per pos export (`NONE=0`, `1COMP=1`,
    `2COMP=2`, `4COMPRESS=3`, `4COMP=4`). Mesa always uses `4COMP` for written
    positions (`si_state:1509-1515`).
  - `SPI_VS_OUT_CONFIG` (`0x0286C4`): `VS_EXPORT_COUNT` [5:1] = params − 1,
    `NO_PC_EXPORT` [7], `PRIM_EXPORT_COUNT` [12:8] (per-primitive parameters).
  - `PA_CL_VS_OUT_CNTL` (`0x02881C`): `CLIP_DIST_ENA_0..7` [7:0], `CULL_DIST_ENA_0..7`
    [15:8], `USE_VTX_POINT_SIZE` [16], `USE_VTX_EDGE_FLAG` [17],
    `USE_VTX_RENDER_TARGET_INDX` [18], `USE_VTX_VIEWPORT_INDX` [19],
    `USE_VTX_KILL_FLAG` [20], `VS_OUT_MISC_VEC_ENA` [21] (misc vector in pos1),
    `VS_OUT_CCDIST0/1_VEC_ENA` [22]/[23] (clip/cull vectors), `USE_VTX_LINE_WIDTH` [27],
    `USE_VTX_VRS_RATE` [28] (`M:src/amd/vulkan/radv_shader.c:1628-1635`).
- Parameters on GFX10.3 are `exp param` exports. The attribute ring that replaces them
  exists only on GFX11+ (`M:src/amd/common/ac_gpu_info.c:1629-1684`).

## 6. Subgroup limits

| Register (offset) | Field [bits] | Use | Source |
|---|---|---|---|
| `GE_CNTL` (`0x03096C`) | `PRIM_GRP_SIZE` [8:0], `VERT_GRP_SIZE` [17:9], `BREAK_WAVE_AT_EOI` [18], `PACKET_TO_ONE_PA` [19] | primitives / vertices per subgroup | `regs`; `si_state:1629-1630` |
| `VGT_GS_ONCHIP_CNTL` (`0x028A44`) | `ES_VERTS_PER_SUBGRP` [10:0], `GS_PRIMS_PER_SUBGRP` [21:11], `GS_INST_PRIMS_IN_SUBGRP` [31:22] | same limits (GFX10/10.3 only) | `regs`; `si_state:1632-1635` |
| `GE_NGG_SUBGRP_CNTL` (`0x028B4C`) | `PRIM_AMP_FACTOR` [8:0], `THDS_PER_SUBGRP` [17:9] | 1 for VS; `THDS_PER_SUBGRP` only for fast launch | `regs`; `si_state:1523-1531`; `radv_shader.c:1644-1645` |
| `GE_MAX_OUTPUT_PER_SUBGROUP` (`0x0287FC`) | `MAX_VERTS_PER_SUBGROUP` [9:0] | output vertex bound | `regs`; `si_state:1516` |
| `VGT_SHADER_STAGES_EN` (`0x028B54`) | `ES_EN` [4:3], `GS_EN` [5], `PRIMGEN_EN` [13], `GS_FAST_LAUNCH` [20:19], `GS_W32_EN` [22], `NGG_WAVE_ID_EN` [24], `PRIMGEN_PASSTHRU_EN` [25], `PRIMGEN_PASSTHRU_NO_MSG` [26] | NGG, wave size, passthrough | `regs`; `si_state:1673-1684` |
| `VGT_PRIMITIVEID_EN` (`0x028A84`) | `PRIMITIVEID_EN` [0], `DISABLE_RESET_ON_EOI` [1], `NGG_DISABLE_PROVOK_REUSE` [2] | primitive id input / reuse | `regs`; `si_state:1536-1538,1595` |
| `PA_SU_SC_MODE_CNTL` (`0x028814`) | `POLY_MODE` [4:3], `PROVOKING_VTX_LAST` [19] | polygon mode, provoking vertex | `regs`; `radv_cmd_buffer.c:10996` |
| `PA_CL_NGG_CNTL` (`0x028838`) | `VERTEX_REUSE_OFF` [0], `INDEX_BUF_EDGE_FLAG_ENA` [1] | reuse, edge flags | `regs` |

Offsets are MMIO byte addresses (context registers from `0x28000`, uconfig from
`0x30000`, SH from `0xB000`).

**Registers a draw never wrote.** After `CLEAR_STATE`, context registers hold the
clear-state buffer's values. Drivers skip writes that equal the tracked value:
`radeon_opt_set_context_reg` → `radeon_opt_set_reg`
(`M:src/gallium/drivers/radeonsi/si_build_pm4.h:71-79, 221-222`).

The GFX10 clear-state table is `gfx10_cs_data` in the amdgpu kernel's
`drivers/gpu/drm/amd/amdgpu/clearstate_gfx10.h` (Linux `v6.12`, commit
`adc218676eef25575469234709c2d87185ca223a`; extents at `:961-975`).

- Every NGG context register this note decodes clears to 0, except
  `PA_SU_SC_MODE_CNTL` = `0x4` (`:528`).
- `GE_NGG_SUBGRP_CNTL` and `GE_MAX_OUTPUT_PER_SUBGROUP` sit at entries the table labels
  `HOLE` and `VGT_GS_MAX_PRIMS_PER_SUBGROUP`; both are 0.
- This agrees with Mesa's tracker seed (`M:src/gallium/drivers/radeonsi/si_gfx_cs.c:272-376`).

**Decision:** the decoder tracks three states per context register. Because: an
unwritten register holds the clear-state value only if `CLEAR_STATE` ran, and a value
that was never set must not be invented.

- **Cleared:** `CLEAR_STATE` was seen. The register decodes to the GFX10.3 clear-state
  value above.
- **Written:** a later write overrides the cleared value.
- **Missing:** never written nor cleared. It is never defaulted; a stage that
  needs it reports it as missing.

The decoded stage records which values came from clear state. The guest's clear-state
buffer contents are **unverified** until #19 captures them (§10).

Bounds from Mesa's sizing (`M:src/amd/common/ac_shader_util.c`; [inference: driver
policy that matches the 9-bit count fields, not a hardware document]):

- workgroup ≤ 256 threads (`:891-910`);
- output vertices ≤ 256 (`:1490`);
- on GFX10.3, `ES_VERTS_PER_SUBGRP` ≥ 29 (`:1374-1376`);
- the subgroup's thread count is max(vertices in, primitives in, vertices out,
  primitives out) (`:904-909`).

LDS bounds the counts per program (`:1366-1468`). The guest's LDS size is
`RSRC2_GS.LDS_SIZE`.

## 7. Vertex reuse, provoking vertex, primitive id

- **Reuse.** The GE deduplicates indices within a subgroup, so several primitives can
  name one vertex slot. It can be disabled (`PA_CL_NGG_CNTL.VERTEX_REUSE_OFF`).
  `NGG_DISABLE_PROVOK_REUSE` keeps the provoking vertex unshared. Mesa sets it when the
  VS exports a primitive id (`si_state:1536-1538`; `radv_shader.c:1637-1638`). The
  exact dedup algorithm is not public.
  - **Decision:** the host former may choose any slot assignment, with or without
    reuse, within the limits. Guest programs see only `merged_wave_info`, `gs_tg_info`
    and the connectivity fields, so a correct program cannot depend on the pattern
    [inference]. `VGT_PRIMITIVEID_EN.NGG_DISABLE_PROVOK_REUSE` is both a cache-key field
    (§9.12) and a former input: when it is 1, the former also gives each primitive's
    provoking vertex its own slot.
- **Provoking vertex.** It is the first vertex of the `exp prim` order, or the last when
  `PROVOKING_VTX_LAST = 1`. Mesa reorders strip triangles so the provoking vertex stays
  correct (`ngg_gs:285-301`).
- **Primitive id.**
  - v2 holds the primitive id when `PRIMITIVEID_EN` is set and `GS_VGPR_COMP_CNT ≥ 2`
    (`si_state:1476-1480,1595`).
  - The id counts primitives within an instance, as Vulkan's `gl_PrimitiveID` does.
    EOI is end of instance: `GE_CNTL.BREAK_WAVE_AT_EOI` ends a subgroup at an instance's
    end. `DISABLE_RESET_ON_EOI` (`regs`) disables the primitive-id reset at the end of
    an instance [inference from the field name and `BREAK_WAVE_AT_EOI`]. Mesa never
    sets it: no RADV or radeonsi source fetched for this note writes the field.
  - **Decision:** the subgroup former rejects `DISABLE_RESET_ON_EOI = 1` when primitive
    ids reach v2 (`PRIMITIVEID_EN = 1` and `GS_VGPR_COMP_CNT ≥ 2`). Because: the host
    resets the id per instance as Vulkan does, and an id that runs across instances has
    neither a fixture nor a confirmed meaning.
  - An NGG VS passes it to the pixel shader as a per-vertex parameter stored on the
    provoking vertex (`ngg:245-268`).

## 8. Split programs (front/back code objects)

Public precedent: Mesa compiles a merged stage in two parts when needed
(`merged_shader_compiled_separately`).

- The first part ends with `s_setpc_b64` to `next_stage_pc`, taken from a user SGPR. The
  system SGPRs (`gs_tg_info`, `merged_wave_info`, ...) and v0–v4 are carried in fixed
  registers (`radv_args:441-517`;
  `M:src/amd/compiler/instruction_selection/aco_select_nir.cpp:1216-1243`).
- On GFX10/10.3 the merged NGG program's address is `SPI_SHADER_PGM_LO_ES`
  (`0x00B320`), not `PGM_LO_GS` (`0x00B220`) (`radv_shader.c:1796-1806`;
  `si_state:1486-1490`).

**Recognition and handling:**

- **Decision:** a guest NGG program that leaves its code object through
  `s_setpc_b64`/`s_swappc_b64` is translated as one program when the target is constant
  for the draw. Both instructions take an SGPR pair, so the target must be either an
  `s_getpc_b64`-relative constant or user SGPRs resolved from #19's decoded state. The
  translator follows the target, keeps the live system SGPRs/VGPRs across the edge, and
  hashes the reached code per draw into the cache key. Because: the system registers
  are carried across the edge (Mesa's precedent above), so the parts only have meaning
  together.
- A target that is only known at run time is rejected like #7's computed calls.
- The program-start register is whichever of `PGM_LO_ES`/`PGM_LO_GS` the NGG draw state
  uses. Mesa's choice is `PGM_LO_ES` [inference for the guest; confirm from #19 captures
  of register writes, aggregate only].

## 9. Host mapping consequences (VK_EXT_mesh_shader)

The SPIR-V rules that shape this section (`S:extensions/EXT/SPV_EXT_mesh_shader.asciidoc:176-179`):
`OpSetMeshOutputsEXT` must be called before any `Output` variable is written; it is
undefined if any invocation executes it more than once or under non-uniform control
flow; its arguments are taken from the workgroup's first invocation.

1. **One subgroup → one mesh workgroup.** Guest threads map with #8's Native/Paired
   lowering. Host local size = ⌈T / wave⌉ × wave lanes (Native) or half that (Paired),
   with T ≤ 256 (§6).
   - **Decision:** Native at 256 lanes is used only where `maxMeshWorkGroupInvocations`
     allows it; otherwise Paired, or smaller subgroups. Because: the RTX 5090 allows
     128 invocations (#8 part 3, §11), which Paired wave64 fills exactly.
2. **Synthesised inputs.** Per wave w of a subgroup with V vertices and P primitives:
   - s3 = `min(max(V−64w,0),64)` | `min(max(P−64w,0),64) << 8` | `w << 24` | `waves << 28`,
     with bits 23:16 = 0 [inference: unused by NGG];
   - s2 = `V << 12 | P << 22`; the ordered id is 0 [inference: used only by
     streamout/ordered append];
   - v0–v4 per §2.1, in the format `PRIMGEN_PASSTHRU_EN` selects; v5–v8 per §2.2.

   Uninitialised VGPRs (above `*_VGPR_COMP_CNT`) are given defined zeros.
   - **Decision:** the formula is for wave64 and is keyed on `GS_W32_EN`; programs with
     `GS_W32_EN = 1` are rejected by name for now. Wave32 requires its own launch
     and lowering fixtures before this profile can support it.
3. **Workgroup memory.** Host workgroup memory = `LDS_SIZE` × 512 B (§2.2) plus four
   allocation words:

   | Word | Content |
   |---|---|
   | 0 | vertex count |
   | 1 | primitive count |
   | 2 | requests seen (count) |
   | 3 | `ORDER`: set if the requesting wave exported before its request |

   - **Decision:** a program whose total exceeds `maxMeshSharedMemorySize`
     (`V:chapters/limits.adoc:2445-2448`) is rejected, naming that limit. Guest LDS is
     undefined at launch, so it is not zeroed.
   - **Decision:** invocation 0 zeroes the four allocation words, then one entry
     workgroup barrier runs. Because: this initialises them explicitly, so the pipeline
     does not need the `shaderZeroInitializeWorkgroupMemory` feature.
4. **GS_ALLOC_REQ** lowers to a store of M0[10:0] and M0[22:12] into words 0–1 and an
   increment of word 2.
   - `s_sendmsg` is scalar. It runs whenever the wave reaches it, whatever EXEC holds
     [inference from the scalar model]. Under Paired, it is emitted once per guest wave.
   - Every export instruction sets a private "exported" flag in each invocation. The flag
     is set regardless of EXEC, so it is uniform across the wave. At GS_ALLOC_REQ, if the
     sending wave has already exported, lane 0 sets `ORDER` with an atomic OR.
   - **Decision:** the epilogue treats each of the following as a bad allocation
     (diagnostic `MESH_ALLOCATION`) and culls the whole subgroup:
     - more than one request;
     - counts above T;
     - exactly one of the vertex and primitive counts is zero;
     - `ORDER` set.

     Because: the guest hardware hangs or misbehaves there (§3), and culling the
     subgroup is deterministic. This is a diagnostic, not an emulation.
   - **Decision:** export-before-request is detected only for the wave that sends the
     request, when it exported before its own request. Exports by other waves before
     the request are not detected, and this is recorded as a deviation (§10). Because:
     only one wave sends GS_ALLOC_REQ, so a per-wave check would flag every export of
     the other waves. Ordering exports across waves would need a cross-wave ordering
     that the guest program does not provide, so such a check would race.
   - **Decision:** a subgroup that ends without a request uses (V_in, P_in) when
     `PRIMGEN_PASSTHRU_NO_MSG = 1`. Otherwise it uses counts 0 plus a diagnostic.
     Because: only the no-message mode defines the implicit allocation (§3).
5. **`OpSetMeshOutputsEXT`.**
   - **Decision:** call it once at entry, in uniform control flow, with (T, T), instead
     of at the end with the requested counts. Because:
     - §3 bounds the request by T, and the call must precede every output write. An
       early call lets exports write their outputs in place.
     - Buffering exports in workgroup memory would compete with the guest's LDS for
       `maxMeshSharedMemorySize`.
   - Cost:
     - up to T − P culled primitive slots and T − V unused vertex slots per workgroup;
     - a larger declared output, which can lower occupancy.
   - This refines #88's "single call after the final barrier"; the counts still live in
     workgroup memory.
   - Output memory is (n_v·4)·align(m_v, g_v) + (n_p·4)·align(m_p, g_p) bytes, for one
     view (`V:chapters/VK_NV_mesh_shader/mesh.adoc:171-196`):
     - n_v and n_p are the effective scalar per-vertex and per-primitive outputs. They
       include built-ins (`Position`, `PointSize`, `ClipDistance`, `CullDistance`,
       `CullPrimitiveEXT`) but not the primitive indices.
     - m_v and m_p are `OutputVertices` / `OutputPrimitivesEXT`.
     - g_v and g_p are `meshOutputPerVertexGranularity` / `meshOutputPerPrimitiveGranularity`.

     It must not exceed `maxMeshOutputMemorySize`. The component count must not exceed
     `maxMeshOutputComponents` (`V:chapters/limits.adoc:2454-2458, 2464-2466, 2479-2494`).
   - **Decision:** the declared `OutputVertices` / `OutputPrimitivesEXT` value (T_max) is
     derived per program from its export set and the device limits. The former only
     forms subgroups with T ≤ T_max. If no valid subgroup fits, the program is rejected,
     naming the limit. Because: the output size depends on the export set, and a
     subgroup the outputs cannot hold must never be silently truncated.
6. **Barriers and exits.**
   - Each guest `s_barrier` → one `OpControlBarrier` (Workgroup scope). Under Paired, one
     host barrier covers both guest lanes of an invocation.
   - **Decision:** every guest exit branches to a single epilogue (the final barrier and
     the primitive writes of item 7). A program with an `s_endpgm` that can precede a
     later `s_barrier` is rejected with a named reason in v1. Because:
     - AMD hardware drops ended waves from the barrier count [unverified: no public
       document checked];
     - Vulkan requires every invocation to reach each barrier;
     - an emulation loop is not worth building until a program needs it.
7. **Primitive outputs.**
   - Each thread keeps its last `exp prim` value in a private variable.
   - After the final workgroup barrier, the thread that owns slot t writes it once:
     - indices from §4 (`PrimitiveTriangleIndicesEXT`, `…Line…` or `…Point…` by
       `OUTPRIM_TYPE`);
     - `CullPrimitiveEXT` = bit 31, OR t ≥ allocated P, OR no `exp prim` from that thread,
       OR any index ≥ allocated V, OR any of its vertices has a NaN position component,
       OR (with `USE_VTX_KILL_FLAG`) any of its vertices is killed.
   - The NaN term is there because the hardware culls primitives with a NaN position
     (`prerast:831-833`), while Vulkan leaves them undefined.
   - **Decision:** culling an out-of-range index is a deliberate, diagnosed deviation:
     the hardware reads whatever the slot holds, and Mesa clamps the index
     (`ngg_ms:791-797`). Because: neither result is defined guest behaviour, and a
     culled primitive plus a diagnostic is deterministic and visible.
   - Culled slots get indices 0.
8. **Vertex outputs.** These are written to vertex slot t by the owning invocation.
   - `exp pos0` → `Position`.
   - Params → per-vertex `Location` outputs, as in #8's passthrough path.
   - Clip and cull distances (`CLIP_DIST_ENA_*`, `CULL_DIST_ENA_*`,
     `VS_OUT_CCDIST0/1_VEC_ENA`) → `ClipDistance` / `CullDistance`.
   - `PointSize` is written only when `USE_VTX_POINT_SIZE` is set.
   - **Decision:** the first lowering slice refuses point output (`OUTPRIM_TYPE = 0`).
     Because:
     - without a per-vertex size, the guest point size comes from `PA_SU_POINT_SIZE`
       (`0x028A00`: `HEIGHT` [15:0], `WIDTH` [31:16]; `regs`), which is not decoded yet;
     - a mesh point with no `PointSize` write gets the 1.0 default only when
       `maintenance5` is enabled (`V:chapters/interfaces.adoc:4155-4178`).
   - **Decision:** reject the following by name. Mesh layer and viewport are
     per-primitive, Vulkan has no edge flags, and the rate and width have no per-vertex
     mesh equivalent; each needs its own fixture before support.
     - `USE_VTX_RENDER_TARGET_INDX`, `USE_VTX_VIEWPORT_INDX`, `USE_VTX_EDGE_FLAG`;
     - `USE_VTX_VRS_RATE`, `USE_VTX_LINE_WIDTH`.
   - **Decision:** reject `SPI_SHADER_POS_FORMAT` values other than `4COMP` (or `NONE`
     for an unwritten position), `exp param` with the compressed bit set, and
     `SPI_VS_OUT_CONFIG.PRIM_EXPORT_COUNT ≠ 0` (per-primitive params) in v1. Because:
     Mesa's GFX10.3 path uses only the uncompressed 4-component form (§5), and nothing
     else has a fixture.
   - **Decision:** reject `SPI_VS_OUT_CONFIG.VS_HALF_PACK = 1` (`0x0286C4` [6]; `regs`).
     Because: no Mesa driver sets it (the field appears only in the register JSON) and
     only unpacked per-vertex params have a fixture.
   - **Decision:** reject `PA_CL_VTE_CNTL` (`0x028818`; `regs`) values other than
     Mesa's two NGG shapes (`si_state:1657-1664`):
     - Clip: `0x43F`, the six `VPORT_*_ENA` bits [5:0] plus `VTX_W0_FMT` [10];
     - Window: `0x300`, `VTX_XY_FMT` [8] plus `VTX_Z_FMT` [9].

     Because: only those two have a defined meaning for the lowering (clip-space
     position with viewport transform, or pre-transformed window coordinates).
   - **Decision:** reject `SPI_SHADER_IDX_FORMAT.IDX0_EXPORT_FORMAT` (`0x028708` [3:0];
     `regs`) other than `1COMP`. Because: §4 defines `exp prim` only for the one-dword
     form. Mesa uses `2COMP` only for per-primitive layer, viewport or rate
     (`M:src/amd/vulkan/radv_shader.c:1608-1615`), which item 8 already rejects.
9. **Topology.** Accept `OUTPRIM_TYPE` 0–2; the first slice refuses 0, points
   (item 8). Reject `RECTLIST` (3); mesh has no rectangle primitive.
   - **Decision:** reject `POLY_MODE ≠ 0` on this path. Edge flags cannot be honoured.
10. **Provoking vertex.**
    - **Decision:** when `PROVOKING_VTX_LAST = 1`, rotate each triangle's indices
      cyclically, (a,b,c) → (c,a,b), so the provoking vertex comes first, and swap line
      endpoints. Because: cyclic rotation keeps the winding, and this avoids depending on
      VK_EXT_provoking_vertex for mesh pipelines.
    - Swapping endpoints reverses a line's stipple direction, so stippled lines
      (`PA_SC_MODE_CNTL_0.LINE_STIPPLE_ENABLE`, `0x028A48` [2]; `regs`) are rejected on
      this path.
11. **Subgroup formation** (host side).
    - The former reads the index buffer and chooses V ≤ min(`ES_VERTS_PER_SUBGRP`,
      `VERT_GRP_SIZE`, 256) and P ≤ min(`GS_PRIMS_PER_SUBGRP`, `PRIM_GRP_SIZE`), the
      guest's own decoded limits (§1 decision).
    - It also keeps T ≤ T_max (item 5).
    - It may choose smaller subgroups (§7 decision). It never truncates silently.
12. **Cache key** adds:
    - `PRIMGEN_PASSTHRU_EN`, `PRIMGEN_PASSTHRU_NO_MSG`, `GS_FAST_LAUNCH`, `GS_W32_EN`;
    - both VGPR component counts, `LDS_SIZE`, `OUTPRIM_TYPE`, `PROVOKING_VTX_LAST`, the
      provoking-reuse bit (`NGG_DISABLE_PROVOK_REUSE`, §7);
    - `VGT_PRIMITIVEID_EN.PRIMITIVEID_EN` and `PA_CL_NGG_CNTL.INDEX_BUF_EDGE_FLAG_ENA`.
      Together with the component counts, they decide what v2 (primitive id) and v3
      (edge flags) hold, so they are module-key fields. The v3 role of
      `INDEX_BUF_EDGE_FLAG_ENA` is [inference from the field name];
    - the `PA_CL_VS_OUT_CNTL` fields used, and T_max;
    - the split-program code hashes, and #88's lowering fields.

## 10. Remaining unknowns

- Whether the guest's vertex id VGPR includes the base vertex (§2.2). Resolve from #19's
  draw decode with an authored indexed draw.
- The guest's exact GE dedup and subgroup-break policy (§7). It is not needed if the
  inference holds, but a fixture should compare a program's output across two different
  formations.
- `merged_wave_info` [23:16] and `gs_tg_info` [11:0] contents under NGG. They are
  synthesised as 0. A program that reads them is reported.
- The exact hardware behaviour of an export issued before GS_ALLOC_REQ, a second
  request, or a missing request outside no-message mode. All are diagnosed and culled
  (§9.4), based on Mesa's hang notes, not a hardware document.
- Whether ended waves leave the `s_barrier` count (§9.6).
- Exports by waves other than the requesting one, issued before GS_ALLOC_REQ, are not
  detected (§9.4). This is a known deviation: only the requesting wave's own
  export-then-request order is checked (`ORDER`), because ordering across waves would
  race.
- The guest's clear-state buffer contents (§6). Cleared registers decode to the GFX10.3
  values of the kernel table `clearstate_gfx10.h` until #19 captures confirm them,
  in aggregate only.
- RDNA2 ISA document citations for `s_lshr_b64`, `s_barrier` and the export formats.
  They are taken here from LLVM and Mesa; add the ISA section numbers when the PDF is
  reachable.
