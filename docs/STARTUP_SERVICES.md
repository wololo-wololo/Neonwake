# Startup service providers, guest clock and waits (#67)

This document covers five #67 slices: the scoped provider registry with
import preflight (`nw_exec::services`), the guest clock model
(`nw_kernel::clock`), argument/result marshalling over the coordinator's checked
service access, two-phase blocking waits (`nw_exec::services::waits`), and the
first concrete providers (read-only files and events/mutexes behind an import
dispatcher, `nw_exec::services::Dispatcher`). The first two are non-executing.
Marshalling, waits and providers run over the execution coordinator's
interface without changing it, and are proved on the model port only. None of
them binds a relocation or closes #67 or #16. A benchmark suite measures
all of them (see Startup service benchmarks). The POSIX adapter is described
in [POSIX clock_gettime](POSIX_CLOCK_GETTIME.md).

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
| `Buffer { len, null, write }` | A guest range the provider copies itself in bounded chunks. It is checked whole but never staged. |
| `Ret` | `Void` or `Int { width, signed }`. |

`Width::truncate` and `Width::sign_extend` implement the integer rule. Pointer
arguments declare nullability explicitly. They decode as full 64-bit guest
addresses, never truncated: null for `Null::Allowed` means no buffer, and null
for `Null::Rejected` is a guest error, never an empty success.
`Len::Fixed(n)` needs `1 <= n <= 64 KiB`. `Len::Arg(i)` names an unsigned
integer argument that holds the byte length, checked against the same 64 KiB
cap at call time. The fixed lengths and string maxima of one signature must
total at most `MAX_COPY` (64 KiB), so every registered signature can be called.
`Buffer` lengths are capped by `MAX_UNSTAGED` (64 MiB) instead, per argument
and per signature, and do not count toward `MAX_COPY`.
A signature has at most 16 arguments. Arguments after the sixth are stack
slots. FP and aggregate arguments are not declared yet. They come with the #63
executor.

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

## Argument and result marshalling

`services::decode(&mut ServiceAccess, &Signature, &Request)` decodes one import
call, `Args::write` writes its outputs and `Ret::reply` builds the
`Reply::Return { rax, rdx }`. Every result is
`Marshalled<T> = Result<Result<T, Fault>, Error>`:

- `Ok(Err(Fault { arg, error }))` is a guest-visible argument failure. The
  provider chooses the guest error code, for example an EFAULT-like value, and
  answers with `respond`. `Fault::arg` is the argument index. `ArgError` is
  `Null`, `Fault` (unmapped, not permitted or wrapping), `TooLarge` (a length
  above 64 KiB, or 64 MiB for a `Buffer`, or a call above `MAX_COPY` staged or
  `MAX_UNSTAGED` unstaged bytes) or `Unterminated`.
- `Err(Error)` is never a guest code. A failed range check is a guest fault
  only for `OutOfBounds`, `Permission` or `Overflow`. Any other check error
  (busy, poisoned, stale, closed) is a host-side error, and so is any copy
  that fails after its range check passed.
- What the provider does with `Err` depends on the error. `Memory(Busy)` before
  any write of the call is contention. The session is still live, so the
  provider may retry: it answers with `block` and decodes again in a later
  sealed epoch. Every other error, and any error after a write landed (the
  session has already failed), is answered with `Coordinator::abort`. This is
  narrower than docs/EXECUTION_COORDINATOR.md, which lets a service turn a
  copy failure before any write into a guest error code. Marshalling never
  does that for contention, because busy memory is not a bad guest pointer.

**Decoding** runs three passes, each in argument order, and the first failure
wins: (1) raw slots and nulls, (2) lengths against the caps, before any guest
memory is touched, (3) memory. Arguments 1 to 6 come from `Request.args`.
Arguments 7 and up are read with one checked copy from `[rsp + 8 + 8k]`. An
unreadable stack slot is the host failure `Error::Stack`, not a guest code:
the caller broke the ABI, and a native callee would fault. `Int` arguments,
length arguments included, are truncated or sign-extended by `Width`. A zero
length touches no memory at any non-null address. Null is still rejected where
declared. Inputs are checked for read permission and then copied into one
staging buffer that is reserved once. Outputs and `Buffer` arguments are
checked whole during decoding, for write permission where they are written,
and are not copied. So a provider sees a bad destination before it has side
effects. `Args::output_len(i)` is the declared length of a non-null output and
`None` for a null one. `Args::buffer(i)` is the checked `(address, len)` of a
non-null `Buffer`.

**Strings** are read in chunks that start at 64 bytes, never past the
declared maximum. A chunk that reaches unmapped or unreadable memory is
halved until it is readable, and the next chunk is twice the last one read.
So a string that ends just before a hole succeeds at any mapping granularity,
and one that runs into the hole is a `Fault`. No NUL within the maximum is
`Unterminated`, never a prefix, even when a NUL follows just past it.

**Outputs** are all or nothing. `Args::write` takes one slice per output
argument, in argument order. A slice may be shorter than the declared length,
like a short read. Only that prefix is written, and the bytes after it stay
unchanged. A null output takes an empty slice. A wrong slot count, or a slice
longer than declared (any bytes for a null output), is a provider bug. It
returns `Error::Host` before any write. Before the first write, `write` checks
every output prefix and every writable `Buffer` again, because a write-back
after a wait must revalidate. A guest fault writes nothing. A copy that fails
after the checks is a host failure. Once one write has landed, the
coordinator's service access also ends the session with `Error::Host`.
Overlapping outputs are written in argument order.

**Unstaged buffers.** A provider copies a `Buffer` itself through
`ServiceAccess::read`/`write`, in chunks it bounds (for example `MAX_COPY`).
It writes a buffer only after `Args::write` has succeeded, even with no
staged outputs (`write(access, &[])`), so every destination is checked before
the first write. A buffer that is written only in part follows the same rule
as a short output: the guest sees the length the provider returns.

**Provider obligations.** Decoding finds bad arguments before side effects.
The write-time recheck can still fault after a provider acted, for example on
a write-back after a wait in a later epoch. Before it replies with the fault
code, the provider must undo every side effect that can be undone, for
example by closing a handle or descriptor it just created. A side effect that
cannot be undone, such as a mutex that is now held, must be specified per
service.

**Results.** `Ret::reply(value)` zero- or sign-extends a narrow result to 64
bits and sets RDX to zero. `Void` returns zero.

## Caps and costs

| Operation | Cost | Cap, checked first |
| --- | --- | --- |
| `Registry::new` | O(P log P) key comparisons of names up to 255 bytes, O(P) memory, two fallible allocations; the sort is in place | P <= 4,096. Names are 1 to 255 bytes. Signatures are checked in O(A), A <= 16. |
| Provider lookup | O(log P) key comparisons: two range searches and one version search | none |
| `preflight` | O(I log P) for I report symbols, O(I) output memory with fallible growth | I <= 262,144, the #62 default symbol cap |
| NID check | O(1), 11 bytes | none |
| `decode` | O(A + B) for A arguments and B bytes staged, plus O(log M + k) per range check over M mappings with k mappings crossed. A `Buffer` costs one check, not a copy. | A <= 16. Each staged length <= 64 KiB. Inputs, outputs and string maxima <= 64 KiB per call. `Buffer` lengths <= 64 MiB per call. All caps are checked before guest memory is touched. |
| String of L bytes | At most 2L + 64 bytes copied and O(log max) checks, next to a hole included | max <= 4 KiB |
| `Args::write` | O(A + B): one check per output prefix and writable buffer, then one write per output | as above |
| Provider `Buffer` copy | O(len) in chunks the provider bounds, one O(log M + k) check per chunk copy | len <= 64 MiB |
| `Ret::reply` | O(1) | none |

The import cap is compared with the report's exact symbol count before any
classification. These timings are from two runs of a throwaway, uncommitted
release-build harness on one development machine, where every import binds.
They are not a benchmark, and the committed suite (see Startup service
benchmarks) supersedes them:

| Providers | Imports | Registry build (noise) | Preflight | Per import |
| --- | --- | --- | --- | --- |
| 64 | 4,096 | 10-16 us | 0.47 ms | 114 ns |
| 512 | 32,768 | 13-24 us | 7.4 ms | 224-226 ns |
| 4,096 | 262,144 | 144 us | 80-81 ms | 303-309 ns |

The registry build column is dominated by fixed overhead and timer noise. It is
not even monotonic between the two smaller sizes, so read it only as "well under
a millisecond". Per-import preflight time grows with log P and cache size, not
linearly with P. The suite's registry builds take 5.4-8.6 us, 52 us and
0.55-0.59 ms at P = 64, 512 and 4,096 (still under a millisecond), with
different synthetic keys, so the columns are not comparable.

Marshalling memory per call is one staging buffer of at most 64 KiB, reserved
once with a fallible allocation, plus fixed arrays of 16 entries. Every
checked copy (an input, a string chunk, the stack slots) also makes five
heap allocations inside `nw_memory::Memory`'s copy path on the model port
today. PR #79 is expected to make copies within one mapping
allocation-free. Checks alone (outputs, `Buffer`s) make none (measured in
Startup service benchmarks). String
copies were counted on the model port, with a 4 KiB maximum. These are
counts, not timings:

| String length | Bytes read | Range checks |
| --- | --- | --- |
| 0 | 64 | 1 |
| 10 | 64 | 1 |
| 100 | 192 | 2 |
| 1,000 | 1,984 | 5 |
| 4,095 | 4,096 | 7 |

A 299-byte string that ends one byte before a hole takes 15 checks.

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

- **Decision: the four first-launch services take the decoded shapes:
  the splash call reads no argument, initialization takes one record
  pointer and accepts only null, the initial user is a 4-byte output and
  the list a 16-byte output of four u32 ids, each answering 0, because
  those are what the call sites pass and read** (enforced by
  `the_first_launch_user_calls_follow_their_decoded_layout` and, from
  real guest instructions on both memory backends,
  `first_launch_user_calls_answer_the_profile_on_both_backends`).
- **Decision: every error of those four services is refused, never a
  guest code, because their only call sites ignore the result and so
  prove no error convention; the SCE kernel status of #171 is a different
  facility and is not reused** (enforced by
  `a_user_call_before_initialization_is_refused`,
  `a_repeated_or_parameterized_initialization_is_refused` and
  `a_bad_user_record_pointer_is_refused_not_answered_efault`).
- **Decision: a user list with a slot no profile user fills is refused,
  because the console value of an empty slot is unproven (the caller
  zeroes the record first, which proves neither that the slot is written
  nor with what)** (enforced by
  `a_missing_user_or_unfilled_list_slot_is_refused_never_invented`,
  `a_list_slot_with_no_user_is_refused_not_invented` and
  `an_unproven_list_slot_ends_the_session_on_both_backends`). Until that
  value is proven, only a 4-user profile passes the list call.
- **Decision: `SplashHide` answers 0 without acting, because Neonwake
  shows no splash screen, so none remains after the call; a future host
  splash must be hidden here** (enforced by
  `the_first_launch_user_calls_follow_their_decoded_layout`).
- **Decision: the two online checks of the bundled web-API module (a
  text filter and a communication-restriction query) get no offline
  answer, because no decoded call site shows the title handling a
  "not available" result; the host imports they reach stay unbound**
  (enforced by `required_imports_bind_only_to_implemented_providers`:
  preflight blocks a required import with no implemented provider).
- **Decision: the device services take the decoded pad shapes (see
  "Local users and input devices"), because the call sites are now
  decoded; what they leave unproven is left zero or refused** (enforced by
  `device_calls_follow_their_decoded_shapes_and_handle_lifetimes` and,
  from real guest instructions on both memory backends,
  `pad_calls_deliver_only_the_connected_byte_on_both_backends`).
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
- Wait benchmarks at 1/8/64 waiters are in Startup service benchmarks. A
  direct bridge does not exist yet, so only the trap path is measured.

## Providers

`nw_exec::services::Dispatcher` holds the first concrete providers:
read-only files over nw-kernel capability mounts, and events and mutexes
over the two-phase wait table. The canonical Machine integration is covered in
[Canonical Machine service sessions](CANONICAL_SERVICE_SESSION.md). No
real import is bound.

### Which services, and why

Issue #67's implementation sequence lists "thread creation/join and
synchronization; read-only file/module operations" among the first
slices. Design note sections 2.6 and 2.7 (slice 7) give the rows that reuse
existing primitives: mutex and event over the wait table, and read-only files
over `filesystem.rs` capability mounts. `Service` names the repository's own
abstract services. They are not console names, and binding a console import
to one is the private requirement matrix's job. The tests use only synthetic
keys (`svc-module`, `svc-library`, `nid-*`).

| Service | Arguments | Result |
| --- | --- | --- |
| `FileOpen` | path (`Str`, 1,024 bytes with the NUL), flags (u32) | descriptor |
| `FileClose` | fd (i32) | 0 |
| `FileRead` | fd, buffer address (u64), len (u64) | bytes read (i64) |
| `FilePread` | fd, buffer, len, offset (i64) | bytes read; the offset is unchanged |
| `FileSeek` | fd, offset (i64), whence (i32) | new offset (i64) |
| `FileStat` | fd, record (`Out`, 16 bytes) | 0 |
| `PathStat` | path, record (`Out`, 16 bytes) | 0 |
| `EventCreate` | handle (`Out`, 8 bytes), reset (0 manual, 1 auto), initially signalled | 0 |
| `EventSignal`, `EventClose` | handle (u64) | 0 |
| `EventWait` | handle, timeout (ns) | 0 |
| `MutexCreate` | handle (`Out`, 8 bytes) | 0 |
| `MutexLock` | handle, timeout (ns) | 0 |
| `MutexTrylock`, `MutexUnlock`, `MutexClose` | handle | 0 |

The thread, key and errno services are listed in Threads, thread keys and
errno below.

The abstract services listed above return the negated guest error number in RAX,
sign-extended from
the declared result width. The stat record is the file size (u64 LE), the mode
`S_IFREG | 0444` (u32) and a zero u32. Semaphores, event flags, condition
variables and directories have no service (the microsecond sleep and event queues are in Sleep and event queues below).
Their imports stay `Unsupported` until the matrix shows a need for them.
Module lifecycle requests are classified in [module lifecycle](MODULE_LIFECYCLE.md).
Directories are typed unsupported: a directory path is ENOENT (no directory
object exists), `O_DIRECTORY` on a file is ENOTDIR as in FreeBSD `vn_open`,
and `SEEK_DATA`/`SEEK_HOLE` are EOPNOTSUPP. FreeBSD implements those two
whences through `VOP_IOCTL(FIOSEEKDATA/FIOSEEKHOLE)` and returns an error
when the file system lacks them, so a typed refusal is a FreeBSD outcome; a
fabricated offset is not.

#### POSIX error convention for files (#132)

`PosixOpen`, `PosixClose`, `PosixRead`, `PosixPread` and `PosixLseek` have
the FreeBSD amd64 libc signatures of `open`, `close`, `read`, `pread` and
`lseek`. `open` flags are a C `int`, and its variadic mode is never consumed
because creation is EROFS. `Service::file_bridge` maps each one to its authored
service, so descriptors, cursors, the offset lock, read-only capabilities,
prefix copy-out and error order are shared, not duplicated. Only the error
answer differs, as in the FreeBSD `read(2)`/`open(2)` RETURN VALUES: `-1` in
the declared result width, with the four-byte code written to the calling
thread's errno word (`ErrnoLocation`). Success never writes errno. A read or
seek that blocks keeps the caller's errno word and writes it when it
completes, in the epoch that answers it (`errno::answer`), after revalidating
the wait like any partial copy, so a cancelled call writes no errno. The five form one
catalog family. Stat has no POSIX form: FreeBSD `struct stat` is not the
authored 16-byte record, and no layout is invented. Binding a console import
to these services is still the private requirement matrix's decision; this
admits no import by name.

#### SCE status convention for files (#132)

`KernelOpen`, `KernelClose`, `KernelRead`, `KernelPread` and `KernelLseek`
are the kernel file API: the same signatures as the POSIX services (`int`
results for open and close, `ssize_t`/`off_t` for read, pread and seek).
`Service::file_bridge` maps them onto the same authored services, so only the
error answer differs again: the error's SCE kernel status, `0x8002_0000 |
code` as a negative 32-bit `int`, sign-extended to 64 bits (`Errno::status`).
No errno word is written, and a blocked read or seek carries the convention to
its completion like the POSIX one. Success values are unchanged (a descriptor,
`0` for close, a count or an offset).

- Decision: one status per FreeBSD code, `0x8002_0000 | code`, for codes
  `1..=94` only, because the public SCE kernel error table and FreeBSD
  `errno.h` give each of those numbers the same name and diverge from 95
  (FreeBSD `ENOTRECOVERABLE`) (enforced by
  `errno_status_follows_the_public_kernel_table_through_ecapmode_only`).
- Decision: an error without a confirmed status refuses the call with
  `UnsupportedProfile` instead of inventing a status, because a wrong status
  is a silent wrong answer (enforced by
  `a_status_answer_refuses_an_error_without_a_confirmed_status`). The file
  services produce no such code.
- Decision: the status is sign-extended in every result width, because
  callers test an `int` result by its sign and use a 64-bit read or seek
  result whole, so the same negative value must reach both (enforced by
  `kernel_file_services_answer_the_sce_status_and_never_touch_errno`).
- Decision: no kernel stat, because the console stat record is not the
  authored 16-byte record, and call-site evidence covers only a few of its
  fields, not the whole layout. Those imports stay first-stop refusals.

The five form one catalog family, apart from the POSIX one. As with the POSIX
services, binding an import to them is the private requirement matrix's
decision.

#### Queued reads (#132)

A second read path names files by a read id and reads them through command
buffers: the caller encodes read and label records into a guest buffer, submits
it, and either polls a label in guest memory or waits for the submission.
`services::queued` serves both halves, and both are host imports, so the record
encoding is ours. It reuses the authored file services: lookups go through
`Files` (normalization, the read-only manifest, capability refusals) and every
read runs on the existing read pool (`Reads`, owned by a submission instead of
a blocked call), so slicing, per-epoch copy caps and cancellation are shared.

| Service | Arguments | Result |
| --- | --- | --- |
| `QueuedResolve`, `QueuedResolveEach` | prefix (`Str`), path pointer array, count (u32), ids out (u32 each), sizes out (u64 each), an opaque word | 0 |
| `QueuedStat` | id (u32), record | always `-1` |
| `QueuedSubmit` | command buffer object, priority (u32) | 0 |
| `QueuedSubmitResult` | object, priority, result (`Out`, 4 bytes), submission id (`Out`, 4 bytes) | 0 |
| `QueuedWait` | submission id (u32) | 0, once it ran |
| `CommandsCreate`, `CommandsDestroy`, `CommandsReset` | object | 0 |
| `CommandsSetBuffer` | object, base, size | 0 |
| `CommandsWriteLabel` | object, label address, value, flags | 0 |
| `ReadCommandsCreate`, `ReadCommandsDestroy` | object, two opaque words | 0 |
| `ReadCommandsFile` | object, two opaque words, id, destination, length, offset (stack) | 0 |

A record is 32 bytes: a kind (u32, 1 read, 2 label), then for a read its id
(u32), destination, length and file offset (u64 each), and for a label its
value (u32), address (u64) and two zero words. A submission reads the records
back from the guest buffer, checks all of them, then runs them in order. A read
runs to its end on the read pool. A label is written in a sealed epoch once
every earlier record has run, so its bytes are in guest memory first. Read ids
start at 1, one per normalized path for the session. The file stays pinned in
`Files` with no descriptor and closes at session end. Submission ids start at
1, are shared by both submit forms and are never reused.

- Decision: the kernel half answers `-1` with the code in the caller's errno
  word, not an SCE status, because private call-site evidence shows the
  caller's own wrapper turns `-1` and errno into a status (enforced by
  `queued_resolve_names_each_path_once_and_answers_posix_errors`).
- Decision: fixed 32-byte records written into the guest's buffer and read
  back at submit, because encoder and consumer are both ours and a read with
  its label (64 bytes) fits well inside the smallest buffer the private
  evidence shows; the guest may rewrite its buffer, so submit checks every
  record (enforced by
  `records_fit_the_guest_buffer_and_are_this_module_s_own_encoding` and
  `submitted_records_are_checked_before_any_of_them_runs`).
- Decision: a command buffer object is a key for host state, never
  dereferenced, because its guest layout is not ours to define (enforced by
  the unit tests, whose object address is unmapped).
- Decision: a submit with a bad record runs none of them: an unknown id is
  EBADF, an unwritable destination or label EFAULT, an unknown kind or a
  nonzero reserved word EINVAL, as the authored services use those codes
  (enforced by `submitted_records_are_checked_before_any_of_them_runs`).
- Decision: a label is written only after the reads before it are whole,
  driven by read completion and never by a timer (enforced by
  `a_queued_read_writes_its_label_only_after_every_byte_landed`, which holds
  the reads across epochs and a long clock advance, and by
  `queued_reads_from_guest_code_land_before_their_labels_on_both_backends`).
- Decision: a label is a 32-bit write and a value above 32 bits or nonzero
  flags is refused, because the proven caller clears the label before it
  submits and compares it with a small value, which a 32-bit write satisfies
  for either compare width without touching bytes it may not own (enforced by
  `queued_calls_without_a_proven_answer_end_the_session`).
- Decision: `QueuedWait` blocks on the coordinator until its submission has
  run, answers 0 at once for one that already ran, and refuses an id never
  issued with EINVAL; a failed submit issues no id. A wait blocked in the
  epoch its submission ends completes in the next one (enforced by
  `queued_submissions_have_unique_ids_and_a_wait_blocks_until_its_submission_ran`
  and `a_wait_blocked_in_the_epoch_its_submission_ends_completes_in_the_next`).
- Decision: the result word is 0 when the submission is accepted, because a
  submission either runs whole or ends the session, so no other result is
  observable (enforced by the same test).
- Decision: priority is accepted and ignored. Each submission runs its records
  in order, and no order between submissions is promised (enforced by the same
  test, which submits with two priorities).
- Decision: stat is refused with EOPNOTSUPP for a known id (EBADF for an
  unknown one) and writes nothing, because the record layout is not proven
  and the manifest keeps no modification time, so even the one field the
  evidence shows would be an invented value. The private evidence shows the
  caller tolerates a failed stat (enforced by
  `queued_resolve_names_each_path_once_and_answers_posix_errors`).
- Decision: the opaque last resolve word is never written. A failed one-path
  resolve is its guest error, with nothing written. Any failure of a
  many-path or per-path resolve ends the session, since that word may carry
  meaning in such an answer (enforced by both resolve tests).
- Decision: a resolve joins prefix and path only when the readings with and
  without a separator name the same path; otherwise the session ends, because
  which reading is meant is not proven. A count of 0 ends it too; more than
  `MAX_RESOLVE` is `Limit` (enforced by
  `queued_calls_without_a_proven_answer_end_the_session`).
- Decision: a read past the end of its file ends the session at submit,
  because neither a short read nor an error is proven (same test).
- Decision: every command library refusal ends the session (unknown, null or
  doubly created object, a record before its buffer or read object, a full or
  unwritable buffer), because no status of that library is known (same test).
- Decision: cancellation drops queued submissions and returns the blocked
  waits' tokens; nothing is written after it (enforced by
  `a_cancelled_session_drops_its_queued_waits_and_writes_no_label`).
- Decision: the counter-write and counter-wait records, the buffer base and
  offset getters, and the library's memory-mapping half stay unbound
  first-stop refusals. No sequence proven so far needs them; the
  memory-mapping half is next.

Costs: a resolve is O(count (L + log F)) for paths of L bytes over F files; a
submit is O(R + log S) for R records and S submissions, plus one range check
per record; running a submission is O(1) per record plus its reads. Caps:
`MAX_RESOLVE` paths per call, `MAX_COMMAND_BUFFERS` objects,
`MAX_SUBMISSIONS` unrun submissions, 64 KiB of command bytes staged per
submit, and 32,768 records charged across pending submissions. Each limit
returns `Limit` when exceeded. The record charge is released when the
submission finishes and drops its command storage. The two halves are
separate catalog families. Binding an import to them is still the private
requirement matrix's decision.

#### Sleep and event queues (#132)

A poll loop sleeps a few microseconds between polls of a label, a shutdown
loop sleeps longer, and the display loop waits on an event queue for its
flips with a timeout. All of them run on the existing wait table and guest
clock: a sleep is the table's `Wait::Sleep`, and a queue is a new
`Kind::Queue` object, waited on like an auto-reset event that no event
service can reach (`services::equeue`).

| Service | Arguments | Result |
| --- | --- | --- |
| `SleepMicros` | microseconds (u32) | 0 |
| `EventQueueCreate` | handle (`Out`, 8 bytes), name (u64, not read) | 0 |
| `EventQueueDelete` | handle (u64) | 0 |
| `EventQueueWait` | handle, event array (u64, never written), count asked (i32), count (`Out`, 4 bytes), timeout (`In`, 4 bytes of microseconds, or null) | 0 |
| `DisplayAddFlipEvent` | queue handle, display (i32), user data (u64) | 0 |

The four kernel services answer like the POSIX file services: `-1`, with the
code in the calling thread's errno word. A blocked sleep or wait writes errno
in the epoch that completes it. `DisplayAddFlipEvent` is a display library
call: it answers a negated code, as the other display services do, and joins
their catalog family. The sleep is a family of its own and the three queue
calls are another.

- Decision: the kernel services use the POSIX convention, not the SCE
  status of the kernel file services, because the private call-site evidence
  shows each caller either ignores the answer or tests it only against zero,
  and the poll loop's wrapper is the same `-1`-and-errno wrapper as the
  queued reads' (enforced by
  `an_event_queue_wait_times_out_on_the_guest_clock_with_count_zero` and
  `guest_sleeps_and_a_queue_wait_advance_the_guest_clock_on_both_backends`).
- Decision: a sleep parks on the guest clock until `now + micros`, and the
  driver's host wait sleeps until that deadline, because the wait table
  already expires deadlines in sealed epochs and the driver never spins; a
  sleep of 0 answers at once (enforced by
  `a_sleep_parks_on_the_guest_clock_until_its_deadline_and_zero_returns_at_once`
  and, on both backends from guest code, by
  `guest_sleeps_and_a_queue_wait_advance_the_guest_clock_on_both_backends`,
  which reads the guest clock around the sleeps).
- Decision: a queue holds at most one pending event, a wait consumes it, and
  waiters wake one per event in FIFO order, because the only proven source is
  a display flip, and the caller handles a flip by reading the flip status, so
  several flips before one wait need to wake it only once (enforced by
  `a_queue_holds_one_pending_event_that_one_wait_consumes_in_fifo_order`).
- Decision: no event record is written; a wait reports only its count, 1
  after an event and 0 after any error, because the proven caller reads the
  count and then the flip status through the display service and never the
  record. User data must be 0, since a record would have carried it; any other
  value ends the session (enforced by
  `an_event_queue_wait_times_out_on_the_guest_clock_with_count_zero`, which
  checks the event array is untouched, and by
  `flip_events_outside_the_proven_shapes_stop_the_session`).
- Decision: the timeout is a 4-byte microsecond count read at the call, and a
  null timeout never expires; a timeout answers `-1` with ETIMEDOUT and count
  0, because that is the kernel's timed-out wait (enforced by
  `an_event_queue_wait_times_out_on_the_guest_clock_with_count_zero`, which
  advances the manual clock one microsecond short of the deadline and then to
  it).
- Decision: the count is checked when the wait is called (EFAULT, nothing
  consumed) and again when it completes, where an unwritable count is EFAULT
  with nothing written, because guest memory may change between the epochs
  (enforced by
  `a_queue_wait_without_a_writable_count_is_efault_and_consumes_nothing`). Only
  a non-null event array and a positive count asked are proven; anything else
  ends the session (enforced by
  `queue_calls_outside_the_proven_shapes_end_the_session`).
- Decision: deleting a queue wakes its waiters with ECANCELED and count 0, as
  closing an event does, and an unknown or deleted handle is EINVAL; an event
  service given a queue handle is EINVAL too (enforced by
  `an_event_queue_wait_times_out_on_the_guest_clock_with_count_zero`).
- Decision: each flip the provider accepts, a blank one included, triggers
  every queue registered for that display once, and a refused flip triggers
  nothing, because an accepted flip is a completed flip in the provider
  (enforced by `each_accepted_flip_wakes_one_queue_wait_with_one_event`).
- Decision: a queue hears one display; registering it again for the same
  display is a no-op, and for another display ends the session, because one
  source per queue is all the evidence shows. A display that is not open is
  EBADF. Closing a display drops its queues' registrations and pending events,
  so a reused display handle never reaches them, and deleting a queue drops
  its registration (enforced by
  `each_accepted_flip_wakes_one_queue_wait_with_one_event`,
  `flip_events_outside_the_proven_shapes_stop_the_session` and
  `flips_trigger_only_the_queues_registered_for_their_display`).
- Decision: a queue wait's completion cookie carries the count address above
  the service index, so completion writes the count without a side table
  (enforced by
  `queue_wait_cookies_carry_their_count_and_plain_cookies_are_unchanged`).
- Decision: without a GPU provider, `DisplayAddFlipEvent` ends the session
  before any guest error, like every display service (enforced by
  `a_flip_event_without_a_provider_stops_the_session`).

Costs: a sleep, create, delete or wait is O(log N) in the wait table's N
objects, plus O(W) for a delete's W waiters; registration is O(log Q) for Q
registered queues; a flip adds O(k (log Q + log N)) for the display's k
queues; closing a display is the same. Caps: queues share the wait table's
object cap and sleeps its waiter cap (`Limit` past each, answered as EAGAIN).
Binding an import to these services is still the private requirement matrix's
decision.

### Contract

- **Building.** `Dispatcher::new(registry, bindings, catalog, files, clock,
  limits, reads)`. `reads` is a `ReadPath { limits, notifier }`: a
  `ReadLimits` (all fields nonzero, else `DispatchError::Limits`) and the
  `Coordinator::notifier()` its host readers wake the driver with. Building
  starts the reader threads (`DispatchError::Thread` if the host refuses
  one); dropping the dispatcher stops and joins them. The bindings are the preflight result, and a binding's position is
  its `ImportId`. The catalog pairs registry keys with services. Each catalog
  key must be registered with exactly `Service::signature()`, and only once.
  Every binding to an `Implemented` provider must have a handler, otherwise
  building fails (`Unknown`, `Signature`, `Duplicate`, `Unhandled`). A weak
  import bound to a `DiagnosticTrap` maps to no service.
- **Serving.** `answer(coordinator, sealed, participant, call)` answers
  every call of `Sealed::calls()`: the steps of a thread's exit
  (`Call::Exiting`, `Call::Returned`; see the exit protocol) and imports.
  It is the only driver entry, because an import can begin an exit whose
  later steps `Sealed::requests()` does not show (a driver that served
  only requests would never answer them). For an import it looks the
  import up in a dense table, decodes the call with `services::decode`,
  runs the provider inside `Coordinator::service` and answers with `respond`.
  A wait that cannot finish, or a read above `sync_max`, answers with
  `block`, and `complete_ready` answers it in a later epoch with the
  service's own return type. `has_ready()` tells the run loop when a sealed
  epoch has such work.
- **Driver loop.** The loop seals an epoch when `has_ready()` holds.
  Otherwise it makes one `Coordinator::wait_for_request` call, bounded by
  the next wait deadline: `Request` seals an epoch, `Notified` (a reader
  landed a slice; see EXECUTION_COORDINATOR.md, driver notify hook) looks
  at `has_ready()` again, and `Timeout` expires waits. A notification sent
  between `has_ready()` and the wait stays pending, so it is not lost.
  After `Coordinator::cancel` or `close`, `drain()`
  returns every token still held (waits, reads and seeks queued behind
  reads). `Err` is a host failure, and the driver answers it with
  `Coordinator::abort`. Host failures are: an unbound or trap import
  (`MissingImport`), a copy failure or contention from marshalling, a kernel
  failure, a source file that ends before its size snapshot, and a read
  buffer that cannot be allocated while none exists. None of them
  ever reaches the guest as a code.
- **Guest error table.** `services::Errno` (`errno.rs`) is the only table.
  Its values come from FreeBSD `sys/sys/errno.h`, and a unit test pins each
  one. `Errno::of_fault(fault, path)` maps marshalling faults: a bad pointer
  is EFAULT; an unterminated string is ENAMETOOLONG when the argument is a
  path (`Service::path_arg`) and EINVAL otherwise; an oversized length is
  EINVAL.
- **Paths.** `files::normalize` handles only absolute guest paths. It drops
  empty and `.` components and refuses every `..` (ENOTCAPABLE). A relative
  path is EOPNOTSUPP, an empty path ENOENT, and a component above 255 bytes
  ENAMETOOLONG. A component that no manifest entry can name (not UTF-8, or
  containing `\` or `:`) is ENOENT. The string ends at its first NUL. The
  result goes to `Services::open_file`, which resolves only files of an
  explicit manifest of already-open host files. No host path is ever built
  from guest input. The future host manifest builder must keep that true
  for links: see Limits.
- **Open.** The checks run in FreeBSD's `kern_openat`/`openflags`/`vn_open`
  order. A bit outside `FUSERALLOWED`, `O_EXEC` together with an access
  mode, or access mode 3 is EINVAL (`openflags()`). With `O_PATH` the access
  mode is ignored, even 3, and so is `O_EXEC` (`openflags()` clears the
  access mode for `O_PATH`). `O_PATH`, `O_VERIFY` and
  `O_NAMEDATTR` are EOPNOTSUPP. A full descriptor table is EMFILE. A missing
  path is ENOENT, or EROFS with `O_CREAT`. For an existing file,
  `O_CREAT | O_EXCL` is EEXIST, `O_DIRECTORY` is ENOTDIR, write access or
  `O_TRUNC` is EROFS, and `O_EXEC` is EACCES (mode 0444 has no execute
  bit). Every other defined flag is accepted with no effect: `O_NONBLOCK`,
  `O_APPEND`, `O_ASYNC`, `O_FSYNC`/`O_SYNC`,
  `O_NOFOLLOW`, `O_NOCTTY`, `O_DIRECT`, `O_TTY_INIT`, `O_CLOEXEC`,
  `O_RESOLVE_BENEATH`, `O_DSYNC`, `O_EMPTY_PATH` and `O_CLOFORK`. A refused
  open closes its kernel handle.
- **Descriptors** start at 3, are never reused and are capped at 256 open.
  A closed, unknown or negative descriptor is EBADF. Only the low 32 bits of
  the argument count.
- **Read.** `read` uses the descriptor offset and `pread` uses an explicit
  offset without moving it. Checks run in FreeBSD's order: a length above
  `IOSIZE_MAX` (`i64::MAX`) is EINVAL, then a bad descriptor is EBADF, then
  a negative `pread` offset is EINVAL. The read copies
  `min(len, size - offset)` bytes, at any length, and is short only at the
  end of the file; at or past the end it returns 0 without touching memory.
  Guest memory is checked when bytes are copied, as in FreeBSD's
  `dofileread`: the longest writable prefix is written and the offset moves
  past it, but a read that falls short of its span because of a fault is
  EFAULT, however much it copied. A null buffer is a 0-byte success only
  when nothing would be copied. A span up to `ReadLimits::sync_max` (64 KiB)
  is read and copied inside the caller's sealed phase, in one 64 KiB scratch
  buffer. A larger span blocks the caller and is read by a bounded pool of
  host reader threads (`workers`, default 2) into pooled `slice`-sized
  buffers (`buffers`, default 4, allocated fallibly on demand and never
  cleared: a reader sizes each one off the seal and overwrites every byte
  it copies; a buffer that cannot be allocated while none exists is a host
  failure, not a blocked guest). Each read keeps two slices in the pool, so the
  next is read while the current one waits for its epoch; slices copy in
  file order. Each sealed epoch copies at most one slice (4 MiB) in all,
  rechecking the destination before each write; the read is answered through the ready path when the
  span is copied or a slice falls short. Reads at one descriptor's offset are
  serialized in arrival order, as FreeBSD's `foffset_lock` does, and each
  moves the offset by what it copied. A close during a read removes the
  descriptor at once, but its kernel handle closes when the last read ends.
- **Seek.** `SEEK_SET`, `SEEK_CUR` and `SEEK_END` are supported, and seeking
  past the end is allowed. As in FreeBSD's `vn_seek`, `SEEK_CUR` with 0
  answers the current offset at once, without the offset lock; any other
  seek on a descriptor whose offset a read holds blocks and runs, in arrival
  order with reads, when that read ends. A negative result is EINVAL, overflow is
  EOVERFLOW, an unknown whence is EINVAL, and `SEEK_DATA`/`SEEK_HOLE` are
  EOPNOTSUPP.
- **Sync.** `attach(participant, errno, joinable)` gives each participant a
  wait-table thread handle, and `exited(handle, Ok(value))` records its exit
  (see Threads below). A detached thread's object is closed then, so
  attaching and ending threads never exhausts the object cap; a joinable one keeps its exit value until a join takes it
  and releases the object. That handle is
  the caller identity and the mutex owner. Timeouts are relative monotonic
  nanoseconds: `u64::MAX` is infinite, and 0 polls (ETIMEDOUT if not ready).
  `MutexTrylock` is EBUSY whenever the mutex is owned, by anyone. A zero or
  invalid handle, or one of the wrong kind, is EINVAL. Relocking is EDEADLK,
  and a non-owner unlock is EPERM. Closing an owned mutex is EBUSY. Waiters
  of a closed event get ECANCELED, and an abandoned mutex gives
  ENOTRECOVERABLE to its waiters and to every later lock. Object and waiter
  caps are EAGAIN. A create whose handle cannot be written closes the new
  object again.

### Costs

For a path of length L, F mounted files, D open descriptors, n bytes read,
N sync objects, W waiters and k woken waiters:

| Operation | Time | Memory / cap |
| --- | --- | --- |
| `Dispatcher::new` | O(C log P + I + P) for C catalog entries, P providers, I bindings | O(I + P), fallible |
| Import lookup per call | O(1) | none |
| `normalize` | O(L) | O(L), L < 1,024 |
| `FileOpen`, `PathStat` | O(L) + O(L log F) kernel lookup + O(log D) + one host metadata call | D <= 256 |
| `FileRead`, `FilePread`, n <= 64 KiB | O(log D + n) in the sealed phase: one host read pass and one checked write (O(log n) more checks on a fault) | one 64 KiB scratch, allocated once |
| `FileRead`, `FilePread`, n > 64 KiB | O(log D + log R) to start; per slice O(s) host read off the seal and O(s + log s) checks and write in one sealed epoch; ceil(n / s) epochs | s = 4 MiB slice; at most `buffers` x s = 16 MiB of buffers, reused; `workers` = 2 threads |
| `FileSeek`, `FileStat`, `FileClose` | O(log D) (close adds an O(log H) kernel removal); a seek behind a read adds O(log R) to queue and O(1) to run when the read ends | none |
| `EventCreate`, `MutexCreate` | O(log N) | N <= 4,096 |
| `EventSignal`, `EventClose`, `MutexClose` | O(log N + k log W) | none |
| `EventWait`, `MutexLock`, `MutexTrylock`, `MutexUnlock` | O(log N + log W) | W <= 64 |

R is the number of reads in flight. The slice budget bounds the sealed
phase, not the read: guests run between slices.

Measured on the development machine (release, Windows, model port, a warm
file; `measure_read_stall_and_small_read_latency`, `#[ignore]`; six runs
each before the notify hook, three after). The per-call and total columns
time the whole guest body from the driver: thread start, open and the
driver's idle wait after the guest exits (up to its 2 ms cap, about 10 us
per call over 200 calls) are included. Steady-state per-call costs, timed
by the guest, are in Startup service benchmarks:

| 64 MiB read | Longest sealed phase | Total |
| --- | --- | --- |
| Before: one sealed phase (`sync_max = u64::MAX`) | 11.5-16.1 ms | 15.6-26.6 ms, 2 epochs |
| After slicing, driver polls on a timer | 0.48-0.56 ms | 252-268 ms, 18 epochs |
| After the wake, two slices in flight, zeroing off the seal | 0.12-0.22 ms | 9.8-16.5 ms, 18-24 epochs |
| Coordinator notify hook, buffers not re-zeroed (default) | 0.135-0.137 ms | 18.9-19.3 ms, 19-20 epochs |
| One sealed phase, same runs | 11.1-11.5 ms | 19.4-27.5 ms, 2 epochs |

| Small pread, 200 calls (after the wake) | Longest sealed phase | Per call |
| --- | --- | --- |
| 4 KiB, synchronous (default) | 23-25 us | 15-87 us |
| 4 KiB, through the pool (`sync_max = 0`) | 21-44 us | 41-111 us |
| 64 KiB, synchronous (default) | 25-31 us | 33-42 us |
| 64 KiB, through the pool | 20-23 us | 42-114 us |

| After the notify hook (three runs) | Longest sealed phase | Per call |
| --- | --- | --- |
| 4 KiB pread, synchronous (default) | 23-29 us | 18-87 us |
| 4 KiB pread, through the pool | 20-41 us | 42-46 us |
| 64 KiB pread, synchronous (default) | 25-40 us | 40-43 us |
| 64 KiB pread, through the pool | 13-22 us | 43-44 us |
| Ordinary import call (`FileClose` of a bad descriptor), 2,000 calls | one epoch each | 4.5-4.8 us |

The notify hook replaced a wake object and a request-watch thread. The
64 MiB read stays as fast as one sealed phase (within run-to-run noise of
the same machine), its longest seal is about 80 times shorter, and an
ordinary import call still takes one `wait_for_request` and one epoch.

Before the wake, a small read through the pool cost 15.5-15.6 ms per call
(one timer tick); synchronous reads were unchanged.

Slicing cut the longest stall about 24 times but, while the driver slept on
a timer between epochs (Windows rounds a 2 ms wait to its ~15.6 ms tick),
made the read 10 times slower. With the wake, each landed slice starts the
next epoch at once, and with two slices in flight the host read of slice
k + 1 overlaps the copy of slice k: the sliced read is now as fast as one
sealed phase, or faster, and stalls guests 60 to 100 times less. Moving the
buffer zeroing to the readers took the longest sealed phase from about
1 ms (two fresh 4 MiB buffers zeroed in the first epoch) to 0.2 ms.

### Evidence

`cargo test -p nw-exec`: `services::dispatch::tests` has 31 tests and one
ignored measurement. All but the dispatch-table, errno and joinable-thread
tests run real participant threads over the model-port coordinator; `services::files::tests`
has 1 normalization test. Each test generates its read-only tree in a fresh
temporary directory: a 16-byte text file, an empty file and a 1 MiB +
37-byte patterned file in a subdirectory; one test adds a sparse 68 MiB +
123-byte file with an 8-byte marker at every MiB. It is never game or
console data. The import table comes from real preflight
(`preflight::check`) over synthetic requirements: one guest-defined symbol,
16 required imports and one weak trap import. Kernel handle leaks are
checked with `nw_kernel::Services::open_files`.

| Proof | Test |
| --- | --- |
| Import ids follow the preflight bindings; unknown, mismatched, duplicate and unhandled catalogs are refused; trap and out-of-range ids have no service | `the_import_table_follows_preflight_bindings_and_rejects_bad_catalogs` |
| Calling a trap binding aborts with `MissingImport`; the guest sees `Closed`, never a code | `calling_a_trap_binding_aborts_and_never_answers_the_guest` |
| Open, fstat record, read, a short read that leaves the tail (0xAA) unchanged, EOF, every seek whence and error, pread without moving the offset, a null buffer at zero and nonzero length, path stat, ENOENT, an empty file; two kernel handles remain for two descriptors after stats | `open_read_short_read_eof_seek_and_stat` |
| 36 open cases: `..` escapes, relative, drive, UNC, stream and backslash forms, directories, `/`, empty, EROFS/EEXIST/ENOTDIR, `openflags()` EINVAL cases (access mode 3, `O_EXEC | O_RDWR`, undefined bits), `O_PATH`/`O_VERIFY`/`O_NAMEDATTR` EOPNOTSUPP (`O_PATH` with access mode 3 or `O_EXEC` too), `O_EXEC` EACCES, PATH_MAX at equality and one above; every no-op flag at once is accepted; a NUL that hides `/../..`; null, unmapped and wrapping path pointers; zero kernel handles after all refusals | `escape_attempts_and_unsupported_opens_are_refused` |
| Read-only, unmapped and wrapping buffers are EFAULT with nothing written; length, descriptor, memory are checked in FreeBSD order (EBADF before EFAULT, EINVAL above IOSIZE_MAX first); read-only or null records and failed creates are EFAULT with no object left; a read into 8 writable bytes before a hole writes those 8 and moves the offset by 8, and is EFAULT | `bad_buffers_fault_and_reads_copy_only_a_writable_prefix` |
| A 1 MiB + 37-byte read, synchronous threshold and 64 KiB slices, is correct byte for byte, in exactly ceil(n / slice) slices, never more than one slice per epoch, and leaves the bytes after it unchanged | `a_one_mebibyte_read_runs_off_the_seal_in_bounded_slices` |
| A sliced read whose destination ends 3 slices + 100 bytes in writes exactly that prefix, moves the offset by it and is EFAULT; the next read continues from there and is EFAULT too | `a_fault_part_way_through_a_sliced_read_writes_the_prefix_and_is_efault` |
| A read of length `IOSIZE_MAX` over a sparse 68 MiB + 123-byte file returns the file size, in ceil(n / 4 MiB) slices of at most 4 MiB per epoch, every marker and zero correct; the next read is 0 | `a_read_above_64_mib_completes_in_slices_with_any_length` |
| A second participant's calls are answered while a sliced read is in flight | `other_participants_run_guest_code_while_a_read_is_in_flight` |
| Cancelling after 3 slices: one read token is drained, the reader wakes `Cancelled`, exactly the copied slices are written, nothing after, even once the host reader finishes | `cancelling_mid_read_returns_the_buffer_and_writes_nothing_after` |
| Closing the descriptor during a (held) read: close succeeds and the descriptor is EBADF at once, the read has two slices outstanding, the kernel handle stays until the read completes in full, then reaches 0 | `closing_a_descriptor_mid_read_keeps_the_file_until_the_read_ends` |
| Two concurrent 512 KiB reads at one descriptor offset get disjoint whole halves and leave the offset at 1 MiB | `reads_at_one_descriptor_offset_are_serialized` |
| A synchronous-size read that arrives while a sliced read holds the offset waits and reads from where that read ends | `a_small_read_waits_behind_a_read_at_the_same_offset` |
| A sliced read whose first slice copies nothing is EFAULT; a sliced pread copies the right bytes and leaves the descriptor offset at 0 | `an_async_read_that_copies_nothing_faults_and_pread_keeps_the_offset` |
| Two concurrent preads whose slices are both ready before an epoch: no epoch copies more than one slice | `concurrent_reads_share_one_slice_budget_per_epoch` |
| A 17-slice read wakes the driver for every slice: no driver wait reaches its 50 ms timeout, and the read ends within 800 ms | `landed_slices_wake_the_driver_instead_of_a_timer` |
| With a read held in flight, 40 calls of another participant are served with no driver wait ending on its timer: each request wakes the driver | `participant_calls_wake_the_driver_while_a_read_is_held` |
| `SEEK_CUR` 0 during a held read answers the old offset at once; a `SEEK_SET` blocks until the read ends and then wins (offset 4096, not the read's end) | `a_seek_waits_behind_a_read_at_the_offset_and_a_query_does_not` |
| A close during a held read, then cancellation: the read is drained and the closed file's kernel handle goes (0 handles) | `cancelling_after_a_close_mid_read_releases_the_kernel_handle` |
| A one-slice read whose slice lands before `complete_ready` of the epoch that blocked its reader is completed in the next epoch, correctly | `a_slice_landing_in_its_blocking_epoch_waits_for_the_next` |
| A seek queued in the epoch where its read ends runs then, and is answered in the next epoch | `a_seek_queued_in_the_epoch_its_read_ends_waits_for_the_next` |
| Dropping the dispatcher joins both reader threads, even while each sleeps inside a job | `dropping_the_dispatcher_joins_its_reader_threads` |
| A read buffer that cannot be allocated, with none allocated, aborts the session with `Host`; the reader wakes `Closed` | `a_read_buffer_that_cannot_be_allocated_is_a_host_failure` |
| A joinable thread's object stays after its exit, a join returns its value and releases it | `a_joinable_thread_keeps_its_object_until_joined` |
| A closed descriptor is EBADF for read, seek, stat and close and is never reused; EMFILE at 257; closed and wrong-kind sync handles are EINVAL; handles are never reused; kernel handles track descriptors (0 after close, 256 at the cap) | `handles_are_invalid_after_close_and_never_reused` |
| 32 attach/exit rounds of detached threads under an 8-object cap, then an event and a mutex are still created | `detaching_releases_the_thread_object` |
| Event waits across epochs: a poll, a 50 ms timeout that does not expire at 49 ms and expires at 50 ms, an infinite wait woken by a later signal, close while waiting is ECANCELED | `event_waits_block_across_epochs_time_out_and_cancel` |
| Mutex: lock, self-trylock EBUSY, relock EDEADLK, close-owned EBUSY, foreign trylock EBUSY, foreign unlock EPERM, a 30 ms timed lock that expires, unlock handoff to a waiter blocked in an earlier epoch, abandonment by an exiting owner (ENOTRECOVERABLE, now and later) | `mutex_lock_trylock_unlock_timeouts_and_abandonment` |
| 8 threads x 25 locked read-yield-write increments lose none | `contended_mutex_keeps_exactly_one_owner` |
| A source file that shrinks after open aborts with `Error::Host` instead of a short read | `a_source_that_changes_under_a_read_aborts_instead_of_answering` |
| Every table value equals FreeBSD's; a 32-bit status sign-extends the code; an unterminated string is ENAMETOOLONG only for path arguments | `guest_error_numbers_are_freebsd_errno_values` |

After the second review's fixes, the `services::dispatch` tests and
`tests/coordinator.rs` were each run 100 times in debug and 100 times in
release, as separate test-binary runs, each under a 120-second timeout:
all 400 runs passed, with no timeouts. Earlier batches found two test races, both fixed: a cancelled reader joined after the session closed saw `Closed` (the test now joins it before closing), and `solo` counted finished guests after spawning one, so a guest with an empty body could finish first and the driver waited for it until its 20 s limit (2 of 300 release runs; it now counts before the spawn). Every driver loop also bounds itself (20 s).

Forty-eight targeted mutations of `files.rs`, `reads.rs`, `sync.rs`,
`dispatch.rs`, `errno.rs` and the coordinator notify hook were each caught
by a failing test, never by a build error. They ran in a separate
`CARGO_TARGET_DIR`, and the sources were restored byte-identical (SHA-256)
after each one:

- Threads and sync:
  - a detached thread keeps its object
  - a joinable thread's object is freed at exit
  - a failed trylock reports ETIMEDOUT
  - a non-owner unlock is EBUSY
  - an abandoned mutex is reported as acquired
- Open flags and paths:
  - undefined open bits accepted
  - historical no-op `O_EXLOCK` mutation (superseded by explicit unsupported-lock rejection)
  - `O_EXEC` with an access mode accepted
  - `O_PATH` keeps the access mode
  - `O_EXEC` opens a 0444 file
  - `O_PATH` ignored
  - write access opens a read-only file
  - path escape accepted (`..` skipped)
  - an unterminated non-path string is ENAMETOOLONG
  - the path flag dropped in dispatch
- Kernel handles and descriptors:
  - a refused open leaks its kernel handle
  - a path stat leaks its kernel handle
  - a close mid-read closes the kernel handle at once
  - abandoned reads keep closed files open
  - close does not invalidate the descriptor
  - descriptor numbers reused
- Fault prefix and EFAULT:
  - prefix copy without bisection (all or nothing)
  - prefix copy overwrites past the fault
  - the sliced path answers a short read with its count
  - the sliced path answers a faulting read with its count
  - the synchronous path answers a short read with its count
  - a synchronous fault does not move the offset
- Slicing and read order:
  - the per-epoch slice budget ignored
  - every read synchronous
  - offset reads not serialized, at plan time or at start (two mutations)
  - a short slice keeps reading
  - one slice in flight per read
  - slices copied out of their file order
  - `IOSIZE_MAX` not enforced
  - pread moves the descriptor offset
- Seeks:
  - a seek ignores the offset lock
  - `SEEK_CUR` 0 waits for the lock
  - fake success for `SEEK_DATA`/`SEEK_HOLE`
- Blocking-epoch completions:
  - a queued seek is answered in its blocking epoch
  - a slice completes its read in the blocking epoch
- Reader pool lifetime:
  - a first buffer that cannot be allocated leaves the read blocked
  - the pool's drop does not join its readers
- Wakeups and the coordinator notify hook:
  - the reader pool never notifies
  - notify does not set the coordinator flag
  - the wait ignores a pending notification
  - a notification is consumed but not reported
- Error table:
  - wrong errno value in the table

The first run left two survivors: a queued seek, or a read's completion,
in the blocking epoch. The test read was 17 slices long and never ended in
that epoch, and no seek was queued there. Two tests now force exactly that
epoch: a one-slice read, and a test hook that releases held reads when a
seek is queued. Both mutations are now caught. Two items have no mutation:
`Error::Host` for a missing file behind a queued read (unreachable while a
deferred close keeps the file), and not re-zeroing pooled buffers
(performance only; every copied byte comes from the host read).

Replying with each service's own return type (rather than one shared type)
has no mutation: every wait service returns a 32-bit status, so a wrong type
would give the same register value today.

### Decisions

- **Decision: failures return the negated FreeBSD error number in RAX** —
  because FreeBSD system calls return the error number in a register, and
  `pthread_*` functions return it directly. Slice 6 added a per-thread
  errno word (`ErrnoLocation`) for an adapter or guest libc to write.
  Every success here (descriptor, count, offset <= `i64::MAX`, 0) is
  non-negative, so the sign is unambiguous. The POSIX clock adapter defines
  its own per-thread errno writeback and return convention.
- **Decision: one guest error table, FreeBSD `errno.h` values** — because
  the guest's libc numbers errors the FreeBSD way. A unit test pins every
  value.
- **Decision: every `..` is refused with ENOTCAPABLE** — because FreeBSD
  capability lookups (Capsicum, `O_RESOLVE_BENEATH`) refuse `..` escapes with
  ENOTCAPABLE. The manifest has no directory objects to resolve `..`
  against, and lexical resolution would be wrong once links exist. A guest
  that uses `..` inside the tree fails clearly. It never escapes.
- **Decision: relative paths are EOPNOTSUPP** — because no working directory
  is modelled, and resolving one against any host directory would leak the
  host layout. Host drive, UNC and stream forms are therefore either relative
  (EOPNOTSUPP) or name a component no manifest entry can hold (ENOENT).
- **Decision: open flags follow FreeBSD `openflags()` exactly: bits outside
  `FUSERALLOWED` are EINVAL, and every defined flag is either served,
  refused with a typed code, or accepted as a no-op** — because that is
  what FreeBSD does: `openflags()` returns EINVAL for
  `flags & ~FUSERALLOWED`, for `O_EXEC` with an access mode and for access
  mode 3 (`sys/kern/vfs_syscalls.c`). Ignoring undefined bits would accept
  calls FreeBSD refuses. Write access, `O_TRUNC` and creation are EROFS
  (`vn_open` on a read-only mount). `O_PATH`, `O_VERIFY` and `O_NAMEDATTR`
  ask for objects this provider cannot make (a path-only descriptor,
  verified execution, a named attribute directory) and are EOPNOTSUPP.
  `O_EXEC` is EACCES on a 0444 file, as `vn_open`'s `VEXEC` access check.
- **Decision: advisory locks are unsupported.** `O_SHLOCK` and `O_EXLOCK`
  return EOPNOTSUPP before opening a descriptor. Independent opens within one
  process can conflict: file-object lock ownership is not process ownership.
  Supporting locks requires real ownership and wait semantics first. References:
  [FreeBSD open](https://man.freebsd.org/cgi/man.cgi?query=open&sektion=2),
  [FreeBSD flock](https://man.freebsd.org/cgi/man.cgi?query=flock&sektion=2).

- **Decision: write access, `O_TRUNC` and creation are EROFS** — because
  FreeBSD `vn_open` refuses `FWRITE` and `O_TRUNC` on a read-only mount with
  EROFS. The order follows `kern_openat`: `openflags()` EINVAL, then
  EMFILE, then lookup, then the per-file checks.
- **Decision: descriptors count up from 3 and are never reused** — because
  #67 requires preventing stale-handle reuse. FreeBSD's lowest-free rule
  would let a stale descriptor read another file. Descriptors 0 to 2 (the
  standard streams) are not provided and are EBADF.
- **Decision: the file size is snapshotted at open, and a host read that ends
  early aborts the session** — because the mount is a read-only capability
  for the session. A source that changes is a host-environment failure.
  Inventing a short read, or an EIO the guest could act on, would hide it.
- **Decision: reads check length, then descriptor, then memory, and a
  fault part way writes the copied prefix, moves the offset past it and
  returns EFAULT** — because FreeBSD's `sys_read`/`kern_preadv` check
  `IOSIZE_MAX` before `fget` (EINVAL, then EBADF), and `dofileread` clears
  an error after a partial transfer only for ERESTART, EINTR and
  EWOULDBLOCK: EFAULT stays, while `vn_read` has already advanced
  `f_offset` by the bytes moved (`sys_generic.c`, `vfs_vnops.c`). An earlier
  version of this slice answered the count; that was wrong. The prefix is
  the longest writable one, found by bisecting `ServiceAccess::check`, so
  every write still follows a passed check. Proved by
  `bad_buffers_fault_and_reads_copy_only_a_writable_prefix` (synchronous)
  and `a_fault_part_way_through_a_sliced_read_writes_the_prefix_and_is_efault`
  (sliced); mutations: either path answers the count, the synchronous
  fault keeps the offset.
- **Decision: any length up to `IOSIZE_MAX` is served, and a read is short
  only at the end of the file** — because FreeBSD accepts any `nbyte` up to
  `IOSIZE_MAX` and a regular-file read returns everything up to EOF. The
  old 64 MiB cap was a staging limit, not guest semantics; reads no longer
  stage through `Buffer`.
- **Decision: reads above 64 KiB run off the seal on 2 host reader threads,
  and each sealed epoch copies at most one 4 MiB slice** — because reading
  inside the sealed phase stopped every guest for the whole read (12 ms for
  64 MiB, measured), while one 4 MiB slice costs about 0.5 ms. The pool and
  buffers are fixed and allocated fallibly, so memory is bounded (16 MiB of
  slices) whatever the guest asks. Each read keeps two slices in the pool
  so host I/O overlaps the copy; slices copy in file order whatever order
  they land in.
- **Decision: the reader pool wakes the driver through the coordinator's
  `Notifier`, and the driver makes one `wait_for_request` per loop** —
  because a driver that sleeps between epochs adds a timer tick to every
  slice (the sliced 64 MiB read took 252-268 ms against 15.6-26.6 ms in one
  seal). A notification and a participant request are read under the same
  coordinator mutex, so neither is lost and no relay thread or poll is
  needed. This replaced a service-side `Wake` plus a `RequestWatch` thread
  that polled its stop flag every 10 ms. Proved by
  `landed_slices_wake_the_driver_instead_of_a_timer` (no timer-ended wait
  in 17 slices), `participant_calls_wake_the_driver_while_a_read_is_held`
  and the coordinator notify tests; mutation: the pool never notifies.
- **Decision: reads of at most 64 KiB stay synchronous** — by measurement
  after the wake: a synchronous 64 KiB pread costs 33-42 us per call and a
  pooled one 42-114 us (4 KiB: 15-87 us against 41-111 us), while either
  keeps the longest sealed phase near 20-30 us. The pool adds a second
  epoch and two thread handoffs for no shorter stall. 64 KiB is also the
  existing scratch size, so no new memory is needed.
- **Decision: reads at one descriptor offset are serialized, and a close
  mid-read defers the kernel close to the read's end** — because FreeBSD
  holds `foffset_lock` across a read, so two reads at one offset never
  overlap, and a descriptor's file reference lives until the read that
  holds it returns (`fget`/`fdrop`). The descriptor itself is gone at once.
  Cancelling the session closes such a file's kernel handle when the read
  is abandoned.
- **Decision: a seek waits for the offset lock, except `SEEK_CUR` 0** —
  because FreeBSD's `vn_seek` answers `L_INCR` with offset 0 from
  `foffset_read` without the lock and takes `foffset_lock` for every other
  seek, so a seek never lands in the middle of a read. Here a seek on a
  busy offset blocks its caller and joins the same queue as reads, so reads
  and seeks run in arrival order; it is answered in a later epoch. Proved by
  `a_seek_waits_behind_a_read_at_the_offset_and_a_query_does_not`;
  mutations: the seek ignores the lock, `SEEK_CUR` 0 waits, a queued seek
  is answered in its blocking epoch.
- **Decision: failing to allocate the first read buffer is a host
  failure** — because with no buffer in use none will come back, and the
  read would block its guest forever. A later allocation failure waits for
  a buffer in use to return. A missing file behind a queued read is also a
  host failure, never a silent drop. Proved by
  `a_read_buffer_that_cannot_be_allocated_is_a_host_failure`.
- **Decision: `SEEK_DATA` and `SEEK_HOLE` are EOPNOTSUPP** — because nothing
  needs them for a first boot, and FreeBSD itself refuses them on a file
  system without `FIOSEEKDATA`/`FIOSEEKHOLE` (`vn_seek` passes the
  `VOP_IOCTL` error through). It is never a fabricated offset.
- **Decision: a detached thread's exit closes its thread object, and a
  joinable one stays until joined** — because a detached thread object that
  outlives its participant only fills the object cap (every waiter has
  already been woken by `exit`, and handles are never reused, so a stale
  handle stays EINVAL), while closing a joinable one would make a later
  join EINVAL instead of returning the exit value, as FreeBSD keeps an
  exited joinable thread until `pthread_join`. The join releases it. Proved
  by `detaching_releases_the_thread_object` and
  `a_joinable_thread_keeps_its_object_until_joined`.
- **Decision: `O_PATH` clears the access mode, so `O_PATH` with access mode
  3 or `O_EXEC` is EOPNOTSUPP, not EINVAL** — because current FreeBSD
  `openflags()` sets the access mode to 0 for `O_PATH` before checking it.
  Proved in `escape_attempts_and_unsupported_opens_are_refused`.
- **Decision: sync timeouts are relative monotonic nanoseconds, `u64::MAX`
  is infinite and 0 polls** — because FreeBSD umtx operations take relative
  timeouts without `UMTX_ABSTIME`, and the wait table's deadlines are
  monotonic.
- **Decision: trylock is EBUSY whenever the mutex is owned, by the caller
  too** — because FreeBSD libthr returns EBUSY for an error-checking
  mutex's self-trylock. A zero timeout lock stays ETIMEDOUT.
- **Decision: invalid, closed or wrong-kind sync handles are EINVAL** —
  because FreeBSD `pthread_*` operations on a destroyed object return
  EINVAL.
- **Decision: abandonment is ENOTRECOVERABLE and a close during a wait is
  ECANCELED** — because nobody owns an abandoned mutex, permanently, which
  is FreeBSD's unrecoverable state. EOWNERDEAD would tell the caller it now
  owns the mutex. ECANCELED separates "the object went away" from a timeout.
- **Decision: callers are identified by their participant slot's guest
  thread** — because each slot runs one #66 guest thread at a time. Created
  threads are bound by `start_threads`, the main thread by `attach`. A
  sync call from a participant with no thread is a host
  failure, never a guess.
- **Decision: marshalling contention (`Memory(Busy)`) aborts instead of
  retrying** — because retrying needs a block-and-redecode path that no
  test demands yet. Aborting is correct, only slower to recover.

### Limits

- Model port only. No real import is bound, no native participant runs, and
  the stat record layout is authored, not a guest ABI. Timestamps and inode
  numbers are not reported, because they cannot be proved.
- Directories are not objects. A directory path, `/` and a mount root are
  ENOENT, `O_DIRECTORY` on a file is ENOTDIR, and `SEEK_DATA`/`SEEK_HOLE`
  are EOPNOTSUPP (see Which services). `..` and relative paths are refused.
- The manifest is built by the host and trusted. The future host manifest
  builder must enumerate with `symlink_metadata` (never following links),
  reject symlinks and reparse points, open each file without following one
  (`FILE_FLAG_OPEN_REPARSE_POINT` on Windows, `O_NOFOLLOW` elsewhere), and
  verify that the opened handle's final path (`GetFinalPathNameByHandleW`,
  or `/proc/self/fd` / `F_GETPATH`) is under the mount root. Today's tests
  pass handles they opened themselves. `docs/KERNEL_CONTRACT.md` states the
  same rule.
- Open flag bits outside FreeBSD's `FUSERALLOWED` are EINVAL. If the guest
  libc passes a platform-private open bit, this rejects calls the real
  system accepts. Preflight and the call trace would show such a failure;
  the FreeBSD behaviour is kept until one is seen.
- A guest that remaps its destination between slices is not seen until the
  next slice's check: earlier slices stay written and count, as in FreeBSD.
- The longest sealed phase is still a whole synchronous read of at most
  64 KiB, plus one slice copy.
- The driver must report every thread's end, the main thread's included,
  to `exited` by handle, or the thread's slot stays bound.
- Benchmarks are in Startup service benchmarks; a direct bridge does not
  exist yet, so the trap path is measured against its own in-seal service
  time.

## Startup service benchmarks

`crates/nw-exec/tests/service_bench.rs` (#67 slice 8) measures every
service layer in release on the model port, with synthetic keys, NIDs,
files and signatures. Every benchmark is `#[ignore]`, so no benchmark runs
in CI (the binary is still built). The binary counts heap allocations and
reads process counters process-wide, so run the benchmarks one at a time:

```
cargo test --release -p nw-exec --test service_bench -- --ignored --nocapture --test-threads=1
```

The suite prints one table per layer. This section keeps the ratios, the
findings and one representative table. Rerun the suite for the full tables.

**What a row reports.** Wall p50/p95/p99/max use nearest-rank percentiles;
rows with fewer than 100 samples omit p95/p99. Very short operations are batched.
Allocations/op counts alloc, alloc_zeroed and realloc process-wide.

Windows CPU/op is the raw `QueryProcessCycleTime` delta in **cycles/op**, net of
one estimated counter-read cost, with spread reported when material. CPU/wall is
`-`: the API does not guarantee a common, fixed frequency. The former thread
busy-wait calibration and invariant-TSC claim were invalid; the converted CPU
numbers and core-utilization conclusions have been withdrawn from the tables
below. Their wall latency and allocation measurements are independent.
See [Microsoft's cycle-counter contract](https://learn.microsoft.com/en-us/windows/win32/api/realtimeapiset/nf-realtimeapiset-querythreadcycletime).

Linux uses `getrusage(RUSAGE_SELF)` CPU time (nanoseconds) and voluntary plus
involuntary context switches; its CPU/wall ratio is time divided by time. Linux
measurement execution is unverified here. Windows context switches are omitted.
No dependency is added. Neither platform's process-wide counters isolate a single
thread, and read-cost subtraction is an estimate, not exact per-operation accounting.

**Machine and runs.** AMD Ryzen 5 7600 (6 cores, 12 threads), 31 GiB, on
Windows 11 Pro 26300 with Rust 1.98.1, mains power and other desktop
programs open. The suite ran five times, about 20 s each. A range is the
lowest to highest value over the five suites. Per-call times are steady
state: the guest times its calls after one warm-up call, so thread start
and the driver's idle wait after the guest exits are excluded.

**Representative table: one import round trip.** This is `FileClose` of a
bad descriptor (EBADF), called through the last import of an I-entry table.
It crosses park, quiesce, seal, serve, respond and resume. "In serve" is
`Dispatcher::serve` alone (the O(1) lookup, decode, provider and respond),
given as a mean because `Instant` rounds it. No direct bridge exists yet.
"In serve" is the work a direct bridge would still do, so the trap's own
cost is the round-trip p50 minus that mean. 14,000 calls per row.

| Import table | p50 | p95 | p99 | In serve (mean) | Trap overhead | Allocations |
| --- | --- | --- | --- | --- | --- | --- |
| I = 16 | 1.5 us | 2.0-2.3 us | 2.4-2.6 us | 118-136 ns | 1.36-1.38 us | 5 |
| I = 4,095 | 1.4-1.6 us | 2.1-2.2 us | 2.3-2.6 us | 120-130 ns | 1.27-1.47 us | 5 |
| I = 262,140 | 1.5-1.7 us | 2.0-2.2 us | 2.4-2.7 us | 117-133 ns | 1.37-1.57 us | 5 |

**Contended rows, five suites.** Event: W guests wait on one manual-reset
event. The driver signals it between epochs with `Waits::signal`, the table
operation `EventSignal` runs, because 64 waiters fill the participant cap.
A sample is one waiter's latency from the signal to its return (31 runs).
Mutex: C guests start together at a barrier and each runs 50 `MutexLock` +
`MutexUnlock` pairs (7 runs). Wall per pair is the barrier-to-last-guest
time over all pairs; a latency sample is one pair, lock waiting included.

| Row | `signal` p50 | Wall per pair | Latency p50 | p99 |
| --- | --- | --- | --- | --- |
| Event, W = 1 | 0.8-0.9 us | | 9.4-10.8 us | (n = 31; max 15-24 us) |
| Event, W = 8 | 1.2-1.4 us | | 31-38 us | 67-107 us |
| Event, W = 64 | 5.3-5.6 us | | 211-263 us | 567-745 us |
| Mutex, C = 1 | | 3.7-4.7 us | 3.1-4.1 us | 29-44 us |
| Mutex, C = 8 | | 6.2-18.8 us | 41-136 us | 298-386 us |
| Mutex, C = 64 | | 201-217 us | 13.1-13.9 ms | 16.5-18.9 ms |

The single-waiter wake p50 was 6.3-6.9 us when the probe took one counter
read before the signal. It is 9.4-10.8 us now that the probe first takes
five more reads (about 0.1 ms) to measure their cost. This is probably a
deeper idle state on the waiter's core, but it was not verified. Read the
W = 1 wake as 6-11 us. C = 8 varies by a factor of three between suites,
so it supports no finer claim.

### Big O check

| Claim | Measured (five suites) | Result |
| --- | --- | --- |
| `Registry::new` O(P log P) | p50 51-52 us at P = 512 and 549-629 us at 4,096: x10.5-12.3, where P log P predicts x10.7. At P = 64 (6.6-8.2 us) fixed costs dominate. | Consistent |
| `preflight` O(I log P) | Per import 239-248 ns at P = 4,096 while I grows 64 times (4,095 to 262,140). 118-123 / 183-187 / 239-248 ns at P = 64 / 512 / 4,096: about 60 ns per eightfold P, linear in log P. | Verified |
| Import lookup O(1) | Round trip and serve mean flat from I = 16 to 262,140 (table above). | Verified |
| `decode` O(A + B); a `Buffer` is one check, not a copy | `Buffer` 45-49 ns from 4 KiB to 64 MiB. `In` grows with B (64 KiB: 1.7-3.8 us, bimodal). | Verified |
| String: O(L) copy, O(log max) checks | 15 / 255 / 4,095 B: 1 / 3 / 7 checked reads (from allocations), 279-288 ns / 778-805 ns / 2.44-2.50 us. | Verified |
| Clock reads O(1) | 28.5-29.1 ns against 23.0 ns for host `Instant::now`; `Tsc` 36.0-36.5 ns for its u128 conversion. | Verified |
| `signal` O(log N + k log W) | p50 0.8-0.9 / 1.2-1.4 / 5.3-5.6 us at k = W = 1 / 8 / 64: about x4 from 8 to 64, below k log W growth. | Consistent |
| Contention: wake and lock cost against participants | Not a test of the coordinator's O(P) quiesce and resume loop; superlinear |
| Reads of 64 KiB or less: O(n) in the sealed phase | Verified |
| Reads above 64 KiB: O(n) in total, O(s) per sealed phase | Verified |

### Findings

No regressions were found. The 64 MiB longest sealed phase, 136-161 us,
is close to the 135-137 us recorded after the notify hook. The in-crate
`measure_read_stall_and_small_read_latency`, rerun on the same machine,
gives the same ordinary call cost as before (4.87 us against 4.5-4.8 us).
The earlier per-call tables included the driver's idle wait after the guest
exits; this suite does not.

- **Contention needs direct measurement.** The current coordinator uses a
  shared Condvar with notify_all. The wall-latency observations are consistent
  with oversubscription and extra wakeups, but cannot attribute CPU time to
  spinning or prove a busy-core count. Per-participant wakeups need their own
  correctness and performance checks.
- **Allocations come from the epoch, not from `signal`.** `Waits::signal`
  allocated 5-7 times in total over 31 signals, the amortized growth of
  the wait table's ready queue, so 0 per signal in steady state. Each wake
  takes one epoch, and that epoch makes 3.2-3.3 allocations whatever W is:
  the coordinator's quiesce and seal request lists and the model port's
  per-epoch version and lease lists. An import round trip makes 5 for the
  same reason.
- **Each checked copy allocates five times; PR #79 should remove that.**
  `nw_memory::Memory::copy_exact` allocates segment, backing, access, pin
  and view lists per copy. That affects stack arguments, inputs, strings
  and every write-back. PR #79 (`rust/nw-memory-copy-fast-path`, not
  merged here) makes a copy within one mapping allocation-free. It
  reports, per call (read / write, release, Model backend), 177 / 185 ns
  before and 26 / 26 ns after at 8 B, 201 / 205 ns before and 47 / 51 ns
  after at 4 KiB, and exactly 4 allocations at 178 / 179 ns across two
  mappings. Every copy here stays within one mapping, so the 5, 6, 16 and
  36 decode allocations should fall to 0, 1, 1 and 1 (the staging buffer),
  and stack-argument and string decodes should gain about 150 ns per copy.
  Re-measure after the merge. Clock reads and decoding scalars, outputs and
  buffers allocate nothing.
- **`Registry::new` sorts in place (fixed).** At P = 4,096 the stable sort
  allocated a scratch buffer that cannot report failure. It is now
  `sort_unstable_by`, comparing the key first and breaking ties by input
  index, which is exactly the stable order, so the duplicate error still
  names the first two inputs. Every allocation is fallible: two, at every
  size.
  - `registry_order_and_duplicate_errors_match_a_stable_sort_at_scale`
    checks the order at P = 4,096, plus 64 scattered copies of one key.
    Dropping or reversing the tie-break fails it. Putting the stable sort
    back leaves the order unchanged, so only the allocation count catches
    that.
  - p50 at P = 64 / 512 / 4,096, three runs each in one harness: the
    stable sort took 2.7-2.9 / 55-66 / 595-607 us (3 allocations at
    4,096), a `(key, index)` sort key 6.1 / 71-77 / 597-604 us, and the
    chosen comparator 5.3 / 64-72 / 540-543 us. The comparator is fastest
    at 4,096, and its extra 2.6 us at P = 64 is paid once per registry.

### Decisions

- **Decision: one integration-test binary with a counting global allocator,
  OS counters declared in the file, and `#[ignore]` benchmarks.** This
  reuses the allocation counter in `nw-shader/tests/structurize_memory.rs`
  and the repository's ignored measurement tests. It adds no dependency, no
  benchmark runs in CI, and service sources stay untouched.
- **Decision: keep Windows cycle units and omit CPU/wall.** Report the
  documented counter without a frequency calibration. Linux retains actual
  getrusage CPU time. No Windows context-switch counts are collected.
- **Decision: individual samples where an operation takes at least a
  microsecond, means of 100 or 1,000 below that.** `Instant` has 100 ns
  resolution.
- **Decision: measure the trap path against its own in-seal service
  time.** No direct bridge exists, and its lower bound with the same
  semantics is the work "In serve" times.
- **Decision: keep the coordinator and nw-memory fixes out of this
  branch.** Per-participant wakeups are the next slice, and the copy fix is
  PR #79.

### Limits

- Only the model port was measured, on one Windows machine. The real #64
  port, Linux runs (the Linux counter path only compiles) and other CPUs
  were not. Compare ratios, not absolute values.
- Process CPU time includes every thread, the reader pool's included. It
  is not split into guest work, waiting and spinning.
- Pool reads (`sync_max = 0`) and seeks behind reads are not in the suite.
  The in-crate measurement still covers the pool.
- No FPS or end-to-end startup claim follows from these microbenchmarks.

### Threads, thread keys and errno (slice 6)

The thread services run over #66 guest threads: every guest thread is a
`GuestThread` on its own pool slot and participant, and its wait-table
thread object (`Waits::thread`) is its guest-visible id, its wait identity
and its mutex owner. `services::threads::Threads` keeps the rest: the slot
that runs each thread, whether it is joinable, its errno word and its key
values. `services::keys::Keys` is the process key table.

| Service | Arguments | Result |
| --- | --- | --- |
| `ThreadCreate` | entry (u64), argument (u64, the entry's RDI), attributes (`In`, 8 bytes, null allowed) | thread handle |
| `ThreadExit` | value (u64) | does not return |
| `ThreadJoin` | thread (u64), value (`Out`, 8 bytes, null allowed) | 0 |
| `ThreadDetach` | thread | 0 |
| `ThreadSelf` | none | the caller's handle |
| `KeyCreate` | destructor (u64, 0 for none) | key (1 to `KEYS_MAX`) |
| `KeyDelete` | key (i32) | 0 |
| `KeySetValue` | key, value (u64) | 0 |
| `KeyGetValue` | key | value (0 if unset or invalid) |
| `ErrnoLocation` | none | the address of the caller's errno word |

The attribute record is `[u32 detach state, u32 reserved]`: the state is
`CREATE_JOINABLE` (0) or `CREATE_DETACHED` (1), the reserved word must be
0, and a null pointer means joinable.

**Create protocol.** `serve` validates the attributes and creates the
thread object (EAGAIN at the object cap). It then leaves the creator
unanswered and records a `Spawn { handle, entry, arg }`. After serving
the epoch's requests and before `resume`, the driver calls
`Dispatcher::start_threads(coordinator, sealed, start)`. For each spawn,
`start` reserves a participant (`Coordinator::reserve`), writes the slot's
TLS block and entry frame through `Coordinator::service`
(`GuestThread::start_reserved` does both), and returns
`Started { participant, errno }`. The dispatcher binds the thread to that
slot and answers the creator with the handle in the same epoch. `resume`
makes the reserved participant running, and the driver hands it to a host
thread before its next quiesce. A start failure answers the creator
instead: `Limit` (64 participants) and `Tls(Exhausted)` give EAGAIN;
`MissingFunction`, `UnsupportedProfile` and other TLS errors give EINVAL.
Either way the thread object is discarded (`Waits::discard`): no exit is
recorded and no value invented. Until `start_threads` answers, the handle
is unstarted: a `ThreadJoin` or `ThreadDetach` that guesses it is ESRCH,
so nobody can wait on a thread that may never run. Any other error is a
host failure. A driver that cannot give a started thread its host thread
exits its participant, frees its slot and reports
`exited(handle, Err(Error::Host))`, which ends the process.
`resume` refuses an epoch whose creators are unanswered (`OutOfOrder`), so
a driver that forgets `start_threads` fails loudly.

**Host-started threads: driver order.** A driver that starts guest
threads itself (the main thread, or any thread an authored driver
starts with `attach_created`) must enter and attach every one of them
before any of them runs, and report a thread's end (`exited`) before
attaching another host-started thread on its slot. `Coordinator::enter`
is `Busy` as soon as any participant has posted a call (admission
closes so quiescence stays bounded), and `attach` is `Busy` on a slot
whose previous thread's end is still unreported. Threads the guest
creates go through `ThreadCreate` and `start_threads` (a reserved slot),
which need neither. The test drivers follow this order: `threads_tests`
starts main bodies only when the driver first runs, `dispatch_tests`
admits all guests before spawning any, and `nw-exec-probe` attaches
every thread before starting it. Proved by
`attach_waits_for_the_previous_end_on_its_slot_to_be_reported`; a CI
failure (`enter` refused while an earlier main had parked) showed the
order matters.

**Exit protocol.** A thread ends by returning from its entry or with
`ThreadExit`. Once its key destructors have run (below), that service
replies `Reply::Exit { value }`: the native
runtime stops the run at the import (a sticky `Error::Exited`, so no guest
instruction runs after it) and the run returns `Ok(value)`. The driver
reports the end of every thread to `Dispatcher::exited(tag, result)`,
where the tag is the thread's handle: a created thread's #66 `Exit::tag`,
or the handle `attach` returned for the host-started main thread
(`attach_created` for an authored driver's host-started thread that
stands in for a created one). Ends are
never keyed by participant slot, because a slot can already run a newly
created thread when the old thread's end reaches the driver:

- `Ok(value)` clears the thread's key values (see destructors below), then
  `Waits::exit` abandons its mutexes and hands `value` to a joiner. A
  detached thread is released.
- `Err(Cancelled | Closed)` forgets the thread. No value is invented for a
  joiner, and the session is over anyway.
- Any other error (a guest fault) is returned, and the driver aborts the
  contained process with it, as FreeBSD ends a process whose thread
  faults.

The main thread, which the host starts, is attached with
`attach(participant, errno, joinable)` before its first call.

**Joins and detach.** These follow FreeBSD `pthread_join` and
`pthread_detach`:

- `ThreadJoin` checks in FreeBSD `join_common` order: EINVAL for 0
  (NULL), EDEADLK for a self-join, ESRCH for an unknown, non-thread,
  unstarted or released handle, EINVAL for a detached thread, and
  EOPNOTSUPP (FreeBSD's ENOTSUP, 45) while another thread joins it.
- A joined exited thread answers at once and is released. Otherwise the
  caller blocks until the exit, through the `Waits` join.
- The value destination is checked at decode (EFAULT; the thread stays
  joinable). It is checked again when written at completion; an EFAULT
  then does not undo the join, as FreeBSD's `pthread_join` does not.
- `ThreadDetach` is EINVAL for 0 (NULL), ESRCH for an unknown or unstarted
  thread, and EINVAL if the thread is detached already or being joined. A running thread is released at its
  exit, and an exited, unjoined one is released at once.

**Keys.** Keys follow FreeBSD libthr `thr_spec.c`:

- Keys are 1-based. `KeyCreate` takes the lowest free index and bumps its
  sequence number, and is EAGAIN once `KEYS_MAX` (256) keys exist.
- `KeyDelete` and `KeySetValue` are EINVAL for a key out of range or not
  allocated. A key is an `int`, so bits above 32 are ignored.
- `KeyGetValue` returns 0 for an invalid key, an unset value and a value
  stored under an older allocation of the same index (seqno mismatch).
- Values are per thread, in a table allocated on the first set (ENOMEM if
  allocation fails).
- At exit (`ThreadExit`, or a return from the entry), up to
  `DESTRUCTOR_ITERATIONS` (4) passes walk the values in key order, as
  libthr `_thread_cleanupspecific` does. A destructor runs only for a live
  key (allocated, same seqno) with a nonzero destructor and a nonzero
  value; the value is cleared first, then the destructor is called with it
  as a guest callback (`Reply::Callback`) on the exiting thread. Values set
  by destructors are found by the next pass; values left after the fourth
  pass are dropped. Other values are cleared silently. A `ThreadExit`
  inside a destructor is `Error::ExitInDestructor` (libthr panics there).
  The main thread (`attach`) returning is process exit, as in FreeBSD: no
  destructor runs and its values are dropped; its `ThreadExit` runs them.
  The walk
  is a resumable cursor (`Keys::next`, `Cleanup`): each callback result
  resumes it in the epoch that receives it.

**errno.** Each pool slot has an 8-byte errno word after its TLS block,
zeroed at every start (`ThreadBlock::errno`). `ErrnoLocation` returns its
address, as FreeBSD `__error()` does. The abstract thread services return
the negated error number in RAX and leave the word to the guest libc.
The POSIX clock provider writes the caller's errno on a guest error.

#### Costs

T is the number of live threads, N the number of wait-table objects, W
the number of waiters on one object, and K = `KEYS_MAX` (256).

| Service | Cost |
| --- | --- |
| `ThreadCreate` serve | O(log N) |
| `start_threads` | O(log T + TLS block bytes) per spawn |
| `ThreadExit` | O(1) to begin; the destructor walk is O(K x 4) over the whole exit (amortized: each callback resumes the cursor), one callback epoch per destructor call (at most K x 4); the end is O(log T) plus `Waits::exit` (O(log N + mutexes owned + log W)) |
| `ThreadJoin` | O(log N + log T + log W + P), P = creates pending in this epoch |
| `ThreadDetach` | O(log N + log T) |
| `ThreadSelf`, `ErrnoLocation` | O(log T) or less |
| `KeyCreate` | O(K / 64) bitmap scan |
| `KeyDelete` | O(1) |
| `KeySetValue`, `KeyGetValue` | O(log T); the first set allocates K x 16 bytes for that thread |

Epochs: a thread that ever set a nonzero value under a key with a
destructor (not the main thread) ends through at least one extra sealed
epoch (its `Call::Exiting`), plus two epochs per destructor call (a CPU
epoch that runs it and a sealed epoch that answers its `Call::Returned`),
plus the epochs of the destructor's own imports. `ThreadExit` costs the
same minus the `Exiting` epoch. Threads that never set such a value end
with no extra epoch.

Memory: 8 bytes per pool slot for errno; the key table is fixed (K x 16
bytes plus a 32-byte bitmap); each thread that sets a value holds K x 16
bytes until it exits.

#### Evidence

`services/threads_tests.rs` (model port, real host threads; each guest
thread has its own participant, pool slot and host thread):

| Claim | Test |
| --- | --- |
| Values come back through returns and `ThreadExit`; `ThreadSelf` is the created handle; handles are distinct; ESRCH after a join, EDEADLK for a self-join, EINVAL for a join or detach of 0, ESRCH for an unknown or an event handle; bad attributes are EINVAL and an unmapped record EFAULT; an unknown entry is EINVAL; a read-only destination is EFAULT and leaves the thread joinable; a null destination joins | `create_and_join_return_values_through_returns_and_thread_exit` |
| A thread that exits while another joins it hands over its value; meanwhile a detach is EINVAL and a second join EOPNOTSUPP | `a_thread_exiting_while_another_joins_it_hands_over_its_value` |
| 32 detached threads fit under a 6-object cap (each is released at exit); detaching a running thread, a double detach, reaping an exited zombie, ESRCH afterwards | `detached_threads_release_their_objects` |
| 63 threads plus main (64 participants) at once, the 64th create is EAGAIN, all joined with their values, twice, reusing all 63 slots | `sixty_three_threads_run_at_once_then_every_slot_is_reused` |
| Key values are per thread across 8 concurrent threads; keys start at 1; 256 keys then EAGAIN; delete semantics and index reuse without the old value; out-of-range keys | `key_values_are_per_thread_and_keys_follow_libthr_limits` |
| Exits needing no destructor call are clean (no destructor, null value, a deleted key) | `exits_that_need_no_destructor_call_are_clean` |
| Destructors run as callbacks on the exiting thread, through a return and through `ThreadExit`: key order, value cleared before the call, a key set again by a destructor is found by the next pass, a destructor that always sets again runs 4 times, `ThreadExit` in a destructor is `ExitInDestructor` | `key_destructors_run_as_callbacks_on_the_exiting_thread` |
| The main thread's return runs no destructor (values dropped, no `KeyDestructor`); its `ThreadExit` runs it | `the_main_threads_return_runs_no_destructors_but_its_thread_exit_does` |
| Native: 1 key and 3 keys (return and `ThreadExit`), 4 iterations through a destructor import, `ErrnoLocation` and `KeyGetValue` imports in destructors, a polled destructor loop (3 epochs sealed during it), cancel during a looping destructor, 8 threads exiting at once with 3 destructors each; 100 rounds, debug and release | `key_destructors_run_as_callbacks_on_exiting_threads_repeat_100_times` (`nw-exec-probe callbacks`) |
| Every thread's errno word is distinct from main's and the others', zero at each start (slots reused), untouched by a failing service | `each_thread_has_its_own_errno_word` |
| Cancel and close with three joins and three event waits blocked: `drain` returns 6 tokens, every thread ends with the session error and no value, no failure | `cancel_wakes_threads_blocked_in_join`, `close_wakes_threads_blocked_in_join` |
| A thread that ends with a fault aborts the session with that fault | `a_thread_ended_by_a_fault_ends_the_process` |
| A creator is answered only by `start_threads`; `resume` refuses before it; an unjoined exited thread stays a thread object | `a_create_is_answered_only_by_start_threads` |
| Slot reuse while an old exit is in flight, zombie detach, unknown tags, forgotten cancelled threads, a fault returned | `attach_adopt_exit_and_detach_keep_slots_and_records_consistent` |
| libthr key rules: lowest index, seqno staleness, the limit, destructor passes, `due` names the first call without changing anything | `keys::tests::*` |
| An end reported without its exit calls (a driver that bypasses them) is refused with `KeyDestructor(address)` and changes nothing; with the value cleared the same end goes through | `a_refused_key_destructor_changes_nothing` |
| Review finding 1: main 1 ends, a created thread reuses its slot, then main 1's end arrives: it ends main 1 (its joiner gets 7), not the new thread | `an_exit_reported_after_its_slot_was_reused_ends_the_right_thread` |
| Review finding 2: in one epoch, a create that fails and a join and detach of its guessed handle: ESRCH, no abort, no object left | `a_guessed_handle_of_an_unstarted_thread_is_esrch` |
| Review finding 3: ten failed creates under a three-object cap, then a thread and an event still fit | `failed_creates_leave_no_object_behind` |
| A reserved participant is running only from the next resume, and quiescence does not wait for it before | `a_reserved_participant_runs_only_from_the_next_resume` (tests/coordinator.rs) |
| Reservations count toward the 64-participant limit, need the session's sealed epoch, and an exit before resume frees the slot | `reservations_count_toward_the_limit_and_need_a_sealed_epoch` |
| Native: a `Reply::Exit` ends the run at the import with `Ok(value)` even with a clobbered return slot | `nw-exec-probe threads` (`thread-exit=1`) |
| Native: `GuestThread::start_reserved` in a sealed epoch runs from the resume and returns its value; one dropped before the resume frees its slot | `nw-exec-probe threads` (`reserved=2`) |
| Each pool slot has its own errno word, zeroed at each start | `every_thread_has_its_own_errno_word_zeroed_at_each_start` |

The thread tests ran 100 times in debug and 100 times in release, each run
under a timeout, with no failure.

26 targeted mutations were run in a separate target directory, with the
sources restored and checked by SHA-256. They covered key seqno, delete,
limit and destructor liveness; the detached and reserved attribute words;
the EAGAIN mapping; `ThreadExit` as a plain return; a dropped join value;
the errno location; the second-joiner, detached-join, detach-while-joined
and double-detach errors; a closed run treated as a fault; release at exit;
slot binding and unbinding; the errno word overlapping the block; the
reservation running count and free-slot choice; and the native exit value.
All were killed but one, a redundant slot unbinding in `adopt`. That code
was removed (`forget` already leaves a reused slot alone), and the guard
that makes it redundant is itself mutated and killed.

The review fixes added 14 more mutations, run the same way: a failed start
leaving its object, join reaching an unstarted thread, NULL join and
detach, the self-join order, ENOTSUP as EINVAL, the destructor refusal
after the state changed, a lost destructor address, `forget` unbinding a
reused slot, `due` ignoring the sequence number, and an unstarted detach
answered other than ESRCH. All were killed but one, an unstarted check in
`ThreadDetach`. That check was removed: a pending thread has no record and
no exit, so `close` already refuses it as ESRCH (that mapping is mutated
and killed).

#### Decisions

- **Decision: `ThreadCreate` reserves the new participant in the creator's
  sealed epoch (`Coordinator::reserve`) and answers the creator in that
  epoch; the driver launches the thread after `resume`** — because
  `Coordinator::enter` is `Busy` whenever any participant requests a stop,
  so admitting the thread after resume could fail or starve depending on
  timing. A reservation is a slot that quiescence ignores until `resume`
  makes it running, so decision 8 still holds: the thread starts after the
  resume and is handed to a host thread before the next quiesce. Proved by
  `a_reserved_participant_runs_only_from_the_next_resume` and
  `a_create_is_answered_only_by_start_threads`.
- **Decision: `ThreadExit` is a new `Reply::Exit`, not a host error** —
  because the run must end at the import with the guest's value, and no
  guest instruction may run after it. A sticky `Error::Exited` does that in
  the native runtime and becomes `Ok(value)`. Proved by the probe's
  `thread-exit` case and `create_and_join_...`.
- **Decision: a run ended by cancellation or close forgets the thread with
  no value; any other failure aborts the process** — because inventing an
  exit value for a joiner would be a fabricated outcome. Proved by
  `cancel_wakes_threads_blocked_in_join` and
  `a_thread_ended_by_a_fault_ends_the_process`.
- **Decision: key destructors run as guest callbacks on the exiting thread,
  before `Reply::Exit` takes effect, in libthr `_thread_cleanupspecific`
  order** (key order, value cleared before the call, up to 4 passes, keys
  set by destructors found by the next pass, leftovers dropped) — because
  that is what the guest's libthr does, and a skipped destructor would leak
  or corrupt guest state. Proved by
  `key_destructors_run_as_callbacks_on_the_exiting_thread`,
  `keys::tests::values_set_by_destructors_follow_libthr_passes` and the
  native `callbacks` probe.
- **Decision: the walk is a resumable cursor (`Keys::next` over
  `Cleanup { pass, key }`) kept in the thread's record** — because each
  destructor result arrives in a later epoch; a cursor resumes in O(1)
  amortized where a restart per call would make the exit O(K^2). Total walk
  O(K x 4). Proved by the iteration cases above (a mutation that restarts
  the pass changes the call log).
- **Decision: a return from the entry runs destructors only when the
  thread was armed** (`Coordinator::call_at_exit`, set by a successful
  `KeySetValue` with a nonzero value under a key that has a destructor) —
  because most threads have no exit work and their run must end without an
  extra epoch, and drivers that never arm see no new call. Proved by
  `exit_calls_are_opt_in_and_answered_only_by_callbacks_or_exit` and
  `exits_that_need_no_destructor_call_are_clean`.
- **Decision: `ThreadExit` inside a destructor is its own
  `Error::ExitInDestructor` (`exit-in-destructor`)** — because libthr
  panics there (`pthread_exit` while exiting), and a dedicated code names
  the guest bug instead of the generic `Reentry`. Proved by
  `key_destructors_run_as_callbacks_on_the_exiting_thread`.
- **Decision: the main thread's return runs no key destructors; only its
  `ThreadExit` does** — because in FreeBSD returning from `main` is
  `exit`, which does not run TSD destructors. `KeySetValue` does not arm
  the exit call for the attached main thread, and its end drops leftover
  values instead of reporting `KeyDestructor`. `attach_created` is for a
  host-started thread that stands in for a created one (the probe).
  Proved by `the_main_threads_return_runs_no_destructors_but_its_thread_exit_does`.
- **Decision: `KeyDestructor(address)` stays only for an end reported
  without its exit calls** (a driver that bypasses `answer`) — because
  silently dropping a due destructor there would hide the bypass; the
  check (`Keys::due`) runs before anything changes. Proved by
  `a_refused_key_destructor_changes_nothing`.
- **Decision: every thread ends through `exited(handle, result)`, the main
  thread included; there is no slot-keyed detach** — because a slot can
  run a newly created thread before the old thread's end reaches the
  driver, so a slot-keyed end could finish the wrong thread (found in
  review). Every thread now has an errno word, which also removes the
  `ErrnoLocation` host failure for threads attached without one. Proved by
  `an_exit_reported_after_its_slot_was_reused_ends_the_right_thread`.
- **Decision: a failed start discards the thread object, and a handle
  still pending is ESRCH** — because the guest was never told the handle,
  so a guess must not reach a thread that may never run, and a discarded
  thread has no exit value to invent. Proved by
  `a_guessed_handle_of_an_unstarted_thread_is_esrch` and
  `failed_creates_leave_no_object_behind`.
- **Decision: `Error::Exited` stays as the runtime's internal marker** —
  because the runtime's sticky stop carries an `Error` through every poll
  and import path; a separate type would duplicate that path for one case.
  No run or service returns it: `execute` turns it into `Ok(value)`.
- **Decision: a per-thread errno word now, with services still returning
  the negated error in RAX** — because #66 threads give each slot a place
  for it. The word follows the emulated TLS block at a thread pool
  address. The abstract thread services leave it unchanged, and the POSIX
  clock adapter can use it without assuming a target TCB offset. Proved by
  `each_thread_has_its_own_errno_word`.
- **Decision: FreeBSD `join_common` and `pthread_detach` order and codes**
  (NULL EINVAL, self EDEADLK, unknown ESRCH, detached EINVAL, second
  joiner ENOTSUP as EOPNOTSUPP) — because the guest's libthr returns them
  in that order. A destination fault at completion does not undo the
  join. Proved by `create_and_join_...` and
  `a_thread_exiting_while_another_joins_it_hands_over_its_value`.
- **Decision: the attribute record is an authored 8-byte
  `[detach state, reserved 0]`** — because only the detach state is
  served; any other attribute (stack, priority, affinity) is refused, not
  ignored. The private matrix maps a console attribute object to it.

#### Limits

- Model port and native probe only; no real import is bound.
- A destructor's RDX and floating-point results are not kept (it returns
  void). Callbacks nest at most `MAX_CALLBACK_DEPTH` (8) deep.
- Cancellation before `start_threads` invokes no start callback, and `drain`
  clears the pending creates. The creator ends with `Cancelled`; shutdown
  releases pool mappings/backings and host readers. Tested by
  `cancel_before_start_drains_pending_creates_without_launching_threads`.
- Stack size, priority, affinity, names, cancellation and signals are not
  served.
- At most 64 participants, main included: `ThreadCreate` is EAGAIN beyond
  that.
- A thread's errno word is Neonwake's, not the guest TCB's; a guest libc
  that reads errno from a fixed TCB offset needs the matrix to bind
  `ErrnoLocation` instead.

### Process argument getters (#140)

| Service | Arguments | Result |
| --- | --- | --- |
| `ProcessArgc` | none | the 32-bit count at the root entry block's argc word, read on each call |
| `ProcessArgv` | none | the root entry block's inline argv vector (block + 8) |

One family, led by `ProcessArgc`. The Machine session binds the root entry's
block address once, from the prepared frame, before the root runs. The getters
copy nothing, so they report exactly what the entry received and any guest
store to it since. Without an entry block, a call stops the session with
`UnsupportedProfile`. Each call is O(1). Rationale and tests are in
[remaining startup evidence](STARTUP_TCB_ARGUMENT_EVIDENCE.md#caller-profiles-admitted-from-private-call-site-decoding).

### Process parameter getter

| Service | Arguments | Result |
| --- | --- | --- |
| `ProcessParameters` | none read | the guest address of the main module's process parameter envelope |

Its own family. The startup owner names the envelope admission already
checked and relocated (`StartupOwner::process_parameters`) when it builds the
dispatcher, so the answer is the same canonical bytes the loader admitted,
never a copy. The dispatcher keeps the envelope's range, the final view that
held it at admission and that view's canonical Memory, never a bare address.
Each call answers only if three things still hold: the session's coordinator
serves that Memory (another address space is `StaleCapability`); the admitted
view is still mapped (a replaced or unmapped view is `StaleCapability`); and
the whole range is readable through the session's checked access (otherwise
the access error, such as `Permission`). Any failure stops the session; no
address is answered. A process whose main module declares no envelope stops
the session (`UnsupportedProfile`) instead of answering null.

- Decision: answer the envelope's start, because a companion C library reads
  the process parameters through this getter during its own initializer and
  takes its error path on a null answer. Private real-input evidence of that
  call order stays local.
- Decision: re-check the envelope on every call instead of trusting the
  address captured when the dispatcher was built, because an envelope view
  can be replaced or have its protection changed after admission, and an
  address alone cannot tell the admitted envelope from what replaced it.
- Cost: O(log M) per call for M mappings (one memory-identity check, one
  mapping lookup, one checked access); one optional `Memory` handle, mapping
  and range in the dispatcher.
- Decision (#216): one implementation, answered in the dispatcher's sealed
  service access (`Dispatcher::with_process_parameters`), because all three
  checks then run under the epoch that also serves the guest's reads. The
  stale-mapping conversion is shared with `StartupOwner::read_parameter`
  (`startup::mapping_error`). Ownership and admission are in
  [startup ownership](STARTUP_OWNERSHIP.md).
- Tests: `process_parameter_getter_answers_the_bound_envelope_address`,
  `process_parameter_getter_stops_without_an_envelope` and
  `process_parameter_getter_rejects_replaced_and_foreign_storage`
  (dispatcher); `the_owner_names_the_main_process_envelope_to_its_dispatcher`,
  `guest_code_reads_the_admitted_envelope_address_from_the_getter` and
  `a_replaced_or_unreadable_envelope_stops_the_getter_instead_of_answering`
  (owner, with guest code and a real session);
  `guest_code_reads_the_admitted_process_envelope_through_the_run` and
  `process_parameter_getter_returns_the_admitted_envelope_and_refuses_absence`
  (`startup-run`, both with clean pool and storage teardown).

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

The marshalling slice adds one signature-decoding unit test, the copy-cap and
`Buffer` signature cases, and 15 tests in `crates/nw-exec/tests/marshal.rs`. Every
marshalling case is a real import call through quiesce, seal, service and
resume, or abort, over the model port. They cover:

- per-width truncation and sign extension of 16 arguments with garbage upper
  bits, in registers and stack slots
- result extension by width and signedness
- stack slots that end exactly at a hole, and unreadable or wrapping stack
  slots, which give `Error::Stack` and never a guest code
- strings: null (rejected and allowed), empty, exactly at the maximum and one
  past it, crossing two mappings, ending just before a hole and running into
  it, read-only and inaccessible mappings, unmapped and wrapping addresses
- copied bytes and checks that grow with the string length, not its maximum,
  and at most 20 checks next to a hole
- a 100-byte string with its NUL at byte 150, which is `Unterminated`
- length relations: truncated length arguments, zero length at unmapped
  addresses, null at zero length, a length of exactly 64 KiB, a full 64-bit
  length, the per-buffer and
  per-call caps before any memory check, holes, wrapping, and permissions
- all-or-nothing outputs: an invalid second output writes nothing and returns
  the guest code, a write-back is rechecked against a later address space,
  and success is verified in guest memory (a fabricated success fails)
- a 10-byte write into a 4,096-byte output, which leaves bytes 10 and up
  untouched, and a write-back recheck that covers only the prefix
- output shape mismatches (missing or extra slots, overlong slices, bytes for
  a null output), which give `Error::Host` with nothing written
- a 1 MiB `Buffer`, 16 times `MAX_COPY`, filled in `MAX_COPY` chunks; the
  per-argument and per-call 64 MiB caps at equality and one above; read and
  write permission; and the write-time recheck of a writable buffer
- host copy and check failures (busy, poisoned, stale, host), which abort and
  never reach the guest as a code, including a failure after the first write
  landed, which ends the session
- fault order: nulls first, then caps, then memory, in argument order

The marshalling test binary passed 100 consecutive runs in debug and 100 in
release, each run with a 60-second timeout. Twenty-seven isolated marshalling
mutations were each caught, and the restored sources were byte-identical
(SHA-256) and passed afterwards:

- unsigned truncation removed, sign extension replaced by truncation, result
  sign extension removed
- null accepted where rejected
- stack slots read at `rsp`, an unreadable stack slot reported as a guest
  fault
- the length cap removed, the length cap off by one (`>=`), the per-call
  copy cap removed, the unstaged cap removed, a `Buffer` counted as staged,
  the signature copy cap removed
- an unterminated string returned as a prefix, no shrinking before a hole,
  strings read at their full maximum, the next chunk doubled from the old
  chunk instead of the last read
- an input copy failure reported as a guest fault, busy classified as a guest
  fault
- output checks skipped during decoding, `Buffer` write permission ignored
  during decoding, the write recheck skipped, the `Buffer` recheck skipped in
  `write`, a short output rechecked at its full length
- writes skipped (fabricated success), the output shape unchecked, the shape
  checked only for non-null outputs, short outputs rejected

For the registry and clock slices, twenty isolated mutations were each caught by at least one test, and the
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
- Data-object imports, FP and aggregate arguments, a handler table indexed by
  `ProviderId` and CPU-time accounting are later slices. Waits and providers
  list their own limits in their sections.
- Marshalling copies only through `ServiceAccess`. The canonical session tests
  below the public driver exercise file copy-out and guest range errors on both
  checked translated and exact native storage.
- A guest that changes an input after decoding is not seen: inputs are staged
  once, at decode time.
- `nw-loader`'s `test-fixtures` feature exposes authored synthetic builders to
  other crates' tests. It is a dev-dependency feature only.

## Decisions made, and why

- **An unreadable stack-argument slot is a host failure (`Error::Stack`) that
  ends the session, not a guest error code.** Decision: host failure — because
  a native callee would fault on the same read before it could return a code,
  and the SysV psABI gives the caller no error path for its own argument
  area. #63's port must report the read failure, never a guest code.
  Implemented: `decode` reads stack slots with one checked read and returns
  `Error::Stack`; test
  `unreadable_stack_slots_are_a_host_failure_never_a_guest_code`.
- **Only `OutOfBounds`, `Permission` and `Overflow` from a range check are
  guest faults; any other port error is a host failure.** Decision: these
  three — because they are the errors that describe the guest's own range
  (unmapped, not permitted, wrapping); every other error describes host
  state. #64's port must report bad guest ranges with exactly these errors.
  Implemented: `checked` in `services/marshal.rs`; test
  `host_check_failures_are_never_guest_faults`.
- **A zero-length buffer at a non-null address touches no memory and is
  accepted even when that address is unmapped; null is still rejected where
  declared.** Decision: accept — because no byte is read or written, so
  there is no guest range to fault on, while a declared non-null rule is about
  the pointer, not the bytes. Implemented: the
  `len > 0` guards in `decode` and `Args::write`; tests
  `length_relations_are_capped_and_checked_before_use` and
  `a_zero_length_output_at_a_hole_is_written_without_touching_memory`.
- **Outputs are checked at decode time and again before writing.** Decision:
  check twice; if the recheck fails after a provider side effect, the provider
  undoes what it can (see Provider obligations) and replies with the fault
  code — because guest memory can change between decode and write, and a
  fault code is what a native callee would return after a failed copy-out.
  Each wait service states the side effects it cannot undo, for example a
  mutex that is still held. Implemented: `Args::write` rechecks every
  destination before the first write; tests
  `outputs_are_rechecked_before_the_first_write`,
  `outputs_are_written_all_or_nothing`.
- **Large guest buffers use `Buffer`, checked whole and copied by the provider
  in bounded chunks, capped at 64 MiB per call; staged arguments stay capped
  at 64 KiB per call.** Decision: these caps — because staging copies into
  host memory, so it must stay small, while chunked copies keep host memory
  bounded for large guest I/O. Implemented: `MAX_UNSTAGED`, `MAX_COPY`; tests
  `unstaged_buffers_are_checked_whole_and_copied_in_chunks`,
  `length_relations_are_capped_and_checked_before_use`.
- **`Memory(Busy)` from decoding is contention, not a guest error.** Decision:
  never a guest code; the provider blocks and retries, or aborts — because
  Busy describes another owner holding the backing, not the guest's range.
  #63's driver retries in a later sealed epoch. Implemented: `checked` passes
  Busy through as a host error; test
  `host_copy_failures_abort_and_never_become_guest_codes`.

The zero-length write path was mutation-checked in this revision: removing the
write-time `len == 0` skip fails
`a_zero_length_output_at_a_hole_is_written_without_touching_memory`, and
removing each decode-time `len > 0` guard fails a test; sources restored
exactly.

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

### Review corrections: service ownership and directory requirements

The dispatcher retains its reader notifier's coordinator identity. Both serving
and completion validate that identity and the sealed epoch before provider state
changes. Each read slice also checks its retained wait token before copying,
including nonfinal slices. Refusing another session does not consume read work or
invoke a wait callback. Session validation is O(1), with no allocation; wait
validation is O(1) on success and bounded O(P), P <= 64, on rejection.

Normalization preserves a terminal slash or dot as a directory requirement. A
manifest regular file with that suffix returns ENOTDIR and closes the temporary
kernel handle. Missing paths retain ENOENT. This keeps O(L) normalization and
O(L log F) lookup for L < 1024 bytes and F mounted files. No directory enumeration
or new host-path lookup is introduced. Advisory lock flags return EOPNOTSUPP.
Relative deadlines must fit the guest clock's u64 nanosecond domain.

## Local users and input devices (#136)

`services::input` holds the user and device provider state (`Local`), the
host input source (`Host`, XInput on Windows x86-64) and deterministic
authored fixtures (`Fixture`). `Dispatcher::set_local` supplies it to a
session; without it there is no user and no input source. Three
families serve it (led by `UserInitialize`, `InputInitialize` and
`SplashHide`, each admitted only complete in one scope, over the #132
`u64` family mask). Every argument shown as a 32-bit int ignores the
register bits above it:

| Service | Arguments | Result |
| --- | --- | --- |
| `SplashHide` | none read | 0 |
| `UserInitialize` | parameter record (u64, only null) | 0 |
| `UserInitial` | user id (`Out`, 4 bytes) | 0 |
| `UserList` | list (`Out`, 16 bytes) | 0 |
| `InputInitialize` | none | 0 |
| `InputOpen` | user id (i32), type (i32, only 0), index (i32, only 0), parameter record (u64, only null) | device handle (i64, 1 to `i32::MAX`) |
| `InputClose` | handle (i32) | 0 |
| `InputRead` | handle (i32), state (`Out`, 128 bytes) | 0 |
| `InputInformation` | handle (i32), information (u64, never read or written) | EOPNOTSUPP |

Outputs are non-null and checked before the provider runs, so a bad
record is EFAULT and consumes no device sample. Decode and the write
share one service access, so the write-time recheck cannot fault; if it
did after a sample was taken, the session ends rather than lose the
sample. `InputOpen` does not need `UserInitialize`: the two families are
independent, and it accepts any profile user id.

Every service here follows a decoded first-launch call site (the private
requirement matrix holds the evidence). The splash call and three user
calls run in the main thread's prologue, before its frame loop; the pad
calls are initialization, one open per positive user id, a state read
and a controller-information call at startup and on every frame, and
close of every user slot at shutdown, a never-opened slot as -1. A site
that ignores a result proves no error code, so every error of
`SplashHide`, the user services and `InputInitialize`, a bad record
pointer included, is refused (`UnsupportedProfile` ends the session)
instead of answered. The open, read and information sites branch on any
error (a negative open skips that user, a non-zero read skips the frame,
a non-zero information answer keeps the title's defaults), and the
shutdown close of a never-opened slot is part of every normal exit, so
those four answer negated codes. `InputInformation` answers EOPNOTSUPP
for every handle, before or after initialization, with no `Local`
operation; the others answer the `Local` codes below. An open of any
other type, index or parameter record is refused. The private requirement
matrix maps a console import to a service only with exact evidence; an
unproven console record stays refused. No other UI or system-dialog
operation is provided, so none can report success.

| Operation | Result |
| --- | --- |
| `user_init` | 0; EALREADY when repeated (refused) |
| `initial_user` | the profile's first user id; ENXIO before `user_init`, ENOENT with no user (refused) |
| `user_list` | a 16-byte record of the 4 profile user ids in login order; ENXIO before `user_init`, EOPNOTSUPP with fewer than 4 users (refused) |
| `input_init` | 0; ENODEV without a host source, EALREADY when repeated (refused) |
| `open(user)` | a device handle; ENXIO before `input_init`, EINVAL for a user outside the profile, EBUSY when that user's device is open, EAGAIN past `HANDLE_MAX` |
| `close(handle)` | 0; EBADF if not open (-1, never opened or already closed) |
| `read(handle)` | the 128-byte state record; EBADF if not open |

The state record is 128 zero bytes except byte `0x4c` (`CONNECTED_AT`),
which is 1 (`CONNECTED`) while the source reports the device connected
and 0 otherwise. That byte is the only field whose position the call
sites prove.

### Decisions

- **Decision: users come only from an explicit `Profile` of 0 to 4
  `(user id, port)` pairs built by the bootstrap; an empty profile is
  ENOENT for the initial user, because inventing a user or profile
  record is a fabricated outcome** (enforced by
  `profiles_are_checked_and_never_invented`). User names and other
  profile fields have no operation.
- **Decision: a device opens whatever its connection, and a disconnected
  port reads with the connected byte 0 and answer 0 rather than failing,
  because the call site reads that byte (a proven branch) while a
  non-zero answer's code would be invented; the guest observes
  disconnect and reconnect through the same handle, and a port with no
  source report never connects** (enforced by
  `no_device_is_always_connected` and
  `reads_deliver_only_the_fixture_connection`).
- **Decision: the state record is written whole with only the connected
  byte set and every other byte zero, rather than refused, because
  refusing would end the first launch at its first state read, while
  zero is exactly what the caller writes before each read; no button,
  stick or trigger value is delivered until its position is proven, so
  the title sees a connected, idle pad (a held control is never
  invented)** (enforced by `reads_deliver_only_the_fixture_connection`,
  `device_calls_follow_their_decoded_shapes_and_handle_lifetimes` and
  `pad_calls_deliver_only_the_connected_byte_on_both_backends`, which
  each check all 128 bytes and the bytes past them).
- **Decision: the connected byte follows the source's connection only,
  focused or not, because focus gates control values and none are
  delivered; the host XInput source still drives it** (enforced by
  `reads_deliver_only_the_fixture_connection`,
  `pad_calls_deliver_only_the_connected_byte_on_both_backends` and
  `the_host_source_reports_connection_and_focus`).
- **Decision: the controller-information call always answers
  EOPNOTSUPP and reads or writes no guest byte, because both of its
  sites (startup and every frame) keep their defaults on any non-zero
  answer, while a 0 answer would make the title trust an unproven record
  and call a further device import that stays unbound. EOPNOTSUPP is the
  input family's existing "outside the implemented subset" code (the
  user list uses it for an unproven slot); ENODEV already means "no
  host source" at initialization, so it would mislabel a connected pad.
  The handle is not checked, so the answer never depends on it**
  (enforced by `controller_information_answers_eopnotsupp_and_writes_nothing`,
  `device_calls_before_initialization_answer_errors` and
  `controller_information_answers_an_error_on_both_backends`).
- **Decision: an open with a type, index or parameter record other than
  0, 0 and null is refused, because only that shape is proven** (enforced
  by `an_unproven_open_shape_is_refused`).
- **Decision: init errors are refused, because that site ignores its
  answer and no init error happens on a normal launch** (enforced by
  `without_a_source_input_initialization_is_refused` and
  `a_repeated_input_initialization_is_refused`).
- **Decision: a close of a handle that is not open, -1 included,
  answers EBADF and leaves every open handle open, because the shutdown
  site closes all four user slots with no sign check and ignores the
  answer, so a never-opened slot's -1 reaches close on every normal
  exit; refusing would end every normal session in a failure. EBADF is
  the family's existing code for a handle that is not open (read
  answers it too). A close of an open handle still answers 0 and frees
  it** (enforced by `closing_a_handle_that_is_not_open_answers_ebadf`,
  `device_calls_before_initialization_answer_errors`,
  `pad_calls_deliver_only_the_connected_byte_on_both_backends` and
  `controller_information_answers_an_error_on_both_backends`,
  whose guest code closes -1 with bits set above it).
- **Decision: handles start at 1, are never reused, are one per profile
  user and never exceed `i32::MAX`, because a stale handle must not
  reach a reopened device and a negative open answer means "no device"
  whether it is read as 32 or 64 bits** (enforced by
  `handles_are_per_user_and_never_reused` and
  `handles_stay_non_negative_as_32_bit_ints`).
- **Decision: a source failure or undefined button bits are host
  failures that end the session, never guest codes** (enforced by
  `host_source_failures_end_the_session_not_the_guest_call`).
- **Decision: XInput through the existing pinned `windows-sys` is the
  host source, because it needs no new crate (one feature flag) and its
  four user indexes match the four ports; raw values, no dead zone; a
  port XInput reports empty is asked again only after `REPROBE` (1 s),
  because reading an empty slot re-enumerates devices**
  (enforced by `nw-host` `xinput` tests and
  `host_buttons_map_by_position_onto_every_defined_bit`).
- **Decision: fixtures advance by each port's own sample count, never
  by time, so a run is reproducible whatever the host timing or the
  interleaving of ports** (enforced by
  `fixtures_are_deterministic_per_port`).

### Costs

Every operation is O(1): at most 4 users, 4 open devices and 14 buttons.
A host sample is one `XInputGetState` call, skipped for a port seen
empty less than `REPROBE` ago.
A fixture sample is O(log F) for F <= 65,536 steps (`FIXTURE_MAX`,
checked before allocation); building one is O(F) time and memory.

### Limits

- Only the shapes above are evidence-backed. No button, stick, trigger,
  timestamp or other state field is delivered, and the
  controller-information call answers EOPNOTSUPP, until their layouts
  are proven. The device import a site calls after a 0 information
  answer stays unbound and refused.
- Only XInput gamepads on Windows x86-64; no keyboard and mouse, motion,
  touch, light, vibration or other host. No window owns the focus flag
  yet, so the host source reports unfocused until one does (which will
  gate control values once they are delivered): the only
  window in the tree is the `nw-vulkan` presentation check, which is not
  a session window. The session's host window owner sets the `Host`
  focus flag when it gains focus and clears it when it loses it.
- The real host test passes with or without a gamepad attached; guest
  acceptance must prove guest-visible actions, not host input.

## Kernel semaphore startup adapters

The bounded FIFO, unit-wait profile and its explicit refusals are documented in
[KERNEL_SEMAPHORES.md](KERNEL_SEMAPHORES.md). It shares the canonical object and
wait-token owner; it does not replace counting semantics with events.
