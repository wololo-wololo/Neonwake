# Guest NGG primitive-shader contract (#88)

This note records what the guest hardware gives an NGG primitive shader and what
the shader must do in return. It is the input to the mesh lowering of
[#88](https://github.com/wololo-wololo/Neonwake/issues/88). Passthrough NGG as a host
vertex shader stays in [#8](https://github.com/wololo-wololo/Neonwake/issues/8).

## Scope and sources

The target is GFX10.3 (RDNA2) NGG. That the guest GPU follows the GFX10.3 layout is an
**inference**: the prologue fields observed in #8 part 4, §18.5 (merged_wave_info bits
7:0, 15:8 and 27:24, and M0 = vertices | primitives << 12) match the Mesa layout below
exactly. Each item is checked against authored fixtures before it is relied on.

Only public sources are used. All line numbers refer to these pinned versions:

| Tag | Source | Commit |
|---|---|---|
| `M` | Mesa `mesa-25.2.0` (gitlab.freedesktop.org/mesa/mesa) | `0b97dcdd9424fce130054e1972a610b765644003` |
| `L` | LLVM `llvmorg-20.1.0` (github.com/llvm/llvm-project) | `24a30daaa559829ad079f2ff7f73eb4e18095f88` |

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

Mesa takes the GS_ALLOC_REQ counts from `gs_tg_info` (`ngg:1581-1590`).
#8 §18.5 reports that the title's passthrough prologue takes them from fields at
`merged_wave_info`'s bit positions. That is only equal to the subgroup totals when the
subgroup has one wave [inference].

- **Decision:** the host synthesises s2 and s3 consistently for every wave. The
  translator identifies the count source by register number (s2 or s3), not by name.
  If GS_ALLOC_REQ's M0 is derived from s3, the host forms single-wave subgroups for
  that program.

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

- Mesa reads v5 as `vertex_id_zero_base` and adds the base vertex from an SGPR
  (`args:385-389`). Whether the guest's vertex id already includes the base is
  **unknown**; it comes from #19's draw decode, never from a guess.
- A program reading instance id needs `ES_VGPR_COMP_CNT = 3` (`si_state:663-669`).
- Field locations: `SPI_SHADER_PGM_RSRC1_GS` (`0x00B228`), `GS_VGPR_COMP_CNT` bits [30:29];
  `SPI_SHADER_PGM_RSRC2_GS` (`0x00B22C`), `ES_VGPR_COMP_CNT` [17:16], `LDS_SIZE` [26:19],
  `USER_SGPR` [5:1] (`regs`).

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
| Bound | ≤ launched threads: one thread exports at most one vertex and one primitive | `M:src/amd/common/ac_shader_util.c:894-902` |

Some workarounds and features do not apply to GFX10.3:

- **Navi1x (GFX10.1):** all waves must be launched before the message, so ACO emits
  `s_barrier` first (`M:src/amd/compiler/instruction_selection/aco_select_nir.cpp:1292-1297`).
- **GFX10:** a subgroup with no output must still export one degenerate primitive
  (`prerast:806-845`; `ac_gpu_info.c:1274`).
- **Navi23+:** passthrough may omit the message (`PRIMGEN_PASSTHRU_NO_MSG`, bit 26;
  `ac_gpu_info.c:1280`). The title's passthrough programs do send it (#8 §18.5).

**EXEC idiom pitfall.** `s_lshr_b64 exec, -1, 64 − n` uses only shift bits [5:0].
LLVM selects `srl x, (and y, 63)` to `S_LSHR_B64` without the mask
(`L:llvm/lib/Target/AMDGPU/AMDGPUInstructions.td:284-287` `csh_mask_64`;
`L:llvm/lib/Target/AMDGPU/SOPInstructions.td:783-785`).

- With n = 0 the shift is 64 & 63 = 0, and all lanes are enabled.
- Mesa avoids the problem by building the mask with `s_bfe_u64 -1, n << 16`. Its size
  field is 7 bits, so n = 0 and n = 64 are both exact
  (`M:src/amd/compiler/instruction_selection/aco_isel_helpers.cpp:603-641`).
- **Decision:** the translator gives `s_lshr_b64` the hardware semantics (mask the shift
  to 6 bits). It does not special-case the idiom. A program whose count can be 0
  therefore enables all lanes, as the hardware would, so the host's subgroup former must
  never launch a wave whose `merged_wave_info` count is 0 when the program uses this
  idiom.
  - No wave is launched beyond the subgroup's thread count, so per-wave counts are
    ≥ 1 for vertices.
  - The primitive count of the last wave can still be 0. The issue's proof obligation
    (1 ≤ n ≤ 64) is therefore checked per wave by the former, and a draw that cannot
    satisfy it is formed differently or rejected.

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
- Formats and count:
  - `SPI_SHADER_POS_FORMAT` (`0x02870C`): 4 bits per pos export;
  - `SPI_VS_OUT_CONFIG` (`0x0286C4`): `VS_EXPORT_COUNT` [5:1] = params − 1, `NO_PC_EXPORT` [7];
  - `PA_CL_VS_OUT_CNTL` (`0x02881C`): bit 21 `VS_OUT_MISC_VEC_ENA` (misc vector in pos1),
    bits 16–19 point size, edge flag, layer and viewport from it, bits 22–23 clip/cull
    vectors (`regs`; `M:src/amd/vulkan/radv_shader.c:1628-1635`).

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

Hard bounds from Mesa's sizing (`M:src/amd/common/ac_shader_util.c`):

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
    [inference]. When the program's `VGT_PRIMITIVEID_EN.NGG_DISABLE_PROVOK_REUSE = 1`,
    the former gives each primitive's provoking vertex its own slot.
- **Provoking vertex.** It is the first vertex of the `exp prim` order, or the last when
  `PROVOKING_VTX_LAST = 1`. Mesa reorders strip triangles so the provoking vertex stays
  correct (`ngg_gs:285-301`).
- **Primitive id.**
  - v2 holds the primitive id when `PRIMITIVEID_EN` is set and `GS_VGPR_COMP_CNT ≥ 2`
    (`si_state:1476-1480,1595`).
  - The id counts primitives in the draw. `DISABLE_RESET_ON_EOI` controls the reset
    across draws (`regs`; semantics beyond the name [inference]).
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
  `s_setpc_b64`/`s_swappc_b64` to a target that is constant for the draw (an immediate,
  or user SGPRs resolved from #19's decoded state) is translated as one program. The
  translator follows the target, keeps the live system SGPRs/VGPRs across the edge, and
  adds both code hashes to the cache key.
- A target that is only known at run time is rejected like #7's computed calls.
- The program-start register is whichever of `PGM_LO_ES`/`PGM_LO_GS` the NGG draw state
  uses. Mesa's choice is `PGM_LO_ES` [inference for the guest; confirm from #19 captures
  of register writes, aggregate only].

## 9. Host mapping consequences (VK_EXT_mesh_shader)

1. **One subgroup → one mesh workgroup.** Guest threads map with #8's Native/Paired
   lowering. Host local size = ⌈T / wave⌉ × wave lanes (Native) or half that (Paired).
   T ≤ 256 (§6), so the host needs at most 256 lanes Native or 128 invocations Paired.
2. **Synthesised inputs.** Per wave w of a subgroup with V vertices and P primitives:
   - s3 = `min(max(V−64w,0),64)` | `min(max(P−64w,0),64) << 8` | `w << 24` | `waves << 28`,
     with bits 23:16 = 0 [inference: unused by NGG];
   - s2 = `V << 12 | P << 22`; the ordered id is 0 [inference: used only by
     streamout/ordered append];
   - v0–v4 per §2.1, in the format `PRIMGEN_PASSTHRU_EN` selects; v5–v8 per §2.2.

   Uninitialised VGPRs (above `*_VGPR_COMP_CNT`) are given defined zeros.
3. **GS_ALLOC_REQ** lowers to a store of M0[10:0] and M0[22:12] to workgroup memory.
   - `s_sendmsg` is scalar. It runs whenever the wave reaches it, whatever EXEC holds
     [inference from the scalar model]. Under Paired, emit it once per guest wave.
   - A second request in one subgroup, counts above T, or vertices = 0 with
     primitives > 0 set a status bit, and the subgroup is culled. The guest hardware
     hangs or misbehaves there, so this is a diagnostic, not an emulation.
4. **`OpSetMeshOutputsEXT`.**
   - **Decision:** call it once at entry, in uniform control flow, with (T, T), instead
     of at the end with the requested counts.
   - Why: §3 bounds the request by T, and the call must precede every output write. An
     early call lets exports write their outputs in place, with no shared-memory
     buffering. Buffering at 256 vertices × (positions + parameters) would quickly
     exceed `maxMeshSharedMemorySize`.
   - Cost: up to T − P culled primitive slots per workgroup.
   - This refines #88's "single call after the final barrier"; the counts still live in
     workgroup memory.
5. **Primitive outputs.**
   - Each thread keeps its last `exp prim` value in a private variable.
   - Before the program ends, a workgroup barrier runs, then the thread that owns slot t
     writes it once:
     - indices from §4 (`PrimitiveTriangleIndicesEXT`, `…Line…` or `…Point…` by
       `OUTPRIM_TYPE`);
     - `CullPrimitiveEXT` = bit 31, OR t ≥ allocated P, OR no `exp prim` from that
       thread, OR any index ≥ allocated V.
   - Mesa clamps out-of-range indices instead (`ngg_ms:791-797`); culling them is the
     safer reading of undefined guest behaviour.
   - Culled slots get indices 0.
6. **Vertex outputs.** `exp pos0` → `Position`; misc vector → `PointSize`; params →
   per-vertex `Location` outputs, as in #8's passthrough path. They are written to
   vertex slot t by the owning invocation.
   - **Decision:** reject programs with `USE_VTX_RENDER_TARGET_INDX`,
     `USE_VTX_VIEWPORT_INDX` or `USE_VTX_EDGE_FLAG`. Mesh layer and viewport are
     per-primitive, and Vulkan has no edge flags. Each needs its own fixture before
     support.
7. **Topology.** Accept `OUTPRIM_TYPE` 0–2. Reject `RECTLIST` (3); mesh has no rectangle
   primitive.
   - **Decision:** reject `POLY_MODE ≠ 0` on this path. Edge flags cannot be honoured.
8. **Provoking vertex.**
   - **Decision:** when `PROVOKING_VTX_LAST = 1`, rotate each triangle's indices
     cyclically, (a,b,c) → (c,a,b), so the provoking vertex comes first. Cyclic rotation
     keeps the winding. Lines are swapped.
   - This avoids depending on VK_EXT_provoking_vertex for mesh pipelines.
9. **Subgroup formation** (host side).
   - The former reads the index buffer and chooses V ≤ min(`ES_VERTS_PER_SUBGRP`,
     `VERT_GRP_SIZE`, 256) and P ≤ min(`GS_PRIMS_PER_SUBGRP`, `PRIM_GRP_SIZE`).
   - It also meets the device's mesh output limits.
   - It may choose smaller subgroups (§7 decision). It never truncates silently.
10. **Cache key** adds: `PRIMGEN_PASSTHRU_EN`, `GS_FAST_LAUNCH`, both VGPR component
    counts, `OUTPRIM_TYPE`, `PROVOKING_VTX_LAST`, the provoking-reuse bit, the count
    source (s2 or s3), the split-program target hashes, and #88's lowering fields.

## 10. Remaining unknowns

- Whether the guest's vertex id VGPR includes the base vertex (§2.2). Resolve from #19's
  draw decode with an authored indexed draw.
- The guest's exact GE dedup and subgroup-break policy (§7). It is not needed if the
  inference holds, but a fixture should compare a program's output across two different
  formations.
- `merged_wave_info` [23:16] and `gs_tg_info` [11:0] contents under NGG. They are
  synthesised as 0. A program that reads them is reported.
- The exact behaviour of an export issued before GS_ALLOC_REQ, or of a second request.
  Both are treated as errors (§9.3), from Mesa's hang notes, not from a hardware
  document.
- RDNA2 ISA document citations for `s_lshr_b64` and the export formats. They are taken
  here from LLVM and Mesa; add the ISA section numbers when the PDF is reachable.
