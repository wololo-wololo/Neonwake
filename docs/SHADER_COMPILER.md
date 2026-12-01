# Shader compiler integration

`nw-shader` adapts RPS5E's pure shader library at
`22e26be3326a3d06fe1f5dd937a0fa8fcf996196`. The
[reuse review](RPS5E_REUSE.md) records the source inventory, alternatives and
remaining subsystem candidates. [Provenance](../RPS5E_PROVENANCE.json) records
original-file hashes and notices. This implements part of NW-20 (#21).

## Pipeline and review entry points

1. `src/memory.rs`: capture canonical code bytes; validate the declared compiler
   profile and budgets; reject raw opcodes; supply an immutable `CodeSource`.
2. `src/program.rs` and `src/cfg/`: decode reachable code, resolve supported calls
   and jump tables, build the CFG and structured control flow.
3. `src/translate/` and `src/ssa/`: model registers, EXEC, rounding and side effects;
   construct SSA and verify types, structure and dominance.
4. `src/opt/`: optimize, then verify SSA again. Runtime memory accesses remain
   symbolic. Reads from the explicitly captured code object can be folded.
5. `src/resources/`: construct descriptor value graphs, plans and binding layouts;
   materialize per-launch descriptor values using captured data.
6. `src/interp/` and `src/testing.rs`: a CPU reference interpreter and handwritten
   instruction builders for synthetic regression tests.

Paths above are relative to `crates/nw-shader`. The complete pure library is
retained because analyses, lowering and resource planning share internal models.
SPIR-V emission is a different upstream subsystem and is not included here.

## Canonical memory boundary

Use `memory::Snapshot::capture(&memory, mapping, range)` to obtain code or descriptor
bytes. Capture holds a CPU lease while copying bytes and recording backing version,
then releases it. Compilation holds no lease and cannot mutate live guest memory.
Snapshot identity includes the original mapping generation, byte range, canonical
backing ID and content version. A write through any alias invalidates that version.
Unmap/remap at the same address invalidates the mapping even if bytes are unchanged.

Snapshots are at most 1 MiB, dword aligned, and wholly inside one mapping.
Cross-mapping captures fail rather than combining different instants or acquiring
leases in an unsafe order. Independent code and descriptor captures are not an
atomic multi-object snapshot. The adapter uses the committed `Memory::lease` API,
so it works without depending on the parallel issue #18 implementation.

`Snapshot::is_current` rechecks mapping identity, read permission and backing
version. This is an advisory cache check, not authorization to submit: later writes
can happen immediately after it returns. A future executor must establish the
publication/lease lifetime through submission and track all code/descriptor inputs.
Compiling an older immutable snapshot is intentional and remains possible.

`memory::compile` accepts at most 16,384 code-object dwords (64 KiB) and 1,024
control-flow instructions. Extended computed-target programs are checked before
each CFG build. It requires wave32 or wave64, strict MODE-write handling, all
modeled float rules, and no fast transcendental/native-FTZ/host-float shortcuts.
Unsupported named instructions still fail during translation. SSA is verified
before and after optimization. The returned `program` is the initially decoded
entry segment; `compiled.structured` includes resolved CFG extensions.

`memory::materialize` reads descriptors exclusively from its supplied immutable
snapshot, requires sufficient user-data words, and fails if any requested dword
is missing, even if a low-level fallback could supply zero. A descriptor address
does not prove residency or grant access to runtime data. Device binding and
reachable-memory validation remain the future executor's responsibility.

The exported low-level models and helper APIs operate on trusted inputs for
research and synthetic tests. They are not a fully sandboxed hostile-input
compiler. Bounds limit input and branch counts, not worst-case compile time.
Upstream tuning variables now use `NEONWAKE_*`; a future persistent cache must
include all semantic options, tuning settings and backend capabilities in its key.

## Tests and limits

`tests/canonical_memory.rs` tests alias invalidation, immutable captured bytes,
remapping, permissions, bounds, missing descriptors/user data, compiler budgets,
strict options and wave32/64 divergent loops with independent expected outputs.
The loop shaders are compiled through canonical snapshots and interpreted in the
synthetic machine. This proves compiler-input integration, not canonical runtime
load/store execution. The interpreter's sparse, zero-filling fixture memory is
deliberately confined to the reference harness and is never the guest memory owner.

Imported unit and integration tests cover graph/SSA invariants, branch selections,
loops, EXEC masks, cross-lane operations, MODE writes/rounding, computed jumps and
optimization. Optimized and unoptimized results are compared, and selected tests
also compare independent expected values or a direct control-flow oracle.

No device objects, SPIR-V, Vulkan dispatch, texture upload, runtime RT structures,
console equivalence or target-title performance are established. RT-loop and
wave64 optimizations are reusable compiler code, not completed hardware features.
Low-level lenient MODE behavior remains available for upstream regression
experiments; the canonical-memory entry point always rejects it.

Next integration: adapt `ps5gpu`'s SPIR-V emission against Neonwake's binding,
publication and capability contracts, run `spirv-val`, then compare device readback
with independent synthetic expectations. Validate float controls and wave behavior
on each supported device profile before claiming fidelity.
