# Startup attempt integration

This integration preserves the separately reviewable topic histories:

- #121: bounded canonical memory headroom for later stack/TLS owners.
- #123: Windows worker ownership, capture and retirement.
- #124: first-stop Machine, thread and session evidence.
- #125: explicitly bound authored process exit callbacks.
- `work/nw-startup-admission-probe`: bounded, read-only real-file admission command.

The focused runtime changes merge without conflict. An additional authored
Machine session fixture connects process callback cleanup to reported execution:
a normal callback preserves the root return value and exact instruction/budget
totals; a callback that writes a marker then encounters an unsupported instruction
preserves the marker, exact failure PC/phase and completed prefix through guest
thread and session teardown. Both canonical storage paths are covered. This test adds no runtime
algorithm or cost.

The real-file `startup-check` must be rerun on this combined source, with private
input fingerprints checked before and after. Its successful worker protocol must
still report the actual missing-dependency refusal and zero guest instructions.
Combining the components does not grant diagnostic storage an execution
capability, qualify target providers, or settle the TCB and caller ABI gates.
See [the attempt contract and remaining launch gates](STARTUP_ATTEMPT.md).

This is integration evidence, not a merge request for any dependency PR or proof
of a title-owned frame. Exact-head local and hosted validation belongs in the PR.
