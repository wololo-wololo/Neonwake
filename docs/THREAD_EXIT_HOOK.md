# Thread teardown hook in the authored Machine session

Part of #133 (child of #67). A console C runtime registers one process-wide
function with its kernel. The kernel calls it while a thread exits, so the
runtime can run C++ `thread_local` destructors. `ThreadExitHookSet(hook) -> int`
is the repository's abstract service for that registration. It is its own
complete catalog family, so a scope never has to supply it to bind threads.
No console provider identity, version or exact signature is qualified here.
Binding a console import to this service remains a decision of the private
requirement matrix.

## Supported profile

- **Registration.** The dedicated Machine session accepts exactly one
  registration of admitted executable guest code and answers 0. Code that is
  not admitted is `MissingFunction`, as for process callbacks. The low-level
  dispatcher refuses the import with `UnsupportedProfile` if it has no owning
  Machine.
- **Calls.** Each thread whose exit begins after registration calls the hook
  once. This covers both `ThreadExit` and a created thread's return from its
  entry. The call happens on the exiting thread itself, with its own stack and
  TLS. Argument registers are zero and the result is ignored.
- **Ordering.** The hook runs before that thread's key destructor passes.
  FreeBSD libthr runs `__cxa_thread_call_dtors` before
  `_thread_cleanupspecific`; that is a research lead, not a console oracle.
  Key values the hook sets are found by those passes.
- **Earlier exits.** An exit that began before registration does not call the
  hook. Neither does an end that was already posted when the hook was
  registered.
- **Arming.** Registration arms every thread that is still in the roster, so
  its end becomes an exit call. Threads created afterwards are armed when they
  start. An armed thread whose end skips the exit protocol is refused before
  anything changes. One example is an authored driver's `attach_created`
  thread. Such an end never succeeds without the hook.
- **Cancellation and faults.** These remain terminal and call nothing, as for
  key destructors.

## Explicit refusals (unproven rules)

| Case | Result |
| --- | --- |
| Null hook | `UnsupportedProfile`: the null/clear rule is unproven |
| Any second registration, including the same function | `UnsupportedProfile`: the replacement rule is unproven |
| Main thread's return (process exit) with a hook registered | `UnsupportedProfile` at the return, before any process exit callback runs. Whether process exit calls the hook for the main thread is unproven. |
| `ThreadExit` inside the hook | `ExitInDestructor`: the thread's exit already began |

A root `ThreadExit` is already refused by the Machine session. So once the
main thread registers a hook, every authored session that registers it ends in
a refusal. Registration and later worker exits keep their observable effects.

## Costs

Registration is O(P log T) for P participant slots (at most 64) and T live
threads: each bound slot is visited once. One exit call per armed thread adds
the epochs of one `Call::Exiting` and, if the hook is registered, one callback
round trip. Without a registered hook, sessions behave as before: no thread is
armed and no epoch is added. State is one word for the process plus two fields
per thread record. There is no allocation.

## Evidence

The authored Machine fixtures in
`crates/nw-exec/tests/machine_services/thread_hook.rs` run through both
canonical backends:

- Hook effects and ordering: no call before registration; then one call per
  later exit, on the exiting thread's TP and before its key destructor. Entry
  returns and `ThreadExit` are both covered. Join values are preserved.
- Registration by a worker arms, through the coordinator, both the worker
  itself (it runs the hook at its return) and the main thread blocked in its
  join (its return is the refused main return).
- A fault on an armed thread, before its exit or inside the hook, stays the
  session's failure.
- The main-return refusal happens before process callbacks run.
- Null, second-registration, unadmitted and `ThreadExit`-in-hook refusals stop
  before the guest continues.

`a_registered_hook_arms_only_threads_that_can_still_run_it` checks the arming
rules on the thread table.

## Remaining evidence (private, not in this repository)

- The exact provider and its library, version and signature.
- The callback argument convention.
- Whether the runtime ever passes null or replaces the hook.
- Whether process exit calls the hook for the main thread.
- How the hook is ordered against the runtime's own key cleanup.

Each refusal above should be widened only with that evidence.
