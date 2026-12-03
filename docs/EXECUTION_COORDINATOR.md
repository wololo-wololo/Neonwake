# CPU execution coordinator and #64 memory-port contract (#63)

3 December 2026 continuation: [CPU_PROVIDER.md](CPU_PROVIDER.md) documents the
real checked canonical port, restricted refreeze, uncached TLS and optional
actual GPU phase. The original model evidence below remains model evidence;
native pointers and general canonical guest-stack execution are still absent.

Decision record and first implementation, 2 December 2026. This is the
execution side of the [#63/#64 ownership proposal](https://github.com/wololo-wololo/Neonwake/issues/64#issuecomment-7359612985).
It extends the [fixture execution boundary](EXECUTION_BOUNDARY.md) and the
[memory contract](MEMORY_CONTRACT.md). It does not replace the #17 fixture
executor, which keeps its tests and profile.

What it proves: coordinator behavior (roster, safepoints, quiescence, import
phase transfers, capability ordering and terminal failures) over a model port
built on real `nw-memory` ownership, a native Windows x64 guest loop with
no import that stops at an inserted safepoint poll (see
[Native safepoint polls](#native-safepoint-polls)), and native guest import
calls that are coordinator requests (see
[Native participant imports](#native-participant-imports)). What it does not prove:
native placement, native guest memory access under an epoch, version sealing
of in-place native writes, GPU handoff or target-title fit. Those gates stay open until #64's provider
implements the port below and passes its tests.

## Decisions

### Address mode

`AddressMode` is chosen explicitly when a coordinator starts, never inferred.

- **CheckedTranslated is the first execution path.** Every admitted memory
  operand resolves through the frozen canonical mappings, with width,
  permission and single-mapping checks. It works for every layout, including
  ones that cannot be placed natively, so it is always available.
- **ExactNative is admitted only after #64's representability planner** proves
  identity placement for the process layout (consistent backing/offset per
  host page, no newly exposed bytes, compatible permissions). A failed proof
  selects CheckedTranslated; it never widens guest access. A constant host bias
  is not native: it would need translation of every address computation.
- The model port supports only CheckedTranslated, and `Coordinator::start`
  rejects ExactNative with a model port (`UnsupportedProfile`).

Direct native execution versus translated blocks: both run guest instructions
natively. They differ in memory operands. Translated blocks rewrite each memory
operand into a checked access, so the cost per access is a window lookup
(O(log M) for M mappings, O(1) on a cached hit, still to be measured).
Native placement removes that cost but needs the #64 placement proof, NX data
views and phase-masked protections. No throughput difference is assumed; the
benchmark in #63's acceptance list decides whether native placement is worth
its preconditions for the target's working set.

### Admitted instructions and where execution stops

The admitted set is the #17 whitelist, widened only through the iced-x86
decoder adapter's explicit classification (separate PR). Every instruction is
classified before code is admitted; an unknown or invalid decode stops
admission, it is never skipped.

Stop points. The translator inserts polls at admitted loop back-edges (see
[Native safepoint polls](#native-safepoint-polls)); it does not yet dispatch
indirect transfers, which stay rejected with a typed reason:

| Stop point | Mechanism |
| --- | --- |
| Backward branches (`Jcc` and `JMP`, rel8 and rel32, including self-loops) | An inserted safepoint poll before the branch: a flag-free inline test of the run's stop flag, then `Participant::safepoint` only when a stop is requested |
| Indirect transfers (call/jmp through register or memory, RET to a non-local target) | Planned: dispatch through the validated derived-code table, which polls first. Refused today (`Unpolled::Indirect`) |
| Import calls | `Participant::call`: the participant parks with its request; the call is a phase transfer, not a reentrant host call. A waiting import leaves the roster as blocked (see Phases). Native participant runs do this for every import call; native fixture imports (`Runtime::run`) are still host calls. Both are followed by a poll |
| Callback entry | Admission check (`Coordinator::enter`); rejected while a service runs |

Every admitted back-edge is polled. Forward branches are not: program order
with the back-edges removed has no cycle, so code between polls is
forward-only code in a bounded function extent (at most 4 KiB), and every
admitted path reaches a stop point, an import or its return in bounded work.
Other forms that could run without bound are refused by the auditor with a
typed `Error::Unpolled` reason (see
[Native safepoint polls](#native-safepoint-polls) for each decision).
`SuspendThread`-style asynchronous stops are not used.

Rejected until separately proved: non-temporal stores (no store-drain proof
before acknowledgment), self-modifying
code, cross-mapping accesses (need per-instruction partial-progress rules),
host FS/GS changes and guest unwinding.

### Guest PC, stack and TLS stay guest values

- **PC.** The logical guest PC and every return address the guest can observe
  are `GuestVa`s. A translated CALL stores the guest return address; RET and
  indirect jumps map guest targets to derived code through an indexed table
  (O(log F) for F admitted functions), and an unmapped target stops.
- **Stack.** In the general profile, RSP holds a guest address into a stack
  allocated in canonical memory (#66 owns allocation), and stack accesses are
  ordinary checked operands, including the 128-byte red zone below RSP. Host
  calls (imports, polls, TLS helpers) switch to the worker's host stack. The
  #17 fixture's red-zone relocation onto the host stack is kept for that
  profile only; the OS worker stack is not canonical guest stack storage.
- **TLS.** The thread pointer is a guest address held in the participant's
  context, and FS-relative operands become checked accesses at
  `tp + displacement`. No host FS/GS register is read or changed.
  Decision: the coordinator treats `tp` as an opaque guest address and does
  not depend on the TCB/DTV/static block layout — because a checked
  `tp + displacement` access is correct for any layout; #66 owns the layout
  (`TlsLayout`) and hands the coordinator only `tp`. Implemented: no
  coordinator type stores a TCB/DTV offset; the participant API has no
  layout parameter.

## Interface

Concrete signatures are in `crates/nw-exec/src/coordinator.rs`. The port is the
part #64 implements; the coordinator is #63's consumer.

| Proposal name | Rust | Owner | Contract |
| --- | --- | --- | --- |
| `prepare_address_space` | `MemoryPort::prepare_address_space(mode) -> space` | #64 | Freezes mappings/permissions; Unsupported/conflict/capacity errors; no access granted |
| `begin_cpu_epoch` | `MemoryPort::begin_cpu_epoch(space) -> epoch` | #64 | All-or-nothing, nonblocking ownership of every accessible backing; fresh epoch identity |
| `request_quiescence` / `acknowledge_safepoint` | `Coordinator::quiesce(timeout) -> Quiesced`, `Participant::safepoint`/`call` | #63 | Closes admission, waits for every admitted participant to park |
| `QuiescedEpoch` | `QuiescedEpoch { epoch, roster }` | #63 | Only the coordinator constructs it; the port receives it by reference |
| `seal_cpu_epoch` | `MemoryPort::seal_cpu_epoch(&QuiescedEpoch) -> versions` | #64 | Sorted versions of every writable backing; failure keeps ownership and ends the session |
| `run_checked_service` | `Coordinator::service(&mut Sealed, f)` over `lend_service_access`/`release_service_access` | #63 + #64 | Copy-only access, lent only for the duration of `f` |
| (check) | `MemoryPort::check(epoch, address, len, write)`, `ServiceAccess::check` | #64 (+ #63 lending) | Validates an access in the epoch or lent phase without copying; a multi-output service checks every destination before writing any |
| `resume_cpu_epoch` | `Coordinator::resume(Sealed)` over `MemoryPort::resume_cpu_epoch(epoch) -> epoch` | #63 + #64 | Fresh ownership and a new epoch; Busy returns the seal |
| (close) | `Coordinator::close(Sealed)` over `MemoryPort::close(epoch)` | #63 + #64 | Releases the frozen space |

Port identities are opaque counters, never addresses. Every port method
rejects the wrong phase (`OutOfOrder`), a mismatched identity
(`StaleCapability`) and any call after close (`Closed`), and a failed
operation leaves the port's phase unchanged.

Import calls and their answers, all #63:

| Rust | Contract |
| --- | --- |
| `Request { import: ImportId, args: [u64; 6], rsp: GuestVa }` | `ImportId(u32)` is an opaque callee index assigned by the linker; `rsp` is the guest RSP at import entry: `[rsp]` is the return address and the seventh argument is at `[rsp + 8]` (then `[rsp + 16]`, ...), read through checked service access |
| `Participant::call(Request) -> Result<Reply, Error>` | `Ok(Reply::Return { rax, rdx })` is the guest-visible answer. `Ok(Reply::Exit { value })` (#67 `ThreadExit`) ends the calling guest thread: the native runtime runs no guest instruction after the import and the run returns `Ok(value)`. Guest error codes are ordinary return values chosen by the service; no host `Error` reaches the guest. `Err` is terminal (cancelled, closed or failed session) |
| `Coordinator::respond(&mut Sealed, ParticipantId, Reply)` | Answers a request in this sealed epoch |
| `Coordinator::block(&mut Sealed, ParticipantId) -> WaitToken` | Answers a request with a wait; at `resume` the participant becomes blocked |
| `Coordinator::complete(&mut Sealed, WaitToken, Reply) -> Result<(), (WaitToken, Error)>` | Delivers the reply of a blocked wait in a later sealed epoch; the participant rejoins at the next `resume` |
| `Coordinator::reserve(&Sealed) -> Result<Participant, Error>` | (#67 thread creation) Takes a free slot in a sealed epoch for a thread a service creates: `Limit` when all 64 are taken, `OutOfOrder` outside the sealed phase, `StaleCapability` for another session's seal. The reserved participant has no memory access and quiescence ignores it; the service writes its initial state through `service`, and the next successful `resume` makes it running. Exiting it before then frees the slot. `Coordinator::enter` would be `Busy` whenever any participant asks for a stop, so admission after resume could starve |
| `Coordinator::abort(Sealed, Error) -> Result<(), (Sealed, Error)>` | The terminal path for a host failure found while serving: consumes the seal, fails the session with that error and wakes parked and blocked participants with `Closed`; the port keeps its ownership (quarantine) |

Each request is answered exactly once, by `respond` or `block`. Thread
creation uses `reserve`, not a `Reply` variant. Guest callbacks are
`Reply::Callback` continuations (see [Guest callbacks](#guest-callbacks-6667)).
Floating-point arguments and returns are future fields. `block` returns the token
instead of taking it inside `Reply`, because the driver needs the move-only
token afterward to call `complete`.

Coordinator capabilities `Quiesced` and `Sealed` are move-only, so a duplicate
use does not compile. Each carries its coordinator and epoch identity, and a
capability from another coordinator or epoch is `StaleCapability`, and
`seal`, `resume`, `close` and `abort` hand a rejected capability back
unchanged.
`ServiceAccess` is borrowed for one service call only; a doctest proves that
keeping it fails to compile, so no access can escape across a wait.
`WaitToken` is move-only and unique; a doctest proves that completing it
twice fails to compile (E0382). `complete` hands a rejected token back:
`OutOfOrder` when the wait has not started (blocked in this same epoch),
`StaleCapability` for another coordinator's token, `Cancelled` after
cancellation and `Closed` after close or failure. Only a successful
completion consumes a token, and every other end of a wait ends the
session, so a token cannot go stale within its own coordinator. Dropping a
token that was not completed leaves its participant unable to ever resume,
an unproved stop: it ends a live session with `ParticipantLost`, and the
blocked participant wakes with `Closed`. After cancellation, close or
failure a dropped token does nothing.

The rejoin path built here (the driver calls `complete` in a sealed epoch,
and the participant rejoins at the next `resume`) supersedes the
`admit_wait` admission path sketched in the #66/#67 design note: a
participant never readmits itself, so rejoining cannot bypass quiescence.

## Phases

```text
start -> Cpu -> Quiescing -> Quiesced -> Sealed <-> Service
          ^                                |
          +------------ resume ------------+----> close -> Closed
any phase -> Failed (terminal)
```

| Phase | Guest access | Admission | Leaves by |
| --- | --- | --- | --- |
| Cpu | Running participants, through the port's epoch | Open while no stop is requested (a pending `call` closes it) | `quiesce` |
| Quiescing | Only participants that have not yet acknowledged | Busy | All admitted participants park; timeout or a lost participant fails |
| Quiesced | None | Busy | `seal` |
| Sealed | None; ordinary checked access by others is possible | Busy | `service`, `resume`, `close` |
| Service | The service's lent copy-only access | Reentry (callbacks rejected) | The service returns or unwinds |
| Blocked (per participant) | None | Not a roster member | `complete`, then the next successful `resume`; or cancel, close, failure (woken with the error) |
| Failed / Closed | None | Closed | Terminal |

A driver thread owns every phase change. Participants only acknowledge, park
and post import requests; an import is answered by the driver with
`respond` or `block`, and `resume` refuses while any request is unanswered.

A waiting import is two-phase. The driver copies its inputs in a `service`
call and answers with `block`. At `resume` that participant becomes blocked:
it leaves the roster, holds no memory access, is not counted by quiescence
and is not in the `QuiescedEpoch` roster, while every other participant is
readmitted and runs. It waits on its own thread inside `call`. In a later
sealed epoch the driver revalidates the destinations (`check`), copies the
results through `service` and calls `complete`. The participant becomes
running again only at the next successful `resume`, through the same
readmission as parked participants, never mid-epoch. At most
`MAX_PARTICIPANTS` participants can be blocked, one per slot. A blocked
participant cannot reach `read` or `write`, because `call` holds it, and the
coordinator also rejects guest access from any slot that is not running. Cancellation wakes parked and blocked participants, stops running ones at
their next safepoint and never readmits guest code. The acknowledgment is stored under
the coordinator mutex, so its release/acquire publishes every write made
before the safepoint to the driver.

## Failure categories

| Category | Result | Session |
| --- | --- | --- |
| Unsupported layout, address mode or access form | `UnsupportedProfile`; `UnsupportedInstruction` at admission | Operation rejected |
| Address conflict, permission or range | `Memory(Overlap/Conflict/Permission/OutOfBounds)`, `Range` | Operation rejected |
| Stale capability | `StaleCapability` | Operation rejected; `seal`, `resume`, `close` and `abort` hand back `Quiesced`/`Sealed`, and `complete` hands back the `WaitToken` |
| Guest error code | An ordinary `Reply::Return` value chosen by the service | The participant goes on; not a session failure |
| Early or duplicate answer | `OutOfOrder` (second `respond`/`block`; `complete` before the wait starts) | Rejected; `complete` hands the token back |
| Dropped uncompleted wait token | `ParticipantLost` | Terminal; the blocked participant wakes with `Closed` |
| Copy failure after a write of the same service call landed | The copy's error to the service; session `Host` | Terminal: a partial result is never handed back. Failures before any write stay ordinary errors |
| Busy | `Busy` (admission) or `Memory(Busy)` (ownership) | A later deliberate attempt may succeed; `resume` returns the seal |
| Capacity or version overflow | `Limit`, `Memory(Capacity/Overflow)` | Rejected; overflow during sealing fails |
| Quiescence timeout | `QuiescenceTimeout` | Terminal; ownership retained, not released |
| Lost participant (dropped or panicked without `exit`) | `ParticipantLost` | Terminal at the next quiescence |
| Guest fault | Checked: `Memory(..)`; native: fatal worker exit categories of #17 | Native faults end the worker |
| Host failure, service panic | `abort(sealed, error)`, `ImportPanic`; parked and blocked participants get `Closed` from `call` | Terminal |
| Unknown device completion | Not produced yet: GPU handoff waits for #64 | Will be terminal; never replayed |

## Model port

`ModelPort` is tagged `PortKind::Model` and implements CheckedTranslated over
real `nw-memory` ownership:

- The frozen space is a `MappingSnapshot` (mapping edits are Busy while it
  lives).
- A CPU epoch holds one nonblocking `CpuLease` per accessible backing,
  exclusive if any alias is writable. Acquisition is all or nothing, and
  ordinary checked writers anywhere in the process get Busy until sealing.
- Guest accesses must stay inside one mapping and inside the window of the
  leased alias; other forms are `UnsupportedProfile`. Permissions are those of
  the alias the guest used.
- Every write through a lease advances the backing version, so sealing reports
  exact versions; the native provider must instead advance each writable
  backing once per epoch, conservatively.
- Sealing drops the leases; service access uses ordinary checked copies.
- `check` uses the same resolver as the copies. In a CPU epoch it is the
  epoch access check (single mapping, held alias window, permission). While
  lent it checks the frozen snapshot as ordinary checked copies do: every
  byte mapped, contiguous across adjacent mappings, and permitted. It does
  not see contention: a lent copy can still fail `Memory(Busy)` if another
  owner holds the backing. `ServiceAccess` therefore enforces all or
  nothing itself: once a write of a service call has landed, any later
  failed copy (read or write) ends the session with `Host`, so a partial
  result is never handed back. A copy that fails before any write is an
  ordinary error the service can turn into a guest error code.
- The CPU-epoch half of `check` has no participant consumer yet: guest
  accesses go through `read`/`write`. It is kept for native participants,
  which will validate before acting.
- It records each phase operation (up to 1,024, then `log_overflow`).
- `Sealed::versions()` is the version vector at sealing. Service writes go
  through ordinary checked copies and advance versions again; #64's sealing
  and publication must account for that, not reuse the stale vector.
- Live code pins are the executor's retained read leases (`Plan`). They block
  every writer of their backing in every phase: a CPU epoch over a writable
  alias of a pinned backing cannot start (Busy), and checked writers are Busy
  or refused by permission. Retiring the frames means dropping those pins.
  With backing-wide ownership, code and data sharing a backing therefore
  block each other until the pins are released.
- `Coordinator::start` consumes the port, including on Busy; a retry builds
  a new port. Decision: #64's native port follows the same rule — because
  a failed `begin` is all or nothing, so the port holds no ownership worth
  keeping, and handing it back would add a second, half-started port state
  to every port method's phase check. Implemented: `Coordinator::start(port,
  mode)` takes the port by value; `code_pins_block_epochs_and_writers_of_their_backing_until_released`
  gets `Busy` from `start` and builds a new port for the retry.

A model result is never native evidence, never a successful target fallback
and never a GPU completion.

## Evidence

`cargo test -p nw-exec`: 6 coordinator unit tests, 27 coordinator
integration tests and two `compile_fail` doctests.

| Proof (handoff step) | Test |
| --- | --- |
| Full cycle with strict log; ExactNative rejected on the model | `model_port_is_never_native_and_logs_the_full_cycle` |
| Out-of-order, stale and duplicate port operations | `port_rejects_out_of_order_stale_and_duplicate_operations` |
| Alias A write / alias B read, permissions, holes, cross-mapping, Busy for others | `epoch_access_is_checked_against_the_frozen_aliases` |
| All-or-nothing ownership; Busy resume keeps the seal | `begin_is_all_or_nothing_and_resume_busy_keeps_the_seal`, `resume_busy_keeps_the_seal_for_a_later_attempt` |
| Tight loop stops at its safepoint with no import, three rounds | `tight_loop_stops_at_its_safepoint_without_an_import` |
| Late entry, callback reentry, roster limit | `admission_rejects_late_entry_and_callback_reentry` |
| Unacknowledged helper, late writer after timeout | `unacknowledged_helper_times_out_and_closes_the_session` |
| Lost participant is not an acknowledgment | `lost_participant_is_not_an_acknowledgment` |
| Four participants; writes made before each ack are sealed | `every_participant_acknowledges_and_a_late_writer_is_sealed` |
| Import phase transfer, blocking wait with access released, revalidated copy-out, single answer | `import_is_a_phase_transfer_with_a_blocking_wait_outside_access` |
| Cancellation during a service still releases access; cancelled imports are never readmitted | `cancelled_service_writes_nothing_and_never_readmits` |
| Live code pins block epochs and writers of their backing until released | `code_pins_block_epochs_and_writers_of_their_backing_until_released` |
| A larger alias than the leased window is unsupported, not a panic | `an_access_larger_than_the_leased_window_is_unsupported_not_a_panic` |
| A lost participant ends quiescence before the timeout | `a_lost_participant_ends_quiescence_without_waiting_for_the_timeout` |
| A pending import closes admission | `a_pending_import_closes_admission_before_quiescence` |
| Cancellation in the CPU phase stops a running loop | `cancellation_in_the_cpu_phase_stops_a_running_loop` |
| Unbounded timeouts do not panic | `unbounded_timeouts_wait_without_a_deadline_instead_of_panicking` |
| A port panic under the lock ends the session and wakes parked participants | `a_panic_under_the_lock_ends_the_session_and_wakes_parked_participants` |
| Capabilities from another coordinator | `capabilities_from_another_coordinator_are_stale` |
| Service access cannot escape | `ServiceAccess` doctest |
| Import identity and guest rsp reach the service; a stack argument is read through checked access, and an out-of-range one is a checked error | `import_id_and_rsp_reach_the_service_and_stack_arguments_are_checked` |
| A guest error code is a return value and the participant goes on; a host failure goes through `abort`, which wakes it with `Closed`; `abort` hands back another coordinator's seal | `a_guest_error_is_a_return_value_and_a_host_failure_aborts` |
| A service panic is terminal and wakes the participant with `Closed` | `a_panicking_service_ends_the_session` |
| Two outputs in different backings pass `check`; another owner reads the second; the first write lands and the second gets `Memory(Busy)`, so the session fails with `Host` (no partial reply); a copy failure before any write stays recoverable | `a_copy_that_fails_after_a_write_ends_the_session` |
| Dropping an uncompleted wait token ends the session; the waiter wakes with `Closed` | `dropping_an_uncompleted_wait_token_ends_the_session` |
| A blocked waiter lets another participant run and write across three epochs; quiescence waits for the writer only; results are revalidated and copied in a later epoch; one answer per request; early completion is `OutOfOrder` | `a_blocked_wait_lets_others_run_and_completes_after_a_later_epoch` |
| Another coordinator's token or sealed epoch is stale, including this coordinator's token with another's seal; rejected tokens are handed back and still complete | `stale_and_early_completions_reject_and_hand_the_token_back` |
| Duplicate completion does not compile | `WaitToken` doctest (E0382) |
| Cancellation wakes a blocked waiter and rejects its token | `cancel_wakes_a_blocked_waiter_and_rejects_its_token` |
| A completed wait rejoins only at `resume`; `close` wakes it with `Closed` | `a_completed_wait_rejoins_only_at_resume_and_close_wakes_it` |
| 1, 8 and 64 blocked waiters; quiescence with only blocked participants returns at once | `one_eight_and_sixty_four_blocked_waiters` |
| A blocked participant has no memory access and is outside the roster | `a_blocked_participant_has_no_memory_access_and_is_not_running` (unit) |
| `check` agrees with the copy rules of each phase and copies nothing | `check_matches_the_copy_rules_of_each_phase_without_copying` (unit) |
| Multi-output service: second destination invalid, nothing written, and the service returns a guest error code | `check_makes_multi_output_services_all_or_nothing` |

The coordinator unit and integration test binaries were each run 100 times in
debug and in release, every run under a 120 s timeout: 100/100 passed in all
four, with no timeouts.

Fifteen targeted mutations of `coordinator.rs` were each caught: blocked
counted as running, blocked memory access allowed, `complete` without the
token's coordinator check, `complete` checking the seal against itself
instead of the seal's own identity, lent `check` ignoring permissions,
`resume` readmitting uncompleted waits, `check` accepting everything,
blocked participants in the quiesced roster, cancellation not waking
blocked waiters (caught by the per-run timeout), `complete` accepting a
wait that has not started, `abort` not failing the session, a failed copy
after a write staying recoverable, a landed write not being recorded, a
dropped token doing nothing, and `complete` not disarming its token.

## Costs

For P = 64 participant slots, M frozen mappings (at most 1,024, checked before
the snapshot) and B accessible backings:

| Operation | Time | Memory |
| --- | --- | --- |
| `safepoint` without a stop | O(1), one atomic load, no lock | none |
| `enter`, `quiesce` after waiting, `resume` | O(P) | O(P) |
| `respond`, `block` | O(R) for R <= P requests | none |
| `complete` | O(1); O(R) when rejected | none |
| `abort`, dropping a wait token | O(1) | none |
| Model `check` in a CPU epoch | O(log M + log B), no copy | none |
| Model `check` and lent copies while lent | O(log M + k) for k mappings crossed, plus bytes copied | none |
| Model `prepare` | O(M) | O(M) snapshot |
| Model `begin`/`resume` | O(M log B) | O(B) leases |
| Model guest access | O(log M + log B) plus bytes copied | none |
| Model `seal` | O(B) | O(B) versions |
| Coordinator phase log | O(1) per operation | at most 1,024 entries |

`quiesce` waits at most its timeout (a timeout too large for the clock means
no deadline). Every coordinator wait (the driver's and the participants')
waits on its own queue: the driver's, or its participant slot's (see
"Targeted wakeups" below). It first releases the lock and spins up to 256
polls of its queue's generation counter, which each wake of that queue
bumps under the lock (about 3.6 us of `PAUSE` on the benchmark machine),
then re-locks and, only if the generation has not moved, registers its
thread and parks until it does; no wakeup is lost, and callers re-check the
state as after any wakeup. A parked or blocked participant's wait ends on readmission,
cancellation, close, failure or coordinator drop. No lock is held while a
service closure runs or while a participant waits. A panic while the coordinator lock is held
(a port bug) poisons it; the next locker, at the latest the coordinator's
drop, ends the session with `Host` and wakes every waiter. Guest memory access in the model is serialized by the
coordinator mutex; the native provider does not route guest accesses through
it.

## Driver notify hook (#67 addition)

The #67 read services added one coordinator API so that host threads other
than participants can wake the driver. Signatures are in
`crates/nw-exec/src/coordinator.rs`.

| Rust | Contract |
| --- | --- |
| `Coordinator::wait_for_request(timeout) -> Result<Wakeup, Error>` | Blocks until a participant requests a stop (`Wakeup::Request`), a notifier fires (`Wakeup::Notified`) or the timeout passes (`Wakeup::Timeout`). `Err` when the session is cancelled, closed or failed |
| `Coordinator::notifier() -> Notifier` | A cloneable, `Send + Sync` handle, type-erased over the port, that holds only a weak reference to the coordinator |
| `Notifier::notify()` | Sets a `notified` flag under the coordinator lock and wakes the waiter. After the coordinator is dropped it does nothing |

`wait_for_request` used to return `bool`. Callers now ask
`Wakeup::is_request()`. A request and a notification are both read under
the coordinator mutex that sets them, so a notification sent before the
driver waits is not lost: the next wait returns `Notified` at once. A
pending request wins over a pending notification. The notification stays
set and is returned by the next wait. Each notification is taken by exactly
one wait, and repeated notifications coalesce. That is enough, because the
driver looks for all ready work after every wakeup.

Decision: the hook lives in the coordinator, not in a service-side wake
object with a thread that watches for requests. Because the driver already
blocks in `wait_for_request`, one flag under the same mutex gives one wait
with no lost wakeup, no extra host thread and no polling. The previous
`RequestWatch` design needed a thread that relayed every request and polled
its own stop flag every 10 ms. Proved by
`a_notification_wakes_the_driver_and_is_not_lost_before_the_wait`,
`a_request_wins_over_a_pending_notification_which_stays` and
`a_notifier_outliving_its_coordinator_does_nothing` (`tests/coordinator.rs`).
These mutations are each caught by those tests or by the #67 read tests:
the flag is never set, the flag is never checked, and the flag is consumed
without being reported.

Review fix (callback slice): `Notifier::notify` set the flag and signalled
the condition variable but did not bump the wait generation, so a notify
that landed while `wait_for_request` spun with the lock released was
missed at the re-lock and the driver slept until its timeout. It now bumps
the generation like every other notify. With targeted wakeups (below)
this is the notify path `wake(Driver)`, which bumps the driver queue's
generation and unparks its sleepers. Proved by
`a_notification_during_the_wait_spin_is_not_lost` (2,000 notifies sent as
the driver starts waiting; a lost wakeup still returns `Notified` at the
deadline, so the test asserts each wait took under 1 s, and a revert of
the fix fails at its first lost wakeup, in 5 s). Found by the callback
probe, whose driver waits with a 30 s timeout.

## Targeted wakeups (#63)

The coordinator used to wake every waiter on every change (one condition
variable, `notify_all`): a park, an exit, a resume or a notification woke
all 64 participant threads and the driver, and each re-took the session
lock to find nothing for it. The startup-service benchmarks (#83) measured
the cost: a mutex lock + unlock pair at 64 contenders took about 160 us of
wall time and 860 us of CPU, against a few microseconds at 8.

Now each wait queue wakes alone. There are 65 queues: the driver's
(`quiesce`, `wait_for_request`) and one per participant slot (a parked or
blocked participant waiting for readmission). A queue is a generation
counter, aligned to its own cache line, plus the threads registered to
sleep on it, which live in the coordinator state under the session lock.

Protocol (no lost wakeup):

1. A waiter checks its condition and reads its queue's generation under the
   session lock, then releases the lock and spins up to 256 polls of the
   generation.
2. If the generation has not moved, it re-locks. If it has still not moved,
   it registers its thread under that lock and parks until the generation
   moves (a deadline ends the park; a stray unpark only makes it look
   again). On return it unregisters, and its caller re-checks the state.
3. A waker publishes every state change a waiter checks under the session
   lock and then, still under it, bumps the generation of exactly the
   queues whose waiters check that change and takes their registered
   threads. It unparks them under the lock or after unlocking (`resume`
   unparks after, so a woken participant does not wait for the lock that
   woke it). An unpark that comes before the waiter's `park` is kept as the
   thread's park token.

Either the waker's critical section comes before the waiter's (and the
waiter's check saw the change), or after it (and the waker sees the
generation the waiter read, bumps it, and finds the registration, or the
waiter sees the bump before it registers).

| Change | Checked by | Queue woken |
| --- | --- | --- |
| A participant parks (slot `Parked`, `running` - 1, stop set) with any call: an import, `Call::Returned` or `Call::Exiting` | `quiesce`, `wait_for_request` | Driver |
| A participant exits or is lost (`running`, `lost`) | `quiesce` | Driver |
| `quiesce` sets stop | `wait_for_request` on another thread | Driver |
| `Notifier::notify` sets `notified` | `wait_for_request` | Driver |
| `resume` readmits a parked participant, or a blocked one whose wait was completed, with any reply (`Reply::Callback` included, delivered like `Return`) | That participant | Its slot |
| Failure (including a poisoned lock and a dropped token), close, cancellation | Everyone (`live()`) | All 65 |

`resume` wakes nobody else: a participant answered with `block` keeps
waiting, a reserved participant is not waiting yet (its host thread starts
it), and clearing stop satisfies no wait. `respond`, `block`, `complete`
and `call_at_exit` (with their callback-depth and exit-call bits) change
only sealed-epoch bookkeeping and wake nobody.

Decision: threads sleep with `std::thread::park`/`unpark`, not on a
condition variable per slot, because on this host (Rust 1.98.1, Windows) a
condition-variable waiter returns spuriously while the mutex it waits with
is busy, even when nobody notifies its own condition variable. Two
standalone probes: four threads locking and unlocking that mutex in a
tight loop gave 100,000 to 150,000 wait returns in 300 ms (0 without
them); the independent review measured 0 under lighter contention alone,
and 10,000 to 35,000 with eight per-slot condition variables sharing one
mutex and being notified. A parked thread counted 0 in both setups. Every
coordinator waiter shares the session mutex, so idle blocked participants
kept waking anyway, and the wake-count test below failed 57 of 100 runs
with per-slot condition variables. With park it passes 100 of 100.

Decision: the spin bound stays 256 polls per wait, now on the waiter's own
queue. Paired runs of the participant import round trip (`nw-exec-probe
bench`, n = 10,000) and of the mutex rows: no spin costs 4.4 to 5.3 us per
import (against 0.92 to 1.01 us at 256), and 1,024 polls gives the same
wall time as 256 but 28 to 31 us of CPU per mutex pair at 8 and 64
contenders against 15 to 20 us.

Decision: the driver queue keeps a list of sleepers, not one slot, because
`Coordinator` is `Sync`: nothing stops two host threads from calling
`wait_for_request` at once, and both must wake (enforced by
`every_sleeping_driver_thread_wakes`). The list starts with room for one,
so a single driver thread never allocates.

Costs: a wake of one queue is O(1) plus one unpark; `resume` is O(P) as
before, plus one unpark per readmitted participant; a terminal wake is
O(P). A wait adds one registration (an `Arc` clone of the thread handle)
only when it sleeps.

Benchmarks (release, Windows x64, 12 logical processors, other agents'
builds running; three runs alternating a build of the parent commit with
this one, ranges over the runs; startup-service suite from #83, model
port):

| Row | Before | After |
| --- | --- | --- |
| Mutex lock + unlock, 1 contender: wall per pair; CPU per pair | 3.3 to 3.4 us; 6.1 to 6.6 us | 3.0 to 4.5 us; 5.9 to 10.3 us |
| Mutex, 8 contenders: wall per pair; CPU per pair; p99 | 7.5 to 8.0 us; 61 to 65 us; 213 to 237 us | 4.7 to 8.5 us; 15 to 20 us; 72 to 185 us |
| Mutex, 64 contenders: wall per pair; CPU per pair; p99 | 159 to 176 us; 859 to 916 us; 13 to 19 ms | 5.9 to 9.8 us; 17 to 20 us; 0.54 to 2.7 ms |
| Event wake, 8 waiters: p50; CPU per wake | 22.5 to 23.7 us; 21 to 24 us | 17.9 to 22.7 us; 16 to 31 us |
| Event wake, 64 waiters: p50; p99; CPU per wake | 225 to 302 us; 620 to 711 us; 54 to 63 us | 151 to 186 us; 357 to 700 us; 48 to 49 us |
| Participant import round trip (`nw-exec-probe bench`), n = 1,000; n = 10,000 | 1,106 to 1,239 ns; 970 to 1,282 ns | 1,083 to 1,164 ns; 923 to 1,011 ns |

The 64-contender mutex pair now costs about what the 8-contender one does:
each pair is one epoch whose work (one grant) no longer pays for 64 thread
wakeups. The upper ends of the "after" ranges come from one run disturbed
by other load. The independent review reproduced the shape on its own
runs: the 64-contender mutex pair went from 160 to 5.6 us, and the import
round trip from 1,206 to 851 ns. The 64-waiter event wake still serializes 64 readmissions
behind one session lock and one resume, which is the work itself.

Evidence:

| Proof | Test |
| --- | --- |
| Over 51 epochs a resume wakes only slot 0 (one wake per resume), never 63 blocked waiters (wake count and wait returns both 0); the driver gets exactly two wakes per epoch (slot 0's park and the quiesce); a notification wakes only the driver; a completion's resume wakes only its participant; cancellation wakes all 64 slots and the driver | `a_resume_wakes_only_the_participants_it_readmits` (unit, `cfg(test)` counters) |
| 2,000 notifications timed to land before, during the spin of, or during the park of a waiting driver: each returns `Notified` in under 1 s (a lost wake would also return `Notified`, but only at the 5 s deadline, so each round is timed) | `notifications_racing_a_waiting_driver_are_never_lost` (unit) |
| Two threads asleep in `wait_for_request`: one participant's park wakes both in under 1 s | `every_sleeping_driver_thread_wakes` (unit) |
| 64 participants, 16 seeded rounds of up to 200 epochs: random import calls, safepoint polls and early exits; random reply or block per call, random completion of earlier blocks, driver waits of up to 10 s that must end within 1 s while another thread notifies every few microseconds; each round ends in cancellation (CPU or sealed phase), close or abort. Every reply reaches its own caller, every quiesce completes within 10 s, every participant ends within 10 s | `sixty_four_participants_under_random_traffic_lose_no_wakeup` |

The coordinator unit tests and the `coordinator` and `waits` integration
binaries were each run 100 times in debug and in release under a 120 s
timeout per run: 100/100 passed in all six, no timeouts.

Seventeen targeted mutations of the wait and wake paths, each built in a
separate target directory and restored with `git checkout`; 16 caught: a
park, an exit or a `quiesce` that does not wake the driver; a driver wake
that unparks one sleeper instead of all (`pop` for `drain`); a resume that
does not bump a readmitted slot's generation, does not unpark it, wakes the
wrong slot (slot + 1), or does not wake a completed blocked wait; a
notification that does not wake the driver; a notification published in a
second critical section after its wake (caught by the timed rounds of the
race test; before they were timed it lost 2 to 7 wakeups a run and still
passed); cancellation, close or failure that wakes only the driver; a
participant or the driver that parks without registering; and a resume that
bumps generations after unlocking (publish after wake: caught by the stress
test). One survivor is a narrow race, not an equivalent: a wait that reads
its generation just after unlocking instead of just before. It loses a
wakeup only if a waker's whole critical section fits between that unlock
and the load, a window of a few instructions; no test here widens it.

## Native safepoint polls

The #17 translator (`audit.rs`) admits direct branches: `Jcc` (any of the 16
conditions) and `JMP`, each rel8 or rel32, whose target is an instruction
start of the same function at the branch's own guest stack depth. A
back-edge (a target at or before the branch, including the branch itself)
is polled; a forward branch is not, and is resolved once the function's
instruction starts are known. `DEC` of a volatile register (EAX, ECX, EDX,
ESI, EDI, 32 or 64 bit) is admitted so a loop can count. A target that is
not an instruction start is `Range`; one at another stack depth is `Stack`;
one outside the function, and `DEC` of RSP or a nonvolatile register, are
`UnsupportedInstruction`.

Every form by which translated code could run without bound, and the
decision for each (#63):

| Form | Decision | Because |
| --- | --- | --- |
| Backward `Jcc` (rel8/rel32) | Polled (since the first polls slice) | The common counted loop |
| Backward `JMP` (rel8/rel32) | Polled, same sequence, ending `JMP rel32` | Compilers emit it for `for (;;)` and rotated loops, and a thread's event loop (`L: call import; jmp L`) has no other back-edge. Same fast path, measured at the same cost (below) |
| Self-loop (`Jcc`/`JMP` to itself) | Polled: the branch jumps back to its own poll | A spin-until-stopped (`jmp $`) is the shortest unbounded loop; refusing it would buy nothing, since the generic poll already bounds it |
| Forward `Jcc`/`JMP` | Admitted without a poll | It cannot close a cycle: every cycle passes through a back-edge, which polls. Needed to leave a `JMP` loop. One rel32 branch, no cost |
| `LOOP`, `LOOPE`, `LOOPNE`, `JRCXZ`/`JECXZ` | Refused: `Unpolled::CounterBranch` | Mainstream x86-64 compilers do not emit them for ordinary code, so there is no first-boot need. If a target needs them, each becomes a short flag-free sequence behind the same poll: `LOOP` is `lea rcx, [rcx-1]; jrcxz skip; jmp target; skip:`, and `LOOPE`/`LOOPNE` also test ZF (`jrcxz skip; jz`/`jnz target`) |
| Indirect `CALL`/`JMP` (register or memory, near or far) | Refused: `Unpolled::Indirect` | Its target is not proved to be an admitted instruction start. Admission needs the derived-code dispatch table, which polls before dispatch |
| Direct `CALL rel32` (intra-image) | Refused: `Unpolled::Call` | It permits recursion, which no back-edge bounds, and the callee's frame and return address are not modeled. Admission needs a poll at the callee entry plus that frame model (see below) |
| `REP`/`REPNE` string instructions | Refused: `Unpolled::RepString` | One instruction runs up to 2^64 iterations with no instruction boundary to poll at, through raw guest pointers. Admission needs a checked, chunked translation with a poll per chunk |
| Long-running import (a wait) | A stop point already: the participant parks with its request, and a blocked wait leaves the roster (see Phases) | No guest code runs during it |
| Callback (fixture `Runtime::run`) | Depth one; its loops are polled like any other | Participant runs have no callbacks |

An import-shaped call (`call [rip+disp32]`) at a guest stack depth other
than 8 is `Stack`, like any other wrong-depth form.

The typed reasons are diagnostics for the common encodings of these forms:
indirect forms with or without a REX prefix, `67 E3`, and string
instructions with `F2`/`F3` directly before the opcode or before a REX
prefix (`F3 REX A4..AF`; a REX byte before `F3` is not a REX prefix of the
instruction and stays untyped, as do `66`-prefixed forms). Safety does
not depend on them: the auditor is a whitelist, so any other encoding is
still refused, as `UnsupportedInstruction`.

Before each admitted back-edge, and after each import call, the translation
inserts a poll. Its stack argument (entry RSP + 8, the seventh `Entry`
argument) is the address of the run's poll cell, a word holding the address
of the flag to test: the run's cancellation flag, or the coordinator's stop
flag for `Runtime::run_participant`.

1. Back-edge fast path, flag-free (6 instructions, then the branch):
   `mov r11, rcx; mov rcx, [rsp+136+depth]; mov rcx, [rcx];
   movzx ecx, byte [rcx]; jrcxz fast; ...; fast: mov rcx, r11; jcc target`.
   No flag save, call, lock or atomic read-modify-write. R11 is the scratch
   register: no admitted encoding reads or writes it, so it is never guest
   visible (the import and TLS sequences already use it).
2. Back-edge slow path, when the flag is set: restore RCX, `pushfq`, align
   the stack (at depth 8) and call `nw_exec_poll`. It saves every volatile
   integer register and the full FXSAVE state (the same macros as the TLS
   helper), then calls `nw_exec_safepoint`, which catches panics and asks the
   run's stop source: the cancellation flag (stop: `Cancelled`), or
   `Participant::safepoint`, which acknowledges and parks until `resume`, or
   returns `Cancelled` or `Closed`. Then `popfq` and the branch.
3. Import poll: after the call returns, `mov r11, [rsp+144]; mov r11, [r11];
   cmp byte [r11], 0` and the same slow path without the flag save. It
   changes only R11 and the flags, both dead after a SysV call; RAX and RDX,
   the result, are kept.
   Imports are therefore also safepoints.
4. Any sticky error (a stop error from a poll, a failed or panicking import,
   a TLS helper failure) is recorded once and re-points the run's poll cell
   at an always-set flag. The poll that sees it returns from the guest frame
   at once with RSP restored (`xor eax, eax; ret`): after an import that is
   the next instruction, otherwise the next back-edge. No guest instruction
   of that frame runs after the poll, a callback's caller leaves at the poll
   after its import, and nothing unwinds through guest frames. A TLS helper
   failure is the one sticky error that is not followed by a poll at once:
   that frame continues straight-line to its next import, poll or return,
   with no service effects: once a run has a sticky error every service
   (import, callback or TLS load) returns that error before doing anything,
   and the poll after the import leaves the frame.

The participant is the guest thread: `run_participant` takes it by value and
it exits on every path, including a run that fails before entering guest
code, so it is never left lost. The native runtime's guest memory is not
routed through the coordinator's port in this slice; that is next slice 3.
Its import calls are coordinator requests (see
[Native participant imports](#native-participant-imports)).

The polls' only change to `coordinator.rs` is the crate-internal `Safepoint`
trait (`stop_flag`, `safepoint`, `exit`; the imports slice adds `call` and
`write`) and its implementation for `Participant`, so the Windows runtime can
hold any participant without being generic.

Costs: a poll's fast path is O(1); the slow path is O(1) plus the
coordinator's `safepoint` (which parks while stopped). Translation stays O(B)
for B input bytes: an instruction-start index of two bytes per input byte
gives each branch target in O(1), and forward branches are resolved after
the scan in O(1) each, from a list of at most B/2 entries. A `Jcc`
back-edge expands to a fixed 65 bytes at stack depth 0 (75 at depth 8,
which aligns the stack around the call), a `JMP` back-edge to 64 (74), a
forward branch to its rel32 form (6 bytes for `Jcc`, 5 for `JMP`), and an
import call to 65 bytes (19 before its poll, 13 before the imports slice
added the site number), within the existing 32 KiB
per-function translation cap (the cap check keeps a 128-byte margin). The
smallest polled form, a two-byte self-loop, is 32 times larger translated,
so 4 KiB of them exceeds the cap and is `Limit`.

Benchmark: a polled loop costs about 2x the same loop without a poll (0.40
against 0.20 ns/iter), against about 18x for the first version, which saved
the flags with `PUSHFQ`/`POPFQ` at every back-edge (3.6 ns/iter, review
measurement). Measured with `cargo test -p nw-exec --release --test process --
--ignored --nocapture poll_benchmark` on an AMD Ryzen 7 9800X3D, Windows 11,
release, best of five runs, with no other build or test running (two runs
agreed within 0.01 ns). Results vary with load: a run on a loaded machine
measured 1.6x to 3x (review measurement). Each figure runs a
loop of n iterations (`dec rdi; jnz`) k times inside one call, n * k = 10^8,
so worker setup is negligible; the translated loop's back-edges (inner and
outer) are polled with the flag clear, the baseline is the same nested loop in
inline asm with no poll:

| Loop length n (k runs) | No poll (inline asm) | Translated, polled |
| --- | --- | --- |
| 1,000 (100,000) | 0.20 ns/iter | 0.41 ns/iter |
| 1,000,000 (100) | 0.20 ns/iter | 0.40 ns/iter |
| 100,000,000 (1) | 0.20 ns/iter | 0.40 ns/iter |

Loop forms slice (#63), same benchmark and machine, with other agents'
builds possibly running: the `Jcc` rows were unchanged before and after
(0.397 to 0.406 ns/iter before, 0.401 to 0.404 after), and a nested loop
whose inner back-edge is a `JMP` (`I: dec rdi; jz X; jmp I`) costs the same
as the `Jcc` loop, against the same shape in inline asm:

| Loop length n (k runs), `JMP` back-edge | No poll (inline asm) | Translated, polled |
| --- | --- | --- |
| 1,000 (100,000) | 0.20 ns/iter | 0.40 ns/iter |
| 1,000,000 (100) | 0.20 ns/iter | 0.40 ns/iter |
| 100,000,000 (1) | 0.20 ns/iter | 0.40 ns/iter |

Self-loops and forward branches have no benchmark row: a self-loop runs
the same poll and never ends except at a stop, and a forward branch adds
no instruction.

Reading the
flag through the poll cell, rather than directly, measured no difference
(0.392 against 0.392 ns/iter at 10^6 in a standalone harness). A loop that
also makes a translated TLS load costs about 251 to 257 ns/iter (n = 1,000 to
10^6), dominated by the checked service call; that sequence still saves
the flags with `PUSHFQ`/`POPFQ` (a few ns, about 1%), and moving them into the
helper would run the same instructions, so it is unchanged.

Evidence (Windows x64, `nw-exec-probe loops 100` under the process supervisor,
test `polled_loops_of_every_admitted_form_stop_at_safepoints_repeat_100_times`,
debug and release; each round runs every case below, and every case that
says "every form" runs for each back-edge form: `jnz`, `jmp`, a
conditional self-loop and `jmp $`):

| Proof | Result |
| --- | --- |
| Counted loops (rel8/rel32, depth 0/8) return 3n for n = 1, 1,000, 1,000,000, with a `jnz` back-edge and with a `jmp` back-edge and forward `jz` exit | Exact, and each `jmp` loop equals its `jnz` twin; no slow poll taken |
| A `JMP` taken with ZF set: a back-edge (`add rax, 3; dec edi; js E; jmp L`, returns 9) and a forward `JMP` (returns 0) | Exact, so a `JMP` translated as a ZF-conditional branch fails |
| Every poll takes the slow path, then every poll takes the fast path: Windows nonvolatiles and all 16 XMM (mode 0), RDI/RSI/all XMM, RAX and CF (mode 2), the six SysV argument registers including RCX (mode 0, arguments 1 to 6). Once with `jnz` back-edges, once with `jmp` back-edges and a conditional self-loop that is not taken | Preserved on both paths; exactly 9 slow polls each. The helper deliberately clobbers every volatile register before calling Rust, so a missing restore fails deterministically |
| An entered loop (seen through an import before the loop) is cancelled, at depth 0 and 8, every form | `Cancelled`, exactly one slow poll |
| A coordinator quiesces, seals and resumes a loop with no import three times, then cancels it while sealed, every form | Exactly one slow poll per stop; `Cancelled`. Each quiesce completes within `WAIT` (30 s, enforced); the slowest observed over 100 rounds depends on load: 0.1 to 18 ms across runs (0.10 to 0.15 ms in the independent review's runs, up to 18 ms on a machine shared with other builds), including the worker thread's start |
| Cancel while running; close while parked | `Cancelled`; `Closed` |
| An import error or import panic followed by an endless loop | `MissingImport` / `ImportPanic`, one import, one slow poll (the one after the import) |
| A participant whose run returns, fails with `Limit` before entry, or names no function | It exits each time; the next quiesce and seal succeed with no session failure |
| A participant's TLS load fails (its block is made inaccessible while the guest is held at a safepoint), then the guest makes an import (a fixture write or callback request) | No request reaches the driver and nothing is written; the run returns the TLS error (`Permission`) |
| A loop in a fixture callback (`Runtime::run`) is cancelled once entered | Both frames leave: `Cancelled`, the outer frame's second import never runs, exactly two slow polls |
| Rejected forms and exact growth (1/16/128 `jnz` loops: 84/1,089/8,593 bytes at depth 0, 102/1,257/9,881 at depth 8; `jmp` loops: 83/1,073/8,465 and 101/1,241/9,753; forward `jmp`/`jnz`: 22/97/657 and 23/113/785) | `cargo test -p nw-exec --test audit` |
| Each typed refusal (`LOOP`, `LOOPE`, `LOOPNE`, `JRCXZ`, `JECXZ`; indirect near/far `CALL`/`JMP` through registers and memory, with and without REX; `CALL rel32`, including to itself; `REP`/`REPNE` string instructions with and without REX) and its code | `unpolled_control_flow_is_refused_with_a_typed_reason` |

Mutations of `audit.rs`, each applied alone, built in a separate target
directory and restored exactly (source unchanged afterwards), all caught:

| Mutation | Caught by |
| --- | --- |
| `JMP` back-edges left unpolled | Unit test, growth test, probe (`host-execution-error`: slow-poll counts) |
| Self-loops left unpolled | Unit test, growth test, probe |
| Forward rel32 off by four | Unit test; probe faults (`0xE0170001`) |
| Forward branch depth unchecked | `branches_to_same_depth_starts_...` (the `Stack` cases) |
| `JMP` translated as `JNZ` | Unit test, growth test, probe (the ZF-set `JMP` cases) |
| Import-shaped call at depth 0 typed `Indirect` instead of `Stack` | `unpolled_control_flow_is_refused_with_a_typed_reason` |
| `JRCXZ`, far `JMP`, `CALL rel32`, REX `REP` string each left untyped | `unpolled_control_flow_is_refused_with_a_typed_reason` |

## Native participant imports

In `Runtime::run_participant` every guest import call is
`Participant::call(Request { import, args, rsp })`, so the driver serves it
with `quiesce`, `seal`, `service`, `respond`/`block` and `resume`, like any
other participant's import. `Runtime::run` (the #17 fixture profile) is
unchanged: its imports are still served on the guest thread.

- **Call path.** Each translated import call is `mov r10d, site; mov r11,
  nw_exec_import_entry; call r11`, then the import poll. The site number
  indexes the plan's site table (callee and guest return address). The
  assembly stub loads the guest's stack argument slot, aligns the stack and
  calls `nw_exec_import(six argument registers, stack slot, site)`, a SysV
  function returning a `repr(C)` pair of `u64`s in RAX:RDX. The import poll
  keeps both: its slow path saves RDX with the other volatile registers and
  RAX separately. R10, like R11, is never guest visible. A fixture import
  returns RDX = 0.
- **Depth.** Imports are admitted only at guest stack depth 8
  (`audit::IMPORT_DEPTH`), where the guest's `[rsp]` is the 8 bytes it
  reserved; the stub reads it at `[rsp + audit::IMPORT_SLOT]` (136), which
  the asm takes as a `const` operand. The translation's only import guard is
  `audit::import_admitted(depth)`. A compile-time assertion requires
  `IMPORT_DEPTH == 8`, `IMPORT_SLOT == 136`, `import_admitted(8)` and
  `!import_admitted(0)`, so changing either constant or widening that
  predicate to depth 0 (where the slot would be a host return address)
  fails to build. A guard rewritten to bypass the predicate builds, and is
  caught by the audit tests instead (mutation: guard `stack == 0`).
- **Decision: the import id is the slot's rank** until #65 supplies provider
  ids, because the fixture binds every slot to one service token, so the
  slot is the only identity there is. `audit` ranks the plan's distinct
  import slots by guest address (0 to I - 1; `Plan::import_id`,
  `Runtime::import_id`); the fixture has a second slot (`GOT2`) so two ids
  are tested. Enforced by `import_slots_get_ranked_ids_and_calls_have_exact_growth`
  and the exact-request case of `imports` (mutations: wrong id, ids not
  ranked).
- **Decision: the guest frame is a one-way copy in the port's memory** until
  #66 gives guest threads canonical stacks, because in this profile the
  guest frame lives on the worker's host stack, which is not guest memory.
  `run_participant` takes the guest entry RSP, `stack`. Before each request
  the run copies the frame's visible words with `Participant::write`:
  `[stack - 16]` is the guest return address (the instruction after the
  call, a `GuestVa`) and `[stack - 8]` the seventh argument (the guest's
  `[rsp]` at the call). `Request::rsp` is `stack - 16`, so the seventh
  argument is `[rsp + 8]`, read through checked service access. A service
  write there does not reach the guest; `[rsp + 16]` (the entry's own return
  slot) is not copied. Enforced by the one-way case of `imports` (a service
  overwrites the copied seventh argument; the guest still reads its own
  value; mutation: the stub writes RAX back into the guest slot).
  #66 guest threads (`Runtime::run_entry`,
  [TLS lifecycle](TLS_LIFECYCLE.md#guest-threads-nw_execthreadguestthread-slice-6))
  keep this copy, because the native frame still cannot live in guest
  memory before #64's native placement, but its target is the thread's own
  canonical stack: `stack` is the entry RSP, so `[rsp + 16]` is the entry's
  sentinel there, and their TLS loads read `tp + displacement` through the
  participant, once per displacement and CPU epoch (then from a per-run
  cache cleared after every import and slow poll).
- **Decision: claim canonical frame bytes before entry.** `stack` must be
  8 mod 16 and its 16-byte frame must be writable in the active port epoch.
  The port resolves the frozen mapping to its process-unique backing identity
  and backing offset before any write. The claim rejects both exact aliases
  and partially overlapping canonical intervals, across runtime instances and
  coordinators. A frame crossing mappings remains unsupported. Ports without
  canonical claims reject participant execution explicitly.
- **Decision: share one canonical interval registry.** Separate memories may
  reuse guest addresses; distinct aliases of one backing may not reuse live
  frame bytes. Lookup/insertion/removal cost O(log R), total storage O(R), for
  R live frames across the process (at most 64 per runtime). A lookup compares
  at most two neighboring intervals; no temporary allocation. Tests exercise
  1, 8 and 64 live intervals, both overlap directions and exact adjacency.
  `canonical_stack` checks two runtimes, canonical aliases, separate memories,
  permission/range failures, and retry after failed entry. Existing `imports`
  checks retain the native ABI and request-frame assertions.
- **Decision: the claim is released before the participant exits**, because
  a driver that observes the exit (the participant leaves the roster) must
  be able to start the next run on that stack at once. The claim lives in
  the run's participant guard and is dropped just before `exit`; no guest
  code runs after either. Enforced by the reuse case of `imports` (20 times
  a round: quiesce until the roster is empty, then the driver's own thread
  runs on the same stack and never gets `Stack`; mutation: the claim held
  until `run_participant` returns, as before). Swapping the two drops (exit,
  then release) leaves a window of one uncontended lock, too short for the
  test to observe; the order is kept by the comment in `Guest::drop`.
- **Reply and errors.** `Reply::Return { rax, rdx }` sets the guest's RAX and
  RDX. An `Err` from `call` (cancelled, closed, failed or aborted session) or
  from the frame copy is the run's sticky error, with no value returned to
  guest code: the poll after the call leaves the frame. A sticky error from
  an earlier service (a failed TLS load) makes later imports fail before
  posting anything. `abort(sealed, error)` fails the session with `error`, and
  the run ends with `Closed`, the coordinator's answer to every parked or
  blocked participant of a failed session.
- **Waits.** A blocked import stays inside `call` on the guest thread, outside
  the roster, while other participants run; `complete` in a later epoch and
  the next `resume` return its reply to the guest.
- **Decision: a service never calls guest code itself**, because its
  `service` closure runs in a sealed epoch with every participant parked:
  `Coordinator::enter` is `Reentry` while a service runs, and a participant
  run never calls the fixture dispatcher, so a fixture callback request
  (operation 2) is forwarded as an ordinary request. Enforced by the
  callback case of `imports` (`enter` inside the service is `Reentry`; the
  guest returns the reply; one import; mutation: forwarding operation 2 to
  the fixture dispatcher). Guest code a service needs run is a
  `Reply::Callback` continuation, run by the participant's own thread in a
  CPU epoch (see [Guest callbacks](#guest-callbacks-6667)). `Runtime::run`
  keeps fixture callbacks.

Costs. Per import on the participant side: O(1) with no allocation (a
bounds-checked site-table index, a 16-byte `Participant::write` and a
`Request` on the stack), plus the coordinator's documented costs: the model
port write (O(log M + log B)), `call`, and the driver's `quiesce`, `seal`,
`respond` (O(R)) and `resume` (O(P)), which stop every participant. Audit adds
O(I log I) to rank import slots. A fixture import runs the same stub and one
extra branch on the participant check, and the safepoint poll's fast path is
unchanged.

Benchmark (`poll_benchmark`, release, same machine as above, best of five
per invocation; five invocations alternating with a build of the parent
commit plus the same benchmark, on a machine with other agents' builds
running). A loop of n imports in one run (`L: call; add rax, 1; jnz L`);
smaller n includes worker and coordinator setup:

| Import (ns per import) | n = 1,000 | n = 10,000 | n = 100,000 |
| --- | --- | --- | --- |
| Fixture (`Runtime::run`, a checked TLS read and write), before this slice | 468 to 485 | 385 to 392 | 383 to 388 |
| Fixture, this slice | 474 to 494 | 391 to 408 | 384 to 404 |

| Import (ns per import) | n = 100 | n = 1,000 | n = 10,000 |
| --- | --- | --- | --- |
| Participant round trip: post and park, driver quiesce, seal, respond, resume, guest wakes (one participant, model port); condition-variable waits only | 6,158 to 7,092 | 3,983 to 5,394 | 2,901 to 4,761 |
| Same, with waits that spin up to 256 polls before parking (this slice) | 2,463 to 3,311 | 949 to 1,257 | 829 to 871 |

Absolute numbers vary with load: a second run of the spin build on a
loaded machine measured 4,598, 4,001 and 1,255 ns at n = 100, 1,000 and
10,000. The paired table above compares builds under the same load.

The second row was measured in five invocations alternating with a build of
the commit before the spin (rows from those paired runs merged with the
earlier ones). A sweep of the spin bound (0, 256, 1,024, 2,048 and 8,192
polls; two runs each) gave 4,100 to 4,400 ns at 0 and 820 to 900 ns at
every bound from 256 up at n = 10,000, so 256 (about 3.6 us of `PAUSE`
here) is the smallest bound on the plateau and spends the least CPU when no
wakeup comes. n = 100 includes coordinator start and worker spawn.

Where the time goes, from these runs: the two sleeping cross-thread wakeups
(participant to driver and back) were about 75 to 80% of the old round trip
on this machine; the reviewer's machine measured 40 to 50% (3.6 to 3.9 us
down to 1.9 to 2.5 us with a busy spin). The remaining 0.8 to 0.9 us is the
protocol (four lock round trips: post, quiesce, seal, respond and resume)
and the model port's per-epoch work, mainly re-acquiring its leases at
`resume`. It is still a per-import phase transfer, not a host call: the
"every import stops all participants" limit below is the next cost to
remove.

The poll benchmark's loops were unchanged (0.40 ns/iter polled). The fixture
path is unchanged within noise: best 383.5 against 383.4 ns at n = 100,000
for the parent commit, and 384 to 433 ns at n = 100,000 for the parent, the
spin commit and this slice alike, alternated on a loaded machine.

Evidence (Windows x64, `nw-exec-probe imports 100` under the process
supervisor, test
`participant_imports_are_coordinator_requests_repeat_100_times`; each round
runs every case below):

| Proof | Result |
| --- | --- |
| Through each of two import slots: import id, the six argument registers (full 64-bit values), `rsp` = stack - 16; `[rsp]` and `[rsp + 8]` read through `ServiceAccess` | `ImportId(0)`/`ImportId(1)`, exact args and `rsp`; `[rsp]` = the guest return address, `[rsp + 8]` = the seventh argument |
| The reply's RAX and RDX reach the guest | The guest returns RAX + RDX exactly |
| Two participants each loop over 20 imports across many epochs (some epochs find one parked at its back-edge poll instead) | Both return; 40 requests served, each with its own `rsp`; at least 20 epochs per round |
| A blocked import: the other participant is served in at least three epochs while it waits; `complete` in a later epoch | The blocked guest returns the completed reply's RAX + RDX |
| Abort while parked in an import | Session failure is the abort's error; the run ends with `Closed` |
| Cancel and close while parked; cancel while blocked | `Cancelled`, `Closed`, `Cancelled`; no session failure |
| A fixture callback request in a participant run | An ordinary request; `enter` inside the service is `Reentry`; the guest sees the reply; one import |
| A misaligned guest stack; a stack outside the port's memory (a function with an import, and one without); a read-only stack | `Stack`; `Memory(OutOfBounds)` twice; `Memory(Permission)`: all before entry, no import counted, no request, every participant exits |
| Two concurrent runs with one stack | Exactly one is `Stack` before entry; the other posts the only request and returns the reply |
| 20 times a round: quiesce until the run's participant has left the roster, then start the next run on the same stack from the driver's thread | Never `Stack` (the claim is released before the exit) |
| Runs of two coordinators (two model address spaces) on one stack address, both requests posted before either reply | Neither is `Stack`; both requests exact; both return the reply |
| A service overwrites the copied seventh argument | The guest reads its own unchanged slot after the import (one-way copy) |
| A fixture import (`Runtime::run`) through the same stub | The guest's RAX + RDX is exactly the returned value: RDX is 0 |
| Import ids are slot ranks; exact growth (1/16/128 import calls: 90/1,065/8,345 bytes) | `import_slots_get_ranked_ids_and_calls_have_exact_growth` |

Mutations (each restored with `git checkout`): wrong `ImportId`, `rsp` off by
8, RDX not set, wrong stack-slot offset in the stub, site and stack slot
swapped, guest return address off by 6, frame not copied, import ids not
ranked, argument registers swapped, a failed import not recorded as sticky,
and the sticky check before posting removed (caught by the `loops`
deadline). Review fixes added: import depth 0 and a stub slot offset
without the return address (both fail to build: the compile-time
assertion), `import_admitted` widened to depth 0 (fails to build), the
audit guard rewritten to `stack == 0` (three audit tests fail), no pre-entry stack write, no stack claim, fixture RDX = RAX,
the stub writing RAX back into the guest's slot (one-way copy), operation 2
forwarded to the fixture dispatcher in a participant run (callbacks), a
wait that skips the generation re-check after spinning, and a notify that
does not bump the generation (both lose wakeups: caught by the `imports`,
`loops` and coordinator test deadlines), the stack claim held until
`run_participant` returns (the reuse case gets `Stack`) and the claim keyed
by the stack alone (the two-space case gets `Stack`). 24 caught. One
survivor is a narrow race, not an equivalent: releasing the claim just
after the exit instead of just before (see the claim decision above). Two
survivors are
equivalent: turning a terminal `call` error into a zero reply still ends
the run with the same error, because every terminal path sets the stop
flag and the poll after the call reports it before any guest instruction
runs; and ignoring a failed frame copy at an import, which the pre-entry
check now rules out (the frozen space cannot unmap the stack, and a closed
or cancelled session also fails the `call` that follows).

## Guest callbacks (#66/#67)

A service that needs guest code run (the first one: thread-key destructors
at thread exit) answers with a continuation instead of calling it. Signatures
are in `crates/nw-exec/src/coordinator.rs`.

| Rust | Contract |
| --- | --- |
| `Reply::Callback { entry: GuestVa, args: [u64; 6] }` | The participant calls the translated guest function `entry` with `args` in RDI..R9 on its own thread, below its current frames, in a CPU epoch. Its imports are ordinary calls through the coordinator; it parks at polls like any guest code |
| `Call::{Import(Request), Returned { rax }, Exiting { value }}` | What a parked participant posted. `Returned` is a callback's result; `Exiting` a run's end that asked for exit calls |
| `Quiesced::calls`, `Sealed::calls` | Every posted call. `requests()` yields the imports only: enough only for a driver that never answers `Callback` nor arms `call_at_exit` (directly or through a service). A driver of the `Dispatcher` must answer every call with `Dispatcher::answer` (its only entry; `serve` is crate-private), because key destructors make `Returned` and `Exiting` calls that `requests()` does not show and `resume` refuses while one is unanswered |
| `Participant::returned(rax) -> Result<Reply, Error>` | Posts a callback's result; the answer continues the sequence: `Return` to the pending import, another `Callback`, or `Exit` |
| `Participant::exiting(value) -> Result<Option<Reply>, Error>` | After the entry returns: `Ok(None)` unless armed; else posts `Exiting` and returns the answer (`Callback` or `Exit`) |
| `Coordinator::call_at_exit(&Sealed, ParticipantId)` | Arms `Exiting` for that participant's run (O(1), idempotent); `OutOfOrder` outside a sealed epoch or for a slot that is not parked, blocked or reserved |
| `MAX_CALLBACK_DEPTH` (8), `Error::CallbackDepth` | `respond` or `complete` with a `Callback` beyond 8 nested callbacks is refused in the driver's epoch; the participant stays parked and can be answered otherwise |

The native runtime follows a callback in `follow`: it looks the entry up in
the run's callbacks (`MissingFunction` if it was not translated), calls it
with the run's poll cell, then posts `returned`. A sticky error (cancel,
close, a fault, an `Exit`) set during the callback ends the run with it, so
cancel or close during a callback ends cleanly. The frame copy is per run:
a callback's imports overwrite it (limit below).

- **Decision: callbacks are replies run by the participant, not calls made
  by a service** — because the service runs with every participant parked
  and the guest code must run on the calling thread's stack and TLS, with
  its own imports and polls. Proved by
  `callbacks_nest_to_the_bound_and_each_result_continues_the_sequence` and
  the native `callbacks` probe (destructor imports, polled loop, cancel).
- **Decision: a typed `Call` enum instead of new `Request` fields** —
  because callback results and exits are not imports; `requests()`
  filtering imports keeps drivers that make no callbacks unchanged.
- **Decision: `Dispatcher::answer` is the only dispatcher entry (`serve`
  is `pub(crate)`)** — because the dispatcher answers with callbacks and
  arms exit calls for key destructors, so a driver that served
  `requests()` alone would leave `Returned`/`Exiting` unanswered and
  never resume (a review reproduced the hang). Enforced by the compiler:
  the probe and every test driver go through `answer`.
- **Decision: depth bound 8, checked at `respond`/`complete`** — because
  the design note bounds nesting at 8, and checking where the driver
  answers lets it refuse in the same epoch instead of failing the guest
  later. Depth is per slot, O(1). Proved by
  `callbacks_nest_to_the_bound_and_each_result_continues_the_sequence`
  (8 nested, the 9th `CallbackDepth`, result 108) and the probe's
  `depth=8+refused`.
- **Decision: exit calls are opt-in (`call_at_exit`)** — because most
  threads have no exit work and their runs must end without an extra
  epoch. At exit level only `Callback` or `Exit` answers (`Return` is
  `OutOfOrder`). Proved by
  `exit_calls_are_opt_in_and_answered_only_by_callbacks_or_exit`.
- **Decision: a blocked wait may complete with a `Callback`** — because a
  wait's result is any reply. Proved by
  `a_blocked_wait_can_complete_with_a_callback`.

Costs. Per callback: O(1) coordinator work (depth, bits), one CPU epoch to
run it and one sealed epoch to answer its result, plus an O(log C) entry
lookup (C translated callbacks). Memory: 1 byte per slot for depth and two
64-bit masks.
An armed exit (`call_at_exit`) adds one sealed epoch for `Exiting`; a
thread that ever set a destructor key therefore ends through at least one
sealed epoch plus two per destructor (STARTUP_SERVICES.md, costs).

Evidence: `tests/coordinator.rs` (the tests above, and
`a_reused_slot_starts_without_callback_depth_or_exit_call`: a slot whose
participant ended by `Exit` eight callbacks deep, then one that ended
after its exit call, nests eight again and returns normally) and
`nw-exec-probe callbacks` through
`key_destructors_run_as_callbacks_on_exiting_threads_repeat_100_times`
(100 rounds, debug and release). Slowest quiescence during a polled
destructor loop: 36 to 130 us on one machine.

Limits: a callback's RDX and floating-point results are not kept; a
callback's imports overwrite the run's frame copy, so a service needing the
pending import's stack words reads them when first served; callbacks run on
the host stack below the participant's frames (guest-stack nesting waits
for #64); every thread that ever set a destructor key pays the exit
epochs above, even when its destructors do nothing.

## Next slices

1. iced-x86 decoder adapter and admitted-instruction classification (separate
   PR, in progress).
2. Native safepoint polls: done for every admitted back-edge form (`Jcc`,
   `JMP`, self-loops; above). Counter branches, indirect transfers, direct
   calls and `REP` strings are refused with typed reasons; indirect
   transfers wait for the derived-code dispatch table, calls for a callee
   entry poll and frame model. Recorded design for that step: poll at every
   translated function entry, and in the dispatch table before every
   indirect target, so recursion and indirect cycles each pass a poll. A
   callee cannot find the poll cell at a fixed offset from its own entry
   RSP (the caller's frame sits between), so this needs a new cell
   convention: a pinned register reserved from guest code, or a per-thread
   TLS cell the helpers already reach.
3. Replace the model with #64's provider: native alias A write / B read and
   CPU -> real GPU -> CPU exact-byte and version tests. Model tests cannot close
   this gate. Phase drains use the scheduler's `poll`, not `finish`.
4. #66 entry/stack/TLS contexts and #67 typed services on `Request`,
   `Reply`, `block`/`complete` and `check`. Native participant imports are
   done (above): a participant run's imports are typed requests, so #67's
   services can be driven against native guest code. #66 guest threads run
   as participants on canonical stacks and TLS blocks (the frame copy now
   targets the thread's stack). Guest callbacks are `Reply::Callback`
   continuations (above). Next on this path: native stack placement (#64,
   removing the frame copy) and linker import ids from #65.

Known limits of this slice, to resolve in those slices:

- The frozen space blocks `Memory::map` for the whole session, so thread
  stacks, TLS blocks and heap cannot be mapped after start. Decision: a
  bounded thread-slot pool mapped before freezing is the first gate (#66's
  `ThreadPool`) — because it needs no new `nw-memory` API and its 64 slots
  match the participant limit. A quiesce, unfreeze, edit and refreeze
  transition is #64's later extension for heap/VM growth; it must require a
  `Sealed` epoch and reject every capability of the old space as stale.
  Implemented by #66's `ThreadPool` (#70), which maps every slot before the
  freeze; this coordinator's `prepare` freezes with a `MappingSnapshot`.
- A blocked participant waits on the coordinator's condition variable. The
  driver must learn of the guest event itself and call `complete`; there is
  no kernel wait or per-wait cancel handle yet (#67's `nw-kernel` waits).
  Cancellation, close and failure still wake every blocked participant.
- A wait cannot be completed in the epoch that blocked it (answer with
  `respond` instead), and `complete` cannot re-block. Results are copied
  before `complete`, so a destination that became invalid is the service's
  guest error code, not a coordinator one.
- `Reply` has no floating-point arguments or returns, and a callback's RDX
  is not kept. Per-participant CPU time is not recorded.
- `check` does not see contention; a copy failure after a landed write is
  terminal instead (see the model port).
- Native polls: one participant serves one run (a service's guest code runs
  as `Reply::Callback` on that run's thread; `enter` inside a service is
  `Reentry`); a guest thread that makes several runs needs several
  participants for now.
  A TLS helper failure leaves its frame at the next import poll, back-edge
  or return, not at once; services after it have no effect. The benchmark
  covers one machine and two loop shapes (`jnz` and `jmp` back-edges).
- Loop forms: the typed refusals cover the common encodings only; other
  encodings of the same forms are `UnsupportedInstruction`. The quiesce
  bound is the coordinator's timeout, with observed latencies reported, not
  a worst-case latency proof under arbitrary host scheduling.
- Native participant imports: only one stack argument exists (admitted code
  calls imports at stack depth 8). No floating-point arguments or returns.
  The frame copy and slot-rank ids are decisions above, each with its
  replacement. The benchmark measures the model port on one
  machine.
- Coordinator wakeups are targeted (see "Targeted wakeups"), but every
  coordinator operation still takes the one session lock, and every import
  still stops every participant (next item), so 64 importing participants
  serialize on that lock.
- Every import stops all participants, O(P + B) per call. Decision: no fast
  path in this profile, clock reads included — because one stop rule keeps
  every service ordered against guest memory, and no measurement yet shows
  the stop cost matters. A later fast path is a #63 change for services
  declared memory-free, taken only when a benchmark shows the need; it lends
  no memory, so #64's port is unaffected. Implemented: `Participant::call`
  always parks and posts a request
  (`import_is_a_phase_transfer_with_a_blocking_wait_outside_access`,
  `a_pending_import_closes_admission_before_quiescence`).

## Decisions at the #64 boundary

- **Port shape.** Decision: the `MemoryPort` trait, identities and phase
  errors above are the interface, and #64's native port implements it in
  `nw-exec` as an adapter over `nw-memory` APIs — because the trait lives in
  `nw-exec`, which depends on `nw-memory`, so an implementation in
  `nw-memory` would create a dependency cycle; `ModelPort` already sits
  there. #64 owns the `nw-memory` primitives the adapter calls (placement
  planner, native views, sealing). Implemented: `MemoryPort` in
  `crates/nw-exec/src/coordinator.rs`, with `ModelPort` beside it
  (`port_rejects_out_of_order_stale_and_duplicate_operations`).
- **Address mode.** Decision: CheckedTranslated first; ExactNative only
  after #64's representability planner proves identity placement — because
  CheckedTranslated works for every layout, and a failed proof must never
  widen guest access. #64's planner must report a proof or a reason, never
  a host bias. Implemented: `Coordinator::start` rejects ExactNative on a
  model port with `UnsupportedProfile`
  (`model_port_is_never_native_and_logs_the_full_cycle`).
- **Phase ownership.** Decision: a single driver owns every phase change,
  and imports are parked requests — because it gives one total order of
  epochs for sealing and no reentrant host call holds guest memory.
  Implemented: `quiesce`/`seal`/`resume` take the driver's capabilities and
  `resume` refuses unanswered requests
  (`import_is_a_phase_transfer_with_a_blocking_wait_outside_access`,
  `every_participant_acknowledges_and_a_late_writer_is_sealed`).
- **Busy and terminal failures.** Decision: Busy on resume hands the seal
  back; a quiescence timeout and a lost participant are terminal and retain
  ownership — because a participant that did not stop may still write, so
  releasing its backings could publish torn bytes. #64's port must keep
  ownership on these paths until `Memory::shutdown`. Implemented:
  `begin_is_all_or_nothing_and_resume_busy_keeps_the_seal`,
  `resume_busy_keeps_the_seal_for_a_later_attempt`,
  `unacknowledged_helper_times_out_and_closes_the_session`,
  `lost_participant_is_not_an_acknowledgment`.
- **Code pins.** Decision: writable aliases of pinned code block epoch start
  until the frames retire — because a guest write to live translated code
  is self-modifying code, which stays rejected. #64's `begin` must return
  `Memory(Busy)` for a writable alias of a pinned backing. Implemented:
  `code_pins_block_epochs_and_writers_of_their_backing_until_released`.
- **Import request and reply.** Decision: `Request { import, args, rsp }`
  and `Reply::Return { rax, rdx }` are the import interface, and stack
  arguments are read through checked service access — because the SysV
  psABI puts the seventh and later integer arguments at `[rsp + 8]`, so
  carrying `rsp` avoids copying an unbounded argument block. Spawn, callback
  and floating-point values are added as new `Reply`/`Request` fields, not
  new paths. Implemented: `Request`/`Reply` in `coordinator.rs`
  (`import_id_and_rsp_reach_the_service_and_stack_arguments_are_checked`,
  `a_guest_error_is_a_return_value_and_a_host_failure_aborts`).
- **`MemoryPort::check`.** Decision: #64's port implements `check` with the
  same resolver as its copies, copying nothing — because a multi-output
  service must validate every destination before writing any. `check` does
  not see contention, so a copy that fails after a landed write is terminal.
  Implemented: `MemoryPort::check`, `ServiceAccess::check`
  (`check_matches_the_copy_rules_of_each_phase_without_copying`,
  `check_makes_multi_output_services_all_or_nothing`,
  `a_copy_that_fails_after_a_write_ends_the_session`).
- **Wait rejoin.** Decision: driver-side `complete`, rejoining at the next
  `resume`, replaces the design note's `admit_wait` — because a participant
  never readmits itself, so rejoining cannot bypass quiescence. Implemented:
  `Coordinator::block`/`complete`
  (`a_completed_wait_rejoins_only_at_resume_and_close_wakes_it`,
  `a_blocked_wait_lets_others_run_and_completes_after_a_later_epoch`).
