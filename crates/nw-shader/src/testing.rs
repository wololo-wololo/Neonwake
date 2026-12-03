// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Test support: a small RDNA2 instruction encoder and a runner that
//! compiles raw machine code and executes it in the IR interpreter, so
//! instruction semantics can be checked against reference vectors.

use crate::interp::{GroupMemory, Machine, WaveGroup};
use crate::program::decode_blob;
use crate::ssa::{Function, Stage, SystemValue};
use crate::translate::{FloatMode, InputValue, TranslateOptions, compile};

/// Instruction encoders (field layouts of the gfx10 ISA).
pub mod asm {
    pub const fn inline_u32(value: u32) -> u32 {
        128 + value
    }

    /// Negative integer inline constant -1..=-16.
    pub const fn inline_neg(value: u32) -> u32 {
        192 + value
    }

    pub const fn vgpr(reg: u32) -> u32 {
        256 + reg
    }

    pub const LITERAL: u32 = 255;
    pub const VCC_LO: u32 = 106;
    pub const VCC_HI: u32 = 107;
    pub const M0: u32 = 124;
    pub const NULL: u32 = 125;
    pub const EXEC_LO: u32 = 126;
    pub const EXEC_HI: u32 = 127;
    pub const SCC: u32 = 253;
    pub const F_HALF: u32 = 240;
    pub const F_NEG_HALF: u32 = 241;
    pub const F_ONE: u32 = 242;
    pub const F_NEG_ONE: u32 = 243;
    pub const F_TWO: u32 = 244;
    pub const F_NEG_TWO: u32 = 245;
    pub const F_FOUR: u32 = 246;
    pub const F_NEG_FOUR: u32 = 247;

    pub const fn s_mov_b32(dst: u32, src: u32) -> u32 {
        sop1(0x03, dst, src)
    }

    pub const fn sop1(op: u32, dst: u32, src: u32) -> u32 {
        0x8000_0000 | (0x7D << 23) | ((dst & 0x7F) << 16) | ((op & 0xFF) << 8) | (src & 0xFF)
    }

    pub const fn sop2(op: u32, dst: u32, src0: u32, src1: u32) -> u32 {
        0x8000_0000
            | ((op & 0x7F) << 23)
            | ((dst & 0x7F) << 16)
            | ((src1 & 0xFF) << 8)
            | (src0 & 0xFF)
    }

    pub const fn sopc(op: u32, src0: u32, src1: u32) -> u32 {
        0x8000_0000 | (0x7E << 23) | ((op & 0x7F) << 16) | ((src1 & 0xFF) << 8) | (src0 & 0xFF)
    }

    pub const fn sopp(op: u32, simm: u32) -> u32 {
        0x8000_0000 | (0x7F << 23) | ((op & 0x7F) << 16) | (simm & 0xFFFF)
    }

    pub const fn sopk(op: u32, dst: u32, imm: u32) -> u32 {
        0x8000_0000 | (((op + 0x60) & 0x7F) << 23) | ((dst & 0x7F) << 16) | (imm & 0xFFFF)
    }

    pub const fn vop1(op: u32, dst: u32, src0: u32) -> u32 {
        (0x3F << 25) | ((dst & 0xFF) << 17) | ((op & 0xFF) << 9) | (src0 & 0x1FF)
    }

    pub const fn vop2(op: u32, dst: u32, src0: u32, vsrc1: u32) -> u32 {
        ((op & 0x3F) << 25) | ((dst & 0xFF) << 17) | ((vsrc1 & 0xFF) << 9) | (src0 & 0x1FF)
    }

    pub const fn vopc(op: u32, src0: u32, vsrc1: u32) -> u32 {
        (0x3E << 25) | ((op & 0xFF) << 17) | ((vsrc1 & 0xFF) << 9) | (src0 & 0x1FF)
    }

    /// VOP3 (VOP3A) word 0.
    pub const fn vop3_w0(op: u32, dst: u32, abs: u32, op_sel: u32, clamp: bool) -> u32 {
        (0x35 << 26)
            | ((op & 0x3FF) << 16)
            | ((abs & 7) << 8)
            | ((op_sel & 0xF) << 11)
            | if clamp { 1 << 15 } else { 0 }
            | (dst & 0xFF)
    }

    /// VOP3B word 0 (scalar carry destination).
    pub const fn vop3b_w0(op: u32, vdst: u32, sdst: u32, clamp: bool) -> u32 {
        (0x35 << 26)
            | ((op & 0x3FF) << 16)
            | ((sdst & 0x7F) << 8)
            | if clamp { 1 << 15 } else { 0 }
            | (vdst & 0xFF)
    }

    pub const fn vop3_w1(src0: u32, src1: u32, src2: u32, omod: u32, neg: u32) -> u32 {
        (src0 & 0x1FF)
            | ((src1 & 0x1FF) << 9)
            | ((src2 & 0x1FF) << 18)
            | ((omod & 3) << 27)
            | ((neg & 7) << 29)
    }

    /// Plain VOP3: `[w0, w1]`.
    pub fn vop3(op: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> Vec<u32> {
        vec![
            vop3_w0(op, dst, 0, 0, false),
            vop3_w1(src0, src1, src2, 0, 0),
        ]
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "preserve upstream algorithm and interface for provenance review"
    )]
    pub fn vop3_mod(
        op: u32,
        dst: u32,
        src: [u32; 3],
        abs: u32,
        neg: u32,
        op_sel: u32,
        clamp: bool,
        omod: u32,
    ) -> Vec<u32> {
        vec![
            vop3_w0(op, dst, abs, op_sel, clamp),
            vop3_w1(src[0], src[1], src[2], omod, neg),
        ]
    }

    pub fn vop3b(op: u32, vdst: u32, sdst: u32, src0: u32, src1: u32, src2: u32) -> Vec<u32> {
        vec![
            vop3b_w0(op, vdst, sdst, false),
            vop3_w1(src0, src1, src2, 0, 0),
        ]
    }

    pub const fn vop3p_w0(
        op: u32,
        dst: u32,
        op_sel_hi: u32,
        op_sel: u32,
        neg_hi: u32,
        clamp: bool,
    ) -> u32 {
        (0x33 << 26)
            | ((op & 0x7F) << 16)
            | ((neg_hi & 7) << 8)
            | ((op_sel & 7) << 11)
            | (((op_sel_hi >> 2) & 1) << 14)
            | if clamp { 1 << 15 } else { 0 }
            | (dst & 0xFF)
    }

    pub const fn vop3p_w1(src0: u32, src1: u32, src2: u32, op_sel_hi: u32, neg: u32) -> u32 {
        (src0 & 0x1FF)
            | ((src1 & 0x1FF) << 9)
            | ((src2 & 0x1FF) << 18)
            | ((op_sel_hi & 3) << 27)
            | ((neg & 7) << 29)
    }

    pub fn vop3p(
        op: u32,
        dst: u32,
        src: [u32; 3],
        op_sel: u32,
        op_sel_hi: u32,
        neg: u32,
        neg_hi: u32,
    ) -> Vec<u32> {
        vec![
            vop3p_w0(op, dst, op_sel_hi, op_sel, neg_hi, false),
            vop3p_w1(src[0], src[1], src[2], op_sel_hi, neg),
        ]
    }

    /// SDWA second dword for VOP1/VOP2.
    #[allow(clippy::too_many_arguments)]
    pub const fn sdwa(
        src0: u32,
        dst_sel: u32,
        dst_unused: u32,
        src0_sel: u32,
        src1_sel: u32,
        src0_sext: bool,
        src1_sext: bool,
        clamp: bool,
    ) -> u32 {
        (src0 & 0xFF)
            | ((dst_sel & 7) << 8)
            | ((dst_unused & 3) << 11)
            | if clamp { 1 << 13 } else { 0 }
            | ((src0_sel & 7) << 16)
            | if src0_sext { 1 << 19 } else { 0 }
            | ((src1_sel & 7) << 24)
            | if src1_sext { 1 << 27 } else { 0 }
    }

    /// DPP16 second dword.
    pub const fn dpp(
        src0: u32,
        ctrl: u32,
        row_mask: u32,
        bank_mask: u32,
        bound_ctrl: bool,
        fetch_inactive: bool,
    ) -> u32 {
        (src0 & 0xFF)
            | ((ctrl & 0x1FF) << 8)
            | if fetch_inactive { 1 << 18 } else { 0 }
            | if bound_ctrl { 1 << 19 } else { 0 }
            | ((bank_mask & 0xF) << 24)
            | ((row_mask & 0xF) << 28)
    }

    pub const fn mubuf_w0(op: u32, offset: u32, idxen: bool, offen: bool, glc: bool) -> u32 {
        (0x38 << 26)
            | ((op & 0x7F) << 18)
            | (((op >> 7) & 1) << 25)
            | if offen { 1 << 12 } else { 0 }
            | if idxen { 1 << 13 } else { 0 }
            | if glc { 1 << 14 } else { 0 }
            | (offset & 0xFFF)
    }

    /// `srsrc` in units of four SGPRs.
    pub const fn mubuf_w1(vdata: u32, srsrc: u32, vaddr: u32, soffset: u32) -> u32 {
        ((soffset & 0xFF) << 24) | ((srsrc & 0x1F) << 16) | ((vdata & 0xFF) << 8) | (vaddr & 0xFF)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "preserve upstream algorithm and interface for provenance review"
    )]
    pub fn mubuf(
        op: u32,
        vdata: u32,
        vaddr: u32,
        srsrc: u32,
        soffset: u32,
        offset: u32,
        idxen: bool,
        offen: bool,
        glc: bool,
    ) -> Vec<u32> {
        vec![
            mubuf_w0(op, offset, idxen, offen, glc),
            mubuf_w1(vdata, srsrc, vaddr, soffset),
        ]
    }

    pub const fn mtbuf_w0(op: u32, format: u32, offset: u32, idxen: bool, offen: bool) -> u32 {
        (0x3A << 26)
            | (offset & 0xFFF)
            | if offen { 1 << 12 } else { 0 }
            | if idxen { 1 << 13 } else { 0 }
            | ((op & 7) << 16)
            | ((format & 0x7F) << 19)
    }

    pub const fn mtbuf_w1(op: u32, vdata: u32, srsrc: u32, vaddr: u32, soffset: u32) -> u32 {
        (((op >> 3) & 1) << 21)
            | ((soffset & 0xFF) << 24)
            | ((srsrc & 0x1F) << 16)
            | ((vdata & 0xFF) << 8)
            | (vaddr & 0xFF)
    }

    /// SMEM: `sbase` is the SGPR pair index (register / 2).
    pub fn smem(op: u32, dst: u32, sbase_pair: u32, offset: u32, soffset: u32) -> Vec<u32> {
        vec![
            (0x3D << 26) | ((op & 0xFF) << 18) | ((dst & 0x7F) << 6) | (sbase_pair & 0x3F),
            (offset & 0x1F_FFFF) | ((soffset & 0x7F) << 25),
        ]
    }

    pub fn ds(
        op: u32,
        vdst: u32,
        addr: u32,
        data0: u32,
        data1: u32,
        offset0: u32,
        offset1: u32,
    ) -> Vec<u32> {
        vec![
            (0x36 << 26) | ((op & 0xFF) << 18) | ((offset1 & 0xFF) << 8) | (offset0 & 0xFF),
            ((vdst & 0xFF) << 24) | ((data1 & 0xFF) << 16) | ((data0 & 0xFF) << 8) | (addr & 0xFF),
        ]
    }

    /// FLAT/GLOBAL/SCRATCH (`segment` 0 flat, 1 scratch, 2 global).
    #[allow(
        clippy::too_many_arguments,
        reason = "preserve upstream algorithm and interface for provenance review"
    )]
    pub fn flat(
        op: u32,
        segment: u32,
        vdst: u32,
        vaddr: u32,
        vdata: u32,
        saddr: u32,
        offset: i32,
        glc: bool,
    ) -> Vec<u32> {
        vec![
            (0x37 << 26)
                | ((op & 0x7F) << 18)
                | ((segment & 3) << 14)
                | if glc { 1 << 16 } else { 0 }
                | (offset as u32 & 0xFFF),
            ((vdst & 0xFF) << 24) | ((saddr & 0x7F) << 16) | ((vdata & 0xFF) << 8) | (vaddr & 0xFF),
        ]
    }

    pub const S_ENDPGM: u32 = 0xBF81_0000;

    /// `exp target, v[src0..]` with component mask `enable`.
    pub const fn exp(target: u32, enable: u32, src: [u32; 4], done: bool, vm: bool) -> [u32; 2] {
        [
            (0x3E << 26)
                | ((vm as u32) << 12)
                | ((done as u32) << 11)
                | ((target & 0x3F) << 4)
                | (enable & 0xF),
            src[0] | (src[1] << 8) | (src[2] << 16) | (src[3] << 24),
        ]
    }

    /// VINTRP `op` 0 (`v_interp_p1_f32`) or 1 (`v_interp_p2_f32`) of
    /// `vdst` with the barycentric in `vsrc`, or 2 (`v_interp_mov_f32`) with
    /// `vsrc` selecting P10 (0), P20 (1) or P0 (2), from `attr.chan`.
    pub const fn v_interp(op: u32, vdst: u32, vsrc: u32, attr: u32, chan: u32) -> u32 {
        (0x32 << 26)
            | ((vdst & 0xFF) << 18)
            | ((op & 3) << 16)
            | ((attr & 0x3F) << 10)
            | ((chan & 3) << 8)
            | (vsrc & 0xFF)
    }

    /// `v_interp_mov_f32 vdst, p, attr.chan` (see [`v_interp`]).
    pub const fn v_interp_mov(vdst: u32, p: u32, attr: u32, chan: u32) -> u32 {
        v_interp(2, vdst, p, attr, chan)
    }

    /// s_branch / s_cbranch_*: `op` SOPP opcode, `delta` dwords from the next
    /// instruction.
    pub const fn branch(op: u32, delta: i32) -> u32 {
        sopp(op, delta as u32 & 0xFFFF)
    }

    // Common opcodes.
    pub const OP_S_MOV_B32: u32 = 0x03;
    pub const OP_V_MOV_B32: u32 = 0x01;
    pub const OP_BUFFER_LOAD_DWORD: u32 = 0x0C;
    pub const OP_BUFFER_STORE_DWORD: u32 = 0x1C;
    pub const SOPP_BRANCH: u32 = 0x02;
    pub const SOPP_CBRANCH_SCC0: u32 = 0x04;
    pub const SOPP_CBRANCH_SCC1: u32 = 0x05;
    pub const SOPP_CBRANCH_VCCZ: u32 = 0x06;
    pub const SOPP_CBRANCH_VCCNZ: u32 = 0x07;
    pub const SOPP_CBRANCH_EXECZ: u32 = 0x08;
    pub const SOPP_CBRANCH_EXECNZ: u32 = 0x09;
}

/// A buffer descriptor (V#) with a stride and record count. `dword3`
/// supplies DST_SEL / FORMAT / OOB_SELECT bits.
pub fn buffer_descriptor(base: u64, stride: u32, num_records: u32, dword3: u32) -> [u32; 4] {
    [
        base as u32,
        ((base >> 32) as u32 & 0xFFFF) | ((stride & 0x3FFF) << 16),
        num_records,
        dword3,
    ]
}

/// A raw (untyped, stride 0) buffer descriptor of `bytes` bytes.
pub fn raw_buffer_descriptor(base: u64, bytes: u32) -> [u32; 4] {
    buffer_descriptor(base, 0, bytes, (3 << 28) | 0x0001_6FAC)
}

/// A compute dispatch of one wave.
#[derive(Clone, Debug)]
pub struct ComputeRun {
    pub code: Vec<u32>,
    pub wave_size: u32,
    /// Threads in the workgroup: one wave, or with [`Self::run_group`] all
    /// of its waves.
    pub threads: u32,
    /// The workgroup's shape, whose product is `threads`: thread f has the
    /// local id `(f % X, (f / X) % Y, f / (X * Y))`.
    pub shape: [u32; 3],
    pub user_data: Vec<u32>,
    /// Address the code object is mapped at (S_GETPC_B64 bases).
    pub code_address: u64,
    /// v0..v(n-1) receive the local invocation id components.
    pub thread_id_vgprs: u32,
    /// Extra initial SGPRs after the user data (work-group ids).
    pub workgroup_id_sgprs: u32,
    /// RSRC1 float controls the program is compiled for.
    pub float_mode: FloatMode,
    /// Float rules the program is translated with (`float_rules::ALL`).
    pub float_rules: u32,
    /// Equivalent rewrites the program is translated with
    /// (`rewrites::ALL`).
    pub rewrites: u32,
    /// The host flushes f32 denormals (see
    /// [`crate::translate::native_ftz_applies`]): the interpreter then runs
    /// without the flush code (tests of the emulated semantics keep it
    /// off).
    pub native_ftz: bool,
}

impl ComputeRun {
    pub fn new(code: Vec<u32>, wave_size: u32, threads: u32, user_data: Vec<u32>) -> Self {
        ComputeRun {
            code,
            wave_size,
            threads,
            shape: [threads, 1, 1],
            user_data,
            code_address: 0x10_0000_0000,
            thread_id_vgprs: 1,
            workgroup_id_sgprs: 0,
            float_mode: FloatMode::default(),
            float_rules: crate::translate::float_rules::ALL,
            rewrites: crate::translate::rewrites::ALL,
            native_ftz: false,
        }
    }

    pub fn options(&self, optimize: bool) -> TranslateOptions {
        let mut o = TranslateOptions::with_user_data(
            self.wave_size,
            Stage::Compute,
            self.user_data.len() as u32,
        );
        let n = self.user_data.len() as u8;
        for k in 0..self.workgroup_id_sgprs as u8 {
            o.sgprs
                .push((n + k, InputValue::System(SystemValue::WorkgroupId(k))));
        }
        o.initial_exec = crate::translate::InitialExec::compute(self.wave_size, self.threads);
        o.vgprs = (0..self.thread_id_vgprs as u16)
            .map(|a| {
                (
                    a,
                    InputValue::System(SystemValue::LocalInvocationId(a as u8)),
                )
            })
            .collect();
        o.optimize = optimize;
        o.float_mode = self.float_mode;
        o.float_rules = self.float_rules;
        o.rewrites = self.rewrites;
        o.native_ftz = self.native_ftz;
        // Tests check the modelled semantics: unmodelled MODE writes refuse.
        o.strict_mode_writes = true;
        o
    }

    /// Compile (`optimize` selects the optimization pipeline).
    pub fn compile(&self, optimize: bool) -> Result<Function, String> {
        compile_code(&self.code, self.code_address, &self.options(optimize))
    }

    fn machine(&self) -> Machine<'static> {
        let mut m = self.lanes(0..self.threads);
        m.memory.write_words(self.code_address, &self.code);
        m
    }

    /// A workgroup of `shape` threads, with all three local id components
    /// in v0..v2.
    pub fn with_shape(
        code: Vec<u32>,
        wave_size: u32,
        shape: [u32; 3],
        user_data: Vec<u32>,
    ) -> Self {
        let threads = shape.iter().product();
        let mut run = Self::new(code, wave_size, threads, user_data);
        run.shape = shape;
        run.thread_id_vgprs = 3;
        run
    }

    /// A machine for the wave of threads `ids`, without memory. A wave of
    /// fewer threads than its size is partial: it still has all of its
    /// lanes, and the lanes past `ids` are absent ([`Machine::present`]),
    /// with every launch value 0.
    fn lanes(&self, ids: std::ops::Range<u32>) -> Machine<'static> {
        assert_eq!(
            self.threads,
            self.shape.iter().product::<u32>(),
            "a run's threads are its shape's"
        );
        let present = ids.len() as u32;
        let count = present.max(self.wave_size);
        let mut m = Machine::new(self.wave_size, count);
        m.present = (present < count).then_some(present);
        m.user_data = self.user_data.clone();
        let [x, y, _] = self.shape;
        let id = |f: u32, c: u8| match c {
            0 => f % x,
            1 => (f / x) % y,
            _ => f / (x * y),
        };
        let launch = |value: &dyn Fn(u32) -> u32| -> Vec<u32> {
            (0..count)
                .map(|l| if l < present { value(ids.start + l) } else { 0 })
                .collect()
        };
        for c in 0..3 {
            // One workgroup (id 0), so the global id is the local id.
            m.system
                .insert(SystemValue::LocalInvocationId(c), launch(&|f| id(f, c)));
            m.system
                .insert(SystemValue::GlobalInvocationId(c), launch(&|f| id(f, c)));
        }
        m.system
            .insert(SystemValue::LocalInvocationIndex, launch(&|f| f));
        let wave = ids.start / self.wave_size;
        m.system
            .insert(SystemValue::SubgroupId, vec![wave; count as usize]);
        m
    }

    /// Compile and run with `setup` preparing memory; returns the machine.
    pub fn run_with(
        &self,
        optimize: bool,
        setup: &dyn Fn(&mut Machine),
    ) -> Result<Machine<'static>, String> {
        let f = self.compile(optimize)?;
        self.run_function(&f, setup)
    }

    /// Run an already compiled (and possibly further transformed) function
    /// with `setup` preparing memory; returns the machine.
    pub fn run_function(
        &self,
        f: &Function,
        setup: &dyn Fn(&mut Machine),
    ) -> Result<Machine<'static>, String> {
        let mut m = self.machine();
        setup(&mut m);
        m.run(f).map_err(|e| format!("run: {e}\n{f}"))?;
        Ok(m)
    }

    /// Runs `f` as the workgroup's `threads / wave_size` waves, one thread
    /// each, sharing memory and LDS through a [`WaveGroup`]: one wave runs
    /// at a time and hands over at `s_barrier`. `setup` prepares the shared
    /// memory; the memory after every wave ended is returned, with whether
    /// any wave reported [`Machine::absent_access`].
    pub fn run_group(
        &self,
        f: &Function,
        setup: &dyn Fn(&mut Machine),
    ) -> Result<GroupMemory, String> {
        let wave = self.wave_size;
        let mut first = self.machine();
        setup(&mut first);
        let shared = GroupMemory {
            memory: std::mem::take(&mut first.memory),
            lds: std::mem::take(&mut first.lds),
            gds: std::mem::take(&mut first.gds),
            absent_access: false,
        };
        let waves = self.threads.div_ceil(wave);
        let group = std::sync::Arc::new(WaveGroup::new(waves, shared));
        let results: Vec<Result<bool, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..waves)
                .map(|w| {
                    let group = group.clone();
                    scope.spawn(move || {
                        let first = w * wave;
                        let mut m = self.lanes(first..self.threads.min(first + wave));
                        m.group = Some(group);
                        m.run(f)
                            .map(|()| m.absent_access)
                            .map_err(|e| format!("wave {w}: {e}"))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err("a wave panicked".into())))
                .collect()
        });
        let absent = results.into_iter().collect::<Result<Vec<bool>, String>>()?;
        let group = std::sync::Arc::into_inner(group).ok_or("a wave kept its group")?;
        let mut memory = group.into_memory();
        memory.absent_access = absent.contains(&true);
        Ok(memory)
    }

    /// Run both unoptimized and optimized; the memory must agree. Returns
    /// the optimized run.
    pub fn run_checked(
        &self,
        setup: &dyn Fn(&mut Machine),
        outputs: &[(u64, usize)],
    ) -> Result<Machine<'static>, String> {
        let plain = self.run_with(false, setup)?;
        let opt = self.run_with(true, setup)?;
        if plain.absent_access != opt.absent_access {
            return Err("optimized run differs in its absent-lane accesses".into());
        }
        for &(addr, n) in outputs {
            let a = plain.memory.read_words(addr, n);
            let b = opt.memory.read_words(addr, n);
            if a != b {
                let i = a.iter().zip(&b).position(|(x, y)| x != y).unwrap();
                return Err(format!(
                    "optimized run differs at word {i}: {:#010x} vs {:#010x}",
                    a[i], b[i]
                ));
            }
        }
        Ok(opt)
    }
}

/// Translates `code`, mapped at `address`, with `options`.
pub fn compile_code(
    code: &[u32],
    address: u64,
    options: &TranslateOptions,
) -> Result<Function, String> {
    translate_code(code, address, options).map(|(function, _)| function)
}

/// [`compile_code`], and the program's resource plan
/// ([`crate::module_cache::plan`]).
pub fn compile_planned(
    code: &[u32],
    address: u64,
    options: &TranslateOptions,
) -> Result<(Function, crate::resources::ShaderResourcePlan), String> {
    let (function, program) = translate_code(code, address, options)?;
    let plan = crate::module_cache::plan(program, options).map_err(|e| format!("plan: {e:?}"))?;
    Ok((function, plan))
}

/// Decodes and translates `code`: the function and the decoded program.
fn translate_code(
    code: &[u32],
    address: u64,
    options: &TranslateOptions,
) -> Result<(Function, crate::ir_types::Program), String> {
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let program = decode_blob(&bytes, address).map_err(|e| format!("decode: {e}"))?;
    let code = code.to_vec();
    let reader = move |a: u64| -> Option<u32> {
        let off = a.checked_sub(address)?;
        if off % 4 != 0 {
            return None;
        }
        code.get((off / 4) as usize).copied()
    };
    let c = compile(&program, options, Some(&reader)).map_err(|e| format!("compile: {e}"))?;
    Ok((c.function, program))
}

/// The execution test layout: s[0:3] = input V#, s[4:7] =
/// output V# (stride 4 bytes, `dwords` records each), v0 = thread id,
/// wave32 with `threads` invocations.
pub struct IoTest {
    pub run: ComputeRun,
    pub input_base: u64,
    pub output_base: u64,
    pub dwords: usize,
    /// The LDS allocation the interpreter runs with.
    pub lds_bytes: usize,
    /// Words at [`CONST_BASE`], for scalar loads.
    pub constants: Vec<u32>,
}

pub const INPUT_BASE: u64 = 0x1_0000_0000;
pub const OUTPUT_BASE: u64 = 0x2_0000_0000;
/// Where [`IoTest::with_constants`] places its constant words.
pub const CONST_BASE: u64 = 0x1000;

impl IoTest {
    pub fn new(code: &[u32], threads: u32, dwords: usize) -> Self {
        Self::with_wave(code, 32, threads, dwords)
    }

    pub fn with_wave(code: &[u32], wave_size: u32, threads: u32, dwords: usize) -> Self {
        let input = buffer_descriptor(INPUT_BASE, 4, dwords as u32, 0x1101_6FAC);
        let output = buffer_descriptor(OUTPUT_BASE, 4, dwords as u32, 0x1101_6FAC);
        let mut user = vec![0u32; 8];
        user[..4].copy_from_slice(&input);
        user[4..].copy_from_slice(&output);
        IoTest {
            run: ComputeRun::new(code.to_vec(), wave_size, threads, user),
            input_base: INPUT_BASE,
            output_base: OUTPUT_BASE,
            dwords,
            lds_bytes: 65536,
            constants: Vec::new(),
        }
    }

    /// Places `words` at [`CONST_BASE`] and appends to the user data, from
    /// word 8: a V# of them (stride 0) at s[8:11], their address at s[12:13], a
    /// V# with an 11-byte stride and 5 records at s[14:17], and a V# with a
    /// 2-byte stride and 2^31 + 2 records (2^32 + 4 bytes) at s[18:21].
    pub fn with_constants(mut self, words: &[u32]) -> Self {
        let bytes = 4 * words.len() as u32;
        let user = &mut self.run.user_data;
        user.extend(buffer_descriptor(CONST_BASE, 0, bytes, 0x1101_6FAC));
        user.extend([CONST_BASE as u32, (CONST_BASE >> 32) as u32]);
        user.extend(buffer_descriptor(CONST_BASE, 11, 5, 0x1101_6FAC));
        user.extend(buffer_descriptor(CONST_BASE, 2, 0x8000_0002, 0x1101_6FAC));
        self.constants = words.to_vec();
        self
    }

    /// The rows were measured with these float controls.
    pub fn with_float_mode(mut self, mode: FloatMode) -> Self {
        self.run.float_mode = mode;
        self
    }

    /// Run with `input`; returns the output words (prefilled 0xdeadbeef),
    /// after checking the optimized and unoptimized runs agree.
    pub fn run(&self, input: &[u32]) -> Result<Vec<u32>, String> {
        let ob = self.output_base;
        let m = self
            .run
            .run_checked(&self.setup(input), &[(ob, self.dwords)])?;
        Ok(m.memory.read_words(ob, self.dwords))
    }

    /// [`Self::run`] for a workgroup of one or more waves: more than one runs
    /// through [`ComputeRun::run_group`], sharing memory and LDS.
    pub fn run_workgroup(&self, input: &[u32]) -> Result<Vec<u32>, String> {
        self.run_reporting(input).map(|(words, _)| words)
    }

    /// [`Self::run_workgroup`], and whether an absent lane had EXEC set at a
    /// memory access ([`Machine::absent_access`]).
    pub fn run_reporting(&self, input: &[u32]) -> Result<(Vec<u32>, bool), String> {
        let ob = self.output_base;
        if self.run.threads <= self.run.wave_size {
            let m = self
                .run
                .run_checked(&self.setup(input), &[(ob, self.dwords)])?;
            return Ok((m.memory.read_words(ob, self.dwords), m.absent_access));
        }
        let function = self.run.compile(true)?;
        let shared = self.run.run_group(&function, &self.setup(input))?;
        Ok((
            shared.memory.read_words(ob, self.dwords),
            shared.absent_access,
        ))
    }

    fn setup<'a>(&'a self, input: &'a [u32]) -> impl Fn(&mut Machine) + 'a {
        let (ib, ob, n) = (self.input_base, self.output_base, self.dwords);
        move |m: &mut Machine| {
            m.lds.resize(self.lds_bytes, 0);
            m.memory.write_words(CONST_BASE, &self.constants);
            m.memory.write_words(ib, input);
            m.memory.write_words(ob, &vec![0xDEAD_BEEF; n]);
        }
    }
}

/// Compute programs on workgroups whose last wave is partial, in the
/// [`IoTest`] layout, with expectations worked out here from the ISA's
/// rules (issue #8 part 3, section 9.1): every lane of a wave exists, the
/// lanes past the workgroup's threads are absent and start with EXEC clear,
/// and their launch values are 0. Shared by the interpreter and device
/// tests. Added for Neonwake on 2026-12-03.
pub mod partial_waves {
    use super::IoTest;
    use super::asm::*;
    use super::int_programs::{prologue, store};

    pub struct PartialProgram {
        pub name: &'static str,
        /// The workgroup; its last wave is partial unless the thread count
        /// is a multiple of the wave size.
        pub shape: [u32; 3],
        pub code: Vec<u32>,
        /// LDS the module declares.
        pub lds_bytes: u32,
        pub input: Vec<u32>,
        /// Output words: one per lane of every wave. Words past the threads,
        /// and those no thread stores, keep 0xDEADBEEF.
        pub expected: Vec<u32>,
        /// An absent lane had EXEC set at a memory access, which the run
        /// reports (`Machine::absent_access`, `status::ABSENT_ACCESS`).
        pub absent_access: bool,
    }

    impl PartialProgram {
        pub fn threads(&self) -> u32 {
            self.shape.iter().product()
        }

        /// The harness for this program at `wave`, with v0..v2 holding the
        /// local id. Run it with [`IoTest::run_workgroup`].
        pub fn io_test(&self, wave: u32) -> IoTest {
            let threads = self.threads();
            let mut test = IoTest::with_wave(&self.code, wave, threads, self.expected.len());
            test.run.shape = self.shape;
            test.run.thread_id_vgprs = 3;
            test
        }
    }

    /// Output words for `threads` threads in waves of `wave`: every lane.
    fn words(wave: u32, threads: u32) -> usize {
        (threads.div_ceil(wave) * wave) as usize
    }

    fn input(words: usize) -> Vec<u32> {
        (0..words as u32).map(|i| (i * 7 + 3) % 101).collect()
    }

    /// Each thread stores its local id `x | y << 8 | z << 16` at its
    /// flattened index `x + X * (y + Y * z)`, which it computes itself.
    pub fn local_ids(wave: u32, shape: [u32; 3]) -> PartialProgram {
        let mut code = vec![
            vop2(0x1A, 7, inline_u32(8), 1),  // v_lshlrev_b32 v7, 8, v1
            vop2(0x1A, 8, inline_u32(16), 2), // v_lshlrev_b32 v8, 16, v2
            vop2(0x25, 6, vgpr(0), 7),        // v_add_nc_u32 v6, v0, v7
            vop2(0x25, 6, vgpr(6), 8),        // v_add_nc_u32 v6, v6, v8
        ];
        code.extend(store_at_own_index(shape));
        let threads: u32 = shape.iter().product();
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            expected[f as usize] = packed_id(shape, f);
        }
        PartialProgram {
            name: "local-ids",
            shape,
            code,
            lds_bytes: 0,
            input: input(n),
            expected,
            absent_access: false,
        }
    }

    /// Thread `f`'s local id in `shape`, as `x | y << 8 | z << 16`.
    fn packed_id(shape: [u32; 3], f: u32) -> u32 {
        let [x, y, _] = shape;
        (f % x) | (((f / x) % y) << 8) | ((f / (x * y)) << 16)
    }

    /// Stores v6 at the thread's flattened index `x + X * (y + Y * z)`,
    /// computed from v0..v2, and ends the program.
    fn store_at_own_index(shape: [u32; 3]) -> Vec<u32> {
        let [x, y, _] = shape;
        let mut code = vop3(0x143, 5, vgpr(2), inline_u32(y), vgpr(1)); // v_mad_u32_u24 v5, v2, Y, v1
        code.extend(vop3(0x143, 5, vgpr(5), inline_u32(x), vgpr(0))); // v_mad_u32_u24 v5, v5, X, v0
        code.extend(mubuf(
            OP_BUFFER_STORE_DWORD,
            6,
            5,
            1,
            inline_u32(0),
            0,
            true,
            false,
            false,
        ));
        code.push(S_ENDPGM);
        code
    }

    /// Each thread reads the local id of its wave's last lane with
    /// `v_readlane` and stores it packed as in [`local_ids`]. When that lane
    /// is absent its launch values are 0, so the threads of a partial last
    /// wave store 0.
    pub fn absent_ids(wave: u32, shape: [u32; 3]) -> PartialProgram {
        let mut code = Vec::new();
        for (s, v) in [(20, 0), (21, 1), (22, 2)] {
            code.extend(vop3(0x360, s, vgpr(v), inline_u32(wave - 1), 0)); // v_readlane_b32 s, v, W-1
        }
        code.push(sop2(0x1E, 21, 21, inline_u32(8))); // s_lshl_b32 s21, s21, 8
        code.push(sop2(0x1E, 22, 22, inline_u32(16))); // s_lshl_b32 s22, s22, 16
        code.push(sop2(0x00, 20, 20, 21)); // s_add_u32 s20, s20, s21
        code.push(sop2(0x00, 20, 20, 22)); // s_add_u32 s20, s20, s22
        code.push(vop1(OP_V_MOV_B32, 6, 20));
        code.extend(store_at_own_index(shape));
        let threads: u32 = shape.iter().product();
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            let last = f - f % wave + wave - 1;
            expected[f as usize] = if last < threads {
                packed_id(shape, last)
            } else {
                0
            };
        }
        PartialProgram {
            name: "absent-ids",
            shape,
            code,
            lds_bytes: 0,
            input: input(n),
            expected,
            absent_access: false,
        }
    }

    /// `s_or_saveexec` of all lanes into s[10:11] (s10 in wave32).
    fn force_exec(wave: u32) -> u32 {
        let op = if wave == 64 { 0x25 } else { 0x3D };
        sop1(op, 10, inline_neg(1))
    }

    /// EXEC back from s[10:11] (s10 in wave32).
    fn restore_exec(wave: u32) -> u32 {
        let op = if wave == 64 { 0x04 } else { 0x03 };
        sop1(op, EXEC_LO, 10)
    }

    /// The compiler's inclusive scan on a partial wave: under all-ones EXEC
    /// v3 = 0, then each thread's input; a scan of v3 within each 32-lane
    /// half by `ds_bpermute` (which stays inside its half, also in wave64);
    /// in wave64 lane 31's sum added to the upper half; the wave's total
    /// read from lane W - 1, which is an absent lane of a partial wave.
    /// Each thread stores `prefix + (total << 16)`.
    pub fn scan(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.push(force_exec(wave));
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0)));
        code.push(restore_exec(wave));
        code.push(vop1(OP_V_MOV_B32, 3, vgpr(2)));
        code.push(force_exec(wave));
        code.extend(vop3(0x365, 5, inline_neg(1), inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v5, -1, 0
        if wave == 64 {
            code.extend(vop3(0x366, 5, inline_neg(1), vgpr(5), 0)); // v_mbcnt_hi_u32_b32 v5, -1, v5
        }
        code.push(vop2(0x1B, 8, inline_u32(31), 5)); // v_and_b32 v8, 31, v5
        for k in [1, 2, 4, 8, 16] {
            code.push(vop2(0x27, 6, inline_u32(k), 5)); // v_subrev_nc_u32 v6, k, v5
            code.push(vop2(0x1A, 6, inline_u32(2), 6)); // v_lshlrev_b32 v6, 2, v6
            code.extend(ds(0xB3, 7, 6, 3, 0, 0, 0)); // ds_bpermute_b32 v7, v6, v3
            code.push(vopc(0xC3, inline_u32(k), 8)); // v_cmp_le_u32 vcc, k, v8
            code.push(vop2(0x01, 7, inline_u32(0), 7)); // v_cndmask_b32 v7, 0, v7, vcc
            code.push(vop2(0x25, 3, vgpr(3), 7)); // v_add_nc_u32 v3, v3, v7
        }
        if wave == 64 {
            code.extend(vop3(0x360, 20, vgpr(3), inline_u32(31), 0)); // v_readlane_b32 s20, v3, 31
            code.push(vop1(OP_V_MOV_B32, 9, 20));
            code.push(vopc(0xC3, inline_u32(32), 5)); // v_cmp_le_u32 vcc, 32, v5
            code.push(vop2(0x01, 7, inline_u32(0), 9)); // v_cndmask_b32 v7, 0, v9, vcc
            code.push(vop2(0x25, 3, vgpr(3), 7)); // v_add_nc_u32 v3, v3, v7
        }
        code.extend(vop3(0x360, 21, vgpr(3), inline_u32(wave - 1), 0)); // v_readlane_b32 s21, v3, W-1
        code.push(restore_exec(wave));
        code.push(vop1(OP_V_MOV_B32, 10, 21));
        code.push(vop2(0x1A, 10, inline_u32(16), 10)); // v_lshlrev_b32 v10, 16, v10
        code.push(vop2(0x25, 4, vgpr(3), 10)); // v_add_nc_u32 v4, v3, v10
        code.extend(store(4));
        code.push(S_ENDPGM);

        let n = words(wave, threads);
        let input = input(n);
        let value = |f: u32| if f < threads { input[f as usize] } else { 0 };
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            let base = f - f % wave;
            let lane = f - base;
            let half = lane - lane % 32;
            let mut prefix: u32 = (half..=lane).map(|j| value(base + j)).sum();
            if half == 32 {
                prefix += (0..32).map(|j| value(base + j)).sum::<u32>();
            }
            let total: u32 = (0..wave).map(|j| value(base + j)).sum();
            expected[f as usize] = prefix + (total << 16);
        }
        PartialProgram {
            name: "scan",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input,
            expected,
            absent_access: false,
        }
    }

    /// Under all-ones EXEC, a loop that shifts EXEC left once per iteration
    /// until it is empty: W iterations whatever the thread count, because
    /// every lane of the wave exists. Each thread stores the count.
    pub fn exec_loop(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.push(force_exec(wave));
        code.push(s_mov_b32(20, inline_u32(0)));
        let start = code.len();
        code.push(sop2(0x00, 20, 20, inline_u32(1))); // s_add_u32 s20, s20, 1
        let shift = if wave == 64 { 0x1F } else { 0x1E };
        code.push(sop2(shift, EXEC_LO, EXEC_LO, inline_u32(1))); // s_lshl exec, exec, 1
        let delta = start as i32 - (code.len() as i32 + 1);
        code.push(branch(SOPP_CBRANCH_EXECNZ, delta));
        code.push(restore_exec(wave));
        code.push(vop1(OP_V_MOV_B32, 3, 20));
        code.extend(store(3));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        expected[..threads as usize].fill(wave);
        PartialProgram {
            name: "exec-loop",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input: input(n),
            expected,
            absent_access: false,
        }
    }

    /// Under all-ones EXEC, `v_cmp` of a condition every lane meets, then
    /// the mask's bit count: W whatever the thread count, because absent
    /// lanes vote too. Each thread stores the count.
    pub fn ballot_count(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.push(force_exec(wave));
        code.extend(vop3(0xC3, 20, inline_u32(0), vgpr(0), 0)); // v_cmp_le_u32 s[20:21], 0, v0
        // s_bcnt1_i32_b64 s16, s[20:21] (b32 of s20 in wave32, where the
        // compare writes only s20)
        let count = if wave == 64 { 0x10 } else { 0x0F };
        code.push(sop1(count, 16, 20));
        code.push(restore_exec(wave));
        code.push(vop1(OP_V_MOV_B32, 3, 16));
        code.extend(store(3));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        expected[..threads as usize].fill(wave);
        PartialProgram {
            name: "ballot-count",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input: input(n),
            expected,
            absent_access: false,
        }
    }

    /// Under all-ones EXEC every lane stores `100 + lane` at its thread id,
    /// which is 0 in an absent lane. The absent lanes' stores are not
    /// performed, so word 0 keeps lane 0's 100, and the run reports them.
    pub fn absent_store(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.push(force_exec(wave));
        code.extend(vop3(0x365, 5, inline_neg(1), inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v5, -1, 0
        if wave == 64 {
            code.extend(vop3(0x366, 5, inline_neg(1), vgpr(5), 0)); // v_mbcnt_hi_u32_b32 v5, -1, v5
        }
        code.push(vop2(0x25, 3, LITERAL, 5)); // v_add_nc_u32 v3, 100, v5
        code.push(100);
        code.extend(store(3));
        code.push(restore_exec(wave));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            expected[f as usize] = 100 + f % wave;
        }
        PartialProgram {
            name: "absent-store",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input: input(n),
            expected,
            absent_access: true,
        }
    }

    const S_BARRIER: u32 = 0x0A;

    /// Each thread stores its wave's number, from
    /// `s_get_waveid_in_workgroup`: `f / W`.
    pub fn wave_ids(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.extend(smem(0x2A, 20, 0, 0, NULL)); // s_get_waveid_in_workgroup s20
        code.push(vop1(OP_V_MOV_B32, 3, 20));
        code.extend(store(3));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            expected[f as usize] = f / wave;
        }
        PartialProgram {
            name: "wave-ids",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input: input(n),
            expected,
            absent_access: false,
        }
    }

    /// Under all-ones EXEC every lane loads `input[tid]` (tid 0 in an absent
    /// lane: loads have no side effect, so it is performed and not
    /// reported); each thread stores what its wave's last lane loaded.
    pub fn absent_load(wave: u32, threads: u32) -> PartialProgram {
        let mut code = vec![force_exec(wave)];
        code.extend(mubuf(
            OP_BUFFER_LOAD_DWORD,
            2,
            0,
            0,
            inline_u32(0),
            0,
            true,
            false,
            false,
        )); // buffer_load_dword v2, v0, s[0:3] idxen
        code.extend(vop3(0x360, 20, vgpr(2), inline_u32(wave - 1), 0)); // v_readlane_b32 s20, v2, W-1
        code.push(restore_exec(wave));
        code.push(vop1(OP_V_MOV_B32, 3, 20));
        code.extend(store(3));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let input = input(n);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            let last = f - f % wave + wave - 1;
            expected[f as usize] = input[if last < threads { last as usize } else { 0 }];
        }
        PartialProgram {
            name: "absent-load",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input,
            expected,
            absent_access: false,
        }
    }

    /// The LDS word counting the atomics, past every thread's word.
    const COUNTER: u32 = 4096;

    /// Several waves, the last partial, share LDS. Each thread writes its
    /// input at dword tid and adds 1 to the counter; after `s_barrier` it
    /// reads dword `T - 1 - tid` and the counter, which every thread (and
    /// no absent lane) incremented: it stores `input[T - 1 - tid] + (T << 16)`.
    pub fn lds_group(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.extend(ds(0x0D, 0, 1, 2, 0, 0, 0)); // ds_write_b32 v1, v2
        code.extend([vop1(OP_V_MOV_B32, 7, LITERAL), COUNTER]);
        code.push(vop1(OP_V_MOV_B32, 8, inline_u32(1)));
        code.extend(ds(0x00, 0, 7, 8, 0, 0, 0)); // ds_add_u32 v7, v8
        code.push(sopp(S_BARRIER, 0));
        code.extend([vop1(OP_V_MOV_B32, 6, LITERAL), threads - 1]);
        code.push(vop2(0x27, 5, vgpr(0), 6)); // v_subrev_nc_u32 v5, v0, v6
        code.push(vop2(0x1A, 5, inline_u32(2), 5)); // v_lshlrev_b32 v5, 2, v5
        code.extend(ds(0x36, 3, 5, 0, 0, 0, 0)); // ds_read_b32 v3, v5
        code.extend(ds(0x36, 9, 7, 0, 0, 0, 0)); // ds_read_b32 v9, v7
        code.push(vop2(0x1A, 9, inline_u32(16), 9)); // v_lshlrev_b32 v9, 16, v9
        code.push(vop2(0x25, 3, vgpr(3), 9)); // v_add_nc_u32 v3, v3, v9
        code.extend(store(3));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let input = input(n);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            expected[f as usize] = input[(threads - 1 - f) as usize] + (threads << 16);
        }
        PartialProgram {
            name: "lds-group",
            shape: [threads, 1, 1],
            code,
            lds_bytes: COUNTER + 4,
            input,
            expected,
            absent_access: false,
        }
    }

    /// Under all-ones EXEC every lane writes `100 + lane` to LDS at its
    /// thread id (0 in an absent lane) and adds 1 to the counter. The
    /// absent lanes' writes are not performed and the run reports them.
    /// After `s_barrier` each thread reads its own word and the counter, T,
    /// and stores `100 + lane + (T << 16)`.
    pub fn absent_lds(wave: u32, threads: u32) -> PartialProgram {
        let mut code = prologue();
        code.push(force_exec(wave));
        code.extend(vop3(0x365, 5, inline_neg(1), inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v5, -1, 0
        if wave == 64 {
            code.extend(vop3(0x366, 5, inline_neg(1), vgpr(5), 0)); // v_mbcnt_hi_u32_b32 v5, -1, v5
        }
        code.extend([vop2(0x25, 3, LITERAL, 5), 100]); // v_add_nc_u32 v3, 100, v5
        code.extend(ds(0x0D, 0, 1, 3, 0, 0, 0)); // ds_write_b32 v1, v3
        code.extend([vop1(OP_V_MOV_B32, 7, LITERAL), COUNTER]);
        code.push(vop1(OP_V_MOV_B32, 8, inline_u32(1)));
        code.extend(ds(0x00, 0, 7, 8, 0, 0, 0)); // ds_add_u32 v7, v8
        code.push(restore_exec(wave));
        code.push(sopp(S_BARRIER, 0));
        code.extend(ds(0x36, 4, 1, 0, 0, 0, 0)); // ds_read_b32 v4, v1
        code.extend(ds(0x36, 9, 7, 0, 0, 0, 0)); // ds_read_b32 v9, v7
        code.push(vop2(0x1A, 9, inline_u32(16), 9)); // v_lshlrev_b32 v9, 16, v9
        code.push(vop2(0x25, 4, vgpr(4), 9)); // v_add_nc_u32 v4, v4, v9
        code.extend(store(4));
        code.push(S_ENDPGM);
        let n = words(wave, threads);
        let mut expected = vec![0xDEAD_BEEF; n];
        for f in 0..threads {
            expected[f as usize] = 100 + f % wave + (threads << 16);
        }
        PartialProgram {
            name: "absent-lds",
            shape: [threads, 1, 1],
            code,
            lds_bytes: COUNTER + 4,
            input: input(n),
            expected,
            absent_access: true,
        }
    }

    /// DPP16 `row_shl:1` of each thread's input, so the last present lane
    /// of a partial wave reads the first absent one, which is inactive: with
    /// `bound_ctrl` it reads 0, without it the destination keeps 0x77. A
    /// lane at the end of its row reads past it (invalid either way). The
    /// two results go to words `tid` and `n + tid`, n being the lanes.
    pub fn dpp_absent(wave: u32, threads: u32) -> PartialProgram {
        let n = words(wave, threads);
        let mut code = prologue();
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0x33)));
        code.extend([
            vop1(OP_V_MOV_B32, 3, 0xFA),
            dpp(2, 0x101, 0xF, 0xF, true, false),
        ]);
        code.extend([vop1(OP_V_MOV_B32, 4, LITERAL), 0x77]);
        code.extend([
            vop1(OP_V_MOV_B32, 4, 0xFA),
            dpp(2, 0x101, 0xF, 0xF, false, false),
        ]);
        code.extend(store(3));
        code.extend([vop2(0x25, 0, LITERAL, 0), n as u32]); // v_add_nc_u32 v0, n, v0
        code.extend(store(4));
        code.push(S_ENDPGM);
        let input = input(2 * n);
        let mut expected = vec![0xDEAD_BEEF; 2 * n];
        for f in 0..threads {
            let source = f + 1;
            let read = (f % 16 != 15 && source < threads).then(|| input[source as usize]);
            expected[f as usize] = read.unwrap_or(0);
            expected[n + f as usize] = read.unwrap_or(0x77);
        }
        PartialProgram {
            name: "dpp-absent",
            shape: [threads, 1, 1],
            code,
            lds_bytes: 0,
            input,
            expected,
            absent_access: false,
        }
    }

    /// Every program and shape the tests run at `wave`: partial last waves
    /// at several thread counts (and some full ones, which must agree).
    pub fn all(wave: u32) -> Vec<PartialProgram> {
        let mut programs: Vec<PartialProgram> = [[8, 8, 1], [4, 4, 4], [5, 5, 5], [7, 3, 2]]
            .into_iter()
            .map(|shape| local_ids(wave, shape))
            .collect();
        for shape in [[3, 1, 1], [4, 4, 4], [5, 5, 5], [7, 3, 2]] {
            programs.push(absent_ids(wave, shape));
        }
        // 1000 and 1024 threads are 32 waves of wave32: the most a 32-lane
        // host must run in one workgroup.
        for threads in [1, 4, 33, 40, 63, 64, 65, 100, 125, 1000, 1024] {
            programs.push(scan(wave, threads));
            programs.push(exec_loop(wave, threads));
            programs.push(ballot_count(wave, threads));
        }
        for threads in [1, 40, 100, 1000, 1024] {
            programs.push(wave_ids(wave, threads));
            programs.push(lds_group(wave, threads));
        }
        // One wave, and several with the last partial.
        for threads in [1, 20, wave - 1, wave + 8, 3 * wave + 1] {
            programs.push(absent_store(wave, threads));
            programs.push(absent_lds(wave, threads));
            programs.push(absent_load(wave, threads));
        }
        // The last present lane inside a row (20, 40) and at a row's end (48).
        for threads in [20, 40, 48, wave + 8] {
            programs.push(dpp_absent(wave, threads));
        }
        programs
    }
}

/// Wave64 programs whose lanes cross the 32-lane halves (issue #8, WP3):
/// under `Paired` a host invocation carries lanes `j` and `j + 32`, so
/// these read, write and count lanes on both sides of lane 31/32. Each runs
/// two full waves of 64 (128 threads) and stores to `areas` blocks of 128
/// words, block `k` at word `128 k + tid`. Expectations are worked out here
/// from the ISA's definitions, without the compiler. Every lane-crossing
/// operation except the lane reads, lane writes and masks is local to its
/// 32-lane half or 16-lane row; those are checked across the row
/// boundaries 15/16, 31/32 and 47/48.
pub mod paired_waves {
    use super::asm::*;
    use super::int_programs::{prologue, store};
    use super::partial_waves::PartialProgram;

    pub const WAVE: u32 = 64;
    pub const THREADS: u32 = 2 * WAVE;

    fn input(words: usize) -> Vec<u32> {
        (0..words as u32).map(|i| (i * 7 + 3) % 101).collect()
    }

    fn program(name: &'static str, code: Vec<u32>, lds_bytes: u32, areas: usize) -> PartialProgram {
        let n = areas * THREADS as usize;
        PartialProgram {
            name,
            shape: [THREADS, 1, 1],
            code,
            lds_bytes,
            input: input(n),
            expected: vec![0xDEAD_BEEF; n],
            absent_access: false,
        }
    }

    /// Stores v`reg` at word `128 area + tid`, through v31.
    fn store_area(reg: u32, area: u32) -> Vec<u32> {
        if area == 0 {
            return store(reg);
        }
        let mut code = vec![vop2(0x25, 31, LITERAL, 0), area * THREADS]; // v_add_nc_u32 v31, 128 area, v0
        code.extend(mubuf(
            OP_BUFFER_STORE_DWORD,
            reg,
            31,
            1,
            inline_u32(0),
            0,
            true,
            false,
            false,
        ));
        code
    }

    /// v5 = the lane in the wave, from `v_mbcnt` of all lanes.
    fn lane_id() -> Vec<u32> {
        let mut code = vop3(0x365, 5, inline_neg(1), inline_u32(0), 0); // v_mbcnt_lo_u32_b32 v5, -1, 0
        code.extend(vop3(0x366, 5, inline_neg(1), vgpr(5), 0)); // v_mbcnt_hi_u32_b32 v5, -1, v5
        code
    }

    /// Calls `f(area, tid, wave input)` for every thread and area, setting
    /// the expected word it returns (`None` keeps 0xDEADBEEF).
    fn expect(
        program: &mut PartialProgram,
        areas: u32,
        mut f: impl FnMut(u32, usize, &[u32]) -> Option<u32>,
    ) {
        for wave in 0..2 {
            let base = wave * WAVE as usize;
            let wave_input = program.input[base..base + WAVE as usize].to_vec();
            for area in 0..areas {
                for lane in 0..WAVE as usize {
                    if let Some(word) = f(area, lane, &wave_input) {
                        program.expected[(area * THREADS) as usize + base + lane] = word;
                    }
                }
            }
        }
    }

    /// Masks of lanes 32-63 only, lanes 0-31 only, both halves, no lane, and
    /// the whole upper half, from `v_cmp` of the lane and the input's parity.
    /// For each, lane l stores `mbcnt + (s_bcnt1_b64 << 8) + (s_ff1_b64 <<
    /// 16)`, the find-first byte being 0xFF for an empty mask.
    pub fn ballots() -> PartialProgram {
        let mut code = prologue();
        code.extend(lane_id());
        code.push(vop2(0x1B, 7, inline_u32(1), 2)); // v_and_b32 v7, 1, v2
        code.extend(vop3(0xC3, 20, inline_u32(32), vgpr(5), 0)); // v_cmp_le_u32 s[20:21], 32, v5
        code.extend(vop3(0xC5, 22, inline_u32(0), vgpr(7), 0)); // v_cmp_ne_u32 s[22:23], 0, v7
        code.push(sop2(0x0F, 24, 20, 22)); // s_and_b64 s[24:25], s[20:21], s[22:23]
        code.push(sop2(0x15, 26, 22, 20)); // s_andn2_b64 s[26:27], s[22:23], s[20:21]
        code.extend(vop3(0xC4, 28, inline_u32(0), vgpr(5), 0)); // v_cmp_gt_u32 s[28:29], 0, v5
        let masks = [24, 26, 22, 28, 20];
        for (area, &m) in masks.iter().enumerate() {
            code.push(sop1(0x10, 16, m)); // s_bcnt1_i32_b64 s16, s[m:m+1]
            code.push(sop1(0x14, 17, m)); // s_ff1_i32_b64 s17, s[m:m+1]
            code.extend([sop2(0x0E, 17, 17, LITERAL), 0xFF]); // s_and_b32 s17, s17, 0xFF
            code.push(sop2(0x1E, 17, 17, inline_u32(16))); // s_lshl_b32 s17, s17, 16
            code.push(sop2(0x1E, 16, 16, inline_u32(8))); // s_lshl_b32 s16, s16, 8
            code.push(sop2(0x00, 16, 16, 17)); // s_add_u32 s16, s16, s17
            code.extend(vop3(0x365, 6, m, inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v6, s[m], 0
            code.extend(vop3(0x366, 6, m + 1, vgpr(6), 0)); // v_mbcnt_hi_u32_b32 v6, s[m+1], v6
            code.push(vop2(0x25, 6, 16, 6)); // v_add_nc_u32 v6, s16, v6
            code.extend(store_area(6, area as u32));
        }
        code.push(S_ENDPGM);
        let mut p = program("ballots", code, 0, masks.len());
        expect(&mut p, masks.len() as u32, |area, lane, input| {
            let mask = (0..64u32).fold(0u64, |mask, l| {
                let odd = input[l as usize] & 1 == 1;
                let bit = match area {
                    0 => l >= 32 && odd,
                    1 => l < 32 && odd,
                    2 => odd,
                    3 => false,
                    _ => l >= 32,
                };
                mask | (u64::from(bit) << l)
            });
            let below = (mask & ((1u64 << lane) - 1)).count_ones();
            let first = if mask == 0 {
                0xFF
            } else {
                mask.trailing_zeros()
            };
            Some(below + (mask.count_ones() << 8) + (first << 16))
        });
        p
    }

    /// `v_readlane` at lanes 0, 31, 32, 63 and at a lane computed from the
    /// input; `v_readfirstlane` with EXEC's first lane 37 and 63; and
    /// `v_writelane` from one half into the other (lanes 40 and 7, and the
    /// computed lane), which ignores EXEC.
    pub fn lane_reads() -> PartialProgram {
        let mut code = prologue();
        for (s, lane) in [(20, 0), (21, 31), (22, 32), (23, 63)] {
            code.extend(vop3(0x360, s, vgpr(2), inline_u32(lane), 0)); // v_readlane_b32 s, v2, lane
        }
        code.push(sop2(0x0E, 24, 20, inline_u32(63))); // s_and_b32 s24, s20, 63
        code.extend(vop3(0x360, 25, vgpr(2), 24, 0)); // v_readlane_b32 s25, v2, s24
        code.push(sop1(0x04, 10, EXEC_LO)); // s_mov_b64 s[10:11], exec
        code.push(s_mov_b32(EXEC_LO, inline_u32(0)));
        code.extend([s_mov_b32(EXEC_HI, LITERAL), 0xFF00_0020]);
        code.push(vop1(0x02, 26, vgpr(2))); // v_readfirstlane_b32 s26, v2
        code.extend([s_mov_b32(EXEC_HI, LITERAL), 0x8000_0000]);
        code.push(vop1(0x02, 27, vgpr(2))); // v_readfirstlane_b32 s27, v2
        code.push(sop1(0x04, EXEC_LO, 10)); // s_mov_b64 exec, s[10:11]
        code.push(vop1(OP_V_MOV_B32, 9, vgpr(2)));
        code.extend(vop3(0x361, 9, 20, inline_u32(40), 0)); // v_writelane_b32 v9, s20, 40
        code.extend(vop3(0x361, 9, 23, inline_u32(7), 0)); // v_writelane_b32 v9, s23, 7
        code.extend(vop3(0x361, 9, 21, 24, 0)); // v_writelane_b32 v9, s21, s24
        code.extend(store_area(9, 0));
        for (s, shift) in [(21, 8), (22, 16), (23, 24)] {
            code.push(sop2(0x1E, s, s, inline_u32(shift))); // s_lshl_b32 s, s, shift
            code.push(sop2(0x00, 20, 20, s)); // s_add_u32 s20, s20, s
        }
        code.push(vop1(OP_V_MOV_B32, 6, 20));
        code.extend(store_area(6, 1));
        code.push(sop2(0x1E, 26, 26, inline_u32(8))); // s_lshl_b32 s26, s26, 8
        code.push(sop2(0x1E, 27, 27, inline_u32(16))); // s_lshl_b32 s27, s27, 16
        code.push(sop2(0x00, 25, 25, 26)); // s_add_u32 s25, s25, s26
        code.push(sop2(0x00, 25, 25, 27)); // s_add_u32 s25, s25, s27
        code.push(vop1(OP_V_MOV_B32, 6, 25));
        code.extend(store_area(6, 2));
        code.push(S_ENDPGM);
        let mut p = program("lane-reads", code, 0, 3);
        expect(&mut p, 3, |area, lane, input| {
            let computed = (input[0] & 63) as usize;
            Some(match area {
                0 => {
                    let mut v9 = input.to_vec();
                    v9[40] = input[0];
                    v9[7] = input[63];
                    v9[computed] = input[31];
                    v9[lane]
                }
                1 => input[0] | (input[31] << 8) | (input[32] << 16) | (input[63] << 24),
                _ => input[computed] | (input[37] << 8) | (input[63] << 16),
            })
        });
        p
    }

    /// DPP16 `v_mov_b32` with each RDNA row control: (control, row mask,
    /// bank mask, bound_ctrl, the destination's earlier value).
    const DPP: [(u32, u32, u32, bool, u32); 8] = [
        (0x101, 0xF, 0xF, true, 0x11),  // row_shl:1
        (0x111, 0xF, 0xF, false, 0x77), // row_shr:1, invalid lanes keep v
        (0x140, 0xA, 0xF, true, 0x55),  // row_mirror, rows 1 and 3 written
        (0x155, 0xF, 0x5, true, 0x66),  // row_share:5, banks 0 and 2 written
        (0x169, 0xF, 0xF, true, 0x22),  // row_xmask:9
        (0x1B, 0xF, 0xF, true, 0x33),   // quad_perm:[3,2,1,0]
        (0x123, 0xF, 0xF, true, 0x44),  // row_ror:3
        (0x141, 0xF, 0xF, true, 0x88),  // row_half_mirror
    ];

    /// DPP16 row operations of v2 in every row, so across 15/16, 31/32
    /// and 47/48, with row and bank masks and bound_ctrl.
    pub fn dpp_rows() -> PartialProgram {
        let mut code = prologue();
        for (k, &(control, row_mask, bank_mask, bound, old)) in DPP.iter().enumerate() {
            let dst = 10 + k as u32;
            code.extend([vop1(OP_V_MOV_B32, dst, LITERAL), old]);
            code.extend([
                vop1(OP_V_MOV_B32, dst, 0xFA),
                dpp(2, control, row_mask, bank_mask, bound, false),
            ]);
            code.extend(store_area(dst, k as u32));
        }
        code.push(S_ENDPGM);
        let mut p = program("dpp-rows", code, 0, DPP.len());
        expect(&mut p, DPP.len() as u32, |area, lane, input| {
            let (control, row_mask, bank_mask, _, old) = DPP[area as usize];
            let (row, within) = (lane & !15, lane & 15);
            let read = match control {
                0x101 => (within < 15).then(|| row + within + 1),
                0x111 => (within >= 1).then(|| row + within - 1),
                0x140 => Some(row + 15 - within),
                0x155 => Some(row + 5),
                0x169 => Some(lane ^ 9),
                0x1B => Some((lane & !3) | (3 - (lane & 3))),
                0x123 => Some(row + (within + 13) % 16),
                _ => Some((lane & !7) | (7 - (lane & 7))),
            };
            let written =
                row_mask >> (lane / 16) & 1 == 1 && bank_mask >> ((lane / 4) & 3) & 1 == 1;
            Some(match (written, read) {
                (false, _) => old,
                (true, Some(l)) => input[l],
                // Only row_shl uses bound_ctrl, and writes 0.
                (true, None) if control == 0x101 => 0,
                (true, None) => old,
            })
        });
        p
    }

    const PERMLANE_LO: u32 = 0x1357_9BDF;
    const PERMLANE_HI: u32 = 0x0246_8ACE;

    /// `v_permlane16_b32` and `v_permlanex16_b32` with lane selects in
    /// s30/s31, in all four rows; then `v_permlanex16_b32` under the even
    /// lanes' EXEC, where an inactive source keeps the old value.
    pub fn permlanes() -> PartialProgram {
        let mut code = prologue();
        code.extend([s_mov_b32(30, LITERAL), PERMLANE_LO]);
        code.extend([s_mov_b32(31, LITERAL), PERMLANE_HI]);
        code.extend(vop3(0x377, 10, vgpr(2), 30, 31)); // v_permlane16_b32 v10, v2, s30, s31
        code.extend(vop3(0x378, 11, vgpr(2), 30, 31)); // v_permlanex16_b32 v11, v2, s30, s31
        code.extend([vop1(OP_V_MOV_B32, 12, LITERAL), 0x99]);
        code.push(sop1(0x04, 10, EXEC_LO)); // s_mov_b64 s[10:11], exec
        code.extend([s_mov_b32(EXEC_LO, LITERAL), 0x5555_5555]);
        code.extend([s_mov_b32(EXEC_HI, LITERAL), 0x5555_5555]);
        code.extend(vop3(0x378, 12, vgpr(2), 30, 31)); // v_permlanex16_b32 v12, v2, s30, s31
        code.push(sop1(0x04, EXEC_LO, 10)); // s_mov_b64 exec, s[10:11]
        for (area, reg) in [10, 11, 12].into_iter().enumerate() {
            code.extend(store_area(reg, area as u32));
        }
        code.push(S_ENDPGM);
        let mut p = program("permlanes", code, 0, 3);
        expect(&mut p, 3, |area, lane, input| {
            let within = lane & 15;
            let select = if within < 8 {
                PERMLANE_LO >> (4 * within)
            } else {
                PERMLANE_HI >> (4 * (within - 8))
            } as usize
                & 15;
            let row = if area == 0 {
                lane & !15
            } else {
                (lane & !15) ^ 16
            };
            let source = row | select;
            Some(match area {
                2 if lane % 2 == 1 => 0x99,
                2 if source % 2 == 1 => 0x99,
                _ => input[source],
            })
        });
        p
    }

    /// `ds_swizzle_b32` in bit mode (and 0x1C, or 0x01, xor 0x10) and quad
    /// mode, and `ds_bpermute_b32` of lanes l + 17 and 63 - l: each stays in
    /// its 32-lane half.
    pub fn swizzles() -> PartialProgram {
        let mut code = prologue();
        code.extend(lane_id());
        code.extend(ds(0x35, 10, 2, 0, 0, 0x3C, 0x40)); // ds_swizzle_b32 v10, v2 offset:0x403C
        code.extend(ds(0x35, 11, 2, 0, 0, 0x1B, 0x80)); // ds_swizzle_b32 v11, v2 offset:0x801B
        code.push(vop2(0x25, 6, inline_u32(17), 5)); // v_add_nc_u32 v6, 17, v5
        code.push(vop2(0x1A, 6, inline_u32(2), 6)); // v_lshlrev_b32 v6, 2, v6
        code.extend(ds(0xB3, 12, 6, 2, 0, 0, 0)); // ds_bpermute_b32 v12, v6, v2
        code.push(vop2(0x26, 7, inline_u32(63), 5)); // v_sub_nc_u32 v7, 63, v5
        code.push(vop2(0x1A, 7, inline_u32(2), 7)); // v_lshlrev_b32 v7, 2, v7
        code.extend(ds(0xB3, 13, 7, 2, 0, 0, 0)); // ds_bpermute_b32 v13, v7, v2
        for (area, reg) in [10, 11, 12, 13].into_iter().enumerate() {
            code.extend(store_area(reg, area as u32));
        }
        code.push(S_ENDPGM);
        let mut p = program("swizzles", code, 0, 4);
        expect(&mut p, 4, |area, lane, input| {
            let half = lane & 32;
            let l = lane & 31;
            let source = match area {
                0 => half | (((l & 0x1C) | 0x01) ^ 0x10),
                1 => (lane & !3) | (3 - (lane & 3)),
                2 => half | ((lane + 17) & 31),
                _ => half | ((63 - lane) & 31),
            };
            Some(input[source])
        });
        p
    }

    /// LDS atomics whose lanes 2k - 1 and 2k share dword k of their wave's
    /// 256 bytes, so lanes 31 and 32 share dword 16: `ds_add_rtn_u32` of the
    /// input, `ds_wrxchg_rtn_b32` of the lane, `ds_cmpst_rtn_b32` that swaps
    /// in lane + 2 where the dword holds lane + 1 (so lane 2k matches only
    /// after lane 2k - 1 swapped), and `ds_add_rtn_u32` of 1000 by lanes 0,
    /// 31, 32 and 63 only; then each lane reads its dword. The hardware does
    /// not order one instruction's lanes on one address; the expectations
    /// follow the project's model (`interp`), in which they apply in lane
    /// order.
    pub fn shared_dword() -> PartialProgram {
        let mut code = prologue();
        code.extend(lane_id());
        code.push(vop2(0x1B, 8, inline_u32(64), 0)); // v_and_b32 v8, 64, v0
        code.push(vop2(0x1A, 8, inline_u32(2), 8)); // v_lshlrev_b32 v8, 2, v8: the wave's bytes
        code.push(vop2(0x1A, 11, inline_u32(2), 5)); // v_lshlrev_b32 v11, 2, v5
        code.push(vop2(0x25, 11, vgpr(11), 8)); // v_add_nc_u32 v11, v11, v8
        code.push(vop1(OP_V_MOV_B32, 12, inline_u32(0)));
        code.extend(ds(0x0D, 0, 11, 12, 0, 0, 0)); // ds_write_b32 v11, v12
        code.push(vop2(0x25, 9, inline_u32(1), 5)); // v_add_nc_u32 v9, 1, v5
        code.push(vop2(0x16, 9, inline_u32(1), 9)); // v_lshrrev_b32 v9, 1, v9
        code.push(vop2(0x1A, 9, inline_u32(2), 9)); // v_lshlrev_b32 v9, 2, v9
        code.push(vop2(0x25, 9, vgpr(9), 8)); // v_add_nc_u32 v9, v9, v8
        code.extend(ds(0x20, 13, 9, 2, 0, 0, 0)); // ds_add_rtn_u32 v13, v9, v2
        code.extend(ds(0x2D, 14, 9, 5, 0, 0, 0)); // ds_wrxchg_rtn_b32 v14, v9, v5
        code.push(vop2(0x25, 19, inline_u32(1), 5)); // v_add_nc_u32 v19, 1, v5
        code.push(vop2(0x25, 20, inline_u32(2), 5)); // v_add_nc_u32 v20, 2, v5
        code.extend(ds(0x30, 18, 9, 19, 20, 0, 0)); // ds_cmpst_rtn_b32 v18, v9, v19, v20
        code.extend([vop1(OP_V_MOV_B32, 15, LITERAL), 0x44]);
        code.extend([vop1(OP_V_MOV_B32, 16, LITERAL), 1000]);
        code.push(sop1(0x04, 10, EXEC_LO)); // s_mov_b64 s[10:11], exec
        code.extend([s_mov_b32(EXEC_LO, LITERAL), 0x8000_0001]);
        code.extend([s_mov_b32(EXEC_HI, LITERAL), 0x8000_0001]);
        code.extend(ds(0x20, 15, 9, 16, 0, 0, 0)); // ds_add_rtn_u32 v15, v9, v16
        code.push(sop1(0x04, EXEC_LO, 10)); // s_mov_b64 exec, s[10:11]
        code.extend(ds(0x36, 17, 9, 0, 0, 0, 0)); // ds_read_b32 v17, v9
        for (area, reg) in [13, 14, 18, 15, 17].into_iter().enumerate() {
            code.extend(store_area(reg, area as u32));
        }
        code.push(S_ENDPGM);
        let mut p = program("shared-dword", code, 512, 5);
        expect(&mut p, 5, |area, lane, input| {
            // The wave's dwords, each operation applied lane by lane.
            let dword = |l: usize| l.div_ceil(2);
            let mut dwords = [0u32; 33];
            let mut returned = [[0x44u32; 64]; 4];
            for (l, &data) in input.iter().enumerate() {
                returned[0][l] = dwords[dword(l)];
                dwords[dword(l)] = dwords[dword(l)].wrapping_add(data);
            }
            for (l, old) in returned[1].iter_mut().enumerate() {
                *old = dwords[dword(l)];
                dwords[dword(l)] = l as u32;
            }
            for (l, old) in returned[2].iter_mut().enumerate() {
                *old = dwords[dword(l)];
                if *old == l as u32 + 1 {
                    dwords[dword(l)] = l as u32 + 2;
                }
            }
            for l in [0, 31, 32, 63] {
                returned[3][l] = dwords[dword(l)];
                dwords[dword(l)] += 1000;
            }
            Some(match area {
                4 => dwords[dword(lane)],
                k => returned[k as usize][lane],
            })
        });
        p
    }

    /// Stores and a VALU write under EXEC masks that differ between the
    /// halves: the upper half only, the lower half only, lanes 0, 31, 32
    /// and 63, and lanes 0-15 and 48-63.
    pub fn split_exec() -> PartialProgram {
        let mut code = prologue();
        code.extend([vop2(0x25, 3, LITERAL, 2), 1000]); // v_add_nc_u32 v3, 1000, v2
        code.push(vop1(OP_V_MOV_B32, 4, inline_u32(5)));
        code.push(sop1(0x04, 10, EXEC_LO)); // s_mov_b64 s[10:11], exec
        let masks: [(u32, u32); 3] = [(0, !0), (!0, 0), (0x8000_0001, 0x8000_0001)];
        for (area, &(lo, hi)) in masks.iter().enumerate() {
            code.extend([s_mov_b32(EXEC_LO, LITERAL), lo]);
            code.extend([s_mov_b32(EXEC_HI, LITERAL), hi]);
            code.extend(store_area(3, area as u32));
        }
        code.extend([s_mov_b32(EXEC_LO, LITERAL), 0x0000_FFFF]);
        code.extend([s_mov_b32(EXEC_HI, LITERAL), 0xFFFF_0000]);
        code.push(vop1(OP_V_MOV_B32, 4, inline_u32(7)));
        code.push(sop1(0x04, EXEC_LO, 10)); // s_mov_b64 exec, s[10:11]
        code.extend(store_area(4, 3));
        code.push(S_ENDPGM);
        let mut p = program("split-exec", code, 0, 4);
        expect(&mut p, 4, |area, lane, input| {
            let active = |(lo, hi): (u32, u32)| {
                let word = if lane < 32 { lo } else { hi };
                word >> (lane % 32) & 1 == 1
            };
            match area {
                3 => Some(if active((0x0000_FFFF, 0xFFFF_0000)) {
                    7
                } else {
                    5
                }),
                k => active(masks[k as usize]).then(|| input[lane] + 1000),
            }
        });
        p
    }

    /// `ds_write_addtid_b32` / `ds_read_addtid_b32` (M0 + offset + 4 *
    /// lane) at two keys per wave, M0 being the wave's 256 bytes and the
    /// second key 512 bytes further: lane l stores its input and l + 1000,
    /// lanes 0, 31, 32 and 63 then overwrite their first slot with 0x55.
    /// Each lane reloads both, and reads lane 63 - l's first slot and lane
    /// l ^ 32's second with `ds_read_b32`, so the guest lane, not the host
    /// invocation, must address each slot.
    pub fn addtid() -> PartialProgram {
        let mut code = prologue();
        code.extend(lane_id());
        code.push(vop2(0x1B, 8, inline_u32(64), 0)); // v_and_b32 v8, 64, v0
        code.push(vop2(0x1A, 8, inline_u32(2), 8)); // v_lshlrev_b32 v8, 2, v8: the wave's bytes
        code.push(vop1(0x02, 20, vgpr(8))); // v_readfirstlane_b32 s20, v8
        code.push(s_mov_b32(M0, 20));
        code.extend(ds(0xB0, 0, 0, 2, 0, 0, 0)); // ds_write_addtid_b32 v2
        code.extend([vop2(0x25, 6, LITERAL, 5), 1000]); // v_add_nc_u32 v6, 1000, v5
        code.extend(ds(0xB0, 0, 0, 6, 0, 0, 2)); // ds_write_addtid_b32 v6 offset:512
        code.push(sop1(0x04, 10, EXEC_LO)); // s_mov_b64 s[10:11], exec
        code.extend([s_mov_b32(EXEC_LO, LITERAL), 0x8000_0001]);
        code.extend([s_mov_b32(EXEC_HI, LITERAL), 0x8000_0001]);
        code.extend([vop1(OP_V_MOV_B32, 7, LITERAL), 0x55]);
        code.extend(ds(0xB0, 0, 0, 7, 0, 0, 0)); // ds_write_addtid_b32 v7
        code.push(sop1(0x04, EXEC_LO, 10)); // s_mov_b64 exec, s[10:11]
        code.extend(ds(0xB1, 13, 0, 0, 0, 0, 0)); // ds_read_addtid_b32 v13
        code.extend(ds(0xB1, 14, 0, 0, 0, 0, 2)); // ds_read_addtid_b32 v14 offset:512
        code.push(vop2(0x26, 16, inline_u32(63), 5)); // v_sub_nc_u32 v16, 63, v5
        code.push(vop2(0x1A, 16, inline_u32(2), 16)); // v_lshlrev_b32 v16, 2, v16
        code.push(vop2(0x25, 16, vgpr(16), 8)); // v_add_nc_u32 v16, v16, v8
        code.extend(ds(0x36, 15, 16, 0, 0, 0, 0)); // ds_read_b32 v15, v16
        code.push(vop2(0x1D, 17, inline_u32(32), 5)); // v_xor_b32 v17, 32, v5
        code.push(vop2(0x1A, 17, inline_u32(2), 17)); // v_lshlrev_b32 v17, 2, v17
        code.push(vop2(0x25, 17, vgpr(17), 8)); // v_add_nc_u32 v17, v17, v8
        code.extend(ds(0x36, 18, 17, 0, 0, 0, 2)); // ds_read_b32 v18, v17 offset:512
        for (area, reg) in [13, 14, 15, 18].into_iter().enumerate() {
            code.extend(store_area(reg, area as u32));
        }
        code.push(S_ENDPGM);
        let mut p = program("addtid", code, 1024, 4);
        expect(&mut p, 4, |area, lane, input| {
            let first = |l: usize| {
                if matches!(l, 0 | 31 | 32 | 63) {
                    0x55
                } else {
                    input[l]
                }
            };
            Some(match area {
                0 => first(lane),
                1 => lane as u32 + 1000,
                2 => first(63 - lane),
                _ => (lane ^ 32) as u32 + 1000,
            })
        });
        p
    }

    /// A compiler's wave64 inclusive scan and reduction: `v_add_nc_u32_dpp`
    /// with `row_shr:1, 2, 4, 8` (bound_ctrl) scans each 16-lane row;
    /// `v_permlanex16_b32` with every select 15 gives each lane the other
    /// row's total in its half, which the odd rows add; `v_readlane` of
    /// lanes 31 and 63 then gives each half's total. Lanes store their
    /// wave-wide prefix (the upper half adding lane 31's) and the totals.
    pub fn reduction() -> PartialProgram {
        let mut code = prologue();
        code.push(vop1(OP_V_MOV_B32, 3, vgpr(2)));
        for k in [1, 2, 4, 8] {
            // v_add_nc_u32_dpp v3, v3, v3 row_shr:k bound_ctrl
            code.extend([
                vop2(0x25, 3, 0xFA, 3),
                dpp(3, 0x110 | k, 0xF, 0xF, true, false),
            ]);
        }
        code.extend([s_mov_b32(30, inline_neg(1)), s_mov_b32(31, inline_neg(1))]);
        code.extend(vop3(0x378, 4, vgpr(3), 30, 31)); // v_permlanex16_b32 v4, v3, s30, s31
        code.extend(lane_id());
        code.push(vop2(0x1B, 6, inline_u32(16), 5)); // v_and_b32 v6, 16, v5
        code.push(vopc(0xC5, inline_u32(0), 6)); // v_cmp_ne_u32 vcc, 0, v6
        code.push(vop2(0x01, 4, inline_u32(0), 4)); // v_cndmask_b32 v4, 0, v4, vcc
        code.push(vop2(0x25, 3, vgpr(3), 4)); // v_add_nc_u32 v3, v3, v4
        code.extend(vop3(0x360, 20, vgpr(3), inline_u32(31), 0)); // v_readlane_b32 s20, v3, 31
        code.extend(vop3(0x360, 21, vgpr(3), inline_u32(63), 0)); // v_readlane_b32 s21, v3, 63
        code.push(vopc(0xC3, inline_u32(32), 5)); // v_cmp_le_u32 vcc, 32, v5
        code.push(vop1(OP_V_MOV_B32, 7, 20));
        code.push(vop2(0x01, 7, inline_u32(0), 7)); // v_cndmask_b32 v7, 0, v7, vcc
        code.push(vop2(0x25, 3, vgpr(3), 7)); // v_add_nc_u32 v3, v3, v7
        code.push(sop2(0x1E, 21, 21, inline_u32(16))); // s_lshl_b32 s21, s21, 16
        code.push(sop2(0x00, 20, 20, 21)); // s_add_u32 s20, s20, s21
        code.push(vop1(OP_V_MOV_B32, 8, 20));
        code.extend(store_area(3, 0));
        code.extend(store_area(8, 1));
        code.push(S_ENDPGM);
        let mut p = program("reduction", code, 0, 2);
        expect(&mut p, 2, |area, lane, input| {
            let half = |h: usize| input[32 * h..32 * h + 32].iter().sum::<u32>();
            Some(match area {
                0 => input[..=lane].iter().sum(),
                _ => half(0) | half(1) << 16,
            })
        });
        p
    }

    pub fn all() -> Vec<PartialProgram> {
        vec![
            ballots(),
            lane_reads(),
            dpp_rows(),
            permlanes(),
            swizzles(),
            shared_dword(),
            split_exec(),
            addtid(),
            reduction(),
        ]
    }
}

/// Integer programs in the [`IoTest`] layout, each with an input and its
/// expected output computed here without the compiler. Shared by the
/// interpreter, SPIR-V and device tests. Added for Neonwake on 2026-12-02.
pub mod int_programs {
    use super::IoTest;
    use super::asm::*;

    /// Input and output words of every program, and the invocations a device
    /// runs it with: one full wave64, or two wave32 waves, which the
    /// interpreter runs as a workgroup (`ComputeRun::run_group`).
    pub const LANES: usize = 64;

    /// Lanes of the LDS fixtures: one wave32, or part of a wave64. LDS is
    /// shared by the workgroup, so more waves would race on it.
    pub const ONE_WAVE: usize = 32;

    /// The first lane of `lane`'s wave: cross-lane operations stay inside it.
    fn wave_base(lane: usize, wave: u32) -> usize {
        lane - lane % wave as usize
    }

    pub struct IntProgram {
        pub name: &'static str,
        /// The dispatch's LDS allocation; 0 for programs without LDS.
        pub lds_bytes: u32,
        /// Words at [`CONST_BASE`](super::CONST_BASE); empty for programs
        /// without scalar loads.
        pub constants: Vec<u32>,
        /// Invocations a device runs the program with, and the words of its
        /// input and expected output.
        pub lanes: usize,
        pub code: Vec<u32>,
        pub input: Vec<u32>,
        pub expected: Vec<u32>,
    }

    impl IntProgram {
        /// The harness for this program at `wave`: its lanes, with its LDS
        /// allocation and constants. Run it with [`IoTest::run_workgroup`].
        pub fn io_test(&self, wave: u32) -> IoTest {
            let lanes = self.lanes;
            let mut test = IoTest::with_wave(&self.code, wave, lanes as u32, lanes);
            test.lds_bytes = self.lds_bytes as usize;
            if !self.constants.is_empty() {
                test = test.with_constants(&self.constants);
            }
            test
        }
    }

    /// Scalar loads, with the words of [`IoTest::with_constants`]: C[i] is
    /// constant word i (16 of them), and d = 60, the input of each wave's first
    /// lane, is read with `v_readfirstlane_b32`, so the host cannot evaluate
    /// offsets built from it. Each lane computes, from its input x:
    /// - s[40:41] = (C[2], C[3]) by `s_load_dwordx2` from the constants'
    ///   address (a load the host performs into the flattened table);
    /// - s42 = C[1] by `s_buffer_load_dword` at offset 4, which the plan
    ///   leaves to the buffer binding;
    /// - s[46:47] = (C[15], 0) by `s_buffer_load_dwordx2` at offset d, whose
    ///   second dword is past the 64 bytes;
    /// - s49 = 0 by `s_buffer_load_dword` at d - 64 plus 8, whose sum passes
    ///   2^32;
    /// - s[50:51] = (C[12], 0) through the V# of 11-byte records (5 of them,
    ///   55 bytes) at offset d - 12 = 48: the first dword ends at byte 52,
    ///   inside record 4, and the second at byte 60, past it, though it
    ///   starts inside it (offset 52 is record 4, byte 8);
    /// - s53 = 0 through the V# of 2-byte records at d - 64 plus 8 again: its
    ///   2^32 + 4 bytes cover the unaligned offset that marks the overflow,
    ///   which reads 0 only because it is unaligned;
    /// - s54 = C[1] through the same V# at offset 4, which only its size
    ///   beyond 2^32 bytes covers.
    ///
    /// v3 = ((x + C2) ^ C3) + C1 ^ C15 + C12 ^ C1, the other loads adding 0.
    pub fn scalar_loads(_wave: u32) -> IntProgram {
        const LITERAL: u32 = 255;
        let constants: Vec<u32> = (1..=16u32)
            .map(|i| i.wrapping_mul(0x0101_0101) ^ (i << 28))
            .collect();
        let mut code = prologue();
        code.extend(smem(0x01, 40, 6, 8, NULL)); // s_load_dwordx2 s[40:41], s[12:13], 0x8
        code.extend(smem(0x08, 42, 4, 4, NULL)); // s_buffer_load_dword s42, s[8:11], 0x4
        code.push(vop1(0x02, 44, 256 + 2)); // v_readfirstlane_b32 s44, v2
        code.extend(smem(0x09, 46, 4, 0, 44)); // s_buffer_load_dwordx2 s[46:47], s[8:11], s44
        code.push(sop2(0x00, 45, 44, LITERAL)); // s_add_u32 s45, s44, -64
        code.push((-64i32) as u32);
        code.extend(smem(0x08, 49, 4, 8, 45)); // s_buffer_load_dword s49, s[8:11], s45 offset:8
        code.push(sop2(0x00, 52, 44, LITERAL)); // s_add_u32 s52, s44, -12
        code.push((-12i32) as u32);
        code.extend(smem(0x09, 50, 7, 0, 52)); // s_buffer_load_dwordx2 s[50:51], s[14:17], s52
        code.extend(smem(0x08, 53, 9, 8, 45)); // s_buffer_load_dword s53, s[18:21], s45 offset:8
        code.extend(smem(0x08, 54, 9, 4, NULL)); // s_buffer_load_dword s54, s[18:21], 0x4
        code.push(vop2(0x25, 3, 40, 2)); // v_add_nc_u32 v3, s40, v2
        for (op, s) in [
            (0x1D, 41),
            (0x25, 42),
            (0x1D, 46),
            (0x25, 47),
            (0x1D, 49),
            (0x25, 50),
            (0x1D, 51),
            (0x25, 53),
            (0x1D, 54),
        ] {
            code.push(vop2(op, 3, s, 3));
        }
        let mut input: Vec<u32> = (0..LANES as u32)
            .map(|i| i.wrapping_mul(0x9E37_79B9))
            .collect();
        // d is read from the wave's first lane, so every wave starts with it.
        for x in input.iter_mut().step_by(32) {
            *x = 60;
        }
        let c = &constants;
        let expected = input
            .iter()
            .map(|&x| {
                ((x.wrapping_add(c[2]) ^ c[3]).wrapping_add(c[1]) ^ c[15]).wrapping_add(c[12])
                    ^ c[1]
            })
            .collect();
        IntProgram {
            name: "scalar-loads",
            lds_bytes: 0,
            constants,
            lanes: LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// v1 = tid * 4 (byte offset); v2 = input[tid] (s[0:3], idxen).
    pub fn prologue() -> Vec<u32> {
        let mut c = vec![vop2(0x1A, 1, inline_u32(2), 0)]; // v_lshlrev_b32 v1, 2, v0
        c.extend(mubuf(
            OP_BUFFER_LOAD_DWORD,
            2,
            0,
            0,
            inline_u32(0),
            0,
            true,
            false,
            false,
        ));
        c
    }

    /// Store v`reg` to output[tid] (s[4:7], idxen).
    pub fn store(reg: u32) -> Vec<u32> {
        mubuf(
            OP_BUFFER_STORE_DWORD,
            reg,
            0,
            1,
            inline_u32(0),
            0,
            true,
            false,
            false,
        )
    }

    fn finish(mut code: Vec<u32>, reg: u32) -> Vec<u32> {
        code.extend(store(reg));
        code.push(S_ENDPGM);
        code
    }

    /// v3 = v2 > 16 ? 2 : 1, with s_and_saveexec / s_xor / execz branches.
    pub fn if_else(_wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0)));
        code.push(vopc(0xC1, inline_u32(16), 2)); // v_cmp_lt_u32 vcc, 16, v2
        code.push(sop1(0x24, 10, VCC_LO)); // s_and_saveexec_b64 s[10:11], vcc
        code.push(branch(SOPP_CBRANCH_EXECZ, 1));
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(2)));
        code.push(sop2(0x13, EXEC_LO, 10, EXEC_LO)); // s_xor_b64 exec, s[10:11], exec
        code.push(branch(SOPP_CBRANCH_EXECZ, 1));
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(1)));
        code.push(sop2(0x11, EXEC_LO, EXEC_LO, 10)); // s_or_b64 exec, exec, s[10:11]
        let input: Vec<u32> = (0..LANES as u32).collect();
        let expected = input.iter().map(|&x| if x > 16 { 2 } else { 1 }).collect();
        IntProgram {
            name: "if-else",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// [`if_else`] with the store inside each arm, under a partial EXEC, so
    /// each arm's store must keep the other arm's lanes unchanged.
    pub fn store_in_arms(_wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(vopc(0xC1, inline_u32(16), 2)); // v_cmp_lt_u32 vcc, 16, v2
        code.push(sop1(0x24, 10, VCC_LO)); // s_and_saveexec_b64 s[10:11], vcc
        let store_len = store(3).len() as i32;
        code.push(branch(SOPP_CBRANCH_EXECZ, 1 + store_len));
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(2)));
        code.extend(store(3));
        code.push(sop2(0x13, EXEC_LO, 10, EXEC_LO)); // s_xor_b64 exec, s[10:11], exec
        code.push(branch(SOPP_CBRANCH_EXECZ, 1 + store_len));
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(1)));
        code.extend(store(3));
        code.push(sop2(0x11, EXEC_LO, EXEC_LO, 10)); // s_or_b64 exec, exec, s[10:11]
        code.push(S_ENDPGM);
        let input: Vec<u32> = (0..LANES as u32).collect();
        let expected = input.iter().map(|&x| if x > 16 { 2 } else { 1 }).collect();
        IntProgram {
            name: "store-in-arms",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code,
            input,
            expected,
        }
    }

    /// A wave-uniform SCC branch whose taken arm stores and sets s18, merged
    /// with the other arm's s18: v3 = v2 + (input[5] < 50 ? 7 : 9), stored
    /// over the arm's store.
    pub fn uniform_branch(wave: u32) -> IntProgram {
        let mut code = prologue();
        code.extend(vop3(0x360, 17, vgpr(2), inline_u32(5), 0)); // v_readlane_b32 s17, v2, 5
        code.push(sopc(0x0A, 17, inline_u32(50))); // s_cmp_lt_u32 s17, 50
        let arm = 1 + store(2).len() as i32 + 1;
        code.push(branch(SOPP_CBRANCH_SCC0, arm));
        code.push(s_mov_b32(18, inline_u32(7)));
        code.extend(store(2));
        code.push(branch(SOPP_BRANCH, 1));
        code.push(s_mov_b32(18, inline_u32(9)));
        code.push(vop2(0x25, 3, 18, 2)); // v_add_nc_u32 v3, s18, v2
        let input: Vec<u32> = (0..LANES as u32).map(|i| i * 3).collect();
        let expected = (0..LANES)
            .map(|lane| {
                let add = if input[wave_base(lane, wave) + 5] < 50 {
                    7
                } else {
                    9
                };
                input[lane] + add
            })
            .collect();
        IntProgram {
            name: "uniform-branch",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// Counts v3 up to v2 in a loop whose lanes leave at different times.
    pub fn divergent_loop(_wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0)));
        code.push(sop1(0x04, 12, EXEC_LO)); // s_mov_b64 s[12:13], exec
        let start = code.len();
        code.push(vopc(0xD1, vgpr(3), 2)); // v_cmpx_lt_u32 v3, v2
        code.push(branch(SOPP_CBRANCH_EXECZ, 2));
        code.push(vop2(0x25, 3, inline_u32(1), 3)); // v_add_nc_u32 v3, 1, v3
        let delta = start as i32 - (code.len() as i32 + 1);
        code.push(branch(SOPP_BRANCH, delta));
        code.push(sop1(0x04, EXEC_LO, 12)); // s_mov_b64 exec, s[12:13]
        let input: Vec<u32> = (0..LANES as u32).map(|i| (i * 7) % 13).collect();
        IntProgram {
            name: "divergent-loop",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            expected: input.clone(),
            input,
        }
    }

    /// A uniform scalar loop with two exits that leave different s22 values,
    /// so its merge block has a phi: s20 counts from 1, leaving with s22 = 1
    /// at 3, or with s22 = 2 once it reaches n = (input[5] & 7) + 1.
    /// v3 = v2 + s22.
    pub fn two_exit_loop(wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(s_mov_b32(20, inline_u32(0)));
        code.extend(vop3(0x360, 21, vgpr(2), inline_u32(5), 0)); // v_readlane_b32 s21, v2, 5
        code.push(sop2(0x0E, 21, 21, inline_u32(7))); // s_and_b32 s21, s21, 7
        code.push(sop2(0x00, 21, 21, inline_u32(1))); // s_add_u32 s21, s21, 1
        let start = code.len();
        code.push(sop2(0x00, 20, 20, inline_u32(1))); // s_add_u32 s20, s20, 1
        code.push(s_mov_b32(22, inline_u32(1)));
        code.push(sopc(0x06, 20, inline_u32(3))); // s_cmp_eq_u32 s20, 3
        code.push(branch(SOPP_CBRANCH_SCC1, 3));
        code.push(s_mov_b32(22, inline_u32(2)));
        code.push(sopc(0x0A, 20, 21)); // s_cmp_lt_u32 s20, s21
        let delta = start as i32 - (code.len() as i32 + 1);
        code.push(branch(SOPP_CBRANCH_SCC1, delta));
        code.push(vop2(0x25, 3, 22, 2)); // v_add_nc_u32 v3, s22, v2
        let input: Vec<u32> = (0..LANES as u32).map(|i| i * 3).collect();
        let expected = (0..LANES)
            .map(|lane| {
                let n = (input[wave_base(lane, wave) + 5] & 7) + 1;
                input[lane] + if n >= 3 { 1 } else { 2 }
            })
            .collect();
        IntProgram {
            name: "two-exit-loop",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// An inner loop that breaks from inside an arm, nested in an outer loop
    /// that runs three times, so the value set in the arm reaches the outer
    /// loop's phis (found by review: an early loop exit into the inner merge
    /// would bypass the arm). Inner loop, s20 = 1, 2, 3: at 2 it continues at
    /// once; otherwise s22 = s20 + 5, and it breaks once s20 reaches 3. Each
    /// outer iteration adds s22 = 8 to v3, starting from v2.
    pub fn nested_break(_wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(vop1(OP_V_MOV_B32, 3, vgpr(2)));
        code.push(s_mov_b32(23, inline_u32(0)));
        let outer = code.len();
        code.push(s_mov_b32(20, inline_u32(0)));
        code.push(s_mov_b32(21, inline_u32(2)));
        let start = code.len();
        code.push(sop2(0x00, 20, 20, inline_u32(1))); // s_add_u32 s20, s20, 1
        code.push(sopc(0x06, 20, 21)); // s_cmp_eq_u32 s20, s21
        code.push(branch(SOPP_CBRANCH_SCC1, 3)); // to the inner back edge
        code.push(sop2(0x00, 22, 20, inline_u32(5))); // s_add_u32 s22, s20, 5
        code.push(sopc(0x0A, 20, inline_u32(3))); // s_cmp_lt_u32 s20, 3
        code.push(branch(SOPP_CBRANCH_SCC0, 1)); // break, from the arm
        let delta = start as i32 - (code.len() as i32 + 1);
        code.push(branch(SOPP_BRANCH, delta)); // inner back edge
        code.push(vop2(0x25, 3, 22, 3)); // v_add_nc_u32 v3, s22, v3
        code.push(sop2(0x00, 23, 23, inline_u32(1))); // s_add_u32 s23, s23, 1
        code.push(sopc(0x0A, 23, inline_u32(3))); // s_cmp_lt_u32 s23, 3
        let delta = outer as i32 - (code.len() as i32 + 1);
        code.push(branch(SOPP_CBRANCH_SCC1, delta)); // outer back edge
        let input: Vec<u32> = (0..LANES as u32).collect();
        let expected = input.iter().map(|&x| x + 3 * 8).collect();
        IntProgram {
            name: "nested-break",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// v3 = popcount(lanes with odd input) + readlane(v2, 5).
    pub fn lane_mask(wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(vop2(0x1B, 4, inline_u32(1), 2)); // v_and_b32 v4, 1, v2
        code.extend(vop3(0xC5, 20, inline_u32(0), vgpr(4), 0)); // v_cmp_ne_u32 s[20:21], 0, v4
        code.push(sop1(0x10, 16, 20)); // s_bcnt1_i32_b64 s16, s[20:21]
        code.extend(vop3(0x360, 17, vgpr(2), inline_u32(5), 0)); // v_readlane_b32 s17, v2, 5
        code.push(sop2(0x00, 16, 16, 17)); // s_add_u32 s16, s16, s17
        code.push(vop1(OP_V_MOV_B32, 3, 16));
        let input: Vec<u32> = (0..LANES as u32).map(|i| i * 3).collect();
        let expected = (0..LANES)
            .map(|lane| {
                let base = wave_base(lane, wave);
                let lanes = &input[base..base + wave as usize];
                let odd = lanes.iter().filter(|&&x| x & 1 == 1).count() as u32;
                odd + input[base + 5]
            })
            .collect();
        IntProgram {
            name: "lane-mask",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            expected,
            input,
        }
    }

    /// One instance of most supported integer operations, folded into v3 by
    /// alternate adds and xors: bit reversal, high multiplies, min/max,
    /// find-bit, bit count, bit-field extract and insert, add with carry and a
    /// select on it, shifts, a lane shuffle (ds_bpermute_b32), a register
    /// window (v_movrels_b32 under a run-time M0) and a 64-bit multiply-add.
    /// The expectations follow the ISA's definitions, computed here.
    pub fn int_ops(wave: u32) -> IntProgram {
        let mut code = prologue();
        code.push(vop1(0x38, 5, vgpr(2))); // v_bfrev_b32 v5, v2
        code.extend(vop3(0x16A, 6, vgpr(2), vgpr(5), 0)); // v_mul_hi_u32 v6, v2, v5
        code.extend(vop3(0x16C, 7, vgpr(2), vgpr(5), 0)); // v_mul_hi_i32 v7, v2, v5
        code.push(vop2(0x11, 8, vgpr(6), 7)); // v_min_i32 v8, v6, v7
        code.push(vop2(0x14, 9, vgpr(8), 5)); // v_max_u32 v9, v8, v5
        code.push(vop1(0x39, 10, vgpr(2))); // v_ffbh_u32 v10, v2
        code.push(vop1(0x3A, 11, vgpr(2))); // v_ffbl_b32 v11, v2
        code.push(vop1(0x3B, 12, vgpr(2))); // v_ffbh_i32 v12, v2
        code.extend(vop3(0x364, 13, vgpr(2), vgpr(10), 0)); // v_bcnt_u32_b32 v13, v2, v10
        code.extend(vop3(0x148, 14, vgpr(2), inline_u32(5), inline_u32(9))); // v_bfe_u32 v14, v2, 5, 9
        code.extend(vop3(0x14A, 15, vgpr(5), vgpr(2), vgpr(6))); // v_bfi_b32 v15, v5, v2, v6
        code.extend(vop3b(0x30F, 16, VCC_LO, vgpr(2), vgpr(5), 0)); // v_add_co_u32 v16, vcc, v2, v5
        code.push(vop2(0x01, 17, vgpr(10), 11)); // v_cndmask_b32 v17, v10, v11, vcc
        code.push(vop2(0x18, 18, inline_u32(7), 2)); // v_ashrrev_i32 v18, 7, v2
        code.push(vop2(0x16, 19, inline_u32(3), 2)); // v_lshrrev_b32 v19, 3, v2
        code.push(vop2(0x25, 24, inline_u32(1), 0)); // v_add_nc_u32 v24, 1, v0
        code.push(vop2(0x1A, 24, inline_u32(2), 24)); // v_lshlrev_b32 v24, 2, v24
        code.extend(ds(0xB3, 20, 24, 2, 0, 0, 0)); // ds_bpermute_b32 v20, v24, v2
        code.extend(vop3(0x360, 30, vgpr(2), inline_u32(5), 0)); // v_readlane_b32 s30, v2, 5
        code.push(sop2(0x0E, M0, 30, inline_u32(3))); // s_and_b32 m0, s30, 3
        code.push(vop1(0x43, 21, vgpr(5))); // v_movrels_b32 v21, v5
        code.extend(vop3b(0x176, 22, NULL, vgpr(2), vgpr(5), vgpr(6))); // v_mad_u64_u32 v[22:23], null, v2, v5, v[6:7]
        code.push(vop1(OP_V_MOV_B32, 3, vgpr(5)));
        for (k, r) in (6..=23).enumerate() {
            let op = if k % 2 == 0 { 0x25 } else { 0x1D }; // v_add_nc_u32 / v_xor_b32
            code.push(vop2(op, 3, vgpr(r), 3));
        }
        let input: Vec<u32> = (0..LANES as u32)
            .map(|i| match i {
                0 => 0,
                1 => u32::MAX,
                _ => i.wrapping_mul(0x9E37_79B9) ^ (i << 3),
            })
            .collect();
        let expected = (0..LANES)
            .map(|lane| {
                let base = wave_base(lane, wave);
                let m0 = (input[base + 5] & 3) as usize;
                let x = input[lane];
                let v5 = x.reverse_bits();
                let v6 = ((u64::from(x) * u64::from(v5)) >> 32) as u32;
                let v7 = ((i64::from(x as i32) * i64::from(v5 as i32)) >> 32) as u32;
                let v8 = (v6 as i32).min(v7 as i32) as u32;
                let v9 = v8.max(v5);
                let v10 = if x == 0 { u32::MAX } else { x.leading_zeros() };
                let v11 = if x == 0 { u32::MAX } else { x.trailing_zeros() };
                let v12 = match x as i32 {
                    0 | -1 => u32::MAX,
                    s if s < 0 => (!x).leading_zeros(),
                    _ => x.leading_zeros(),
                };
                let v13 = x.count_ones().wrapping_add(v10);
                let v14 = (x >> 5) & 0x1FF;
                let v15 = (v5 & x) | (!v5 & v6);
                let (v16, carry) = x.overflowing_add(v5);
                let v17 = if carry { v11 } else { v10 };
                let v18 = ((x as i32) >> 7) as u32;
                let v19 = x >> 3;
                // ds_bpermute reaches only its own 32-lane half, also in wave64.
                let half = lane - lane % 32;
                let v20 = input[half + (lane + 1) % 32];
                let v21 = [v5, v6, v7, v8][m0];
                let wide = (u64::from(x) * u64::from(v5))
                    .wrapping_add(u64::from(v6) | (u64::from(v7) << 32));
                let regs = [
                    v6,
                    v7,
                    v8,
                    v9,
                    v10,
                    v11,
                    v12,
                    v13,
                    v14,
                    v15,
                    v16,
                    v17,
                    v18,
                    v19,
                    v20,
                    v21,
                    wide as u32,
                    (wide >> 32) as u32,
                ];
                regs.iter().enumerate().fold(v5, |acc, (k, &r)| {
                    if k % 2 == 0 {
                        r.wrapping_add(acc)
                    } else {
                        r ^ acc
                    }
                })
            })
            .collect();
        IntProgram {
            name: "int-ops",
            lds_bytes: 0,
            constants: Vec::new(),
            lanes: LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// A byte model of LDS for expectations computed without the compiler,
    /// from the ISA's rules: a dword is inside the allocation when all its
    /// bytes are, dwords past it read 0, and stores to them are dropped.
    struct LdsModel(Vec<u8>);

    impl LdsModel {
        fn new(bytes: usize) -> Self {
            Self(vec![0; bytes])
        }

        fn inside(&self, addr: u32) -> bool {
            (addr as usize & !3) + 4 <= self.0.len()
        }

        fn read(&self, addr: u32) -> u32 {
            let a = addr as usize & !3;
            if self.inside(addr) {
                u32::from_le_bytes(self.0[a..a + 4].try_into().unwrap())
            } else {
                0
            }
        }

        /// The `mask`ed bits at byte `addr` of its dword.
        fn field(&self, addr: u32, mask: u32) -> u32 {
            (self.read(addr) >> (8 * (addr & 3))) & mask
        }

        fn write(&mut self, addr: u32, bytes: &[u8]) {
            if self.inside(addr) {
                let a = addr as usize;
                self.0[a..a + bytes.len()].copy_from_slice(bytes);
            }
        }
    }

    /// LDS within one wave, with a 256-byte allocation. Each lane:
    /// - stores its input at dword tid and at dword 32 + tid, and reads its
    ///   neighbour's (dword tid ^ 1);
    /// - stores its low byte at byte 128 + 2 tid, so each dword of 32..47
    ///   keeps two bytes of the earlier store, and reads byte 191 - 2 tid
    ///   (one that was kept) and a sign-extended half-word from 128 + 2 (tid
    ///   & 7) (one stored byte, one kept);
    /// - stores its input at dword 40 + tid, past the allocation for lanes 24
    ///   and up, then reads dwords 39 + tid and 40 + tid, and dword 0.
    pub fn lds_exchange(_wave: u32) -> IntProgram {
        const LDS: u32 = 256;
        let mut code = prologue();
        code.extend(ds(0x0D, 0, 1, 2, 0, 0, 0)); // ds_write_b32 v1, v2
        code.extend(ds(0x0D, 0, 1, 2, 0, 128, 0)); // ds_write_b32 v1, v2 offset:128
        code.push(vop2(0x1D, 5, inline_u32(4), 1)); // v_xor_b32 v5, 4, v1
        code.extend(ds(0x36, 3, 5, 0, 0, 0, 0)); // ds_read_b32 v3, v5
        code.push(vop2(0x1A, 6, inline_u32(1), 0)); // v_lshlrev_b32 v6, 1, v0
        code.extend(ds(0x1E, 0, 6, 2, 0, 128, 0)); // ds_write_b8 v6, v2 offset:128
        code.push(vop2(0x26, 7, inline_u32(31), 0)); // v_sub_nc_u32 v7, 31, v0
        code.push(vop2(0x1A, 7, inline_u32(1), 7)); // v_lshlrev_b32 v7, 1, v7
        code.extend(ds(0x3A, 7, 7, 0, 0, 129, 0)); // ds_read_u8 v7, v7 offset:129
        code.push(vop2(0x1B, 8, inline_u32(7), 0)); // v_and_b32 v8, 7, v0
        code.push(vop2(0x1A, 8, inline_u32(1), 8)); // v_lshlrev_b32 v8, 1, v8
        code.extend(ds(0x3B, 8, 8, 0, 0, 128, 0)); // ds_read_i16 v8, v8 offset:128
        code.extend(ds(0x0D, 0, 1, 2, 0, 160, 0)); // ds_write_b32 v1, v2 offset:160
        code.extend(ds(0x76, 10, 1, 0, 0, 156, 0)); // ds_read_b64 v[10:11], v1 offset:156
        code.push(vop1(OP_V_MOV_B32, 12, inline_u32(0)));
        code.extend(ds(0x36, 12, 12, 0, 0, 0, 0)); // ds_read_b32 v12, v12
        code.push(vop2(0x25, 3, vgpr(7), 3)); // v_add_nc_u32 v3, v7, v3
        code.push(vop2(0x1D, 3, vgpr(8), 3)); // v_xor_b32 v3, v8, v3
        code.push(vop2(0x25, 3, vgpr(10), 3));
        code.push(vop2(0x1D, 3, vgpr(11), 3));
        code.push(vop2(0x25, 3, vgpr(12), 3));
        let input: Vec<u32> = (1..=ONE_WAVE as u32)
            .map(|i| i.wrapping_mul(0x0101_7F35) ^ (i << 24))
            .collect();

        let mut lds = LdsModel::new(LDS as usize);
        let lanes = 0..ONE_WAVE as u32;
        for t in lanes.clone() {
            let bytes = input[t as usize].to_le_bytes();
            lds.write(4 * t, &bytes);
            lds.write(128 + 4 * t, &bytes);
        }
        let v3: Vec<u32> = lanes.clone().map(|t| lds.read(4 * (t ^ 1))).collect();
        for t in lanes.clone() {
            lds.write(128 + 2 * t, &[input[t as usize] as u8]);
        }
        let v7: Vec<u32> = lanes
            .clone()
            .map(|t| lds.field(129 + 2 * (31 - t), 0xFF))
            .collect();
        let v8: Vec<u32> = lanes
            .clone()
            .map(|t| lds.field(128 + 2 * (t & 7), 0xFFFF) as u16 as i16 as i32 as u32)
            .collect();
        for t in lanes.clone() {
            lds.write(160 + 4 * t, &input[t as usize].to_le_bytes());
        }
        let expected = lanes
            .map(|t| {
                let (v10, v11) = (lds.read(156 + 4 * t), lds.read(160 + 4 * t));
                let x = v3[t as usize].wrapping_add(v7[t as usize]) ^ v8[t as usize];
                (x.wrapping_add(v10) ^ v11).wrapping_add(lds.read(0))
            })
            .collect();
        IntProgram {
            name: "lds-exchange",
            lds_bytes: LDS,
            constants: Vec::new(),
            lanes: ONE_WAVE,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// The other LDS forms, with a 256-byte allocation. Each lane:
    /// - reads dword tid before any store (zero-initialized LDS);
    /// - stores the pair (input, input ^ 4 tid) at byte 8 tid with
    ///   `ds_write_b64`;
    /// - with EXEC holding only lanes 17 and up, stores the half-word 4 tid
    ///   at byte 8 tid + 2;
    /// - reads the half-word at 8 tid + 2 (`ds_read_u16`) and the sign-
    ///   extended byte at 8 tid + 7 (`ds_read_i8`);
    /// - reads two dwords at byte 0xFFFF_FFFC: the first is past the
    ///   allocation and the second wraps to dword 0.
    pub fn lds_forms(_wave: u32) -> IntProgram {
        const LDS: u32 = 256;
        const MINUS_4: u32 = 196;
        let mut code = prologue();
        code.extend(ds(0x36, 12, 1, 0, 0, 0, 0)); // ds_read_b32 v12, v1
        code.push(vop1(OP_V_MOV_B32, 4, vgpr(2)));
        code.push(vop2(0x1D, 5, vgpr(1), 2)); // v_xor_b32 v5, v1, v2
        code.push(vop2(0x1A, 6, inline_u32(3), 0)); // v_lshlrev_b32 v6, 3, v0
        code.extend(ds(0x4D, 0, 6, 4, 0, 0, 0)); // ds_write_b64 v6, v[4:5]
        code.push(vopc(0xC1, inline_u32(16), 0)); // v_cmp_lt_u32 vcc, 16, v0
        code.push(sop1(0x24, 10, VCC_LO)); // s_and_saveexec_b64 s[10:11], vcc
        code.extend(ds(0x1F, 0, 6, 1, 0, 2, 0)); // ds_write_b16 v6, v1 offset:2
        code.push(sop2(0x11, EXEC_LO, EXEC_LO, 10)); // s_or_b64 exec, exec, s[10:11]
        code.extend(ds(0x3C, 8, 6, 0, 0, 2, 0)); // ds_read_u16 v8, v6 offset:2
        code.extend(ds(0x39, 9, 6, 0, 0, 7, 0)); // ds_read_i8 v9, v6 offset:7
        code.push(vop1(OP_V_MOV_B32, 10, MINUS_4));
        code.extend(ds(0x76, 10, 10, 0, 0, 0, 0)); // ds_read_b64 v[10:11], v10
        code.push(vop2(0x25, 3, vgpr(12), 8)); // v_add_nc_u32 v3, v12, v8
        code.push(vop2(0x1D, 3, vgpr(9), 3)); // v_xor_b32 v3, v9, v3
        code.push(vop2(0x25, 3, vgpr(10), 3));
        code.push(vop2(0x1D, 3, vgpr(11), 3));
        let input: Vec<u32> = (1..=ONE_WAVE as u32)
            .map(|i| i.wrapping_mul(0x9E37_79B9))
            .collect();

        let mut lds = LdsModel::new(LDS as usize);
        let lanes = 0..ONE_WAVE as u32;
        let v12: Vec<u32> = lanes.clone().map(|t| lds.read(4 * t)).collect();
        for t in lanes.clone() {
            let x = input[t as usize];
            lds.write(8 * t, &x.to_le_bytes());
            lds.write(8 * t + 4, &(x ^ (4 * t)).to_le_bytes());
        }
        for t in lanes.clone().filter(|&t| t > 16) {
            lds.write(8 * t + 2, &(4 * t as u16).to_le_bytes());
        }
        let expected = lanes
            .map(|t| {
                let v8 = lds.field(8 * t + 2, 0xFFFF);
                let v9 = lds.field(8 * t + 7, 0xFF) as u8 as i8 as i32 as u32;
                let (v10, v11) = (lds.read(0xFFFF_FFFC), lds.read(0));
                (v12[t as usize].wrapping_add(v8) ^ v9).wrapping_add(v10) ^ v11
            })
            .collect();
        IntProgram {
            name: "lds-forms",
            lds_bytes: LDS,
            constants: Vec::new(),
            lanes: ONE_WAVE,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// Lanes of [`lds_across_waves`]: two waves at wave32.
    pub const GROUP_LANES: usize = 64;

    /// LDS between waves, for [`GROUP_LANES`] invocations and 256 bytes of
    /// LDS: each lane stores its input at dword tid; after `s_barrier` it
    /// reads dword 63 - tid, then, after a second barrier so that no wave
    /// overwrites a dword another has yet to read, stores that value at
    /// dword tid and, after a third, reads dword 63 - tid again (its own
    /// input). v3 = input[63 - tid] ^ (input[tid] + 1).
    pub fn lds_across_waves() -> IntProgram {
        const S_BARRIER: u32 = 0x0A;
        let mut code = prologue();
        code.extend(ds(0x0D, 0, 1, 2, 0, 0, 0)); // ds_write_b32 v1, v2
        code.push(sopp(S_BARRIER, 0));
        code.push(vop2(0x26, 5, inline_u32(63), 0)); // v_sub_nc_u32 v5, 63, v0
        code.push(vop2(0x1A, 5, inline_u32(2), 5)); // v_lshlrev_b32 v5, 2, v5
        code.extend(ds(0x36, 3, 5, 0, 0, 0, 0)); // ds_read_b32 v3, v5
        code.push(sopp(S_BARRIER, 0));
        code.extend(ds(0x0D, 0, 1, 3, 0, 0, 0)); // ds_write_b32 v1, v3
        code.push(sopp(S_BARRIER, 0));
        code.extend(ds(0x36, 4, 5, 0, 0, 0, 0)); // ds_read_b32 v4, v5
        code.push(vop2(0x25, 4, inline_u32(1), 4)); // v_add_nc_u32 v4, 1, v4
        code.push(vop2(0x1D, 3, vgpr(4), 3)); // v_xor_b32 v3, v4, v3
        let input: Vec<u32> = (0..GROUP_LANES as u32)
            .map(|i| i.wrapping_mul(0x9E37_79B9))
            .collect();
        let expected = (0..GROUP_LANES)
            .map(|t| input[GROUP_LANES - 1 - t] ^ input[t].wrapping_add(1))
            .collect();
        IntProgram {
            name: "lds-across-waves",
            lds_bytes: 256,
            constants: Vec::new(),
            lanes: GROUP_LANES,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// LDS atomics within one wave, with a 256-byte allocation. Every lane
    /// applies each returning atomic to the same dword, so each lane's
    /// result depends on the lanes before it:
    /// - dwords 0..=9: add, inc (limit 5), compare-swap (comparator tid, new
    ///   value tid + 1, so each lane succeeds only after the previous one),
    ///   signed max, mask-or (mask 0xF0F0F0F0), wrap (7, tid), dec (5),
    ///   reverse subtract, subtract and signed min, with the input x;
    /// - dword 10: swap in x, then unsigned min with 4 tid; dword 11:
    ///   unsigned max; dword 12: or x, xor 4 tid, and 0xF0F0F0F0;
    /// - an add at byte 256, past the allocation, returning 0;
    /// - `ds_append` twice and `ds_consume` on dword 13, and `ds_append` past
    ///   the allocation;
    /// - with EXEC holding the even lanes, an add on dword 14 and an append
    ///   on dword 15 (the odd lanes keep their registers);
    /// - reads dword tid % 16 after all of them;
    /// - adds x and swaps in tid at dword 56 + (x & 15), spreading lanes over
    ///   sixteen dwords, those from 64 past the allocation, and reads dword
    ///   56 + tid % 8.
    ///
    /// v3 folds the results in order, rotating left by 3 before each XOR.
    pub fn lds_atomics(_wave: u32) -> IntProgram {
        const LITERAL: u32 = 255;
        let mut code = prologue();
        code.push(vop1(OP_V_MOV_B32, 4, inline_u32(0)));
        code.push(vop1(OP_V_MOV_B32, 8, inline_u32(5)));
        code.push(vop2(0x25, 10, inline_u32(1), 0)); // v_add_nc_u32 v10, 1, v0
        code.extend([vop1(OP_V_MOV_B32, 13, LITERAL), 0xF0F0_F0F0]);
        code.push(vop1(OP_V_MOV_B32, 14, inline_u32(7)));
        code.extend([vop1(OP_V_MOV_B32, 15, LITERAL), 0x100]);
        code.extend([vop1(OP_V_MOV_B32, 41, LITERAL), 0x77]);
        code.extend([vop1(OP_V_MOV_B32, 42, LITERAL), 0x99]);
        // (opcode, vdst, addr, data0, data1, byte offset)
        let atomics = [
            (0x20, 20, 4, 2, 0, 0),     // ds_add_rtn_u32
            (0x23, 21, 4, 8, 0, 4),     // ds_inc_rtn_u32
            (0x30, 22, 4, 0, 10, 8),    // ds_cmpst_rtn_b32
            (0x26, 23, 4, 2, 0, 12),    // ds_max_rtn_i32
            (0x2C, 24, 4, 13, 2, 16),   // ds_mskor_rtn_b32
            (0x34, 25, 4, 14, 0, 20),   // ds_wrap_rtn_b32
            (0x24, 26, 4, 8, 0, 24),    // ds_dec_rtn_u32
            (0x22, 27, 4, 2, 0, 28),    // ds_rsub_rtn_u32
            (0x21, 28, 4, 2, 0, 32),    // ds_sub_rtn_u32
            (0x25, 29, 4, 2, 0, 36),    // ds_min_rtn_i32
            (0x2D, 30, 4, 2, 0, 40),    // ds_wrxchg_rtn_b32
            (0x27, 31, 4, 1, 0, 40),    // ds_min_rtn_u32
            (0x28, 32, 4, 2, 0, 44),    // ds_max_rtn_u32
            (0x2A, 33, 4, 2, 0, 48),    // ds_or_rtn_b32
            (0x2B, 34, 4, 1, 0, 48),    // ds_xor_rtn_b32
            (0x29, 35, 4, 13, 0, 48),   // ds_and_rtn_b32
            (0x20, 36, 15, 2, 0, 0),    // ds_add_rtn_u32 past the allocation
            (0x3E, 37, 0, 0, 0, 52),    // ds_append
            (0x3E, 38, 0, 0, 0, 52),    // ds_append
            (0x3D, 39, 0, 0, 0, 52),    // ds_consume
            (0x3E, 40, 0, 0, 0, 0x100), // ds_append past the allocation
        ];
        for (op, vdst, addr, d0, d1, offset) in atomics {
            code.extend(ds(op, vdst, addr, d0, d1, offset & 0xFF, offset >> 8));
        }
        code.push(sop1(0x03, 30, EXEC_LO)); // s_mov_b32 s30, exec_lo
        code.extend([sop1(0x03, EXEC_LO, LITERAL), 0x5555_5555]);
        code.extend(ds(0x20, 41, 4, 2, 0, 56, 0)); // ds_add_rtn_u32
        code.extend(ds(0x3E, 42, 0, 0, 0, 60, 0)); // ds_append
        code.push(sop1(0x03, EXEC_LO, 30)); // s_mov_b32 exec_lo, s30
        code.extend([vop2(0x1B, 44, LITERAL, 1), 0x3C]); // v_and_b32 v44, 0x3c, v1
        code.extend(ds(0x36, 43, 44, 0, 0, 0, 0)); // ds_read_b32 v43, v44
        // v48 = 224 + 4 (x & 15): dwords 56..=71, from 64 past the allocation.
        code.push(vop2(0x1B, 48, inline_u32(15), 2)); // v_and_b32 v48, 15, v2
        code.push(vop2(0x1A, 48, inline_u32(2), 48)); // v_lshlrev_b32 v48, 2, v48
        code.extend([vop2(0x25, 48, LITERAL, 48), 224]); // v_add_nc_u32 v48, 224, v48
        code.extend(ds(0x20, 45, 48, 2, 0, 0, 0)); // ds_add_rtn_u32 v45, v48, v2
        code.extend(ds(0x2D, 46, 48, 0, 0, 0, 0)); // ds_wrxchg_rtn_b32 v46, v48, v0
        code.push(vop2(0x1B, 49, inline_u32(28), 1)); // v_and_b32 v49, 28, v1
        code.extend([vop2(0x25, 49, LITERAL, 49), 224]); // v_add_nc_u32 v49, 224, v49
        code.extend(ds(0x36, 47, 49, 0, 0, 0, 0)); // ds_read_b32 v47, v49
        code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0)));
        for r in (20..=43).chain(45..=47) {
            // v_alignbit_b32 v3, v3, v3, 29; v_xor_b32 v3, v<r>, v3
            code.extend(vop3(0x14E, 3, vgpr(3), vgpr(3), inline_u32(29)));
            code.push(vop2(0x1D, 3, vgpr(r), 3));
        }
        let input: Vec<u32> = (0..ONE_WAVE as u32)
            .map(|i| i.wrapping_mul(0x9E37_79B9) ^ (i << 3))
            .collect();

        // Each atomic applied lane by lane, returning the old values.
        fn apply(
            words: &mut [u32],
            word: usize,
            lanes: impl Iterator<Item = usize>,
            f: impl Fn(u32, usize) -> u32,
        ) -> [Option<u32>; ONE_WAVE] {
            let mut olds = [None; ONE_WAVE];
            for t in lanes {
                olds[t] = Some(words[word]);
                words[word] = f(words[word], t);
            }
            olds
        }
        let mut words = [0u32; 64];
        let w = &mut words;
        let x = |t: usize| input[t];
        let t32 = |t: usize| t as u32;
        let all = || 0..ONE_WAVE;
        let mut results: Vec<[Option<u32>; ONE_WAVE]> = vec![
            apply(w, 0, all(), |o, t| o.wrapping_add(x(t))),
            apply(w, 1, all(), |o, _| if o >= 5 { 0 } else { o + 1 }),
            apply(w, 2, all(), |o, t| if o == t32(t) { t32(t) + 1 } else { o }),
            apply(w, 3, all(), |o, t| (o as i32).max(x(t) as i32) as u32),
            apply(w, 4, all(), |o, t| (o & !0xF0F0_F0F0) | x(t)),
            apply(w, 5, all(), |o, t| {
                if o >= 7 {
                    o - 7
                } else {
                    o.wrapping_add(t32(t))
                }
            }),
            apply(w, 6, all(), |o, _| if o == 0 || o > 5 { 5 } else { o - 1 }),
            apply(w, 7, all(), |o, t| x(t).wrapping_sub(o)),
            apply(w, 8, all(), |o, t| o.wrapping_sub(x(t))),
            apply(w, 9, all(), |o, t| (o as i32).min(x(t) as i32) as u32),
            apply(w, 10, all(), |_, t| x(t)),
            apply(w, 10, all(), |o, t| o.min(4 * t32(t))),
            apply(w, 11, all(), |o, t| o.max(x(t))),
            apply(w, 12, all(), |o, t| o | x(t)),
            apply(w, 12, all(), |o, t| o ^ (4 * t32(t))),
            apply(w, 12, all(), |o, _| o & 0xF0F0_F0F0),
        ];
        // Past the allocation, and the wave-wide counters of dword 13.
        results.push([Some(0); ONE_WAVE]);
        for (count, consume) in [(32, false), (32, false), (32, true)] {
            let old = w[13];
            w[13] = if consume { old - count } else { old + count };
            results.push([Some(old); ONE_WAVE]);
        }
        results.push([Some(0); ONE_WAVE]);
        let masked = apply(w, 14, all().step_by(2), |o, t| o.wrapping_add(x(t)));
        results.push(masked.map(|r| Some(r.unwrap_or(0x77))));
        let old = w[15];
        w[15] += 16;
        results.push(std::array::from_fn(|t| {
            Some(if t % 2 == 0 { old } else { 0x99 })
        }));
        results.push(std::array::from_fn(|t| Some(words[t % 16])));
        // Lanes spread over dwords 56..=71 by their input; past 63 they read 0.
        let spread = |t: usize| 56 + (input[t] & 15) as usize;
        for f in [|o: u32, x: u32, _| o.wrapping_add(x), |_, _, t: u32| t] {
            results.push(std::array::from_fn(|t| {
                let word = spread(t);
                Some(words.get_mut(word).map_or(0, |w| {
                    let old = *w;
                    *w = f(old, input[t], t as u32);
                    old
                }))
            }));
        }
        results.push(std::array::from_fn(|t| Some(words[56 + t % 8])));

        let expected = (0..ONE_WAVE)
            .map(|t| {
                results
                    .iter()
                    .fold(0u32, |acc, r| acc.rotate_left(3) ^ r[t].unwrap())
            })
            .collect();
        IntProgram {
            name: "lds-atomics",
            lds_bytes: 256,
            constants: Vec::new(),
            lanes: ONE_WAVE,
            code: finish(code, 3),
            input,
            expected,
        }
    }

    /// Every program, with its expectations for waves of `wave` lanes.
    pub fn all(wave: u32) -> Vec<IntProgram> {
        vec![
            if_else(wave),
            store_in_arms(wave),
            uniform_branch(wave),
            divergent_loop(wave),
            two_exit_loop(wave),
            nested_break(wave),
            lane_mask(wave),
            int_ops(wave),
            lds_exchange(wave),
            lds_forms(wave),
            lds_atomics(wave),
            scalar_loads(wave),
        ]
    }
}

/// Guest programs and input rows that reach the edges of the f32 / f16
/// special-value handling (shared by the interpreter and device tests of
/// the equivalent rewrites).
pub mod float_rows {
    /// A chain of dependent f32 operations (each result is a source of the
    /// next, so a flushed result meets the next instruction's input flush),
    /// with output modifiers, clamp, min/max/med3, selects, a class compare,
    /// an integer conversion and a partial EXEC; v8..v31 stored per lane at
    /// tid*128. Assembled with llvm-mc (gfx1013, wave32):
    /// v1 = tid*16, v3 = tid*128; buffer_load_dwordx4 v[4:7]; v8 = v4*v5;
    /// v9 = v8+v6; v10 = v9*v8; v11 = fma(v10,v5,v7); v12 = mad(v11,v4,v8);
    /// v13 = min(v12,v4); v14 = max(v13,v9); v15 = v14-v10; v16 = v15*v15;
    /// v17 = floor(v16); v18 = v17*v7; v19 = mul_legacy(v18,v6); v20 =
    /// exp(v19); v21 = rcp(v20); v22 = v21*v8 div:2; v23 = v22+v5 clamp;
    /// v24 = med3(v23,v11,v12); v25 = v24 < v8 ? v10 : v9; v26 = v25*-v4;
    /// v26 += v5*v6 (mac); v27 = sqrt(v26); v28 = |v27|*v7 mul:4; v29 =
    /// fract(v28); v30 = cvt_f32_i32(v4)*v29; v31 = class(v30, NaN) ? v30 :
    /// v28; lanes with v8 > v5: v12 *= v13, v13 = v12+v14, v14 = v13*v13;
    /// then v15 = v14*v12, v16 = v15+v13.
    pub const CHAIN_W32: [u32; 62] = [
        0x34020084, 0x34060087, 0xe0381000, 0x80000401, 0xbf8c3f70, 0x10100b04, 0x06120d08,
        0x10141109, 0xd54b000b, 0x041e0b0a, 0xd541000c, 0x0422090b, 0x1e1a090c, 0x201c130d,
        0x081e150e, 0x10201f0f, 0x7e224910, 0x10240f11, 0x0e260d12, 0x7e284b13, 0x7e2a5514,
        0xd5080016, 0x18021115, 0xd5038017, 0x00020b16, 0xd5570018, 0x04321717, 0x7c021118,
        0x02321509, 0xd508001a, 0x40020919, 0x3e340d05, 0x7e36671a, 0xd508011c, 0x10020f1b,
        0x7e3a411c, 0x7e3c0b04, 0x103c3b1e, 0xd488006a, 0x0001071e, 0x023e3d1c, 0x7c080b08,
        0xbe943c6a, 0x10181b0c, 0x061a1d0c, 0x101c1b0d, 0xbefe0314, 0x101e190e, 0x06201b0f,
        0xe0781000, 0x80010803, 0xe0781010, 0x80010c03, 0xe0781020, 0x80011003, 0xe0781030,
        0x80011403, 0xe0781040, 0x80011803, 0xe0781050, 0x80011c03, 0xbf810000,
    ];

    /// f32 inputs for the exactness checks: a third special values (zeros,
    /// denormals at both ends, the smallest normals, infinities, quiet and
    /// signaling NaNs of both signs and payloads, the largest finite value,
    /// powers of two around 2^±64 whose products land at the denormal edge),
    /// a third values with exponents near the denormal range (products and
    /// sums underflow or round to the smallest normal), a third random bits.
    pub fn special_rows(words: usize, seed: u64) -> Vec<u32> {
        const SPECIAL: [u32; 36] = [
            0,
            0x8000_0000,
            0x0000_0001,
            0x8000_0001,
            0x007F_FFFF,
            0x807F_FFFF,
            0x0080_0000,
            0x8080_0000,
            0x0080_0001,
            0x0040_0000,
            0x3F80_0000,
            0xBF80_0000,
            0x7F80_0000,
            0xFF80_0000,
            0x7FC0_0000,
            0xFFC0_0000,
            0x7F80_0001,
            0xFF80_0001,
            0x7FBF_FFFF,
            0x7FFF_FFFF,
            0xFFFF_FFFF,
            0x7FC1_2345,
            0x7F7F_FFFF,
            0xFF7F_FFFF,
            0x1F80_0000,
            0x2000_0000,
            0x2080_0000,
            0x5F80_0000,
            0xDF80_0000,
            0x3F00_0000,
            0x3F7F_FFFF,
            0x1FFF_FFFF,
            0x0000_7FFF,
            0x0012_3456,
            0x3380_0000,
            0x4B00_0000,
        ];
        let mut x = seed | 1;
        (0..words)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                match x % 3 {
                    0 => SPECIAL[(x >> 8) as usize % SPECIAL.len()],
                    1 => {
                        // Exponent 0..=0x50 or 0x2F..=0x7F: near the denormal
                        // range or near 2^-64 (products of two land near it).
                        let e = if x & 0x100 != 0 {
                            (x >> 9) % 0x51
                        } else {
                            0x2F + (x >> 9) % 0x51
                        } as u32;
                        ((x >> 32) as u32 & 0x8000_0000)
                            | (e << 23)
                            | ((x >> 20) as u32 & 0x7F_FFFF)
                    }
                    _ => (x >> 20) as u32,
                }
            })
            .collect()
    }

    /// v_fma_mix forms (v4/v5 f16 halves, v6/v7 f32; every op_sel_hi
    /// combination, op_sel, negate / abs, clamp, lo and hi destinations, and
    /// two v_fma_mix_f32): v[8:15] stored at tid*32. Assembled with llvm-mc
    /// (gfx1013): mixlo v8 = v4*v5+v6 [1,1,0]; mixhi v8 = v4*v5+v7 [1,1,0]
    /// clamp; mixlo v9 = v6*v7+v4 [0,0,1]; mixhi v9 = v4.hi*v5.hi+v6.hi
    /// [1,1,1]; mixlo v10 = v6*v7+v5 [0,0,0]; mixhi v10 = v4*v6+v7 [1,0,0];
    /// mixlo v11 = -v4*v5+|v6| [1,1,0]; mixhi v11 = v6*v4.hi+v7 [0,1,0]
    /// clamp; mix_f32 v12 = v4*v5+v6 [1,1,0]; mix_f32 v13 = v6*v7+v4 [0,0,1].
    pub const MIX_W32: [u32; 36] = [
        0x34020084, 0x34060085, 0xe0381000, 0x80000401, 0xbf8c3f70, 0x7e100280, 0x7e120280,
        0x7e140280, 0x7e160280, 0xcc210008, 0x1c1a0b04, 0xcc228008, 0x1c1e0b04, 0xcc214009,
        0x04120f06, 0xcc227809, 0x1c1a0b04, 0xcc21000a, 0x04160f06, 0xcc22000a, 0x0c1e0d04,
        0xcc21040b, 0x3c1a0b04, 0xcc22900b, 0x141e0906, 0xcc20000c, 0x1c1a0b04, 0xcc20400d,
        0x04120f06, 0x7e1c0280, 0x7e1e0280, 0xe0781000, 0x80010803, 0xe0781010, 0x80010c03,
        0xbf810000,
    ];

    /// The value of the f16 bits `h`.
    pub fn half_value(h: u32) -> f64 {
        let e = (h >> 10) & 0x1F;
        let m = (h & 0x3FF) as f64;
        let v = if e == 0 {
            m * 2f64.powi(-24)
        } else {
            (m + 1024.0) * 2f64.powi(e as i32 - 25)
        };
        if h & 0x8000 != 0 { -v } else { v }
    }

    /// Rows of four words for [`MIX_W32`] whose fma sums land on f16
    /// midpoints (where the f16 rounding of the f32 fma can differ from that
    /// of the exact sum) or a hair to either side: v4 = (h, a'), v5 = (1.0,
    /// b'), v6 = (midpoint above h) - h and v7 = (midpoint below h) - h, each
    /// exact or one f32 unit off, for f16 values h of either sign (denormal,
    /// normal, around 1.0 and 65504); every fourth row is special values.
    pub fn midpoint_rows(lanes: usize, seed: u64) -> Vec<u32> {
        let mut x = seed | 1;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut out = Vec::new();
        for lane in 0..lanes {
            if lane % 4 == 3 {
                out.extend(special_rows(4, next()));
                continue;
            }
            let r = next();
            let h = match r % 7 {
                0 => 0x3BFF,
                1 => 0x3C00,
                2 => 0x7BFF,
                3 => 1 + (r >> 8) as u32 % 0x3FF,
                4 => 0x0400 + (r >> 8) as u32 % 0x400,
                5 => 0x0400 * (1 + (r >> 8) as u32 % 0x1E),
                _ => 0x0400 + (r >> 8) as u32 % 0x7800,
            };
            let sign = if r & 0x80 != 0 { 0x8000 } else { 0 };
            let a = half_value(h | sign);
            let ulp = |h: u32| {
                if h < 0x400 {
                    2f64.powi(-24)
                } else {
                    2f64.powi(((h >> 10) as i32) - 25)
                }
            };
            let up = ulp(h) / 2.0;
            let down = if h == 0x400 || h & 0x3FF != 0 || h < 0x400 {
                ulp(h - 1) / 2.0
            } else {
                ulp(h) / 4.0
            };
            let s = if sign != 0 { -1.0 } else { 1.0 };
            let step = |c: f64, k: u64| -> u32 {
                let b = (c as f32).to_bits();
                match k % 3 {
                    1 => b + 1,
                    2 if b & 0x7FFF_FFFF != 0 => b - 1,
                    _ => b,
                }
            };
            let c = step(s * up, next());
            let c2 = step(-s * down, next());
            let a2 = (next() >> 24) as u32 & 0xFFFF;
            let b2 = (next() >> 24) as u32 & 0xFFFF;
            let _ = a;
            out.extend([h | sign | a2 << 16, 0x3C00 | b2 << 16, c, c2]);
        }
        out
    }
}

/// Single float instructions over pairs of edge-case f32 inputs, in the
/// [`IoTest`] layout with [`LANES`](float_programs::LANES) invocations: lane t
/// reads a = input[2t] into v2 and b = input[2t + 1] into v4, and stores v3.
/// Shared by the SPIR-V and device tests, which compare with the
/// interpreter. Added for Neonwake on 2026-12-02.
pub mod float_programs {
    use super::FloatMode;
    use super::asm::*;
    use super::int_programs::store;

    /// Input words: two per lane.
    pub const WORDS: usize = 2 * LANES;

    /// The LDS the programs use: a dword per lane.
    pub const LDS_BYTES: u32 = 4 * LANES as u32;

    /// Invocations: one per edge case, then one per pair of [`PAIRS`].
    pub const LANES: usize = EDGES.len() + PAIRS.len();

    /// Pairs (a, b) the edge pairing misses: ties between denormals and
    /// zeros of their sign or equal values, a quiet or signaling NaN with a
    /// number both ways round, two signaling NaNs, infinities with numbers
    /// and an invalid product,
    /// sums of normals that are denormal or zero, overflows and rounding
    /// ties of an addition.
    pub const PAIRS: [(u32, u32); 32] = [
        (0x0000_0001, 0x0000_0000),
        (0x0000_0000, 0x0000_0001),
        (0x8000_0001, 0x8000_0000),
        (0x8000_0000, 0x8000_0001),
        (0x0000_0001, 0x0000_0002),
        (0x0000_0002, 0x0000_0001),
        (0x8000_0002, 0x8000_0001),
        (0x8000_0001, 0x8000_0002),
        (0x0000_0001, 0x0000_0001),
        (0x3F80_0000, 0x3F80_0000),
        (0x7FA0_0000, 0x7FA0_0001),
        (0x7FA0_0001, 0x7FA0_0000),
        (0x3F80_0000, 0x7FA0_0000), // a number with a signaling NaN
        (0x7FA0_0000, 0xC020_0000), // a signaling NaN with a number
        (0xFF80_0000, 0x0000_0000), // an invalid product
        (0x7F80_0000, 0x3F80_0000), // infinities with numbers
        (0x0080_0001, 0x8080_0000), // sums to 2^-149
        (0x8080_0001, 0x0080_0000), // sums to -2^-149
        (0x8080_0000, 0x0080_0000), // sums to +0
        (0xFF7F_FFFF, 0xFF7F_FFFF), // overflows to -inf
        (0x7FC0_0000, 0x3F80_0000), // a NaN with a number
        (0x3F80_0001, 0xB380_0000), // a tie that rounds down to even
        (0x3F80_0003, 0x3380_0000), // a tie that rounds up to even
        (0x3F80_0000, 0x7FC0_0000), // a number with a NaN
        (0x3F80_0000, 0xFFC0_0000),
        (0xC2F6_E979, 0xFF80_0000),
        (0x8000_0000, 0x8000_0000),
        (0x8040_0000, 0x8000_0000),
        (0x007F_FFFF, 0x0000_0001),
        (0x0080_0000, 0x007F_FFFF),
        (0x8080_0000, 0x807F_FFFF),
        (0xBF80_0000, 0x8000_0001),
    ];

    /// Edge cases, in neighbouring pairs that meet each other in
    /// [`inputs`]: signed zeros, denormals (with a negation, and one that
    /// floors to -1), the smallest normals, halves and other rounding ties,
    /// integers that round to even as floats, values at and past the 32-bit
    /// integer limits, infinities and NaNs (quiet, signaling, with a payload,
    /// negative).
    pub const EDGES: [u32; 32] = [
        0x0000_0000, // +0
        0x8000_0000, // -0
        0x0000_0001, // smallest denormal
        0x8000_0001, // its negation
        0x007F_FFFF, // largest denormal
        0x8040_0000, // -denormal
        0x0080_0000, // smallest normal
        0x0100_0000, // 2^-125
        0x3F80_0000, // 1
        0xBF80_0000, // -1
        0x3F00_0000, // 0.5
        0xBF00_0000, // -0.5
        0x3FC0_0000, // 1.5
        0x4020_0000, // 2.5
        0xC020_0000, // -2.5
        0x3EAA_AAAB, // 1/3
        0x0100_0001, // as an integer, 2^24 + 1: a tie that rounds down
        0x0100_0003, // as an integer, 2^24 + 3: a tie that rounds up
        0x4EFF_FFFF, // largest below 2^31
        0x4F00_0000, // 2^31
        0xCF00_0000, // -2^31
        0xCF00_0001, // below -2^31
        0x4F7F_FFFF, // largest below 2^32
        0x4F80_0000, // 2^32
        0x7F7F_FFFF, // largest finite
        0xFF7F_FFFF, // most negative finite
        0x7F80_0000, // +inf
        0xFF80_0000, // -inf
        0x7FC0_0000, // quiet NaN
        0x7FA0_0000, // signaling NaN
        0x7FC0_1234, // NaN with a payload
        0xFFC0_0000, // negative NaN
    ];

    /// The inputs: lane t < 32 takes edge t as `a`, paired with its
    /// neighbour (so each pair meets both ways round); the other lanes take
    /// [`PAIRS`].
    pub fn inputs() -> Vec<u32> {
        (0..EDGES.len())
            .flat_map(|t| [EDGES[t], EDGES[t ^ 1]])
            .chain(PAIRS.iter().flat_map(|&(a, b)| [a, b]))
            .collect()
    }

    /// Boundary and deterministic random pairs for the portable arithmetic
    /// oracle. Every edge meets every other edge; every finite exponent meets
    /// nearby binades and rounding distances, with cancellation and low-bit
    /// variations. Random words cover the full binary32 encoding space.
    pub fn arithmetic_inputs() -> Vec<u32> {
        let mut pairs = Vec::new();
        // Multiply halfway cases (both parities), just above/below underflow
        // ties, a rounded-up smallest normal and overflow at the top binade.
        for pair in [
            [0x3F80_0001, 0x3FC0_0000],
            [0x3F80_0003, 0x3FC0_0000],
            [1, 0x3F00_0000],
            [3, 0x3F00_0000],
            [1, 0x3F00_0001],
            [1, 0x3EFF_FFFF],
            [0x0080_0000, 0x3F7F_FFFF],
            [0x0080_0001, 0x3F7F_FFFE],
            [0x7F7F_FFFF, 0x3F80_0001],
        ] {
            for sign in [0, 0x8000_0000] {
                pairs.extend([pair[0] ^ sign, pair[1]]);
                pairs.extend([pair[1], pair[0] ^ sign]);
            }
        }
        for a in EDGES {
            for b in EDGES {
                pairs.extend([a, b]);
            }
        }
        for exp in 0u32..255 {
            for fraction in [0, 1, 0x3F_FFFF, 0x7F_FFFE, 0x7F_FFFF] {
                let a = (exp << 23) | fraction;
                for distance in [0, 1, 2, 23, 24, 25, 26, 31, 32, 63, 64] {
                    let be = exp.saturating_sub(distance);
                    let b = (be << 23) | (fraction ^ 0x7F_FFFF);
                    pairs.extend([a, b, a, b ^ 0x8000_0000]);
                }
            }
        }
        let mut state = 0x6A09_E667u32;
        for _ in 0..32768 {
            // A fixed-seed xorshift, unrelated to the arithmetic under test.
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            pairs.push(state);
        }
        pairs
    }

    /// `v_fma_f32 v3, a, b, c` with each lane's three input words (a, b, c).
    pub fn fma_program() -> Vec<u32> {
        let mut code = vec![vop2(0x0B, 5, inline_u32(3), 0)]; // v_mul_u32_u24 v5, 3, v0
        for (reg, offset) in [(2, 0), (4, 4), (6, 8)] {
            code.extend(mubuf(
                OP_BUFFER_LOAD_DWORD,
                reg,
                5,
                0,
                inline_u32(0),
                offset,
                true,
                false,
                false,
            ));
        }
        code.extend(vop3(0x14B, 3, vgpr(2), vgpr(4), vgpr(6)));
        code.extend(store(3));
        code.push(S_ENDPGM);
        code
    }

    /// (a, b, c) triples for `fma_program`: every edge triple; products
    /// with the negated rounded product as addend, whose sum is the
    /// product's exact rounding error (the deepest cancellation); addends
    /// from far below to far above the product, of both signs; and
    /// fixed-seed full-bit random words.
    pub fn fma_inputs() -> Vec<u32> {
        let mut words = Vec::new();
        for a in EDGES {
            for b in EDGES {
                for c in EDGES {
                    words.extend([a, b, c]);
                }
            }
        }
        let mut state = 0xBB67_AE85u32;
        let mut next = move || {
            // A fixed-seed xorshift, unrelated to the arithmetic under test.
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for _ in 0..4096 {
            let (a, b) = (next(), next());
            let product = f32::from_bits(a) * f32::from_bits(b);
            words.extend([a, b, (-product).to_bits()]);
        }
        for _ in 0..512 {
            // Operands near 1, whose product sits in binade 0 or 1.
            let a = 0x3F80_0000 | (next() & 0x7F_FFFF);
            let b = 0x3F80_0000 | (next() & 0x7F_FFFF);
            let fraction = next() & 0x7F_FFFF;
            for exp in (0u32..255).step_by(3) {
                let c = (exp << 23) | fraction;
                words.extend([a, b, c, a, b, c ^ 0x8000_0000]);
            }
        }
        for _ in 0..16384 {
            words.extend([next(), next(), next()]);
        }
        words
    }

    /// The float modes each program runs in: the default (f32 denormals
    /// flushed by the translator, DX10 clamp), input denormals kept but
    /// results flushed, and denormals kept with IEEE mode. Arithmetic
    /// preserves denormals on integer bits in each case; explicit guest-mode
    /// operations decide whether to flush them.
    pub fn modes() -> [(&'static str, FloatMode); 3] {
        [
            ("default", FloatMode::default()),
            // f32 input denormals kept and result denormals flushed.
            (
                "mixed",
                FloatMode {
                    mode: 0xD0,
                    ..FloatMode::default()
                },
            ),
            (
                "ieee",
                FloatMode {
                    mode: 0xF0,
                    dx10_clamp: false,
                    ieee: true,
                    fp16_overflow: false,
                },
            ),
        ]
    }

    /// The mode of [`modes`] called `name`.
    pub fn mode(name: &str) -> FloatMode {
        modes()
            .into_iter()
            .find(|&(n, _)| n == name)
            .expect("a float mode name")
            .1
    }

    /// Loads a and b, runs `body`, stores v3 and ends.
    fn program(body: &[u32]) -> Vec<u32> {
        let mut code = vec![vop2(0x1A, 5, inline_u32(1), 0)]; // v_lshlrev_b32 v5, 1, v0
        for (reg, offset) in [(2, 0), (4, 4)] {
            code.extend(mubuf(
                OP_BUFFER_LOAD_DWORD,
                reg,
                5,
                0,
                inline_u32(0),
                offset,
                true,
                false,
                false,
            ));
        }
        code.extend(body);
        code.extend(store(3));
        code.push(S_ENDPGM);
        code
    }

    /// One program per instruction, named after it.
    pub fn all() -> Vec<(&'static str, Vec<u32>)> {
        let mut out = Vec::new();
        for (name, op) in [
            ("v_add_f32", 0x03),
            ("v_sub_f32", 0x04),
            ("v_mul_f32", 0x08),
            ("v_min_f32", 0x0F),
            ("v_max_f32", 0x10),
        ] {
            out.push((name, program(&[vop2(op, 3, vgpr(2), 4)])));
        }
        // VOP3 modifiers: -|a| + -b, and a * b clamped to [0, 1].
        out.push((
            "v_add_f32 neg abs",
            program(&[
                vop3_w0(0x103, 3, 1, 0, false),
                vop3_w1(vgpr(2), vgpr(4), 0, 0, 3),
            ]),
        ));
        out.push((
            "v_mul_f32 clamp",
            program(&[
                vop3_w0(0x108, 3, 0, 0, true),
                vop3_w1(vgpr(2), vgpr(4), 0, 0, 0),
            ]),
        ));
        for (name, op) in [
            ("v_cvt_f32_i32", 0x05),
            ("v_cvt_f32_u32", 0x06),
            ("v_cvt_u32_f32", 0x07),
            ("v_cvt_i32_f32", 0x08),
            ("v_trunc_f32", 0x21),
            ("v_ceil_f32", 0x22),
            ("v_rndne_f32", 0x23),
            ("v_floor_f32", 0x24),
        ] {
            out.push((name, program(&[vop1(op, 3, vgpr(2))])));
        }
        for (name, op) in [
            ("v_cmp_lt_f32", 0x01),
            ("v_cmp_eq_f32", 0x02),
            ("v_cmp_le_f32", 0x03),
            ("v_cmp_gt_f32", 0x04),
            ("v_cmp_lg_f32", 0x05),
            ("v_cmp_ge_f32", 0x06),
            ("v_cmp_o_f32", 0x07),
            ("v_cmp_u_f32", 0x08),
            ("v_cmp_nge_f32", 0x09),
            ("v_cmp_nlg_f32", 0x0A),
            ("v_cmp_ngt_f32", 0x0B),
            ("v_cmp_nle_f32", 0x0C),
            ("v_cmp_neq_f32", 0x0D),
            ("v_cmp_nlt_f32", 0x0E),
        ] {
            out.push((
                name,
                program(&[
                    vopc(op, vgpr(2), 4),
                    vop1(OP_V_MOV_B32, 6, inline_u32(1)),
                    vop2(0x01, 3, inline_u32(0), 6), // v_cndmask_b32 v3, 0, v6, vcc
                ]),
            ));
        }
        // LDS atomics: lane t's dword 4t holds b, the atomic applies a, and
        // v3 is the dword read back, XOR the returned old value rotated.
        for (name, atomic) in [
            ("ds_add_rtn_f32", ds(0x55, 8, 7, 2, 0, 0, 0)),
            ("ds_min_rtn_f32", ds(0x32, 8, 7, 2, 0, 0, 0)),
            ("ds_max_rtn_f32", ds(0x33, 8, 7, 2, 0, 0, 0)),
            // Comparator a, new value 0x12345678.
            ("ds_cmpst_rtn_f32", ds(0x31, 8, 7, 2, 9, 0, 0)),
        ] {
            let mut body = vec![
                vop2(0x1A, 7, inline_u32(2), 0), // v_lshlrev_b32 v7, 2, v0
                vop1(OP_V_MOV_B32, 9, 255),
                0x1234_5678,
            ];
            body.extend(ds(0x0D, 0, 7, 4, 0, 0, 0)); // ds_write_b32 v7, v4
            body.extend(atomic);
            body.extend(ds(0x36, 3, 7, 0, 0, 0, 0)); // ds_read_b32 v3, v7
            // v3 ^= the returned old value rotated by 16:
            // v_alignbit_b32 v8, v8, v8, 16; v_xor_b32 v3, v8, v3
            body.extend(vop3(0x14E, 8, vgpr(8), vgpr(8), inline_u32(16)));
            body.push(vop2(0x1D, 3, vgpr(8), 3));
            out.push((name, program(&body)));
        }
        out
    }
}

/// A guest vertex and pixel program pair drawing one triangle. The vertex
/// program picks each vertex's clip position and attribute 0 by its index;
/// the pixel program reads attribute 0's P0, P10 and P20 with
/// `v_interp_mov_f32`, interpolates channel x with the perspective and
/// channel y with the linear barycentrics through the fused
/// `v_interp_p1/p2_f32`, exports its first target again
/// with EXEC narrowed to the pixels whose perspective j is below
/// [`NARROW_J`], and sends a valid mask for pixels whose perspective i is
/// below [`KILL_I`] before completing the exports with EXEC clear.
pub mod graphics_programs {
    use super::asm::*;
    use super::{compile_code, compile_planned};
    use crate::interp::{ExportRecord, Machine};
    use crate::ssa::{Function, InterpParam, Stage, SystemValue};
    use crate::translate::{InputValue, TranslateOptions};

    pub const CODE_ADDRESS: u64 = 0x10_0000_0000;

    /// Clip-space positions, with different w so that the perspective and
    /// linear barycentrics differ.
    pub const POSITIONS: [[f32; 4]; 3] = [
        [-0.75, -0.8, 0.25, 1.0],
        [1.7, -1.0, 0.5, 2.0],
        [-0.45, 1.35, 0.6, 1.5],
    ];

    /// Attribute 0 of each vertex: values whose differences round, a
    /// denormal and a large magnitude.
    pub const PARAMS: [[f32; 4]; 3] = [
        [1.0, 0.1, 1.0e-38, -3.5],
        [1000.5, 0.2, 3.0e-38, 7.25],
        [-7.25, 0.3, -2.0e-38, 1.0e20],
    ];

    /// Pixels whose perspective i is not below this are killed.
    pub const KILL_I: f32 = 0.6;

    /// Pixels whose perspective j is below this export target 0 twice.
    pub const NARROW_J: f32 = 0.3;

    /// The color targets the pixel program exports: (x interpolated with the
    /// perspective barycentrics, y with the linear ones, P0.x, P20.x), or
    /// after the second export (P10.x, P10.y, P0.z, j); the four
    /// barycentrics (i, j, linear i, linear j); and (FragCoord x and y,
    /// P10.z, P20.w).
    pub const TARGETS: usize = 3;

    /// Moves `values[vertex]` into `dst` by the vertex index in v0, through
    /// v9.
    fn pick(dst: u32, values: [u32; 3]) -> Vec<u32> {
        pick_by(0, dst, values)
    }

    /// [`pick`] with the vertex index in v`index`.
    pub(crate) fn pick_by(index: u32, dst: u32, values: [u32; 3]) -> Vec<u32> {
        let mut code = Vec::new();
        for (vertex, value) in [(1, values[1]), (2, values[2])] {
            code.push(vopc(0xC2, inline_u32(vertex), vgpr(index))); // v_cmp_eq_u32 vcc
            code.extend([vop1(0x01, 9, LITERAL), value]); // v_mov_b32 v9
            let other = if vertex == 1 { LITERAL } else { vgpr(dst) };
            code.push(vop2(0x01, dst, other, 9)); // v_cndmask_b32
            if vertex == 1 {
                code.push(values[0]);
            }
        }
        code
    }

    /// The vertex program: v0 is the vertex index.
    pub fn vertex() -> Vec<u32> {
        let mut code = Vec::new();
        for c in 0..4 {
            code.extend(pick(1 + c as u32, POSITIONS.map(|p| p[c].to_bits())));
            code.extend(pick(5 + c as u32, PARAMS.map(|p| p[c].to_bits())));
        }
        code.extend(exp(12, 0xF, [1, 2, 3, 4], true, false)); // pos0
        code.extend(exp(32, 0xF, [5, 6, 7, 8], false, false)); // param0
        code.push(S_ENDPGM);
        code
    }

    /// The pixel program for a `wave`-lane wave: v0..v3 are the perspective
    /// and linear i and j, and v4, v5 the fragment coordinate's x and y.
    pub fn pixel(wave: u32) -> Vec<u32> {
        let mut code = Vec::new();
        // (destination, P0, P10, P20, channel, i, j) per interpolated value.
        for (dst, p0, p10, p20, chan, i, j) in [(9, 6, 7, 8, 0, 0, 1), (11, 12, 13, 14, 1, 2, 3)] {
            code.push(v_interp_mov(p0, 2, 0, chan));
            code.push(v_interp_mov(p10, 0, 0, chan));
            code.push(v_interp_mov(p20, 1, 0, chan));
            code.push(v_interp(0, dst, i, 0, chan)); // v_interp_p1_f32
            code.push(v_interp(1, dst, j, 0, chan)); // v_interp_p2_f32
        }
        // P0.z, P10.z and P20.w, which hold a denormal and a large value.
        code.push(v_interp_mov(15, 2, 0, 2));
        code.push(v_interp_mov(16, 0, 0, 2));
        code.push(v_interp_mov(17, 1, 0, 3));
        code.extend(exp(0, 0xF, [9, 11, 6, 8], false, false));
        code.extend(exp(1, 0xF, [0, 1, 2, 3], false, true)); // initial VM
        // s_mov_b32/b64 s0, exec; v_cmpx_gt_f32 exec, NARROW_J, v1; exp
        // mrt0; s_mov exec, s0.
        let mov = if wave == 32 { 0x03 } else { 0x04 };
        code.push(sop1(mov, 0, EXEC_LO));
        code.extend([vopc(0x14, LITERAL, 1), NARROW_J.to_bits()]);
        code.extend(exp(0, 0xF, [7, 13, 15, 1], false, false));
        code.push(sop1(mov, EXEC_LO, 0));
        // v_cmpx_gt_f32 exec, KILL_I, v0: keeps i < KILL_I.
        code.extend([vopc(0x14, LITERAL, 0), KILL_I.to_bits()]);
        code.extend(exp(2, 0xF, [4, 5, 16, 17], false, true)); // final VM
        // DONE completes the exports without changing the saved valid mask.
        code.push(sop1(mov, EXEC_LO, inline_u32(0)));
        code.extend(exp(9, 0, [0; 4], true, false));
        code.push(S_ENDPGM);
        code
    }

    /// A pixel lane's launch values: perspective i and j, linear i and j,
    /// and the fragment coordinate's x and y, as f32 bits.
    pub type PixelLaunch = [u32; 6];

    /// The vertex (`stage` Vertex) or pixel program's translation options.
    pub fn options(wave: u32, stage: Stage) -> TranslateOptions {
        let mut o = TranslateOptions::with_user_data(wave, stage, 0);
        o.vgprs = if stage == Stage::Vertex {
            vec![(0, InputValue::System(SystemValue::VertexIndex))]
        } else {
            (0..4u8)
                .map(|n| {
                    (
                        u16::from(n),
                        InputValue::System(SystemValue::Barycentric(n)),
                    )
                })
                .chain((0..2u8).map(|c| {
                    (
                        4 + u16::from(c),
                        InputValue::System(SystemValue::FragCoord(c)),
                    )
                }))
                .collect()
        };
        o.strict_mode_writes = true;
        o
    }

    /// The vertex (`stage` Vertex) or pixel program.
    pub fn code(wave: u32, stage: Stage) -> Vec<u32> {
        if stage == Stage::Vertex {
            vertex()
        } else {
            pixel(wave)
        }
    }

    /// Translates the vertex (`stage` Vertex) or pixel program.
    pub fn compile(wave: u32, stage: Stage) -> Result<Function, String> {
        compile_code(&code(wave, stage), CODE_ADDRESS, &options(wave, stage))
    }

    /// The vertex (`stage` Vertex) or pixel program's module.
    pub fn module(wave: u32, stage: Stage) -> Result<crate::spirv::Module, String> {
        let (function, plan) =
            compile_planned(&code(wave, stage), CODE_ADDRESS, &options(wave, stage))?;
        let emit = if stage == Stage::Vertex {
            crate::spirv::emit_vertex
        } else {
            crate::spirv::emit_pixel
        };
        emit(&function, &plan).map_err(|e| format!("{e:?}"))
    }

    /// What lane `lane` of a pixel run writes to each target: the last export
    /// to it with the lane's EXEC set, if any, and none at all unless its last
    /// valid-mask export had EXEC set.
    pub fn written(exports: &[ExportRecord], lane: usize) -> [Option<[u32; 4]>; TARGETS] {
        let alive = exports
            .iter()
            .rev()
            .find(|e| e.attr.valid_mask)
            .is_some_and(|e| e.lanes[lane].1);
        std::array::from_fn(|t| {
            exports
                .iter()
                .rev()
                .filter(|e| alive && usize::from(e.attr.target) == t)
                .find_map(|e| e.lanes[lane].1.then_some(e.lanes[lane].0))
        })
    }

    /// Runs the vertex program on vertices 0, 1 and 2, each a one-lane wave
    /// (`LaneWave`): its exports, one lane per vertex.
    pub fn run_vertex(f: &Function) -> Result<Vec<ExportRecord>, String> {
        super::vertex_waves::run_lanes(f, 3, |_| Vec::new())
    }

    /// Runs the pixel program on `lanes` (at most a wave), interpolating from
    /// the three vertices' attribute 0 words `params`: its exports.
    pub fn run_pixel(
        f: &Function,
        params: [[u32; 4]; 3],
        lanes: &[PixelLaunch],
    ) -> Result<Vec<ExportRecord>, String> {
        let mut m = Machine::new(f.wave_size, lanes.len() as u32);
        let values: [SystemValue; 6] = [
            SystemValue::Barycentric(0),
            SystemValue::Barycentric(1),
            SystemValue::Barycentric(2),
            SystemValue::Barycentric(3),
            SystemValue::FragCoord(0),
            SystemValue::FragCoord(1),
        ];
        for (k, value) in values.into_iter().enumerate() {
            m.system.insert(value, lanes.iter().map(|l| l[k]).collect());
        }
        m.interp = Some(Box::new(move |attr, chan, param, _lane| {
            let at = |v: usize| f32::from_bits(params[v][usize::from(chan)]);
            assert_eq!(attr, 0, "the program reads attribute 0 only");
            match param {
                InterpParam::P0 => at(0),
                InterpParam::P10 => at(1) - at(0),
                InterpParam::P20 => at(2) - at(0),
                _ => unreachable!("the program reads f32 parameters only"),
            }
        }));
        m.run(f).map_err(|e| format!("run: {e}"))?;
        Ok(m.exports)
    }
}

/// Authored pixel programs for Quad-wave (#8 WP4b, `docs/WAVE_LOWERING.md`):
/// each 2x2 quad is a guest wave whose lanes 0-3 are its pixels (lane
/// `(x & 1) + 2 * (y & 1)`) and whose other lanes are absent. Every value is
/// an integer function of the fragment coordinate, so a helper pixel's
/// inputs are known. Each program saves the live mask, enables the quad's
/// helpers with `s_wqm` as compilers do, computes in whole-quad mode and
/// exports target 0 under the live mask.
pub mod quad_waves {
    use super::asm::*;
    pub use super::graphics_programs::CODE_ADDRESS;
    use super::{compile_code, compile_planned};
    use crate::interp::{ExportRecord, Machine};
    use crate::ssa::{Function, Stage, SystemValue};
    use crate::translate::{InputValue, TranslateOptions};

    /// An authored quad program: its name, its code for a guest wave size,
    /// and the status bits a device run must report.
    pub struct QuadProgram {
        pub name: &'static str,
        pub code: fn(u32) -> Vec<u32>,
        pub status: u32,
        /// Quad lanes the program kills wherever they are covered (bit k:
        /// lane k): they compute in whole-quad mode but write nothing.
        pub killed: u32,
    }

    /// Every quad program.
    pub fn all() -> [QuadProgram; 12] {
        use crate::spirv::status::ABSENT_LANE;
        [
            QuadProgram {
                name: "derivatives",
                code: derivatives,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "ballots",
                code: ballots,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "branches",
                code: branches,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "waterfall",
                code: waterfall,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "spill",
                code: spill,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "lane-two",
                code: lane_two,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "absent-lane",
                code: absent_lane,
                status: ABSENT_LANE,
                killed: 0,
            },
            QuadProgram {
                name: "helper-absent",
                code: helper_absent,
                status: ABSENT_LANE,
                killed: 0,
            },
            QuadProgram {
                name: "wqm-export",
                code: wqm_export,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "lane-slots",
                code: lane_slots,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "spill-branch",
                code: spill_branch,
                status: 0,
                killed: 0,
            },
            QuadProgram {
                name: "kill-diagonal",
                code: kill_diagonal,
                status: 0,
                killed: 1 << 3,
            },
        ]
    }

    /// The scalar opcodes of a wave size's mask width.
    struct Mask {
        /// SOP1 s_mov.
        mov: u32,
        /// SOP1 s_wqm.
        wqm: u32,
        /// SOP1 s_and_saveexec.
        and_saveexec: u32,
        /// SOP1 s_bcnt1_i32.
        bcnt1: u32,
        /// SOP1 s_ff1_i32.
        ff1: u32,
        /// SOP1 s_quadmask.
        quadmask: u32,
        /// SOP2 s_and.
        and: u32,
        /// SOP2 s_xor.
        xor: u32,
    }

    fn mask(wave: u32) -> Mask {
        if wave == 32 {
            Mask {
                mov: 0x03,
                wqm: 0x09,
                and_saveexec: 0x3C,
                bcnt1: 0x0F,
                ff1: 0x13,
                quadmask: 0x2C,
                and: 0x0E,
                xor: 0x12,
            }
        } else {
            Mask {
                mov: 0x04,
                wqm: 0x0A,
                and_saveexec: 0x24,
                bcnt1: 0x10,
                ff1: 0x14,
                quadmask: 0x2D,
                and: 0x0F,
                xor: 0x13,
            }
        }
    }

    /// `quad_perm` DPP control: lane k reads lane `select[k]` of its quad.
    pub const fn quad_perm(select: [u32; 4]) -> u32 {
        select[0] | select[1] << 2 | select[2] << 4 | select[3] << 6
    }

    /// `v_mov_b32_dpp dst, src quad_perm:select` with full row and bank
    /// masks. With `bound_ctrl` a disabled source lane reads 0; without it
    /// the destination keeps its value.
    fn quad_mov(dst: u32, src: u32, select: [u32; 4], bound_ctrl: bool) -> [u32; 2] {
        [
            vop1(OP_V_MOV_B32, dst, 0xFA),
            dpp(src, quad_perm(select), 0xF, 0xF, bound_ctrl, false),
        ]
    }

    /// The live mask into s[10:11] (s10 in wave32), whole-quad mode, then
    /// v2 = x, v3 = y and v4 = the pixel's id `y << 16 | x` in every lane of
    /// the quad.
    fn prologue(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        vec![
            sop1(m.mov, 10, EXEC_LO),
            sop1(m.wqm, EXEC_LO, EXEC_LO),
            vop1(0x07, 2, vgpr(0)),           // v_cvt_u32_f32 v2, v0
            vop1(0x07, 3, vgpr(1)),           // v_cvt_u32_f32 v3, v1
            vop2(0x1A, 4, inline_u32(16), 3), // v_lshlrev_b32 v4, 16, v3
            vop2(0x1C, 4, vgpr(4), 2),        // v_or_b32 v4, v4, v2
        ]
    }

    /// Back to the live mask, export `sources` to target 0 with the valid
    /// mask and done, and end.
    fn epilogue(wave: u32, sources: [u32; 4]) -> Vec<u32> {
        let mut code = vec![sop1(mask(wave).mov, EXEC_LO, 10)];
        code.extend(exp(0, 0xF, sources, true, true));
        code.push(S_ENDPGM);
        code
    }

    /// v5 = bit 1 of x + y, and VCC = the lanes (under EXEC) where it is set.
    fn condition() -> Vec<u32> {
        vec![
            vop2(0x25, 5, vgpr(2), 3),       // v_add_nc_u32 v5, v2, v3
            vop2(0x1B, 5, inline_u32(2), 5), // v_and_b32 v5, 2, v5
            vopc(0xC5, inline_u32(0), 5),    // v_cmp_ne_u32 vcc, 0, v5
        ]
    }

    /// Derivative idioms in whole-quad mode: the horizontal and vertical
    /// neighbour's id (fine ddx/ddy operands) and the quad's top-left id
    /// (coarse); then, with only the live pixels, the diagonal
    /// neighbour's id, or 0x77 where that neighbour is a helper.
    pub fn derivatives(wave: u32) -> Vec<u32> {
        let mut code = prologue(wave);
        code.extend(quad_mov(5, 4, [1, 0, 3, 2], true));
        code.extend(quad_mov(6, 4, [2, 3, 0, 1], true));
        code.extend(quad_mov(7, 4, [0, 0, 0, 0], true));
        code.push(sop1(mask(wave).mov, EXEC_LO, 10));
        code.extend([vop1(OP_V_MOV_B32, 8, LITERAL), 0x77]);
        code.extend(quad_mov(8, 4, [3, 2, 1, 0], false));
        code.extend(epilogue(wave, [5, 6, 7, 8]));
        code
    }

    /// With only the live pixels: a `v_cmp` ballot, its `v_mbcnt` prefix,
    /// `s_bcnt1`, `s_ff1` and `s_quadmask` (bytes 0, 1 and 2 of one word),
    /// `v_readfirstlane` of the id (the first live pixel's) and `v_readlane`
    /// of lane 2's id, a helper's when that pixel is not covered.
    pub fn ballots(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let mut code = prologue(wave);
        code.push(sop1(m.mov, EXEC_LO, 10));
        code.extend(condition());
        code.push(sop1(m.bcnt1, 12, VCC_LO));
        code.push(sop1(m.ff1, 13, VCC_LO));
        code.push(sop1(m.quadmask, 14, VCC_LO));
        code.extend(vop3(0x365, 6, VCC_LO, inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v6, vcc_lo, 0
        if wave == 64 {
            code.extend(vop3(0x366, 6, VCC_HI, vgpr(6), 0)); // v_mbcnt_hi_u32_b32 v6, vcc_hi, v6
        }
        code.push(vop1(0x02, 16, vgpr(4))); // v_readfirstlane_b32 s16, v4
        code.extend(vop3(0x360, 17, vgpr(4), inline_u32(2), 0)); // v_readlane_b32 s17, v4, 2
        code.extend([sop2(0x0E, 13, 13, LITERAL), 0xFF]); // s_and_b32 s13, s13, 0xff
        code.push(sop2(0x1E, 13, 13, inline_u32(8))); // s_lshl_b32 s13, s13, 8
        code.push(sop2(0x1E, 14, 14, inline_u32(16))); // s_lshl_b32 s14, s14, 16
        code.push(sop2(0x00, 12, 12, 13)); // s_add_u32 s12, s12, s13
        code.push(sop2(0x00, 12, 12, 14)); // s_add_u32 s12, s12, s14
        code.push(vop1(OP_V_MOV_B32, 7, 12));
        code.push(vop1(OP_V_MOV_B32, 8, 16));
        code.push(vop1(OP_V_MOV_B32, 9, 17));
        code.extend(epilogue(wave, [6, 7, 8, 9]));
        code
    }

    /// Quad-divergent control flow with only the live pixels: an `if` on the
    /// ballot of [`condition`] (`s_and_saveexec`, `s_cbranch_execz`) holding
    /// a quad read and an EXEC count, then a loop whose trip count differs
    /// per pixel and per quad (`(x >> 1) + (y >> 1) + x`, modulo 4) that
    /// reads the vertical neighbour's counter and counts EXEC each turn.
    pub fn branches(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let mut code = prologue(wave);
        // v9 = the trip count, computed in whole-quad mode.
        code.push(vop2(0x16, 9, inline_u32(1), 2)); // v_lshrrev_b32 v9, 1, v2
        code.push(vop2(0x16, 10, inline_u32(1), 3)); // v_lshrrev_b32 v10, 1, v3
        code.push(vop2(0x25, 9, vgpr(9), 10)); // v_add_nc_u32 v9, v9, v10
        code.push(vop2(0x25, 9, vgpr(9), 2)); // v_add_nc_u32 v9, v9, v2
        code.push(vop2(0x1B, 9, inline_u32(3), 9)); // v_and_b32 v9, 3, v9
        code.push(sop1(m.mov, EXEC_LO, 10));
        code.extend(condition());
        code.push(vop1(OP_V_MOV_B32, 6, inline_u32(0)));
        code.push(sop1(m.and_saveexec, 20, VCC_LO));
        let mut then = Vec::new();
        then.extend(quad_mov(6, 4, [1, 0, 3, 2], true));
        then.push(sop1(m.bcnt1, 12, EXEC_LO));
        then.push(vop2(0x25, 6, 12, 6)); // v_add_nc_u32 v6, s12, v6
        code.push(branch(SOPP_CBRANCH_EXECZ, then.len() as i32));
        code.extend(then);
        code.push(sop1(m.mov, EXEC_LO, 20));
        code.push(vop1(OP_V_MOV_B32, 7, inline_u32(0)));
        code.push(vop1(OP_V_MOV_B32, 8, inline_u32(0)));
        code.push(sop1(m.mov, 22, EXEC_LO));
        let mut body = vec![
            vopc(0xC1, vgpr(7), 9),                // v_cmp_lt_u32 vcc, v7, v9
            sop2(m.and, EXEC_LO, EXEC_LO, VCC_LO), // s_and exec, exec, vcc
        ];
        let mut turn = vec![vop2(0x25, 7, inline_u32(1), 7)]; // v_add_nc_u32 v7, 1, v7
        turn.extend(quad_mov(10, 7, [2, 3, 0, 1], true));
        turn.push(vop2(0x25, 8, vgpr(8), 10)); // v_add_nc_u32 v8, v8, v10
        turn.push(sop1(m.bcnt1, 12, EXEC_LO));
        turn.push(vop2(0x25, 8, 12, 8)); // v_add_nc_u32 v8, s12, v8
        body.push(branch(SOPP_CBRANCH_EXECZ, turn.len() as i32 + 1));
        body.extend(turn);
        let back = -(body.len() as i32 + 1);
        body.push(branch(SOPP_BRANCH, back));
        code.extend(body);
        code.push(sop1(m.mov, EXEC_LO, 22));
        code.extend(epilogue(wave, [6, 7, 8, 9]));
        code
    }

    /// A waterfall loop with only the live pixels: each turn takes the first
    /// remaining pixel's key ((x + y) modulo 4) with `v_readfirstlane`,
    /// handles every pixel with that key, and clears them from EXEC until
    /// none is left. Each pixel gets `key + 16 * turn`; the last word is
    /// the number of turns.
    pub fn waterfall(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let mut code = prologue(wave);
        code.push(vop2(0x25, 5, vgpr(2), 3)); // v_add_nc_u32 v5, v2, v3
        code.push(vop2(0x1B, 5, inline_u32(3), 5)); // v_and_b32 v5, 3, v5
        code.push(sop1(m.mov, EXEC_LO, 10));
        code.push(vop1(OP_V_MOV_B32, 6, inline_u32(0)));
        code.push(s_mov_b32(24, inline_u32(0)));
        code.push(sop1(m.mov, 22, EXEC_LO));
        let body = vec![
            vop1(0x02, 20, vgpr(5)),           // v_readfirstlane_b32 s20, v5
            vopc(0xC2, 20, 5),                 // v_cmp_eq_u32 vcc, s20, v5
            sop1(m.and_saveexec, 26, VCC_LO),  // s_and_saveexec s[26], vcc
            sop2(0x1E, 25, 24, inline_u32(4)), // s_lshl_b32 s25, s24, 4
            sop2(0x00, 25, 25, 20),            // s_add_u32 s25, s25, s20
            vop1(OP_V_MOV_B32, 6, 25),         // v_mov_b32 v6, s25
            sop2(0x00, 24, 24, inline_u32(1)), // s_add_u32 s24, s24, 1
            sop2(m.xor, EXEC_LO, 26, EXEC_LO), // s_xor exec, s[26], exec
        ];
        let back = -(body.len() as i32 + 1);
        code.extend(body);
        code.push(branch(SOPP_CBRANCH_EXECNZ, back));
        code.push(sop1(m.mov, EXEC_LO, 22));
        code.push(vop1(OP_V_MOV_B32, 7, 24));
        code.extend(epilogue(wave, [6, 7, 5, 4]));
        code
    }

    /// The lane an SGPR spill uses: past the quad, as a compiler's spill
    /// lanes usually are.
    pub const fn spill_lane(wave: u32) -> u32 {
        if wave == 64 { 37 } else { 21 }
    }

    /// An SGPR spilled to a VGPR lane past the quad with `v_writelane` and
    /// reloaded with `v_readlane`: the first live pixel's id comes back.
    pub fn spill(wave: u32) -> Vec<u32> {
        let mut code = prologue(wave);
        code.push(sop1(mask(wave).mov, EXEC_LO, 10));
        code.push(vop1(0x02, 12, vgpr(4))); // v_readfirstlane_b32 s12, v4
        let lane = inline_u32(spill_lane(wave));
        code.extend(vop3(0x361, 40, 12, lane, 0)); // v_writelane_b32 v40, s12, lane
        code.push(s_mov_b32(12, inline_u32(0)));
        code.extend(vop3(0x360, 13, vgpr(40), lane, 0)); // v_readlane_b32 s13, v40, lane
        code.push(vop1(OP_V_MOV_B32, 6, 13));
        code.extend(epilogue(wave, [6, 4, 3, 2]));
        code
    }

    /// `v_readlane` of lane 2's id and of lane 3's (x + y), whatever EXEC.
    pub fn lane_two(wave: u32) -> Vec<u32> {
        let mut code = prologue(wave);
        code.push(vop2(0x25, 5, vgpr(2), 3)); // v_add_nc_u32 v5, v2, v3
        code.push(sop1(mask(wave).mov, EXEC_LO, 10));
        code.extend(vop3(0x360, 12, vgpr(4), inline_u32(2), 0)); // v_readlane_b32 s12, v4, 2
        code.extend(vop3(0x360, 13, vgpr(5), inline_u32(3), 0)); // v_readlane_b32 s13, v5, 3
        code.push(vop1(OP_V_MOV_B32, 6, 12));
        code.push(vop1(OP_V_MOV_B32, 7, 13));
        code.extend(epilogue(wave, [6, 7, 4, 5]));
        code
    }

    /// `v_readlane` of lane 5, which a quad's wave does not have: 0, and
    /// the device run reports [`crate::spirv::status::ABSENT_LANE`].
    pub fn absent_lane(wave: u32) -> Vec<u32> {
        let mut code = prologue(wave);
        code.push(sop1(mask(wave).mov, EXEC_LO, 10));
        code.extend(vop3(0x360, 12, vgpr(4), inline_u32(5), 0)); // v_readlane_b32 s12, v4, 5
        code.push(vop1(OP_V_MOV_B32, 6, 12));
        code.extend(epilogue(wave, [6, 4, 4, 4]));
        code
    }

    /// `ds_bpermute_b32` in whole-quad mode where each live pixel reads its
    /// own lane and each helper reads lane 5, which a quad's wave does not
    /// have: only helpers read an absent lane, so a device run that reports
    /// [`crate::spirv::status::ABSENT_LANE`] reports what a helper saw. A live
    /// pixel exports its id, its id read back, its address and its lane.
    pub fn helper_absent(wave: u32) -> Vec<u32> {
        let mut code = prologue(wave);
        code.extend(vop3(0x365, 8, inline_neg(1), inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v8, -1, 0
        if wave == 64 {
            code.extend(vop3(0x366, 8, inline_neg(1), vgpr(8), 0)); // v_mbcnt_hi_u32_b32 v8, -1, v8
        }
        code.push(vop2(0x1A, 7, inline_u32(2), 8)); // v_lshlrev_b32 v7, 2, v8
        code.push(vop1(OP_V_MOV_B32, 6, inline_u32(20)));
        code.extend(vop3(0x101, 6, vgpr(6), vgpr(7), 10)); // v_cndmask_b32 v6, v6, v7, s[10]
        code.extend(ds(0xB3, 9, 6, 4, 0, 0, 0)); // ds_bpermute_b32 v9, v6, v4
        code.extend(epilogue(wave, [9, 4, 6, 8]));
        code
    }

    /// Target 1 exported under the live mask, then the final target 0
    /// export with the valid mask and done still in whole-quad mode, so the
    /// helpers' EXEC bits are set at it. Helpers write nothing on the guest,
    /// so their unwritten target 1 is not an error.
    pub fn wqm_export(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let mut code = prologue(wave);
        code.push(sop1(m.mov, EXEC_LO, 10));
        code.extend(exp(1, 0xF, [3, 2, 4, 3], false, false));
        code.push(sop1(m.wqm, EXEC_LO, EXEC_LO));
        code.extend(exp(0, 0xF, [4, 2, 3, 4], true, true));
        code.push(S_ENDPGM);
        code
    }

    /// The M0 base of [`lane_slots`]' LDS keys.
    pub const SLOT_BASE: u32 = 0x40;

    /// `ds_write_addtid_b32 data` / `ds_read_addtid_b32 vdst` at M0 +
    /// `offset`: lane i's dword at M0 + offset + 4i.
    pub fn addtid(write: bool, reg: u32, offset: u32) -> Vec<u32> {
        let (lo, hi) = (offset & 0xFF, offset >> 8);
        if write {
            ds(0xB0, 0, 0, reg, 0, lo, hi)
        } else {
            ds(0xB1, reg, 0, 0, 0, lo, hi)
        }
    }

    /// VGPR offload to LDS (`addtid`), as compilers spill per-lane values:
    /// in whole-quad mode each lane stores its id at key `SLOT_BASE` and
    /// x + y one wave of dwords further; the live pixels then overwrite
    /// their first slot with id + 0x1000. After the registers are cleared,
    /// whole-quad mode reloads both and reads the horizontal neighbour's
    /// first slot and the vertical neighbour's second (derivative
    /// operands): a helper's slot holds what the helper stored.
    pub fn lane_slots(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let second = 4 * wave;
        let mut code = prologue(wave);
        code.push(sop1(m.mov, 12, EXEC_LO));
        code.extend([s_mov_b32(M0, LITERAL), SLOT_BASE]);
        code.extend(addtid(true, 4, 0));
        code.push(vop2(0x25, 5, vgpr(2), 3)); // v_add_nc_u32 v5, v2, v3
        code.extend(addtid(true, 5, second));
        code.push(sop1(m.mov, EXEC_LO, 10));
        code.extend([vop2(0x25, 6, LITERAL, 4), 0x1000]); // v_add_nc_u32 v6, 0x1000, v4
        code.extend(addtid(true, 6, 0));
        code.push(sop1(m.mov, EXEC_LO, 12));
        code.push(vop1(OP_V_MOV_B32, 5, inline_u32(0)));
        code.push(vop1(OP_V_MOV_B32, 6, inline_u32(0)));
        code.extend(addtid(false, 7, 0));
        code.extend(quad_mov(8, 7, [1, 0, 3, 2], true));
        code.extend(addtid(false, 9, second));
        code.extend(quad_mov(10, 9, [2, 3, 0, 1], true));
        code.extend(epilogue(wave, [7, 8, 9, 10]));
        code
    }

    /// [`spill`] with a quad-divergent `if` between the spill and its
    /// reload, which clobbers the scalar: the first live pixel's id comes
    /// back, and v6 is 0x99 where [`condition`] holds, else 0x11.
    pub fn spill_branch(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let mut code = prologue(wave);
        code.push(sop1(m.mov, EXEC_LO, 10));
        code.push(vop1(0x02, 12, vgpr(4))); // v_readfirstlane_b32 s12, v4
        let lane = inline_u32(spill_lane(wave));
        code.extend(vop3(0x361, 40, 12, lane, 0)); // v_writelane_b32 v40, s12, lane
        code.push(s_mov_b32(12, inline_u32(0)));
        code.push(vop1(OP_V_MOV_B32, 6, inline_u32(0x11)));
        code.extend(condition());
        code.push(sop1(m.and_saveexec, 20, VCC_LO));
        let then = [
            vop1(OP_V_MOV_B32, 6, LITERAL),
            0x99,
            s_mov_b32(13, inline_u32(0)),
        ];
        code.push(branch(SOPP_CBRANCH_EXECZ, then.len() as i32));
        code.extend(then);
        code.push(sop1(m.mov, EXEC_LO, 20));
        code.extend(vop3(0x360, 13, vgpr(40), lane, 0)); // v_readlane_b32 s13, v40, lane
        code.push(vop1(OP_V_MOV_B32, 7, 13));
        code.extend(epilogue(wave, [7, 6, 3, 2]));
        code
    }

    /// Kills the pixel at odd x and odd y (quad lane 3, the diagonal of lane
    /// 0) as compilers lower a discard: its bit is cleared from the live
    /// mask and whole-quad mode is re-entered from it, so it keeps running
    /// for its neighbours' derivatives. Then the horizontal, vertical and
    /// diagonal neighbours' ids and the live mask's count are exported
    /// under the live mask.
    pub fn kill_diagonal(wave: u32) -> Vec<u32> {
        let m = mask(wave);
        let andn2 = if wave == 64 { 0x15 } else { 0x14 };
        let mut code = prologue(wave);
        code.push(vop2(0x1B, 5, vgpr(2), 3)); // v_and_b32 v5, v2, v3
        code.push(vop2(0x1B, 5, inline_u32(1), 5)); // v_and_b32 v5, 1, v5
        code.push(vopc(0xC5, inline_u32(0), 5)); // v_cmp_ne_u32 vcc, 0, v5
        code.push(sop2(andn2, 10, 10, VCC_LO)); // s_andn2 s10, s10, vcc
        code.push(sop1(m.wqm, EXEC_LO, 10));
        code.extend(quad_mov(5, 4, [1, 0, 3, 2], true));
        code.extend(quad_mov(6, 4, [2, 3, 0, 1], true));
        code.extend(quad_mov(7, 4, [3, 2, 1, 0], true));
        code.push(sop1(m.bcnt1, 12, 10));
        code.push(vop1(OP_V_MOV_B32, 8, 12));
        code.extend(epilogue(wave, [5, 6, 7, 8]));
        code
    }

    /// Pixel options: v0 and v1 are the fragment coordinate's x and y, and
    /// EXEC starts with the pixels that are not helpers.
    pub fn options(wave: u32) -> TranslateOptions {
        let mut o = TranslateOptions::with_user_data(wave, Stage::Pixel, 0);
        o.vgprs = (0..2u8)
            .map(|c| (u16::from(c), InputValue::System(SystemValue::FragCoord(c))))
            .collect();
        o.strict_mode_writes = true;
        o
    }

    /// Translates `program` for `wave`.
    pub fn compile(program: &QuadProgram, wave: u32) -> Result<Function, String> {
        compile_code(&(program.code)(wave), CODE_ADDRESS, &options(wave))
    }

    /// `program`'s pixel module for `wave`.
    pub fn module(program: &QuadProgram, wave: u32) -> Result<crate::spirv::Module, String> {
        module_of(&(program.code)(wave), wave)
    }

    /// The pixel module of `code` for `wave`.
    pub fn module_of(code: &[u32], wave: u32) -> Result<crate::spirv::Module, String> {
        let (function, plan) = compile_planned(code, CODE_ADDRESS, &options(wave))?;
        crate::spirv::emit_pixel(&function, &plan).map_err(|e| format!("{e:?}"))
    }

    /// `body` between the quad prologue (v2 = x, v3 = y, v4 = the id, in
    /// whole-quad mode, the live mask in s10) and an export of v4.
    pub fn wrapped(wave: u32, body: &[u32]) -> Vec<u32> {
        let mut code = prologue(wave);
        code.extend_from_slice(body);
        code.extend(epilogue(wave, [4; 4]));
        code
    }

    /// The pixel of quad lane `lane` in the quad whose top-left pixel is
    /// `(x, y)`.
    pub const fn pixel(x: u32, y: u32, lane: u32) -> (u32, u32) {
        (x + (lane & 1), y + (lane >> 1))
    }

    /// Runs `f` on the quad whose top-left pixel is `(x, y)` (both even) as
    /// one guest wave of four lanes (lane `k` is [`pixel`]`(x, y, k)`), with
    /// lane `k` a helper where `helpers[k]`: what each lane writes to
    /// target 0, `None` for helpers and pixels that write nothing.
    pub fn run_quad(
        f: &Function,
        x: u32,
        y: u32,
        helpers: [bool; 4],
    ) -> Result<[Option<[u32; 4]>; 4], String> {
        let mut m = Machine::new(f.wave_size, 4);
        let at = |lane: u32| pixel(x, y, lane);
        let centre = |c: u32| (c as f32 + 0.5).to_bits();
        m.system.insert(
            SystemValue::FragCoord(0),
            (0..4).map(|k| centre(at(k).0)).collect(),
        );
        m.system.insert(
            SystemValue::FragCoord(1),
            (0..4).map(|k| centre(at(k).1)).collect(),
        );
        m.system.insert(
            SystemValue::HelperInvocation,
            helpers.iter().map(|&h| u32::from(h)).collect(),
        );
        m.run(f).map_err(|e| format!("run: {e}"))?;
        Ok(std::array::from_fn(|lane| {
            (!helpers[lane])
                .then(|| written(&m.exports, lane))
                .flatten()
        }))
    }

    /// What `lane` writes to target 0: its last export there with EXEC set,
    /// if its last valid-mask export had EXEC set.
    fn written(exports: &[ExportRecord], lane: usize) -> Option<[u32; 4]> {
        let alive = exports
            .iter()
            .rev()
            .find(|e| e.attr.valid_mask)
            .is_some_and(|e| e.lanes[lane].1);
        exports
            .iter()
            .rev()
            .filter(|e| alive && e.attr.target == 0)
            .find_map(|e| e.lanes[lane].1.then_some(e.lanes[lane].0))
    }
}

/// Authored vertex-side programs for Lane-wave (#8 WP4a, `docs/WAVE_LOWERING.md`):
/// each host vertex is a guest wave whose only lane is lane 0. They draw the
/// triangle of [`graphics_programs`] with its pixel program, so a correct
/// run gives that program pair's targets word for word.
pub mod vertex_waves {
    use super::asm::*;
    use super::graphics_programs::{CODE_ADDRESS, PARAMS, POSITIONS, pick_by};
    use super::{compile_code, compile_planned};
    use crate::interp::{ExportRecord, Machine};
    use crate::ssa::{Function, SystemValue};
    use crate::translate::{
        InputValue, PASSTHROUGH_MERGED_WAVE_INFO, PassthroughLaunch, TranslateOptions,
    };

    /// The passthrough program's launch: wave64 with the instance index.
    pub const LAUNCH: PassthroughLaunch = PassthroughLaunch {
        wave_size: 64,
        user_sgprs: 0,
        es_vgpr_comp_cnt: 3,
    };

    /// The launch primitive each vertex's v0 holds in the interpreter runs
    /// (vertices 0, 1 and 2 in `exp prim` format).
    pub const PRIMITIVE: u32 = 1 << 10 | 2 << 20;

    /// The passthrough prologue (the guest NGG contract of #88): the
    /// counts from `merged_wave_info` (s3) into M0, `GS_ALLOC_REQ`, EXEC
    /// set to the lanes below the primitive count with `s_lshr_b64`, the
    /// export of the launch primitive v0, and EXEC set to the lanes below the
    /// vertex count.
    pub fn prologue() -> Vec<u32> {
        let mut code = vec![
            sop2(0x27, VCC_HI, 3, LITERAL), // s_bfe_u32 vcc_hi, s3, 8 bits at 8: primitives
            0x0008_0008,
            sop2(0x0E, 0, 3, LITERAL), // s_and_b32 s0, s3, 0xff: vertices
            0xFF,
            sop2(0x1E, VCC_LO, VCC_HI, inline_u32(12)), // s_lshl_b32 vcc_lo, vcc_hi, 12
            sop2(0x10, M0, 0, VCC_LO),                  // s_or_b32 m0, s0, vcc_lo
            sopp(0x10, 9),                              // s_sendmsg GS_ALLOC_REQ
            sop2(0x03, VCC_LO, inline_u32(64), VCC_HI), // s_sub_i32 vcc_lo, 64, vcc_hi
            sop2(0x21, EXEC_LO, inline_neg(1), VCC_LO), // s_lshr_b64 exec, -1, vcc_lo
        ];
        code.extend(exp(20, 1, [0; 4], true, false)); // exp prim v0
        code.extend([
            sop2(0x03, VCC_LO, inline_u32(64), 0), // s_sub_i32 vcc_lo, 64, s0
            sop2(0x21, EXEC_LO, inline_neg(1), VCC_LO), // s_lshr_b64 exec, -1, vcc_lo
        ]);
        code
    }

    /// Wave probes into v18, which a one-lane wave makes 0 for every vertex
    /// (v5 is the vertex index, v8 the instance index):
    /// `s_bcnt1_i32_b64` of EXEC - 1; `v_mbcnt` over all lanes;
    /// `v_readfirstlane` of the vertex index xor the vertex index; the
    /// instance index; and, in a region where only vertex 1 is active
    /// (`v_cmpx`, `s_cbranch_execz`), the region's EXEC count - 1.
    pub fn probes() -> Vec<u32> {
        let mut code = vec![
            sop1(0x10, 4, EXEC_LO),            // s_bcnt1_i32_b64 s4, exec
            sop2(0x03, 4, 4, inline_u32(1)),   // s_sub_i32 s4, s4, 1
            vop1(0x01, 20, vgpr(5)),           // v_mov_b32 v20, v5
            vop1(0x02, 5, vgpr(20)),           // v_readfirstlane_b32 s5, v20
            vop2(0x1D, 21, 5, 5),              // v_xor_b32 v21, s5, v5
            vop1(0x01, 22, inline_u32(1)),     // v_mov_b32 v22, 1
            sop1(0x04, 6, EXEC_LO),            // s_mov_b64 s[6:7], exec
            vopc(0xD2, inline_u32(1), 5),      // v_cmpx_eq_u32 1, v5
            branch(0x08, 2),                   // s_cbranch_execz past the region
            sop1(0x10, 9, EXEC_LO),            // s_bcnt1_i32_b64 s9, exec
            vop1(0x01, 22, 9),                 // v_mov_b32 v22, s9
            sop1(0x04, EXEC_LO, 6),            // s_mov_b64 exec, s[6:7]
            vop2(0x25, 22, inline_neg(1), 22), // v_add_nc_u32 v22, -1, v22
        ];
        code.extend(vop3(0x365, 19, inline_neg(1), inline_u32(0), 0)); // v_mbcnt_lo_u32_b32 v19, -1, 0
        code.extend(vop3(0x366, 19, inline_neg(1), vgpr(19), 0)); // v_mbcnt_hi_u32_b32 v19, -1, v19
        code.extend([
            vop2(0x1C, 18, 4, 19),        // v_or_b32 v18, s4, v19
            vop2(0x1C, 18, vgpr(21), 18), // v_or_b32 v18, v21, v18
            vop2(0x1C, 18, vgpr(8), 18),  // v_or_b32 v18, v8, v18
            vop2(0x1C, 18, vgpr(22), 18), // v_or_b32 v18, v22, v18
        ]);
        code
    }

    /// The triangle's position into v10..v13 and attribute 0 into v14..v17
    /// by the vertex index in v`index`, attribute 0's x and y raised by v18,
    /// and the exports.
    fn triangle(index: u32) -> Vec<u32> {
        let mut code = Vec::new();
        for c in 0..4 {
            code.extend(pick_by(
                index,
                10 + c as u32,
                POSITIONS.map(|p| p[c].to_bits()),
            ));
            code.extend(pick_by(
                index,
                14 + c as u32,
                PARAMS.map(|p| p[c].to_bits()),
            ));
        }
        code.push(vop2(0x25, 14, vgpr(18), 14)); // v_add_nc_u32 v14, v18, v14
        code.push(vop2(0x25, 15, vgpr(18), 15)); // v_add_nc_u32 v15, v18, v15
        code.extend(exp(12, 0xF, [10, 11, 12, 13], true, false)); // pos0
        code.extend(exp(32, 0xF, [14, 15, 16, 17], false, false)); // param0
        code.push(S_ENDPGM);
        code
    }

    /// A passthrough NGG program in the guest's shape: [`prologue`],
    /// [`probes`], and the triangle by the vertex index in v5.
    pub fn passthrough() -> Vec<u32> {
        let mut code = prologue();
        code.extend(probes());
        code.extend(triangle(5));
        code
    }

    /// A hardware vertex program (v0 the vertex index) that reads lane 5 of
    /// its vertex index (`v_readlane_b32`) into v18: lane 5 does not exist,
    /// so the read gives 0 and the device sets `ABSENT_LANE`.
    pub fn absent_lane() -> Vec<u32> {
        read_lane(5)
    }

    /// [`absent_lane`] reading `lane` (at most 64). The lane is masked to
    /// the wave size, as on the guest, so lane 64 is lane 0: the vertex's
    /// own index.
    pub fn read_lane(lane: u32) -> Vec<u32> {
        let mut code = vop3(0x360, 4, vgpr(0), inline_u32(lane), 0); // v_readlane_b32 s4, v0, lane
        code.push(vop1(0x01, 18, 4)); // v_mov_b32 v18, s4
        code.extend(triangle(0));
        code
    }

    /// [`probes`] and the triangle in a hardware vertex program (v5 the
    /// vertex index, v8 the instance index; [`probe_options`]).
    pub fn lane_probes() -> Vec<u32> {
        let mut code = probes();
        code.extend(triangle(5));
        code
    }

    /// Options for [`lane_probes`]. Without optimisation the function keeps
    /// its lane operations, so the emitter lowers them itself.
    pub fn probe_options(wave: u32, optimize: bool) -> TranslateOptions {
        let mut options = vertex_options(wave);
        options.vgprs = vec![
            (5, InputValue::System(SystemValue::VertexIndex)),
            (8, InputValue::System(SystemValue::InstanceIndex)),
        ];
        options.optimize = optimize;
        options
    }

    /// The passthrough program's options ([`TranslateOptions::ngg_passthrough`]).
    pub fn passthrough_options() -> TranslateOptions {
        let mut options = TranslateOptions::ngg_passthrough(LAUNCH).expect("63 user SGPRs at most");
        options.strict_mode_writes = true;
        options
    }

    /// Options for a hardware vertex program: v0 the vertex index.
    pub fn vertex_options(wave: u32) -> TranslateOptions {
        let mut options = TranslateOptions::with_user_data(wave, crate::ssa::Stage::Vertex, 0);
        options.vgprs = vec![(0, InputValue::System(SystemValue::VertexIndex))];
        options.strict_mode_writes = true;
        options
    }

    pub fn compile(code: &[u32], options: &TranslateOptions) -> Result<Function, String> {
        compile_code(code, CODE_ADDRESS, options)
    }

    pub fn module(
        code: &[u32],
        options: &TranslateOptions,
    ) -> Result<crate::spirv::Module, String> {
        let (function, plan) = compile_planned(code, CODE_ADDRESS, options)?;
        crate::spirv::emit_vertex(&function, &plan).map_err(|e| format!("{e:?}"))
    }

    /// Runs `f` on vertices `0..vertices`, each a one-lane wave
    /// (`Machine::new(wave, 1)`) with vertex index v, instance index 0, the
    /// launch primitive [`PRIMITIVE`] and the extra system values
    /// `system(v)`: the exports, one lane per vertex. Every vertex must make
    /// the same sequence of exports.
    pub fn run_lanes(
        f: &Function,
        vertices: u32,
        system: impl Fn(u32) -> Vec<(SystemValue, u32)>,
    ) -> Result<Vec<ExportRecord>, String> {
        let mut merged: Vec<ExportRecord> = Vec::new();
        for v in 0..vertices {
            let mut m = Machine::new(f.wave_size, 1);
            m.system.insert(SystemValue::VertexIndex, vec![v]);
            m.system.insert(SystemValue::InstanceIndex, vec![0]);
            m.system.insert(SystemValue::NggPrimitive, vec![PRIMITIVE]);
            for (value, x) in system(v) {
                m.system.insert(value, vec![x]);
            }
            m.run(f).map_err(|e| format!("vertex {v}: {e}"))?;
            if v == 0 {
                merged = m.exports;
                continue;
            }
            if m.exports.len() != merged.len()
                || m.exports.iter().zip(&merged).any(|(a, b)| a.attr != b.attr)
            {
                return Err(format!("vertex {v} exports differently"));
            }
            for (record, lane) in merged.iter_mut().zip(m.exports) {
                record.lanes.extend(lane.lanes);
            }
        }
        Ok(merged)
    }

    /// The passthrough program as one wave of `vertices` lanes, as the guest
    /// would pack them with one primitive: s3 counts all of them. Translated
    /// without optimisation, since a vertex function's optimised form is a
    /// one-lane wave's. Its position and attribute 0 match the one-lane runs
    /// except for the probes, which depend on the packing.
    pub fn run_packed(vertices: u32) -> Result<Vec<ExportRecord>, String> {
        run_counts(vertices, 1)
    }

    /// [`run_packed`] with `primitives` primitives in s3 as well.
    pub fn run_counts(vertices: u32, primitives: u32) -> Result<Vec<ExportRecord>, String> {
        let mut options = passthrough_options();
        options.optimize = false;
        let merged = PASSTHROUGH_MERGED_WAVE_INFO & !0xFFFF | vertices | primitives << 8;
        options.sgprs[3] = (3, InputValue::Const(merged));
        let f = compile(&passthrough(), &options)?;
        let mut m = Machine::new(f.wave_size, vertices);
        m.system
            .insert(SystemValue::VertexIndex, (0..vertices).collect());
        m.system
            .insert(SystemValue::InstanceIndex, vec![0; vertices as usize]);
        m.system.insert(
            SystemValue::NggPrimitive,
            vec![PRIMITIVE; vertices as usize],
        );
        m.run(&f).map_err(|e| format!("run: {e}"))?;
        Ok(m.exports)
    }
}

/// Authored NGG primitive-shader fixtures for the mesh lowering (#88).
pub mod ngg;
