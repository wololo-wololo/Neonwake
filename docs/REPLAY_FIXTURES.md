# Replay fixtures, version 1

`nw-replay` replays a self-contained fixture and checks it against expected bytes
(NW-02). It runs only the **synthetic encoding** below. That encoding is invented for
this project: it is not PM4 or a guest ISA, and a pass is not evidence of GPU or title
compatibility. Fixtures that need any other capability are reported as `untested`.

```powershell
cargo run --locked -p neonwake -- replay <fixture> [--inject missing-backing | skipped-work]
```

| Exit code | Meaning |
| --- | --- |
| 0 | Pass: all work ran, all outputs matched, and there were no diagnostics |
| 1 | Fail, including malformed input, incomplete captures and every injected run that executes |
| 2 | Usage error |
| 3 | Untested: unreadable input or an unsupported capability |

Strict checking is always on. `--inject` triggers the real checks: `missing-backing`
removes all mappings, and `skipped-work` omits the first packet of each submission. If
no check fails, the run still fails with `injection-undetected`.

## Format

Fixtures are UTF-8 text with one record per line. Blank lines and lines starting with
`#` are ignored. Numbers are decimal or `0x` hexadecimal. Unknown, repeated or missing
fields are errors. The first line is `neonwake-fixture 1 <origin>`, where the origin is
`synthetic` or `local-capture`. The last is `end`, so truncated files are detected.

| Record | Meaning |
| --- | --- |
| `requires <capability>` | `synthetic`, `guest-commands`, `guest-shader`, `vulkan-compute`, `vulkan-raster` or `vulkan-ray-query` |
| `limitation <gap>` | Captures only: `none` alone, or one or more of `missing-memory`, `missing-external-writes`, `missing-shaders` and `missing-commands` |
| `backing hex=` or `backing size= fill=` | Initial bytes, always explicit |
| `map va= size= backing= offset= access=` | Guest mapping, `r` or `rw`. Addresses cannot overlap; several mappings may alias one backing |
| `payload kind= hex=` | `synthetic-commands`, `synthetic-shader`, `guest-commands` or `guest-shader`; its capability must already be declared |
| `write backing= offset= hex=` | External write, ordered with submissions |
| `submit queue= payload= work=` | Runs a command payload. `work` is the required number of packets, declared separately from the decoder |
| `expect backing= offset= hex=` | Exact bytes expected after the last step |

Backings, payloads and submissions are numbered from 0 in declaration order. A record
can refer only to earlier ones. At least one `submit` and one `expect` are required.
Files and total backing memory are each limited to 16 MiB. Backings, mappings, payloads,
steps and expectations are limited to 256 each. Host pointers and Vulkan handles have no
representation in the format.

## Synthetic encoding

All words are 32-bit little-endian. A packet header is
`0x4e57 << 16 | length << 8 | opcode`, where the length counts words and includes the
header. Addresses are stored low word first, and counts are in words.

| Opcode | Operands |
| --- | --- |
| 1 fill | address, count, value |
| 2 copy | source, destination, count |
| 3 dispatch | shader payload, source, destination, count |

A shader is a list of (operation, operand) pairs applied in order to each word: 1 is
wrapping add, 2 is xor and 3 is wrapping multiply. Each packet reads its whole source
before publishing, so overlapping ranges are well defined. Later packets see earlier
output, including through aliases. A packet covers at most 16 MiB, and a replay has a
fixed budget of 256 Mi byte-operations.

Every published span advances its backing's generation. Publication fails without
writing anything if a target changed after it was resolved. Replay stops at the first
failure and compares no outputs, because later results could depend on the failed step.

## Reports and privacy

The JSON report on standard output contains:

- the commit, whether build inputs were modified, and the toolchain;
- the executor, GPU, cache state and ray-tracing path counts;
- required and executed work per submission, and final backing generations;
- for each submission, the backings it published to and their generations after it,
  including a submission that failed partway (added in report version 2). This is
  included for every origin. It shows backing numbers, though comparisons of a capture
  do not, so it reveals which backings each submission wrote;
- output comparisons, showing at most 32 bytes each;
- up to 16 diagnostics, plus a count of any others.

The executor is currently always `synthetic-cpu`, so the GPU is `null`, the cache is
`cold` and the ray-tracing counts are zero. NW-19 must replace these with measured
values. `build_inputs` covers the crates, Cargo files and toolchain file, not fixtures.
Both it and `commit` are `unknown` unless the workspace is the root of its Git repository.

`completeness` (`replay-complete`, `partial` or `untested`) is separate from `verdict`: a
run can finish and still fail. Reports never contain paths, names or input text. Unless
the origin is `synthetic`, they also omit addresses, opcodes and memory contents.

**The origin is declared, not detected.** Never mark captured data as `synthetic`. Keep
captures in the ignored `local/` or `captures/` folders, and review every report before
sharing it. Structural data, such as sizes and work counts, is still included.
