# Host binding provenance

The host implementation uses generated platform bindings instead of copying Kyty
FFI declarations. Crates.io checksums are pinned in Cargo.lock. Direct versions are
exact requirements; no async runtime, serialization, GUI or Vulkan dependency is added.

| Package | Version | Upstream | Selected license |
| --- | --- | --- | --- |
| windows-sys | 0.61.2 | microsoft/windows-rs | MIT |
| windows-link (transitive) | 0.2.1 | microsoft/windows-rs | MIT |
| libc (Linux only) | 0.2.177 | rust-lang/libc | MIT |

All three packaged Cargo manifests declare MIT OR Apache-2.0. The exact shipped MIT
notices are retained in LICENSES with package/version names. The project remains
GPL-2.0-only. Review these declarations and notices again when upgrading dependencies.

windows-sys features are Win32_Foundation, Win32_Security (mapping API type support),
Win32_System_Memory and Win32_System_SystemInformation. nw-host confines unsafe code
to owned handles/views, pointer copies and generated native calls. Safety comments
explain provenance, bounds, alias exclusion and lifetime; the higher-level memory and
kernel crates forbid unsafe code. Linux uses libc only for memfd/mapping/protection,
descriptor teardown and host page-size lookup. No platform handle or pointer is
exported by the safe nw-memory API.

Primary platform and Rust references used for the design are linked in
ISSUE_18_IMPLEMENTATION_PLAN.md. Actual ABI/feature availability is verified by the
pinned bindings and the Windows/Linux build matrix, not by historical Kyty behavior.
