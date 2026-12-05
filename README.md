# Neonwake

Neonwake's primary goal is to make **the target title playable on Windows x86-64
PCs** through a Rust-based PlayStation 5 translation layer. Every milestone serves
that single-title goal. See the [playability contract](docs/PLAYABILITY.md) for the
required gameplay, save/load, progression, fidelity and performance evidence.

Neonwake is a single-title PlayStation 5 translation-layer project being built afresh
in **Rust**, including its runtime, guest GPU command processor, shader translator,
memory model, and Vulkan graphics backend. General-purpose compatibility is outside
the project's scope.

The selected graphics approach is direct Vulkan through `ash`, with explicit guest
memory ownership and replay-driven development. This is a new implementation, not a
Rust wrapper around KytyPS5's renderer.

> [!IMPORTANT]
> Keep the target title unnamed in code, commits, issues, logs and screenshots.
> Use "the target title" and remove identifying paths and details from shared reports.
> Never attach game files, proprietary captures, firmware or keys.

## Current status

**Stage: Rust bootstrap and architecture.** The workspace currently contains a small
status CLI, a CPU-only [synthetic replay harness](docs/REPLAY_FIXTURES.md), a
host-backed [memory service](docs/MEMORY_CONTRACT.md) and
[synthetic kernel services](docs/KERNEL_CONTRACT.md). A
[shader compiler](docs/SHADER_COMPILER.md) turns supported RDNA code into verified SSA
and lowers an integer compute subset to SPIR-V that runs on Vulkan in checks. A
[PM4 decoder](docs/GPU_COMMANDS.md) follows a submission's indirect buffers through
guest memory and turns a bounded packet subset into ordered commands, without running
them. It can also list Vulkan device capabilities and run validated copy, compute and
offscreen triangle checks. A [checked fixture loader](docs/GUEST_LOADING.md)
materializes a narrow, self-authored ELF64 profile into canonical memory, including
bounded relocations and
imports between explicitly supplied modules. An [audited Windows x64 executor](docs/EXECUTION_BOUNDARY.md)
runs self-authored fixtures with ABI, callback, TLS and fault checks. It cannot load
the target title or render a guest frame. Rust graphics,
title boot, fidelity, performance and hardware requirements remain unverified.

The previous C++ import is preserved in Git history at
[`c4b95202ba1e07071efaee85168bcecb76af253f`](https://github.com/wololo-wololo/Neonwake/commit/c4b95202ba1e07071efaee85168bcecb76af253f).
Its source and build system have been removed from the active tree. KytyPS5 supplies
historical research and regression ideas; it is not linked into the new runtime.

## Start here

- [Research and architecture](docs/RUST_ARCHITECTURE.md): decisions, source evidence,
  memory/shader/RT contracts, alternatives and unresolved feasibility questions.
- [Roadmap](docs/ROADMAP.md): implementation order and measurable gates.
- [Playability contract](docs/PLAYABILITY.md): the project's completion criteria.
- [Issue reevaluation](docs/ISSUE_REEVALUATION.md): disposition of every earlier issue.
- [Development guide](docs/NEONWAKE_DEVELOPMENT.md): bootstrap commands and reference recovery.
- [RPS5E review and reuse](docs/RPS5E_REUSE.md): imported shader compiler and PM4 components,
  provenance, limitations and the next reusable subsystems.
- [Shader compiler integration](docs/SHADER_COMPILER.md): memory boundaries, tests and next gates.
- [Guest NGG contract](docs/NGG_CONTRACT.md): sourced NGG launch inputs, exports, limits
  and the decisions for the mesh-shader lowering.
- [Guest loading research and tests](docs/GUEST_LOADING.md): checked ELF fixtures,
  unified-memory integration and the remaining Windows execution gates.
- [Module container inspection](docs/MODULE_CONTAINERS.md): bounded non-executing
  inspection, plaintext provenance and explicitly unsupported payload profiles.
- [Live implementation plan](https://github.com/wololo-wololo/Neonwake/issues/1).

```powershell
cargo run --locked -p neonwake -- --status
```

Use the pinned toolchain in `rust-toolchain.toml`. Windows executable builds also need
the MSVC linker and Windows SDK. [Dependencies](docs/DEPENDENCIES.md) are pinned, and
building does not require a Vulkan SDK; later GPU stages will add their own prerequisites.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before you start. In short: never name a
real game or add game or console files, keep licences and credits, get an
independent Big O review, prove that refactors still work, and run the CI checks.
AI-assisted contributions are welcome, and the same rules apply.

## License and credits

Neonwake retains [GPL-2.0-only](LICENSE). Starting new source does not relicense its
history. Preserve applicable notices for any reused code and review dependency
licenses before adding them. Historical provenance is recorded in
[UPSTREAM_BASELINE.json](UPSTREAM_BASELINE.json) and [LICENSES](LICENSES).

- [KytyPS5](https://github.com/KytyPS5/KytyPS5) (GPL-2.0-only, Copyright the KytyPS5
  contributors) and [Kyty](https://github.com/InoriRus/Kyty)
  ([MIT](LICENSES/Kyty-MIT.txt), Copyright (c) 2021 InoriRus), which it is based on:
  historical implementation references and references for the [native Rust startup design](docs/NATIVE_STARTUP.md). Parts of the shader compiler imported through
  RPS5E closely match KytyPS5.
- [AnyPS5](https://github.com/boykopovar/AnyPS5) (GPL-2.0-only, Copyright the AnyPS5
  contributors): parts of the shader compiler imported through RPS5E closely match it.
- [Vicky-Blue](https://github.com/wololo-wololo/VIcky-Blue): inspiration for the single-title scope.
- [shadPS4](https://github.com/shadps4-emu/shadPS4): related public research reference.
- [RPS5E](https://github.com/keklick1337/rps5e) (GPL-2.0-only, Copyright (C) 2026
  Vladislav Tislenko aka keklick1337): RDNA compiler, resource planning, synthetic
  interpreter and PM4 definitions. See [the reuse review](docs/RPS5E_REUSE.md). Other earlier sources may be unknown.

Neonwake is not affiliated with Sony Interactive Entertainment or a game's publisher
or developer. It distributes no games or copyrighted system software.
