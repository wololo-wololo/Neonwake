# Playability matrix, results version 1

`neonwake matrix <results>` turns a results file into the sanitized pass/fail/untested
matrix that `docs/PLAYABILITY.md` asks for (NW-02, for the NW-15 contract). It checks
the measured gates itself, from raw samples. The other gates are declared by whoever
ran the scenario, who must keep the evidence for them. **Anything missing is untested,
and untested never passes.**

```powershell
cargo run --locked -p neonwake -- matrix <results>
```

| Exit code | Meaning |
| --- | --- |
| 0 | Pass: the profile is complete, and every gate of every scenario passed |
| 1 | Fail: a gate failed, or the file is malformed |
| 2 | Usage error |
| 3 | Untested: nothing failed, but something is missing, or the file could not be read |

## Format

UTF-8 text with one record per line, like replay fixtures. Blank lines and lines
starting with `#` are ignored. Unknown, repeated or missing fields are errors. The first
record is `neonwake-results 1` and the last is `end`. Times are positive whole
microseconds, separated by commas.

| Record | Meaning |
| --- | --- |
| `profile <key>=<value>` | One per key: `commit`, `os`, `cpu`, `gpu`, `driver`, `ram`, `vram`, `resolution`, `settings` and `feature-profile`. All are required for a pass |
| `scenario id=` | A neutral scenario ID, declared before it is used |
| `check scenario= gate= status=` | A declared gate: `pass` or `fail` |
| `frames scenario= cache= driver-cache= method= us=` | Presented frame intervals of one active-gameplay segment. `cache` is Neonwake's shader and pipeline caches, `cold` or `warm`. `driver-cache` is the driver's own cache, `cold`, `warm` or `unknown`. `unknown` is accepted and reported, but is not evidence of either state |
| `latency scenario= action= method= us=` | The complete input-to-visible-response sample series for one action; each action occurs once per scenario, including across methods |

IDs, methods and actions use only lowercase letters, digits and hyphens, with at most
32 bytes. Profile values use only letters, digits and `.`, `_`, `+` or `-`, with at
most 64 bytes. Files are limited to 64 MiB, 64 scenarios, 4096 `frames` and `latency`
records in all, and 16 Mi samples in all.

`commit` must be a full SHA-1 revision or an unambiguous abbreviation, written as
7 to 40 hexadecimal digits. This validates its syntax; the submitter must verify
that it identifies the tested code. Unknown revisions cannot count as evidence.
Combine all samples for an action in one latency record; repeated actions are
rejected rather than computing separate percentiles or silently overwriting data.
Actions are reported in identifier order. Indexing each action costs O(log a)
time and O(a) total metadata for a actions, bounded by the 4096-series limit.

## Gates

Every scenario is checked against every gate, and no gate can be waived: the contract
says no required gameplay gate can be waived. A gate with no record is untested.

| Gate | How it is decided |
| --- | --- |
| `startup`, `progression`, `save-resume`, `streaming`, `fidelity`, `endurance`, `memory` | Declared with `check` |
| `frame-delivery` | Every segment needs an average of at least 30 FPS, p95 <= 40 ms, p99 <= 66.7 ms and no interval over 250 ms. Without segments, it is untested |
| `cold-warm` | Every segment passes, and there is at least one `cold` and one `warm` segment |
| `responsiveness` | Every action needs at least 100 samples, or it is untested, and p95 <= 150 ms |

Percentiles use the nearest rank: p95 of n samples is the `ceil(0.95 n)`-th smallest.
The average is exact: a segment passes it when 30 times its total time is at most its
frame count in seconds. The measured gates can't be declared with `check`.

What this tool cannot check:

- that the samples were measured as `docs/PLAYABILITY.md` requires, for example
  presented frames rather than duplicates, or display response rather than host
  timestamps. Name the method used in `method`;
- that each segment covers its whole predefined active-gameplay segment. A segment of
  any length is accepted, so check `duration_us` against the private manifest;
- that each declared gate has its evidence, or that every scenario in the private
  manifest is included.

Not yet recorded, so keep them with the run until they are added: loading-screen and
menu durations and completion, per-profile memory budgets, links to blocker issues and
other coverage limits.

## Reports and privacy

The JSON report has the tool's commit, the verdict, the profile and any missing keys,
and for each scenario the status of every gate, with the statistics and status of each
segment and action. Statistics are the sample count, total duration, p50, p95, p99 and
worst value. Frame segments also count intervals over 66.7 ms and over 250 ms, the
contract's p99 and worst-interval limits; the contract asks for stall counts but does
not define a stall. If the file was rejected, the report has the reason and line number,
and `profile_missing` is `null`.

Reports contain IDs, methods and profile values exactly as written, and no other input
text. Use neutral IDs only, never names from the target title, and keep the mapping to
real scenarios in the private manifest. Review every report before sharing it.
