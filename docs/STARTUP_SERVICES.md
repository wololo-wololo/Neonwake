# Startup service providers, guest clock and waits (#67)

This document covers three #67 slices: the scoped provider registry with import
preflight (`nw_exec::services`), the guest clock model (`nw_kernel::clock`) and
two-phase blocking waits (`nw_exec::services::waits`). The first two are
non-executing. The waits slice runs over the execution coordinator's
`block`/`complete` interface without changing it, and is proved on the model
port only. None of them binds a relocation or closes #67 or #16.

## Provider registry

A `Provider` is immutable metadata: a `ProviderKey`, a declared `Signature` and a
`Status`. `Registry::new` sorts providers by key and returns `ProviderId` indexes
into that table. A provider is never a host function pointer. A later
marshalling slice will add a dense handler table indexed by `ProviderId`.

**Key.** `ProviderKey<'a>` is the #62 `Identity` without its private ranks:
module name, library name, NID, raw module version and raw library version.
Providers hold `ProviderKey<'static>`; preflight builds the same type borrowed
from the report, so there is one key type. Module and library names are 1 to 255
bytes. NIDs must pass nw-loader's `linkage::is_nid`: exactly 11 bytes of the
identity alphabet, the same check symbol decoding uses, so a provider cannot
declare a NID that no import could carry (`RegistryError::Nid`). Versions must
match exactly. No version-range or compatibility policy is implied. Keys with
the same names and NID at different versions are distinct providers. An
identical key registered twice is rejected as `Duplicate(first, second)` with
the input indexes. Registration order never changes ids, lookups or output.

**Status.** `Implemented` providers bind. `DiagnosticTrap` providers bind only
weak imports, and calling one must stop with a diagnostic, never return a value.
`Unsupported` providers never bind. This keeps the distinction between real and
stub providers without a success stub.

**Signature.** Arguments are System V integer-class slots:

| Kind | Rule |
| --- | --- |
| `Int { width, signed }` | Widths 8/16/32/64. Bits above the width are undefined in System V, so they are truncated, or sign-extended for signed values. They are never validated or rejected. |
| `In { len, null }` | A guest pointer to bytes the provider reads. |
| `Out { len, null }` | A guest pointer the provider writes, all or nothing. |
| `Str { max, null }` | A NUL-terminated guest string of at most `max` bytes, terminator included. |
| `Ret` | `Void` or `Int { width, signed }`. |

`Width::truncate` and `Width::sign_extend` implement the integer rule. Pointer
arguments declare nullability explicitly. The marshalling slice will decode them
as full 64-bit guest addresses, never truncated: null for `Null::Allowed` means
no buffer, and null for `Null::Rejected` is a guest error, never an empty
success. Argument decoding is not in this slice, because it has no caller yet.
`Len::Fixed(n)` needs `1 <= n <= 64 KiB`. `Len::Arg(i)` names an
unsigned integer argument that holds the byte length. The marshalling slice must
check that value against the same 64 KiB cap at call time. A signature has at
most 16 arguments. Arguments after the sixth are stack slots, and declaring them
does not mean they can run yet. FP and aggregate arguments are not declared yet.
They come with the #63 executor.

## Import preflight

`preflight(&Registry, &LinkageReport)` reuses the #62 report. It does not parse
anything again. For each entry of `report.symbols()`:

| Report entry | Preflight result |
| --- | --- |
| Defined symbol, null symbol, `ExactCandidate` | Not a service import. A guest module supplies it. |
| `MissingProvider` (global import) | Required. It binds to an `Implemented` provider, otherwise it is blocked. |
| `UnresolvedWeakPolicy` (weak import) | Optional. It binds to an `Implemented` or `DiagnosticTrap` provider, otherwise it is blocked as `UnresolvedWeak`. |
| Any other outcome on an undefined symbol | Blocked as `Linkage(outcome)`, because a provider cannot fix it. |

When a lookup misses, the reason is `Missing` if no provider has the names and
NID, and `VersionMismatch` if one does at another version. A trap provider for a
required import gives `Trap`. An `Unsupported` provider gives `Unsupported`. A
symbol whose identity kind is neither `STT_FUNC` nor `STT_NOTYPE` gives `Kind`.
Some toolchains leave undefined function symbols untyped, so `STT_NOTYPE` imports
are accepted for function providers. Object, TLS and other kinds are rejected
until data-object imports have their own contract. The kind is read from the
decoded #62 identity. If anything is blocked,
the result is `Err(PreflightError::Blocked(list))`. The list holds every blocked
import, ascending by requirement index, and no partial bindings are returned. On
success the result holds the bindings, ascending by requirement index. A
binding's position is its dense import id for O(1) dispatch later. Diagnostics
contain only indexes and reason enums, never guest names.

## Caps and costs

| Operation | Cost | Cap, checked first |
| --- | --- | --- |
| `Registry::new` | O(P log P) key comparisons of names up to 255 bytes, O(P) memory, two fallible allocations | P <= 4,096. Names are 1 to 255 bytes. Signatures are checked in O(A), A <= 16. |
| Provider lookup | O(log P) key comparisons: two range searches and one version search | none |
| `preflight` | O(I log P) for I report symbols, O(I) output memory with fallible growth | I <= 262,144, the #62 default symbol cap |
| NID check | O(1), 11 bytes | none |

The import cap is compared with the report's exact symbol count before any
classification. These timings are from two runs of a throwaway, uncommitted
release-build harness on one development machine, where every import binds.
They are not a benchmark:

| Providers | Imports | Registry build (noise) | Preflight | Per import |
| --- | --- | --- | --- | --- |
| 64 | 4,096 | 10-16 us | 0.47 ms | 114 ns |
| 512 | 32,768 | 13-24 us | 7.4 ms | 224-226 ns |
| 4,096 | 262,144 | 144 us | 80-81 ms | 303-309 ns |

The registry build column is dominated by fixed overhead and timer noise. It is
not even monotonic between the two smaller sizes, so read it only as "well under
a millisecond". Per-import preflight time grows with log P and cache size, not
linearly with P.

## Guest clock

`GuestClock::new(services, tsc_hz)` derives every domain from
`Services::now()`. It reuses the kernel's real (`Instant`) or manual clock and
the kernel deadline functions. It has no clock of its own.

| Domain | Definition | Unset/unsupported |
| --- | --- | --- |
| `Monotonic` | `Services::now()` in nanoseconds. All deadlines are in this domain. | It is `Overflow` once it passes u64 nanoseconds (584 years). |
| `ProcessElapsed` | Monotonic minus the mark taken by `mark_process_start` at the first guest entry, so it excludes loader work. | `NotStarted` before the mark. A second mark is `AlreadyExists`. |
| `Wall` | Monotonic plus an offset in nanoseconds since the Unix epoch. `set_wall` changes only the offset. | `NotStarted` until the bootstrap supplies it. It is never a fabricated epoch. |
| `ThreadCpu`, `ProcessCpu` | Not available. nw-kernel has no per-thread running-time accounting. | Always `UnsupportedService`. They are never approximated with elapsed time. |
| `Tsc` | `floor(monotonic_ns * tsc_hz / 1e9)` in u128 | `Overflow` when it is not representable. |

`tsc_frequency()` returns the same `tsc_hz` (a `NonZeroU64`), so one second of
monotonic time is exactly `tsc_hz` ticks. `ns_to_ticks` and `ticks_to_ns` both
floor and reject overflow. For example, one tick at 3 Hz is 333,333,333 ns. The
flooring is monotonic, and `ticks_to_ns(ns_to_ticks(x)) <= x`. Relative
deadlines use the kernel's `Services::deadline_after` directly. It rejects
overflow and never saturates, and an infinite guest timeout must reach the
kernel wait as `None`. `wall_deadline(wall_ns)` converts an absolute wall time
to a monotonic deadline once. Before a wall origin is set it is `NotStarted`,
never an implied zero offset. A wall time that has already passed becomes the
current instant. `rdtscp()` returns the `Tsc` reading and `TSC_AUX` (0) for a
translated `RDTSCP`; a translated `RDPID` returns the same `TSC_AUX`. Readings
take `&self`. Only the bootstrap mutates the start
mark and the wall offset. All clock operations are O(1).

## Two-phase waits

`nw_exec::services::waits::Waits<T>` is the driver's wait table. It turns a
blocking guest import into the coordinator's two phases
([EXECUTION_COORDINATOR.md](EXECUTION_COORDINATOR.md)): inside a sealed epoch
the wait either answers at once or parks the participant with
`Coordinator::block`, and a later sealed epoch delivers the answer with
`Coordinator::complete`. `T` is the parked participant's `WaitToken` in a
session and a plain value in the pure tests.

### Objects

The objects are the ones the #66/#67 design note lists for this slice: events,
mutexes, thread join and sleep. Every other synchronization object
(semaphores, event flags, condition variables, recursive or robust mutexes,
detach) has no constructor here and must stay an unsupported provider until a
later slice implements it. It is never approximated with one of these.

| Object | Ready when | Consumes | Other rules |
| --- | --- | --- | --- |
| Event, `Reset::Manual` | signalled | nothing; stays signalled until `reset` | `signal` wakes every waiter |
| Event, `Reset::Auto` | signalled | the signal | `signal` wakes one waiter, or stores one signal if nobody waits. Repeated signals coalesce: it is not a semaphore |
| Mutex | no owner | ownership, by the caller's thread handle | Relocking is `Deadlock` (error-checking, not recursive). `unlock` by a non-owner is `NotOwner`. Unlock hands ownership directly to the longest waiter, so there is exactly one owner at any time. Closing an owned mutex is `Busy` |
| Thread (join) | exited | the thread handle (released by a successful join) | Self-join is `Deadlock`. One joiner at a time; a second concurrent join is `Busy`. Closing a running thread is `Busy` (no detach); closing an exited, unjoined one reaps it |
| Sleep | never; only its deadline | nothing | Ends as `Slept` at its deadline, or by cancellation, close or failure |

A thread handle is also the caller identity of every wait and the owner of
mutexes. `exit(thread, value)` records a guest thread's exit. Each mutex it
still owns becomes permanently abandoned: its waiters, and every later lock,
get `Abandoned`, and nobody owns it. This is nw-kernel's `OwnerDied` rule; it
is not robust-mutex recovery. A pending joiner receives the value. A thread
with a pending wait cannot exit (`Busy`), and a thread has at most one pending
wait.

Handles come from a table counter starting at 1 and are never reused, so a
closed handle cannot reach a later object (`InvalidHandle`). A handle of the
wrong kind is `WrongKind`.

### Contract

- **Start (`wait`).** Inside the sealed epoch, after the service copied its
  inputs, `wait(caller, on, deadline, now, cookie, block)` checks the caller
  and the object, then readiness, then the deadline: readiness wins over an
  expired deadline, as in nw-kernel. A deadline at or before `now` that is not
  ready answers `Timeout` (`Slept` for a sleep) at once, so zero timeouts never
  block. Only then are the caps checked, and `block` (the coordinator's
  `block` for this participant) is called. Its token is recorded with the
  object, the deadline and an opaque driver cookie. Any error records nothing.
- **No guest pointer is kept.** A wait holds no memory access and no raw
  pointer. The cookie (for example an output address) is interpreted only by
  the driver at completion, where it is revalidated with `check` and written
  in that epoch's `service` call.
- **Resolution.** `signal`, `unlock`, `exit`, `close` and `expire(now)` resolve
  pending waiters under `&mut self` on the driver thread. Resolution removes a
  waiter from its object queue and its deadline and appends it to a ready
  queue, once: a resolved waiter is never resolved again, and its outcome
  stays even if the object is closed afterward. A mutex is handed over at
  resolution, not at completion.
- **No lost wakeup.** All table operations run on the driver thread between
  `quiesce` and `resume`, so `&mut self` orders a signal and a wait: a signal
  before the wait is stored (auto) or kept (manual) and the wait answers at
  once; a signal after it resolves the recorded waiter. `block` runs inside
  `wait`, after the readiness check and before the record, with nothing in
  between. A signal served later in the same epoch resolves a waiter that
  cannot be completed yet (the coordinator rejects completion in the blocking
  epoch). It stays ready, `has_ready()` tells the driver to seal another
  epoch even if no participant calls, and it completes there.
- **Completion (`complete_ready`).** Each resolved wait whose participant has
  no request in this sealed epoch (so it blocked in an earlier one) gets its
  own `Coordinator::service` call, where the driver revalidates and copies the
  result, and then `Coordinator::complete`. A wait is handed over to
  completion until one succeeds and never again. The move-only token makes a
  second completion impossible. The outcome is stored with the resolved
  wait, so completion never invents one. If the result destination fails
  `check`, that is a guest fault: the reply closure returns a guest error
  code in its `Ok` reply, and what the wait consumed (a signal, a mutex)
  stays consumed. An `Err` from the reply closure is a host failure (such as
  a copy that fails after a passed check): completion stops, the error comes
  back with the count completed so far, and the driver ends the session with
  `Coordinator::abort`.
- **Order.** Waiters of one object wake in arrival order (FIFO). Completions
  follow resolution order. nw-kernel leaves fairness unspecified; this table
  fixes FIFO so that tests can check it.
- **Deadlines.** Deadlines are monotonic `Duration`s from `GuestClock`
  (`nw-kernel`'s service clock, real or manual). `deadline(clock, timeout)`
  reads the start time and converts once: `After(d)` is start plus `d`
  (`Overflow` if it does not fit, never saturated), `AtWall(ns)` uses
  `GuestClock::wall_deadline` once at wait start, so later `set_wall` calls do
  not move it, and a passed wall time is an expired deadline. The driver calls
  `expire(now)` with the clock at the start of each sealed epoch and uses
  `next_deadline()` to schedule epochs.
- **Cancel, close, abort.** `Coordinator::cancel` and `close` already wake
  every blocked participant (`Cancelled` / `Closed`). Afterwards `drain()`
  returns every recorded token, and dropping them then does nothing. Draining
  in a live session drops uncompleted tokens, which ends the session with
  `ParticipantLost` (tested), so the order matters: cancel or close first,
  then drain. Object state survives `drain`.

The wait table does not use nw-kernel's event, mutex, join and sleep objects as
its state. Those block the calling host thread on a condition variable, and
here the caller is a participant already parked inside `Participant::call` on
the coordinator, while the driver must never block. nw-kernel mutex ownership
is also tied to kernel worker handles reachable only through the owner's
`ThreadContext`. The table reuses nw-kernel's clock (`GuestClock`, `Services`
real or manual time and `wall_deadline`), `Reset` and the kernel's object
rules: readiness over an expired deadline, coalescing auto events, `Busy` for
closing an owned mutex, permanent `OwnerDied` abandonment, `InvalidHandle`
after close and handles never reused. No nw-kernel change was needed.

### Caps and costs

For N live objects, W recorded waiters, k waiters woken by one operation, m
mutexes owned by an exiting thread, P participant slots and R resolved waits:

| Operation | Time | Cap, checked first |
| --- | --- | --- |
| `event`, `mutex`, `thread` | O(log N) | N <= `MAX_OBJECTS` (4,096) |
| `wait` (immediate or recorded) | O(log N + log W) | W <= `MAX_WAITERS` (64, one per participant slot) |
| `signal`, `close` | O(log N + k log W) | none |
| `reset`, `unlock` | O(log N + log W) | none |
| `exit` | O(log N + m log N + k log W) | none |
| `expire` | O(log W) per expired waiter | none |
| `next_deadline` | O(log W) | none |
| `has_ready` | O(1) | none |
| `complete_ready` | O(P + R log W) map work plus one service call per completion; ready-queue removal is bounded by the at most 64 waits skipped in the epoch | R <= W |
| `drain` | O(N + W) | none |

Memory is O(N + W): one map entry per object and per waiter, one queue entry
per pending waiter, at most one deadline entry per waiter and one ownership
entry per owned mutex. `Limits` makes both caps (objects, waiters) explicit;
the defaults are `Limits::DEFAULT`. A per-object cap would add nothing: every
waiter is a blocked participant, so the global cap of 64 already bounds each
object. Every cap is checked before `block` is called or
anything is recorded, so a refused wait never parks a participant.

### Evidence

`cargo test -p nw-exec`: 12 pure wait-table tests (plain tokens, manual
clock) and 11 coordinator tests with real participant threads over the model
port (`crates/nw-exec/tests/waits.rs`). The test imports, argument layout and
guest codes are authored for the tests; they are not a console ABI.

| Proof | Test |
| --- | --- |
| A signal racing a wait, 64 rounds with alternating slot order and signaller delays: never lost, consumed once | `a_signal_racing_a_wait_is_never_lost_and_consumed_once` |
| A signal served after the block in the same epoch completes in the next epoch, which the driver seals with no import pending | `a_signal_served_after_the_block_in_the_same_epoch_completes_next_epoch` |
| Cancel and close wake all 8 blocked waiters; draining afterwards does not fail the session | `cancel_and_close_wake_every_blocked_waiter` |
| Draining in a live session ends it with `ParticipantLost` | `draining_before_cancel_loses_the_session` |
| Closing an event wakes its waiters with a guest error; the closed handle is invalid | `deleting_an_event_wakes_its_waiters_with_a_guest_error`, `closing_an_event_wakes_its_waiters_and_closed_handles_stay_invalid` |
| Zero and expired (relative and wall) timeouts answer in one epoch without a wait; a result destination that fails `check` is EFAULT (a write failing after a passed check aborts the session); expiry is exact to the nanosecond | `zero_and_expired_timeouts_answer_without_blocking_and_expiry_is_exact`, `readiness_wins_over_an_expired_deadline_and_expiry_is_inclusive` |
| Wall-clock changes (to 0, `u64::MAX` and later) move neither an absolute-wall nor a relative deadline | `wall_clock_changes_do_not_move_monotonic_deadlines`, `deadlines_convert_wall_time_once_and_reject_overflow` |
| 1, 8 and 64 waiters: a manual signal wakes all, an auto signal wakes exactly one, in FIFO order, each waiter completed once | `one_eight_and_sixty_four_waiters_wake_by_reset_mode`, `auto_events_wake_one_in_fifo_order_and_coalesce_manual_events_wake_all` |
| Mutex handoff: 8 threads x 25 locked read-yield-write increments lose none; FIFO handoff, one owner, `NotOwner`, `Deadlock`, `Busy` | `mutex_handoff_keeps_exactly_one_owner`, `mutex_hands_off_to_exactly_one_owner_in_fifo_order` |
| An exiting owner abandons its mutex for its contender and later lockers and hands its value to the joiner | `an_exiting_owner_abandons_its_mutex_and_hands_its_value_to_the_joiner`, `exit_abandons_owned_mutexes_and_hands_the_value_to_the_joiner` |
| A mutex received by handoff is owned by its new owner: that owner's exit abandons it for the next waiter and later lockers | `a_mutex_received_by_handoff_is_abandoned_when_its_new_owner_exits` (unit and coordinator) |
| Caps refuse before `block` is called | `caps_are_checked_before_anything_blocks` |
| A refused completion keeps the handed-off mutex and the resolved wait | `a_refused_completion_keeps_what_the_wait_consumed` |
| A resolved wait is handed over exactly once; refusals and skipped waits keep their place | `a_resolved_wait_is_handed_over_exactly_once` |
| A failed `block` records nothing and loses no signal | `a_failed_block_records_nothing` |
| `drain` returns every token and leaves objects usable | `drain_returns_every_token_and_clears_waits` |

The wait unit tests (`services::waits`) and the coordinator wait tests were each
run 100 times in debug and in release, as separate test-binary runs, each
under a 120 s timeout: 100/100 passed in all four, with no timeouts. Every
coordinator test also bounds its own driver loop (20 s), so a lost wakeup
fails instead of hanging.

Twenty-nine targeted mutations of `waits.rs` were each caught by at least one
test, and the file was restored byte for byte afterwards. Only the one that
makes the table spin is caught by the per-run timeout; every other one fails
an assertion:

- lost wakeup: an auto signal with a waiter does not wake it
- lost wakeup: a stored signal is ignored by a later wait
- lost wakeup: a wait resolved in its blocking epoch is dropped instead of
  kept for the next epoch
- double resolution: `wake` neither guards a resolved waiter nor removes its
  deadline, so expiry resolves a signalled waiter a second time
- a resolved waiter left in its object queue (fails, does not spin, because
  `wake_all` stops at an entry it cannot resolve)
- `wake_all` ignoring a failed wake on such a stale entry (spins: timeout)
- wrong wake count: a manual signal wakes one
- wrong wake count: an auto signal wakes all
- deadline off by one: expiry only after the deadline
- deadline off by one: a zero timeout blocks
- LIFO instead of FIFO wake order
- unlock does not hand ownership to the woken waiter (two owners)
- a handoff does not record the new owner's ownership, so its exit does not
  abandon the mutex
- exit does not abandon owned mutexes
- close does not wake event waiters
- waiter cap off by one
- an expired deadline wins over readiness
- completion reports `Timeout` instead of the recorded outcome
- `complete_ready` completes waits blocked in the current epoch
- `drain` leaves threads marked waiting
- completion leaves the caller marked waiting
- a timed-out join keeps the join slot
- relocking an owned mutex blocks instead of `Deadlock`
- unlock by a non-owner is accepted
- abandonment is not permanent (a later lock acquires)
- a second concurrent joiner is accepted
- closing a running thread detaches it
- an unrepresentable relative deadline becomes infinite
- a refused completion drops the resolved wait

### Decisions

Each decision is enforced in `waits.rs`, proved by the tests named in it and
guarded by a mutation that those tests catch (see Evidence).

- **Decision: the driver-side table supersedes the participant-side kernel
  waits of the #66/#67 design note** (step 3 of section 2.5, the `admit_wait`
  rejoin, and the join/mutex/event/sleep rows of section 2.6) — because
  nw-kernel waits block the calling host thread on a condition variable, a
  blocked participant is already parked inside `Participant::call` on the
  coordinator and cannot also wait in the kernel, and the driver must never
  block. The coordinator's `block`/`complete` rejoin already replaced
  `admit_wait`, so a participant never readmits itself. Consequence for #66:
  the guest thread lifecycle calls `Waits::exit` for every guest thread and
  uses its `Waits::thread` handle as the caller identity, so mutex ownership
  and abandonment are tracked once, in this table. Proved by every
  coordinator test in `tests/waits.rs` (waits complete on the driver while the
  participant stays parked) and by
  `a_mutex_received_by_handoff_is_abandoned_when_its_new_owner_exits`;
  mutations: handoff not recorded as ownership, exit not abandoning.
- **Decision: FIFO wake order per object; completions in resolution order**
  — because it is deterministic and testable, it never starves a waiter,
  and it is the order of FreeBSD's umtx sleep queues among waiters of equal
  priority. Guest thread priorities are not modelled yet. Proved by
  `auto_events_wake_one_in_fifo_order_and_coalesce_manual_events_wake_all`,
  `mutex_hands_off_to_exactly_one_owner_in_fifo_order` and
  `one_eight_and_sixty_four_waiters_wake_by_reset_mode`; mutation: LIFO.
- **Decision: guest mutexes are error-checking, and an owner's exit
  abandons the mutex permanently** — because error-checking is FreeBSD's
  default `pthread_mutex` type (relock is `EDEADLK`, unlock by a non-owner is
  `EPERM`), and nw-kernel already defines owner death as permanent
  `OwnerDied`. A non-robust POSIX mutex would leave its waiters blocked
  forever; an explicit abandoned result is strictly more diagnosable. Relock
  is `WaitError::Deadlock`, a non-owner unlock `WaitError::NotOwner`, and an
  abandoned mutex answers `Outcome::Abandoned` to every later lock: the
  recursive and robust (`EOWNERDEAD` recovery) kinds are unsupported and have
  no constructor. Proved by `mutex_hands_off_to_exactly_one_owner_in_fifo_order`,
  `exit_abandons_owned_mutexes_and_hands_the_value_to_the_joiner` and
  `an_exiting_owner_abandons_its_mutex_and_hands_its_value_to_the_joiner`;
  mutations: relock blocks, non-owner unlock accepted, abandonment not
  permanent.
- **Decision: one joiner per thread at a time, a successful join releases
  the handle, and detach is unsupported** — because POSIX leaves concurrent
  joins undefined and FreeBSD refuses a second joiner (`EINVAL`), and a
  joined thread's identity must not be reusable. A second joiner is
  `WaitError::Busy`, a self-join `WaitError::Deadlock`, and closing a running
  thread is `WaitError::Busy` rather than an implied detach. Proved by
  `exit_abandons_owned_mutexes_and_hands_the_value_to_the_joiner`; mutations:
  second joiner accepted, closing a running thread detaches it, a timed-out
  join keeps the join slot.
- **Decision: a relative timeout whose deadline does not fit is `Overflow`,
  a guest error, not an infinite wait** — because nw-kernel's
  `deadline_after` and `GuestClock` reject overflow rather than saturate, so
  one rule holds for every deadline, and an unrepresentable value never
  silently becomes a different wait. Proved by
  `deadlines_convert_wall_time_once_and_reject_overflow`; mutation: an
  unrepresentable deadline becomes infinite.
- **Decision: completion never rolls back what a wait consumed** — because a
  handed-off mutex or a consumed auto signal may already be observed by other
  threads, so undoing it would lie to them. This matches FreeBSD, where a
  failed copy-out reports `EFAULT` without undoing the operation that
  produced the result. A refused completion keeps the wait resolved, with its
  outcome and any handed-off ownership, until a later completion succeeds. A
  result destination that fails `check` gets a guest error code in the
  reply; a copy that fails after a passed check is a host failure and aborts
  the session. Proved by `a_refused_completion_keeps_what_the_wait_consumed`,
  `a_resolved_wait_is_handed_over_exactly_once` and
  `zero_and_expired_timeouts_answer_without_blocking_and_expiry_is_exact`;
  mutation: a refused completion drops the resolved wait.

Unsupported objects (semaphores, event flags, condition variables, recursive
and robust mutexes, detach, priority inheritance) are not in the `Wait` enum
or the constructors, so no call can reach a fake implementation; the provider
registry keeps their imports `Unsupported`.

### Limits

- Model port only. Native participants, the #66 thread lifecycle (which must
  call `exit` and map participants to thread handles) and real import binding
  are later slices.
- Completions need driver epochs: the driver must seal an epoch while
  `has_ready()` is true and once `next_deadline()` has passed. A driver that
  does not delays completions; it never loses them.
- A wait resolved in its blocking epoch completes one epoch later.
- Only the listed objects. Priority inheritance, robust-mutex recovery,
  recursive mutexes, detach, semaphores, event flags and condition variables
  are unsupported.
- No remaining-time write-back. A service that needs it adds the deadline
  to `Completion` with its first user.
- Benchmarks (trap path versus direct bridge at 1/8/64 waiters) are a later
  slice.

## Registry and clock evidence

All of the following were run on Windows: formatting check, all-target Clippy
with warnings denied (host and the `x86_64-unknown-linux-gnu` target), and
workspace debug and release tests. Linux tests were not run locally. The tests
are 12 registry/preflight tests, 2 of them end to end over real `LinkageReport`s,
and 7 clock tests. They cover:

- a missing required provider, trap and unsupported status
- duplicate keys
- module and library version mismatch
- weak trap binding and unresolved weak imports
- `STT_NOTYPE` acceptance and object/TLS rejection
- linkage-outcome passthrough
- NID validation
- output order and ids that are identical across 64 registration permutations
- name, signature, provider-count and import-count caps at equality and one above
- 32-bit truncation with garbage upper bits
- redacted diagnostics
- an authored importer and guest exporter (`ExactCandidate` skipped), with a weak,
  a defined, a required, an untyped, a missing and an object import, through
  the real container, sparse plan, #62 report and preflight path
- the clock domain table, process-start exclusion and `NotStarted` wall deadlines
- TSC and frequency agreement over 5 seconds, and flooring of inexact tick lengths
- conversion overflow at the boundaries
- wall changes that leave monotonic time and deadlines unchanged
- monotonic readings that never go backward and repeat exactly over 200 manual steps
- the real clock

Twenty isolated mutations were each caught by at least one test, and the
restored source passed afterwards. The mutations were:

- trap bound for a required import
- version mismatch reported as missing
- library version ignored
- duplicate accepted
- ambiguous treated as guest-supplied
- import cap off by one
- kind check removed
- `STT_NOTYPE` rejected
- truncation removed
- unresolved weak skipped
- adapter ignores definitions
- adapter ignores the identity kind
- NID not validated
- tick conversion wraps
- `ticks_to_ns` rounds up (`div_ceil`)
- process start not excluded
- `set_wall` advances the monotonic clock
- expired wall deadline not clamped to now
- unset wall offset treated as zero
- CPU time faked from monotonic time

The independent review found four of these surviving the first revision: the
adapter's definition and kind projections, the unset wall offset and `div_ceil`.
They are caught now. CI and contributor review are still required.

## Registry and clock limits

- Every undefined symbol counts as an import, even one with `relocation_uses == 0`.
  The report does not show that relocation counts cover runtime lookup.
- Dependency (`DT_NEEDED`/module import) requirements are not checked against
  the registry. A missing symbol already blocks.
- Data-object imports, FP and aggregate arguments, argument decoding, handlers,
  marshalling and CPU-time accounting are later slices. Waits list their own
  limits in their section.
- `nw-loader`'s `test-fixtures` feature exposes authored synthetic builders to
  other crates' tests. It is a dev-dependency feature only.

## Decisions made, and why

- **Weak imports with no provider are blocked, never bound to null.** Decision:
  block, with an explicit `DiagnosticTrap` as the only opt-in — because #62
  leaves weak policy unverified and a silent null binding would change guest
  control flow without evidence. A trap is not ELF null resolution: it gives
  the symbol a non-null address, so guest code that guards a call with
  `if (&sym)` takes the call path and stops at the trap, where an ELF null would
  skip it. That stop is visible, which is the fail-closed outcome. #65's weak
  policy may add null binding later as a per-import choice backed by evidence.
  Implemented: `classify` in `services/preflight.rs` binds a trap only for a
  weak import; tests `weak_imports_may_bind_a_trap_but_never_an_invented_null`
  and `real_report_binds_services_and_skips_guest_and_defined_symbols`.
- **Versions match exactly.** Decision: exact match — because no
  version-compatibility data exists, and a range would accept an unverified ABI.
  A range needs #65's version policy and evidence first. Implemented: the
  registry key includes both versions; test
  `versions_match_exactly_in_both_namespaces`.
- **Unreferenced undefined symbols are still required** (see Limits). Decision:
  required — because relocation counts do not show runtime lookup, so
  `relocation_uses == 0` does not prove a symbol is unused. Implemented:
  `preflight` never reads `relocation_uses`; test
  `real_report_blocks_missing_required_and_non_function_imports` asserts zero
  uses for both blocked imports, and
  `real_report_binds_services_and_skips_guest_and_defined_symbols` asserts zero
  uses for two imports that are still bound to implemented providers.
- **Absolute wall-clock waits are converted to a monotonic deadline once, at
  wait start; later `set_wall` calls do not move them.** Decision: convert once,
  rather than follow wall changes (POSIX) or reject absolute waits — because it
  keeps every deadline in the one monotonic domain the kernel waits on, needs no
  rescan of waiters on `set_wall`, and only the bootstrap sets the wall offset,
  so no startup wait can observe the difference. Rejecting would block guests
  that use absolute timed waits for no gain. Implemented:
  `GuestClock::wall_deadline`; test
  `wall_changes_never_move_monotonic_time_or_deadlines`.
- **The virtual TSC is read through #63's translator.** Decision: #63 translates
  `RDTSC`/`RDTSCP` into a `Tsc` read; native pass-through is not used — because
  the guest must see exactly `tsc_hz` ticks per monotonic second, which the host
  TSC does not guarantee. `RDTSCP` returns `TSC_AUX` = 0 in ECX — because the
  coordinator models no guest CPU placement, 0 is a valid CPU number, and the
  host value would expose host CPU layout and vary between runs. `RDPID`
  reads the same `TSC_AUX` MSR, so #63 must translate it to the same constant,
  never pass it through. Implemented: `clock::TSC_AUX` and
  `GuestClock::rdtscp` in `nw-kernel`; test
  `tsc_and_reported_frequency_agree_by_construction`. The translator's
  `RDTSC`/`RDTSCP`/`RDPID` lowering uses these; it lands with the #63 native
  import path.
- **Undefined `STT_NOTYPE` imports are treated as functions for provider
  binding.** Decision: function — because assemblers and linkers commonly emit
  undefined references as `STT_NOTYPE`, and a provider binding is a function
  entry. Object, TLS and other kinds still block, since they need data
  placement. Implemented: `STT_NOTYPE`/`STT_FUNC` check in `classify`; tests
  `guest_supplied_definitions_and_linkage_failures_are_not_service_bindings`
  and `real_report_binds_services_and_skips_guest_and_defined_symbols`.

The new code of this revision was mutation-checked and restored exactly:
`TSC_AUX` 1, `rdtscp` reading monotonic nanoseconds instead of ticks, and
preflight skipping unreferenced imports each failed a test. The earlier
decisions are covered by the mutation list in Evidence.
