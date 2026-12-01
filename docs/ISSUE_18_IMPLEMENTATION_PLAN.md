# Issue #18: memory and kernel services implementation plan

Status: **implementation sequence executed for the synthetic M0 foundation**,
1 December 2026. See [implementation evidence and remaining gates](ISSUE_18_VALIDATION.md),
[memory contract](MEMORY_CONTRACT.md) and [kernel contract](KERNEL_CONTRACT.md) for
the implemented API, measured limits and test results. The design below preserves
the original acceptance requirements; it does not claim #3 integration or title boot.

## 1. Outcome and completion boundary

Deliver a Rust memory/kernel foundation that can be used by both synthetic replay
and a future guest loader, with real host memory mappings, coherent aliases,
explicit asynchronous ownership, small kernel service implementations and reliable
shutdown. Windows x86-64 is the primary execution target; Windows and Linux x86-64
must run the memory and synthetic-service conformance suite.

Issue #18 implements the services and their contracts. Issue #17 owns guest image
loading, native execution, guest register/TLS transitions and installation of live
guest fault handlers. Issues #4–#6 own actual GPU residency, GPU alias coherence and
image publication. Issue #22 owns Vulkan completion and scheduling. Avoid making
#18 depend on those later consumers to pass its CPU acceptance tests.

The contract for native guest access and fault handoff belongs here; a working
console process or installed signal/exception translator does not. Similarly,
publication must be tested with a controlled asynchronous producer here; actual
Vulkan buffers and GPU completion are later integrations. These distinctions must
appear in the final issue report, not only in developer comments.

Do not close #18 merely because wrappers compile. Every acceptance row in section
11 needs executable evidence. #3's harness is still open; provide a minimal
synthetic consumer that exercises the same public APIs, agree its data contract
with the harness work, and retain the integration gate if that agreement is absent.

## 2. Current baseline and concrete gaps

PR #24 contains a useful reference model: checked nonempty ranges, canonical Vec
backings, aliases, permissions, process-unique backing/mapping tokens and copy-only
CPU leases. Six memory tests and two CLI tests passed on Windows/Linux CI at
`c44e806c8d2f261629d8caab138920c491960a9f`.

The model has deliberate limitations:

- One mutex serializes every allocation, lookup and copy, even on unrelated backings.
- Mapping overlap checks scan all mappings. There is no address-to-mapping resolver
  for loader/import callers that only possess a guest address.
- Backing storage is Vec-based; protection is an API check, not OS page protection.
- A lease is a borrowed mutex guard. It cannot represent asynchronous external work.
- A whole-backing version does not identify which byte intervals changed.
- There are no kernel thread, TLS, event, mutex, clock or filesystem services.
- Poisoning, allocation failures, OS-call failures and teardown need broader tests.

Keep the model as a differential oracle while adding the host-backed implementation.
Do not replace it wholesale before the new backend passes the same conformance suite.

## 3. Module structure and dependency direction

| Module | Responsibility | Dependencies |
| --- | --- | --- |
| `nw-host` | Owned OS memory objects/views, protection, platform handle cleanup, minimal fault-record transport | Selected platform bindings only |
| `nw-memory` | Guest address space, canonical backing identity, permissions, generations, leases, publication, retirement | `nw-host`; no kernel or Vulkan dependency |
| `nw-kernel` | Synthetic kernel objects, threads/TLS, waits, time, file handles and unsupported-service errors | `nw-memory`, narrow host helpers where needed |
| Test consumers | Replay-style producer/consumer and loader-style map/relocate/protect/read flow | Public `nw-memory` and `nw-kernel` APIs |

Use the existing pinned Rust toolchain. Prefer generated platform bindings to a
large handwritten ABI surface: evaluate pinned `windows-sys` and `libc`/`rustix`
features and licenses before adoption. Keep the dependency set small; no async
runtime, GUI framework, serialization framework or Vulkan dependency is required
for this issue. Add crates with implementation and tests, not empty architecture.

`unsafe` should be confined to `nw-host` and any unavoidable native-access adapter.
Each block documents allocation provenance, valid extent, synchronization,
protection, lifetime and cleanup. Safe Rust wrappers must not permit violating those
conditions. Rust's [undefined-behavior rules](https://doc.rust-lang.org/reference/behavior-considered-undefined.html)
continue to apply inside unsafe code; raw pointers and `UnsafeCell` do not cure races.

## 4. Memory API and invariants

### 4.1 Types and lookup

Retain distinct types for `GuestVa`, `BackingId`, `MappingGeneration` and `ByteRange`.
Add opaque `LeaseId`, `OperationId` and `ContentVersion`; kernel object handles have
an independent typed namespace. Process-local handles must not appear in persistent
fixtures. A fixture uses logical IDs that are resolved into fresh runtime handles.

Use half-open ranges with checked arithmetic. Explicitly document zero-length
semantics: mapping/lease acquisition rejects empty ranges; file reads at EOF and
zero-byte I/O have their own defined results. Never let casts silently truncate
guest addresses or sizes. Guest addresses, host CPU pointers and GPU addresses
remain different types.

Maintain a BTreeMap indexed by mapping start. Because mappings do not overlap,
predecessor/successor checks suffice for insertion and point resolution. Resolve
cross-mapping operations as validated segments rather than repeatedly scanning all
views. Specify transactional versus partial-copy APIs: a basic `read_exact` or
`write_exact` validates every segment before changing bytes; a file read can return
a documented short count. Do not silently clamp across a hole.

Indicative API shape, to be finalized with tests before implementation:

```text
allocate_backing(size, policy) -> BackingId
map(guest_range, backing, backing_offset, permissions) -> MappingHandle
resolve(guest_range, access) -> validated segments
protect(mapping, permissions) -> success | Busy | error
unmap(mapping) -> success | Busy | error
free_backing(backing) -> success | InUse | error
acquire_cpu(range, read_or_write) -> CpuLease
begin_publication(range, expected_version) -> PublicationLease
commit_publication(lease, produced_bytes) -> new_version
cancel_unsubmitted(lease) -> success | error
retire(operation, completion_evidence) -> success | error
```

These names are proposals, not existing callable interfaces. The final API must
make single-use completion and cancellation hard to misuse, ideally by consuming
tokens. Missing IDs, stale generations, unsupported permissions and failed OS calls
return distinct errors. Preserve platform error codes internally while keeping
public diagnostics free of private paths.

### 4.2 Canonical storage and views

One allocation is one backing object. Guest aliases reference that object plus an
offset; they never own independent byte copies. Metadata per mapping includes guest
extent, backing offset, permissions, mapping generation and state. Metadata per
backing includes storage ownership, content version, live mappings, active leases,
pending operations and dirty intervals.

Separate logical byte extent from host page-rounded allocation extent. Preserve
padding without exposing it through the checked API. Query host page size and
allocation granularity rather than assuming either equals a console page size.
Check overflow before rounding. Track reserved, committed and logically requested
bytes separately where the host permits those distinctions.

### 4.3 OS mapping implementation

On Windows, investigate page-file-backed `CreateFileMappingW` and shared views from
`MapViewOfFile`, using `VirtualProtect` for supported protection transitions. View
offsets obey allocation-granularity constraints; page protection has its own bounds.
Use unnamed objects and noninheritable handles. Own both handles and view lifetimes.
[CreateFileMappingW](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-createfilemappingw),
[MapViewOfFile](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile),
[VirtualProtect](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualprotect).

On Linux, use an anonymous shared backing such as `memfd_create`, size it, and create
`MAP_SHARED` views with `mmap`; change protections with `mprotect`. Keep descriptors
close-on-exec and close/unmap every successfully created object on partial failure.
Pin supported architecture/ABI assumptions in the platform module.
[memfd_create](https://man7.org/linux/man-pages/man2/memfd_create.2.html),
[mmap](https://man7.org/linux/man-pages/man2/mmap.2.html),
[mprotect](https://man7.org/linux/man-pages/man2/mprotect.2.html).

First establish actual OS aliases for aligned windows. For unaligned guest offsets,
map an aligned containing window and retain the bias and exact logical bounds.
Do not implement unaligned aliases by copying the contents. If adjacent logical
permissions share a host page, represent the restriction honestly: split/remap where
possible, enforce it in checked access, or explicitly reject a native-access profile
that the OS cannot represent. Never label API-only protection as native protection.

Host-selected addresses are sufficient for #18. Do not force a guest VA into the
host address space or overwrite existing mappings. The native loader must separately
prove its address-placement requirements. Executable guest memory and instruction
cache maintenance belong to that loader integration, not an implicit RWX default.

Explicit close operations return actionable cleanup errors where supported. Drop
performs best-effort cleanup and never panics. Failure-injection tests cover each
allocation/mapping/protection step, including restoration of prior metadata.

### 4.4 Locking and CPU leases

Use a short-lived address-space metadata lock for lookup and mapping changes, plus
per-backing access state. Lookup resolves and pins resources before releasing the
metadata lock; large copies and blocking waits happen afterward. Disjoint backings
must not serialize behind one global copy lock.

Lock order: address-space metadata -> backing metadata ordered by stable BackingId
when more than one is involved. Never acquire the address-space lock while holding
a backing lock. Never call kernel services, callbacks, OS file I/O, Vulkan, or thread
join while holding memory metadata locks. Lease release must follow this order too.
Model and test the order before adding concurrency optimizations.

Allow concurrent read leases only when no external writer or CPU writer exists.
Write leases exclude conflicting readers/writers. Start conservatively at backing
granularity; range-granular scheduling is an optimization after correctness. Copy-only
interfaces remain the default. A native pointer escape is explicitly unsafe and must
pin the mapping, exclude conflicting external access and prohibit protection changes
until execution has stopped. No ordinary Rust slice may overlap uncontrolled guest
or GPU mutation.

Mapping/protection/free requests with active external ownership return `Busy` by
default. Provide an explicit wait-with-deadline/cancellation API if a caller needs
blocking behavior. Do not introduce an implicit indefinite wait inside `unmap`.
Retiring state prevents new leases before waiting for existing leases to finish.

Slow OS mapping calls use a reservation/commit protocol: reserve the guest range
and budget under metadata locks, release locks for the host call, then commit only
if the reservation generation is still current. Competing callers see the pending
reservation rather than overlapping it. On failure, roll back the reservation and
budget exactly once. Protection changes similarly exclude active access until the
OS result is known; failed changes preserve the last confirmed permissions.

### 4.5 Publication, generations and retirement

Define the state machine before implementing asynchronous code:

```text
Available -> CPU read leases -> Available
Available -> CPU write lease -> Available(new content version)
Available -> ExternalPending(operation, pinned resources)
ExternalPending -> Completed -> Publish -> Available(new content version)
ExternalPending -> ConfirmedCancelled -> Available
Available -> Retiring -> Unmapped/Freed
```

Completion and visibility are separate. A signal alone does not publish guest bytes.
A publication transaction carries the original backing ID, mapping generation,
byte extent, source content version and producer ID. Validate them before commit.
Merge only the declared produced intervals, preserving neighboring bytes. Update
versions only after successful publication. Failed transactions expose no partial
result through the transactional API.

Initially exclude CPU writes to a backing with an outstanding external writer.
Return `Busy` or use the explicit waiter. If later allowing concurrent disjoint
writes, require interval generations and conflict detection first; an old readback
must never overwrite newer CPU data. Whole-backing versions remain a conservative
fallback, not permission to invalidate unrelated allocations.

Dropping a token is not completion. An unsubmitted staging operation may cancel on
drop; submitted work retains its resource pins until confirmed completion or confirmed
cancellation. Shutdown must report unresolved ownership rather than freeing memory
still reachable externally. The eventual Vulkan backend supplies completion evidence;
#18 tests this with a deterministic fake producer. Never add automatic replay of
partially executed operations to recover lost publication.

### 4.6 Fault handoff

Define a preallocated, bounded fault record containing address, access type, guest
thread identifier, mapping-generation hint and status. Handler-side recording must
not allocate, format strings, take normal locks, invoke Vulkan or enter kernel waits.
Only use atomics guaranteed lock-free on the supported host targets. Overflow is
observable and invalidates recovery; silently dropping a fault is not acceptable.

The ordinary runtime thread drains records, revalidates the mapping generation and
decides whether to diagnose or resolve the fault. The handler cannot simply return
to retry an unchanged faulting instruction. Actual parking/resume/context rewriting
and platform handler installation are explicit #17 integration work. Test transport,
overflow, reentrancy rejection and stale records here without crashing the test runner.

## 5. Kernel services: deliberately small, fully specified

Use typed generation-checked object tables. Closing a handle removes future lookup
access while active operations retain owned references. Never recycle an identity
in a way that lets a stale handle reach a new object. Define invalid-handle,
permission, timeout, cancelled, shutdown, unsupported and host-failure results.

### Threads and TLS

Implement managed host worker threads for synthetic service calls. Registration must
precede publication of a runnable handle. Record lifecycle states: created, running,
exiting, exited, joined. Support cooperative stop, an exit result and single-use join.
Reject self-join and double join; preserve a panic as an explicit failure, never a
successful guest result. Do not forcibly terminate a host thread holding resources.

Own join handles in a manager and join outside manager/memory locks. Dropping a Rust
`JoinHandle` detaches the thread; it does not wait for shutdown, so an implicit drop
cannot implement the manager's shutdown contract.
[JoinHandle](https://doc.rust-lang.org/std/thread/struct.JoinHandle.html).

Provide per-guest-thread TLS slots keyed by generation-checked keys. Initialize to
the documented empty value; isolate slots by guest thread identity, even if workers
are reused. Specify key destruction and cleanup ordering. A native `thread_local!`
can hold the current runtime context but cannot substitute for guest ABI TLS layout.
Run explicit runtime cleanup before destroying the thread context instead of relying
on platform-specific host TLS destructor behavior.
[LocalKey](https://doc.rust-lang.org/std/thread/struct.LocalKey.html).

### Mutexes and events

Start with nonrecursive guest mutex semantics: explicit owner, contention wait,
timeout, cancellation and non-owner-unlock errors. Treat recursion, priority
inheritance and robust-owner-death behavior as unsupported until a verified guest
contract requires them. Define what happens when an owning thread exits: report an
owner-death condition or terminate the runtime; do not silently transfer ownership.

Implement manual-reset and auto-reset events with separately named constructors.
Manual reset wakes all eligible waiters and remains signaled until reset. Auto reset
consumes one signal for one eligible waiter; document fairness as unspecified unless
the guest requires a stronger guarantee. Close/shutdown wakes every waiter with an
explicit terminal result. Race tests must establish exactly which result wins when
signal, timeout and close coincide.

Use mutex-protected predicates and condition-variable loops, never a naked notify
as state. Recheck after spurious wakeups; preserve one absolute deadline across
retries. Do not promise FIFO scheduling from the host condition variable.
[Condvar](https://doc.rust-lang.org/std/sync/struct.Condvar.html).

### Time and cancellation

Separate monotonic deadlines from wall-clock timestamps. Introduce a small clock
interface with a real monotonic implementation and a controllable test clock.
Use checked deadline arithmetic and define saturation/rejection of excessive timeouts.
Recompute remaining duration from the original deadline rather than restarting the
timeout on each wakeup. Cancellation must wake the same wait mechanism; a flag that
is only noticed after an arbitrarily long sleep is insufficient.
[Instant](https://doc.rust-lang.org/std/time/struct.Instant.html).

### Filesystem

Implement a narrow virtual mount table and owned file-handle table. Start with read-only
mounts for synthetic inputs; add writable mounts only for a demonstrated use. Expose
open, metadata, read-at and close. A read returns an explicit byte count; EOF is not
an error. Never assume one read fills the requested buffer. Prefer positional reads
so concurrent requests do not share an implicit seek cursor.
[File](https://doc.rust-lang.org/std/fs/struct.File.html).

Normalize guest paths using guest rules, then resolve against a mount capability.
Reject absolute host paths, parent escapes and unsupported encodings. Do not assume
string prefix checks or canonicalize-then-open prevent symlink/reparse races; use
platform handle-relative resolution where available or reject unsupported link
traversal under an explicitly restricted mount policy. Keep raw host paths out of
shared errors. Bound requested buffers and queue depth; perform file I/O without
memory or object-table locks, then acquire a validated publication lease to deliver
bytes. Define close-versus-in-flight-read behavior using retained file ownership.

Synchronous regular-file reads are sufficient here. Arbitrary host blocking I/O is
not guaranteed cancellable; shutdown documentation must say so. If a cancellable
async service is later required, introduce a bounded worker/OS-I/O design with its own
acceptance gate rather than pretending a cancellation flag stops an OS syscall.

### Import dispatch and shutdown

Keep service names/IDs and supported behavior in an explicit dispatch registry.
Unknown imports return `UnsupportedService` with a stable sanitized identifier.
No "return zero and continue" stubs. Real title import inventory requires local
evidence; record that it is unavailable rather than guessing service signatures.

Shutdown order: reject new work -> signal cancellation -> close/wake wait objects ->
allow active operations to finish or report unresolved work -> join managed threads
outside locks -> retire confirmed publications -> release mappings -> close backing
and filesystem handles. Shutdown is idempotent. Timeouts return a report of retained
objects; they never justify freeing live memory or detaching workers silently.

## 6. Implementation sequence and review boundaries

Each step is independently reviewable. Continue on PR #24 only while its scope stays
reviewable; otherwise split follow-up PRs with explicit predecessor links. Do not
merge unrelated service implementations into one unreviewable change.

| Step | Deliverable | Required exit evidence |
| --- | --- | --- |
| A | Contract ADR, error model, IDs, address resolver, lifecycle/state diagrams | Reviewed API and acceptance matrix; existing model tests still pass |
| B | `nw-host` Windows/Linux backing/view/protection layer | True OS alias tests, subprocess protection checks, partial-failure cleanup tests |
| C | Integrate host-backed storage into `nw-memory`; retain model backend | Same conformance corpus passes both; no unsafe guest references escape |
| D | Owned leases, async publication, retirement and fault mailbox | Deterministic completion/cancel/remap/shutdown race tests and leak accounting |
| E | Kernel handle tables, clock/cancellation, events/mutexes | Wakeup, timeout, close, ownership and stale-handle tests |
| F | Managed threads, TLS and filesystem | Isolation, join/shutdown, EOF/short-read, path and I/O-error tests |
| G | Replay-style and loader-style synthetic integration | Same service graph drives both consumers with no reverse dependency |
| H | Profiling, targeted optimization, documentation and completion report | Windows/Linux CI, release benchmarks, failure corpus, honest remaining limits |

Implement B before optimizing mappings, D before introducing external pointers, and
E before F's thread shutdown. Independent tests can be designed early. No calendar
estimate is justified until B and D pass; those contain the most consequential
platform and concurrency uncertainties.

## 7. Efficiency plan and measurable targets

Efficiency means reducing demonstrated cost while preserving the contracts above.
Rust alone is not a performance result. Establish a release-build baseline on a
named machine before tuning; shared hosted runners are unsuitable for hard latency
thresholds.

| Workload | Measurements | Initial design target |
| --- | --- | --- |
| Resolve among 1, 1,000 and 100,000 mappings | lookup latency, comparisons, allocations | O(log n + segments), no heap allocation for a single-segment lookup fast path |
| Copy 4 KiB, 64 KiB, 1 MiB and 16 MiB | throughput, lock hold/wait, allocations | No address-space lock held across the bulk copy; no allocation after reusable buffers are supplied |
| Access 1/2/4/8 independent backings | throughput and p50/p95/p99 wait | No global data lock coupling unrelated backings; quantify scaling rather than promising linear speedup |
| Repeated alias/map/protect/unmap | system calls, live views, handle count, fragmentation | Reuse backing objects; do not recreate every mapping per read/write |
| Publication with partial dirty intervals | copied bytes, wait time, queued bytes | Copy only produced bytes; bounded outstanding memory and queue size |
| Event wakeup and cancellation | p50/p95/p99 wake latency, CPU usage | Block through OS primitives; no normal-operation busy-spin |
| File read-at into guest backing | bytes/sec, copies, queue depth, retained handles | Bounded buffers, no metadata locks held during I/O |

Use the simple implementation as the performance reference. Investigate sustained
median regressions above an initial 10% review threshold on a controlled machine;
this is a proposed review trigger, not a universal correctness test. Tail latency,
memory growth and correctness take precedence over a faster microbenchmark median.

Keep allocations off hot paths using reusable staging buffers and compact interval
metadata. Coalesce adjacent dirty intervals and set an explicit fragmentation limit
that falls back to conservative whole-backing invalidation. Do not allocate a bitmap
proportional to the entire guest virtual address space. Begin with ordinary locks;
lock-free registries, RCU, huge pages, sparse commitment and fault-driven demand
paging require measurements and separate proofs before adoption.

## 8. Test strategy

Use three levels, with independent expected results rather than tests that repeat
implementation logic.

1. **Pure model:** randomized sequences of allocate/map/read/write/protect/unmap/free
   compared with a simple byte-array oracle; boundary arithmetic, generations and
   state transitions. Persist failing seeds and minimize reproducers.
2. **Host integration:** actual shared views and OS protection on both platforms.
   Deliberately fault only in subprocesses, checking the expected termination kind
   rather than crashing the test runner. Inject failure after each platform-call
   boundary and assert no leaked handles, mappings or budget charges.
3. **Concurrency/integration:** deterministic barriers/channels to force contested
   interleavings, plus bounded stress. No timing-sensitive sleep-only correctness
   tests. Use a controllable clock for timeout boundaries, with a few real-clock
   integration checks using generous bounds.

Test CPU write -> alias read; worker publication -> CPU read; partial overlap;
unmap/protect/free during pending work; out-of-order completions; duplicate tokens;
cancellation before submit versus after submit; late completion after shutdown;
stale generation on reused VA; borrowed/native lifetime misuse rejected by API;
poisoning, OOM/failure injection and overflow. Negative cases must preserve state.

For services, cover signal-before-wait, wait-before-signal, reset races, spurious
wakeups, timeout/close races, cancellation, owner exit, wrong-owner unlock, self/double
join, panic propagation, TLS key reuse/isolation, EOF and short reads, interrupted
I/O policy, stale file handles, mount escapes and close during read.

Add model checking (for example Loom) only to the extracted ownership/wait state
machines if supported by the pinned toolchain/dependencies. Miri can validate pure
Rust/model components where supported; it cannot prove OS alias safety or GPU
behavior. Avoid claiming either tool covers code it cannot execute.

## 9. CI and reproducibility

Both Windows and Linux x86-64 run formatting, check, Clippy, build, unit/integration
tests and bounded host-mapping subprocess tests on the pinned Rust version. Test
debug and release where integer-overflow behavior or optimization could affect a
contract. Separate long fuzz/stress jobs from the basic PR gate but record their
seeds, tool versions and elapsed duration. Dependency changes include lockfile,
features, license/provenance and unsafe-surface review.

Use only synthetic files and fixtures. Reports include revision, OS/architecture,
toolchain, backend, commands, pass/fail/skip counts and failure seeds. Distinguish an
unavailable host feature from a passing test. No Vulkan or private game input is
needed to pass the M0 CPU suite.

## 10. Risks and explicit decisions

| Risk | Required response |
| --- | --- |
| OS granularity cannot represent a requested guest protection | Checked-copy fallback or explicit unsupported native profile; do not overstate protection |
| Raw aliases violate Rust borrowing/data-race rules | Narrow unsafe boundary and ownership proof; no external pointer until lifetime/exclusion tests exist |
| Completion/cancellation ambiguity | Keep pins and report unresolved work; never infer completion from token drop |
| Deadlock between waits, memory and shutdown | Written lock order, no joins/callbacks under locks, forced-interleaving tests |
| Kernel feature lacks a verified guest contract | Implement named synthetic semantics and report unsupported guest variant |
| #3 is not ready | Use public-interface synthetic consumers now; keep actual integration acceptance explicit |
| Performance tuning weakens coherence | Re-run the same differential and race suite; reject changes that trade required semantics for speed |

## 11. Definition of done and issue reporting

| #18 requirement | Evidence needed before checking it off |
| --- | --- |
| Checked allocation/mapping/protection/shared aliases through `nw-host` | Windows/Linux actual backing tests, stale-generation tests, page/granularity cases, failure cleanup |
| Synchronized access and publication leases | State machine, lock order, cancellation/retirement tests, partial-write preservation and native-access/fault-handoff contract |
| Synthetic thread/TLS/mutex/event/time/filesystem primitives | Published semantic subset, positive/negative tests, shutdown and error propagation |
| Later target import inventory | Explicit unsupported-import behavior and documented inventory procedure; actual title inventory remains evidence-dependent |
| CPU mapping/alias/unmap/remap/overflow/reuse tests | Same conformance suite on reference and OS-backed implementations |
| Blocking/wakeup/shutdown correctness | Deterministic race tests plus bounded stress, no hidden detached workers or leaked live resources |
| Shared replay/loader memory service | Two independent synthetic consumers and agreed #3 integration contract, no circular crate dependencies |

The final report names the tested revision and PRs, CI runs, test counts, benchmark
results, platform limits, and deferred native/GPU integrations. Keep #18 open while
required evidence is missing. Do not count the second-contributor build required by
#2 as completed by this work, and do not close #3 on the strength of a small #18
consumer fixture. Completion here establishes the M0 foundation, not title boot.
