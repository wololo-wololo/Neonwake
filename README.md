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
[shader compiler](docs/SHADER_COMPILER.md) turns supported RDNA code into verified SSA,
but not SPIR-V, and a PM4 reader splits streams into packets without running them. It
can also list Vulkan device capabilities and run validated copy, compute and offscreen
triangle checks. It cannot load or execute a guest program or render a guest frame. Rust graphics,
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
- [Live implementation plan](https://github.com/wololo-wololo/Neonwake/issues/1).

```powershell
cargo run --locked -p neonwake -- --status
```

Use the pinned toolchain in `rust-toolchain.toml`. Windows executable builds also need
the MSVC linker and Windows SDK. [Dependencies](docs/DEPENDENCIES.md) are pinned, and
building does not require a Vulkan SDK; later GPU stages will add their own prerequisites.

## Contributing

Make focused changes with a linked issue, tested revision, commands and evidence.
Keep unsupported behavior explicit. Skipped draws, placeholder memory, disabled
required RT, and missing writes cannot count as success. Document workarounds and
their removal conditions. AI-assisted contributions are welcome; contributors remain
responsible for understanding, reviewing and testing their work.

## License and credits

Neonwake retains [GPL-2.0-only](LICENSE). Starting new source does not relicense its
history. Preserve applicable notices for any reused code and review dependency
licenses before adding them. Historical provenance is recorded in
[UPSTREAM_BASELINE.json](UPSTREAM_BASELINE.json) and [LICENSES](LICENSES).

- [KytyPS5](https://github.com/KytyPS5/KytyPS5) and
  [Kyty](https://github.com/InoriRus/Kyty): historical implementation references. Parts of
  the imported resource tracking, materialization and provenance tests also correspond
  to KytyPS5 (GPL-2.0-only, Copyright the KytyPS5 contributors). KytyPS5 is based on
  Kyty (MIT, Copyright (c) 2021 InoriRus), whose notice is [kept here](LICENSES/Kyty-MIT.txt).
- [AnyPS5](https://github.com/boykopovar/AnyPS5) (GPL-2.0-only, Copyright the AnyPS5
  contributors): parts of the imported control-flow, float and resource code and tests
  correspond to it.
- [Vicky-Blue](https://github.com/wololo-wololo/VIcky-Blue): inspiration for the single-title scope.
- [shadPS4](https://github.com/shadps4-emu/shadPS4): related public research reference.
- [RPS5E](https://github.com/keklick1337/rps5e): adapted RDNA compiler, resource planning, synthetic interpreter and PM4
  definitions, credited in [RPS5E_PROVENANCE.json](RPS5E_PROVENANCE.json) and
  [the reuse review](docs/RPS5E_REUSE.md). The earlier source of much of this code is
  unknown. The record lists each match we found, and how sure we are.

Neonwake is not affiliated with Sony Interactive Entertainment or a game's publisher
or developer. It distributes no games or copyrighted system software.
