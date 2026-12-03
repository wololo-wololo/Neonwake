# Checked dynamic metadata inspection

Implementation plan, 2 December 2026. Refs #16; depends on #55 and #49.
This is non-executing inspection, not linking, module loading or startup.

Reuse the checked program source map from #55. Retain the strict reconstruction
result independently. Add an explicit `inspect-dynamic` CLI mode with aggregate,
redacted results and no guest names, addresses, payloads or paths.

The initial supported metadata profile uses standard ELF dynamic pointers through
initialized PT_LOAD ranges. OS dynamic-data-relative pointer tags reject explicitly.
Dependency/library identity extensions are inventoried with raw version/attribute
fields; they are not resolved ABI bindings. Unknown tags reject rather than silently
counting as checked. Uninterpreted program metadata is reported as unresolved.

Implement in focused parts: program metadata reuse and typed inspection result;
bounded dynamic/string/symbol/hash/relocation/TLS/initialization checks; CLI; authored
positive/negative/oracle/growth tests; deliberate defects; independent review.

Read before implementation: ELF program loading, dynamic linking and symbol rules
at https://gabi.xinuos.com/elf/ ; existing docs/PROGRAM_PAYLOADS.md,
docs/GUEST_LOADING.md and the private ignored #16 research plan. Private findings
are not test fixtures or public documentation.

## Implemented contract

`ProgramPayloads::inspect_dynamic()` returns owned, immutable metadata after all
checks succeed. It reuses the existing program facts and `read_exact` source map;
it never reconstructs a dense image. There is no new dependency, unsafe code,
guest mapping, relocation application, import binding or execution.

The profile requires one nonempty PT_DYNAMIC, bounded to 4,096 records including
DT_NULL. The terminator has zero value and remaining padding records must be zero.
Singleton tags cannot repeat. DT_NEEDED and namespace lists preserve their order
within each tag; different tag groups are returned in tag order. Old/new encodings
of one namespace group cannot coexist. Duplicate namespace IDs in a group reject.

Every nonempty pointer read uses guest virtual coordinates and must fit within
one initialized PT_LOAD. Loads have checked size, address arithmetic, flags,
power-of-two alignment and file/VA congruence. Nonempty memory ranges cannot overlap;
empty loads own no addresses. There is no fallback to file/container coordinates,
BSS, neighboring mappings or zero-filled absent source bytes. The PT_DYNAMIC and
initialized PT_TLS addresses must translate to their declared logical file offsets.
Zero-sized tables do not dereference or prove availability of their pointer.

The recognized groups are deliberately limited:

| Group | Checks and retained result |
| --- | --- |
| STRTAB/STRSZ | Complete pair, first/last NUL, bounded referenced strings; suffix offsets are allowed |
| NEEDED/SONAME | Nonempty checked string references; no dependency resolution |
| SYMTAB/SYMENT | Complete pair, 24-byte records, zero STN_UNDEF, binding local/global/weak, type NOTYPE/OBJECT/FUNC/TLS, visibility 0-3 |
| HASH and explicit sizes | SysV bucket/chain bounds and agreement with explicit symbol/hash sizes; hash chains are not traversed or used for lookup |
| Defined symbols | Ordinary values cover load memory; functions cover initialized executable memory; SHN_ABS is a value; other reserved sections reject; TLS offsets fit its declared memory size |
| RELA/RELASZ/RELAENT | Complete triple, 24-byte records, checked symbol indexes, target extents and RELACOUNT prefix |
| JMPREL/PLTRELSZ/PLTREL | Complete triple, explicit RELA encoding, JUMP_SLOT or canonical NONE only |
| PT_TLS | At most one, file size no greater than memory size, checked end/alignment/congruence and initialized template source; zero tail is a declaration, not allocated TLS |
| Entry/INIT/FINI | Nonzero values have one proven initialized executable byte; this does not validate instructions or function extent |
| Initialization arrays | Complete pointer/size pairs, 8-byte records; values retained before relocation, never followed |
| PLTGOT | Source-check the first 8-byte word only; GOT extent/layout and binding policy remain unknown |
| Namespace extensions | Checked name offsets and group IDs, raw packed version bits retained; no version compatibility or ABI acceptance |
| Recognized attributes | Raw SYMBOLIC/BIND_NOW/FLAGS/FLAGS_1 and OS attributes retained; presence-only standard tags require zero value |

The namespace tags are `0x61000009/0d/0f/13/15` and
`0x61000041/43/45/47/49`; attribute tags are `0x61000011/17/19`.
The explicit HASH/SYM sizes are `0x6100003d/3f`. Name references in these namespace
records use the low 32 bits; upper bits remain raw declarations. Attribute-to-ID
relationships and attribute/version meaning are unresolved. Unknown tags,
including OS dynamic-data-relative pointers, return an unsupported reason.

RELA kinds are NONE (0), 64 (1), GLOB_DAT (6), JUMP_SLOT (7), RELATIVE (8) and
DTPMOD64 (16), DTPOFF64 (17), and TPOFF64 (18). Non-NONE destinations cover eight writable guest memory bytes,
including a declared BSS tail, and cannot overlap across both tables. NONE must
be entirely zero; RELATIVE must have symbol zero; ordinary symbol relocations
require a nonzero index. DTPMOD64 references must be TLS symbols, or symbol zero
for the current module. DTPOFF64/TPOFF64 require nonzero STT_TLS symbol indexes;
symbol-zero offset forms and all other TLS forms remain unsupported. The #65
extension uses the existing checked reader and separate preflight counters.
This inspector does not compute relocation values,
load bias, module IDs, addend overflow or final permissions. A later linker must
validate those operations and define its own supported semantics before writing.

Other program descriptors are counted as unresolved, even if their bytes are
available. Sections, notes, process/module parameters, unwind information, RELRO,
namespace compatibility, hash lookup correctness and initialization order remain
outside this contract. A checked result cannot authorize loading or execution.

## Budgets and cost

Per inspection: 4,096 dynamic records, 65,536 symbols and hash buckets,
1,000,000 combined RELA/PLT records, 4 MiB string bytes, 4,096 bytes per referenced
name, 65,536 entries per initialization array, and 64 MiB cumulative copied reads.
The read budget includes repeated reads, templates and tiny entry/GOT probes, and
is charged before allocation/read. Output vectors are bounded by the count limits;
the 64 MiB read budget alone is not a bound on total host allocation. These are
inspection budgets, not process-wide linking or gameplay memory budgets. #55's
separate container and logical source limits remain unchanged.

Every inspection also charges an `InspectionLimits` budget (`dynamic/budget.rs`).
Its counts are cumulative across all modules inspected with one budget, as in
sparse process planning ([plan](SPARSE_LOADING_PLAN.md)): 16,384 dynamic records
(each terminator included), 262,144 symbols, 1,000,000 relocations, 16 MiB string
bytes, 262,144 array entries and 256 MiB copied reads. A 256 MiB workspace limit
bounds peak accounted allocation: copies, output vectors, the string terminator
index, relocation targets, the tag map and retained results are reserved before
allocation and refunded on drop. It is accounted capacity, not allocator overhead
or RSS. A standalone inspection uses these defaults, so for it only the workspace
limit is not already implied by the per-inspection limits above.

For P program headers, D dynamic records, S string bytes, N symbols, H hash words,
R relocations, A array words and B copied bytes: time is
O(P log P + D log D + S + (D + N) log S + H + R log R +
(N + R + A + D) log P + B), conservatively including source-map searches under
#55's fixed span limit. Additional memory is O(P + D + S + N + R + A + B).
No input-controlled recursion or hash-chain traversal occurs. Two linear string
scans count, then index, terminators, so the index reserves exactly one word per
terminator; referenced suffixes use binary search rather than repeated
unbounded scans. Relocation destinations are sorted once to detect overlap.

The authored growth test checks 8, 128 and 4,096 symbols/relative relocations,
exact output records and a deterministic linear read-byte bound. A separate
64 MiB proven TLS source checks the cumulative budget after earlier metadata reads.
No synthetic fixture is derived from private inputs.

## CLI and acceptance

`neonwake inspect-dynamic <path>` retains the existing structural, source-map and
strict reconstruction results, then adds `dynamic_metadata`. It reports
`checked-subset`, `unsupported`, `rejected` or `not-attempted`, counts and stable
reason codes. It emits no input paths, names, addresses or payload bytes. Public
Debug implementations redact records too; callers must explicitly request names
or raw values through the library API.

Exit 0 requires both reconstruction and metadata checks to pass. Existing strict
reconstruction errors keep their exit status even if metadata succeeds; otherwise
metadata unsupported/absent/limit returns 3 and invalid metadata returns 1.
`inspect-module` keeps its existing behavior. Authentication, executable ABI and
execution remain unverified/not checked/not attempted respectively.

Windows acceptance at `bed5e49a`: formatting, workspace check/build, Clippy with
warnings denied, debug/release tests, authored replay and `--status` all pass.
Each test mode passes 522 tests with zero failures and 43 existing hardware tests
ignored. This CPU inspection change adds no GPU acceptance claim. Focused suites
pass 33 container tests and 7 CLI inspection tests. No new dependency or lockfile
change is required.

Eleven isolated compiled mutations are caught: VA translation, required terminator,
singleton tags, explicit/hash symbol-count agreement, overlapping destinations,
writable destinations, RELACOUNT prefix, TLS extent, GOT source, cumulative read
budget and preservation of reconstruction exit status. The first count-agreement
mutation survived because a second hash-size guard masked the test; a dedicated
regression was added and the corrected full sweep catches all eleven. Scratch
sources are restored and separate from the clean acceptance checkout.

Independent Astra review approves `bed5e49a` with no required findings, including
the algorithmic costs. It independently ran the 33 container and 7 CLI tests,
caught a compiled overlap mutation, and verified rejection of a string table
crossing adjacent guest LOADs even when file sources are contiguous. Approval is
limited to this metadata contract; it does not accept dependency PRs or startup.
Private read-only inspection evidence stays ignored/local and is not a public
fixture or target execution result.

Semantic references: [ELF program headers](https://gabi.xinuos.com/elf/07-pheader.html),
[dynamic linking](https://gabi.xinuos.com/elf/08-dynamic.html),
[symbols](https://gabi.xinuos.com/elf/05-symtab.html), and
[x64 relocations](https://docs.oracle.com/cd/E19120-01/open.solaris/819-0690/chapter6-62988/index.html).
Extension declarations are compatibility evidence, not proof of console startup.
No target execution or playability evidence is claimed. #16 remains open; #8 is
separate work and is not changed here.
