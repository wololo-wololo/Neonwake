# Network acceptance gaps: research and plan (#138)

This plan was written before any code changed. It covers the two unticked
acceptance items of #138 on top of the first offline family
([Offline network services](NETWORK_SERVICES.md),
[its plan](NETWORK_SERVICES_PLAN.md)). Counts are aggregate. Exact target
identities, symbol identifiers and per-module findings stay in ignored private
notes.

## Acceptance clauses and the gaps found

| Clause | State on main (`cc79ac10`) | Gap |
| --- | --- | --- |
| 1a. No fake authentication | No token, code or account is produced | Open PR #188 restores the authorization-code argument order (null issuer not checked) |
| 1b. No fabricated service records | Signed-out outputs are never written | None found |
| 1c. No successful no-op network calls | Connection-state check returns 0 and never invokes a callback | The sources that model delivery give a registered callback one initial *disconnected* event, so "0, nothing delivered" can be a successful no-op |
| 2a. Required bindings have qualified behaviour | 20 services bound | Most network-family identities the target imports stay unbound (counts are private) |
| 2b. Failure/timeout/cancellation tests per binding | Present for the 20 services | Needed for every new binding, including callback delivery |
| 2c. Record offline/unavailable behaviour without credentials | Recorded for the 20 services | Needed for the new bindings |
| 2d. Record local-loopback behaviour | "Unsupported" in one paragraph | Needs a recorded decision with reasons and what would change it |
| 2e. Target launch evidence | Belongs to L2/L4 | Out of scope; see below |

## Research

### 1. Callback check semantics

The connection-state library has a check call that runs registered callbacks
on the calling thread. The question is what it delivers when the console is
offline from the start. The sources (revisions in the private notes) are:

| Source | Offline behaviour of the check |
| --- | --- |
| shadPS4 (current main) | Each registration starts with "nothing delivered yet". The first check after it delivers the current state, *disconnected*, then nothing until the state changes. |
| Vita3K (handheld analogue, current master) | Delivers the current state once, on the first check, through a global flag. Its emulated state is *connected*, so it delivers the *IP obtained* event. Registration stores only the function and argument. |
| fpPS4 | Invocation is commented out (a stub, not evidence) |
| RPCS3 (older console analogue) | The handler registration is a stub. It stores nothing and invokes nothing (not evidence). |
| The online-identity library of the same console family, as read from its binary by the prosper project (it declares no licence, so only facts are cited) and agreed by three emulators | A new state-callback registration is marked pending. The next check delivers the current state (*signed out*) once. |

So every source that models delivery gives a new registration the current
state once. The two stubs do not decide it. The online-identity library uses
the same per-registration rule on the same platform, and that is read from
the binary. The event numbers (*disconnected* 1, *disconnect finished* 2,
*IP obtained* 3) agree across shadPS4, fpPS4's tables and the handheld headers.

**Decision.** A new connection-state registration owes one *disconnected*
event (1). The next check on any thread delivers it as a guest callback
`(event, argument)` on the calling thread, then returns 0. Later checks
deliver nothing, because the state never changes offline. This replaces the
no-op on main.

**Single-source edge.** Delivery is once per registration (shadPS4 and the
online-identity rule). The handheld analogue's once-globally flag differs only
for a registration made after an earlier check has delivered. That case is
recorded as a choice.

### 2. Online-identity state callbacks and the account-country query

Research for the first family qualified these. They were deferred only
because guest callback delivery from a service did not exist:

- Register state callback `(function, user data) -> id`:
  - a null function is invalid argument `0x80550003`;
  - a function already in any slot is `0x80550008`, checked before fullness;
  - with all 8 slots taken it is `0x8055001D`;
  - otherwise it returns the id `slot + 1` (lowest free slot) and owes one
    *signed out* (1) delivery.

  The library-binary reading and shadPS4 agree on the codes, the 8 slots and
  the id rule.
- Unregister `(id)`:
  - an id outside 1 to 8 is `0x80550015` (library-binary reading; shadPS4 says
    `0x80550003` instead, so this is a recorded conflict);
  - an empty slot is `0x80550009` (agreed);
  - otherwise 0.
- Check `()` delivers each owed registration once, as `(user, 1, user data)`,
  and returns 0. The user is the console's initial user, the first user of the
  session's local profile. With no local user, no truthful user id exists, so
  a delivery that is owed ends the session (`UnsupportedProfile`). That is a
  first-stop refusal.
- Account country `(user, country out)`:
  - a null output or user `-1` is `0x80550003`;
  - a user the console does not know is `0x80550007` (one source reports this
    as a console measurement);
  - a known, signed-out user is `0x80550006`.

  The output is never written. Known users are the local profile's users.
  Registered users who are not logged in are not modelled.

The same library's reachability-state and premium-event registrations stay
unbound:

- Reachability is conflicting: one source delivers an initial *unavailable*,
  another delivers only on change.
- Premium event registration has unverified validation and duplicate rules.

### 3. Delivery mechanics in this runtime

The coordinator already supports a service answering with a guest callback on
the calling thread (`Reply::Callback`, then `Call::Returned`). Process-exit
handlers and thread-key destructors use it. The executor checks the callback
entry against admitted code when it runs. The thread-key destructors already
work this way, so registration needs no Machine.

The rules for a check:

- The check snapshots the owed registrations it will deliver.
- Each delivery is consumed before the guest runs, so a re-entrant unregister
  or check cannot see it twice.
- A registration made during the check waits for the next check.
- A slot unregistered during the check is skipped.
- When the snapshot is exhausted, the check import returns 0.
- While a delivery sequence is active on a thread, these calls on that thread
  end the session (`UnsupportedProfile`), so the sequence stays the innermost
  one and every `Returned` belongs to it:
  - a nested check of either library;
  - thread exit;
  - explicit process-exit finalization.

  Their console behaviour inside a network callback is unverified.
- Nesting is bounded by the coordinator's callback depth.

### 4. Remaining network-family requirements

On main with the combined private manifest, the real three-input check
still leaves most network-family identities of the target unbound, in most of
the provider scopes #138 covers. Exact counts stay private. The private matrix
classifies them as follows:

| Group | Why it is not bound here |
| --- | --- |
| Transport (sockets, select, pools, resolvers, error location, address helpers) | Needs the per-thread network error word (the transport library returns `0x80410100 \| errno` and stores the errno in thread-local guest memory), a descriptor table shared with files, blocking receive and `select`. Resolver lookups are single-source. |
| TLS/HTTP contexts | The success paths are local allocations, but every validation path is unverified or single-source. A context is useless until request calls exist. |
| Web-API contexts and related wrappers | A second research pass is needed for the context and request lifecycle |
| Dialogs (sign-in, store, browser) | Needs a declared headless or command-driven user-response policy. A "finished" result without a user would be fabricated. |
| Trophies, activity data, entitlements | Local services on a real console, not offline network calls. They belong to local providers with a local store. |
| Reachability and premium callbacks, MAC address, connection result | Sources conflict, or no honest value exists |

**Reached before the first interactive screen?** This is not measured here.
The contained deferred-stop run (#145 / PR #196) is the tool that will name
the first network import the target reaches. That is the evidence for ordering
the rest. Until then, this PR binds only families that are qualified now.

### 5. Local loopback

FreeBSD gives every host a loopback interface, and its semantics define the
outcomes: no listener refuses the connection, an unbound datagram port drops
the datagram. Whether the console lets applications use loopback is
unverified. No public source measures it. A truthful loopback needs the same
in-guest socket model as the transport group above: descriptors shared with
files, socket state, blocking receive and readiness for `select`. Host sockets
must never back it, because that would put real traffic on the host.

**Decision: loopback stays unsupported in this PR.** Every socket import stays
unbound, so a guest that reaches one stops at the strict link or at a
deferred-stop trap. It never gets a host socket or a fake success. No
credentials and no network traffic are involved. This changes when:

- the transport group gets its in-guest socket model;
- a deferred-stop run shows the target reaches a socket call before its first
  interactive screen.

### 6. Target launch evidence

Whether the target accepts the offline path, and whether its callbacks run
correctly, is L2/L4 evidence. Nothing here claims startup or playability.

## Plan

1. Compose PR #188 unchanged by a merge commit, because this PR edits the
   same provider file.
2. Change the connection-state family:
   - registrations keep their function and argument and owe one
     *disconnected* event;
   - the check delivers owed events as guest callbacks on the calling thread,
     then returns 0;
   - unregister drops an owed event.
3. Add the online-identity callback family (register, unregister, check:
   one shared 8-slot table, bound whole in one scope). Add the account-country
   query as its own single-service family, using the session's local profile
   for known users.
4. Route a delivering thread's `Returned` to the network before process-exit
   and thread-exit routing. Refuse nested sequences as listed above.
5. Tests for every new binding and path, over the real model-port coordinator
   with participant threads:
   - every argument check and table limit;
   - exact callback arguments, exactly once;
   - unregister before and during a check, register during a check;
   - re-entrant calls inside a callback;
   - a faulting callback;
   - no profile user;
   - every call answered in its epoch with no waits (timeout);
   - cancellation during a delivery without a hang or leftover tokens;
   - concurrent checks on several threads delivering each registration once.
6. Rerun the real three-input `startup-check` with a private manifest adding
   the four identities. Record the aggregate delta.
7. Validate:
   - fmt, Clippy (Windows and Linux target), Windows debug and release
     workspace tests, replay and status;
   - compiled mutations of the new gates;
   - a 100-process sweep;
   - independent review.
