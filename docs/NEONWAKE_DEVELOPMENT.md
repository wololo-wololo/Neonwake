# Developing Neonwake in Rust

Build toward playing the target title on Windows x86-64 PCs. Each contribution must
identify the [playability gate](PLAYABILITY.md) it enables or the demonstrated blocker
it resolves. Synthetic fixtures establish prerequisites; integrated gameplay evidence
is required for a playable claim. Keep the title unnamed in all shared artifacts.

The active tree is a new Cargo workspace. It does not build or link the historical
C++ runtime. The CLI reports bootstrap status and inspects raw shader/PM4 snapshots.
The standalone `nw-memory` crate
implements the [CPU memory contract](MEMORY_CONTRACT.md); live guest execution and
graphics remain planned.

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
```

These commands apply once the Rust reset is in the checked-out revision. The initial
workspace has no external dependencies. Commit `Cargo.lock`; add exact dependency
versions and their license/provenance records with each implementation PR. Crate names
in the design are boundaries, not instructions to create empty packages in advance.

CPU tests, SPIR-V validation, actual GPU tests and guest execution must be reported
separately. A successful CLI build establishes none of the last three. Add focused
tests alongside real implementations. Shared reports include commit, tool versions,
GPU/driver when relevant, commands, pass/fail/skip counts and supported feature profile.
Private captures belong under ignored `local/` or `captures/`, never in CI artifacts.

## Inspect raw code and command snapshots

```powershell
cargo run --locked -p neonwake -- --inspect-shader local/synthetic-shader.bin
cargo run --locked -p neonwake -- --inspect-pm4 local/synthetic-commands.bin
```

Both commands accept raw little-endian dwords, with a 1 MiB input limit. They print
counts and bounded failure offsets, never paths or file contents. Shader inspection
is a linear walk of named instructions, not control-flow validation, translation or
execution. PM4 inspection checks framing only; unknown opcodes and custom NOPs remain
visible to library consumers and are not approved for execution. Neither command
accepts an ELF/SELF container. Keep private captures under ignored `local/`.

The [RPS5E reuse review](RPS5E_REUSE.md) records the source revision, modifications,
tests and later integration gates for these components.

## Compile a synthetic shader

```powershell
cargo run --locked -p neonwake -- --compile-shader local/synthetic-shader.bin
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
