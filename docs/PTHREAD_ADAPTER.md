# Pthread mutex adapter

The startup dispatcher provides KernelMutexAttrInit/Destroy/SetType/GetType and
KernelMutexInit/Destroy/Lock/Trylock/Unlock. These are explicit pointer-slot
adapters, separate from the authored handle-valued MutexCreate family. A private
manifest binds exact imports; no identity or compatibility range is inferred.

## Contract and references

An attribute or mutex is an opaque eight-byte guest handle slot. The adapter
keeps bounded state and never exposes a host pointer. Attribute initialization
selects error-checking type 1; types 2, 3 and 4 select recursive, normal and
adaptive/error-checking semantics. Adaptive spinning is omitted as an
optimization only. Attribute destruction clears the slot; mutex destruction
marks it destroyed (2). Static slots 0 and 1 initialize on first locking use. Unlocking either static
value returns EPERM without changing the slot or allocating anything.
Names are optional, checked strings bounded to 256 bytes, and affect no lock
semantics. No priority-protocol, process-shared or robust operation is bound.

Public behavioral references (consulted 4 December 2026):
- [FreeBSD 11 mutex attributes](https://github.com/freebsd/freebsd-src/blob/releng/11.0/lib/libthr/thread/thr_mutexattr.c)
- [shadPS4 mutex contract and import registrations](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/mutex.cpp)
- [shadPS4 type definitions](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/pthread.h)

These are references for the chosen diagnostic profile, not console ABI proof.
The implementation uses Neonwake's existing checked memory and wait engine;
no external host-thread or host-pointer implementation is copied.

## Failure and lifetime rules

The KernelMutex calls use a signed 32-bit kernel status.
PosixMutexLock/Unlock share the same pointer-slot state but return a positive
FreeBSD error number directly, including delayed wait completion; they never
write errno. Null object slots and unknown or
stale handles return EINVAL; inaccessible memory returns EFAULT. Invalid type
updates preserve state. Attributes have a 1,024-live-object cap (ENOMEM).
Mutexes have an independent 1,024-entry adapter cap as well as the existing
wait-table object cap, even when authored APIs close backing handles. Monotonic handles are never
reused. An output is checked before allocation or mutation. Destroying a held
mutex returns EBUSY and preserves it. A recursive mutex releases ownership only
on its last unlock; depths above INT_MAX return EAGAIN. Normal self-lock blocks
(or a trylock reports EBUSY), whereas error-checking self-lock reports EDEADLK.
Waiters receive FIFO ownership through the existing canonical wait table.
The shared engine marks owner death unrecoverable. POSIX wait completion returns
ENOTRECOVERABLE (95); the kernel adapter stops because its corresponding SCE
status is unqualified. Robust recovery is not implemented.

## Costs and evidence

Attributes and adapter handles use bounded BTreeMaps: O(log A) lookup/update
for A <= 1,024 live attributes and O(log M) for M <= 1,024 adapter entries. Live backing objects are
separately bounded by the wait-table cap. Storage is O(A + M); each guest slot copy is eight bytes. Existing
wait/unlock costs remain O(log N + log W), with constant-time recursion tracking.
No host waiting occurs inside guest memory access.

Authored dispatcher tests cover defaults, type changes, destroy/stale handles,
invalid pointers, recursive lifetime and static initialization. Wait-table tests
cover final-unlock handoff, non-owner refusal, normal self-lock polling and
recursion overflow. Authored guest code repeats the contract through the
checked Machine on both canonical backends and through `startup-run`, from
the guest registers it leaves (#215). Real-input details stay in ignored local evidence.

## Condition broadcast subset

PosixCondBroadcast checks an eight-byte guest slot and lazily initializes a
static zero slot with an opaque handle. Known handles return success because
this profile admits no condition-wait service. Destroyed sentinel 1 and unknown
handles return EINVAL; inaccessible slots return EFAULT. The independent set
has a 1,024-object cap (ENOMEM), O(log C) lookup and O(C) storage. Errno is
unchanged. This is not a substitute for wait support: adding waits requires
atomic mutex release/parking and reacquisition before their completion.
The static/destroyed slot convention is researched from shadPS4's public
[condition adapter](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/condvar.cpp);
its implementation is not copied.

## Default reader/writer-lock lifecycle

KernelRwlockInit creates an unlocked opaque eight-byte object with default
attributes; KernelRwlockDestroy invalidates it with sentinel 1 and releases
its registry entry. A zero static slot can be destroyed without allocating or
writing. Both use the signed kernel-status bridge and preserve errno.
Null slots return EINVAL, inaccessible slots return EFAULT, and unknown or
destroyed handles return EINVAL. Init accepts only null attributes; nondefault
attributes stop as an unsupported profile. Its optional name is checked with
the existing 256-byte string bound.

The registry admits at most 1,024 live objects (ENOMEM), with monotonically
issued handles shared with the pthread adapter. Full output ranges are checked
before writes, allocation or registry mutation. Reinitializing a live object
is outside the supported contract; it cannot bypass the live-object cap.
Lookup, insertion and removal cost O(log R), storage O(R), for R <= 1,024.
Tests exercise 1, 64 and 1,024 live objects, cap refusal and capacity recovery,
stale handles, neighboring bytes, invalid pointers and errno preservation.

This slice deliberately admits no read/write acquisition, unlock, timed lock,
or nondefault attributes. Such imports remain unsupported. Future acquisition
support must use this same registry and implement ownership, contention and
waiter retirement before it can be bound; an initialized object alone does not
claim synchronization support.

Contract references are the public [OpenOrbis kernel declarations](https://github.com/OpenOrbis/OpenOrbis-PS4-Toolchain/blob/master/include/orbis/libkernel.h),
[FreeBSD 11 rwlock lifecycle](https://github.com/freebsd/freebsd-src/blob/releng/11.0/lib/libthr/thread/thr_rwlock.c)
and [shadPS4 registration/status wrappers](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/rwlock.cpp).
These establish the selected profile, not complete console ABI proof. No
external implementation is copied.

## Thread-attribute lifecycle and stack snapshots

KernelThreadAttrInit/Destroy manage a separate registry of at most 1,024
default attribute objects. They use checked eight-byte slots, monotonic
handles and signed kernel status, preserving errno. Destruction clears a
live slot to zero; zero, stale and wrong-kind handles return EINVAL. The
shared lifecycle helper checks the entire output before changing either
registry. Growth/cap/recovery tests cover each registry at 1/64/1,024 objects.

KernelThreadAttrGet takes a thread handle and an initialized attribute slot.
It copies the actual stack range and detached state of a pool-backed thread.
The pool's start token and generation must still match; a retired or reused
thread returns ESRCH. A plain attached participant without pool authority
cannot supply a snapshot. Pool validation occurs before canonical service
access, preserving the admission lock order. Copies retain values only, so a
snapshot does not keep a thread, stack allocation or pool slot alive.

KernelThreadAttrGetStack writes that snapshot's actual stack base and byte
length, excluding guard gaps. Both eight-byte outputs are validated before
either write. A default attribute object without a snapshot refuses this
query instead of inventing a stack. Null output pointers return EINVAL;
inaccessible outputs return EFAULT. The saved range is historical after its
thread exits, as with a copied attribute object; it grants no memory access.

These are explicit query subsets: scheduling policy, priority,
attribute setters and attribute-based thread creation are not qualified.
Their imports remain unsupported. The declarations and behavioral references
are [OpenOrbis](https://github.com/OpenOrbis/OpenOrbis-PS4-Toolchain/blob/master/include/orbis/libkernel.h)
and [shadPS4 thread attributes](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/pthread_attr.cpp).
No external implementation is copied. Snapshot lookup costs O(log T + log A),
with O(1) pool-token checking and fixed-size copies, for bounded live threads
T and attribute objects A. Authored Machine tests check both canonical backends,
aliases, actual pool ranges, refused defaults and unchanged first outputs when
the second output is invalid; reused-slot tests reject old authorities.

## Explicit logical CPU affinity (#224)

`KernelThreadAttrGetAffinity(attr_slot, mask_out)` writes one little-endian u64.
It uses the same signed kernel-status conversion as the other kernel pthread
adapters: zero on success, sign-extended `0x80020000 | errno` on failure, with
thread errno unchanged. Null pointers and unknown, destroyed or wrong-kind
handles return EINVAL; inaccessible slots or any inaccessible byte of the
eight-byte output return EFAULT. The whole output is checked before mutation.

An explicitly selected `CpuTopology` defines 1..=64 logical CPUs, numbered from
zero. Default attribute objects permit all of those CPUs. Live snapshots copy
that thread's immutable coordinator topology only after its existing pool token
and actual stack range have been validated. Saved attributes retain historical
values after exit but confer no execution or memory authority. Missing topology
is `UnsupportedProfile`, including snapshots without a topology; the query never
substitutes a host CPU mask. Affinity setters remain unbound and unsupported.

The OpenOrbis declarations above establish a signed 32-bit kernel result and
opaque attribute pointer. The public shadPS4 attribute declaration/registration
qualifies the u64 output and kernel error wrapper. FreeBSD's public
[attribute contracts](https://github.com/freebsd/freebsd-src/blob/releng/11.0/lib/libthr/thread/thr_attr.c)
distinguish an unrestricted default from a copied live affinity. Neonwake
represents unrestricted affinity as its explicit set of available logical CPUs,
not FreeBSD's raw default sentinel. These references qualify this selected
diagnostic profile; they do not prove a retail hardware topology. No external
implementation is copied.

Every canonical Machine instruction acquires one available logical CPU bit and
releases it on success, error or unwind. Both canonical memory backends use this
path. No permit survives into an import, callback park or exit. Contending threads
poll coordinator safepoints between single CAS attempts, so quiescence and session
cancellation remain effective. The native fixture runtime refuses the profile.
This is a logical instruction scheduler, not host pinning, a timing model or a
fairness guarantee. A host session deadline bounds prolonged contention.

Topology and occupancy occupy 16 bytes plus one Arc allocation per coordinator;
permit acquisition/release uses O(1) work and no allocation per attempt. Waiting
costs O(attempts), with at most 64 admitted participants. Queries cost O(log A)
for A <= 1,024 attributes plus fixed canonical range checks and one eight-byte
write. Snapshot authority costs remain unchanged. Growth tests at 1/8/64 CPUs
verify fixed storage, exactly N distinct permits, exhaustion and full recovery.
Machine tests cover selected/default/snapshot masks, both backends, eight-byte
boundaries and cancellation while all CPUs are occupied. CLI fixtures check the
guest-visible values and neighboring bytes, refusal without selection and cleanup.
