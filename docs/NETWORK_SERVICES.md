# Offline network services (#138)

This adds the first qualified offline network family to the service catalog and
dispatcher (`nw_exec::services::network`). It answers as a console with no
network connection and no signed-in online account. Research, sources and
deferred scopes are in [the plan](NETWORK_SERVICES_PLAN.md). All tests are
authored, with synthetic keys.

This family does **not** show that the target title accepts the offline path.
That is L2/L4 launch evidence.

## Rules

- No host socket is opened, and no host network state is read.
- No account, online id, token, authorization code or record is produced. Every
  identity output is left untouched.
- No network operation reports success:
  - Connection state is *disconnected*.
  - Account state is *signed out*.
  - Every identity, reachability or authorization request finishes with the
    signed-out result.
- Results are the console libraries' 32-bit codes (0, a positive id, or a
  negative `0x8xxxxxxx` code), sign-extended into RAX. They are not negated
  errno values. Arguments are declared as plain integers, so each provider
  checks its own null pointers in the console's order.
- A sub-path whose offline result is not verified ends the session with
  `UnsupportedProfile` (first-stop refusal); no code is guessed for it.
- A non-null guest pointer that the provider must read or write and that cannot
  be accessed ends the session with the memory error, as a native dereference
  would. Outputs are written last, so a fault never registers or creates
  anything.
- No call blocks, waits for time, allocates or holds a wait token. State lives
  in fixed tables owned by the dispatcher.

## Services

`Service::NETWORK` lists 24 abstract services, kept apart from `Service::ALL`
so tables indexed by the core services stay unchanged. The manifest selects them
by name like any other service (`Service::each()` covers both lists). Binding a
console identity to one is the private manifest's decision.

| Family | Services | Shared state |
| --- | --- | --- |
| Connection state | `NetStateGet` | none |
| | `NetInfoGet` | none |
| Connection callbacks | `NetCallbackRegister`, `NetCallbackUnregister`, `NetCallbackCheck` | 8 slots |
| Account state | `NpStateGet` | none |
| Account-state callbacks | `NpStateCallbackRegister`, `NpStateCallbackUnregister`, `NpCallbackCheck` | 8 slots |
| Account country | `NpAccountCountryGet` | the local profile (read only) |
| | `NpOnlineIdGet` | none |
| | `NpAccountIdGet` | none |
| Identity requests | `NpRequestCreate`, `NpRequestDelete`, `NpRequestPoll`, `NpRequestAbort`, `NpReachabilityCheck`, `NpAccountAgeGet` | 32 requests |
| Authorization requests | `NpAuthRequestCreate`, `NpAuthCodeGet`, `NpAuthIdTokenGet`, `NpAuthRequestPoll`, `NpAuthRequestAbort`, `NpAuthRequestDelete` | 16 requests |

As with the existing families, a family that shares a table must be bound
whole, in one module/library/version scope (`Ownership` otherwise). Each query
without shared state is its own single-service family. The completeness mask
covers 256 bits (`Mask([u128; 2])`), and a compile-time assertion keeps the service count
within it.

## Behaviour

Codes are written as the console's unsigned hexadecimal values.

**Connection state**

- `NetStateGet(state)`
  - Null: `0x80412107`.
  - Otherwise writes the 4-byte state 0 (disconnected) and returns 0.
- `NetInfoGet(code, info)`
  - Null info: `0x80412107`.
  - A code outside 1 to 21: `0x80412106`.
  - Codes 1 to 4 (device, hardware address, MTU, link): refused with
    `UnsupportedProfile`. A real console may answer them offline, and no
    verified value exists.
  - Every other code: `0x80412108` (not connected). Nothing is written.
- No library initialization is required (a design choice consistent with the
  sources); an initialization call has no service here.

**Connection callbacks**

- `NetCallbackRegister(function, argument, id)`
  - Null function or id: `0x80412107`.
  - Otherwise writes the lowest free zero-based slot to `id` and returns 0.
    The registration owes one *disconnected* event (1).
  - With all 8 slots taken: `0x80412103`.
- `NetCallbackUnregister(id)`
  - An id outside 0 to 7: `0x80412105`.
  - An empty slot: `0x80412104`.
  - Otherwise frees the slot and drops its owed event.
- `NetCallbackCheck()` delivers each owed event once, as a guest callback
  `function(1, argument)` on the calling thread, lowest slot first, and then
  returns 0. Later checks deliver nothing, because the state never changes
  offline. See [callback delivery](#callback-delivery) and the
  [acceptance plan](NETWORK_ACCEPTANCE_PLAN.md) for the sources.

**Account state**

- `NpStateGet(user, state)`
  - Null state, or user `-1`: `0x80550003`.
  - Otherwise writes the 4-byte state 1 (signed out) and returns 0.
- `NpOnlineIdGet(user, out)` and `NpAccountIdGet(user, out)`
  - User `-1` or null out: `0x80550003`.
  - Otherwise `0x80550006` (signed out). The output is never written.
- These getters do not check that the user exists. Every user id other than
  `-1` is treated as a local, signed-out user.

**Account-state callbacks and country**

- `NpStateCallbackRegister(function, user data)`
  - Null function: `0x80550003`.
  - A function already in any slot: `0x80550008`, checked before fullness.
  - With all 8 slots taken: `0x8055001D`.
  - Otherwise returns the id `slot + 1` (lowest free slot). The registration
    owes one *signed out* delivery.
- `NpStateCallbackUnregister(id)`
  - An id outside 1 to 8: `0x80550015`. One source answers `0x80550003`;
    this follows the library-binary reading.
  - An empty slot: `0x80550009`.
  - Otherwise frees the slot and drops its owed delivery.
- `NpCallbackCheck()` delivers each owed registration once, as
  `function(user, 1, user data)` on the calling thread, then returns 0. The
  user is the console's initial user: the first user of the session's local
  profile, whether or not the guest initialized its user service. If a
  delivery is owed and the profile has no user, the session ends with
  `UnsupportedProfile` before any callback runs. No truthful user id exists.
  The reachability and premium callbacks of the same library are not bound,
  so this check owes them nothing.
- `NpAccountCountryGet(user, country)`
  - Null country, or user `-1`: `0x80550003`.
  - A user of the local profile: `0x80550006` (signed out).
  - Any other id: `0x80550007` (user not found).
  - The output is never written. Registered users who are not logged in are
    not modelled: only the profile's users are known.

### Callback delivery

A check uses the coordinator's guest callbacks (`Reply::Callback`, then
`Call::Returned`), the same protocol as thread-key destructors and
process-exit handlers. The executor checks each entry against admitted code
when it runs it.

- A check delivers the registrations that were owed when it began, one
  callback per epoch.
- Each delivery is consumed before the guest runs. A re-entrant call never
  sees it twice, and a fault or cancellation inside the callback does not
  deliver it again.
- A slot unregistered during the check is skipped.
- A registration made during the check waits for the next check.
- The callback's own RAX is ignored.
- Several threads may check at once. Each owed event is delivered exactly
  once in total, on the thread whose check took it.
- While a check delivers on a thread, it is that thread's innermost callback
  sequence. These calls on that thread end the session with
  `UnsupportedProfile`, because their console behaviour there is unverified:
  - another check of either library;
  - a thread exit;
  - an explicit process-exit finalization.

  Other calls inside a callback are ordinary calls.
- Nesting is bounded by the coordinator's callback depth.

**Requests**

Both request tables follow one model. The identity codes are listed first, then
the authorization codes.

| Event | Result |
| --- | --- |
| Create with a null parameter | `0x80550003` / `0x80550301` |
| Create with a size word other than `0x18` | `0x80550011` / `0x80550302` |
| Create with a full table | `0x80550013` / `0x80550305` |
| Create | Returns base + slot: base `0x20000001` (32 live) / `0x10000001` (16 live), lowest free slot reused |
| First data call | Completes the request at once with `0x80550006` and returns 0 |
| Data call on a used request | Invalid argument |
| Data call on an aborted request | `0x80550012` / `0x80550304` |
| Unknown id | `0x80550014` / `0x80550306` |
| Poll of a used request | Returns 0 (finished) and writes the 4-byte result |
| Poll of an unused or aborted request | `0x80550015` / `0x80550307`; a poll never answers 1 (running) |
| Abort | Marks an unused request aborted; a used one keeps its result |
| Delete | Frees the slot |

Per-call checks, in order:

- `NpReachabilityCheck(request, user)`: user `-1` or request 0 is an invalid
  argument.
- `NpAccountAgeGet(request, user, age)`: user `-1` or null age is an invalid
  argument; age is never written.
- Poll: a null result is an invalid argument.
- `NpAuthCodeGet(request, param, code, issuer)` and
  `NpAuthIdTokenGet(request, param, token)`:
  1. A null param, or a null code or token output, is `0x80550301`. The
     issuer pointer is neither checked nor written (one source decides this).
  2. The size word must be `0x20` or `0x28` respectively, else `0x80550302`.
  3. A user id of `-1`, any null client id, secret or scope pointer, or a
     request id of 0 or below is `0x80550301`.
  4. Then the request rules apply. No code, issuer or token byte is written.
- Authorization abort, delete and poll refuse request ids of 0 or below with
  `0x80550301`. The identity family looks such ids up and answers not found.

**Choices where sources disagree** (recorded privately with their sources):

- request ids, table sizes and abort propagation come from one source each;
- the out-of-range checks for the identity family come from one source;
- signed-out outputs are left untouched rather than zeroed (neither choice
  fabricates data);
- `NpAuthCodeGet` does not null-check or write `issuer` (one source decides this);
- the connection callback slot count comes from one source;
- **initial connection event**: two emulators that model delivery give a
  registration the current state once (one per registration, one once
  globally); two stubs never deliver. Delivery once per registration follows
  the first and the account library's binary-read rule. It differs from the
  global variant only for a registration made after an earlier check;
- the account-state unregister range code follows the library-binary reading
  over one emulator's code;
- the account-country *user not found* code rests on one source's console
  measurement; the *signed out* answer for known users is emulator consensus;
- the account callbacks' user argument is the initial user, from the
  library-binary reading only;
- a check on any thread delivers every owed registration, including ones
  made on other threads; no source scopes delivery to the registering
  thread;
- **asynchronous deferral**: a data call on a request returns 0 and the poll
  reports `0x80550006`. One source derives this for reachability and the
  authorization calls; for the account-age query, two other sources answer
  `0x80550006` from the data call directly. This is the choice a guest is most
  likely to observe;
- user `-1` is an invalid argument (`0x80550003`). In the one source that has
  it, that check depends on the SDK version, and an older SDK answers the
  online-id query with `0x80550007` instead;
- an account-age request id of 0 or below is looked up and answers not found.
  One source rejects it with `0x80550003` first.

## Local loopback and sockets

No socket or resolver service exists in this family. FreeBSD provides a
loopback interface by default (whether the console exposes it to applications
is unverified), and FreeBSD semantics describe every socket call, but a
truthful model needs a descriptor table shared with files, blocking datagram
receive and `select`. Imports of those calls therefore stay unbound and fail the
strict link. Nothing falls back to host sockets. Loopback is unsupported, not
emulated. The [acceptance plan](NETWORK_ACCEPTANCE_PLAN.md#5-local-loopback)
records the reasons and what would change that.

## Costs

Every call is O(1) apart from one scan of a fixed table: at most 32 identity
slots, 16 authorization slots or 8 callback slots (plus up to two 8-slot scans on
account-state callback registration, and the bounded local-user list scan of up to 4
slots on `NpAccountCountryGet`). Each call makes at most two
guest reads (an 8-byte size word and a record of at most 40 bytes) and one
4-byte guest write, and no heap allocation. The tables are part of the
`Dispatcher` value: two request arrays of at most 32 slots, two 8-slot
registration arrays and one in-progress check per participant slot (64),
all fixed-size and created without allocation. Catalog validation keeps its
existing bounds: compile-time `COMPLETE` construction is O(|ALL| + |NETWORK| +
|SAVE_DATA| + |SUPPORT|) across a 170-service enum, runtime `complete(f)` is O(1),
`Catalog::new` groups sorted providers in O(P log P), and `Service::from_name` costs
O(170) bounded comparisons.
A check scans at most 8 slots per delivered callback, so it costs
O(8 * (owed + 1)) and one epoch per callback plus one.

There is no guest-sized input. Table sizes are fixed caps checked before every
insertion, so there is no growth curve to measure. The tests count the
answer-in-one-epoch behaviour instead.

## Validation

Authored tests in `services/network_tests.rs` run real participant threads over
the model-port coordinator.

- **Failure:** every argument check and table limit for the 24 network services
  (20 in `network_tests.rs` plus the 4 callback/country services in
  `network_callback_tests.rs`), in the documented order. Unverified info codes end the session. Faulting
  outputs, parameters and polled results end the session and leave no
  registration or request behind.
- **Timeout:** every service answers in the epoch it is called in, and no
  epoch leaves waits, reads or ready work behind. The epoch count equals the
  call count. Two identical rounds an hour of guest time apart give identical
  results, and polls never answer *running*.
- **Cancellation:** cancelling with live registrations and requests holds no
  wait tokens, and every service then answers `Cancelled`. Cancelling while four
  threads register and unregister in a loop ends them all without a hang, with
  the table still within its cap.
- **Concurrency:** twelve threads register at once. Exactly eight distinct
  slots are taken and four calls answer `0x80412103`.
- **Catalog:** whole families and single queries bind; partial or split
  families refuse; the manifest selects the services by name.
- **Callbacks** (`services/network_callback_tests.rs`):
  - exact callback arguments, each owed event delivered once, lowest slot
    first, and one epoch per callback;
  - unregister before and during a check, and registration during a check;
  - nested checks, thread exit and process-exit finalization inside a
    callback refused;
  - a faulting callback ends the session, and its event stays consumed;
  - an owed account delivery without a local user is refused before any
    callback runs;
  - concurrent checks on six threads deliver each event exactly once;
  - cancellation inside a callback ends the check without a hang or a wait
    token;
  - every account-state argument check and limit, and account country for
    known and unknown users, with the output never written;
  - a high-bit user id is one user for delivery and country, and a
    registration on another thread during a check waits for the next check.
- **Machine sessions** (`tests/machine_services/network_callbacks.rs`, model
  and native backends): authored guest code registers, checks and receives
  both callback kinds with the console values; a check inside a process-exit
  handler or a thread-key destructor returns into it; process-exit
  finalization or thread exit inside a network callback is refused before any
  handler or destructor runs.

See the pull request for compiled mutations, 100-repetition threaded runs and
the private before/after aggregate counts on the real inputs.

## What is not proven

- No offline result is a hardware measurement of this console generation.
  They are agreements between independent public sources, graded in the plan.
- The reachability and premium callbacks, the
  connection result query, transport pools,
  resolvers, TLS/HTTP contexts, sockets, web-API contexts, dialogs, and the
  local trophy, activity and entitlement services are not bound. Their imports
  still block a strict link.
- Whether the target title accepts the offline path is L2/L4 evidence.
