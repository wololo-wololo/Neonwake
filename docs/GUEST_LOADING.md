# Guest loading and the execution boundary (NW-16 / #17)

Research decision, 2 December 2026, against main `7023775a`.

## Why this issue next

The memory/kernel foundation and shader analysis are integrated. The graphics
backend and reporting have active contributions in #38-#41. There is still no
guest loader or validated CPU entry boundary. #17 enables the startup gate and
gives later imports, TLS and services a real consumer. Work on this prerequisite
can proceed independently of the remaining Vulkan review. It does not complete
#17 or establish target-title boot, rendering or performance.

## Evidence and decisions

- The [ELF header specification](https://gabi.xinuos.com/elf/02-eheader.html)
  describes class, endianness, type, machine, entry and program-table location.
  Validate the supported profile before interpreting records; check table extent
  before traversal. An entry address alone never authorizes native execution.
- The [program-loading specification](https://gabi.xinuos.com/elf/07-pheader.html)
  defines loadable file bytes followed by zero-filled memory, ascending virtual
  addresses, and file/VA alignment congruence. File size cannot exceed memory size.
  Reject overlap and unsupported flags rather than silently choose byte ownership.
- [System V AMD64 ABI](https://gitlab.com/x86-psABIs/x86-64-ABI) and
  [Microsoft x64 calling conventions](https://learn.microsoft.com/en-us/cpp/build/x64-calling-convention)
  must be treated as separate interfaces. Windows requires caller shadow space;
  host register preservation and parameter passing must be proven in both directions.
  [Windows stack usage](https://learn.microsoft.com/en-us/cpp/build/stack-usage)
  treats memory below the stack pointer as volatile. Guest red-zone assumptions
  need dedicated transition/fault tests; a Rust ABI annotation is insufficient.
- Existing `nw-memory` maps guest addresses to canonical backing objects using
  checked copies, permissions, leases and publication versions. Its Host backend
  uses host-selected addresses and exposes no executable guest address space.
  Reuse it for image bytes. Do not cast `GuestVa` to a host function pointer.
- The existing RPS5E review records unchecked arithmetic in its container parser.
  Do not adopt that parser or any private binary corpus for this milestone.
  This implementation is written from the public format contract and synthetic data.
- `object` and `goblin` are possible general ELF readers, as recorded in
  RUST_ARCHITECTURE.md. Their [object](https://github.com/gimli-rs/object) and
  [goblin](https://github.com/m4b/goblin) projects cover substantially more formats
  than this slice. Start with a small checked reader of the fixed ELF64 header and
  program records, not a general symbol/section parser. Reevaluate that choice before
  dynamic linking; do not grow an unbounded parallel implementation of a full linker.

## Initial implementation boundary

Support a deliberately narrow, sectionless synthetic profile: ELF64 little-endian,
System V identification, x86-64, fixed-address `ET_EXEC`, `PT_LOAD` and `PT_NULL`.
Nonempty loads are readable, optionally writable or executable, never both writable
and executable. They are ordered, nonoverlapping, above the null page and within the
lower 48-bit canonical user range. Enforce 4 KiB file/VA congruence plus `p_align`.
This is a fixture profile, not a statement of console page size or address layout.

Reject other file types, section tables, dynamic linking, interpreters, TLS,
console containers and unknown program records explicitly. No relocation/import
is silently applied or substituted. Require the entry to lie in initialized bytes
of an executable load, not a gap, writable data or zero-fill tail.

Validate the complete image before allocating backings. Cap input and total logical
load bytes at 64 MiB each and program records at 128. These are synthetic-profile
limits, not proposed game limits. Parse borrowed input; retain metadata, not copies
of the input. Map one backing per nonempty load into a fresh private `Memory`.
Publish the loaded image only after initialization and final protection succeed.
An error drops the private memory owner without changing an existing address space.
Preserve declared execute flags as metadata only: host mappings remain non-executable.

## Unified guest memory on PCs

The console's unified-memory semantics are a correctness requirement. One backing
identity represents each guest allocation; aliases reference its bytes and versions.
There must not be independent loader, CPU and GPU sources of truth.

PC physical memory topology can differ. Vulkan memory types distinguish
`DEVICE_LOCAL`, `HOST_VISIBLE` and `HOST_COHERENT`; a device-local type is not
necessarily CPU-mappable, and coherence does not replace execution synchronization.
See [Vulkan memory allocation](https://docs.vulkan.org/spec/latest/chapters/memory.html)
and [synchronization examples](https://docs.vulkan.org/guide/latest/synchronization_examples.html).

For a discrete GPU, use explicitly versioned device representations and ordered
upload/writeback when needed. For a shared-memory GPU, compatible host-visible
device memory may avoid copies, but the same ownership and completion rules apply.
Native CPU execution will need a pinning/fault protocol before it can bypass checked
copies. Host-coherent flags, Rust lifetimes and Resizable BAR do not implement guest
alias coherence or GPU completion. Do not promise zero-copy performance in advance.

The loader's integration tests must create an alias through `nw-memory`, observe
CPU writes through it, and publish staged producer bytes back through the same
backing. That proves only the CPU-side contract. Actual GPU completion, buffer/image
writeback, tiling and first-access residency remain #22 and #4-#6 acceptance gates.

## Subsequent gates

1. Checked load plan and canonical-memory materialization: malformed/truncated,
   overflow, overlap, permissions, zero fill, budgets, aliases and version tests.
2. Relocations/imports: a bounded explicit profile, checked target ranges, exact
   arithmetic, real import resolution and failure with no partially published image.
   Compose multiple modules into one process address space with a transactional
   mapping API; do not keep a separate runtime memory universe for each module.
3. Windows execution: owned executable mappings, instruction audit, guarded guest
   stack, ABI/register/vector/stack checks and an exact synthetic return value.
4. Import/callback round trip, TLS/multithread entry, minimal fault transport,
   cancellation and controlled shutdown in child processes with command timeouts.
5. Separately reviewed console-format support and a private read-only inventory
   of required modules/imports. No title files or derived proprietary test data in CI.
6. Join CPU services with command submission and the same canonical memory model;
   establish real target boot before gameplay, fidelity or performance claims.

Native execution is not a security sandbox. Never execute arbitrary input merely
because its ELF structure passed. Start with authored fixtures whose instructions
and behavior are independently known. Game launch/control uses command tools only.

## Review and validation requirements

Parser traversal is O(h) time and O(h) metadata for h program records: the format
requires ascending loads, so overlap checks need only the preceding load. Loading
is O(b + h log h) time for b initialized/allocated bytes and O(m + h) memory for m
logical memory bytes; guest VA gaps allocate nothing. Host page rounding is additional
and bounded by record count. No recursion or input-driven address-space scan.

Test exact boundaries and three increasing record/byte counts. Add deterministic
malformed-input coverage without native execution. Run debug/release suites, fmt,
Clippy and workspace smoke checks. Keep GPU and guest execution untested until their
own gates pass. Independent algorithm/code review is required before merge under
CONTRIBUTING.md; author checks do not replace it.

## Initial implementation results

Implementation revision: `2fe0362b`, Rust 1.98.1, Windows x86-64 MSVC.
The crate adds no external dependency and forbids unsafe code. Source, fixtures
and tests are self-authored. The private dump was not opened or executed.

| Check | Result |
| --- | --- |
| Workspace fmt, check, build, all-target Clippy with `-D warnings` | Pass |
| `cargo test --workspace --locked --offline` | 351 passed, 0 failed, 3 ignored GPU tests |
| `cargo test --workspace --release --locked --offline` | 351 passed, 0 failed, 3 ignored GPU tests |
| New loader suite (included above) | 19 tests pass, none ignored; Model and Host storage |
| Synthetic replay and status smoke checks | Pass; guest execution remains reported as not implemented |
| Required-byte truncations | All 8,200 shorter prefixes rejected |
| Deterministic structured mutations | 10,000 header/program mutations, each parsed twice; no panic or inconsistent result |
| Deliberately broken implementations | Seven compiled mutants caught: count bound, file/memory size, overlap, executable entry, read-only protection, load budget, initialized-byte copy |
| Linux runtime, native guest execution, actual GPU publication, title boot/performance | Not tested by this milestone |

Growth checks assert resource counts, not machine-dependent timing thresholds:

| Program records | Backings / mappings | Logical memory bytes |
| --- | --- | --- |
| 8 | 8 / 8 | 512 |
| 32 | 32 / 32 | 2,048 |
| 128 | 128 / 128 | 8,192 |

Separate payload tests load 4,096 / 65,536 / 1,048,576 initialized data bytes on both
backends, verify every copied byte plus the zero tail, and assert exactly two backings
with 4,176 / 65,616 / 1,048,656 logical bytes. Sparse guest addresses allocate no gap
storage. These tests complement the O(h) parser / O(m + h log h) loader analysis;
they do not measure throughput or prove production title performance.

Failure coverage includes parser errors, budget rejection and the existing memory
service tests. It does not inject every OS allocation/protection failure through the
new loader; partial construction relies on private RAII owners and the tested memory
backend cleanup. No independent review, Linux execution, CI run or merge is claimed.
Keep #17 open. The following slice adds bounded relocations/import resolution
and transactional multi-module placement in one canonical address space.

## Linking slice: researched contract

The linking implementation adds an explicitly selected `ET_DYN` synthetic profile,
not a general console/Linux dynamic linker. Main remains `7023775a`; publication
and merge are deferred while incomplete work is being implemented.

The [gABI dynamic table](https://gabi.xinuos.com/elf/08-dynamic.html) supplies virtual
addresses of tables, not file offsets. Translate each table through an initialized
load and require the PT_DYNAMIC file/VA views to agree. Check complete tag groups,
sizes, record strides and termination before traversal. Unknown tags reject.
The [AMD64 relocation table](https://gitlab.com/x86-psABIs/x86-64-ABI/-/raw/master/x86-64-ABI/object-files.tex)
defines 64-bit RELA operations: RELATIVE computes load bias plus signed addend,
64 computes symbol plus signed addend, and GLOB_DAT writes the symbol value.
Use checked arithmetic and reject unrepresentable results, writable-target bounds
violations and overlapping writes; composed relocations are outside this profile.

The [gABI symbol contract](https://gabi.xinuos.com/elf/05-symtab.html) distinguishes
undefined references, definitions, binding, type and visibility. This slice accepts
named global/default-visibility function and object symbols only. Names are bounded
borrowed bytes and never appear in errors/debug output. Resolve against definitions
from explicitly supplied modules; missing, ambiguous or type-mismatched bindings
fail. No host function addresses, fallback stubs, implicit filesystem search,
weak-symbol rules, symbol interposition, IFUNC, TLS or initialization calls.

Reevaluation of parser reuse: `object`'s general dynamic relocation iterator is
section-table oriented, while our fixture profile intentionally has no section
table. Keep the existing checked fixed-width reader for this narrowly bounded
dynamic table; no library code is copied. Reconsider `object`/`goblin` when real
module formats and broader linking semantics are needed.

Accept only NULL, HASH, STRTAB/STRSZ, SYMTAB/SYMENT and RELA/RELASZ/RELAENT tags.
Use the SysV hash table's bounded symbol count, without following guest hash chains;
build one ordered export index instead. Reject DT_NEEDED, PLT/lazy binding and
other tag groups. All modules still require an initialized executable entry in
this fixture profile. Bias preserves page and p_align congruence; static ET_EXEC
images retain the existing API and cannot be rebased.

Before allocating, validate aggregate budgets, nonoverlapping module loads, symbol
bindings, and all patch values. Then allocate a fresh private Memory, initialize all
modules, apply patches and finalize protections. Expose one loaded program only
after every step succeeds. This is atomic publication of a new process image, not
runtime loading/unloading into an already running process.

Caps: 64 modules, 64 dynamic records/module, 4,096 symbols and relocations/module,
64 KiB strings/module, 128 bytes/name; also 4,096 aggregate symbols/relocations and
64 MiB aggregate file/logical-memory bytes. Validate before allocation/traversal.
For H loads, S symbols and R relocations, use sorted ranges and BTreeMap lookups:
O(H log H + S log S + R log H + R log R + R log S) planning time, with name
comparisons bounded at 128 bytes, O(H + S + R) metadata, and no recursion.
Materialization adds O(M + (H + R) log H) time for M bytes and O(M) backing storage.

## Linking API and explicit exclusions

`Image::parse` preserves the original static profile. `Image::parse_relocatable`
selects ET_DYN with an explicit guest load bias. `load_program` takes those parsed
images in caller order and returns one `LoadedProgram`; its module descriptors
reference the same `Memory`. The single-image `load` API delegates to this path.
There is no host pointer conversion, native execution or implicit file lookup.

Supported relocation numbers are 0 (canonical all-zero NONE), 1 (64), 6 (GLOB_DAT)
and 8 (RELATIVE). Unaligned eight-byte writes are valid, including in BSS, but each
must fit a single writable load and cannot overlap another relocation. A zero-size
RELA group has no pointer to dereference. GLOB_DAT ignores its addend by ABI rule.
All arithmetic producing addresses/values is checked; no wrapping fixups.

The synthetic symbol profile requires an all-zero null symbol, nonempty byte names
of at most 128 bytes, GLOBAL binding, default visibility and OBJECT or FUNC type.
Undefined symbols have zero value and size and must resolve even when unused.
Definitions must fit a load (functions additionally fit initialized executable
bytes). Zero-size definitions still require an address inside the load. Duplicate
definitions fail instead of applying an interposition policy. Section indices are
only definition markers in this sectionless profile; reserved indices reject.
SysV hash counts and indices are bounded; chains are never followed or used for
lookup, so their topology does not affect correctness or complexity.

Dynamic records must terminate; trailing records must be zero. Required tag groups
are complete and unique. PT_DYNAMIC must describe the same initialized file region
through both its offset and VA, not just another region containing equal bytes.
DT_NEEDED, PLT/JUMP_SLOT, symbol versions, weak/local/absolute/common symbols, IFUNC,
TLS, constructors, REL/RELR, console containers, shared-library entry conventions
and runtime module loading are outside this fixture profile and remain future work.

## Linking validation results

Implementation `c2c5bd45`, additional growth coverage `957e6689`, Windows x86-64
MSVC, Rust 1.98.1. No external dependencies or unsafe code were added. Publication
and merge remain deferred; #17 is incomplete.

| Check | Result |
| --- | --- |
| Workspace fmt, check, build, all-target Clippy with `-D warnings` | Pass |
| Workspace debug / release tests, locked and offline | 371 passed, 0 failed, 3 ignored GPU tests in each profile |
| Loader tests, included above | 39 passed: 19 original plus 20 linking tests |
| Synthetic replay and status smoke checks | Pass; guest execution still explicitly unimplemented |
| Dynamic fixture truncations | All 8,984 shorter prefixes rejected |
| Dynamic/table/symbol/relocation mutations | 10,000 deterministic mutations parsed twice; accepted plans also attempted in Model storage |
| Compiled deliberate faults caught | Eight: copy, protection, budget, symbol type, GLOB_DAT value, target permission, file/VA agreement, overlapping fixups |
| Native guest execution, actual GPU publication, title boot/performance, Linux runtime | Untested |

Both Model and Host storage verify the exact RELATIVE/64/GLOB_DAT words, negative
addends, ignored GLOB_DAT addends, unaligned BSS writes, imported guest addresses,
read-only code and alias-visible content versions. The existing static tests still
check independently specified bytes, zero tails, protections and storage counts
through the refactored single-image API. No successful return contains a partially
linked image. Existing-memory preservation is tested on plan failures; injected OS
allocation/protection failures remain covered only by memory-backend tests and the
private-owner cleanup design, not an exhaustive loader fault-injection campaign.

Growth evidence uses exact counts instead of timing thresholds:

| Input growth | Backings / mappings | Logical memory bytes |
| --- | --- | --- |
| 16 / 256 / 4,096 relocation records | 2 / 2 each | 131,280 / 133,200 / 163,920 |
| 16 / 256 / 4,096 symbol records | 2 / 2 each | 4,775 / 12,935 / 143,495 |
| 2 / 8 / 64 modules | 4 / 4, 16 / 16, 128 / 128 | 262,312 / 1,049,272 / 8,394,232 |

Relocation cases verify every word and exactly one version increment per write.
Symbol cases use distinct names and enforce the aggregate cap including null
symbols; module cases resolve each import against the last module's export.
These establish bounded storage and deterministic results, not measured title
performance. Independent review remains required before any merge.

The later [Windows execution boundary](EXECUTION_BOUNDARY.md) supplies audited
authored-fixture execution, ABI/register checks, callbacks, explicit fixture TLS,
fatal worker reporting and shutdown evidence. Console-format linking and general
native-pointer translation remain outside that profile. Neither subsystem establishes
Vulkan coherence or target-title execution.

`load_program_with_imports` now accepts explicit function-import tokens, validating
bounded names, unique names/addresses and nonoverlap with loaded memory. Tokens are
guest addresses, not native pointers; the executor must bind them to real audited
services. External and guest symbols share the aggregate symbol cap. The process
Memory retains the supplied capped budget so runtime/TLS allocations can use the
same canonical address space after loading; initialized storage counts are unchanged.

The later [module-container reader](MODULE_CONTAINERS.md) adds non-executing
structural inspection and a bounded plaintext provenance profile before these
ELF APIs. Its redacted `inspect-module` command keeps payload availability separate
from ABI/linking support and never invokes the executor.
