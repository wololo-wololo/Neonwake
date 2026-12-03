# Bounded startup failure reports

The opt-in `Machine::run_reported`, thread reported methods and service session
reported methods retain the first execution failure instead of reducing it to an
error enum. Existing methods project the original result and keep their public
signatures. This is diagnostic evidence, not permission to execute a linked image
or a claim that the target title starts.

`machine::Failure` records an error, a phase, a logical PC, completed instruction
count and consumed loop budget. The PC belongs to the beginning of the failed
phase. Import and return transitions can therefore report an import token or a
return sentinel rather than an instruction address. It is never a host pointer.
No instruction bytes or register images are retained. Real-input coordinates must
remain in ignored private artifacts.

An instruction increments `steps` only after successful interpretation. Each loop
iteration consumes one budget unit, including a failed iteration and service or
return transitions. Admission consumes zero. Budget exhaustion reports the next
logical PC and all consumed units. The phase distinguishes admission, safepoint,
fetch, decode, instruction effect, import, service reply, callback entry/return,
entry return, thread exit and budget exhaustion.

`Summary` contains the return value, completed steps, consumed budget and stop
reason without keeping the register image. An initialized thread's successful
summary includes all constructors and process entry; its budget includes the
existing one-unit reservation for each constructor frame. A failure's counters
describe only the failed Machine call. The retained lifecycle records earlier
completed constructors and the failed constructor's module, phase and target.
Policy or frame-setup failures outside Machine have no invented execution report.

Session `StartupFailure` retains the primary cause and, when available, the
failing worker's tag and Machine failure after worker retirement. Host service,
admission and timeout failures have no fabricated guest PC. Cancellation used to
retire other workers does not replace the initiating failure. These reports are
not resumable checkpoints or aggregate profiles of all process threads.

## Cost and verification

The extra execution state has constant size. Reporting adds O(1) work per
interpreter iteration and O(1) storage, with no new per-step allocation, lock,
register copy or retained trace. Existing memory lookup, decoding, service
dispatch and worker management costs remain unchanged. Initialized success totals
add O(1) arithmetic per constructor; initialization still processes its bounded
lifecycle once. Session errors copy only the small failure record.

Authored fixtures check a committed store before an unsupported instruction and
an unreachable store after it, fetch/effect/budget errors, foreign-memory
admission, callback and reply transitions, balanced-return validation, initializer
identity, host-error precedence and worker retirement. Existing initializer growth
fixtures assert exact counters at 1, 8 and 64 calls on both canonical storage
paths. These tests establish diagnostic behavior only; they do not execute or
validate a target-title startup contract.
