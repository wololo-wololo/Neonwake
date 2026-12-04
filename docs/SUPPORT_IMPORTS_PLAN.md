# Support imports: classification and plan (#139)

This is the research record and plan for issue #139, written before any
runtime change. It covers the unresolved imports of the target title that no
other launch family (#130 to #138, #141) owns. The contract that was
implemented is in [SUPPORT_IMPORTS.md](SUPPORT_IMPORTS.md).

Exact module, library and symbol identities, call-site counts and per-row
evidence are private. They are kept in an ignored local matrix, never here.

## Starting point

On `main` (`cc79ac10`), the read-only `startup-check` of the three supplied
inputs stops at the dependency gate before any allocation or guest
instruction. With the private manifests of the families already on `main`,
723 symbol requirements are unresolved. The #128 private inventory
tentatively assigned 141 of them to this issue: 90 with a public name lead
and 51 with none.

## Classification method

Each row was classified on four independent axes. A row is never accepted on
a name match alone.

1. **Identity.**
   - A candidate name counts as the row's identity only if it reproduces the
     row's 11-character import identifier under the name-hash derivation that
     the console toolchain uses.
   - Public name lists and SDK stub declarations are only a source of
     candidates. A dictionary of ISO C, POSIX, Itanium C++ ABI and kernel
     names was hashed the same way to identify rows that had no lead.
   - After this pass, 55 of the 141 rows have a verified name. The other rows
     keep their lead, or no name, and are graded `lead` or `unknown`.
2. **Family and owner.** Each row is assigned to a functional family. A family
   that belongs to another launch issue's scope is proposed for that issue
   instead of being implemented here.
3. **Reach.** A private static pass over the supplied code finds the
   import-stub call sites:
   - It does a linear disassembly sweep and takes only direct calls and
     tail jumps.
   - It walks the graph breadth-first from each module's initializer and
     entry.
   - Each row is reported as `initializer-direct`, `entry-direct`,
     `not-direct-reached` or `no-direct-site`, with its hop distance.
   - Indirect calls are invisible to this pass, so `not-direct-reached` does
     not mean the row is never called. Being reached does not prove that the
     row runs before the first interactive screen either. L2/L4 execution
     decides that.
4. **Semantic evidence.** Each behavior is graded against primary sources:
   - ISO C11 for the C library, the Itanium C++ ABI for C++ runtime hooks.
   - Independent public console reimplementations for console-specific
     libraries. Their licenses are recorded, and no code is copied.
   - A behavior counts as qualified only where the sources agree. A path
     where they disagree, or that only one source covers, stays a
     first-stop refusal.

## Family findings

These are the families, without identities. The counts are aggregates.

| Family | Reach | Evidence | Decision |
| --- | --- | --- | --- |
| C runtime byte strings (copy, fill, length, compare, bounded copy and append, substring search, unsigned parse) | a companion module, not directly reached from its own roots; it is called through the main module | ISO C11 7.24, 7.22.1.4; names verified | **Implemented** |
| C++ pure-virtual handler | same companion | Itanium C++ ABI: never returns, terminates | **Implemented** as a terminal stop |
| Random bytes | main, entry-direct | sources agree for a non-null buffer of at most 64 bytes; they conflict on the null and oversized cases | **Implemented** for the agreed path only |
| Real-time clock (current tick, current date at an explicit UTC offset, date to and from Unix time) | main, entry-direct | sources agree on the tick epoch and unit, the date record layout and the validation order and codes; they conflict on the null codes for the current-time queries, on dates before 1970 and on time-zone semantics | **Implemented** for the agreed paths only |
| Real-time clock: local time, network time, RFC 3339 text | main and a companion | conflicting or single-source evidence | Stays unresolved |
| C runtime heap (named heap spaces, global delete, heap trace and error hooks, sanitizer and loader heap registration) | a companion initializer reaches part of it | needs a guest heap model and the process-parameter contract | Stays here; next obligation |
| C runtime formatted output | companion | variadic ABI and a format engine | Stays here |
| Process parameters and arguments | a companion initializer and main | coordinate with #140/#143 (linked image and caller arguments) | Stays here, coordinated |
| Crash-dump and debug-exception diagnostics | main entry and a companion initializer | registration is a lead; raising the exception must stop the session | Stays here |
| Kernel queries (hardware model, resource usage, memory locking, module segment info) | mixed | leads only | Stays here |
| Time-zone conversion, signals | companion | belong to kernel clock and signal scope | Proposed for #132 (and #133 for signal teardown) |
| Screenshot and content-sharing control | main | UI/platform feature control | Proposed for #136 |
| GPU upscaling dispatch generation | main | produces GPU dispatch packets | Proposed for #141, or a new child |
| Asynchronous memory and file command buffers | main | overlaps PRT mapping (#131) and file reads (#135) | Proposed new narrow child |
| JSON value and parser library; font rendering | companion; main | whole library interfaces | Proposed new narrow children |
| Unidentified rows (a few) | mixed | no verified name | Stay `unknown` and refused |

Every one of the 141 rows appears in exactly one family of the private
matrix. Each row records its owner, confidence, reach, and implementation
status or obligation. A proposed move is only a recommendation: the rows stay
unresolved and refused until the receiving issue qualifies them.

## Implementation plan

1. Add a `Service::SUPPORT` list beside `Service::NETWORK`, so tables that
   are indexed by the core services stay unchanged. Each support service is
   its own single-service catalog family, because none of them shares state.
   The 128-bit family mask still fits.
2. Implement the C runtime services on canonical guest memory through the
   sealed epoch's service access:
   - A pointer that a native implementation would dereference and that
     faults ends the session with the memory error.
   - Every read finishes before the whole destination is checked, and only
     then are bytes written, so no call leaves a partial result.
   - Scans read page-bounded chunks and fall back to single bytes, so they
     never fault past the byte a native scan would stop at.
   - Overlapping copies copy as `memmove`.
   - Substring search is Knuth-Morris-Pratt (linear) with a capped needle.
   - `strtoul` writes `ERANGE` into the calling thread's errno word on
     overflow. An unsupported base stops the session.
3. The pure-virtual handler ends the session with a new
   `Error::PureVirtualCall`.
4. Random bytes come from an explicitly installed entropy source. Without
   one the call stops the session; it never answers with invented bytes.
5. The real-time clock reads the session's explicit wall clock. A wall time
   that was never set stops the session. Validation codes follow the agreed
   order.
6. Add a `support_bound_symbol_requirements` count to the `startup-check`
   record, so the family's effect is visible on the real run.
7. Validate with authored fixtures:
   - every documented code and stop, faults, overlaps and page boundaries;
   - calendar edge cases against an independent oracle;
   - compiled mutations of each gate;
   - a 100-process repetition sweep;
   - an independent review.

Out of scope here: the heap, formatted output, process-parameter, diagnostic
and kernel-query obligations listed above. They remain the unresolved part of
#139, so this issue stays open.
