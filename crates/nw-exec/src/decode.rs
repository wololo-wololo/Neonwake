//! Bounded x86-64 decoder adapter over iced-x86 (#63 experiment).
//!
//! iced-x86 types stay inside this module; callers see only Neonwake records.
//! This classifies instructions in caller-declared byte ranges. It does not
//! discover code, resolve indirect targets, tell code from embedded data, or
//! authorize any memory access. Nothing executes these records yet; the fixture
//! auditor in `audit.rs` remains the only admission path. See docs/CPU_DECODER.md.
#![forbid(unsafe_code)]
// Consumed by tests until the execution coordinator adopts it.
#![cfg_attr(not(test), allow(dead_code))]
use crate::{Error, MAX_CODE_BYTES, MAX_FUNCTION_BYTES, MAX_FUNCTIONS};
use iced_x86::{
    Code, Decoder, DecoderError, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory,
    InstructionInfoOptions, Mnemonic, OpAccess, OpKind, Register,
};
use nw_memory::GuestVa;

const _: () = assert!(MAX_FUNCTION_BYTES <= u16::MAX as usize);

/// Control flow of one record. `Invalid`, `Truncated`, `Unsupported` and
/// `OutOfRange` are terminal: the record covers every remaining byte, because
/// no later instruction boundary is trusted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Flow {
    Next,
    Jump(GuestVa),
    Branch(GuestVa),
    Call(GuestVa),
    IndirectJump,
    IndirectCall,
    /// Near return; the value is the extra stack bytes `ret imm16` releases.
    Return(u16),
    Invalid,
    Truncated,
    /// Decodes, but its decoding differs between vendors, it changes privilege
    /// or segment, or the guest CPU lacks it.
    Unsupported,
    /// A branch target or RIP-relative address outside 0..=u64::MAX.
    OutOfRange,
}

/// Properties that need an execution policy, independent of control flow.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Traits(u8);
impl Traits {
    /// Writes RSP, implicitly (PUSH, CALL, RET, LEAVE...) or explicitly (SUB RSP...).
    pub const STACK: Self = Self(1);
    /// FS or GS segment prefix, or any segment-register operand (MOV/PUSH/POP Sreg).
    pub const SEGMENT: Self = Self(2);
    /// Needs a system policy: see `system` for the exact set.
    pub const SYSTEM: Self = Self(4);
    /// Non-temporal store, whose ordering differs from ordinary stores.
    pub const NON_TEMPORAL: Self = Self(8);
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        }
    }
}
impl std::ops::BitOr for Traits {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// One instruction, or the terminal remainder of the input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Decoded {
    /// Byte offset from the decoded range's guest address.
    pub offset: u16,
    pub length: u16,
    pub flow: Flow,
    /// Resolved guest address of a RIP-relative operand, including LEA.
    pub rip: Option<GuestVa>,
    pub traits: Traits,
}

/// Decodes one function's bytes at `address` in 64-bit mode. O(B) time and
/// one allocation of B records (I <= B are used) for B <= MAX_FUNCTION_BYTES.
pub(crate) fn decode(address: GuestVa, bytes: &[u8]) -> Result<Vec<Decoded>, Error> {
    check(address, bytes)?;
    Ok(decode_into(
        address,
        bytes,
        &mut InstructionInfoFactory::new(),
    ))
}

/// Decodes several functions after checking every cap before any decoding.
/// O(F + B) time and F + 1 allocations holding F + B records, for
/// F <= MAX_FUNCTIONS functions and B <= MAX_CODE_BYTES aggregate bytes.
pub(crate) fn decode_functions(functions: &[(GuestVa, &[u8])]) -> Result<Vec<Vec<Decoded>>, Error> {
    if functions.is_empty() || functions.len() > MAX_FUNCTIONS {
        return Err(Error::Limit);
    }
    let mut total = 0usize;
    for (address, bytes) in functions {
        check(*address, bytes)?;
        total += bytes.len(); // at most MAX_FUNCTIONS * MAX_FUNCTION_BYTES
        if total > MAX_CODE_BYTES {
            return Err(Error::Limit);
        }
    }
    let mut factory = InstructionInfoFactory::new();
    Ok(functions
        .iter()
        .map(|(address, bytes)| decode_into(*address, bytes, &mut factory))
        .collect())
}

fn check(address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
    if bytes.is_empty() || bytes.len() > MAX_FUNCTION_BYTES {
        return Err(Error::Limit);
    }
    // Every next-instruction address below is then at most this end.
    address
        .0
        .checked_add(bytes.len() as u64)
        .ok_or(Error::Range)?;
    Ok(())
}

fn decode_into(
    address: GuestVa,
    bytes: &[u8],
    factory: &mut InstructionInfoFactory,
) -> Vec<Decoded> {
    // Every record covers at least one byte, so this never reallocates.
    let mut out = Vec::with_capacity(bytes.len());
    // AMD rules match the guest CPU. Forms that Intel decodes differently are
    // rejected in `unsupported`, so the result also holds on an Intel host.
    let mut decoder = Decoder::with_ip(64, bytes, address.0, DecoderOptions::AMD);
    let mut instruction = Instruction::default();
    while decoder.can_decode() {
        let offset = decoder.position();
        decoder.decode_out(&mut instruction);
        let record = match decoder.last_error() {
            DecoderError::None => classify(&instruction, offset, factory),
            DecoderError::NoMoreBytes => Err(Flow::Truncated),
            _ => Err(Flow::Invalid),
        };
        match record {
            Ok(record) => out.push(record),
            Err(flow) => {
                out.push(Decoded {
                    offset: offset as u16,
                    length: (bytes.len() - offset) as u16,
                    flow,
                    rip: None,
                    traits: Traits::default(),
                });
                break;
            }
        }
    }
    out
}

fn classify(
    instruction: &Instruction,
    offset: usize,
    factory: &mut InstructionInfoFactory,
) -> Result<Decoded, Flow> {
    if unsupported(instruction) {
        return Err(Flow::Unsupported);
    }
    let next = instruction.next_ip();
    let rip = match instruction.memory_base() {
        Register::RIP => Some(resolve(instruction.memory_displacement64(), next)?),
        _ => None,
    };
    let target = match instruction.op0_kind() {
        OpKind::NearBranch64 => Some(resolve(instruction.near_branch_target(), next)?),
        _ => None,
    };
    let flow = match (instruction.flow_control(), target) {
        (FlowControl::UnconditionalBranch, Some(target)) => Flow::Jump(target),
        (FlowControl::ConditionalBranch, Some(target)) => Flow::Branch(target),
        (FlowControl::Call, Some(target)) => Flow::Call(target),
        (FlowControl::IndirectBranch, _) => Flow::IndirectJump,
        (FlowControl::IndirectCall, _) => Flow::IndirectCall,
        (FlowControl::Return, _) => Flow::Return(match instruction.op0_kind() {
            OpKind::Immediate16 => instruction.immediate16(),
            _ => 0,
        }),
        // Remaining: straight-line code, interrupts and exceptions, and calls
        // without a target (SYSCALL, VMMCALL...), all of which carry SYSTEM.
        // Every direct branch has a NearBranch64 target here: in 64-bit mode
        // iced gives the others NearBranch16 (rejected) or decodes them as
        // invalid (far pointers; JMPE needs an option that is off), as
        // `targetless_branches_do_not_decode` checks.
        _ => Flow::Next,
    };
    Ok(Decoded {
        offset: offset as u16,
        length: instruction.len() as u16,
        flow,
        rip,
        traits: traits(instruction, factory),
    })
}

/// iced wraps targets modulo 2^64. The displacement is a sign-extended rel8,
/// rel32 or disp32, so `target - next` recovers it exactly and a checked add
/// rejects wraparound instead of producing a low or high alias.
fn resolve(target: u64, next: u64) -> Result<GuestVa, Flow> {
    next.checked_add_signed(target.wrapping_sub(next) as i64)
        .map(GuestVa)
        .ok_or(Flow::OutOfRange)
}

pub(crate) fn unsupported(instruction: &Instruction) -> bool {
    // 66-prefixed near branches are 16-bit on AMD and 64-bit on Intel. The
    // other kinds cannot decode in 64-bit mode and are listed defensively.
    matches!(
        instruction.op0_kind(),
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::FarBranch16 | OpKind::FarBranch32
    )
    // 67-prefixed EIP-relative addressing wraps at 4 GiB; not a guest form.
    || instruction.memory_base() == Register::EIP
    || matches!(
        instruction.code(),
        // 66-prefixed near returns and indirect branches: vendor-dependent size.
        Code::Retnw
            | Code::Retnw_imm16
            | Code::Call_rm16
            | Code::Jmp_rm16
            // Far indirect branches change CS. AMD ignores REX.W here, so
            // m16:64 only appears with Intel decoding; listed for that case.
            | Code::Call_m1616
            | Code::Call_m1632
            | Code::Call_m1664
            | Code::Jmp_m1616
            | Code::Jmp_m1632
            | Code::Jmp_m1664
    )
    || matches!(
        instruction.mnemonic(),
        // Far and interrupt returns, and segment loads with a far pointer.
        Mnemonic::Retf
            | Mnemonic::Iret
            | Mnemonic::Iretd
            | Mnemonic::Iretq
            | Mnemonic::Uiret
            | Mnemonic::Lss
            | Mnemonic::Lfs
            | Mnemonic::Lgs
            // AMD decodes UD0 without ModRM (2 bytes), Intel with it (3+).
            | Mnemonic::Ud0
            // RTM and direct stores/enqueue: absent on the guest CPU (#UD).
            | Mnemonic::Xbegin
            | Mnemonic::Xabort
            | Mnemonic::Xend
            | Mnemonic::Xtest
            | Mnemonic::Movdiri
            | Mnemonic::Movdir64b
            | Mnemonic::Enqcmd
            | Mnemonic::Enqcmds
    )
}

fn system(instruction: &Instruction) -> bool {
    instruction.is_privileged()
        || matches!(
            instruction.flow_control(),
            FlowControl::Interrupt | FlowControl::Exception
        )
        // Calls without a target: SYSCALL, SYSENTER, VMCALL, VMMCALL, TDCALL...
        || (instruction.flow_control() == FlowControl::Call
            && instruction.op0_kind() != OpKind::NearBranch64)
        || matches!(
            instruction.mnemonic(),
            // Identification, counters and clocks.
            Mnemonic::Cpuid
                | Mnemonic::Rdtsc
                | Mnemonic::Rdtscp
                | Mnemonic::Rdpmc
                | Mnemonic::Rdpid
                | Mnemonic::Rdpru
                | Mnemonic::Xgetbv
                // Segment bases, descriptor tables and selectors.
                | Mnemonic::Rdfsbase
                | Mnemonic::Rdgsbase
                | Mnemonic::Wrfsbase
                | Mnemonic::Wrgsbase
                | Mnemonic::Sgdt
                | Mnemonic::Sidt
                | Mnemonic::Sldt
                | Mnemonic::Str
                | Mnemonic::Smsw
                | Mnemonic::Lsl
                | Mnemonic::Lar
                | Mnemonic::Verr
                | Mnemonic::Verw
                // Waits, cache-line zeroing and protection keys.
                | Mnemonic::Monitorx
                | Mnemonic::Mwaitx
                | Mnemonic::Tpause
                | Mnemonic::Umwait
                | Mnemonic::Umonitor
                | Mnemonic::Clzero
                | Mnemonic::Rdpkru
                | Mnemonic::Wrpkru
                // User interrupts.
                | Mnemonic::Senduipi
                | Mnemonic::Clui
                | Mnemonic::Stui
                | Mnemonic::Testui
                // CET shadow stacks.
                | Mnemonic::Rdsspd
                | Mnemonic::Rdsspq
                | Mnemonic::Incsspd
                | Mnemonic::Incsspq
                | Mnemonic::Wrssd
                | Mnemonic::Wrssq
                | Mnemonic::Wrussd
                | Mnemonic::Wrussq
                | Mnemonic::Saveprevssp
                | Mnemonic::Rstorssp
                | Mnemonic::Setssbsy
                | Mnemonic::Clrssbsy
                // Enclaves, SMX and VM functions.
                | Mnemonic::Enclu
                | Mnemonic::Enclv
                | Mnemonic::Encls
                | Mnemonic::Getsec
                | Mnemonic::Vmfunc
        )
}

fn traits(instruction: &Instruction, factory: &mut InstructionInfoFactory) -> Traits {
    let mut traits = Traits::default();
    // Both scans cover at most five operands and a few used registers.
    let writes_rsp = factory
        .info_options(instruction, InstructionInfoOptions::NO_MEMORY_USAGE)
        .used_registers()
        .iter()
        .any(|used| {
            used.register().full_register() == Register::RSP
                && !matches!(used.access(), OpAccess::Read | OpAccess::CondRead)
        });
    traits.set(Traits::STACK, writes_rsp);
    let segment = matches!(instruction.segment_prefix(), Register::FS | Register::GS)
        || (0..instruction.op_count()).any(|operand| {
            instruction.op_kind(operand) == OpKind::Register
                && instruction.op_register(operand).is_segment_register()
        });
    traits.set(Traits::SEGMENT, segment);
    traits.set(Traits::SYSTEM, system(instruction));
    traits.set(
        Traits::NON_TEMPORAL,
        matches!(
            instruction.mnemonic(),
            Mnemonic::Movnti
                | Mnemonic::Movntdq
                | Mnemonic::Movntps
                | Mnemonic::Movntpd
                | Mnemonic::Movntq
                | Mnemonic::Movntsd
                | Mnemonic::Movntss
                | Mnemonic::Maskmovq
                | Mnemonic::Maskmovdqu
                | Mnemonic::Vmovntdq
                | Mnemonic::Vmovntps
                | Mnemonic::Vmovntpd
                | Mnemonic::Vmaskmovdqu
        ),
    );
    traits
}

#[cfg(test)]
mod tests {
    use super::*;
    // Encodings below are authored from the Intel SDM and AMD APM opcode maps.
    const AT: GuestVa = GuestVa(0x10000);

    fn terminal(flow: Flow) -> bool {
        matches!(
            flow,
            Flow::Invalid | Flow::Truncated | Flow::Unsupported | Flow::OutOfRange
        )
    }

    /// Decodes and checks that records tile the input with no skipped byte.
    fn run(address: GuestVa, bytes: &[u8]) -> Vec<Decoded> {
        let out = decode(address, bytes).unwrap_or_else(|e| panic!("{bytes:02x?}: {e:?}"));
        let mut at = 0;
        for (i, record) in out.iter().enumerate() {
            assert_eq!(usize::from(record.offset), at);
            assert!(record.length > 0);
            if terminal(record.flow) {
                assert_eq!(i + 1, out.len(), "terminal record must be last");
            }
            at += usize::from(record.length);
        }
        assert_eq!(at, bytes.len());
        assert_eq!(out.capacity(), bytes.len(), "one allocation per range");
        out
    }
    fn one(bytes: &[u8]) -> Decoded {
        let out = run(AT, bytes);
        assert_eq!(out.len(), 1, "{bytes:02x?}");
        assert_eq!(usize::from(out[0].length), bytes.len(), "{bytes:02x?}");
        out[0]
    }
    /// The flow of `bytes` placed after a NOP; a terminal record must start at 1.
    fn after_nop(bytes: &[u8]) -> Flow {
        let out = run(AT, &[&[0x90][..], bytes].concat());
        assert_eq!(out[0].flow, Flow::Next);
        assert_eq!(out.len(), 2, "{bytes:02x?}");
        out[1].flow
    }

    #[test]
    fn classifies_control_flow() {
        for (bytes, flow) in [
            (&[0x48, 0x01, 0xd8][..], Flow::Next),         // add rax,rbx
            (&[0xb8, 1, 0, 0, 0], Flow::Next),             // mov eax,1
            (&[0xeb, 0x10], Flow::Jump(GuestVa(0x10012))), // jmp rel8
            (&[0xe9, 0, 1, 0, 0], Flow::Jump(GuestVa(0x10105))),
            (&[0x74, 2], Flow::Branch(GuestVa(0x10004))), // je rel8
            (&[0x0f, 0x85, 0, 0x10, 0, 0], Flow::Branch(GuestVa(0x11006))),
            (&[0xe2, 0xfe], Flow::Branch(AT)), // loop to itself
            (&[0xe3, 0], Flow::Branch(GuestVa(0x10002))), // jrcxz
            (&[0x67, 0xe2, 0xfd], Flow::Branch(AT)), // loop with ECX
            (&[0x67, 0xe3, 0], Flow::Branch(GuestVa(0x10003))), // jecxz
            (&[0xe8, 0x10, 0, 0, 0], Flow::Call(GuestVa(0x10015))),
            (&[0xe8, 0xfb, 0xff, 0xff, 0xff], Flow::Call(AT)), // call rel32 -5
            (&[0xff, 0xe0], Flow::IndirectJump),               // jmp rax
            (&[0xff, 0xd0], Flow::IndirectCall),               // call rax
            (&[0xc3], Flow::Return(0)),
            (&[0xc2, 8, 0], Flow::Return(8)), // ret 8
            (&[0xc2, 0xff, 0xff], Flow::Return(0xffff)),
            (&[0x0f, 0x05], Flow::Next), // syscall: SYSTEM, no target
        ] {
            assert_eq!(one(bytes).flow, flow, "{bytes:02x?}");
        }
    }

    #[test]
    fn resolves_negative_and_boundary_targets() {
        assert_eq!(one(&[0xeb, 0xfe]).flow, Flow::Jump(AT));
        assert_eq!(one(&[0xeb, 0x80]).flow, Flow::Jump(GuestVa(0x10002 - 128)));
        let back = [0xe9, 0xfb, 0xff, 0xfe, 0xff]; // rel32 = -0x10005
        assert_eq!(one(&back).flow, Flow::Jump(GuestVa(0)));
        let top = GuestVa(u64::MAX - 5);
        let out = run(top, &[0xe9, 0, 0, 0, 0]);
        assert_eq!(out[0].flow, Flow::Jump(GuestVa(u64::MAX)));
        // Underflow below zero, overflow above 2^64-1: never a wrapped alias.
        for (address, bytes) in [
            (AT, &[0xe9, 0xfa, 0xff, 0xfe, 0xff][..]),
            (AT, &[0xe9, 0, 0, 0, 0x80]),
            (GuestVa(0x10), &[0xeb, 0x80]),
            (top, &[0xe9, 1, 0, 0, 0]),
            (GuestVa(u64::MAX - 2), &[0x74, 0x7f]),
            (GuestVa(u64::MAX - 7), &[0x48, 0x8b, 0x05, 1, 0, 0, 0]),
            (GuestVa(0x10), &[0x48, 0x8d, 0x05, 0, 0, 0, 0x80]),
        ] {
            let out = run(address, bytes);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].flow, Flow::OutOfRange, "{bytes:02x?}");
        }
        // Positioned at the offending instruction, after good records.
        let out = run(GuestVa(0x10), &[0x90, 0xc3, 0xeb, 0x80, 0x90]);
        assert_eq!(out.len(), 3);
        assert_eq!((out[2].offset, out[2].length), (2, 3));
        assert_eq!(out[2].flow, Flow::OutOfRange);
    }

    #[test]
    fn resolves_rip_relative_operands() {
        // lea rax,[rip-16]; mov rax,[rip+0x100]
        let lea = one(&[0x48, 0x8d, 0x05, 0xf0, 0xff, 0xff, 0xff]);
        assert_eq!(
            (lea.flow, lea.rip),
            (Flow::Next, Some(GuestVa(0x10007 - 16)))
        );
        let load = one(&[0x48, 0x8b, 0x05, 0, 1, 0, 0]);
        assert_eq!(load.rip, Some(GuestVa(0x10107)));
        // call/jmp [rip+disp32] keep both the indirect flow and the slot address.
        let call = one(&[0xff, 0x15, 0x10, 0, 0, 0]);
        assert_eq!(
            (call.flow, call.rip),
            (Flow::IndirectCall, Some(GuestVa(0x10016)))
        );
        let jump = one(&[0xff, 0x25, 0xfa, 0xff, 0xff, 0xff]);
        assert_eq!((jump.flow, jump.rip), (Flow::IndirectJump, Some(AT)));
        // [rax+disp32] is not RIP-relative; SIB with no base is absolute.
        assert_eq!(one(&[0x48, 0x8b, 0x80, 0, 1, 0, 0]).rip, None);
        assert_eq!(one(&[0x48, 0x8b, 0x04, 0x25, 0, 1, 0, 0]).rip, None);
    }

    /// Authored stream with every resolved form: 32 bytes, 8 instructions.
    const SHIFTED: [u8; 32] = [
        0xe8, 0xfb, 0xff, 0xff, 0xff, // call self
        0x74, 0x10, // je +16
        0xe9, 0, 1, 0, 0, // jmp +0x100
        0x48, 0x8d, 0x05, 0xf0, 0xff, 0xff, 0xff, // lea rax,[rip-16]
        0xff, 0x15, 0x10, 0, 0, 0, // call [rip+16]
        0xe2, 0xfe, // loop self
        0xeb, 0x80, // jmp -128
        0xc2, 8, 0, // ret 8
    ];

    #[test]
    fn targets_shift_exactly_with_the_base_address() {
        let shift = |address: GuestVa, delta: u64| GuestVa(address.0 + delta);
        let base = GuestVa(0x1000);
        let reference = run(base, &SHIFTED);
        assert_eq!(reference.len(), 8);
        assert!(reference.iter().all(|record| !terminal(record.flow)));
        // Up to the highest base whose forward targets still fit.
        let top = u64::MAX - 0x1000 - base.0;
        for delta in [1, 0x1000, 0x1_0000_0000, 0x7fff_ffff_0000, 1 << 63, top] {
            let moved = run(shift(base, delta), &SHIFTED);
            assert_eq!(moved.len(), reference.len());
            for (old, new) in reference.iter().zip(&moved) {
                let flow = match old.flow {
                    Flow::Jump(target) => Flow::Jump(shift(target, delta)),
                    Flow::Branch(target) => Flow::Branch(shift(target, delta)),
                    Flow::Call(target) => Flow::Call(shift(target, delta)),
                    other => other,
                };
                let rip = old.rip.map(|rip| shift(rip, delta));
                assert_eq!(*new, Decoded { flow, rip, ..*old }, "delta {delta:#x}");
            }
        }
        // Past that, the first target that leaves the address space stops it.
        let out = run(GuestVa(u64::MAX - 0x40), &SHIFTED);
        assert_eq!(out.len(), 3);
        assert_eq!((out[2].offset, out[2].flow), (7, Flow::OutOfRange));
    }

    #[test]
    fn rejects_vendor_dependent_far_and_absent_forms() {
        for bytes in [
            // Operand-size-prefixed near branches and returns.
            &[0x66, 0xe9, 0x34, 0x12][..],   // jmp rel16 (AMD)
            &[0x66, 0xeb, 0],                // jmp rel8, 16-bit IP
            &[0x66, 0xe8, 0x34, 0x12],       // call rel16
            &[0x66, 0x0f, 0x84, 0x34, 0x12], // je rel16
            &[0x66, 0xe2, 0xfd],             // loop, 16-bit IP
            &[0x66, 0xe3, 0],                // jrcxz, 16-bit IP
            &[0x66, 0xc3],                   // ret, 16-bit
            &[0x66, 0xc2, 8, 0],             // ret imm16, 16-bit
            &[0x66, 0xff, 0xd0],             // call ax
            &[0x66, 0xff, 0x15, 0, 0, 0, 0], // call word [rip]
            &[0x66, 0xff, 0xe0],             // jmp ax
            &[0x66, 0xff, 0x25, 0, 0, 0, 0], // jmp word [rip]
            // EIP-relative operand.
            &[0x67, 0x48, 0x8b, 0x05, 0, 0, 0, 0],
            // Far indirect branches, far and interrupt returns.
            &[0xff, 0x18],             // call far [rax]
            &[0x48, 0xff, 0x18],       // call far m16:64
            &[0xff, 0x28],             // jmp far [rax]
            &[0x48, 0xff, 0x28],       // jmp far m16:64
            &[0xcb],                   // retf
            &[0x48, 0xcb],             // retfq
            &[0xca, 8, 0],             // retf imm16
            &[0xcf],                   // iretd
            &[0x48, 0xcf],             // iretq
            &[0x66, 0xcf],             // iretw
            &[0xf3, 0x0f, 0x01, 0xec], // uiret
            // Far-pointer segment loads.
            &[0x0f, 0xb2, 0],       // lss eax,[rax]
            &[0x48, 0x0f, 0xb2, 0], // lss rax,[rax]
            &[0x0f, 0xb4, 0],       // lfs
            &[0x48, 0x0f, 0xb4, 0],
            &[0x0f, 0xb5, 0], // lgs
            &[0x48, 0x0f, 0xb5, 0],
            // UD0: 2 bytes on AMD, 3 on Intel.
            &[0x0f, 0xff, 0xc0],
            // RTM, direct stores and enqueue are absent on the guest CPU.
            &[0xc7, 0xf8, 0, 0, 0, 0],    // xbegin
            &[0xc6, 0xf8, 0],             // xabort 0
            &[0x0f, 0x01, 0xd5],          // xend
            &[0x0f, 0x01, 0xd6],          // xtest
            &[0x0f, 0x38, 0xf9, 0],       // movdiri [rax],eax
            &[0x66, 0x0f, 0x38, 0xf8, 0], // movdir64b rax,[rax]
            &[0xf2, 0x0f, 0x38, 0xf8, 0], // enqcmd
            &[0xf3, 0x0f, 0x38, 0xf8, 0], // enqcmds
        ] {
            assert_eq!(after_nop(bytes), Flow::Unsupported, "{bytes:02x?}");
        }
    }

    #[test]
    fn targetless_branches_do_not_decode() {
        // Every direct branch kind iced defines without a relative target.
        let mut targetless: Vec<String> = Code::values()
            .filter(|code| {
                matches!(
                    code.flow_control(),
                    FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch
                )
            })
            .map(|code| format!("{code:?}"))
            .filter(|name| !name.contains("_rel"))
            .collect();
        targetless.sort();
        assert_eq!(
            targetless,
            ["Jmp_ptr1616", "Jmp_ptr1632", "Jmpe_disp16", "Jmpe_disp32"]
        );
        for bytes in [
            &[0xea, 0, 0, 0, 0, 0, 0][..], // jmp ptr16:32
            &[0x9a, 0, 0, 0, 0, 0, 0],     // call ptr16:32
            &[0x0f, 0xb8, 0, 0, 0, 0],     // JMPE disp (option off)
        ] {
            assert_eq!(after_nop(bytes), Flow::Invalid, "{bytes:02x?}");
        }
    }

    #[test]
    fn classifies_policy_traits() {
        let none = Traits::default();
        let stack = Traits::STACK;
        let segment = Traits::SEGMENT;
        let system = Traits::SYSTEM;
        let nt = Traits::NON_TEMPORAL;
        for (bytes, traits) in [
            (&[0x50][..], stack),                    // push rax
            (&[0x58], stack),                        // pop rax
            (&[0x5c], stack),                        // pop rsp
            (&[0x48, 0x83, 0xec, 8], stack),         // sub rsp,8
            (&[0x48, 0x89, 0xc4], stack),            // mov rsp,rax
            (&[0x48, 0x94], stack),                  // xchg rsp,rax
            (&[0x48, 0x8d, 0x64, 0x24, 8], stack),   // lea rsp,[rsp+8]
            (&[0xc8, 8, 0, 0], stack),               // enter 8,0
            (&[0xc9], stack),                        // leave
            (&[0xc3], stack),                        // ret
            (&[0xe8, 0, 0, 0, 0], stack),            // call pushes
            (&[0x48, 0x89, 0xe0], none),             // mov rax,rsp reads only
            (&[0x48, 0x8b, 0x44, 0x24, 0xf8], none), // mov rax,[rsp-8]
            (&[0x48, 0x39, 0xc4], none),             // cmp rsp,rax
            (&[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0], segment),
            (&[0x65, 0x48, 0x8b, 0x04, 0x25, 8, 0, 0, 0], segment),
            (&[0x8e, 0xe0], segment),                     // mov fs,eax
            (&[0x8e, 0xe8], segment),                     // mov gs,eax
            (&[0x8e, 0xd0], segment),                     // mov ss,eax
            (&[0x8c, 0xe0], segment),                     // mov eax,fs
            (&[0x0f, 0xa0], segment | stack),             // push fs
            (&[0x0f, 0xa1], segment | stack),             // pop fs
            (&[0x0f, 0xa9], segment | stack),             // pop gs
            (&[0x0f, 0x05], system),                      // syscall
            (&[0xcd, 0x80], system),                      // int 0x80
            (&[0xcc], system),                            // int3
            (&[0x0f, 0x0b], system),                      // ud2
            (&[0xf4], system),                            // hlt
            (&[0xfa], system),                            // cli
            (&[0x0f, 0x20, 0xc0], system),                // mov rax,cr0
            (&[0x0f, 0x01, 0xd9], system),                // vmmcall
            (&[0x0f, 0xa2], system),                      // cpuid
            (&[0x0f, 0x31], system),                      // rdtsc
            (&[0x0f, 0x01, 0xf9], system),                // rdtscp
            (&[0x0f, 0x33], system),                      // rdpmc
            (&[0xf3, 0x0f, 0xc7, 0xf8], system),          // rdpid rax
            (&[0x0f, 0x01, 0xfd], system),                // rdpru
            (&[0x0f, 0x01, 0xd0], system),                // xgetbv
            (&[0xf3, 0x48, 0x0f, 0xae, 0xc0], system),    // rdfsbase rax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xc8], system),    // rdgsbase rax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xd0], system),    // wrfsbase rax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xd8], system),    // wrgsbase rax
            (&[0x0f, 0x01, 0], system),                   // sgdt [rax]
            (&[0x0f, 0x01, 0x08], system),                // sidt [rax]
            (&[0x0f, 0, 0xc0], system),                   // sldt eax
            (&[0x0f, 0, 0xc8], system),                   // str eax
            (&[0x0f, 0x01, 0xe0], system),                // smsw eax
            (&[0x0f, 0x03, 0xc0], system),                // lsl eax,eax
            (&[0x0f, 0x02, 0xc0], system),                // lar eax,eax
            (&[0x0f, 0, 0xe0], system),                   // verr ax
            (&[0x0f, 0, 0xe8], system),                   // verw ax
            (&[0x0f, 0x01, 0xfa], system),                // monitorx
            (&[0x0f, 0x01, 0xfb], system),                // mwaitx
            (&[0x66, 0x0f, 0xae, 0xf1], system),          // tpause ecx
            (&[0xf2, 0x0f, 0xae, 0xf1], system),          // umwait ecx
            (&[0xf3, 0x0f, 0xae, 0xf0], system),          // umonitor rax
            (&[0x0f, 0x01, 0xfc], system),                // clzero
            (&[0x0f, 0x01, 0xee], system),                // rdpkru
            (&[0x0f, 0x01, 0xef], system),                // wrpkru
            (&[0xf3, 0x0f, 0xc7, 0xf0], system),          // senduipi rax
            (&[0xf3, 0x0f, 0x01, 0xee], system),          // clui
            (&[0xf3, 0x0f, 0x01, 0xef], system),          // stui
            (&[0xf3, 0x0f, 0x01, 0xed], system),          // testui
            (&[0xf3, 0x0f, 0x1e, 0xc8], system),          // rdsspd eax
            (&[0xf3, 0x48, 0x0f, 0x1e, 0xc8], system),    // rdsspq rax
            (&[0xf3, 0x0f, 0xae, 0xe8], system),          // incsspd eax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xe8], system),    // incsspq rax
            (&[0x0f, 0x38, 0xf6, 0], system),             // wrssd [rax],eax
            (&[0x48, 0x0f, 0x38, 0xf6, 0], system),       // wrssq
            (&[0x66, 0x0f, 0x38, 0xf5, 0], system),       // wrussd
            (&[0x66, 0x48, 0x0f, 0x38, 0xf5, 0], system), // wrussq
            (&[0xf3, 0x0f, 0x01, 0xea], system),          // saveprevssp
            (&[0xf3, 0x0f, 0x01, 0x28], system),          // rstorssp [rax]
            (&[0xf3, 0x0f, 0x01, 0xe8], system),          // setssbsy
            (&[0xf3, 0x0f, 0xae, 0x30], system),          // clrssbsy [rax]
            (&[0x0f, 0x01, 0xd7], system),                // enclu
            (&[0x0f, 0x01, 0xc0], system),                // enclv
            (&[0x0f, 0x01, 0xcf], system),                // encls
            (&[0x0f, 0x37], system),                      // getsec
            (&[0x0f, 0x01, 0xd4], system),                // vmfunc
            (&[0x0f, 0xc3, 0x07], nt),                    // movnti [rdi],eax
            (&[0x66, 0x0f, 0xe7, 0x07], nt),              // movntdq
            (&[0x0f, 0x2b, 0x07], nt),                    // movntps
            (&[0x66, 0x0f, 0x2b, 0x07], nt),              // movntpd
            (&[0x0f, 0xe7, 0x07], nt),                    // movntq [rdi],mm0
            (&[0xf2, 0x0f, 0x2b, 0x07], nt),              // movntsd
            (&[0xf3, 0x0f, 0x2b, 0x07], nt),              // movntss
            (&[0x0f, 0xf7, 0xc1], nt),                    // maskmovq mm0,mm1
            (&[0x66, 0x0f, 0xf7, 0xc1], nt),              // maskmovdqu
            (&[0xc5, 0xf8, 0x2b, 0x07], nt),              // vmovntps xmm
            (&[0xc5, 0xf9, 0x2b, 0x07], nt),              // vmovntpd xmm
            (&[0xc5, 0xfd, 0xe7, 0x07], nt),              // vmovntdq ymm
            (&[0x62, 0xf1, 0x7d, 0x48, 0xe7, 0x07], nt),  // vmovntdq zmm
            (&[0xc5, 0xf9, 0xf7, 0xc1], nt),              // vmaskmovdqu
            (&[0x66, 0x0f, 0x38, 0x2a, 0x07], none),      // movntdqa is a load
        ] {
            assert_eq!(one(bytes).traits, traits, "{bytes:02x?}");
        }
        // Properties combine: movnti [rip+0],eax and call fs:[rax].
        let movnti = one(&[0x0f, 0xc3, 0x05, 0, 0, 0, 0]);
        assert_eq!((movnti.traits, movnti.rip), (nt, Some(GuestVa(0x10007))));
        let fs = one(&[0x64, 0xff, 0x10]);
        assert_eq!((fs.flow, fs.traits), (Flow::IndirectCall, segment | stack));
    }

    #[test]
    fn reports_truncation_at_every_prefix_length() {
        for full in [
            &[0x64, 0x48, 0x8b, 0x04, 0x25, 0xf8, 0xff, 0xff, 0xff][..],
            &[0x48, 0x8d, 0x05, 0x78, 0x56, 0x34, 0x12],
            &[0x0f, 0x84, 1, 2, 3, 4],
            &[0xe8, 1, 2, 3, 4],
            &[0xff, 0x15, 1, 2, 3, 4],
            &[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8], // mov rax,imm64
            &[0xc5, 0xfd, 0xe7, 0x07],
        ] {
            assert!(!terminal(one(full).flow));
            for cut in 1..full.len() {
                let out = run(AT, &full[..cut]);
                assert_eq!(out.len(), 1, "{:02x?}", &full[..cut]);
                assert_eq!(out[0].flow, Flow::Truncated, "{:02x?}", &full[..cut]);
                assert_eq!(after_nop(&full[..cut]), Flow::Truncated);
            }
        }
    }

    #[test]
    fn reports_invalid_opcodes_without_skipping() {
        // Opcodes invalid in 64-bit mode: push es, pop es, daa, aaa, pusha,
        // into, and LOCK on a non-lockable NOP.
        for bytes in [
            &[0x06][..],
            &[0x07],
            &[0x27],
            &[0x37],
            &[0x60],
            &[0xce],
            &[0xf0, 0x90],
        ] {
            // Valid bytes after it must not be decoded.
            assert_eq!(after_nop(&[bytes, &[0x90, 0xc3]].concat()), Flow::Invalid);
        }
    }

    #[test]
    fn enforces_caps_before_work() {
        assert_eq!(decode(AT, &[]), Err(Error::Limit));
        assert_eq!(
            decode(AT, &[0x90; MAX_FUNCTION_BYTES + 1]),
            Err(Error::Limit)
        );
        assert_eq!(decode(GuestVa(u64::MAX), &[0x90]), Err(Error::Range));
        assert_eq!(
            run(AT, &[0x90; MAX_FUNCTION_BYTES]).len(),
            MAX_FUNCTION_BYTES
        );
        let nops = [0x90; MAX_FUNCTION_BYTES];
        assert_eq!(decode_functions(&[]), Err(Error::Limit));
        let many = vec![(AT, &nops[..1]); MAX_FUNCTIONS + 1];
        assert_eq!(decode_functions(&many), Err(Error::Limit));
        // Exactly MAX_CODE_BYTES decodes; one byte more fails before any work.
        let mut full = vec![(AT, &nops[..]); MAX_CODE_BYTES / MAX_FUNCTION_BYTES];
        let out = decode_functions(&full).unwrap();
        assert_eq!(out.iter().map(Vec::len).sum::<usize>(), MAX_CODE_BYTES);
        full.push((AT, &nops[..1]));
        assert_eq!(decode_functions(&full), Err(Error::Limit));
        let wrap = [(AT, &nops[..1]), (GuestVa(u64::MAX), &nops[..1])];
        assert_eq!(decode_functions(&wrap), Err(Error::Range));
    }

    #[test]
    fn rejected_range_does_not_erase_the_batch() {
        let eip = [0x90, 0x67, 0x48, 0x8b, 0x05, 0, 0, 0, 0];
        let input = [(AT, &[0x90, 0xc3][..]), (AT, &eip[..]), (AT, &[0xc3][..])];
        let out = decode_functions(&input).unwrap();
        assert_eq!(out[0].len(), 2);
        assert_eq!((out[1][1].offset, out[1][1].length), (1, 8));
        assert_eq!(out[1][1].flow, Flow::Unsupported);
        assert_eq!(out[2][0].flow, Flow::Return(0));
    }

    /// 16 bytes, four instructions: add rax,rbx; mov eax,1; lea rax,[rip+0]; nop.
    const BLOCK: [u8; 16] = [
        0x48, 0x01, 0xd8, 0xb8, 1, 0, 0, 0, 0x48, 0x8d, 0x05, 0, 0, 0, 0, 0x90,
    ];

    #[test]
    fn work_and_output_grow_linearly() {
        for (size, records) in [(16, 4), (256, 64), (4096, 1024)] {
            let bytes: Vec<u8> = BLOCK.iter().copied().cycle().take(size).collect();
            let out = run(AT, &bytes);
            assert_eq!((out.len(), out.capacity()), (records, size));
            assert_eq!(out.iter().filter(|r| r.rip.is_some()).count(), records / 4);
        }
        let function: Vec<u8> = BLOCK.iter().copied().cycle().take(64).collect();
        for (functions, records) in [(1, 16), (8, 128), (64, 1024)] {
            let input: Vec<_> = (0..functions)
                .map(|i| (GuestVa(AT.0 + 64 * i as u64), &function[..]))
                .collect();
            let out = decode_functions(&input).unwrap();
            assert_eq!(out.len(), functions);
            assert_eq!(out.iter().map(Vec::len).sum::<usize>(), records);
            assert!(out.iter().all(|range| range.capacity() == 64));
        }
        assert_eq!(size_of::<Decoded>(), 40);
    }
}
