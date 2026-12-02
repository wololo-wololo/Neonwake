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
| 0 | Pass: the profile is complete, and every gate of every scenario passed or is not required |
| 1 | Fail: a gate failed, or the file is malformed |
| 2 | Usage error |
| 3 | Untested: nothing failed, but something is missing, or the file could not be read |

## Format

UTF-8 text with one record per line, like replay fixtures. Blank lines and lines
starting with `#` are ignored. Unknown, repeated or missing fields are errors. The first
line is `neonwake-results 1` and the last is `end`. Times are positive whole
microseconds, separated by commas.

| Record | Meaning |
| --- | --- |
| `profile <key>=<value>` | One per key: `commit`, `os`, `cpu`, `gpu`, `driver`, `ram`, `vram`, `resolution`, `settings` and `feature-profile`. All are required for a pass |
| `scenario id=` | A neutral scenario ID, declared before it is used |
| `check scenario= gate= status=` | A declared gate: `pass`, `fail` or `not-required` |
| `frames scenario= cache= method= us=` | Presented frame intervals of one active-gameplay segment, with `cold` or `warm` caches |
| `latency scenario= action= method= us=` | Input-to-visible-response samples for one action |

IDs, methods and actions use only lowercase letters, digits and hyphens, with at most
32 bytes. Profile values use only letters, digits and `.`, `_`, `+` or `-`, with at
most 64 bytes. Files are limited to 64 MiB, 64 scenarios, 4096 `frames` and `latency`
records in all, and 16 Mi samples in all.

## Gates

Every scenario is checked against every gate. A gate with no record is untested.

| Gate | How it is decided |
| --- | --- |
| `startup`, `progression`, `save-resume`, `streaming`, `fidelity`, `endurance`, `memory` | Declared with `check` |
| `frame-delivery` | Every segment needs an average of at least 30 FPS, p95 <= 40 ms, p99 <= 66.7 ms and no interval over 250 ms. Without segments, it is untested |
| `cold-warm` | Every segment passes, and there is at least one `cold` and one `warm` segment |
| `responsiveness` | Every action needs at least 100 samples, or it is untested, and p95 <= 150 ms |

Percentiles use the nearest rank: p95 of n samples is the `ceil(0.95 n)`-th smallest.
The average is exact: a segment passes it when 30 times its total time is at most its
frame count in seconds. The measured gates can't be declared with `check`, and
`not-required` can only be declared, so a measured gate can't be waived.

What this tool cannot check: that the samples were measured as `docs/PLAYABILITY.md`
requires, for example presented frames rather than duplicates, or display response
rather than host timestamps; that each declared gate has its evidence; or that every
scenario in the private manifest is included. Name the method used in `method`.

## Reports and privacy

The JSON report has the tool's commit, the verdict, the profile and any missing keys,
and for each scenario the status of every gate, with the statistics and status of each
segment and action. If the file was rejected, it has the reason and line number.

Reports contain IDs, methods and profile values exactly as written, and no other input
text. Use neutral IDs only, never names from the target title, and keep the mapping to
real scenarios in the private manifest. Review every report before sharing it.
