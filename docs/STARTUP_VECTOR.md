# Canonical startup vector operations

Part of #63 and #66. Research dated 3 December 2026; base #113.

## Why these instructions

Bounded private static research traced a relocated constructor-table slot to
initialized executable code. The selected companion's first reverse constructor
executes VEX.128 VXORPS and a VEX.128 VMOVUPS store before its first outgoing
call or conditional branch. Its empty forward table is skipped. The destination
lies in a writable segment's zero-filled tail. The scalar Machine rejected this
pair, so even successfully admitted linking and initialization could not pass it.
This establishes a static prerequisite, not a title execution result or a complete
startup path. Detailed addresses, sampled bytes and disassembly remain private.

The implementation and fixtures are independently authored from the public
instruction contract. References are Intel SDM revision 088,
[MOVUPS, volume 2B](https://cdrdv2-public.intel.com/858447/253667-088-sdm-vol-2b.pdf),
pages 4-127 through 4-129, and
[XORPS, volume 2D](https://cdrdv2-public.intel.com/858449/334569-088-sdm-vol-2d.pdf),
pages 6-44 through 6-45. No external implementation or target code is adapted.

## Admitted contract

Fourteen exact iced-x86 codes are admitted: VEX.128/256 VMOVUPS and VEX.128/256
VMOVDQU load/register-copy and store/register-copy, and VEX.128 VXORPS/VPXOR
register/register/register-or-memory, VEX.128 VMOVD from a 32-bit scalar,
VEX.128 VPSHUFB, and both VEX.128 VMOVDQA moves.
The existing decoder validates encodings before this allowlist; reserved fields,
LOCK, unsupported address forms and invalid instructions remain errors. Legacy
SSE, VEX.256 arithmetic, EVEX, VMOVAPS and floating-point arithmetic are not admitted.

Each of sixteen logical YMM registers contains 32 bytes. A successful register
destination receives the low 16 result bytes and clears the high 16 for
VEX.128, or replaces all 32 bytes for VEX.256. Both XOR
sources come from the old state even when the destination aliases a source.
VMOVUPS and VMOVDQU store exactly 16 or 32 source bytes according to its encoded width
and preserves its entire source.
Integer flags and all unrelated registers are unchanged. These operations are
bytewise; they do not depend on host vector instructions or floating-point state.
YMM storage makes both upper-zero and full-width copy behavior observable;
floating/vector arguments at the service boundary remain unsupported.

Memory operands reuse scalar address validation, logical FS/GS bases and the
lower-canonical guest address limit. A full 16- or 32-byte read or write goes through
the current participant in one operation. Unaligned and cross-page accesses
within a single mapping work. Cross-mapping, inaccessible, readonly store and
out-of-profile spans reject before canonical copy; no sequence of partial scalar
stores substitutes for the operation. This describes the canonical port's
existing synchronization contract, not a promise of hardware vector atomicity.
RIP and register changes commit only after the operation succeeds.

Service callbacks save and restore the whole suspended register state, including
vectors. Ordinary guest calls retain the existing guest-register behavior; no
host vector registers or guest bytes are executed natively. Fresh entry uses the
existing deterministic zero register state, not a claimed retail initial YMM ABI.

## Costs and validation

Decode and vector computation are O(1), with a fixed maximum 32-byte operand and no new
per-instruction heap allocation. Memory access retains the canonical mapping
lookup and lock costs; it does not scan modules or split the operand. The inline
register record grows from 160 to 672 bytes. Scalar execution stages an explicit
160-byte scalar temporary and commits only integer state; vector execution
stages its fixed-width sources before committing
the destination. Both use the same decoded operand storage, avoiding a separate
vector payload alongside the scalar operands. Bounded callback records grow by
512 bytes each, with at most eight retained. Independent review measures the
scalar path against the original baseline. This is a correctness slice with no
throughput claim; future optimization must preserve fault and continuation tests.

Authored checks cover every vector register, both move register encodings,
source/destination aliases, independently calculated u128 XOR results, upper
zeroing, flags, unaligned/cross-page access, canonical aliases, RIP-relative and
FS/SIB addressing, startup zero stores, service callback restoration, whole-span
failures and encoding refusals. The 1/8/64-store cases verify 16/128/1024 output
bytes and 3/10/66 executed instructions, on model and native canonical ports.
These are deterministic operation counts, not hardware timing measurements.

The PR records independent source/cost review, compiled mutations, 100 repeats
of threaded cases, pinned workspace checks and Windows/Linux CI. These tests
do not establish the target TCB layout, companion caller arguments, provider
identities, full SIMD support, target startup or rendering.


The 4 December startup retry reached a VEX.256 VMOVUPS load and store. The
extension admits those two exact codes. Authored tests cover every register
pair in both encodings and both canonical backends, unaligned/cross-page
32-byte loads and stores, canonical aliases and an accessible 16-byte prefix
whose second half is inaccessible. Private instruction bytes remain local.

A subsequent startup retry reached VEX.256 VMOVDQU. Its two exact encodings
reuse the full-width byte transfer and the same register/memory/fault tests.
The public reference is Intel SDM volume 2B, MOVDQU/VMOVDQU instruction entry.

VEX.128 VPXOR is also reached during initialization and shares the bytewise
XOR path. Register-pair and unaligned-memory tests cover both XOR encodings.
Reference: Intel SDM volume 2B, PXOR/VPXOR instruction entry.

The later VEX.128 VMOVDQU stop adds its two move encodings, including upper
half clearing on register destinations. The 128-bit pair/memory tests cover it.

The runtime memory-fill path additionally requires VMOVD, VPSHUFB and VMOVDQA.
VMOVD reads exactly four scalar bytes and clears the remaining vector bytes.
VPSHUFB selects each low-lane byte using the low four control bits or writes
zero when control bit 7 is set; both sources are read before any destination
change. VMOVDQA requires a 16-byte aligned guest memory address and stops with
`Range` before access on misalignment. References: Intel SDM volume 2B, MOVD,
PSHUFB and MOVDQA entries in the
[public instruction reference](https://cdrdv2-public.intel.com/671110/325383-sdm-vol-2abcd.pdf).
All computation and storage remain bounded by 32 bytes.

## Quadword add and extracts (#214)

A later bounded startup retry stopped at VEX.128 VPADDQ, and the next inspected
block needs VMOVQ to a 64-bit scalar and VPEXTRQ. Private addresses and bytes
remain local. The contract comes from Intel SDM Vol. 2 (325383-078US), volume 2B:
[PADDB/PADDW/PADDD/PADDQ](https://cdrdv2-public.intel.com/671110/325383-sdm-vol-2abcd.pdf)
pages 4-210 through 4-216, MOVD/MOVQ pages 4-56 through 4-59 and
PEXTRB/PEXTRD/PEXTRQ pages 4-288 through 4-290.

Three more exact iced-x86 codes are admitted: VEX.128.66.0F.WIG D4 (VPADDQ
xmm, xmm, xmm/m128), VEX.128.66.0F.W1 7E (VMOVQ r64/m64, xmm) and
VEX.128.66.0F3A.W1 16 ib (VPEXTRQ r64/m64, xmm, imm8). The decoder already
refuses VEX.L=1 and non-1111b VEX.vvvv for the two extracts. W0 encodings
(VMOVD r32/m32, xmm and VPEXTRD), the other VMOVQ forms, legacy SSE, their
VEX.256 and EVEX forms and LOCK are not admitted.

VPADDQ adds two independent 64-bit lanes with wraparound; no carry crosses bit
64. Both sources are read before the destination is written, so aliases use old
values, and the destination's upper 16 bytes are cleared. VMOVQ stores or
transfers the low quadword; VPEXTRQ selects the quadword with imm8 bit 0 and
ignores bits 7:1. Both preserve the whole source vector, write all 64 bits of a
register destination, and store exactly eight bytes to a memory destination.
Flags are unchanged by all three.

Memory operands use the same checked path as above: one whole 16-byte read or
8-byte write through the current participant, any alignment, refused before any
commit when the span is readonly, unmapped, crosses mappings or leaves the
canonical profile. Each operation is O(1) time on fixed 16-byte operands with no
heap allocation and no new register storage.

## Scalar quadword load into XMM

The next measured startup stop requires VEX.128.66.0F.W1 6E (`VMOVQ xmm,
r64/m64`). It reuses the scalar move path: exactly eight source bytes become the
low quadword and every remaining logical YMM byte is zero. GPRs, flags and other
vectors are unchanged. Faults commit neither RIP nor destination state. The
other VMOVQ encodings remain separately gated as described above.

Reference: [Intel SDM Vol. 2B revision 088, MOVD/MOVQ](https://cdrdv2-public.intel.com/858447/253667-088-sdm-vol-2b.pdf),
pages 4-56 through 4-59. Authored tests cover all 256 GPR/XMM pairs, both canonical
backends, exact-width reads at mapping boundaries, unaligned/cross-page access,
whole-span faults and reserved encodings. Execution remains O(1), with eight
source bytes, fixed 32-byte destination storage and no new allocation.

The following stop requires VEX VPBROADCASTQ. Its exact 128/256-bit codes read
one low quadword from XMM or m64 and repeat it into two/four destination lanes.
The 128-bit form clears the upper YMM half; sources and flags stay unchanged.
Alias pairs read the old source. The same eight-byte whole-span memory checks
apply. O(1) work and fixed 32-byte storage; no new allocation. All register pairs,
widths, exact-boundary loads, faults and reserved encodings are tested on both
backends. Reference: Intel's public [VPBROADCAST instruction contract](https://www.intel.com/content/dam/develop/external/us/en/documents/319433-024-697869.pdf),
including VEX.W=0 and reserved vvvv, distinct from EVEX.

The subsequent VEX.256 VPERMQ immediate form selects each of four quadwords
using successive two-bit fields of imm8. It stages the entire old 32-byte source,
including for aliases, then replaces the destination without changing flags.
A memory source is one checked whole 32-byte read. All selectors, every register
pair, aliases, unaligned/boundary reads and faults are tested. Cost is fixed four
lane copies with no allocation. Reference: Intel SDM VPERMQ instruction entry;
only VEX.256.66.0F3A.W1 00 /r ib is admitted, not EVEX or variable selectors.

The later VMOVQ memory-load stop adds VEX.128.F3.0F 7E (XMM from XMM/m64)
and VEX.128.66.0F D6 (XMM/m64 from XMM). Both transfer only the low eight bytes;
vector destinations clear bits above 63 and memory destinations write exactly
eight bytes. They reuse the existing low-quadword transfer helper. Every register
pair and alias, exact-width memory boundaries, neighbor preservation and faults
are covered on both canonical backends. Reference: Intel SDM Vol. 2B revision
088, MOVQ entry, distinct from the MOVD/MOVQ scalar-register entry.

The scalar startup machine also admits unsigned `DIV r/m8`, `r/m16`, `r/m32`,
and `r/m64`. It divides the full implicit double-width dividend, snapshots
aliased divisors, preserves undefined flags deterministically, and stops with
`guest-divide-error` on zero or quotient overflow without committing registers
or RIP. Memory faults also leave registers unchanged. Cost is O(1), with one
bounded read and no allocation. Contract: [Intel DIV](https://intel.github.io/SDM/instruction/DIV.html).

VEX.128/256 `VMOVNTDQ` stores use the aligned canonical write path: exactly 16
or 32 bytes, with matching address alignment and no vector/flag changes. The
non-temporal cache hint does not change canonical bytes. `SFENCE` has no deferred
stores to drain: each canonical write makes bytes visible to admitted CPU participants before the
next instruction, satisfying store-before-store ordering. Backing versions publish
at CPU epoch seal, and GPU ownership stays excluded until that transfer. No host instruction
or write-combining buffer is used. [Intel MOVNTDQ contract](https://cdrdv2-public.intel.com/858447/253667-088-sdm-vol-2b.pdf).

BMI2 `SHLX`, `SHRX` and `SARX` admit their exact VEX 32/64-bit register/memory
forms. Count masks are 31/63, operands are read before any destination write,
32-bit results zero-extend, and all flags are preserved. Memory faults leave
registers unchanged. These fixed-width operations allocate nothing and cost O(1).
Contract: Intel SDM Vol. 2B, SARX/SHLX/SHRX.

Register-base `BT` supports 16/32/64-bit register or immediate offsets modulo
the register width, updates CF only and preserves undefined flags deterministically.
Memory bit-string addressing remains refused. Contract: [Intel BT](https://intel.github.io/SDM/instruction/BT.html).

VEX.128/256 `VPCMPEQB` compares each byte of the old source operands and writes
FF or 00; the 128-bit result clears its upper modeled half. `VPTEST` reads both
whole operands before changing flags, computes ZF from AND and CF from AND-NOT,
clears OF/SF/AF/PF and leaves all vector registers untouched. Faults commit neither
flags nor registers. Work is bounded by 32 bytes, with no allocation. See Intel
SDM PCMPEQB and PTEST instruction entries.

`VPCMPISTRI` admits unsigned-byte equal-any and equal-each with implicit null
termination, all four polarity choices, lowest/highest index and ignored imm8[7].
It reads both complete 16-byte inputs before writing zero-extended ECX and its
six arithmetic flags. Word/signed-element/range/ordered modes refuse explicitly.
Cost is at most 16×16 byte comparisons, with no allocation. Intel SDM Vol. 2B
section 4.1 defines invalid-element aggregation and polarity; the PCMPISTRI
entry defines ECX and flags.

VEX.128/256 `VPADDD` adds independent wrapping 32-bit lanes. `VPSHUFD` applies
its four immediate selectors independently within each 128-bit lane, including
source/destination aliases. Both clear the upper half on a 128-bit result and
preserve flags. `VMOVD r32/m32,xmm` transfers only the low four bytes; GPR outputs
zero-extend and memory outputs preserve neighboring bytes. Work is bounded by
32 bytes with no allocation (Intel SDM PADDD, PSHUFD and MOVD entries).

`LOCK INC/DEC` memory forms use the coordinator's indivisible atomic-add path
for 1/2/4/8-byte operands, preserving CF and deriving the other arithmetic flags
from the returned old value. As with the existing atomic profile, misaligned
operands refuse. Register destinations with LOCK refuse. Work and storage are
constant; concurrent authored participants verify alias visibility and no lost
increments. Contract: Intel INC/DEC and LOCK instruction entries.

`CBW/CWDE/CDQE` sign-extend the implicit accumulator to the next width;
`CWD/CDQ/CQO` fill the corresponding high dividend register from its sign.
They preserve flags and obey partial 16-bit writes and 32-bit zero extension.
They perform constant work with no memory access (Intel accumulator-conversion entries).
