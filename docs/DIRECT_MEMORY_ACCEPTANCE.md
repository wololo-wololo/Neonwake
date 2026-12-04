# Direct-memory acceptance gaps (#131)

This document audits the first acceptance item of #131 clause by clause and
records the plan for the remaining gaps. The clause matrix and plan were
written before the code changes; the sections marked "Result" record what
the tests then showed. The services and their qualified rules are in
[DIRECT_MEMORY.md](DIRECT_MEMORY.md). Everything here is an authored,
synthetic check. It does not show that the target title starts or plays.

> Authored allocate/map/alias/write/unmap/release tests preserve one backing
> identity, reject stale/double/foreign ownership and prove failure rollback.

## Base

This branch composes, unchanged and by merge commits:

- #187 (`e965d272`): a unit test of the `VirtualQuery` foreign-mapping refusal.
- #191 (`97eedaad`): among other audit fixes, contended topology edits stop
  with a typed `Busy` and no canonical change (`Vm::apply` probes removed
  aliases first and maps a mid-edit `Busy` to a refusal after restoring).

Both change the same memory-service files this work changes, so review them
first: #187, then #191, then this branch.

## What a failure means to the guest

The services return a console code or stop the session. The rules below were
checked against public sources; none is a console measurement.

| Failure | Guest observes | Evidence for "no partial change" |
|---|---|---|
| `EINVAL`, `EACCES`, `ENOMEM`, `EAGAIN`, `ENOTSUP` | `0x80020000 + errno` in RAX; the call made no change; later calls see the earlier state | FreeBSD `vm_map_protect` checks every entry before clipping or changing any; `vm_map_insert` with the exclusive check returns `KERN_NO_SPACE` (`ENOMEM` via `vm_mmap_to_errno`) before inserting. An independent emulator's typed-protect validates every entry (flexible entries are `ENOTSUP`) before it clips or changes anything, and its no-overwrite map returns `ENOMEM` before inserting. Its direct allocator answers `EAGAIN` when nothing fits. |
| Unmap of holes | success, holes stay holes | FreeBSD `vm_map_delete` and the emulator's delete walk entries without a hole check. |
| Session stop (`UnsupportedProfile`, `Limit`, `Busy`, `Memory(..)`, `StaleCapability`) | nothing: the guest never continues | Not a console behaviour. The provider stops instead of guessing. The host must find canonical memory as it was before the call, with no backing leaked. |
| errno variable | not written | The emulator's kernel calls do not set errno (only POSIX wrappers do). Not established for the console, so no caller may rely on it. |

Two points where sources disagree stay refused, as before: the emulator
releases still-mapped direct memory by unmapping it silently, and a public
console report admits a second live mapping of the same pages. Both stop the
session here.

## Clause matrix

"Main" is `cc79ac10`. "Composed" is #187 and #191. Entry points are the 13
services of the family.

| Clause | Before this branch | Gap | This branch |
|---|---|---|---|
| allocate | guest test allocates through `DirectAllocate`, `DirectAllocateMain`; `EAGAIN`/`EINVAL` codes | host byte capacity during allocation not tested end to end | `DirectAllocate` past `Memory` capacity stops with `Memory(Capacity)`, allocates nothing, writes no output |
| map | guest test: reserve, fixed map into the reservation, typed map, flexible and named flexible maps | — | used by every new test |
| alias | guest test re-maps pages after unmap and reads earlier bytes | the backing identity of each alias, and of split pieces, is never checked | one test checks every alias and split piece resolves to the allocation's one backing at the matching offset, with one shared content version, and that no shadow bytes are allocated |
| write | guest instructions write through a mapping | — | writes before every failure are read back after it |
| unmap | partial and whole unmap, holes | double unmap not tested | second unmap of the same range returns `0` and changes nothing |
| release | release frees the backing | release while another owner maps the backing outside the arena | stops with `Memory(BackingInUse)`; the allocation, its backing and the other owner's mapping stay |
| one backing identity | mechanism tests | see alias | see alias |
| stale | released range: map and double release stop | a canonical alias removed or re-protected by another owner is not detected; `VirtualQuery` reports the removed alias as mapped (**defect**), and edits fail as terminal edit errors | `Vm::audit` checks the converse too: every area's alias must be in the table with its backing, offset and protection. Every audited entry point stops with `UnsupportedProfile` and no change |
| double | double release, second live mapping, no-overwrite `ENOMEM` | typed map of a released range; no-overwrite reserve over a reservation | both stop with no change |
| foreign: other address space | `DirectSize` only | other entry points | all 13 entry points stop with `StaleCapability` before any change |
| foreign: mapping in the arena | mechanism audit; #187 query unit test | not end to end | each audited entry point (reserve, map, typed map, flexible, named, unmap, protect, typed protect, query) stops with no change; allocate, size and release do not consult the arena and keep working |
| foreign: native port | map and flexible map refused | other entry points | allocate, size, reserve, query, reservation-only unmap and release work natively; every alias edit stops with no change and frees a flexible backing it made |
| refusal before any change: guest errors over several areas | single-area errors | multi-area ranges | planning refusals, not rollbacks: typed protect across direct + flexible is `ENOTSUP` with the direct part unchanged and still writable; no-overwrite over a hole + mapping is `ENOMEM` with the hole still a hole |
| rollback: `Busy` before any step | mechanism (#191); session test with a pinned table on a fresh map | edits that remove aliases | a protect that would split an alias, and a fixed map over an area, with a pinned table, stop with `Busy`, no change, handle and bytes kept, made backing freed |
| rollback: another owner's lease | mechanism (#191) | is it reachable from a guest call? | **Result:** it depends on the lease. One that conflicts with the CPU epoch (a read lease on a read/write alias) keeps the coordinator from resuming guest execution, so no guest call meets it; once released, the same edit runs. One that does not conflict is reachable: a read lease on a read-only alias the guest unmaps stops it with `Busy` at the probe, handle and state kept; a write lease through a no-access alias stops a map of that backing with `Busy` at its first step |
| rollback: failure after earlier steps | mechanism (#191, `failed_apply_restores_every_alias_and_area`) | end to end | **Result:** reachable and tested. A fixed direct map over the second page of a flexible area, while another owner read-leases the direct backing through a read-only alias outside the arena, unmaps the area and maps its kept first page before the direct map meets `Busy`. `apply` restores the whole area (backing, offset, protection, bytes), the session stops with `Busy`, canonical memory stays open and nothing leaks. A second trigger (a backing another owner freed) is now refused before any step; see below |
| rollback: capacity | mechanism caps | end to end | area cap (`Limit`), canonical-table cap (`Limit`, made flexible backing freed), flexible budget (`UnsupportedProfile`), held-backing cap (`Limit`) and `Memory` byte capacity for a flexible backing (`Memory(Capacity)`) each stop with no change |
| refusal before any change: protection | single-area refusals | multi-area | a planning refusal: protect across direct + reservation stops (`UnsupportedProfile`) with the direct part unchanged |
| rollback: partial unmap | mechanism | end to end under failure | a fixed map over part of a flexible area, refused for a freed backing: the whole area keeps its handle, backing and bytes |
| rollback: flexible-backing creation | native refusal frees it; #191 pinned-table test | capacity at creation; refusal after creation | capacity before creation, and the table-cap refusal after creation, both leave allocated bytes unchanged |
| rollback: restore failure, host failure at a later step | terminal by contract | not reachable deterministically | unchanged; documented as a limit (see below) |

## Failure points inside one edit

`serve` runs: decode, plan (guest checks, then capacity and budget checks,
then flexible backing creation), audit, output check, then `apply` inside
`Coordinator::edit_service`, then the output write. Inside `apply`, the only
canonical operations that can fail are:

- the probe lease of a removed alias (`Busy`, `StaleMapping`);
- `Memory::unmap` (`Busy` from a table pin or a busy backing);
- `Memory::map` (`Busy`, `Overlap`, `OutOfBounds`, `UnknownBacking`, a host
  view failure). `map` never fails for byte capacity: backings are created
  before the edit.

`Overlap` cannot arise after a passing audit unless another thread maps into
the arena during the edit. `OutOfBounds` would be an engine defect. A table
pin or busy backing that appears during the edit is a race with an owner
outside the coordinator.

**Result.** Two triggers for a failure after earlier steps were tried end
to end; a third kind (host failures) was examined but cannot be arranged by a
test:

- A `Busy` map of a backing another owner leases. Whether a guest call can
  meet it depends on the lease. `resume` refuses only leases that conflict
  with the CPU epoch's own reservations, which cover only backings with a
  CPU-accessible alias: a write lease or pending publication on a backing
  with a readable alias, and any lease on a backing with a read/write alias.
  With one held, guest execution never resumes. A read lease on a backing
  whose aliases are at most read-only, or any lease on a backing whose
  aliases are all no-access (GPU-only), does not conflict, so the guest runs
  and meets it. Tests cover a read lease met at the probe of an alias the
  guest unmaps and a write lease through a no-access alias met at a map's
  first step. When the leased backing is the one a fixed map over part of
  a flexible area maps, `apply` has already unmapped the area and mapped its
  kept piece. It undoes the piece and maps the whole area again; the edit
  becomes a `Busy` refusal, canonical memory stays open, and the test finds
  the area at its old backing, offset, protection and bytes, no address
  written and only the area's own backing allocated. A pinned table is also
  reachable, but it fails the first canonical step.
- `UnknownBacking`: another owner frees the backing of a direct allocation
  that has no mapping, then the guest maps it with a fixed map over part of
  a flexible area. The flexible area was unmapped and its kept piece mapped
  before the map failed. `apply` restored the area, but a failed edit other
  than `Busy` is terminal and the coordinator shut canonical memory down
  (`Shutdown` on every later access). That is safe (no partial topology is
  ever used) but ends the address space for stale state that can be detected
  beforehand. The audit now checks that every backing a change maps still
  exists with room for the area, so this case is refused before any step
  with memory intact.
- Host failures at a later map step stay terminal: a host view of a backing
  that cannot be made on the host backend (`Error::Host` from the storage
  view), or exhausted mapping identities. Neither can be arranged
  deterministically by a test, and a failed restore after them is terminal
  too. Both shut canonical memory down rather than leave a partial topology.

## Defects found

1. `Vm::audit` checked that each canonical mapping in the arena is one of the
   service's own aliases, but not the converse. If another owner unmapped one
   of the service's aliases, or changed its protection, `VirtualQuery`
   reported the area with its old range and protection, a fabricated success
   over missing memory, and other calls answered over the stale state (the
   test saw a reservation answered `0`). Edits of that area failed inside
   `apply`, which is terminal.
2. A map of a direct allocation whose backing another owner freed failed
   inside `apply` after earlier steps, shutting canonical memory down.

The audit is now two-sided and checks the backings a change maps: every
in-arena mapping must be the area's own alias with the area's backing,
offset and protection, every mapped area must be found, and every backing to
map must exist with room for the area (`Memory::backing_size`, a new
O(log B) query that grants no byte access). Each case stops the session with
`UnsupportedProfile` before any step. The backing, offset and size
comparisons are internal consistency checks. Cost: O(M(log N + log A) + N +
k(log A + log B)) for M mappings, N areas, A allocations, k inserted areas
and B backings, against O(M log N) before.

## Ports

Tests run on the checked-translated port, which supports topology edits. The
native (exact-address) port refuses every alias edit before any change; the
tests cover what it supports and that refusal. Native edits remain an open
limit (DIRECT_MEMORY.md).

## Still open

- Console measurement of any of the rules above.
- Editing memory the GPU still owns (#142); the ignored test from #191 stays.
- A host failure at a later step of an edit, or a failed restore, is
  terminal and shuts canonical memory down; no deterministic test arranges
  one, and nothing makes a restore fail in any test. Only the general rule
  that a failed edit is terminal is tested. The `Busy` restore after earlier
  steps is covered end to end.
- Release of an allocation whose backing another owner freed stops with
  `Memory(UnknownBacking)` and keeps the record; it is not refused as stale
  ownership first.
- Native topology edits.
