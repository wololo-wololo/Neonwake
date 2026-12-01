# Rust reset validation

Local checks on Windows x64, 1 December 2026, using installed Rust 1.98.1:

- `cargo generate-lockfile --offline`: passed; no external dependencies.
- `cargo fmt --all -- --check`: passed.
- `cargo check --workspace --locked --offline`: passed.
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`: passed.
- `cargo build --workspace --locked --offline`: passed.
- CLI `--help`, `--version`, `--status`: exited successfully with bootstrap status.
- Invalid CLI input: exited 2 with a generic diagnostic; no argument/path echo.
- Historical imported source remains readable using `git show` at
  `c4b95202ba1e07071efaee85168bcecb76af253f`.
- Planning graph: all 21 work-item IDs resolve, with no dependency cycles.
- Local Markdown links and Git whitespace checks: passed.

These are bootstrap and planning checks only. No loader, kernel, command processor,
shader translator, Vulkan execution, GPU validation, title boot or scene fidelity
was tested or implemented. The new hosted workflow is a separate check; old C++ CI
does not validate the Rust reset. No automated unit-test suite is claimed for a CLI
that currently only reports status.
