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
