# Third-party Rust dependencies

The #64 native continuation retains existing pinned windows-sys/libc and
iced-x86 packages. `nw-memory/fault-injection` forwards the existing explicit
host harness for tests; runtime dependencies do not enable it. No donor source
or additional third-party dependency is added.

The optional `nw-exec/gpu` feature connects the canonical CPU coordinator to
the existing `nw-vulkan` workspace scheduler. It adds no third-party package;
CPU-only consumers need not enable it. CI compiles and tests this feature;
actual GPU tests remain explicitly ignored until requested on hardware.

Neonwake is GPL-2.0-only, which is not compatible with Apache-2.0. Where a crate is
offered under "MIT OR Apache-2.0", Neonwake uses it under **MIT**. `Cargo.lock` pins
the exact versions and checksums. Update this table whenever a dependency changes, and
include the required licence notices in any binary release.

| Crate | Version | Licence used | Reason |
| --- | --- | --- | --- |
| `ash` | 0.38.0+1.3.281 | MIT (offered as MIT OR Apache-2.0) | Direct Vulkan bindings, pinned with `=` |
| `libloading` | 0.8.9 | ISC | Used by `ash` to load Vulkan at run time |
| `cfg-if` | 1.0.5 | MIT (offered as MIT OR Apache-2.0) | Used by `libloading` |
| `smallvec` | 1.16.6 | MIT (offered as MIT OR Apache-2.0) | Small operand lists in `nw-shader`, pinned with `=` |
| `windows-sys` | 0.61.2 | MIT (offered as MIT OR Apache-2.0) | Memory, executable-memory, cache flush, worker fault, diagnostic worker supervisor and stack-guard entropy calls in `nw-host`, and the presentation check's window in `nw-vulkan`; Windows only, pinned with `=` |
| `windows-link` | 0.2.1 | MIT (offered as MIT OR Apache-2.0) | Used by `libloading` and `windows-sys`, Windows only |
| `libc` | 0.2.177 | MIT (offered as MIT OR Apache-2.0) | Memory calls in `nw-host`, Linux only, pinned with `=` |
| `iced-x86` | 1.21.0 | MIT | x86-64 decoding in `nw-exec`, and admitted native block decoding/relocation in `nw-host`, pinned with `=` |
| `lazy_static` | 1.5.1 | MIT (offered as MIT OR Apache-2.0) | Used by `iced-x86`'s `std` feature for its static decoder tables |

Licences come from each crate's Cargo metadata, as shown by `cargo tree`. Their source
code has not been audited.

The MIT notices for `smallvec`, `windows-sys`, `windows-link`, `libc`, `iced-x86` and
`lazy_static` are in `LICENSES`. The `iced-x86` package does not ship its licence file, so
its notice is upstream `LICENSE.txt` at iced commit
`c50f29b7bc305696895c075f3fc7719751426b12`, the 1.21.0 release source. The
other crates' notices still need to be added before any binary release.

`nw-host` uses these bindings instead of copied declarations:

- **`windows-sys` features:** `Win32_Foundation`, `Win32_Security` (a type needed by the
  mapping API), `Win32_System_Memory`, `Win32_System_SystemInformation`, and for
  executable memory and the fatal fault handler `Win32_System_Diagnostics_Debug`,
  `Win32_System_Threading` and `Win32_System_Kernel`, and `Win32_UI_Input_XboxController`
  for the host gamepad source (`xinput`, #136), which adds no crate: the binding links
  `xinput1_4.dll`, a Windows system library present since Windows 8. The Windows diagnostic worker
  supervisor (`nw_host::worker`, see `docs/WORKER_CONTAINMENT.md`) adds
  `Win32_System_JobObjects` (the containing Job and its limits), `Win32_System_Pipes`
  (local named output pipes), `Win32_Storage_FileSystem` (opening pipe and `NUL`
  handles and `ReadFile`) and `Win32_System_IO` (the `OVERLAPPED` type in the pipe and
  read signatures), and uses `Win32_System_Threading` for process creation, attribute
  lists, resume, wait and termination. These are features of the same pinned
  `windows-sys` 0.61.2; they add no package to `Cargo.lock`.
  The #137 audio output adds `Win32_Media_Audio` (the waveform-audio output calls and
  records) and `Win32_Media_Multimedia` (only the IEEE float format tag) to the same
  pinned 0.61.2 package: no new crate, version or licence, and `Cargo.lock` is
  unchanged. The calls link against the system `winmm.dll`; no audio library is bundled.
  The #130 guard source (`nw_host::entropy`) adds `Win32_Security_Cryptography` for
  `BCryptGenRandom` with the system-preferred generator, linking the system
  `bcrypt.dll`: no new crate or version, and `Cargo.lock` is unchanged.
- **`windows-sys` features in `nw-vulkan`:** `Win32_Foundation`, `Win32_Graphics_Gdi` (a
  type needed by the window class), `Win32_System_LibraryLoader` and
  `Win32_UI_WindowsAndMessaging`, only to create, resize and close one window.
- **`libc`:** only `memfd`, mapping, protection, closing descriptors and the page size.

`nw-exec` uses these through `nw-host` and has no direct OS bindings.

`iced-x86` is used with default features disabled and `std`, `decoder`, `encoder`
and `instr_info` enabled. The native block adapter uses the encoder to preserve
RIP-relative operand addresses when relocating admitted instructions; no block
encoder, formatter or op-code tables are enabled. `std` enables its only normal dependency,
`lazy_static` (no features; the optional `spin` dependency stays off). Neither crate has
a build script. The resolved tree is the same on Windows and Linux. iced-x86 declares Rust
1.57 as its minimum; Neonwake builds it with the pinned 1.98.1. The crate contains internal
`unsafe` code that has not been audited; `nw-exec`'s adapter itself forbids unsafe code.
RustSec lists one advisory for `iced-x86` (RUSTSEC-2021-0068, unsound `Decoder::new` in
versions up to 1.10.3), which does not affect 1.21.0, and none for `lazy_static`, as
checked on 2 December 2026. See `docs/CPU_DECODER.md`. No OS
declarations or third-party implementation code are copied.

The safe `nw-memory` API exposes no host handles or pointers. `nw-memory` and
`nw-kernel` forbid unsafe code.

Module-container inspection adds only a workspace path dependency from the
`neonwake` CLI to `nw-loader`. It adds no external Rust dependency; parser code
and fixtures are authored locally, with public format research recorded in
`docs/MODULE_CONTAINERS.md`.

NGG stage decoding (#88) adds only a workspace path dependency from `nw-shader`
to `nw-gpu`, whose own dependency is `nw-memory`, so that the shader cache key
can carry `nw_gpu::ngg::NggStage`. It adds no external Rust dependency.

Sparse-loading tests add a workspace-only dev dependency from `nw-loader` to
`nw-host`, enabling its explicit `fault-injection` test harness. Runtime dependencies
do not enable that feature. It adds no third-party package or OS binding.

`nw-loader` has a `test-fixtures` feature that exposes its authored synthetic
container builders (`container::test_fixtures`) for other crates' tests. Its own
tests use the same module. `nw-exec` enables it only as a dev dependency, for the
#67 preflight tests over real linkage reports, and so does the `neonwake` CLI, for
the `startup-check` tests. Runtime builds never enable it, and it adds no
third-party package.

The `startup-check` command (#66) adds a workspace path dependency from the
`neonwake` CLI to `nw-host`, only to run its contained worker
(`nw_host::worker`, see `docs/WORKER_CONTAINMENT.md`), and `startup-run` (#145)
adds a workspace path dependency from `neonwake` to `nw-kernel`. The CLI calls no
OS binding directly and adds no third-party package.

NW-21 adds workspace-only dependencies from `nw-vulkan` to `nw-memory`, and from
`nw-replay` to both. The CPU replay oracle stays independent; the Vulkan replay
consumer uses canonical host memory. No third-party Rust dependency was added.

NW-20 adds a workspace-only dependency from `nw-vulkan` to `nw-shader`, so the GPU
checks can run lowered guest modules. No third-party Rust dependency was added; the
SPIR-V encoder uses no library.

The ignored SPIR-V validation tests run `spirv-val` from SPIRV-Tools, a test-only
tool that is not built or linked. Two exact build labels are accepted:
Vulkan SDK 1.4.363.0, `SPIRV-Tools v2026.4 v2026.4.rc2-0-gef96ed76`, and
Vulkan SDK 1.4.363.1, `SPIRV-Tools v2026.4 v2026.4-0-gef96ed76`. Both identify
source revision `ef96ed76`; the full validation suite was also run on the latter
build during review. `nw-shader/tests/support/mod.rs`, `SPIRV_TOOLS`, rejects every other
label and unsuccessful version commands. Moving either pin requires running every
validation test with that build and updating both files.

`ash` uses only its `loaded` and `std` features, not the default `debug` feature.
`loaded` finds Vulkan at run time, so building does not need the Vulkan SDK. The
bindings target Vulkan 1.3.281, so newer extensions need another review. No GPU memory
allocator has been chosen; add one only when resource allocation is implemented.
