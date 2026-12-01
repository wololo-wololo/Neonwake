# Third-party Rust dependencies

Neonwake is GPL-2.0-only, which is not compatible with Apache-2.0. Where a crate is
offered under "MIT OR Apache-2.0", Neonwake uses it under **MIT**. `Cargo.lock` pins
the exact versions and checksums. Update this table whenever a dependency changes, and
include the required licence notices in any binary release.

| Crate | Version | Licence used | Reason |
| --- | --- | --- | --- |
| `ash` | 0.38.0+1.3.281 | MIT (offered as MIT OR Apache-2.0) | Direct Vulkan bindings, pinned with `=` |
| `libloading` | 0.8.9 | ISC | Used by `ash` to load Vulkan at run time |
| `cfg-if` | 1.0.5 | MIT (offered as MIT OR Apache-2.0) | Used by `libloading` |
| `windows-link` | 0.2.1 | MIT (offered as MIT OR Apache-2.0) | Used by `libloading`, Windows only |

Licences come from each crate's Cargo metadata, as shown by `cargo tree`. Their source
code has not been audited.

`ash` uses only its `loaded` and `std` features, not the default `debug` feature.
`loaded` finds Vulkan at run time, so building does not need the Vulkan SDK. The
bindings target Vulkan 1.3.281, so newer extensions need another review. No GPU memory
allocator has been chosen; add one only when resource allocation is implemented.
