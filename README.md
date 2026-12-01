# Neonwake

[![Status](https://img.shields.io/badge/status-project%20setup-orange.svg)](#current-status)
[![License](https://img.shields.io/badge/license-GPL--2.0-blue.svg)](LICENSE)

**Neonwake is a single-title PlayStation 5 translation-layer project.** Inspired by
[Vicky-Blue](https://github.com/wololo-wololo/VIcky-Blue), its goal is to get one specific
PlayStation 5 game running, with [KytyPS5](https://github.com/KytyPS5/KytyPS5) as the
intended technical foundation.

Work is driven by what the target title needs to boot, render, and run. General-purpose
game compatibility is outside the project's scope.

> [!IMPORTANT]
> **Keep the target title unnamed.** Refer to it as "the target title" in code, comments,
> commits, branches, pull requests, issues, logs, and screenshots. Do not include its name
> or series, and remove identifying paths and details before sharing diagnostics.

## What single-title means here

- **One title sets the priorities.** Changes should address a concrete problem that affects
  the target title.
- **Other games are outside the scope.** Compatibility with unrelated titles is not a
  development goal.
- **Title-specific workarounds are welcome.** Clearly document temporary patches, skipped
  operations, and debug switches, including their purpose and known limitations.
- **General improvements belong upstream.** Changes that benefit the wider emulator should
  also be considered for [KytyPS5](https://github.com/KytyPS5/KytyPS5).

## Current status

**Stage: repository setup.** This repository currently contains the project README and
license. Emulator source code, build scripts, tests, and release binaries have not yet
been added.

Neonwake does not yet have verified boot, rendering, performance, or platform results.
Progress reported by Vicky-Blue or KytyPS5 belongs to those projects and is not a Neonwake
compatibility claim.

## Development direction

- Establish the source baseline and a reproducible build.
- Record the target title's boot behavior and identify the first blocker.
- Improve rendering correctness, stability, and performance based on reproducible results.
- Track temporary workarounds separately from underlying fixes.

The intended foundation is KytyPS5's C++ translation layer and Vulkan renderer. Build and
run instructions will be added when Neonwake's source baseline is available. For the
existing projects, consult the [KytyPS5 documentation](https://github.com/KytyPS5/KytyPS5#building)
and [Vicky-Blue documentation](https://github.com/wololo-wololo/VIcky-Blue#building).

## Bugs and issues

Use [Neonwake issues](https://github.com/wololo-wololo/Neonwake/issues) to track work and
report problems affecting the target title. Include the tested commit, relevant hardware
and operating system, reproduction steps, and the expected and observed behavior.

Scrub logs and screenshots of the title's identity and private paths. Never attach game
files, dumps, firmware, or keys.

## Contributing

Keep each pull request focused on one problem. Explain why the target title needs the
change and provide evidence of the result, such as a sanitized log or a focused regression
test. Mark workarounds clearly and explain what would allow their removal.

AI-assisted contributions are welcome. Contributors remain responsible for understanding,
reviewing, and testing everything they submit.

## Project boundaries

Neonwake is not affiliated with Sony Interactive Entertainment, PlayStation, or any game's
publisher or developer. This repository does not distribute games or copyrighted system
software. Use only game files you have obtained legally.

## License and credits

Neonwake is licensed under the [GNU General Public License version 2](LICENSE)
(`GPL-2.0-only`).

This README adapts the project structure and single-title approach of
[Vicky-Blue](https://github.com/wololo-wololo/VIcky-Blue), which is licensed under GPL-2.0-only.

- [KytyPS5](https://github.com/KytyPS5/KytyPS5) — the intended translation-layer foundation.
- [InoriRus/Kyty](https://github.com/InoriRus/Kyty) — the original project underlying KytyPS5.
- [shadPS4](https://github.com/shadps4-emu/shadPS4) — acknowledged by Vicky-Blue as a reference
  for memory behavior, GPU resources, and media playback.

When source code is imported, its existing copyright notices and applicable third-party
licenses must be preserved.
