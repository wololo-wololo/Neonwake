# Checked program payload inspection (#17)

Research and implementation plan, 2 December 2026. Depends on the module-container
reader introduced in #49. This change inspects initialized program-file bytes;
it does not authenticate, load or execute console modules.

## Research and contract

The [ELF header](https://gabi.xinuos.com/elf/02-eheader.html) and
[section rules](https://gabi.xinuos.com/elf/03-sheader.html) distinguish absent
tables from extended numbering. Zero section count alone cannot establish absence.
The [program loading contract](https://gabi.xinuos.com/elf/07-pheader.html)
separates initialized file bytes from memory zero tails. A file-range view must
never synthesize missing metadata or authorize execution.

[LSB program headers](https://refspecs.linuxbase.org/LSB_4.1.0/LSB-Core-generic/LSB-Core-generic/progheader.html)
define PT_GNU_RELRO as a region that may become read-only after relocation. It is
a non-owning file-range descriptor here, distinct from PT_SCE_RELRO's container
ownership. No guest protection change is implemented.

The [public format writer](https://github.com/ps5-payload-dev/sdk/blob/6dfb63e80473652badecb1bbe56897a884fd0733/samples/install_app/make_fself.py)
can clear section count while retaining other section fields. It emits data rows
for a fixed owner list, not every program descriptor. These are format facts;
no implementation or fixtures are copied from that GPL-3.0 source.

## Implementation plan

1. Reuse one checked immutable source map for strict reconstruction and a typed
   program-range view. Preserve envelope, references, owners, digests, physical
   and logical overlap, trailer and header-agreement validation.
2. Admit GNU_RELRO as a non-owner. Report missing known non-owning ranges as
   unavailable in the new view; strict reconstruction still requires all ranges.
3. Keep section fields uninterpreted in the new zero-count program profile.
   Nonzero section counts remain unsupported; retained fields mean unresolved,
   never absent. Do not follow section pointers or rewrite headers.
4. Bound program inspection to 256 MiB logical extents without dense allocation.
   Keep 64 MiB reconstruction and guest-memory limits unchanged. Reads preflight
   complete source coverage before touching caller storage; gaps and BSS fail.
5. Add redacted program coverage to inspect-module while preserving its strict
   success/exit contract. Partial availability never becomes full mapping success.
6. Validate authored exact bytes, failure atomicity, overlaps, limits, malformed
   inputs, mutations and increasing sizes. Require independent code/cost review.

No new dependency, unsafe code, guest mapping, console linking, decryption or
execution is planned. All private observations remain ignored and are not fixtures.
