# Direct and flexible memory services (#131)

This document records the qualified subset of the console's direct-memory,
flexible-memory and virtual-range services that Neonwake implements over
canonical memory, the evidence behind each rule, and what stays refused.
Public wording only: no title-specific value, identifier or call site appears
here. These are authored, non-title checks. They do not show that the target
title starts or plays.

## Model

The services live in `crates/nw-exec/src/services/vm.rs` (mechanism) and
`vm_calls.rs` (guest ABI and qualified rules). They run in the `Dispatcher`
when it is given a `Vm` with `Dispatcher::with_memory`; without one every
memory service stops the session with `UnsupportedProfile`.

- **One canonical backing per direct allocation.** `DirectAllocate` creates
  exactly one `nw_memory` backing for the allocated physical range. Every
  guest mapping of any part of that range is an alias of that backing
  (`Memory::map` at the matching offset), so a write through one alias is
  read through every other with one ordered content version. There is no
  shadow copy, no per-mapping allocation and no host-side cache.
- **Flexible memory** gets one fresh, zero-filled backing per map call.
- **Reservations** hold addresses with no backing and no access.
- **The arena.** A `Vm` owns one guest address window, given explicitly in
  `VmConfig`. Construction refuses a window that already holds a mapping.
  Nothing outside the window is ever mapped, unmapped or protected by these
  services, so the image, stacks, TLS and code of live participants never
  change under them.
- **Topology edits while threads are parked.** A call that adds, removes or
  re-protects an alias runs through `Coordinator::edit_service`: the sealed
  epoch's frozen table is released, the change runs as one transaction
  (`Vm::apply`), the space is frozen again and the sealed token moves to the
  fresh epoch. Unlike `refreeze`, parked, blocked and reserved participants
  stay live, which is safe only because the edit is restricted to the
  service-owned arena and because the checked-translated port lends no
  pointer and keeps no native view across a seal. The native (exact-address)
  port refuses with `UnsupportedProfile` before any change; the session then
  stops. Reservation-only changes need no edit.
- **Rollback.** `Vm::apply` unmaps removed aliases, maps inserted ones and
  only then commits its area table. If any step fails, every alias it touched
  is restored to the same backing, offset, range and protection (a fresh
  mapping generation), a backing created for the change is freed and the
  error is returned. A failed edit, or a failed restore, ends the session:
  `edit_service` treats a callback error as terminal.
- **Check, then change, then write outputs.** Every guest-visible check runs
  before any change. An output pointer is checked writable before the change
  and written after it; a change that would touch its own output word stops
  the session instead of being undone. An unreadable or unwritable pointer is
  a guest fault that stops the session, as the console library dereferences
  it in the caller.

## Results

| Outcome | When | Guest sees |
|---|---|---|
| Success | qualified call | `0` (or the size for `DirectSize`) |
| Console error | corroborated rule | `0x80020000 + errno` as a signed 32-bit result |
| `UnsupportedProfile` | behaviour outside the subset | session stops before any change |
| `Limit` | a host cap below | session stops before any change |

Error codes follow the `0x80020000 + errno` pattern, corroborated by a
published console report for EINVAL, EACCES, EAGAIN and ENOMEM. The provider
does not set the thread's errno variable: whether these calls do is not
established, so no caller may rely on it here.

## Qualified rules

"Refused" means the session stops with `UnsupportedProfile`. Each refusal
covers behaviour that public sources contradict or never measured.

| Service | Qualified | Guest errors | Refused |
|---|---|---|---|
| `DirectSize` | returns `VmConfig::direct_size` | — | — |
| `DirectAllocate(start, end, len, align, type, *out)` | lowest `align`-aligned fit in `[align_up(start), end)` | EINVAL: negative start/end/len, len 0 or not a page multiple, align not a power of two or not a page multiple; EAGAIN: nothing fits | align ≥ 2^31; end ≤ start, end 0, end > direct size; type outside {0–9, 11, 12} |
| `DirectAllocateMain(len, align, type, *out)` | `DirectAllocate` over `[0, direct size)` | as above | as above |
| `DirectRelease(start, len)` | one whole, exact, unmapped allocation; frees its backing | EINVAL: negative or unaligned start, unaligned len | len 0; partial, spanning, unallocated, released or still-mapped ranges |
| `VirtualReserve(*addr, len, flags, align)` | reservation | EINVAL: len 0 or unaligned, unaligned `*addr`, bad align, fixed with `*addr` 0; ENOMEM: no-overwrite over a mapping | unqualified flags; nonzero unfixed hint; fixed address not aligned to `align`; outside the arena; no-overwrite over a reservation |
| `DirectMap(*addr, len, prot, flags, phys, align)` | alias of the allocation holding `[phys, phys+len)` | EINVAL: as reserve, plus negative or unaligned `phys`, undefined protection bits, CPU execute | as reserve, plus a range not inside one allocation; the two further agents' protection bits |
| `DirectMapTyped(*addr, len, type, prot, flags, phys, align)` | as `DirectMap`; type −1 or the allocation's own type | as `DirectMap` | any other type (retyping every alias is unmeasured) |
| `FlexibleMap(*addr, len, prot, flags)` | fresh zero-filled backing | EINVAL: len 0 or unaligned, fixed with 0, unaligned fixed address, undefined bits; ENOMEM: no-overwrite over a mapping | unaligned unfixed hint; nonzero unfixed hint; execute; over the flexible budget; unqualified flags |
| `FlexibleMapNamed(…, name)` | as `FlexibleMap`; name checked, not stored | as `FlexibleMap` | null, unreadable, unterminated or longer than 31 bytes |
| `MemoryUnmap(addr, len)` | page-rounded range; holes allowed; reservations removed too | EINVAL: len 0, addr below one page, wrap, end above the user range | any part outside the arena |
| `MemoryProtect(addr, len, prot)` | page-rounded; undefined bits dropped; write implies read; holes skipped | EINVAL: wrap | len 0; execute; other agents' bits; reservations; outside the arena |
| `MemoryTypeProtect(addr, len, type, prot)` | as `MemoryProtect` with the area's unchanged type | EINVAL: type −1 or 127, undefined bits; ENOTSUP: a flexible page | a type change; other unadmitted types |
| `VirtualQuery(addr, flags, *info, size)` | 72-byte record of a direct mapping: start, end, physical offset, protection, type, flags byte `0x12`, name `anon` | EINVAL: flags other than find-next, addr at or above the query end; EACCES: hole | size other than 72; outside the arena; find-next with nothing above in the arena; reservations; flexible areas; an area the console could have merged with a neighbour |

Qualified map flags are fixed (`0x10`), no-overwrite (`0x80`) and
no-coalesce (`0x400000`); any other bit is refused. Qualified protection is
CPU read/write and GPU read/write; the other defined bits (execute and two
further agents) are refused or EINVAL as listed. Memory types are only stored
and reported: canonical memory is coherent, so no type changes access or
caching here. Type 10 carries write restrictions and is refused.

### Evidence classes

- **Corroborated by a console report:** the error-code pattern, EINVAL for
  bad lengths, alignments and protections, EACCES for querying a hole,
  EAGAIN for direct exhaustion, the query record layout and its flags byte
  for direct mappings, write implying read.
- **Corroborated across independent emulators and public library code:**
  lowest-fit placement, page rounding for unmap and protect, ENOMEM for
  no-overwrite over a mapping, ENOTSUP for retyping flexible pages.
- **Refused because sources conflict or are silent:** everything in the
  "Refused" column, including partial release, unfixed hints, merged query
  ranges, flexible and reservation query bits, and over-budget flexible
  errors. Each needs a console measurement before it can be admitted.

## Host caps

| Cap | Value | Result |
|---|---|---|
| Areas per `Vm` (`MAX_AREAS`) | 2,048 | `Limit` |
| Direct allocations (`MAX_ALLOCATIONS`) | 2,048 | `Limit` |
| Non-fixed placement in a full arena | arena size | `Limit` |
| Held flexible backings (`FLEXIBLE_HELD_FACTOR`) | 2 × flexible budget | `Limit` |

A flexible backing is freed only when its last page is unmapped, so a
partially unmapped mapping still holds its whole backing. The held-bytes cap
bounds that host cost.

## Complexity

N areas (≤ 2,048), A allocations (≤ 2,048), k areas touched, M canonical
mappings.

| Operation | Cost |
|---|---|
| `DirectSize` | O(1) |
| `DirectAllocate`, `DirectAllocateMain` | O(log A + k) plus one backing creation |
| `DirectRelease` | O(log A + N) |
| `VirtualReserve` | O(log N + k); no topology edit |
| `DirectMap`, `DirectMapTyped`, `FlexibleMap(Named)` | O(log N + k) planning, O(k log M) transaction, O(M log M) refreeze |
| `MemoryUnmap`, `MemoryProtect`, `MemoryTypeProtect` | as map |
| `VirtualQuery` | O(log N) |
| `Vm::new` | O(M) |

## Binding

The thirteen services form one catalog family (family 7): a manifest binds
all of them in one exact module/library/version scope or none. Names are the
`Service` variant names listed in docs/DEPENDENCY_COVERAGE.md.

## Validation

Authored tests, all on synthetic addresses:

- `services::vm::tests` — one backing per allocation, aliases sharing bytes,
  splits, budgets, the held-bytes cap, release rules and transaction
  rollback against a foreign mapping in the way.
- `services::vm_calls::tests` — flag, protection, alignment, placement and
  page-rounding rules and the console codes.
- `coordinator::transitions::service_edit_tests` — a parked caller sees the
  alias its service mapped, the native port refuses before editing, callback
  errors and panics are terminal, foreign and stale tokens are refused.
- `machine_services::memory_services` — real guest instructions allocate,
  reserve, map two aliases, write through one and read through the other,
  query, protect, unmap, release, observe console error codes and use a named
  flexible mapping; nine unqualified calls each stop the session with memory
  unchanged; double release, mapping a released range and no-overwrite;
  faulting output pointers allocate nothing; a foreign `Vm` and a native port
  are refused.

## Not established

- Any measurement on a console of the refused cases above.
- Whether these calls set the thread's errno variable.
- Native (exact-address) sessions: topology edits are refused there. Making
  them possible needs a way to change host mappings under parked native
  participants.
- Protection changes for memory outside the arena, including loader-owned
  image ranges. Those are refused here; they belong to the image owner.
- Execute protection, the further agents' protection bits, memory-type
  changes, partial release and flexible flags beyond the three qualified
  bits.
- Real budgets: `VmConfig` sizes are explicit host choices, not console
  values.
- GPU access: GPU protection bits are stored and reported only. GPU work over
  these aliases follows the existing canonical ownership rules.
