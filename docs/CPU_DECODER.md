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
| `flow` | `Next`, `Jump(target)`, `Branch(target)`, `Call(target)`, `IndirectJump`, `IndirectCall`, `Return(extra stack bytes from ret imm16)`, or the terminal `Invalid`, `Truncated`, `Unsupported`, `OutOfRange` |
| `rip` | Resolved guest address of a RIP-relative operand, including LEA and `call [rip+disp]` slots |
| `traits` | `STACK`, `SEGMENT`, `SYSTEM`, `NON_TEMPORAL`, defined below |

Flow and traits are separate because they overlap: `call [rip+x]` is an indirect call
with a slot address, and `call fs:[rax]` is an indirect call that also uses FS and the
stack.

Traits, exactly:

- **`STACK`:** iced reports a write to RSP, implicit (PUSH, POP, CALL, RET, ENTER,
  LEAVE) or explicit (`sub rsp`, `mov rsp`, `xchg rsp`, `lea rsp`, `pop rsp`).
- **`SEGMENT`:** an FS or GS prefix, or any segment-register operand (MOV to or from
  a segment register, PUSH/POP FS/GS). LSS/LFS/LGS are rejected instead.
- **`SYSTEM`:** iced's privileged set (CPL0 instructions except VMCALL, plus IN, INS,
  OUT, OUTS, CLI and STI); iced's interrupt and exception flow (INT n, INT1, INT3,
  UD1, UD2); calls without a target (SYSCALL, SYSENTER, VMCALL, VMMCALL, VMGEXIT,
  TDCALL, SEAMCALL and similar); and these mnemonics: CPUID, RDTSC, RDTSCP, RDPMC,
  RDPID, RDPRU, XGETBV, RDFSBASE, RDGSBASE, WRFSBASE, WRGSBASE, SGDT, SIDT, SLDT, STR,
  SMSW, LSL, LAR, VERR, VERW, MONITORX, MWAITX, TPAUSE, UMWAIT, UMONITOR, CLZERO,
  RDPKRU, WRPKRU, SENDUIPI, CLUI, STUI, TESTUI, RDSSPD, RDSSPQ, INCSSPD, INCSSPQ,
  WRSSD, WRSSQ, WRUSSD, WRUSSQ, SAVEPREVSSP, RSTORSSP, SETSSBSY, CLRSSBSY, ENCLU,
  ENCLV, ENCLS, GETSEC and VMFUNC. Some of these are also in the privileged set.
- **`NON_TEMPORAL`:** MOVNTI, MOVNTDQ, MOVNTPS, MOVNTPD, MOVNTQ, MOVNTSD, MOVNTSS,
  MASKMOVQ, MASKMOVDQU, VMOVNTDQ, VMOVNTPS, VMOVNTPD and VMASKMOVDQU, in any VEX or
  EVEX form. MOVNTDQA is a load and is not included.

API: `decode(address, bytes) -> Result<Vec<Decoded>, Error>` for one range, and
`decode_functions(&[(address, bytes)]) -> Result<Vec<Vec<Decoded>>, Error>` for a batch.

## Rules

- **Nothing is skipped.** Records tile the input. Decoding stops at the first
  instruction that cannot be trusted, with one terminal record at its offset that
  covers every remaining byte, because no later instruction boundary is trusted:
  `Invalid` (iced rejects the bytes), `Truncated` (the input ends inside an
  instruction), `Unsupported` or `OutOfRange`. Records before it are kept, and in a
  batch the other ranges are unaffected.
- **No wrapped addresses.** iced computes targets modulo 2^64. The adapter recovers the
  sign-extended displacement and adds it with a checked add, so a branch or
  RIP-relative operand below zero or above `u64::MAX` gives `OutOfRange`.
- **Vendor-dependent forms reject.** Decoding uses AMD rules, matching the AMD64
  guest. The host may be Intel and run the code natively, so every form whose length
  or meaning differs between the vendors is `Unsupported`: 66-prefixed near branches,
  LOOP/JRCXZ, returns and indirect CALL/JMP (16-bit on AMD, 64-bit on Intel), and UD0
  (2 bytes on AMD, 3 or more on Intel). 67-prefixed EIP-relative operands are also
  rejected. 67-prefixed LOOP/JECXZ only select ECX, on both vendors, and are
  classified as branches.
- **Far, privilege-changing and absent forms reject.** Far CALL/JMP through memory,
  far returns (RETF), IRET/IRETD/IRETQ, UIRET and LSS/LFS/LGS are `Unsupported`, as
  are instructions the guest CPU lacks and that would raise #UD there: XBEGIN, XABORT,
  XEND, XTEST, MOVDIRI, MOVDIR64B, ENQCMD and ENQCMDS. Far direct branches and JMPE
  do not decode in 64-bit mode (`targetless_branches_do_not_decode`).
- **Caps before work.** Each range must be 1 to `MAX_FUNCTION_BYTES` (4 KiB) bytes, and
  `address + length` must not overflow. A batch takes 1 to `MAX_FUNCTIONS` (64) ranges
  and at most `MAX_CODE_BYTES` (64 KiB) in total. All are checked before any decoding,
  and failures return `Error::Limit` or `Error::Range`. These are the only errors.

## Relocation and re-encoding

Step 2 of #63 asks for branch and RIP-relative relocation on authored streams. This
adapter proves the decode side: resolved targets move exactly with the base address,
and a target that would leave the address space stops decoding. Re-encoding an
instruction at a moved address is deferred until a patch strategy is admitted. That
change will enable iced's `encoder` feature, with its own dependency record, and add a
decode, re-encode and decode test at moved addresses.

## Costs

For B input bytes, I instructions and F ranges: O(B) time per range and O(F + B) for
a batch, with I <= B. Each instruction is decoded once (at most 15 bytes read) and
classified in constant time: fixed `matches!` sets, at most five operands, and iced's
per-instruction used-register list, which is a few entries. There is no control-flow
walk or recursion.

Output memory is exact rather than amortized. Every record covers at least one byte,
so each range reserves B records of 40 bytes once and never reallocates: one
allocation per range, plus the outer `Vec` of F ranges for a batch, O(F + B) memory
with I records used. iced's instruction-info buffers are created once per call and
reused across a batch.

Deterministic counts from `work_and_output_grow_linearly`. The input repeats one
authored 16-byte, four-instruction block (ALU, MOV imm, RIP-relative LEA, NOP). The
decoder runs once per record, so the records column is also the number of decode
steps; it is not a separate measurement:

| Input | Records | RIP-relative records | Output allocations | Reserved record bytes |
| --- | --- | --- | --- | --- |
| 16 bytes | 4 | 1 | 1 | 640 |
| 256 bytes | 64 | 16 | 1 | 10,240 |
| 4,096 bytes | 1,024 | 256 | 1 | 163,840 |
| 1 x 64-byte range | 16 | 4 | 2 | 2,560 |
| 8 x 64-byte ranges | 128 | 32 | 9 | 20,480 |
| 64 x 64-byte ranges | 1,024 | 256 | 65 | 163,840 |

A batch's outer `Vec` adds F 24-byte headers. Allocation counts follow from the code
and the tested capacities (`capacity() == B` for every range). No allocator was
instrumented, because that would need unsafe code.

Release build sizes on x86_64-pc-windows-msvc, Rust 1.98.1, comparing the base commit
(`7c0b7a00`) with this change:

| Artifact | Without | With | Delta |
| --- | --- | --- | --- |
| `libnw_exec.rlib` | 477,402 | 508,058 | +30,656 bytes |
| `nw-exec` unit-test binary | 763,392 | 1,288,192 | +524,800 bytes |
| `nw-exec-probe.exe` | 443,392 | 443,392 | 0 |

The adapter is not reachable from non-test code yet, so the probe does not change and
the rlib grows only by its metadata. The test binary delta includes the adapter,
iced's decoder and instruction-info tables, and the new tests. One test formats iced
`Code` names, which links iced's name table, so the delta is an upper bound for what a
consumer will pay. The `iced-x86` rlib itself is 11.8 MB, mostly metadata and unused
generic code. These are sizes, not timings. Throughput was not measured.

## Tests

Encodings are authored from the Intel SDM and AMD APM opcode maps. No captured,
extracted or game code is used.

- Every flow class, including LOOP/JRCXZ and their 67-prefixed ECX forms, negative
  `call rel32`, `ret imm16` with 8 and 0xffff, and both indirect forms.
- Branch and RIP-relative targets: positive, negative, to zero, to `u64::MAX`, and
  `OutOfRange` for underflow and overflow with rel8, rel32 and disp32, including one
  positioned after earlier good records.
- Relocation by shift invariance: one authored stream with CALL, Jcc, JMP rel32, LOOP,
  JMP rel8, RIP-relative LEA and `call [rip+disp]`, decoded at a low base and moved by
  deltas from 1 up to the highest base that still fits below `u64::MAX`. Every target
  and slot moves by exactly the delta; offsets, lengths, flows and traits are
  unchanged. Moved past that limit, it stops with `OutOfRange` at the first escaping
  target.
- Every rejected form listed above, each after a NOP so the terminal record's offset is
  checked, and a check that iced's only direct branches without a relative target (far
  pointers, JMPE) decode as invalid in 64-bit mode.
- Every trait member listed above, combined traits, STACK on RET, ENTER, LEAVE, PUSH,
  POP RSP, XCHG, MOV and LEA, and negative cases (`mov rax,rsp`, `[rsp-8]`,
  `cmp rsp,rax`, MOVNTDQA).
- Truncation at every prefix length of seven multi-byte instructions (prefixes, REX,
  VEX, ModRM/SIB, disp32, imm64), alone and after a complete instruction.
- Seven opcodes invalid in 64-bit mode, followed by valid bytes that must not be decoded.
- Caps: empty, oversize and overflowing ranges, batch count, an aggregate of exactly
  `MAX_CODE_BYTES` (16 x 4 KiB) accepted and one byte more rejected before any work.
- A rejected instruction in one batch range leaves the other ranges decoded.
- Cross-check in `audit.rs`: all 339 encoding forms the fixture translator accepts
  (every register, immediate form, red-zone displacement, TLS offset and self-XOR XMM
  pair) are admitted by `translate`, and the decoder yields the same boundaries, and the
  same import slot that the auditor pins. The audited alignment query is one unit of
  two decoded instructions.

Mutations caught by these tests, then reverted: wrapping target resolution,
truncation reported as invalid, decoding past a terminal record, inverted RSP-write
check, doubled aggregate cap, GS ignored, EIP-relative accepted, 16-bit branches
accepted, a non-temporal mnemonic removed, wrong terminal length, Intel instead of
AMD decoding; and after review, dropping RETNW, RETF, IRETQ, LFS, UD0, XBEGIN,
MOVDIRI, RDPRU, MOVNTSS, VMASKMOVDQU or the segment-register operand check, losing
the `ret imm16` value, growing output instead of reserving it, and reporting
`OutOfRange` as `Unsupported`. Dropping CLRSSBSY survives because iced's privileged
set already covers it. Dropping the far `m16:64` codes cannot be observed with AMD
decoding, which ignores REX.W there; they are kept for Intel decoding.

## What it does not prove

- **Code discovery.** It decodes only ranges the caller declares. A linear decode
  cannot tell code from embedded data such as jump tables, literal pools or padding.
  Data that happens to decode is reported as instructions.
- **Indirect targets.** Indirect jumps, calls and returns are classified, not resolved.
  A RIP-relative slot address says where a pointer is stored, not what it holds.
- **Branch target validity.** Targets are resolved, not checked against executable
  ranges, instruction boundaries or other modules.
- **Host support.** Instructions that decode the same on both vendors can still be
  missing on the host, for example AMD-only CLZERO, MONITORX or SSE4a MOVNTSD on an
  Intel host. The adapter does not check host CPUID; the coordinator must.
- **Semantics or safety.** A record is not permission to access memory or execute.
  Classification depends on iced's instruction tables, which have not been audited
  here. EVEX (AVX-512) and 3DNow! encodings decode as iced defines them, with no
  policy of their own; the `mvex` feature is off, so MVEX encodings are invalid.

Before this feeds execution, the coordinator needs executable-range ownership from
#64, admission rules per trait, and a decision on whether direct execution or
translated blocks consume these records.
