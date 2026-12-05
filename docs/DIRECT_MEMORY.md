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
  (`Memory::map` at the matching offset), so bytes written through one
  mapping are read through any later mapping of the same pages, with one
  ordered content version, until the allocation is released. There is no
  shadow copy, no per-mapping allocation and no host-side cache. Two live
  guest mappings of the same physical pages at once are refused (see
  below), although the mechanism (`Vm::apply`) supports them.
- **Exclusive arena, bounded table.** Before every change and query the
  provider checks the canonical table both ways. A mapping in the arena
  that is not one of its own areas' aliases with that area's backing,
  offset and protection (another owner mapped there, or re-protected an
  alias), an alias an area records that is no longer mapped (another owner
  unmapped it), or a backing the change would map that no longer exists
  (another owner freed an unmapped allocation's backing) stops the session
  (`UnsupportedProfile`). A change that would exceed the frozen-epoch table
  bound (`MAX_CPU_EPOCH_MAPPINGS`) stops it with `Limit`. Both happen before
  any change. Allocation, release and the size query do not read the arena;
  release of a backing another owner still maps stops with
  `Memory(BackingInUse)` and keeps the allocation.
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
  error is returned. A `Busy` step becomes a refusal after the restore
  (below). Any other failed edit, or a failed restore, ends the session:
  `edit_service` treats a callback error as terminal and shuts canonical
  memory down, so no partial topology is ever used. After the audit, a guest
  call can meet `Busy` at the first step (a pinned table, or a lease on a
  backing it unmaps or maps) or after earlier steps (a lease on a backing it
  maps); both are tested end to end. Only leases that do not conflict with
  the CPU epoch reach a guest call: a read lease on a backing whose aliases
  are at most read-only, or any lease on a backing whose aliases are all
  no-access. A conflicting lease keeps guest execution from resuming.
  A host failure at a later map step (a host view that cannot be made,
  exhausted mapping identities) stays terminal
  (docs/DIRECT_MEMORY_ACCEPTANCE.md).
- **Memory another owner holds.** Canonical memory never waits for another
  owner. If a lease or a pending publication holds a backing the change would
  unmap or map, or another owner pins a mapping table, `Vm::apply` changes nothing,
  frees a backing made for the change and refuses with `Refusal::Busy`.
  Aliases it would remove are probed first, so usually not even a mapping
  handle changes. A `Busy` that arrives later is the same refusal once every
  touched alias is restored; the canonical bytes, backings and areas are
  unchanged, but restored aliases carry new mapping handles. `edit_service`
  then refreezes normally. The guest cannot be given an error the console
  does not return, and no caller retries a call, so the session driver stops
  and the coordinator ends failed with `Error::Busy`: a typed stop without
  side effects, not continued play. The coordinator's own GPU work never
  causes this, because a GPU phase publishes and drains before services run. Only an owner outside
  that protocol can, such as a scheduler used without a GPU phase. Editing
  while the GPU still owns the memory, as the console allows, is an open
  limit (docs/AUDIT_175_FIXES.md).
- **Check, then change, then write outputs.** Every guest-visible check runs
  before any change. An output pointer is checked writable before the change
  and written after it; a change whose altered range covers its own output
  word stops the session instead of being undone. Unchanged parts of split
  areas keep their backing, offset and protection and do not count. A
  refused change frees any flexible backing made for it. An unreadable or unwritable pointer is
  a guest fault that stops the session, as the console library dereferences
  it in the caller.

## Results

| Outcome | When | Guest sees |
|---|---|---|
| Success | qualified call | `0` (or the size for `DirectSize`) |
| Console error | corroborated rule | `0x80020000 + errno` as a signed 32-bit result |
| `UnsupportedProfile` | behaviour outside the subset | session stops before any change |
| `Limit` | a host cap below | session stops before any change |
| `Busy` | another owner holds memory the change needs | session stops; no canonical change |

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
| `VirtualReserve(*addr, len, flags, align)` | reservation | EINVAL: len 0 or unaligned, unaligned `*addr`, bad align; ENOMEM: no-overwrite over a mapping | unqualified flags; fixed with `*addr` 0 (SDK-dependent); nonzero unfixed hint; fixed address not aligned to `align`; outside the arena; no-overwrite over a reservation |
| `DirectMap(*addr, len, prot, flags, phys, align)` | mapping of the allocation holding `[phys, phys+len)` | EINVAL: as reserve, plus negative or unaligned `phys`, undefined protection bits, CPU execute | as reserve, plus a range not inside one allocation; pages already mapped elsewhere (aliasing); ACP protection bits |
| `DirectMapTyped(*addr, len, type, prot, flags, phys, align)` | as `DirectMap`; type −1 or the allocation's own type | as `DirectMap` | any other type (retyping every alias is unmeasured) |
| `FlexibleMap(*addr, len, prot, flags)` | fresh zero-filled backing | EINVAL: len 0 or unaligned, unaligned fixed address, undefined bits; ENOMEM: no-overwrite over a mapping | fixed with 0; unaligned unfixed hint; nonzero unfixed hint; execute; over the flexible budget after the change (flexible bytes a fixed map replaces count as freed); unqualified flags |
| `FlexibleMapNamed(…, name)` | as `FlexibleMap`; name checked, not stored | as `FlexibleMap` | null, unreadable, unterminated or longer than 31 bytes |
| `MemoryUnmap(addr, len)` | page-rounded range; holes allowed; reservations removed too | EINVAL: len 0, addr below one page, wrap, end above the user range | any part outside the arena |
| `MemoryProtect(addr, len, prot)` | page-rounded; undefined bits dropped; write implies read; holes skipped | EINVAL: wrap | len 0; execute; ACP bits; reservations; outside the arena |
| `MemoryTypeProtect(addr, len, type, prot)` | as `MemoryProtect` with the area's unchanged type | EINVAL: type −1 or 127, undefined bits; ENOTSUP: a flexible page | a type change; other unadmitted types |
| `VirtualQuery(addr, flags, *info, size)` | 72-byte record of a direct mapping: start, end, physical offset, protection, type, flags byte `0x12`, name `anon` | EINVAL: flags other than find-next, addr at or above the query end; EACCES: hole | size other than 72; outside the arena; a foreign mapping in the arena; find-next with nothing above in the arena; reservations; flexible areas; an area the console could have merged with a neighbour |

Map calls check their flags first, then the EINVAL rules, so an unqualified
flag always stops the session.

Qualified map flags are fixed (`0x10`), no-overwrite (`0x80`) and
no-coalesce (`0x400000`); any other bit is refused. Qualified protection is
CPU read/write, GPU read/write, and auxiliary permission metadata (`0x40/0x80`).
Auxiliary write implies auxiliary read, independently of CPU write implying CPU
read. Only CPU bits grant canonical CPU access. Auxiliary-device execution is
not qualified. Execute and ACP bits (`0x100/0x200`) remain refused or EINVAL
as listed. The auxiliary normalization follows
[AnyPS5 ReportedProtection](https://github.com/boykopovar/AnyPS5/blob/main/core/libs/prx/libkernel/DirectMemory/DirectMemory.cpp);
its [public observations](https://github.com/boykopovar/AnyPS5/blob/main/docs/dev/debt/libkernel.md)
also report combined protection `0xf2` queried as `0xf3`. Memory types are only stored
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
  "Refused" column, including partial release, unfixed hints, fixed null
  addresses (EINVAL only for newer SDKs), direct aliasing (one console
  report admits it, emulators answer EBUSY without an aliasing call),
  merged query ranges, flexible and reservation query bits, and over-budget
  flexible errors. Each needs a console measurement before it can be admitted.

## Host caps

| Cap | Value | Result |
|---|---|---|
| Areas per `Vm` (`MAX_AREAS`) | 2,048 | `Limit` |
| Direct allocations (`MAX_ALLOCATIONS`) | 2,048 | `Limit` |
| Non-fixed placement in a full arena | arena size | `Limit` |
| Held flexible backings (`FLEXIBLE_HELD_FACTOR`) | 2 × flexible budget | `Limit` |
| Canonical table after a change (`MAX_CPU_EPOCH_MAPPINGS`) | 4,096 | `Limit` |
| `Memory` capacity (set by its owner) | backing bytes | `Memory(Capacity)`, session stops |

A flexible backing is freed only when its last page is unmapped, so a
partially unmapped mapping still holds its whole backing. The held-bytes cap
bounds that host cost.

## Complexity

N areas (≤ 2,048), A allocations (≤ 2,048), k areas touched, M canonical
mappings, B live backings.

| Operation | Cost |
|---|---|
| `DirectSize` | O(1) |
| `DirectAllocate`, `DirectAllocateMain` | O(log A + k) plus one backing creation |
| `DirectRelease` | O(log A + N) |
| `VirtualReserve` | O(log N + k) planning + O(M(log N + log A) + N + k log N) audit; no topology edit |
| `DirectMap`, `DirectMapTyped` | O(N) alias check + O(log N + k) planning + O(M(log N + log A) + N + k(log A + log B)) audit + O(k log M) transaction + O(M log M) refreeze |
| `FlexibleMap(Named)`, `MemoryUnmap`, `MemoryProtect`, `MemoryTypeProtect` | as `DirectMap` without the alias check |
| `VirtualQuery` | O(M(log N + log A) + N) audit + O(log N) |
| `Vm::new` | O(M) |

## Binding

The thirteen services form one catalog family (leader `DirectAllocate`): a
manifest binds all of them in one exact module/library/version scope or none.
Names are the `Service` variant names listed in
[dependency coverage](DEPENDENCY_COVERAGE.md).

## Validation

Authored tests, all on synthetic addresses:

- `services::vm::tests` — one backing per allocation, aliases sharing bytes
  at the mechanism level, splits, budgets including replaced bytes, the
  held-bytes cap, every `Limit` cap, release rules, alias detection, change
  spans, the arena/table audit, and transaction rollback against a foreign
  mapping in the way, followed by further edits of the restored areas.
- `services::vm_calls::tests` — flag, protection, alignment, placement and
  page-rounding rules and the console codes.
- `coordinator::transitions::service_edit_tests` — a parked caller sees the
  alias its service mapped, the native port refuses before editing, callback
  errors and panics are terminal, foreign and stale tokens are refused.
- `machine_services::memory_services` — real guest instructions allocate,
  reserve, map into the reservation, write, unmap, map the same pages again
  elsewhere and read the bytes back, query, protect, unmap, release, observe
  console error codes and use a named flexible mapping; ten unqualified
  calls each stop the session with memory unchanged; double release, mapping
  a released range, a second live mapping of mapped pages, a typed map with
  another type and no-overwrite; an output word inside the changed range;
  faulting output pointers allocate nothing; a foreign `Vm` and a native
  port are refused, and the refused flexible backing is freed.
- `machine_services::memory_services::acceptance` — the #131 acceptance
  clauses end to end (docs/DIRECT_MEMORY_ACCEPTANCE.md): every alias and
  split piece is the allocation's one backing with one content version;
  every entry point refuses another address space, and every arena entry
  point refuses foreign, removed and re-protected aliases with no change;
  the native port; guest errors over several areas; double takes of
  released and reserved ranges; table pins, another owner's leases (one that
  keeps the guest from running, a read lease and a no-access write lease met
  at the first step, and one met after earlier steps, restored), a freed backing, every capacity cap and release
  of a backing another owner maps, each leaving canonical memory unchanged
  with no backing leaked.

## Not established

- Any measurement on a console of the refused cases above.
- Direct aliasing (two live mappings of the same physical pages) in a title
  process, and the aliasing-enable service.
- A host failure at a later step of a service edit, or a failed restore:
  no test arranges either. The mechanism's rollback tests restore after
  other failures, and the edit's terminal-error test covers the general rule
  that a failed edit ends the session. The `Busy` restore after earlier
  steps is covered end to end.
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
