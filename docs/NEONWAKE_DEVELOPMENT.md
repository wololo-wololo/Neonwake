# Developing Neonwake

Neonwake starts from KytyPS5 commit
`86a5da13e483b4f7dd506f7a8332dc714fe66dca` (30 November 2026). The import joins
Neonwake's original history and the full ancestry of that revision. Emulator source,
tests, CMake files, vendored libraries and submodule pins are unchanged at import.
Neonwake's README, development tooling and issue form describe this project's scope.

The target title has no source-code port available to this project. Changes belong in
the compatibility runtime. Follow the unnamed-title and sanitized-report policy in
the [README](../README.md).

## Clone and start a task

```powershell
git clone --recurse-submodules https://github.com/wololo-wololo/Neonwake.git
cd Neonwake
git switch -c work/memory-first-access
```

For an existing checkout, run `git pull --ff-only` on main and then
`git submodule update --init --recursive`. Do not use `git submodule update --remote`:
that follows dependency branches rather than the committed revisions.

Keep one task per branch and open a PR against Neonwake's main branch. Link its issue,
record the tested commit, and attach sanitized test results. Contributors without push
access can fork Neonwake and submit a PR from their fork. Repository access is managed
separately from this source import.

## Windows x64 prerequisites

These requirements come from the pinned upstream README and workflow, not a successful
local build of this import:

- Git, Python 3, CMake 3.22.1 or newer, and Ninja.
- Visual Studio 2022 / Build Tools 2022 with Desktop development with C++, a Windows SDK,
  and C++ Clang tools for Windows. Use `clang-cl`, not `cl.exe`.
- `glslangValidator` or `glslang` on PATH. An installed Vulkan SDK may provide it;
  the upstream CI installs `glslang[tools,opt]:x64-windows` using vcpkg.
- For the launcher: Qt 6 for MSVC 2022 x64 with Concurrent, Network and Widgets.
  The imported CI selects Qt 6.10.3. Pass your installation prefix to the script below.
- For GPU execution: a Vulkan 1.3-capable GPU and driver. RT and individual GPU tests
  have additional feature requirements; a skipped test is not a pass.

Open the **x64 Native Tools Command Prompt for VS 2022**, then start PowerShell from
that prompt, or use an equivalent x64 Developer PowerShell. Ensure `clang-cl` is on
PATH (the VS LLVM x64 bin directory or an installed compatible LLVM toolchain).

```powershell
# Verify the environment without configuring or compiling.
.\scripts\build-windows.ps1 -QtPrefix 'C:\Qt\6.10.3\msvc2022_64' -CheckOnly

# Build the launcher, emulator and issue #2 test executables; run five CPU tests.
.\scripts\build-windows.ps1 -QtPrefix 'C:\Qt\6.10.3\msvc2022_64'

# Alternatively, build the emulator/tests without the Qt launcher.
.\scripts\build-windows.ps1 -WithoutLauncher
```

The helper validates prerequisites and submodule state, configures Release with fork
provenance and BUILD_TESTING enabled, builds explicitly named targets, then runs the
five CPU tests below. It does not install system dependencies or run any game. It
records versions and the checkout revision under the ignored build directory. CMake
also fetches pinned upstream dependencies and font resources, so initial configuration
requires network access. See `3rdparty/CMakeLists.txt` for these pins and hashes.

The default build directory is `_Build/neonwake-windows`. The launcher build can be
staged with:

```powershell
cmake --install _Build/neonwake-windows --prefix _Build/neonwake-windows/install
```

## Validation and reporting

The helper builds `memory_tracker_tests`, `page_manager_tests`,
`virtual_memory_allocation_tests`, `resource_tracking_tests`,
`resource_materialization_tests` and `shader_recompiler_compute_tests`.
CTest names for the five CPU tests omit the `_tests` suffix. The helper uses an
anchored selection and `--no-tests=error`, so accidentally selecting no tests fails.

GPU validation is explicit and must run on a suitable local GPU:

```powershell
.\_Build\neonwake-windows\shader_recompiler_compute_tests.exe --ray-tracing-only
.\_Build\neonwake-windows\shader_recompiler_compute_tests.exe --bvh-mirror-only
.\_Build\neonwake-windows\shader_recompiler_compute_tests.exe --scheduler-only
.\_Build\neonwake-windows\shader_recompiler_compute_tests.exe --image-overlap-only
.\_Build\neonwake-windows\shader_recompiler_compute_tests.exe --buffer-cache-gc-only
```

Record exact commands, configuration, commit, GPU/driver, pass/fail/skip counts and
sanitized logs. Inspect feature skips even when an executable returns success.
Hosted CI does not establish hardware RT coverage or target-title compatibility.
Keep game inputs and identifying captures private. A missing local game input means
the boot boundary is **not tested**, not a boot failure in the imported runtime.

The inherited build workflow covers Windows, Linux and macOS. Its fork metadata uses
the current repository; its release job is restricted to the upstream repository and
will not publish Neonwake releases. See the
[pinned upstream build guide](https://github.com/KytyPS5/KytyPS5/blob/86a5da13e483b4f7dd506f7a8332dc714fe66dca/README.md#building)
for other platforms. Future toolchain reproducibility work should pin and validate
hosted tool versions; upstream runner images and package resolution are not immutable.

## Provenance and current limits

`UPSTREAM_BASELINE.json` records the source commit and every direct submodule SHA.
Gitlinks remain the authoritative dependency pins; recursive initialization restores
their own nested pins. Existing copyright and license files remain in place. The
top-level GPL-2.0 text is the upstream copy.

The source import is one part of issue #2. It does not claim successful compilation,
passing runtime/GPU tests, a working target-title boot, or a second-contributor build.
Those outcomes must be recorded with evidence in the issue as they become available.
