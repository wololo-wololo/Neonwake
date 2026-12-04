# Thread teardown hook in the authored Machine session

Part of #133 (child of #67). A console C runtime registers one process-wide
function with its kernel. The kernel calls it while a thread exits, so the
runtime can run C++ `thread_local` destructors. `ThreadExitHookSet(hook) -> int`
is the repository's abstract service for that registration. The same runtime
start also registers two module cleanup hooks
([below](#module-cleanup-hooks)). The three services form one complete catalog
family of their own, so a scope never has to supply them to bind threads, and a
scope that supplies one supplies all three.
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
| Null or second module cleanup hook registration | `UnsupportedProfile`, per service |
| Main thread's return with a module cleanup hook registered | `UnsupportedProfile` before any process exit callback runs |
| Module cleanup hook registration while the main thread cannot be armed (its end is posted, its exit began, or it is gone) | `UnsupportedProfile` at the registration: the unproven process-exit call may already be under way |

A root `ThreadExit` is already refused by the Machine session. So once the
main thread registers a hook, every authored session that registers it ends in
a refusal. Registration and later worker exits keep their observable effects.

## Module cleanup hooks

`ModuleCleanupQueryHookSet(hook) -> int` and
`ModuleCleanupNoticeHookSet(hook) -> int` register two more process-wide
functions, each taking one 32-bit argument. The private requirement matrix
maps console imports to them; their runtime purpose is module-scoped cleanup.

- **Registration.** Each service accepts exactly one registration of admitted
  executable guest code and answers 0. Code that is not admitted is
  `MissingFunction`. Without an owning Machine the import is
  `UnsupportedProfile`. Registering one does not affect the other or the
  thread hook.
- **Calls.** Nothing in this repository calls them. Module unloading, their
  only runtime caller candidate, has no service here, so that path cannot be
  reached. Thread ends do not call them in this profile: the thread-exit path
  is the thread hook's, and these hooks are module-scoped.
- **Arming.** Registration arms only the main thread, so its return becomes
  an exit call that is refused before any process exit callback runs. Whether
  process teardown calls these hooks is unproven. Workers are not armed, and
  their ends are unchanged. If the main thread cannot be armed, the
  registration itself is refused.

Decision: registration succeeds and has no other effect, because registering
alone is unobservable: the runtime ignores the answer, and the hooks run only
when the runtime calls them (enforced by
`module_cleanup_registrations_answer_zero_and_the_main_return_is_refused`).

Decision: the refusal sits at the main thread's return, not at registration,
because process exit is the only reachable point where the runtime might call
them (enforced by `thread_exit_hook_refuses_main_return_before_process_callbacks`
and `module_cleanup_hook_registered_by_a_worker_arms_the_blocked_main`).

Decision: null and second registrations of each service are refused, as for
the thread hook, because neither has been seen (enforced by
`module_cleanup_hook_refusals_stop_before_guest_continuation`).

Decision: registration arms only the main thread, because arming workers would
add an exit round trip and refuse authored protocol-less ends for a hook that
no thread end calls (enforced by
`a_module_cleanup_hook_arms_only_the_main_thread`).

Decision: a module cleanup registration that cannot arm the main thread is
refused, because the main thread's end (the one reachable call point) is then
already under way and could not be refused any more. A thread hook keeps its
rule: an end already posted ended before the hook existed (enforced by
`a_module_cleanup_hook_is_refused_when_the_main_thread_cannot_be_armed`).

## Costs

Registration is O(P log T) for P participant slots (at most 64) and T live
threads: each bound slot is visited once. One exit call per armed thread adds
the epochs of one `Call::Exiting` and, if the hook is registered, one callback
round trip. Without a registered hook, sessions behave as before: no thread is
armed and no epoch is added. A module cleanup registration is
O(P log T) as well and gives only the main thread an exit call. State is three
optional addresses for the process plus two fields per thread record. There is
no allocation.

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
- Module cleanup hooks: each registration answers 0 and the guest continues,
  with and without the thread hook. No thread end calls them, and the main
  return is refused before process callbacks run, also when a worker
  registered them. Their null, second-registration and unadmitted refusals
  stop before the guest continues.

`a_registered_hook_arms_only_threads_that_can_still_run_it` checks the arming
rules on the thread table.

## Remaining evidence (private, not in this repository)

- The exact provider and its library, version and signature.
- The callback argument convention.
- Whether the runtime ever passes null or replaces the hook.
- Whether process exit calls the hook for the main thread.
- How the hook is ordered against the runtime's own key cleanup.
- When, on which thread and with which argument the runtime calls the module
  cleanup hooks, and how they are ordered against the thread hook and key
  destructors.

Each refusal above should be widened only with that evidence.
