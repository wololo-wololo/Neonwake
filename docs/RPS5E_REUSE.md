# RPS5E review and reuse

Reviewed 1 December 2026 for NW-18 (#19, guest commands), NW-20 (#21, shader
compiler) and the target-title playability goal. Source:
[keklick1337/rps5e at 22e26be3326a3d06fe1f5dd937a0fa8fcf996196][source],
the fetched master HEAD, dated 27 November 2026.

## Decision

RPS5E is a substantial reusable Rust implementation, particularly its shader
decoder, compiler analyses, packet definitions and regression ideas. Import coherent subsystems behind Neonwake's contracts, including the complete
pure shader library rather than stopping at its decoders. Do not replace our runtime with the whole
workspace: its memory service, global state, graphics scheduling and platform
boundary are tightly connected, and some fallback behavior conflicts with our
strict correctness gates.

This review covers the workspace/dependency graph, license, recent history and
representative implementation/test paths across loader, CPU, VM/HLE, commands,
compiler, graphics, RT, replay, input and packaging. The source has 12 crates,
898 Rust files, 522,960 Rust lines including tests, and 3,802 textual `#[test]`
occurrences. Those are inventory counts, not executed tests or coverage. This is
not a line-by-line correctness audit of half a million lines.

The upstream README reports game compatibility and performance. Those reports
were not reproduced here. The pinned source establishes that the implementations
exist; it does not establish target-title playability, fidelity, sustained FPS or
minimum hardware for Neonwake. No game, firmware, key, screenshot or captured
shader corpus was added to the active repository.

## Integrated now

| Component | Source and adaptation | Immediate use |
| --- | --- | --- |
| `nw-shader` | Full pure shader library: decoding, program walking, CFG/call resolution, dominators/structurization, register IR, SSA construction/verification, translation, optimization, resource graph/planning/materialization, synthetic interpreter and assembler helpers. | NW-20 can now compile supported synthetic RDNA programs into verified SSA and check their CPU semantics. Neonwake later wrote its own [SPIR-V lowering](SHADER_COMPILER.md#spir-v-lowering) instead of importing `ps5gpu`'s. |
| Canonical memory adapter | New `memory::Snapshot`, `compile` and `materialize` APIs use `nw-memory` mapping handles, CPU leases, backing identity/version and copied bytes. | Code and descriptor reads never retain live pointers; alias writes invalidate snapshots, remaps and protection changes are checked, and missing descriptor bytes fail. |
| `nw-gpu` | [PM4 header and opcode definitions][pm4], plus bounded packet iteration and checked header construction. | NW-18 command framing. The [command decoder](GPU_COMMANDS.md) added later is new code; execution remains separate work. |
| Tests | Imported unit tests, some of which correspond to AnyPS5 or KytyPS5 tests, several semantics suites, selected encoding tests, and new canonical-memory/decoder/packet/CLI regression tests. | CFG loops and selections, wave32/64 EXEC, rounding, optimizer results, descriptor reads and memory identity are exercised without a captured corpus. |
| CLI | `neonwake inspect-shader FILE`, `neonwake inspect-pm4 FILE`, `neonwake compile-shader FILE`. | Bounded inspection and verified SSA compilation under an explicit synthetic compute profile; no private paths or raw words in output. |

The crates forbid unsafe code. `nw-shader` pins `smallvec` 1.16.6, selecting its
MIT license with the notice retained in `LICENSES`. Its other dependency is
`nw-memory`. See [the adapter contract](SHADER_COMPILER.md).

Instruction inspection remains a linear walk of the supplied slice, including data
after `S_ENDPGM`. Compilation instead walks a program, follows supported branches
and resolves supported computed targets using the immutable code snapshot. PM4
framing accepts unknown type-3 opcodes as opaque packets; future execution must
reject unsupported semantics. Type-0/type-1 packets and indirect execution are
not implemented.

PM4 details retained from upstream include the one-dword type-2 filler and special
one-dword NOP with count `0x3fff`. A nominal maximum-length NOP would collide with
that encoding, so our builder rejects it. Invalid counts, opcodes and custom fields
are rejected instead of silently masked. Tests cover every one of the 16,384
count values with a non-NOP opcode and truncation at each corresponding length.

## Adoption map for the remaining work

| Area | Finding from the pinned source | Neonwake disposition and acceptance gate |
| --- | --- | --- |
| ELF/SELF and relocations | `ps5elf` parses console ELF/SELF metadata, recognizes encrypted blocks and provides relocation helpers; `ps5core` links modules/imports. [Loader][loader], [relocator][relocator]. | High-value NW-16 reference. Adapt only after checked arithmetic, file/memory extents, overlap, alignment, entry-point and allocation-budget checks. Use self-authored ELF fixtures and explicit unsupported relocation/import results. |
| NIDs/import names | `ps5nid/src/lib.rs` computes salted SHA-1 NIDs and includes a merged export catalog; the catalog's own tests allow seven names that do not hash to their stored NIDs. | Reuse the algorithm and small synthetic vectors with the loader. Do not import the merged database without its constituent provenance. Recognition of a name is not an implemented service. |
| Windows guest entry/TLS | `ps5cpu` implements register/context switching, import stubs, TLS rewriting and exception handling. [Windows layer][windows] reserves TEB TLS slots and uses custom assembly entry/return paths. | High-value NW-16 research, not a drop-in MSVC runtime. Prove System V/Windows ABI preservation, vector state, red zone, nested callbacks, TLS, unwinding and faults with synthetic code before integration. |
| VM/kernel | `ps5vm` and HLE memory use mapped backing, process-wide registries, page protection and fault tracking. Kernel and HLE are much broader than Neonwake's current services. | Preserve NW-17's explicit handles, generations, leases and shutdown behavior. Transfer specific service semantics/tests once needed; do not introduce a second canonical memory owner. |
| PM4 interpretation | [Interpreter][interp] follows calls/chains, handles waits and side effects, and directly references HLE services, GPU register state, pipeline lookahead and slice execution. | Framing imported; defer execution. Build bounded indirect fetch/depth/budget, register state and ordered operations against `nw-memory`. Fetch timing and exactly-once atomics need tests. Parse completion must not imply GPU completion. |
| Shader CFG/SSA/translation | `ps5shader/{cfg,ssa,translate,opt,interp,resources}` is now imported as a coherent library. SPIR-V emission lives in `ps5gpu`. | Not imported: Neonwake has its own [SPIR-V lowering](SHADER_COMPILER.md#spir-v-lowering), validated with `spirv-val` and compared on devices with independent expectations. The RT-loop pass was not kept. |
| Wave32/wave64 | [Wave splitting][waves] rebuilds cross-half ballots/shuffles with workgroup memory and checks barrier uniformity; its alternate paired mode represents two guest lanes per invocation. | Strong NW-07 reference, substantially more than merely splitting a wave. Port only with explicit stage/profile support and tests for divergent masks, cross-half lanes, helper invocations and multiwave barriers. No universal cross-vendor result is established. |
| Vulkan device/backend | `ps5gpu` uses ash 0.38, rspirv 0.13, capability discovery and shared queues, but also windowing, GUI, VM and global runtime state. [Device][device]. | Reuse feature-query and synchronization ideas for NW-19/NW-21 after an independent headless backend. Keep the device instance-owned, capability-driven and tied to publication/completion contracts. Do not import the renderer wholesale. |
| Tiling/formats/aliases | [Surface layouts][tiling] cover mip tails, array layers, thick volumes and compressed-block units. `tiling_equations.rs` says its tables are generated from addrlib GFX10 patterns. | High-value NW-05/NW-09 candidate after checking the exact table-generator/source license provenance. Require checked dimensions/offsets and independent address vectors plus retile/readback alias tests. Round trips alone can share the same bug. |
| Ray tracing | [RT mirrors][rt] build host acceleration structures from guest BVHs, track generations, and optimize recognized traversal loops; unsupported/missing mirrored BLASes can retain guest traversal. | High-value NW-10/NW-13 research, not an automatic RT implementation. Validate layouts, primitive/instance identity, candidate order, any-hit effects, invalidation and software/hardware equivalence before using its acceleration patterns. |
| Shader caches/async compilation | Source-hashed module cache, recorded shader lists, prewarming and compile workers are implemented. The [pipeline provider][provider] also permits draw skipping when an interactive compile budget expires. | Reuse versioned keys and prewarming for NW-14. Retain all semantic/device inputs in keys, and require dependent work to wait or fail; skipped work cannot be a successful run. |
| Replay/performance | [Capture format][capture] has versioned map/unmap/write/draw/dispatch/synchronization records. [Replay][replay] restores backing aliases and carries state between warm iterations. Input scripts preserve starting saves and use exact compile mode. | Use the event inventory for NW-02 and playability tests. Adopt a bounded, privacy-safe format with explicit cold reset versus warm carry-over, dropped-event failures and completion evidence; do not treat an input recording as deterministic GPU execution. |
| Input/audio/save services | Controller/audio/service implementation exists, but `ps5input` depends on HLE, GPU and VM; it is not an isolated controller adapter. | Select interfaces and semantics when NW-15's integration requires them. Avoid pulling in GUI/windowing just to get input. Validate persistent state and failure behavior independently. |
| Packages/launcher/tools | Containers/filesystems, launcher and reporting greatly expand dependencies and surface area. Frame-stat scripts count colors/brightness; they do not prove fidelity. | Defer broad package and launcher adoption. Use a self-authored executable or an already available private dump for the early runtime gate. Keep shared diagnostics title-anonymous. |

## Concrete reasons not to import the whole runtime

1. **Parser hardening is still necessary.** `ps5elf/src/self_loader.rs` checks many
   slices, but `read_struct` constructs an overflow error with `off + sz` after a
   failed checked addition; `parse_self` adds the embedded ELF base to `e_phoff`
   without checked arithmetic. `Reader::read_at` also has unchecked offset/extent
   additions. These are source observations, not reproduced exploit claims.
   `parse_self` does not itself enforce the complete segment/entry-point contract
   Neonwake requires. Copying it would not complete NW-16.
2. **Decode success is broader than semantic support.** Upstream represents unknown
   VOP3/VOP3P/MUBUF encodings as raw opcodes. Our boundary rejects those. Even a
   named instruction still needs validated lowering and capability checks.
3. **Interactive graphics permits missing work.** The pipeline provider documents
   a bounded-wait mode that skips draws; exact mode exists and is used by tests and
   replay. This is an explicit policy mismatch with our playability contract,
   not evidence that every upstream run skips required work.
4. **Residency needs a different guarantee.** For example,
   `ps5gpu/src/shader/memory.rs::target_atomic64` returns zero if device-address
   translation reports nonresident, without executing the atomic. Distinguish
   legitimate guest invalid/PRT behavior from missing host backing of valid memory.
   Neonwake must establish valid reachable backing before submission rather than
   rely on that fallback.
5. **Current tests do not independently establish our Windows boundary.** Upstream
   [CI][ci] builds/tests Linux and cross-builds Windows GNU. It does not configure
   Windows MSVC execution tests. Some tests depend on local data; for example
   `full_corpus_decodes` returns early without its environment variable. A green
   test aggregate alone cannot establish that those workloads ran.
6. **A public source tree is not a blanket provenance guarantee for every asset.**
   The shader corpus includes raw code and captured header metadata; the NID
   database names merged reference sources; tiling tables name an external
   generator. None were imported. Imported source headers identify the author and
   GPL license, but not any earlier source. See the next section. Not every
   retained test is known to be synthetic.

## Earlier sources

RPS5E is the direct source. It doesn't credit earlier projects, but parts of its
code and tests closely match [AnyPS5](https://github.com/boykopovar/AnyPS5) and
[KytyPS5](https://github.com/KytyPS5/KytyPS5), both GPL-2.0-only. Matches are spread
across control flow, translation, optimization, CPU interpretation and resource
code. Some imported tests cite AnyPS5 commits. The [README](../README.md#license-and-credits)
credits both projects. KytyPS5 is based on Kyty (MIT), whose notice is in
[`LICENSES/Kyty-MIT.txt`](../LICENSES/Kyty-MIT.txt).

Credits are given for each project, not for each file or function. Most of the code
wasn't compared in full, so **other earlier sources may be unknown**. At the pinned
revision, RPS5E's instructions say not to name other emulator projects in tracked
files. They list reference projects and firmware dumps, hardware tests, and
decrypted modules from game dumps as research sources, and say not to copy Sony
code. Missing credits therefore don't show that code is original. We found no
evidence that the imported files contain firmware, game or Sony code, but this
review can't rule it out. It is not legal advice.

**Decision (1 December 2026, @Joaovitor404silva):** keep the imported code under
RPS5E's GPL-2.0-only license, credit the projects in the README, and say what is
unknown. If someone later shows that some of it can't be used, remove or replace
that code. This covers only this import. Review the sources before importing
more RPS5E code.

Some code and test data was removed: the private NOP-code table, the console
metadata, the hasher, unused modules and passes, three test files (one for a removed
pass) and three test graphs. One of those graphs and the MODE-register tests
correspond to AnyPS5 tests. **The compiler still uses MODE registers, so new tests
need to be written from public documentation.** Some remaining test data has no
known source. Hardware measurements mentioned in comments are unconfirmed, and we
don't know who made them.

## License and modification record

Neonwake and RPS5E both declare GPL-2.0-only. Adapted files preserve the original
`Copyright (C) 2026 Vladislav Tislenko aka keklick1337` and SPDX notice, with a
dated Neonwake modification notice. The original license is retained as
[`LICENSES/RPS5E-GPL-2.0-only.txt`](../LICENSES/RPS5E-GPL-2.0-only.txt).
The exact source revision is at the top of this page. Most imported files keep
their upstream names, from `crates/ps5shader` in `nw-shader`. `nw-gpu/src/pm4.rs`
comes from `crates/ps5hle/src/agc/pm4/mod.rs`.

Changes to imported files include runtime-free PM4 definitions, checked public
boundaries, crate-private instruction construction, checked program extents and
PC arithmetic, compilation budgets across jump-table extension, Rust 2024/lint
adaptation and formatting. Review fixes also limit nesting and IR size, make
compile time scale with program size in the tested cases, reject SDWA and DPP
on literal opcodes, and remove environment settings that could change results.
The 75 imported or adapted files that remain keep RPS5E's notices. Keep them when
changing those files. The other 12 were removed. New adapter, CLI and
boundary tests are Neonwake code. The interpreter retains its synthetic sparse
memory for test fixtures; it is not a second guest memory service.

Future updates should compare the pinned files, retain notices, review semantic
changes, and rerun memory, encoding and semantics tests. Keep upstream as a pinned
reference checkout. A separate fork may help contribute fixes upstream, but
rebasing Neonwake on the whole runtime would also adopt its incompatible memory
and scheduling assumptions. Prefer substantial subsystem imports with explicit
integration boundaries while those architectural differences remain.

## Validation and limits

Host: Windows x86-64 MSVC, rustc 1.98.1, on top of `main` with the memory and kernel
work from #31.

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Pass. |
| `cargo test --workspace --locked` | 257 tests pass, none fail, and 3 GPU tests are ignored. |
| `cargo test --workspace --release --locked` | 257 tests pass, none fail, and 3 GPU tests are ignored. |
| GPU, SPIR-V, console equivalence, gameplay and performance | Not established by these CPU tests. |

The decoder adversarial test exercises 20,000 deterministic six-word samples at
every truncation length (140,000 decode calls); it is not exhaustive fuzzing.
Semantics tests compare optimized/unoptimized runs and include independent
expected results, a direct control-flow oracle, and wave32/64 divergent loops.
Claims of hardware measurements in imported comments remain upstream claims;
this integration did not rerun console measurements. The low-level public models
remain trusted research APIs, not a fully sandboxed compiler for hostile input.

Next: SPIR-V emission and isolated Vulkan execution, plus a hardened loader/ABI
fixture. Texture layouts, wave splitting, RT mirrors and runtime services remain
mapped candidates with their specific acceptance gates above; their existence
does not complete those milestones.

[source]: https://github.com/keklick1337/rps5e/tree/22e26be3326a3d06fe1f5dd937a0fa8fcf996196
[decode]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5shader/src/decode.rs
[opcode]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5shader/src/opcode.rs
[types]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5shader/src/ir_types.rs
[pm4]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5hle/src/agc/pm4/mod.rs
[loader]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5elf/src/self_loader.rs
[relocator]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5core/src/relocator.rs
[windows]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5cpu/src/win.rs
[interp]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5hle/src/agc/pm4/interp.rs
[waves]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/shader/wave_split.rs
[device]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/device.rs
[tiling]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/tiling_layout.rs
[rt]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/rt/mod.rs
[provider]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/pipeline/provider.rs
[capture]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/capture/format.rs
[replay]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/crates/ps5gpu/src/capture/replay.rs
[ci]: https://github.com/keklick1337/rps5e/blob/22e26be3326a3d06fe1f5dd937a0fa8fcf996196/.github/workflows/ci.yml
