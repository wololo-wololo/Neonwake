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

Only three exact iced-x86 codes are admitted: VEX.128 VMOVUPS load/register-copy,
VMOVUPS store/register-copy, and VXORPS register/register/register-or-memory.
The existing decoder validates encodings before this allowlist; reserved fields,
LOCK, unsupported address forms and invalid instructions remain errors. Legacy
SSE, VEX.256, EVEX, VMOVAPS and floating-point arithmetic are not admitted.

Each of sixteen logical YMM registers contains 32 bytes. A successful register
destination receives the low 16 result bytes and clears the high 16. Both XOR
sources come from the old state even when the destination aliases a source.
VMOVUPS stores exactly the low 16 source bytes and preserves its entire source.
Integer flags and all unrelated registers are unchanged. These operations are
bytewise; they do not depend on host vector instructions or floating-point state.
YMM storage makes upper-zero behavior observable in tests without admitting
256-bit instructions or floating/vector arguments at the service boundary.

Memory operands reuse scalar address validation, logical FS/GS bases and the
lower-canonical guest address limit. A full 16-byte read or write goes through
the current participant in one operation. Unaligned and cross-page accesses
within a single mapping work. Cross-mapping, inaccessible, readonly store and
out-of-profile spans reject before canonical copy; no sequence of partial scalar
stores substitutes for the operation. This describes the canonical port's
existing synchronization contract, not a promise of hardware 128-bit atomicity.
RIP and register changes commit only after the operation succeeds.

Service callbacks save and restore the whole suspended register state, including
vectors. Ordinary guest calls retain the existing guest-register behavior; no
host vector registers or guest bytes are executed natively. Fresh entry uses the
existing deterministic zero register state, not a claimed retail initial YMM ABI.

## Costs and validation

Decode and vector computation are O(1), with a fixed 16-byte operand and no new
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
