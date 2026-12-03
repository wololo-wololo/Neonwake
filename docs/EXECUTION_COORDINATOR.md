# CPU execution coordinator and #64 memory-port contract (#63)

Decision record and first implementation, 2 December 2026. This is the
execution side of the [#63/#64 ownership proposal](https://github.com/wololo-wololo/Neonwake/issues/64#issuecomment-7359612985).
It extends the [fixture execution boundary](EXECUTION_BOUNDARY.md) and the
[memory contract](MEMORY_CONTRACT.md). It does not replace the #17 fixture
executor, which keeps its tests and profile.

What it proves: coordinator behavior (roster, safepoints, quiescence, import
phase transfers, capability ordering and terminal failures) over a model port
built on real `nw-memory` ownership, and a native Windows x64 guest loop with
no import that stops at an inserted safepoint poll (see
[Native safepoint polls](#native-safepoint-polls)). What it does not prove:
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
indirect transfers, which stay rejected:

| Stop point | Mechanism |
| --- | --- |
| Backward branches (implemented for one form) | An inserted safepoint poll before the branch: a flag-free inline test of the run's stop flag, then `Participant::safepoint` only when a stop is requested |
| Indirect transfers (call/jmp through register or memory, RET to a non-local target) | Dispatch through the validated derived-code table, which polls first |
| Import calls | `Participant::call`: the participant parks with its request; a waiting import leaves the roster as blocked (see Phases). Native fixture imports are still host calls and are followed by a poll |
| Callback entry | Admission check (`Coordinator::enter`); rejected while a service runs |

Every admitted backward branch is polled, and code between polls is
straight-line forward code in a bounded function extent, so every admitted
path reaches a stop point, an import or its return in bounded work. Indirect
transfers, unconditional back-edges and other loop forms stay rejected.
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
| `Participant::call(Request) -> Result<Reply, Error>` | `Ok(Reply::Return { rax, rdx })` is the guest-visible answer. Guest error codes are ordinary return values chosen by the service; no host `Error` reaches the guest. `Err` is terminal (cancelled, closed or failed session) |
| `Coordinator::respond(&mut Sealed, ParticipantId, Reply)` | Answers a request in this sealed epoch |
| `Coordinator::block(&mut Sealed, ParticipantId) -> WaitToken` | Answers a request with a wait; at `resume` the participant becomes blocked |
| `Coordinator::complete(&mut Sealed, WaitToken, Reply) -> Result<(), (WaitToken, Error)>` | Delivers the reply of a blocked wait in a later sealed epoch; the participant rejoins at the next `resume` |
| `Coordinator::abort(Sealed, Error) -> Result<(), (Sealed, Error)>` | The terminal path for a host failure found while serving: consumes the seal, fails the session with that error and wakes parked and blocked participants with `Closed`; the port keeps its ownership (quarantine) |

Each request is answered exactly once, by `respond` or `block`. `Reply` has
no spawn or callback variant yet; those and floating-point arguments and
returns are future fields. `block` returns the token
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
no deadline). A parked or blocked participant's wait ends on readmission,
cancellation, close, failure or coordinator drop. No lock is held while a
service closure runs or while a participant waits. A panic while the coordinator lock is held
(a port bug) poisons it; the next locker, at the latest the coordinator's
drop, ends the session with `Host` and wakes every waiter. Guest memory access in the model is serialized by the
coordinator mutex; the native provider does not route guest accesses through
it.

## Native safepoint polls

The #17 translator (`audit.rs`) admits one loop form: a backward conditional
branch (`Jcc rel8` or `Jcc rel32`, any of the 16 conditions) whose target is an
earlier instruction start of the same function at the same guest stack depth.
`DEC` of a volatile register (EAX, ECX, EDX, ESI, EDI, 32 or 64 bit) is
admitted so a loop can count. Rejected as before: forward branches, a branch to
itself or before the function, unconditional `JMP` back-edges, `LOOP`/`JRCXZ`,
indirect branches and `DEC` of RSP or a nonvolatile register. A target that is
not an instruction start is `Range`; one at another stack depth is `Stack`.

Before each admitted branch, and after each import call, the translation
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
   changes only R11 and the flags, both dead after a SysV call; RAX, the
   result, is kept.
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

The only change to `coordinator.rs` is the crate-internal `Safepoint` trait
(`stop_flag`, `safepoint`, `exit`) and its implementation for `Participant`,
so the Windows runtime can hold any participant without being generic.

Costs: a poll's fast path is O(1); the slow path is O(1) plus the
coordinator's `safepoint` (which parks while stopped). Translation stays O(B)
for B input bytes: an instruction-start index of two bytes per input byte
gives each branch target in O(1). A back-edge expands to a fixed 65 bytes at
stack depth 0 (75 at depth 8, which aligns the stack around the call) and an
import call to 59 bytes (13 before polls), within the existing 32 KiB
per-function translation cap (the cap check keeps a 128-byte margin).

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

Reading the
flag through the poll cell, rather than directly, measured no difference
(0.392 against 0.392 ns/iter at 10^6 in a standalone harness). A loop that
also makes a translated TLS load costs about 251 to 257 ns/iter (n = 1,000 to
10^6), dominated by the checked service call; that sequence still saves
the flags with `PUSHFQ`/`POPFQ` (a few ns, about 1%), and moving them into the
helper would run the same instructions, so it is unchanged.

Evidence (Windows x64, `nw-exec-probe loops 100` under the process supervisor,
test `polled_loops_stop_at_safepoints_without_imports_repeat_100_times`; each
round runs every case below):

| Proof | Result |
| --- | --- |
| Counted loops (rel8/rel32, depth 0/8) return 3n for n = 1, 1,000, 1,000,000 | Exact; no slow poll taken |
| Every poll takes the slow path, then every poll takes the fast path: Windows nonvolatiles and all 16 XMM (mode 0), RDI/RSI/all XMM, RAX and CF (mode 2), the six SysV argument registers including RCX (mode 0, arguments 1 to 6) | Preserved on both paths; exactly 9 slow polls. The helper deliberately clobbers every volatile register before calling Rust, so a missing restore fails deterministically |
| An entered loop (seen through an import before the loop) is cancelled, at depth 0 and 8 | `Cancelled`, exactly one slow poll |
| A coordinator quiesces, seals and resumes a loop with no import three times, then cancels it while sealed | Exactly one slow poll per stop; `Cancelled` |
| Cancel while running; close while parked | `Cancelled`; `Closed` |
| An import error or import panic followed by an endless loop | `MissingImport` / `ImportPanic`, one import, one slow poll (the one after the import) |
| A participant whose run returns, fails with `Limit` before entry, or names no function | It exits each time; the next quiesce and seal succeed with no session failure |
| A TLS load fails (its block is made inaccessible while the guest is held at a safepoint), then the guest requests a write, or a callback that would write | No effect (the callback never runs); the run returns the TLS error (`Permission`) |
| A loop in a callback is parked, then cancelled | Both frames leave: `Cancelled`, the outer frame's second import never runs, exactly two slow polls |
| Rejected forms and exact growth (1/16/128 loops: 84/1,089/8,593 bytes at depth 0, 102/1,257/9,881 at depth 8) | `cargo test -p nw-exec --test audit` |

## Next slices

1. iced-x86 decoder adapter and admitted-instruction classification (separate
   PR, in progress).
2. Native safepoint polls: done for one backward-branch form (above). Other
   loop forms and indirect transfers wait for the decoder adapter and the
   derived-code dispatch table.
3. Replace the model with #64's provider: native alias A write / B read and
   CPU -> real GPU -> CPU exact-byte and version tests. Model tests cannot close
   this gate. Phase drains use the scheduler's `poll`, not `finish`.
4. #66 entry/stack/TLS contexts and #67 typed services on `Request`,
   `Reply`, `block`/`complete` and `check`.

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
- `Reply` has no spawn or callback variant and no floating-point arguments
  or returns. Thread creation still needs admission of a
  new participant from a service (#66), and per-participant CPU time is not
  recorded.
- `check` does not see contention; a copy failure after a landed write is
  terminal instead (see the model port).
- Native polls: one participant serves one run (its callbacks included); a
  guest thread that makes several runs needs several participants for now.
  A TLS helper failure leaves its frame at the next import poll, back-edge
  or return, not at once; services after it have no effect. The benchmark
  covers one machine and one loop shape.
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
