# Shader compiler integration

`nw-shader` adapts RPS5E's pure shader library at
`22e26be3326a3d06fe1f5dd937a0fa8fcf996196`. The
[reuse review](RPS5E_REUSE.md) records the source inventory, alternatives and
remaining subsystem candidates. It also covers
[earlier sources](RPS5E_REUSE.md#earlier-sources). This implements part of NW-20 (#21).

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
6. `src/interp/` and `src/testing.rs`: a CPU reference interpreter and
   instruction builders for synthetic regression tests.

Paths above are relative to `crates/nw-shader`. Most of the
pure library is kept because analyses, lowering and resource planning share
internal models. Unused modules and passes were removed.
SPIR-V emission is a different upstream subsystem and is not included here.

## Canonical memory boundary

Use `memory::Snapshot::capture(&memory, mapping, range)` to obtain code or descriptor
bytes. Capture holds a shared read lease while copying bytes and recording backing version,
then releases it. Compilation holds no lease and cannot mutate live guest memory.
Snapshot identity includes the original mapping generation, byte range, canonical
backing ID and content version. A write through any alias invalidates that version.
Unmap/remap at the same address invalidates the mapping even if bytes are unchanged.

Snapshots are at most 1 MiB, dword aligned, and wholly inside one mapping.
Cross-mapping captures fail rather than combining different instants or acquiring
leases in an unsafe order. Independent code and descriptor captures are not an
atomic multi-object snapshot. Captures can share a backing with other reads.
A thread that holds an exclusive lease on a backing must not capture from it.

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
compiler. `memory::compile` also has these limits:

| Limit | Value | When it is checked |
| --- | --- | --- |
| Nested selections and loops | 512. A loop can use two levels, and deep loops usually reach the IR limit first | Loops are checked before lowering, and all nesting before translation |
| Control-flow blocks | 8,192, including the comparisons that jump tables expand to. Repeated targets in a table are only compared once | Before the blocks are built. Optional block copies also stop here |
| Values the structurizer's dispatches and guards will add to the IR | 1,048,576 (`MAX_LOWERED_VALUES`). Going over it returns `CfgError::TooComplex` | While lowering, before each dispatch or guard is built. A dispatch that would be nested too deeply returns `TooDeep` before it is built |
| IR values before optimization, plus the operands of SSA phis | 1,048,576. Translation stops above it, and SSA construction before adding a phi would reach it | After each translated instruction, and before SSA construction adds each phi. Constants for missing initial values can be added afterwards |
| Descriptor phi splitting | 10,001 splits (the pass stops once it has made more than 10,000), and the IR value limit above | Before each split. When either is reached, the remaining reads are left unsplit. Phis in loop headers are never split: see below |
| Plain masked-select walks | 16 steps per instruction, and at least 262,144 in each round | When this runs out, the remaining selects that need a plain walk are kept. This is always correct, but less optimized |

`memory::compile`, `ShaderResourcePlan::extract` and `memory::materialize` run
their recursive work on a separate thread with a 1 GiB stack, because long
chains of values don't fit on an ordinary one. Tests use 1 MiB caller stacks and
chains of 16,000 instructions. The other low-level functions recurse on their
caller's stack, so use them only with trusted input.

Resource planning and materialization have no separate size limits. Their
walks remember their results, and repeated work is grouped by structure, so
their cost grows roughly in line with the program. Two walks have budgets that
give a conservative answer when they run out: the address range of a FLAT
access (the full range) and descriptor descriptions in errors (cut at 4 KiB).

Descriptor phi splitting never splits a phi in a loop header. The copy for an
edge reads that edge's operand where the image is read, and an operand set by a
later iteration may have changed by then: after the loop, it holds the last
iteration's value. Earlier versions did this and read the wrong descriptor. A
read through such a phi is left unsplit, so resource planning rejects it
instead of binding the wrong descriptor.

Tests check that time or counted work grows roughly in line with program size
for long arithmetic, call, mask and FLAT sequences, nested branches, jump
tables, phi chains, uniformity, descriptor splitting and resource planning.
Each optimization that was rewritten for this is compared with its earlier
version on many generated programs. This doesn't prove that every accepted
program compiles in linear time. Nested loops grow faster because each one can
add flags, but the limits above bound them. A program whose jump tables point
past its decoded end is decoded and its control flow analysed again for each of
up to 64 extensions. The largest such program tested took 1.2 s to compile in a
release build.

No environment variable changes the result. A future persistent cache must still
include a compiler version, all semantic options and backend capabilities in its key.

## Tests and limits

`tests/canonical_memory.rs` tests alias invalidation, immutable captured bytes,
remapping, permissions, bounds, missing descriptors/user data, compiler budgets,
strict options and wave32/64 divergent loops with independent expected outputs.
The loop shaders are compiled through canonical snapshots and interpreted in the
synthetic machine. This proves compiler-input integration, not canonical runtime
load/store execution. The interpreter's sparse, zero-filling fixture memory is
deliberately confined to the reference harness and is never the guest memory owner.

Imported unit and integration tests cover graph/SSA invariants, branch selections,
loops, EXEC masks, cross-lane operations, rounding, computed jumps and
optimization. The imported MODE-register tests were removed, and need to be rewritten.
`tests/limits.rs` tests the limits above. Optimized and unoptimized results are compared, and selected tests
also compare independent expected values or a direct control-flow oracle.

No device objects, SPIR-V, Vulkan dispatch, texture upload, runtime RT structures,
console equivalence or target-title performance are established.
Low-level lenient MODE behavior remains available for upstream regression
experiments; the canonical-memory entry point always rejects it.

Next integration: adapt `ps5gpu`'s SPIR-V emission against Neonwake's binding,
publication and capability contracts, run `spirv-val`, then compare device readback
with independent synthetic expectations. Validate float controls and wave behavior
on each supported device profile before claiming fidelity.
