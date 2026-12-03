# Developing Neonwake in Rust

Build toward playing the target title on Windows x86-64 PCs. Each contribution must
identify the [playability gate](PLAYABILITY.md) it enables or the demonstrated blocker
it resolves. Synthetic fixtures establish prerequisites; integrated gameplay evidence
is required for a playable claim. Keep the title unnamed in all shared artifacts.

The active tree is a new Cargo workspace. It does not build or link the historical
C++ runtime. The CLI reports status, replays synthetic fixtures through a CPU oracle
or the [canonical-memory Vulkan scheduler](GPU_SCHEDULING.md), runs host-authored
Vulkan checks, and inspects or compiles raw shader and PM4 snapshots. `nw-memory`
implements the [memory contract](MEMORY_CONTRACT.md)
on OS mappings from `nw-host`, and `nw-kernel` provides
[synthetic kernel services](KERNEL_CONTRACT.md). Shader compilation and the
[PM4 command decoder](GPU_COMMANDS.md) read guest memory through `nw-memory`;
Vulkan replay uses the same service. `nw-loader` validates and materializes
sectionless synthetic ELF64 images through the same memory service. `nw-exec`
executes audited, authored fixtures on Windows x64. Target-title execution and guest
graphics remain planned.

## Checked loader fixture tests

The [loader research and contract](GUEST_LOADING.md) defines the intentionally narrow
profile, bounds, permissions and remaining #17 gates. Run its authored fixtures with:

```powershell
cargo test -p nw-loader --locked
cargo test -p nw-loader --release --locked
```

Both memory backends are exercised. Tests cover exact initialization and zero fill,
alias identity, ordered staged publication, malformed input, bounded relocations,
cross-module imports, atomic process-image publication and bounded storage.
Loader tests execute no input bytes and need no dump. The separate
[execution boundary suite](EXECUTION_BOUNDARY.md) runs only authored fixtures in
disposable Windows workers, including intentionally fatal probes:

```powershell
cargo test -p nw-exec --locked
cargo test -p nw-exec --release --locked
```

The test supervisor enforces deadlines and reaps workers. Do not run its fatal or
hang worker modes manually. There is no game-launch command. Use command tools only
for any future game launch, input and shutdown.

## Build the bootstrap

Install rustup and the platform linker. On Windows x64, install Visual Studio Build
Tools with the C++ workload and Windows SDK (needed by the Rust MSVC target, not a
C++ emulator). On Linux x64, install a C linker/toolchain. The repository pins Rust
1.98.1, the toolchain already available during the reset; this is not a claim that it
is the latest release. Do not silently track `stable` in CI.

```powershell
git clone https://github.com/wololo-wololo/Neonwake.git
cd Neonwake
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo run --locked -p neonwake -- --status
cargo run --locked -p neonwake -- replay fixtures/synthetic/compute-alias.nwfix
```

See [replay fixtures](REPLAY_FIXTURES.md) for the fixture format, report and exit codes.

`neonwake vulkan-info` lists each Vulkan device's features, limits, subgroup properties,
selected formats and, under `mesh`, its `VK_EXT_mesh_shader` features and limits (or
`null` without the extension) as JSON. It creates no logical device and runs no GPU
work. Exit code 0 means at least one device meets the proposed base profile. Exit code
3 means none does, or Vulkan is unavailable. Neither result is evidence of title
compatibility.

`neonwake vulkan-check` runs four host-authored checks on every supported device and
compares every output byte with values worked out on the CPU:

- `buffer-round-trip` copies 64 KiB from host memory to device-local memory and back.
- `compute-sentinel` also transforms each word with a compute shader.
- `offscreen-triangle` draws to a 64x64 image. No pixel center is on an edge, so every
  pixel has one correct value.
- `offscreen-mesh` draws the same image with one mesh workgroup (see
  [mesh shaders](#mesh-shaders)). Its first triangle is culled and must leave no pixel.

These checks test the backend, not guest shader translation. The command needs the
Khronos validation layer, for example from the Vulkan SDK. It requests core and
synchronization validation, including tracking of shader accesses.

Layer settings files and environment variables can override that request. Before any
check, the command therefore records three probes on each supported device, which are
never submitted. Each has one known hazard: copy to copy, copy to shader, or shader to
copy. Validation must report that hazard, or no checks run and the result is untested.
If the hazard is reported, any other message is left for the real checks, so a bug is
reported as a failure. If a device returns an error during a probe, or a core
validation error (an ID starting with `VUID-`) is reported without the hazard, the run
stops, and that probe is listed as a failure for that device. In the second case,
`setup_error` can still say `ValidationUnavailable`, so check the listed failure first. The
GPU tests also require that each probe reports nothing else. The probes prove that synchronization validation detects these hazards.
They do not prove that every core check is on, or that no other message is filtered.
Shader tracking is a heuristic that can miss accesses or report false positives. Remove
any layer overrides before acceptance runs.

| Exit code | Meaning |
| --- | --- |
| 0 | The probes passed, and every check on every tested device returned the exact bytes with no validation warnings or errors, including during teardown |
| 1 | A check failed, or a probe failed as described above, on a tested device, even if the run stopped early |
| 3 | Untested: there were no such failures, but validation was not proven, setup failed, the device list changed or no device was tested |

A device is tested if it meets the base profile. For `vulkan-present`, it must also
support `VK_EXT_swapchain_maintenance1` with its feature enabled. That capability is
checked before any object is created, so a device without it is reported as `untested`
with `UnsupportedPresentation`, unless validation reported a message. It is never a
pass. On a hybrid laptop, for example, the integrated GPU may lack it while the
discrete GPU presents. In the same way, `offscreen-mesh` is `untested` with
`UnsupportedMesh(...)`, naming the failing constraint, on a device the mesh gate
rejects.

### Mesh shaders

Guest NGG programs that use LDS and barriers (issue #88) will run as Vulkan mesh
shaders. `nw_vulkan::mesh` holds the device side:

- The profile (`Details::mesh`) records `meshShader`, `taskShader` and every
  `VkPhysicalDeviceMeshShaderPropertiesEXT` limit, queried only when the device has
  `VK_EXT_mesh_shader`. The features list adds `computeFullSubgroups`, `meshShader` and
  `taskShader`; subgroup sizes, stages and operations and `shaderMaximalReconvergence`
  were already recorded.
- `mesh::check(profile, requirements)` returns `Ok` or the first failing constraint as
  a `mesh::Rejection`, whose text names it, such as
  `maxMeshOutputVertices 128 < required 256`. In order: Vulkan 1.3,
  `VK_EXT_mesh_shader`, `meshShader`, `maxMeshWorkGroupSize[0..3]`,
  `maxMeshWorkGroupInvocations`, `maxMeshOutputVertices`, `maxMeshOutputPrimitives`,
  `maxMeshOutputComponents`, `maxMeshSharedMemorySize`,
  `maxMeshPayloadAndSharedMemorySize`, `shaderZeroInitializeWorkgroupMemory` when the
  module zero-initializes workgroup memory (lowered guest LDS does, like the compute
  path), `maxMeshOutputMemorySize`,
  `maxMeshPayloadAndOutputMemorySize`; with a required subgroup size,
  `subgroupSizeControl`, `MESH` in `requiredSubgroupSizeStages`, a power of two in the
  device's range and `maxComputeWorkgroupSubgroups` (which Vulkan also applies to mesh
  stages); with full subgroups, `computeFullSubgroups` and an X size that is a multiple
  of the required subgroup size, or of `maxSubgroupSize` without one; with subgroup
  operations, `MESH` in the supported stages and every operation; then
  `shaderMaximalReconvergence`. Output memory pads the vertex and primitive counts to
  the device's granularities, then multiplies by the caller's per-element bytes. The
  check reads only the profile, in O(1). Without a required size it uses
  `maxSubgroupSize`, because SPIR-V 1.6 modules may run with a varying subgroup size,
  and a multiple of the maximum is also one of the default size.
- `maxMeshWorkGroupCount` and `maxMeshWorkGroupTotalCount` limit the workgroups of one
  draw, not a pipeline, so the gate does not check them. The draw path must split
  draws that exceed them.
- On the RTX 4070 Ti SUPER, the Paired shape at subgroup size 32 (128 invocations, 256 vertices
  and primitives) has 32768 output bytes, or 128 bytes per vertex and primitive pair.
  `CullPrimitiveEXT` takes 16 of them, which leaves 112 per vertex: `Position` and six
  params. More exports need a smaller guest subgroup.
- `meshShader`, `computeFullSubgroups` and, when requested,
  `shaderZeroInitializeWorkgroupMemory` are enabled at device creation only when a
  caller asks, after the gate accepted the device; other checks never enable them.
  Mesh pipelines have mesh and fragment stages, no vertex input or input assembly, and
  dynamic rendering; the mesh stage can require a subgroup size and full subgroups.

`offscreen-mesh` uses `shaders/mesh.mesh`: 32 invocations exchange the vertices and the
output counts through workgroup memory behind a barrier, call `SetMeshOutputsEXT` once
from uniform control flow (6 vertices and 2 triangles, fewer than the launched
invocations), and write triangle indices and `CullPrimitiveEXT` on the first
triangle. The visible triangle is last, so output counts that drop a primitive fail.
A subgroup ballot moves the vertices off the target unless every subgroup is full. The pipeline requires subgroup size 32 (or the device maximum if lower), full
subgroups and maximal reconvergence. A unit test parses the committed SPIR-V for one
barrier before one `OpSetMeshOutputsEXT`, two workgroup variables, the cull built-in,
maximal reconvergence and the counts the gate is given. The shader is compiled with
`--target-spv=spv1.4` added to the usual command, so its workgroup size is a literal
`LocalSize`; the SPIR-V 1.6 default emits `LocalSizeId`, which needs `maintenance4`.

Hardware run, 2026-12-03: Windows 11 x64, NVIDIA GeForce RTX 4070 Ti SUPER (vendor `0x10de`,
device `0x2705`), driver 621.24 (raw `2605056000`), Vulkan API 1.4.357, Khronos
validation from Vulkan SDK 1.4.363.0 with `VK_LOADER_LAYERS_DISABLE=~implicit~`.
`offscreen-mesh` passed with zero validation messages, as did the other checks and
probes. Recorded mesh limits: `maxMeshWorkGroupInvocations` 128,
`maxMeshWorkGroupSize` [128, 128, 128], `maxMeshOutputVertices` 256,
`maxMeshOutputPrimitives` 256, `maxMeshOutputComponents` 128,
`maxMeshSharedMemorySize` 28672, `maxMeshPayloadAndSharedMemorySize` 28672,
`maxMeshOutputMemorySize` 32768, `maxMeshPayloadAndOutputMemorySize` 48128,
`maxMeshOutputLayers` 2048, output granularity 32 vertices and 32 primitives,
`maxPreferredMeshWorkGroupInvocations` 32, `maxMeshWorkGroupTotalCount` 4194304,
`maxMeshWorkGroupCount` [4194304, 65535, 65535], `prefersLocalInvocationVertexOutput`
and `prefersLocalInvocationPrimitiveOutput` false, `prefersCompactVertexOutput` false,
`prefersCompactPrimitiveOutput` true; `taskShader` supported; subgroup size 32 only, with
every stage, `MESH` included, in the supported and required-size stages. The same run
reported an AMD device without `VK_EXT_mesh_shader` as `untested` with
`UnsupportedMesh(Extension("VK_EXT_mesh_shader"))`, and its other checks passed.

Not tested on hardware: a device whose subgroups can be partial (the RTX 4070 Ti SUPER runs 32
invocations as one full subgroup either way, so dropping the full-subgroups flag is not
caught there), dropping the required subgroup size (the device's minimum and maximum
are both 32, so the size is 32 either way), a race on the workgroup memory (one
subgroup on this device), task
shaders, and guest NGG programs, which have no lowering yet.

**Failure paths.** After proving that validation is on, the GPU tests make the first
memory allocation, the submission or the fence wait of the copy check fail with an
injected result, on each supported device. Each test checks that the error is reported.

- After an allocation failure, the objects are destroyed, and validation reports
  nothing, including at teardown.
- After a failed submission or wait, including device loss and a timeout, the objects
  are leaked (see below), and the tests check that directly.

The tests do not cover later allocations, the compute and triangle checks, or real
allocation failure, timeouts and device loss, so the driver's own behavior in those
cases is untested.

The device list is saved at the start. Every probe and check confirms the number of
devices and the identity of the one it uses, including its UUID. The UUID is never
reported or shown in debug output, because it can identify a machine. A device can still change after it was
last checked.

The JSON always includes completed check results and probe failures, and `setup_error` if the run stopped early.
If validation reports anything before the commands are submitted, they never are. If
completion can't be confirmed, the GPU objects are deliberately leaked rather than
destroyed while possibly in use.

### Presentation

`neonwake vulkan-present` checks windowed presentation on Windows. After proving that
validation works, as `vulkan-check` does, it opens a window for each supported device and:

1. shows the window, then presents three frames;
2. resizes the window and presents three more, which must replace the swapchain;
3. minimizes it and tries three frames, which must be skipped rather than presented;
4. restores it and presents three more.

Each presented frame clears the swapchain image to its own color, in a 32-bit UNORM
format, and copies it back. Every pixel must match. Any validation message fails the
check, and work is never submitted after one. Clipping is disabled so obscured
pixels remain defined for the full-image comparison. The check requires
`VK_EXT_swapchain_maintenance1` and its instance dependencies, and waits for an
explicit present fence after every request. Finalization destroys the retired
swapchain, surface and window, then performs fallible device finalization before
returning success. If completion is unknown, dependent resources are leaked
with everything else, and the window stays on screen, not responding, until the process
exits. The exit codes and JSON are the same as for `vulkan-check`. On
other platforms it prints a message and exits 3, untested, with no JSON.

The window ignores the close button, so it stays alive while its surface exists. A
device missing the explicit present-fence capability is untested. Other failures
on a supported device, including finalization failures, fail the check. Validation
messages always remain failures. Unsupported surface support is rejected before
querying its formats. The window pump preserves thread quit requests. The bounded
scenario uses O(p) time and memory per image for p pixels and O(1) additional
retirement state; it does not measure display timing or pacing. See [integration evidence](INTEGRATION_COHERENCE.md).

The window appears on the desktop while the check runs. FIFO presentation is used, so
frames wait for the display. This tests the swapchain lifecycle with host-authored
clears, not guest rendering or frame pacing.

The GPU tests are ignored by default, so a normal `cargo test` run, including in CI,
does not cover them. They run the full command logic and each probe. To run them:

```powershell
cargo test -p nw-vulkan --locked -- --include-ignored --test-threads=1
```

The [host memory import](HOST_MEMORY_IMPORT.md) measurement is one of them.
Run it in release, with `--nocapture`, to print its table.

These include the guest compute tests, which run lowered guest programs on each
device. Validating the lowered modules needs `spirv-val` on `PATH` or in the Vulkan
SDK, and is also ignored by default:

```powershell
cargo test -p nw-shader --locked --test spirv -- --include-ignored
```

### Pipeline cache

Every device the backend creates owns one `VkPipelineCache`, created with
`VK_PIPELINE_CACHE_CREATE_EXTERNALLY_SYNCHRONIZED_BIT` and used only through
`&mut Gpu`. It is destroyed after every pipeline and before the device.
The device's owner can save it and load it from a trusted local file protected
from untrusted writers. Vulkan requires the exact bytes produced by
`vkGetPipelineCacheData`, so loading and measuring from a file require the
caller to guarantee payload provenance. The file holds
the driver's blob behind a header with a format version, the device's vendor ID, device ID,
driver version and `pipelineCacheUUID`, the blob's length and a 64-bit FNV-1a
checksum for detecting accidental changes. A trusted blob is merged into the cache only if all of these match and the
driver's own `VkPipelineCacheHeaderVersionOne` names the same device. Anything
else is refused with a `Rejected` reason, never reaches the driver, and is
replaced by the next save. Saves write a new file and rename it over the old one.
On Unix an error syncing the directory means the replacement was published
and its durability could not be confirmed. Loading and saving are linear in
the file size, which is capped at 256 MiB including the wrapper header.
`measure_pipeline_cache` creates six authored pipelines cold, saves the cache, then
creates them again on a new device through the loaded cache. Its GPU test
reports the driver's optional creation feedback, verifies the file
round trip, proves validation is active, and requires clean creation and
teardown. A driver's own shader cache can make the cold pass fast
too, so cold numbers are only cold the first time an executable runs.

### Binding-model measurement

The binding-model measurement (#111, see [GPU scheduling](GPU_SCHEDULING.md)) is
an ignored test that prints its timings; run it in release:

```powershell
$env:VK_LAYER_PATH = Join-Path $env:VULKAN_SDK "Bin"
$env:VK_LOADER_LAYERS_DISABLE = "~implicit~"
cargo test -p nw-vulkan --release --locked --lib binding::measure -- --include-ignored --nocapture --test-threads=1
```

Compiled shaders are committed next to their GLSL source, so building does not need
shader tools. After editing a shader, rebuild and validate it, then commit both files.
The current ones were built with `glslc` from Vulkan SDK 1.4.363.0 (shaderc v2026.4).
CI does not check that the two match. In `crates/nw-vulkan/shaders`, run this for each
shader:

```powershell
glslc --target-env=vulkan1.3 -O -o sentinel.comp.spv sentinel.comp
spirv-val --target-env vulkan1.3 sentinel.comp.spv
```

The binding benchmark uses both the ordinary `binding.comp` and
`bindless.comp` binaries and their push-constant variants. Rebuild the latter
with `glslc --target-env=vulkan1.3 -O -DPUSH_USER=1 -o binding-push.comp.spv binding.comp`
and the equivalent command for `bindless`, then validate both binaries. The
benchmark shaders were rebuilt with shaderc v2026.4 from Vulkan SDK 1.4.363.1.

These commands apply once the Rust reset is in the checked-out revision. External
dependencies and their licences are listed in [dependencies](DEPENDENCIES.md). Commit `Cargo.lock`; add exact dependency
versions and their license/provenance records with each implementation PR. Crate names
in the design are boundaries, not instructions to create empty packages in advance.

CPU tests, SPIR-V validation, actual GPU tests and guest execution must be reported
separately. A successful CLI build establishes none of the last three. Add focused
tests alongside real implementations. Shared reports include commit, tool versions,
GPU/driver when relevant, commands, pass/fail/skip counts and supported feature profile.
Private captures belong under ignored `local/` or `captures/`, never in CI artifacts.

## Inspect raw code and command snapshots

```powershell
cargo run --locked -p neonwake -- inspect-shader local/synthetic-shader.bin
cargo run --locked -p neonwake -- inspect-pm4 local/synthetic-commands.bin
```

Both commands accept raw little-endian dwords, with a 1 MiB input limit. They print
counts and bounded failure offsets, never paths or file contents. Shader inspection
is a linear walk of named instructions, not control-flow validation, translation or
execution. PM4 inspection checks framing only; unknown opcodes and custom NOPs remain
visible to library consumers and are not approved for execution. The library's
[command decoder](GPU_COMMANDS.md) is the strict path: it rejects every packet outside
its subset. Neither command
accepts an ELF/SELF container. Keep private captures under ignored `local/`.

The [RPS5E reuse review](RPS5E_REUSE.md) records the source revision, modifications,
tests and later integration gates for these components.

## Compile a synthetic shader

```powershell
cargo run --locked -p neonwake -- compile-shader local/synthetic-shader.bin
```

This compiles to verified SSA under an explicit compute/wave32/no-user-SGPR profile
at code base `0x1000`, with strict MODE handling. The input limit is 64 KiB, with
at most 1,024 control-flow instructions. Real shaders require their actual launch
metadata through the library API. It does not emit SPIR-V or execute on the GPU.
See [shader integration](SHADER_COMPILER.md) for snapshot and descriptor contracts.

## Recover the historical reference

The complete imported tree is retained at
`c4b95202ba1e07071efaee85168bcecb76af253f`, whose upstream baseline is
`86a5da13e483b4f7dd506f7a8332dc714fe66dca`. `UPSTREAM_BASELINE.json` describes that
historical tree, not dependencies of the Rust workspace. No history is rewritten.

Inspect a file without changing the active tree:

```powershell
git show c4b95202ba1e07071efaee85168bcecb76af253f:src/graphics/guest_gpu/graphicsRun.h
```

For a runnable comparison, make a separate clone and check out that revision, then
initialize its submodules and follow its own development guide. Keep reference builds
outside the Rust workspace. The old baseline CI run is historical evidence only;
neither its success nor failure validates the Rust runtime.

Do not treat the old renderer as a correctness oracle. Compare independent synthetic
expectations first, historical results second, and console evidence where available.
Ported code or tests retain applicable notices; a fresh tree is not a clean-room claim.
