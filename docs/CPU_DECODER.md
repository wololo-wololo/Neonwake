# x86-64 decoder adapter (#63 experiment)

Status, 2 December 2026: a bounded experiment for step 2 of #63. It is not wired into
execution, admits nothing and does not replace the fixture auditor in
`crates/nw-exec/src/audit.rs`, which remains the only path to native execution
([execution boundary](EXECUTION_BOUNDARY.md)). The later execution coordinator is
expected to consume it.

## What it is

`crates/nw-exec/src/decode.rs` is a private module that forbids unsafe code. It wraps
[iced-x86](https://github.com/icedland/iced) 1.21.0 with only the `std`, `decoder` and
`instr_info` features ([dependency review](DEPENDENCIES.md)). No iced type leaves the
module. Callers get one Neonwake record per instruction:

| Field | Meaning |
| --- | --- |
| `offset`, `length` | Position within the decoded range, in bytes |
| `flow` | `Next`, `Jump(target)`, `Branch(target)`, `Call(target)`, `IndirectJump`, `IndirectCall`, `Return`, or the terminal `Invalid` / `Truncated` |
| `rip` | Resolved guest address of a RIP-relative operand, including LEA and `call [rip+disp]` slots |
| `traits` | `STACK` (writes RSP, implicitly or explicitly), `SEGMENT` (FS/GS prefix), `SYSTEM` (privileged, interrupts, UD, calls without a target such as SYSCALL/VMMCALL, CPUID, timers, RDPID, XGETBV, FS/GS base access, RTM), `NON_TEMPORAL` (non-temporal stores) |

Flow and traits are separate because they overlap: `call [rip+x]` is an indirect call
with a slot address, and `call fs:[rax]` is an indirect call that also uses FS and the
stack.

API: `decode(address, bytes) -> Result<Vec<Decoded>, Error>` for one range, and
`decode_functions(&[(address, bytes)]) -> Result<Vec<Vec<Decoded>>, Error>` for a batch.

## Rules

- **Nothing is skipped.** Records tile the input. Undecodable bytes end the range
  with one `Invalid` record, or `Truncated` when the input ends inside an instruction.
  That record covers every remaining byte, because no later instruction boundary is
  known.
- **No wrapped addresses.** iced computes targets modulo 2^64. The adapter recovers the
  sign-extended displacement and adds it with a checked add, so a branch or
  RIP-relative operand below zero or above `u64::MAX` returns `Error::Range`.
- **Vendor-dependent forms reject.** Decoding uses AMD rules, matching an AMD64 guest.
  Operand-size-prefixed near branches (16-bit on AMD, ignored on Intel) and
  67-prefixed EIP-relative operands return `Error::UnsupportedInstruction`, as does a
  direct branch with no near target.
- **Caps before work.** Each range must be 1 to `MAX_FUNCTION_BYTES` (4 KiB) bytes, and
  `address + length` must not overflow. A batch takes 1 to `MAX_FUNCTIONS` (64) ranges
  and at most `MAX_CODE_BYTES` (64 KiB) in total. All are checked before any decoding,
  and failures return `Error::Limit` or `Error::Range`.

## Costs

For B input bytes, I instructions and F ranges: O(B) time and O(I) output per range,
and O(F + B) time with O(F + I) output for a batch, with I <= B. Each instruction is
decoded once (at most 15 bytes read) and classified in constant time: fixed
`matches!` sets and a scan of iced's per-instruction used-register list, which is a
few entries. There is no control-flow walk or recursion. Output is one `Vec` per range,
grown by doubling, with 40-byte records. iced's instruction-info buffers are reused
across a batch.

Deterministic counts from `work_and_output_grow_linearly`. The input repeats one
authored 16-byte, four-instruction block (ALU, MOV imm, RIP-relative LEA, NOP):

| Input | Instructions decoded = records | RIP-relative records | Record bytes |
| --- | --- | --- | --- |
| 16 bytes | 4 | 1 | 160 |
| 256 bytes | 64 | 16 | 2,560 |
| 4,096 bytes | 1,024 | 256 | 40,960 |
| 1 x 64-byte range | 16 | 4 | 640 |
| 8 x 64-byte ranges | 128 | 32 | 5,120 |
| 64 x 64-byte ranges | 1,024 | 256 | 40,960 |

Release build sizes on x86_64-pc-windows-msvc, Rust 1.98.1, comparing the base commit
(`7c0b7a00`) with this change:

| Artifact | Without | With | Delta |
| --- | --- | --- | --- |
| `libnw_exec.rlib` | 477,402 | 504,950 | +27,548 bytes |
| `nw-exec` unit-test binary | 763,392 | 1,064,448 | +301,056 bytes |
| `nw-exec-probe.exe` | 443,392 | 443,392 | 0 |

The adapter is not reachable from non-test code yet, so the probe does not change and
the rlib grows only by its metadata. The test binary delta includes the decoder,
iced's decoder and instruction-info tables, and the new tests, so it is an upper bound
for what a consumer will pay. The `iced-x86` rlib itself is 11.8 MB, mostly metadata
and unused generic code. These are sizes, not timings. Throughput was not measured.

## Tests

Encodings are authored from the Intel SDM and AMD APM opcode maps. No captured,
extracted or game code is used.

- Every flow class, including LOOP/JRCXZ, `ret imm16` and both indirect forms.
- Branch and RIP-relative targets: positive, negative, to zero, to `u64::MAX`, and
  rejection of underflow and overflow for rel8, rel32 and disp32.
- Every trait, combined traits, and negative cases (`mov rax,rsp`, `[rsp-8]`,
  `cmp rsp,rax`, MOVNTDQA as a load).
- Truncation at every prefix length of seven multi-byte instructions (prefixes, REX,
  VEX, ModRM/SIB, disp32, imm64), alone and after a complete instruction.
- Seven opcodes invalid in 64-bit mode, followed by valid bytes that must not be decoded.
- Caps: empty, oversize and overflowing ranges, batch count and aggregate bytes, with
  the aggregate cap shown to fail before a decoding error in the first range.
- Cross-check in `audit.rs`: all 339 encoding forms the fixture translator accepts
  (every register, immediate form, red-zone displacement, TLS offset and self-XOR XMM
  pair) are admitted by `translate`, and the decoder yields the same boundaries, and the
  same import slot that the auditor pins. The audited alignment query is one unit of
  two decoded instructions.

Mutations caught by these tests, then reverted: wrapping target resolution,
truncation reported as invalid, decoding past a terminal record, inverted RSP-write
check, doubled aggregate cap, GS ignored, EIP-relative accepted, 16-bit branches
accepted, a non-temporal mnemonic removed, wrong terminal length, and Intel instead of
AMD decoding.

## What it does not prove

- **Code discovery.** It decodes only ranges the caller declares. A linear decode
  cannot tell code from embedded data such as jump tables, literal pools or padding.
  Data that happens to decode is reported as instructions.
- **Indirect targets.** Indirect jumps, calls and returns are classified, not resolved.
  A RIP-relative slot address says where a pointer is stored, not what it holds.
- **Branch target validity.** Targets are resolved, not checked against executable
  ranges, instruction boundaries or other modules.
- **Semantics or safety.** A record is not permission to access memory or execute.
  Classification depends on iced's instruction tables, which have not been audited
  here. EVEX (AVX-512) and 3DNow! encodings decode as iced defines them, with no
  policy of their own; the `mvex` feature is off, so MVEX encodings are invalid.

Before this feeds execution, the coordinator needs executable-range ownership from
#64, admission rules per trait, and a decision on whether direct execution or
translated blocks consume these records.
