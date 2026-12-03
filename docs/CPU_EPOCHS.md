# Checked canonical CPU epochs (#64)

This is the first implementation slice of the [CPU epoch plan](CPU_EPOCH_PLAN.md).
It supplies checked ownership across every alias window of a backing. It does
not expose native pointers, implement general CPU translation, prove native
quiescence, or connect GPU completion. #64 remains open for those integrations.

The [canonical coordinator provider](CPU_PROVIDER.md) now connects this primitive
to checked CPU/service phases, restricted refreeze and actual GPU publication.
Those integrations still do not supply native pointers or a general guest stack.

## Interface and ownership

Create an `Arc<MappingSnapshot>` from the same `Memory`, then call
`Memory::begin_cpu_epoch(&snapshot)`. A foreign table returns `StaleMapping`.
The table pins all mappings, holes and permissions for its lifetime. Each admitted
epoch has a fresh identity, independently of the table's topology identity.
Admission caps the table at 4096 mappings before collecting entries; larger
profiles need an explicit budget decision, not a truncated table.

Accessible aliases are grouped by canonical `BackingId`. If any alias is writable,
the epoch reserves the whole backing exclusively; otherwise it takes shared read
ownership. Inaccessible aliases grant no access. Backings are locked in identity
order; every conflict, reader-count bound and writable-version overflow is checked
before changing any reservation. Failure leaves earlier backings unreserved.
No waiting for byte owners occurs; short metadata mutexes can contend.

`CpuEpoch::check`, `read` and `write` resolve the requested alias, retaining its
exact permissions, range and backing offset. Access is not restricted to the
window of a representative lease. Copies are synchronous and expose neither
Rust slices nor host pointers. Mutation requires exclusive access to the epoch
value. An operation must fit one complete mapping; crossing even two adjacent
mappings rejects before copying. General CPU instruction partial-fault/atomic
semantics remain a separate execution requirement.

Writes change canonical storage in place, while ordinary conflicting CPU and
external producer access stays excluded. Consuming `seal` validates all reserved
versions, then advances each potentially writable backing once and releases byte
ownership. Unchanged writable backings also advance conservatively. It returns
the sorted writable `(BackingId, version)` vector; read-only backings do not
advance. No old snapshot is copied back over the new bytes. The separately held
mapping snapshot can survive between epochs or across a service/publication phase.
Existing memory publication APIs can acquire the backing after sealing. This
ability does not establish that GPU work completed.

## Failure and teardown

Range/permission validation errors change no bytes and leave an epoch usable.
A storage-copy failure permanently invalidates the epoch and closes the memory
session. A later check/copy/seal cannot turn that failure into a successful result.
A late seal conflict or poison changes no earlier version; failure closes admission.

Dropping an unsealed epoch closes admission before releasing its reservations;
forgetting it retains ownership. Closure wakes all lease waiters, including those
on backings this epoch did not reserve, even if a different backing lock is
poisoned. Only admission flags and notifications are touched through poisoned
guards. No metadata invariant is assumed repaired, and poisoned memory remains
unusable. All view/backing guards are released before acquiring address metadata
for closure. Drop never publishes a version or reports success.

A caller-initiated clean `Memory::shutdown` denies further checked copies but
allows existing epochs to seal and drain. The retained table still makes shutdown
Busy until its last owner drops. The unsealed-abort release rule is justified
only because this API has no escaping or asynchronous native access. A future
native capability needs an independent all-thread stop and lifetime proof.

## Costs and authored checks

For M mappings and B accessible backings, admission is O(M log M + B), retained
metadata O(M+B), each copy O(log M + bytes), and seal O(B). Vectors reserve fallibly
before reservation changes. Checked copies allocate no per-operation metadata.
Abort scans all allocated backings, including unmapped ones: O(total backings).
No driver call, guest callback or kernel wait runs under these metadata locks.

The growth test checks 1/8/64 backings with 2/16/128 mapping aliases respectively,
and exactly 1/8/64 ownership and version records. It verifies all alias bytes on
both the model and actual OS-backed storage. These are operation/count checks,
not an allocation-profiler result, native throughput estimate or residency metric.

Eleven new authored tests cover disjoint/overlapping alias windows, read-only and
inaccessible aliases, read-first mixed-permission groups, once-per-epoch versions,
late admission failure, overflow, publication exclusion, late seal failure,
foreign tables, pinned topology, clean shutdown, abort/poison waiters and caps.
Fault injection is deliberate test state, not runtime recovery or guest evidence.
Validation results are recorded in the PR at the tested revision; the local
logs are ignored. No private input or target-title execution is involved.

## Integration boundary

The coordinator adapter now lives in `nw-exec`, without reversing the dependency
into `nw-memory`. Checked evidence remains distinct from native evidence. The
provider continuation preserves accepted coordinator/TLS/callback work, removes
stale TLS caching, restricts refreeze to an empty roster and gates GPU handoff on
actual publication and fresh session health. A general canonical guest stack,
native lifetime/protection proofs and broader execution remain separate gates.

#65 also needs a private linked-process builder with a total process memory budget
that includes stacks/TLS/runtime demand; the current sparse materializer's budget
accounts module storage only. #66 consumes relocated templates and resolved
dependencies after that builder, rather than treating authored pool bytes as
target-ready TLS.
