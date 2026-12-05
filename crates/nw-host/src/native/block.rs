//! Relocated, straight-line native instruction blocks. Every control transfer,
//! segment-relative access and system operation returns to the broker first.
//! This is an instruction admission policy, not a memory-access sandbox.
#![forbid(unsafe_code)]

use iced_x86::{
    CodeSize, CpuidFeature, Decoder, DecoderOptions, Encoder, FlowControl, Instruction,
    InstructionInfoFactory, Mnemonic, OpAccess, OpKind, Register, UsedMemory,
};

/// Bound compilation work and the interval between broker stops. An instruction
/// can still take unbounded wall time (for example a page fault); the process
/// owner must enforce a separate deadline.
pub const MAX_INSTRUCTIONS: usize = 128;
pub const MAX_SOURCE_BYTES: usize = MAX_INSTRUCTIONS * 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Range,
    Relocation,
}

/// Immutable emitted bytes and their logical source positions. Source bytes
/// must remain pinned by the loader for the lifetime of a cached block.
#[derive(Debug)]
pub struct Block {
    bytes: Vec<u8>,
    source: u64,
    next: u64,
    destination: u64,
    offsets: Vec<(u32, u64)>,
    memory: Option<UsedMemory>,
}

impl Block {
    /// Decode at most 128 instructions and emit only admitted straight-line
    /// operations followed by one authored INT3. None means the first operation
    /// requires the broker; it must never be silently skipped. RIP-relative
    /// operands preserve their original absolute address or relocation fails.
    /// O(N) time and space, N <= MAX_INSTRUCTIONS; input is capped before decode.
    pub fn compile(source: u64, bytes: &[u8], destination: u64) -> Result<Option<Self>, Error> {
        Self::compile_limit(source, bytes, destination, MAX_INSTRUCTIONS)
    }
    pub fn compile_limit(
        source: u64,
        bytes: &[u8],
        destination: u64,
        limit: usize,
    ) -> Result<Option<Self>, Error> {
        Self::qualified(source, bytes, destination, limit, host_feature)
    }
    fn qualified(
        source: u64,
        bytes: &[u8],
        destination: u64,
        limit: usize,
        feature: fn(CpuidFeature) -> bool,
    ) -> Result<Option<Self>, Error> {
        if source == 0
            || limit == 0
            || limit > MAX_INSTRUCTIONS
            || destination == 0
            || source
                .checked_add(bytes.len() as u64)
                .is_none_or(|end| end > 1 << 47)
            || destination
                .checked_add((MAX_SOURCE_BYTES + 4) as u64)
                .is_none_or(|end| end > 1 << 47)
        {
            return Err(Error::Range);
        }
        let bytes = &bytes[..bytes.len().min(MAX_SOURCE_BYTES)];
        let mut decoder = Decoder::with_ip(64, bytes, source, DecoderOptions::NONE);
        let mut encoder = Encoder::new(64);
        let mut info = InstructionInfoFactory::new();
        let mut emitted = Vec::new();
        let mut offsets = Vec::new();
        let mut next = source;
        let mut memory = None;
        while decoder.can_decode() && offsets.len() < limit {
            let instruction = decoder.decode();
            if !instruction.cpuid_features().iter().all(|f| feature(*f))
                || !admitted(&instruction, &mut info)
            {
                break;
            }
            let accesses = info.info(&instruction).used_memory();
            if !accesses.is_empty() {
                if !offsets.is_empty() || !direct_memory(&instruction, accesses) {
                    break;
                }
                memory = Some(accesses[0]);
            }
            let at = destination + emitted.len() as u64;
            encoder
                .encode(&instruction, at)
                .map_err(|_| Error::Relocation)?;
            offsets.push((emitted.len() as u32, instruction.ip()));
            emitted.extend_from_slice(&encoder.take_buffer());
            next = instruction.next_ip();
            if memory.is_some() {
                break;
            }
        }
        if offsets.is_empty() {
            return Ok(None);
        }
        // MFENCE completes admitted writes before the debugger publishes them.
        // It changes neither GPRs nor flags nor vector state.
        emitted.extend_from_slice(&[0x0f, 0xae, 0xf0, 0xcc]);
        Ok(Some(Self {
            bytes: emitted,
            source,
            next,
            destination,
            offsets,
            memory,
        }))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn source(&self) -> u64 {
        self.source
    }
    pub fn next(&self) -> u64 {
        self.next
    }
    pub fn destination(&self) -> u64 {
        self.destination
    }
    pub fn instructions(&self) -> usize {
        self.offsets.len()
    }
    pub fn trap(&self) -> u64 {
        self.destination + self.bytes.len() as u64 - 1
    }

    /// A native exception identifies an exact instruction boundary, never the
    /// next logical instruction or the nearest preceding byte. O(log N).
    pub fn source_at(&self, native: u64) -> Option<u64> {
        let offset = u32::try_from(native.checked_sub(self.destination)?).ok()?;
        self.offsets
            .binary_search_by_key(&offset, |&(offset, _)| offset)
            .ok()
            .map(|index| self.offsets[index].1)
    }

    /// Full fixed-width operand access from the stopped entry GPRs. The block
    /// contains exactly one memory instruction if this returns Some; no earlier
    /// native instruction can change its address registers. Segment bases are
    /// zero in the admitted 64-bit data profile. FS/GS are never admitted.
    pub fn access(&self, gpr: &[u64; 16]) -> Result<Option<Access>, Error> {
        let Some(memory) = self.memory else {
            return Ok(None);
        };
        let address = memory
            .virtual_address(0, |register, _, _| match register {
                Register::None | Register::DS | Register::ES | Register::SS => Some(0),
                r if r.is_gpr64() => Some(gpr[r as usize - Register::RAX as usize]),
                _ => None,
            })
            .ok_or(Error::Range)?;
        let len = memory.memory_size().size();
        if address
            .checked_add(len as u64)
            .is_none_or(|end| end > 1 << 47)
        {
            return Err(Error::Range);
        }
        Ok(Some(Access {
            address,
            len,
            write: matches!(memory.access(), OpAccess::Write | OpAccess::ReadWrite),
        }))
    }
}

fn host_feature(feature: CpuidFeature) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        match feature {
            CpuidFeature::SSE3 => std::is_x86_feature_detected!("sse3"),
            CpuidFeature::SSSE3 => std::is_x86_feature_detected!("ssse3"),
            CpuidFeature::SSE4_1 => std::is_x86_feature_detected!("sse4.1"),
            CpuidFeature::SSE4_2 => std::is_x86_feature_detected!("sse4.2"),
            CpuidFeature::AVX => std::is_x86_feature_detected!("avx"),
            CpuidFeature::AVX2 => std::is_x86_feature_detected!("avx2"),
            CpuidFeature::FMA => std::is_x86_feature_detected!("fma"),
            CpuidFeature::F16C => std::is_x86_feature_detected!("f16c"),
            CpuidFeature::BMI1 => std::is_x86_feature_detected!("bmi1"),
            CpuidFeature::BMI2 => std::is_x86_feature_detected!("bmi2"),
            CpuidFeature::LZCNT => std::is_x86_feature_detected!("lzcnt"),
            CpuidFeature::POPCNT => std::is_x86_feature_detected!("popcnt"),
            CpuidFeature::AES => std::is_x86_feature_detected!("aes"),
            CpuidFeature::PCLMULQDQ => std::is_x86_feature_detected!("pclmulqdq"),
            CpuidFeature::CMPXCHG16B => std::is_x86_feature_detected!("cmpxchg16b"),
            // These are independently filtered by the instruction admission
            // policy; x86-64's baseline scalar/SSE2 features need no optional bit.
            _ => true,
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = feature;
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Access {
    pub address: u64,
    pub len: usize,
    pub write: bool,
}

fn direct_memory(i: &Instruction, memory: &[UsedMemory]) -> bool {
    // Implicit stack/string, conditional masked, VSIB and bit-indexed accesses
    // need separate range proofs. They remain brokered. The admitted profile
    // has exactly one fixed-width explicit operand with a 64-bit address.
    if memory.len() != 1
        || i.has_rep_prefix()
        || i.has_repne_prefix()
        || i.op_kinds().filter(|kind| *kind == OpKind::Memory).count() != 1
        || matches!(
            i.mnemonic(),
            Mnemonic::Bt | Mnemonic::Btc | Mnemonic::Btr | Mnemonic::Bts
        )
    {
        return false;
    }
    let m = memory[0];
    if m.vsib_size() != 0
        || m.address_size() != CodeSize::Code64
        || m.memory_size().size() == 0
        || m.memory_size().size() > 32
        || !matches!(
            m.access(),
            OpAccess::Read | OpAccess::Write | OpAccess::ReadWrite
        )
    {
        return false;
    }
    if matches!(m.access(), OpAccess::Write | OpAccess::ReadWrite) {
        // Explicit ordinary stores/RMW only. In particular no non-temporal
        // stores, state-image operations or implicit masked stores.
        matches!(
            i.mnemonic(),
            Mnemonic::Mov
                | Mnemonic::Add
                | Mnemonic::Adc
                | Mnemonic::Sub
                | Mnemonic::Sbb
                | Mnemonic::And
                | Mnemonic::Or
                | Mnemonic::Xor
                | Mnemonic::Not
                | Mnemonic::Neg
                | Mnemonic::Inc
                | Mnemonic::Dec
                | Mnemonic::Xchg
                | Mnemonic::Xadd
                | Mnemonic::Shl
                | Mnemonic::Shr
                | Mnemonic::Sar
                | Mnemonic::Shld
                | Mnemonic::Shrd
                | Mnemonic::Rol
                | Mnemonic::Ror
                | Mnemonic::Rcl
                | Mnemonic::Rcr
                | Mnemonic::Movd
                | Mnemonic::Movq
                | Mnemonic::Movss
                | Mnemonic::Movsd
                | Mnemonic::Movaps
                | Mnemonic::Movups
                | Mnemonic::Movapd
                | Mnemonic::Movupd
                | Mnemonic::Movdqa
                | Mnemonic::Movdqu
                | Mnemonic::Movhps
                | Mnemonic::Movlps
                | Mnemonic::Movhpd
                | Mnemonic::Movlpd
                | Mnemonic::Vmovd
                | Mnemonic::Vmovq
                | Mnemonic::Vmovss
                | Mnemonic::Vmovsd
                | Mnemonic::Vmovaps
                | Mnemonic::Vmovups
                | Mnemonic::Vmovapd
                | Mnemonic::Vmovupd
                | Mnemonic::Vmovdqa
                | Mnemonic::Vmovdqu
                | Mnemonic::Vmovhps
                | Mnemonic::Vmovlps
                | Mnemonic::Vmovhpd
                | Mnemonic::Vmovlpd
        )
    } else {
        true
    }
}

fn admitted(i: &Instruction, factory: &mut InstructionInfoFactory) -> bool {
    if i.is_invalid()
        || i.flow_control() != FlowControl::Next
        || i.is_privileged()
        || i.has_xacquire_prefix()
        || i.has_xrelease_prefix()
    {
        return false;
    }
    // Both explicit and implicit segment accesses matter (e.g. string ops).
    let info = factory.info(i);
    if info
        .used_memory()
        .iter()
        .any(|m| matches!(m.segment(), Register::FS | Register::GS))
        || info.used_registers().iter().any(|r| {
            let r = r.register();
            r.is_segment_register() || r.is_cr() || r.is_dr() || r.is_tr()
        })
    {
        return false;
    }
    // A positive scalar list excludes user-mode system effects such as WRPKRU,
    // WRFSBASE, XRSTOR, ENCLU, POPFQ, and host-dependent CPUID/RDTSC. Extended
    // arithmetic families below need no per-opcode semantic implementation.
    if matches!(
        i.mnemonic(),
        Mnemonic::Nop
            | Mnemonic::Mov
            | Mnemonic::Movsx
            | Mnemonic::Movsxd
            | Mnemonic::Movzx
            | Mnemonic::Lea
            | Mnemonic::Xchg
            | Mnemonic::Cmpxchg
            | Mnemonic::Cmpxchg8b
            | Mnemonic::Cmpxchg16b
            | Mnemonic::Xadd
            | Mnemonic::Add
            | Mnemonic::Adc
            | Mnemonic::Sub
            | Mnemonic::Sbb
            | Mnemonic::And
            | Mnemonic::Or
            | Mnemonic::Xor
            | Mnemonic::Not
            | Mnemonic::Neg
            | Mnemonic::Inc
            | Mnemonic::Dec
            | Mnemonic::Cmp
            | Mnemonic::Test
            | Mnemonic::Mul
            | Mnemonic::Imul
            | Mnemonic::Div
            | Mnemonic::Idiv
            | Mnemonic::Shl
            | Mnemonic::Shr
            | Mnemonic::Sar
            | Mnemonic::Shld
            | Mnemonic::Shrd
            | Mnemonic::Rol
            | Mnemonic::Ror
            | Mnemonic::Rcl
            | Mnemonic::Rcr
            | Mnemonic::Bsf
            | Mnemonic::Bsr
            | Mnemonic::Bswap
            | Mnemonic::Bt
            | Mnemonic::Btc
            | Mnemonic::Btr
            | Mnemonic::Bts
            | Mnemonic::Cbw
            | Mnemonic::Cwde
            | Mnemonic::Cdqe
            | Mnemonic::Cwd
            | Mnemonic::Cdq
            | Mnemonic::Cqo
            | Mnemonic::Push
            | Mnemonic::Pop
            | Mnemonic::Leave
            | Mnemonic::Clc
            | Mnemonic::Stc
            | Mnemonic::Cmc
            | Mnemonic::Cld
            | Mnemonic::Std
            | Mnemonic::Lahf
            | Mnemonic::Sahf
            | Mnemonic::Cmova
            | Mnemonic::Cmovae
            | Mnemonic::Cmovb
            | Mnemonic::Cmovbe
            | Mnemonic::Cmove
            | Mnemonic::Cmovg
            | Mnemonic::Cmovge
            | Mnemonic::Cmovl
            | Mnemonic::Cmovle
            | Mnemonic::Cmovne
            | Mnemonic::Cmovno
            | Mnemonic::Cmovnp
            | Mnemonic::Cmovns
            | Mnemonic::Cmovo
            | Mnemonic::Cmovp
            | Mnemonic::Cmovs
            | Mnemonic::Seta
            | Mnemonic::Setae
            | Mnemonic::Setb
            | Mnemonic::Setbe
            | Mnemonic::Sete
            | Mnemonic::Setg
            | Mnemonic::Setge
            | Mnemonic::Setl
            | Mnemonic::Setle
            | Mnemonic::Setne
            | Mnemonic::Setno
            | Mnemonic::Setnp
            | Mnemonic::Setns
            | Mnemonic::Seto
            | Mnemonic::Setp
            | Mnemonic::Sets
            | Mnemonic::Movsb
            | Mnemonic::Movsw
            | Mnemonic::Movsd
            | Mnemonic::Movsq
            | Mnemonic::Stosb
            | Mnemonic::Stosw
            | Mnemonic::Stosd
            | Mnemonic::Stosq
            | Mnemonic::Lodsb
            | Mnemonic::Lodsw
            | Mnemonic::Lodsd
            | Mnemonic::Lodsq
            | Mnemonic::Scasb
            | Mnemonic::Scasw
            | Mnemonic::Scasd
            | Mnemonic::Scasq
            | Mnemonic::Cmpsb
            | Mnemonic::Cmpsw
            | Mnemonic::Cmpsd
            | Mnemonic::Cmpsq
    ) {
        return true;
    }
    !i.cpuid_features().is_empty()
        && i.cpuid_features().iter().all(|feature| {
            matches!(
                feature,
                CpuidFeature::MMX
                    | CpuidFeature::SSE
                    | CpuidFeature::SSE2
                    | CpuidFeature::SSE3
                    | CpuidFeature::SSSE3
                    | CpuidFeature::SSE4_1
                    | CpuidFeature::SSE4_2
                    | CpuidFeature::AVX
                    | CpuidFeature::AVX2
                    | CpuidFeature::FMA
                    | CpuidFeature::F16C
                    | CpuidFeature::BMI1
                    | CpuidFeature::BMI2
                    | CpuidFeature::LZCNT
                    | CpuidFeature::POPCNT
                    | CpuidFeature::AES
                    | CpuidFeature::PCLMULQDQ
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: u64 = 0x40000000;
    const CACHE: u64 = SOURCE + 0x10000;

    #[test]
    fn feature_aliases_and_budget_prefixes_are_explicit() {
        for bytes in [
            &[0xf3, 0x48, 0x0f, 0xbd, 0xc0][..],
            &[0xf3, 0x48, 0x0f, 0xbc, 0xc0],
        ] {
            assert!(
                Block::qualified(SOURCE, bytes, CACHE, 128, |_| false)
                    .unwrap()
                    .is_none()
            );
            assert!(
                Block::qualified(SOURCE, bytes, CACHE, 128, |_| true)
                    .unwrap()
                    .is_some()
            );
        }
        let block = Block::compile_limit(SOURCE, &[0x90; 4], CACHE, 2)
            .unwrap()
            .unwrap();
        assert_eq!(block.instructions(), 2);
        assert_eq!(block.next(), SOURCE + 2);
    }

    #[test]
    fn transfers_and_host_effects_are_never_native() {
        for bytes in [
            &[0xc3][..],
            &[0xe8, 0, 0, 0, 0],
            &[0xff, 0xd0],
            &[0xff, 0xe0],
            &[0xeb, 0xfe],
            &[0x74, 0],
            &[0xe2, 0xfe],
            &[0xcc],
            &[0xcd, 0x80],
            &[0x0f, 0x05],
            &[0x0f, 0x34],
            &[0x0f, 0x07],
            &[0xcf],
            &[0x0f, 0xa2],
            &[0x0f, 0x31],
            &[0x0f, 0x01, 0xef],
            &[0xf3, 0x48, 0x0f, 0xae, 0xd0],
            &[0xf3, 0x48, 0x0f, 0xae, 0xd8],
            &[0x0f, 0xae, 0x28],
            &[0x9d],
            &[0x8e, 0xe0],
            &[0x0f, 0x22, 0xc0],
            &[0x64, 0x48, 0x8b, 0x00],
            &[0x65, 0x48, 0x89, 0x00],
            &[0x64, 0xa4],
            &[0x0f, 0x01, 0xd5],
            &[0xc7, 0xf8, 0, 0, 0, 0],
        ] {
            assert!(
                Block::compile(SOURCE, bytes, CACHE).unwrap().is_none(),
                "{bytes:02x?}"
            );
            let mut preceded = vec![0x90];
            preceded.extend_from_slice(bytes);
            let block = Block::compile(SOURCE, &preceded, CACHE).unwrap().unwrap();
            assert_eq!(
                block.bytes(),
                &[0x90, 0x0f, 0xae, 0xf0, 0xcc],
                "{bytes:02x?}"
            );
            assert_eq!(block.next(), SOURCE + 1);
        }
    }

    #[test]
    fn block_relocates_rip_operands_and_reports_exact_fault_boundaries() {
        let bytes = [0x48, 0x8b, 0x05, 0x79, 0, 0, 0, 0x83, 0xc0, 1, 0xc3];
        let block = Block::compile(SOURCE, &bytes, CACHE).unwrap().unwrap();
        let mut decoder = Decoder::with_ip(64, block.bytes(), CACHE, DecoderOptions::NONE);
        assert_eq!(decoder.decode().ip_rel_memory_address(), SOURCE + 128);
        assert_eq!(block.instructions(), 1);
        assert_eq!(block.source_at(CACHE), Some(SOURCE));
        assert_eq!(block.source_at(CACHE + 7), None);
        assert_eq!(block.source_at(CACHE + 1), None);
        assert_eq!(block.source_at(CACHE - 1), None);
        assert_eq!(block.source_at(block.trap()), None);
        assert_eq!(block.next(), SOURCE + 7);
        assert_eq!(
            block.access(&[0; 16]).unwrap(),
            Some(Access {
                address: SOURCE + 128,
                len: 8,
                write: false
            })
        );
        assert_eq!(
            Block::compile(SOURCE, &bytes, 1 << 44).unwrap_err(),
            Error::Relocation
        );
    }

    #[test]
    fn bmi_and_vector_families_require_no_interpreter_semantics() {
        // Authored BLSI, MULX, VPBROADCASTB, VBROADCASTSD, VBROADCASTF128,
        // VMOVSD, VZEROUPPER followed by a brokered RET.
        let bytes = [
            0xc4, 0xe2, 0xf8, 0xf3, 0xd8, 0xc4, 0xe2, 0xfb, 0xf6, 0xc1, 0xc4, 0xe2, 0x7d, 0x78,
            0x07, 0xc4, 0xe2, 0x7d, 0x19, 0x07, 0xc4, 0xe2, 0x7d, 0x1a, 0x07, 0xc5, 0xfb, 0x10,
            0x07, 0xc5, 0xf8, 0x77, 0xc3,
        ];
        let mut offset = 0;
        let mut count = 0;
        // This checks encoding/admission without executing the bytes. Host CPU
        // features are tested separately by feature_aliases_and_budget_prefixes.
        while let Some(block) = Block::qualified(
            SOURCE + offset as u64,
            &bytes[offset..],
            CACHE,
            MAX_INSTRUCTIONS,
            |_| true,
        )
        .unwrap()
        {
            count += block.instructions();
            offset = (block.next() - SOURCE) as usize;
        }
        assert_eq!(count, 7);
        assert_eq!(offset, bytes.len() - 1);
    }

    #[test]
    fn compilation_growth_and_source_bounds_are_enforced() {
        for count in [1, 16, 128, 256] {
            let bytes = vec![0x90; count];
            let block = Block::compile(SOURCE, &bytes, CACHE).unwrap().unwrap();
            assert_eq!(block.instructions(), count.min(MAX_INSTRUCTIONS));
            assert_eq!(block.bytes().len(), count.min(MAX_INSTRUCTIONS) + 4);
        }
        assert!(Block::compile(SOURCE, &[0x48], CACHE).unwrap().is_none());
        assert_eq!(
            Block::compile((1 << 47) - 1, &[0x90; 2], CACHE).unwrap_err(),
            Error::Range
        );
    }
}
