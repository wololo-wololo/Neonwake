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
