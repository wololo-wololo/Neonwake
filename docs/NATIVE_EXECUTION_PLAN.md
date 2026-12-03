# Native pointers and canonical guest stacks (#64)

Research and implementation decision, 3 December 2026. Baseline 363b62c7,
including accepted main 80b7bbcf. This extends CPU_PROVIDER_PLAN.md; it does
not reinterpret its checked-copy evidence as native execution.

## Findings

Canonical host storage already uses shared sections/memfds. Its host-selected
views and CpuEpoch ownership can be retained; a second guest allocator would
break alias identity. NativePagePlan proves complete page runs but does not
reserve them. Windows requires granularity-aligned reservation envelopes and
exact owned placeholders for page-aligned section replacement. Linux must use
MAP_FIXED_NOREPLACE (and verify the returned address), never MAP_FIXED over an
unowned range. All guest data aliases remain NX.

The existing fixture translator executes on a host stack. Its CALLs store host
return PCs and its helpers spill host state below RSP. Switching physical RSP
alone would corrupt/expose the canonical guest stack. Also, mapping guest VAs
does not sandbox native address calculations: an unchecked operand could reach
host metadata. The safe public MemoryPort trait cannot supply unsafe promises.

Select checked instruction execution with explicit logical registers/RIP/RSP
for general stacks, using the existing iced-x86 decoder. Calls/returns, arbitrary
stack frames and ordinary data operands use canonical memory, with logical guest
return PCs. Rust helpers and service waits remain on the host stack. The exact
native provider supplies real fixed-address pointer loads/stores through this
same checked interface. This is native-pointer-backed interpreted execution,
not an uninstrumented native JIT or a throughput claim. The older fixture runtime
remains available under its original, narrower contract.

## Implementation sequence

1. Add independently authored fixed section/memfd mappings to nw-host. Reserve
   bounded envelopes without replacing foreign mappings; split only placeholders
   owned by the operation. Retain every mapped view/backing until cleanup. Keep
   primary and cleanup diagnostics. Test OS collisions, aliases, offset pages,
   every partial failure, permissions and exact bytes.
2. Extend canonical CPU epochs with a concrete exact-native address space. Model
   storage rejects this mode. Activate all aliases only during CPU ownership,
   revoke them before sealing, and retain/quarantine ownership after uncertain
   protection/cleanup. Raw pointer access is explicitly unsafe and scoped, with
   no escaped use, no conflicting Rust references and joined workers even on
   unwind. Ordinary safe host views are excluded by short-lock ownership gates;
   no lock spans the native callback. Safe pointer copies are synchronous.
3. Use the existing coordinator's roster, sealed service copies and GPU phase.
   ExactNative is an explicit provider mode/evidence kind. Fresh epochs revoke
   previous access; topology edits require an empty roster and release exact
   reservations. CPU readmission still requires actual GPU publication and a
   fresh healthy drained scheduler. Unknown completion cannot release ownership.
4. Add an instruction executor with checked effective addresses, width, guest
   permissions, logical stack/call/return state, integer registers and control
   flow. Poll every step and enforce a configurable instruction budget. Reuse
   code read pins and executable segment bounds; decode on demand rather than
   requiring a complete fixture function list. Imports and callbacks reuse the
   coordinator with actual canonical stack arguments and return addresses.
   Support ordinary scalar stack/data forms and indivisible atomic operations
   through a single port transaction. Unsupported instructions and cross-mapping
   partial-progress forms stop before side effects; never split an atomic.
5. Validate both providers against independent instruction/byte oracles, then
   exact-native CPU -> Vulkan -> CPU on hardware. Include guard pages, readonly
   aliases, stack pivots/red zone, nested/indirect calls, service stack writes,
   cancellation, stale code, remap, late writers, failure injection and mutations.

## Safety and costs

No Rust reference aliases guest storage. Unsafe pointer operations stay in
nw-host and their bounds, allocation provenance, initialized bytes, permission,
ownership and lifetime proofs must name the enforcing code. Safe generic ports
cannot grant a raw native capability. Leaking a capability must retain ownership;
unproved native termination cannot be converted into a successful seal.

Reserve metadata before OS mutation. Bound mappings at the existing 4096 limit;
group reservation envelopes in sorted order. Planning/storage is O(M), backing
gate ordering O(B log B); each activation/seal is O(M+B), excluding OS work.
Instruction fetch/operand lookup is O(log M + width) with bounded (15-byte) decode;
call depth uses guest memory, not recursive Rust calls. Measure 1/8/64 aliases
and three working-set sizes, reservation/protection counts, publication counts,
allocation/transfer bytes and wall time. Allocations are not physical residency.

## Primary references

- [MapViewOfFile3](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile3),
  [VirtualAlloc2](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualalloc2),
  [VirtualFree](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualfree):
  owned placeholder reservation, split/replacement and cleanup contracts.
- [Linux mmap](https://man7.org/linux/man-pages/man2/mmap.2.html): shared aliases,
  nonreplacement and old-kernel exact-address verification.
- [AMD64 APM volume 3](https://docs.amd.com/v/u/en-US/24594_3.37): effective
  addresses, register widths, stack/call/return and locked instruction semantics.
- [x86-64 psABI](https://gitlab.com/x86-psABIs/x86-64-ABI/-/blob/master/x86-64-ABI/low-level-sys-info.tex):
  register arguments, entry alignment, stack arguments and the red zone.
- [Rust undefined behavior](https://doc.rust-lang.org/reference/behavior-considered-undefined.html):
  data races, pointer validity, references and calling conventions. Rust remains
  pinned to 1.98.1. Existing iced-x86 1.21.0 is retained; no donor code copied.

Independent review covers architecture, unsafe obligations and costs. Run
format/check/build/Clippy, debug/release, 100 repeated contention/shutdown cases,
compiled mutations and exact-head Windows/Linux CI. Actual GPU and native OS
evidence are reported separately from model tests. This work does not by itself
establish complete x86 coverage, target-fit, startup or playability. No private
input or title execution is needed for these authored acceptance cases.
