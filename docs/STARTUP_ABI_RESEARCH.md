# Startup parameters and initializer ownership

Research and implementation plan, 3 December 2026. Relates to #16/#66.
Baseline #98 (`ea6e3f2c`); #65 linking and #8 shaders are separate work.
The later [TCB and argument evidence update](STARTUP_TCB_ARGUMENT_EVIDENCE.md)
records the remaining profile gates against #113.

## Evidence and decisions before implementation

The generic ELF initialization rules do not establish console startup ABI.
FreeBSD's [pinned rtld](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/libexec/rtld-elf/rtld.c#L954-L982)
removes main initialization/finalization metadata when the CRT owns that work.
Its [amd64 call convention](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/libexec/rtld-elf/amd64/rtld_machdep.h#L69-L70)
passes argc/argv/environ to constructors. These are explicit FreeBSD rules,
not an interchangeable module-start signature. Neither a shared-object entry
nor an OSABI tag selects them automatically.

The GPL-2.0-or-later [shadPS4 parameter declarations](https://github.com/shadps4-emu/shadPS4/blob/e771049b94e75517dbb8504ed159b0dce81f33b6/src/core/linker.h)
describe a size-prefixed parameter record. They are implementation evidence,
not a complete console ABI specification. Independently authored parsing will
retain the common 24-byte prefix: size u64, raw magic u32, raw revision u32,
and raw SDK/version u64. No implementation code is copied. PS4/payload CRT
behavior is not retail compatibility evidence. GPL-3-only SDK implementations,
unlicensed type databases and proprietary-derived implementations are excluded
from code reuse.

Private static research is retained outside tracked source. It informs which
boundaries need explicit policies, but supplies no public fixture bytes, names,
addresses or implementation code. No guest code ran during research. Static
references do not establish first-use order, complete TCB layout or playability.

## Topic 1: non-executing parameter inspection

Add `ProgramPayloads::inspect_parameters` alongside dynamic inspection, using
its checked LOAD-to-file translation and proven payload reader. At most one
process and one module descriptor are inspected. Duplicate kinds reject;
both different kinds may be reported without selecting an executable role.

Validate the size word, minimum 24-byte prefix, complete declared initialized
extent, descriptor/LOAD coordinate agreement and a 64 KiB per-record bound.
Retain unknown magic/revisions/tails as raw bytes. Preserve the count of extra
initialized descriptor bytes, without claiming their meaning. Do not follow
pointer-looking words, apply relocations, or infer null/absence from zeros.
Return redacted Debug/errors and explicit raw, pre-relocation metadata.
Existing unresolved program-semantics counters and execution gates stay intact.

Validation uses authored records: boundaries, duplicates, unknown prefixes,
overflow, missing/BSS bytes, mismatched coordinates, opaque pointers, budgets
and source preservation. Growth measures 24/256/65536-byte records with exact
copied-byte counts. Cost is O(P log P + B) for P program descriptors and B
declared bytes, plus the existing indexed source-reader cost; retained memory
is O(B), with at most two records. No new dependency or unsafe code.

## Topic 2: explicit main CRT ownership

Preserve the current loader-owned default. Add an explicit entry-owned
DT_INIT/DT_FINI policy, rejecting nonempty main preinit/init/fini arrays whose
ownership has not been specified. Validate graph, records and caps before
excluding main from loader-owned call order, completion and finalization.
Expose the selected ownership: loader `Initialized` is not proof that the
entry's CRT has run. Companion arguments remain explicit, with no automatic
argc/argv/envp derivation.

Authored execution must show dependencies run first, entry invokes main init
exactly once, loader does not also invoke main fini, and dependency failure
prevents entry. Reject arrays by declared count even if every slot is zero.
Retain current failure, budget and canonical ownership rules. The policy adds
O(M) bounded filtering to the existing O(M+E+A) planner.

## Acceptance and remaining work

Independent source/cost review and compiled mutations precede publication.
Run pinned Rust 1.98.1 formatting, check/build, Clippy, workspace debug/release,
replay/status and Windows/Linux CI. Repeat new threaded cases 100 times.
Parameter decoding and CRT delegation do not authorize a target run: complete
process parameters, module-start callback authority, TCB/DTV semantics, broader
CPU instructions and required service ABI/provider coverage remain open.
