# Offline network and online services: research and plan (#138)

This records the research behind the first offline network family and the plan
for it. It is aggregate-only: exact target identities, symbol identifiers and
per-module findings stay in ignored private notes. The contract that was built is
in [Offline network services](NETWORK_SERVICES.md).

## Question

The private dependency matrix from #128 puts 132 unresolved symbol requirements
(128 distinct identities, all global functions, in 18 provider scopes) into
#138. Their per-scope breakdown and the supplied modules' roles stay private.

What must a translation layer answer when the console has no network and no
signed-in online account, so that the guest sees what a real offline console
gives it? The issue's acceptance rules exclude fake authentication, fabricated
records and successful no-op network calls. The research also checked whether
any supplied guest module provides one of these scopes; none does.

## Sources and method

Three separate research passes covered core transport, online identity and
higher-level online services. Each identity was matched to its public function
name through two independent public name lists. For each function they
recorded the prototype, the offline or signed-out result, the argument checks
and their order, state and lifetime, and callbacks. They then graded the
agreement between independent public sources.

The sources were:

- shadPS4 (GPL-2.0-or-later) and fpPS4 (LGPL-2.1), two independent emulator
  code bases with independent error tables;
- KytyPS5, AnyPS5 and other HLE projects, weighted lower where they derive
  from shadPS4;
- FreeBSD source and manual pages for POSIX socket semantics;
- public homebrew SDK headers and stubs, which show only that names exist;
- console probe logs that were published publicly.

Numeric result codes and documented behaviour are cited as facts. No code was
copied. Emulator stubs that return success, or that invent an account, token or
record, were rejected as evidence. One wiki returned HTTP 403 to automated
fetches and was not used.

In total 78 identities qualified and 50 were deferred.

"Qualified" means two or more independent public sources agree on the
offline result, or FreeBSD semantics define it. Almost none of it is a hardware
measurement. Where only one source decides an edge case, the private notes and
the contract say so.

## Findings that shape the design

- **Signed-out and disconnected are states, not errors to invent.** The
  connection-state query succeeds and reports *disconnected* (state 0). The
  account-state query succeeds and reports *signed out* (state 1). Every query
  for an online identity (online id, account id, age, reachability,
  authorization code, id token) returns the signed-out code `0x80550006` and
  writes no identity bytes.
- **Requests are local bookkeeping.** Creating, polling, aborting and deleting
  identity and authorization requests touch no network. The request model of
  the most detailed source applies:
  - a data call on an asynchronous request completes it at once with the
    signed-out result;
  - a poll then reports *finished* (0) and that result;
  - a second use of a request is an invalid argument, and use after an abort is
    *aborted*.
  Request ids and table sizes come from one source each and are bounded.
- **Callbacks.** Connection-state callbacks are registered in a small table.
  With no state change, the check call invokes none. Account-state callbacks owe
  one initial *signed out* delivery after registration. That needs guest
  callback delivery from a service, so this family defers them.
- **Not network at all.** On a real console, trophy and activity-data
  records are kept locally and synchronised later, and add-on entitlements come
  from the local licence store. An offline error from such libraries would be
  untruthful, so they belong to local services, not to this family. Dialogs
  need a UI or a declared headless policy, which is not decided here.
- **Sockets.** FreeBSD semantics answer every socket call precisely: `socket`
  succeeds, connecting off the host is `ENETUNREACH`, and so on. A truthful
  model still needs a descriptor table shared with files, blocking UDP receive
  and `select`. FreeBSD provides a loopback interface by default; whether the console
  exposes it to applications is unverified. None of this
  exists yet, so no socket service is offered and loopback is unsupported.
  Host sockets are never opened.

## Plan

1. Add the qualified subset that needs no new runtime infrastructure as
   abstract services in their own files (`services/network.rs`):
   - connection state: state, info, and callback register, unregister and
     check;
   - online identity: account state, online id, account id, and the identity
     request family (create, delete, poll, abort, reachability, age);
   - the authorization request family (create, authorization code, id token,
     poll, abort, delete).

   Each family that shares state is a complete abstract family in one
   module/library/version scope. The stateless queries are single-service
   families.
2. Keep every unverified sub-path as a first-stop refusal that ends the session
   (`UnsupportedProfile`), never a guessed code.
3. Test each binding with authored failure, timeout (it never blocks) and
   cancellation cases over the real coordinator, check the costs, run compiled
   mutations, and stress the threaded tests 100 times.
4. Bind the subset in an ignored private manifest. Rerun the real three-input
   `startup-check` and report aggregate counts only.
5. Later pull requests: connection-state result and device info; account-state
   callbacks with guest callback delivery; the user model and country query;
   the transport pools, resolvers and TLS/HTTP contexts; a socket model with
   loopback; web-API contexts; and the local trophy, activity and entitlement
   services.

Whether the target title accepts the offline path is L2/L4 evidence. Nothing
here shows that.
