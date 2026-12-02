# Module container inspection and payload mapping

Research and implementation, 2 December 2026. Related: #16 and the remaining
console-format boundary after #17. This milestone establishes a non-executing
container reader; it does not authorize executing arbitrary input or establish
target-title startup. Private input and module-specific findings stay ignored.

## Research and evidence

The public [homebrew container writer](https://github.com/ps5-payload-dev/sdk/blob/6dfb63e80473652badecb1bbe56897a884fd0733/samples/install_app/make_fself.py)
documents a 32-byte little-endian header and 32-byte entry records, followed by an
embedded ELF header/program table. Its data entries select ELF program headers by
ordinal. Source offsets are container-relative; destination file offsets come
from the selected ELF program record. Stored and decoded lengths equal p_filesz
for its plain, uncompressed data. Digest entries refer to data-entry ordinals,
not program ordinals. That distinction must survive validation.

The [independent public format declarations](https://github.com/ps5-payload-dev/ftpsrv/blob/master/self.h)
describe two magic values with common outer fields. This establishes structural
inspection for both families, not equivalent payload semantics for every variant.
The [GPL-2.0-compatible layout declarations](https://github.com/shadps4-emu/shadPS4/blob/d3a794b59b3c9a59c6451e0e21bfb0f4b920f440/src/core/loader/elf.h)
corroborate the legacy header and blocked data selector. Sources differ on some
field widths; the bounded program-count limit makes high selector values invalid
rather than silently masking them.

The SDK and ftpsrv repositories are GPL-3.0 sources. They supply format facts
only: no source, algorithm implementation, fixture, key or signature is imported.
The reader and fixtures are independently authored. This document is not a claim
that arbitrary code from those sources is compatible with this repository.

The [ELF program-loading contract](https://gabi.xinuos.com/elf/07-pheader.html)
distinguishes initialized p_filesz bytes from the p_memsz zero tail. An embedded
header does not make payload bytes available. Dynamic and TLS records may describe
subranges of a load without owning a separate container entry. The writer also
has a special version trailer beyond its declared file extent; unexplained
trailers will be explicitly unsupported in the first payload profile.

## Implemented contract

1. Parse borrowed immutable input, with caps before allocation/traversal. Validate
   fixed header, entry table, declared extents and ELF64 little-endian x86-64
   header/program-table bounds. Retain private metadata without Debug-dumping
   input bytes. Structural validity is separate from payload availability.
2. Admit only an explicit public plaintext legacy profile for payload mapping.
   Reject encryption, compression, unknown flags/profiles, extent transforms,
   duplicate data owners, invalid digest references and unexplained trailers.
   A nonzero section count is rejected during mapping. With a zero count, the
   other section fields are not interpreted: all zero means sections are absent,
   otherwise they are unresolved (see [program payloads](PROGRAM_PAYLOADS.md)).
   Follow-up research verified the writer's exact version-trailer rule: one
   PT_SCE_VERSION may map the bytes after the declared container extent, only if
   its file length equals the entire trailer. Its logical range participates in
   the same overlap and coverage checks. Multiple records or surplus bytes fail.
   No entropy-based guesses, key handling or decryption paths are planned.
   Enforce the profile's complete metadata envelope: aligned end of the embedded
   program table plus 64-byte extended info and 48-byte control block; metadata
   is 80 bytes per entry plus an 80-byte footer and 256-byte signature. Shortened
   prefixes cannot make metadata eligible as initialized program bytes. Contents
   of authentication metadata and digests are not authenticated.
3. Keep container, ELF-file and guest-address coordinates distinct. Bind each
   data row to exactly one program ordinal and validate its exact initialized
   length. Check every nonempty program-file range has proven source coverage;
   non-owning records may reuse an existing range. Reject ambiguous overlapping
   data sources. Compare header/table bytes if a payload also claims them.
   Coverage alone is not ownership: each file-backed owning program requires its
   own data row, with a unique digest companion. Only known non-owning records may
   inherit coverage. The header and program table are separate proven spans;
   padding between them is not initialized data. Ignore undefined PT_NULL fields.
   Reject physical payload overlap, including with the header/metadata prefix.
4. Provide bounded logical ELF reconstruction only after coverage is complete.
   Gaps are file padding, never initialized guest bytes. Reconstruction requires
   absent sections; unresolved section fields fail it with the section error,
   while the program-range view still checks them. Feed compatible authored
   images through the existing Image/load_program APIs and canonical Memory;
   preserve their ABI/type/linking restrictions rather than relax them to pass.
5. Add `inspect-module` with redacted reason codes and separate structure,
   payload-mapping and execution statuses. It reads files but never runs code,
   writes extracted files or prints names, raw bytes or guest addresses.

Initial bounds: 256 MiB input, 512 outer entries, 128 ELF program headers and
64 MiB reconstructed ELF (the existing loader's cap). These are explicit bounded
profiles, not production-title capacity claims. Metadata parsing is O(E + P).
Payload-map sorting and interval checks are O(E log E + P log E); copying or
comparing initialized bytes is bounded by the input/output caps. Metadata storage
is O(E + P); reconstruction additionally owns O(F) output bytes. No recursive
walks or allocations proportional to guest virtual-address gaps.

## Validation plan

Use independently authored containers around existing ELF fixtures. Test different
physical and logical offsets, scrambled entry order, digest-vs-data selection,
non-owning dynamic/TLS coverage, header overlaps and conflicts, BSS separation,
alias identity after loading, exact limits, arithmetic overflow and truncation.
Unknown, transformed, missing or conflicting data must fail closed. Add deterministic
malformed-input coverage, three increasing metadata/payload sizes and deliberately
broken variants which must fail tests. CLI tests must check redaction and exit
statuses. Validate clean committed source with the pinned Rust toolchain, workspace
debug/release, formatting, Clippy and smoke checks; obtain independent review.

Only after that validation, apply the reader to the private read-only startup
inventory. Preserve its actual failure categories locally. If source bytes are
unavailable or the profile is unsupported, stop dependent import/TLS decoding at
that demonstrated boundary. Do not invent offsets, imports or startup evidence.

## Use and result contract

```powershell
cargo run --locked -p neonwake -- inspect-module <local-input>
```

The command reads at most 256 MiB plus one sentinel byte and does not reconstruct
or execute a module. CLI I/O is O(min(input length, cap + 1)) time and storage,
separate from the borrowed parser's metadata costs above. Output is redacted JSON:
structure is valid, unsupported, rejected or untested; payload_mapping is mapped,
unavailable, rejected or not-attempted. Exit 0 means the bounded payload map was
proven, 1 means malformed/rejected input and 3 means unavailable/unsupported work.
A valid container whose non-owning program ranges lack proven bytes reports
`missing-file-source` as unavailable (exit 3); a LOAD without its owner is rejected.
Unknown logical_file_bytes is null, never a fabricated zero. Authentication is
always not-verified, loader_abi not-checked and execution not-attempted. A mapped
result does not imply the reconstructed ELF meets the existing loader's ABI.

The library's optional reconstruct() supplies independently owned, bounded file
bytes to existing loader APIs. Tests feed both fixed-address and relocated
dynamic authored images through canonical Model/Host memory. They verify exact
payloads, BSS tails, alias identity, a covered PT_DYNAMIC record and rejection
when it is moved into unproven padding. No native input is executed by these tests.

## Local acceptance (initial reader milestone)

This records the initial reader milestone; later changes carry their own
evidence, such as [program payloads](PROGRAM_PAYLOADS.md). At that milestone,
source revision `85394205` passed formatting, workspace check, Clippy with warnings
denied, workspace build, debug/release tests and replay/status smoke checks on
Windows. Debug and release each passed 473 tests, with 25 existing hardware tests
ignored. That CPU-only change added no GPU acceptance evidence. Its 11 new
container tests included 10,000 deterministic malformed-input mutations; the CLI
regression covers mapped, unsupported, malformed and unavailable inputs.

Eleven deliberate defects were caught by tests: shortened metadata acceptance,
wrong entry selector, physical overlap, missing ownership, missing coverage,
header disagreement, trailer length, input cap, section-table acceptance, dropped
dynamic-program support and fabricated unknown size. The mutated files were
restored before the final clean-source acceptance run. Independent reviews cover
provenance, input bounds, reporting and algorithm costs.

| Program headers | Container entries | Proven source spans | Logical output bytes |
| --- | --- | --- | --- |
| 8 | 16 | 10 | 32,776 |
| 32 | 64 | 34 | 131,080 |
| 128 | 256 | 130 | 528,392 |

Payload growth cases independently reconstruct exactly 4 KiB, 64 KiB and 1 MiB
initialized loads. These counts establish bounded authored-fixture behavior;
they do not establish title startup, import/TLS coverage or playability. Newer
payload profiles, transformed bytes, section tables and additional program kinds
remain explicit research gates. No issue is completed solely by these results.
