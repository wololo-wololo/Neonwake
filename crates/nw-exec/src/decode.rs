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
    Decoder, DecoderError, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory,
    InstructionInfoOptions, Mnemonic, OpAccess, OpKind, Register,
};
use nw_memory::GuestVa;

const _: () = assert!(MAX_FUNCTION_BYTES <= u16::MAX as usize);

/// Control flow of one record. `Invalid` and `Truncated` are terminal: they
/// cover every remaining byte, because no later instruction boundary is known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Flow {
    Next,
    Jump(GuestVa),
    Branch(GuestVa),
    Call(GuestVa),
    IndirectJump,
    IndirectCall,
    Return,
    Invalid,
    Truncated,
}

/// Properties that need an execution policy, independent of control flow.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Traits(u8);
impl Traits {
    /// Writes RSP, implicitly (PUSH, CALL, LEAVE...) or explicitly (SUB RSP...).
    pub const STACK: Self = Self(1);
    /// Has an FS or GS segment prefix (thread-pointer or other segment access).
    pub const SEGMENT: Self = Self(2);
    /// Privileged, trapping, system-call, timer, CPUID, segment-base or
    /// transactional instruction.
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

/// One instruction, or the terminal undecodable remainder of the input.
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

/// Decodes one function's bytes at `address` in 64-bit mode.
/// O(B) time and O(I) output for B <= MAX_FUNCTION_BYTES bytes, I <= B records.
pub(crate) fn decode(address: GuestVa, bytes: &[u8]) -> Result<Vec<Decoded>, Error> {
    check(address, bytes)?;
    let mut out = Vec::new();
    decode_into(address, bytes, &mut InstructionInfoFactory::new(), &mut out)?;
    Ok(out)
}

/// Decodes several functions after checking every cap before any decoding.
/// O(F + B) time and O(F + I) output for F <= MAX_FUNCTIONS functions and
/// B <= MAX_CODE_BYTES aggregate bytes.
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
    let mut decoded = Vec::with_capacity(functions.len());
    for (address, bytes) in functions {
        let mut out = Vec::new();
        decode_into(*address, bytes, &mut factory, &mut out)?;
        decoded.push(out);
    }
    Ok(decoded)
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
    out: &mut Vec<Decoded>,
) -> Result<(), Error> {
    // The guest is an AMD64 CPU; AMD decoding differs only in rare forms such
    // as operand-size-prefixed branches, which are rejected below.
    let mut decoder = Decoder::with_ip(64, bytes, address.0, DecoderOptions::AMD);
    let mut instruction = Instruction::default();
    while decoder.can_decode() {
        let offset = decoder.position();
        decoder.decode_out(&mut instruction);
        let terminal = match decoder.last_error() {
            DecoderError::None => None,
            DecoderError::NoMoreBytes => Some(Flow::Truncated),
            _ => Some(Flow::Invalid),
        };
        if let Some(flow) = terminal {
            out.push(Decoded {
                offset: offset as u16,
                length: (bytes.len() - offset) as u16,
                flow,
                rip: None,
                traits: Traits::default(),
            });
            break;
        }
        let next = instruction.next_ip();
        out.push(Decoded {
            offset: offset as u16,
            length: instruction.len() as u16,
            flow: flow(&instruction, next)?,
            rip: rip_relative(&instruction, next)?,
            traits: traits(&instruction, factory),
        });
    }
    Ok(())
}

/// iced wraps targets modulo 2^64. The displacement is a sign-extended rel8,
/// rel32 or disp32, so `target - next` recovers it exactly and a checked add
/// rejects wraparound instead of producing a low or high alias.
fn resolve(target: u64, next: u64) -> Result<GuestVa, Error> {
    next.checked_add_signed(target.wrapping_sub(next) as i64)
        .map(GuestVa)
        .ok_or(Error::Range)
}

fn flow(instruction: &Instruction, next: u64) -> Result<Flow, Error> {
    let target = match instruction.op0_kind() {
        OpKind::NearBranch64 => Some(resolve(instruction.near_branch_target(), next)?),
        // AMD truncates 66-prefixed near branches to 16 bits; Intel ignores the prefix.
        OpKind::NearBranch16 | OpKind::NearBranch32 => return Err(Error::UnsupportedInstruction),
        _ => None,
    };
    Ok(match (instruction.flow_control(), target) {
        (FlowControl::UnconditionalBranch, Some(target)) => Flow::Jump(target),
        (FlowControl::ConditionalBranch, Some(target)) => Flow::Branch(target),
        (FlowControl::Call, Some(target)) => Flow::Call(target),
        // SYSCALL, VMMCALL and similar calls without a target carry Traits::SYSTEM.
        (FlowControl::Call, None) => Flow::Next,
        (FlowControl::IndirectBranch, _) => Flow::IndirectJump,
        (FlowControl::IndirectCall, _) => Flow::IndirectCall,
        (FlowControl::Return, _) => Flow::Return,
        (FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch, None) => {
            return Err(Error::UnsupportedInstruction);
        }
        // Interrupts, exceptions and XBEGIN/XABORT/XEND carry Traits::SYSTEM.
        _ => Flow::Next,
    })
}

fn rip_relative(instruction: &Instruction, next: u64) -> Result<Option<GuestVa>, Error> {
    match instruction.memory_base() {
        Register::RIP => resolve(instruction.memory_displacement64(), next).map(Some),
        // 67-prefixed EIP-relative addressing wraps at 4 GiB; not a guest form.
        Register::EIP => Err(Error::UnsupportedInstruction),
        _ => Ok(None),
    }
}

fn traits(instruction: &Instruction, factory: &mut InstructionInfoFactory) -> Traits {
    let mut traits = Traits::default();
    let writes_rsp = factory
        .info_options(instruction, InstructionInfoOptions::NO_MEMORY_USAGE)
        .used_registers()
        .iter()
        .any(|used| {
            used.register().full_register() == Register::RSP
                && !matches!(used.access(), OpAccess::Read | OpAccess::CondRead)
        });
    traits.set(Traits::STACK, writes_rsp);
    traits.set(
        Traits::SEGMENT,
        matches!(instruction.segment_prefix(), Register::FS | Register::GS),
    );
    let system = instruction.is_privileged()
        || matches!(
            instruction.flow_control(),
            FlowControl::Interrupt | FlowControl::Exception
        )
        // Calls without a target: SYSCALL, SYSENTER, VMCALL, VMMCALL, TDCALL...
        || (instruction.flow_control() == FlowControl::Call
            && instruction.op0_kind() != OpKind::NearBranch64)
        || matches!(
            instruction.mnemonic(),
            Mnemonic::Cpuid
                | Mnemonic::Rdtsc
                | Mnemonic::Rdtscp
                | Mnemonic::Rdpmc
                | Mnemonic::Rdpid
                | Mnemonic::Xgetbv
                | Mnemonic::Rdfsbase
                | Mnemonic::Rdgsbase
                | Mnemonic::Wrfsbase
                | Mnemonic::Wrgsbase
                | Mnemonic::Xbegin
                | Mnemonic::Xabort
                | Mnemonic::Xend
                | Mnemonic::Xtest
        );
    traits.set(Traits::SYSTEM, system);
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

    /// Decodes and checks that records tile the input with no skipped byte.
    fn run(address: GuestVa, bytes: &[u8]) -> Vec<Decoded> {
        let out = decode(address, bytes).unwrap_or_else(|e| panic!("{bytes:02x?}: {e:?}"));
        let mut at = 0;
        for (i, record) in out.iter().enumerate() {
            assert_eq!(usize::from(record.offset), at);
            assert!(record.length > 0);
            if matches!(record.flow, Flow::Invalid | Flow::Truncated) {
                assert_eq!(i + 1, out.len(), "terminal record must be last");
            }
            at += usize::from(record.length);
        }
        assert_eq!(at, bytes.len());
        out
    }
    fn one(bytes: &[u8]) -> Decoded {
        let out = run(AT, bytes);
        assert_eq!(out.len(), 1, "{bytes:02x?}");
        assert_eq!(usize::from(out[0].length), bytes.len(), "{bytes:02x?}");
        out[0]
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
            (&[0xe8, 0x10, 0, 0, 0], Flow::Call(GuestVa(0x10015))),
            (&[0xff, 0xe0], Flow::IndirectJump), // jmp rax
            (&[0xff, 0xd0], Flow::IndirectCall), // call rax
            (&[0xc3], Flow::Return),
            (&[0xc2, 8, 0], Flow::Return), // ret 8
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
            (GuestVa(u64::MAX - 6), &[0x48, 0x8b, 0x05, 1, 0, 0, 0]),
            (GuestVa(0x10), &[0x48, 0x8d, 0x05, 0, 0, 0, 0x80]),
        ] {
            assert_eq!(decode(address, bytes), Err(Error::Range), "{bytes:02x?}");
        }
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

    #[test]
    fn rejects_vendor_dependent_and_eip_relative_forms() {
        for bytes in [
            &[0x66, 0xe9, 0x34, 0x12][..],         // jmp rel16 (AMD)
            &[0x66, 0xe8, 0x34, 0x12],             // call rel16
            &[0x66, 0x0f, 0x84, 0x34, 0x12],       // je rel16
            &[0x67, 0x48, 0x8b, 0x05, 0, 0, 0, 0], // mov rax,[eip+0]
        ] {
            assert_eq!(
                decode(AT, bytes),
                Err(Error::UnsupportedInstruction),
                "{bytes:02x?}"
            );
        }
    }

    #[test]
    fn classifies_policy_traits() {
        let none = Traits::default();
        for (bytes, traits) in [
            (&[0x50][..], Traits::STACK),                  // push rax
            (&[0x58], Traits::STACK),                      // pop rax
            (&[0x48, 0x83, 0xec, 8], Traits::STACK),       // sub rsp,8
            (&[0x48, 0x89, 0xc4], Traits::STACK),          // mov rsp,rax
            (&[0x48, 0x8d, 0x64, 0x24, 8], Traits::STACK), // lea rsp,[rsp+8]
            (&[0xc9], Traits::STACK),                      // leave
            (&[0xe8, 0, 0, 0, 0], Traits::STACK),          // call pushes
            (&[0x48, 0x89, 0xe0], none),                   // mov rax,rsp reads only
            (&[0x48, 0x8b, 0x44, 0x24, 0xf8], none),       // mov rax,[rsp-8]
            (&[0x48, 0x39, 0xc4], none),                   // cmp rsp,rax
            (&[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0], Traits::SEGMENT),
            (&[0x65, 0x48, 0x8b, 0x04, 0x25, 8, 0, 0, 0], Traits::SEGMENT),
            (&[0x0f, 0x05], Traits::SYSTEM),       // syscall
            (&[0xcd, 0x80], Traits::SYSTEM),       // int 0x80
            (&[0xcc], Traits::SYSTEM),             // int3
            (&[0x0f, 0x0b], Traits::SYSTEM),       // ud2
            (&[0xf4], Traits::SYSTEM),             // hlt
            (&[0xfa], Traits::SYSTEM),             // cli
            (&[0x0f, 0x20, 0xc0], Traits::SYSTEM), // mov rax,cr0
            (&[0x0f, 0xa2], Traits::SYSTEM),       // cpuid
            (&[0x0f, 0x31], Traits::SYSTEM),       // rdtsc
            (&[0x0f, 0x01, 0xf9], Traits::SYSTEM), // rdtscp
            (&[0x0f, 0x01, 0xd0], Traits::SYSTEM), // xgetbv
            (&[0xf3, 0x48, 0x0f, 0xae, 0xc0], Traits::SYSTEM), // rdfsbase rax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xd8], Traits::SYSTEM), // wrgsbase rax
            (&[0x0f, 0x01, 0xd5], Traits::SYSTEM), // xend
            (&[0xc6, 0xf8, 0], Traits::SYSTEM),    // xabort 0
            (&[0xc7, 0xf8, 0, 0, 0, 0], Traits::SYSTEM), // xbegin
            (&[0x0f, 0x01, 0xd9], Traits::SYSTEM), // vmmcall
            (&[0x0f, 0x01, 0xd6], Traits::SYSTEM), // xtest
            (&[0x0f, 0x33], Traits::SYSTEM),       // rdpmc
            (&[0xf3, 0x0f, 0xc7, 0xf8], Traits::SYSTEM), // rdpid rax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xc8], Traits::SYSTEM), // rdgsbase rax
            (&[0xf3, 0x48, 0x0f, 0xae, 0xd0], Traits::SYSTEM), // wrfsbase rax
            (&[0x0f, 0xc3, 0x07], Traits::NON_TEMPORAL), // movnti [rdi],eax
            (&[0x66, 0x0f, 0xe7, 0x07], Traits::NON_TEMPORAL), // movntdq
            (&[0x0f, 0x2b, 0x07], Traits::NON_TEMPORAL), // movntps
            (&[0xc5, 0xfd, 0xe7, 0x07], Traits::NON_TEMPORAL), // vmovntdq ymm
            (&[0x66, 0x0f, 0x38, 0x2a, 0x07], none), // movntdqa is a load
        ] {
            assert_eq!(one(bytes).traits, traits, "{bytes:02x?}");
        }
        // Properties combine: movnti [rip+0],eax and call fs:[rax].
        let nt = one(&[0x0f, 0xc3, 0x05, 0, 0, 0, 0]);
        assert_eq!(
            (nt.traits, nt.rip),
            (Traits::NON_TEMPORAL, Some(GuestVa(0x10007)))
        );
        let fs = one(&[0x64, 0xff, 0x10]);
        assert_eq!(fs.flow, Flow::IndirectCall);
        assert!(fs.traits.contains(Traits::SEGMENT) && fs.traits.contains(Traits::STACK));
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
            assert!(!matches!(one(full).flow, Flow::Invalid | Flow::Truncated));
            for cut in 1..full.len() {
                let out = run(AT, &full[..cut]);
                assert_eq!(out.len(), 1, "{:02x?}", &full[..cut]);
                assert_eq!(out[0].flow, Flow::Truncated, "{:02x?}", &full[..cut]);
                // The same cut after a complete instruction keeps the prefix.
                let mut after = vec![0x90];
                after.extend_from_slice(&full[..cut]);
                let out = run(AT, &after);
                assert_eq!((out[0].flow, out[1].flow), (Flow::Next, Flow::Truncated));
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
            let mut stream = vec![0x90];
            stream.extend_from_slice(bytes);
            stream.extend_from_slice(&[0x90, 0xc3]); // valid bytes after it
            let out = run(AT, &stream);
            assert_eq!(out.len(), 2, "{bytes:02x?}");
            assert_eq!(out[1].flow, Flow::Invalid, "{bytes:02x?}");
            assert_eq!(usize::from(out[1].length), stream.len() - 1);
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
        let eip = [0x67, 0x48, 0x8b, 0x05, 0, 0, 0, 0];
        let nops = [0x90; MAX_FUNCTION_BYTES];
        assert_eq!(decode_functions(&[]), Err(Error::Limit));
        let many = vec![(AT, &nops[..1]); MAX_FUNCTIONS + 1];
        assert_eq!(decode_functions(&many), Err(Error::Limit));
        // The first function would fail decoding, but the aggregate cap fails first.
        let mut big = vec![(AT, &eip[..])];
        big.extend(vec![(AT, &nops[..]); MAX_CODE_BYTES / MAX_FUNCTION_BYTES]);
        assert_eq!(decode_functions(&big), Err(Error::Limit));
        big.pop();
        assert_eq!(decode_functions(&big), Err(Error::UnsupportedInstruction));
        let wrap = [(AT, &nops[..1]), (GuestVa(u64::MAX), &nops[..1])];
        assert_eq!(decode_functions(&wrap), Err(Error::Range));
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
            assert_eq!(out.len(), records);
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
        }
        assert_eq!(size_of::<Decoded>(), 40);
    }
}
