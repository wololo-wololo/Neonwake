# Memory contract (#18)

## NW-03 mapping-table epochs

`snapshot_mappings(limit)` returns a bounded sorted immutable mapping table with
canonical identities, offsets, permissions and generations. It holds no metadata
lock across calls. Map/unmap/protect fail Busy until the last snapshot drops;
shutdown closes admission and returns Busy while a table is still pinned.
byte access still needs separate leases or publications. Pending map/protection
edits reject snapshot construction. See [first-access backing](FIRST_ACCESS.md)
for GPU ownership, table lifetime, limits and acceptance evidence.

## NW-21 publication extension

`try_lease_read` acquires shared ownership without waiting. A lease also exposes
its mapping's canonical backing offset, pinned by that ownership.
`begin_publication_ranges` reserves 1-64 disjoint ranges through aliases of one
backing, sorted by backing offset. Every mapping, range, permission and expected
version is checked before ownership changes. `Completion::publish_ranges` checks
all lengths before copying, preserves holes and increments the backing version
once. Exclusion lasts through all copies. A host failure during copying leaves
the operation pending; callers must stop the affected session rather than claim
rollback or publish partial success. Existing single-range methods delegate to
this protocol. Preparation/commit cost is O(r log m + b) for r ranges, m mappings
and b copied bytes, with r <= 64, and O(r) metadata. These tokens still do not
prove actual GPU completion.

## #111 host import windows

`CpuLease::host_import(range, alignment, expected_version)` maps a separate OS
window (`nw_host::HostWindow`) of a read lease's mapping, for a device to import
by address. The window is the range widened to multiples of `alignment`, and
must lie inside the leased mapping's part of the backing. It fails with
`OutOfBounds` otherwise, `Conflict` for another version, `Permission` without
access, and `InvalidOperation` for a write lease, a bad alignment or the Model
backend. The import takes its own read reservation, so until it drops, no
writer, publication, protection change, unmap, free or shutdown can proceed,
even after its lease drops. Its owner frees the imported device memory first,
then drops the import. It takes only the backing's access lock and is O(1),
plus one OS mapping. It exposes a raw address that this crate never
dereferences, and no slice. The OS window is read-write because a measured
driver rejects importing read-only pages; safe code has no write through it.
Only the #111 measurement uses it. The scheduler does not import; see
[host memory import](HOST_MEMORY_IMPORT.md).

`nw-memory` is the canonical CPU memory service. Memory::new uses actual shared OS
storage through nw-host; with_backend(Model) uses Vec storage with the same ownership
implementation. Both run the same tests. Neither consumer nor Vulkan is a
dependency. See [validation](ISSUE_18_VALIDATION.md) and [kernel services](KERNEL_CONTRACT.md).

## Identity, bounds and mapping

GuestVa is a guest address, never a host pointer. BackingId and MappingGeneration
are opaque, process-unique, non-reused identities. Mapping is an extent/generation
handle. Operation identities remain private to single-owner tokens. Content versions
are checked monotonic u64 counters; they are not mapping identities. Fixtures use
logical IDs and recreate runtime identities on replay.

Ranges are checked, half-open and nonempty. Zero-length mapping and CPU copy
operations return EmptyRange. Overflow, capacity, permission, stale/foreign mapping,
unknown backing, contention, shutdown and OS failure have distinct results.
No invalid extent is clamped. Backing capacity is charged once; aliases share bytes.

Nonoverlapping guest mappings are indexed by start in a BTreeMap. Single-mapping
resolve is O(log n), allocates nothing and does not grant access. A later lease must
still validate its generation. Exact address-based copies span adjacent mappings;
they validate every segment, permission, version increment and access reservation
before copying. Holes, inaccessible segments, stale entries and contention leave
bytes/output unchanged. Destination aliases are written in increasing guest-address
order; if they overlap in backing storage, later segments win. A transaction bumps
each affected backing version once, under the lock that ends its reservation. If
one of those locks is poisoned, the write returns Poisoned even though its bytes
were written and its other backings' versions advanced. A copy within one
mapping allocates nothing. It takes the address-space lock once, its backing's
access lock twice (reserve, then release) and its view and storage locks once
each. It needs no preflight, because its one copy fails before it changes a
byte. Copies that span mappings allocate four small vectors (segments, backings,
backing locks and view locks) and preflight every view before the first copy.
Reusable CpuLease copies do not allocate after backing creation.

One backing owns one Windows unnamed page-file section or Linux close-on-exec
memfd. Each alias maps only the window that holds its range, at a host-selected
address. The window starts at the OS allocation granularity (normally 64 KiB on
Windows, one page on Linux), and the view keeps the offset of its range within it.
This supports unaligned aliases without copying. The cost of mapping, protecting and
unmapping, and the address space used, depend on the size of the alias, not its
backing. Guest mappings never replace an existing host address range.

None/Read/ReadWrite are real OS protections on independent host views, as well as
checked-copy permissions. No executable/RWX profile is provided. Logical subranges
and padding remain inaccessible through the memory API; adjacent guest permissions
do not imply a native, contiguous guest address layout. OS protection is page sized.

stats() separates requested logical bytes (including allocation reservations),
rounded storage extents, summed mapped virtual extents and pending operations.
It does not invent resident/committed physical-byte counts: Linux overcommit and
page residency require separate OS telemetry. Model aliases have no mapped OS extent.
Create/map/protect reserve metadata, perform the OS call without the address-space
lock, then commit or roll back. The exception is an OS protection call that fails:
some pages may already have changed, so the mapping allows no access until a later
change succeeds. Drop is best effort; nw-host also exposes consuming
close operations that return OS errors. Closing a backing with live owners returns
WouldBlock; it consumes only that owner, leaving views valid.

## Ownership and lock order

Lock order is address-space metadata, then backing access locks in BackingId order,
then view/storage locks. Never acquire address-space metadata while holding a
backing/view lock. Both exact-copy paths follow this order. Bulk copies release
address-space and backing metadata locks; owned leases or temporary copy
reservations exclude conflicting access instead.
Copies that only read can overlap, even through the same view. Writes, protection
changes and native access are exclusive.
Disjoint backings have independent storage locks. No callback, file I/O, kernel
wait or external producer runs while memory metadata locks are held.

CpuLease owns an Arc pin and may move between host threads. Read leases coexist;
exclusive leases serialize CPU read-modify-write transactions across all aliases.
lease/lease_read wait for conflicting CPU leases; try_lease returns Busy.
Each release wakes at most one waiting thread. A reader that gets its lease, or a
woken thread that gives up, passes the wake-up on. Protection changes, unmapping,
finished publications and shutdown wake every thread. Waiting threads have no
guaranteed order.
External ownership and protection changes return Busy immediately. Do not retain
a CPU lease while waiting for another operation that needs that backing. Exact
copies never wait while owning another backing. Exact reads share a backing with
other reads; exact writes need exclusive access. Both return Busy on a conflict.
Publication checks its mapping's protection after the backing is known to be idle,
so a concurrent protection change can't be missed. Unmap/protect/free never implicitly
wait for CPU or producer work. Poisoned locks fail explicitly.

Invalidation is per backing: every write through any alias increments its one
content version, so any snapshot of that backing becomes stale. This is always
correct but can over-invalidate a large shared backing. There is no byte-range
version or dirty-interval tracking until a measured consumer needs it (#37); a
snapshot's identity still includes its own byte range.

## Publication and shutdown

Available -> unsubmitted Publication -> submitted Completion -> publish or confirmed
cancellation -> Available. A publication records mapping, backing, exact produced
extent, expected content version and private operation identity. One outstanding
producer per backing excludes every CPU alias; at most 1,024 operations may be queued.
The caller supplies staging bytes; the service does not allocate unbounded producer
buffers. Invalid length/version or duplicate completion cannot mutate guest memory.
Only the declared bytes are copied; neighbors survive.

Dropping unsubmitted Publication cancels it. Dropping submitted Completion does
**not** complete/cancel work: the operation remains visible and prevents retirement.
The token is not Clone. Completion methods require exclusive token access and reject
reuse. Different backings may complete in any order. Actual completion evidence is
the producer's responsibility; the deterministic test producer stages bytes and gives
its one completion authority to its worker. No device pointer is exposed. Vulkan
fence/timeline validation belongs to #22 and must precede calling publish/cancel.

Shutdown rejects new work and wakes CPU waiters, then returns Busy while any lease,
allocation reservation, mapping reservation or publication remains. Existing owners
may finish/cancel/release and retry shutdown. Successful shutdown releases views
before backing handles, outside metadata locks, and is idempotent. A host view is
unmapped at most once: if the OS reports a failure, the view is leaked, not retried. Dropping the
service cannot create a native use-after-free: native/device pointers are not part
of its safe API. A lost submitted authority intentionally has no force-retire escape.

## Native access and faults

Safe memory APIs only copy; they never return Rust slices over guest-controlled
storage. nw-host::View::with_pointer is an unsafe synchronous adapter with bounds,
protection, no-alias/reentry and no-pointer-escape requirements. It owns the view and
locks all aliases for the callback. A returned pointer must not be used afterward;
native workers must stop before callback return. The future loader needs its own
validated mapping/pinning adapter before exposing native guest execution.

Native faults are currently fatal. On Windows, `nw-host::fault::FaultHandler` is the
only installed OS handler, for disposable worker processes: it ends the process with a
fixed exit code per fault kind and never allocates, formats, locks, waits or resumes.

The preallocated single-slot fault mailbox (`nw-host::fault::Mailbox`) stays as the
transport for a future recovering handler. It uses only target-supported atomics and
never allocates, formats, locks, waits or calls the kernel in record(). Nested/full
recording sets a sticky overflow flag; overflow invalidates recovery. A recovering
runtime drains the record and uses validate_fault to recheck address and generation.
Old records cannot select a replacement mapping. Context parking and resume/retry
rules are still unimplemented; resuming an unchanged faulting instruction stays
forbidden.

Fatal process OOM during Rust bookkeeping is not represented as a recoverable host
allocation error. Explicit backing allocation failures are recoverable and tested.

## Checked CPU epochs (#64)

`Memory::begin_cpu_epoch` reserves the frozen table by canonical backing while
`CpuEpoch` resolves each access through its own alias permissions and window.
Explicit sealing publishes one conservative version per writable backing;
unsealed drop closes admission. The API exposes checked synchronous copies only.
See [CPU epochs](CPU_EPOCHS.md) for failure semantics, bounds and integration gates.
