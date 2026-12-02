// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Scalar subroutine calls: S_CALL_B64 and S_SWAPPC_B64 with a link
//! register, each paired with the S_SETPC_B64 that returns through the
//! link.
//!
//! A call region is `[target, return]` in program order. The call transfers
//! to the target; the return transfers to the instruction after the call.
//! Calls are accepted only when that model is exact:
//! - the link is an aligned ordinary SGPR pair (s0..s105);
//! - the target is static (S_CALL_B64's offset, or an S_SWAPPC_B64 whose
//!   address is built from S_GETPC_B64 plus constants) and is an
//!   instruction of the program;
//! - exactly one S_SETPC_B64 returns through the link (with one link shared
//!   by several calls: the first one at or after each call's target);
//! - nothing else in the region touches the link, and no instruction
//!   outside the regions reads a link while it holds a return address;
//! - regions nest or are disjoint, a call never runs inside its own region,
//!   and control enters a region only through its call and leaves it only
//!   through its return.

use super::graph::direct_setpc_target;
use crate::ir::branch;
use crate::ir_types::*;
use crate::opcode::Opcode;
use std::collections::HashMap;
use std::fmt;

/// One call and its return (instruction indices).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarCall {
    pub call: usize,
    pub target: usize,
    pub ret: usize,
    pub link: u32,
}

/// Why a call is not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallError {
    pub pc: u32,
    pub reason: String,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "scalar call at {:#x}: {}", self.pc, self.reason)
    }
}

/// S_CALL_B64, or S_SWAPPC_B64 writing a link register (S_SWAPPC_B64 with
/// a NULL destination is a plain computed jump).
pub fn is_call(i: &Instruction) -> bool {
    match i.opcode {
        Opcode::SCallB64 => true,
        Opcode::SSwappcB64 => !branch::is_computed_jump(i),
        _ => false,
    }
}

/// Pc an S_CALL_B64 transfers to: the next pc plus simm16 dwords.
pub fn call_offset_target(i: &Instruction) -> Option<u32> {
    if i.opcode != Opcode::SCallB64 || i.words.is_empty() {
        return None;
    }
    let offset = (i.words[0] & 0xFFFF) as u16 as i16 as i64;
    u32::try_from(i.next_pc() as i64 + offset * 4).ok()
}

fn link_of(i: &Instruction) -> Option<u32> {
    i.destinations
        .first()
        .filter(|d| d.kind == OperandKind::ScalarRegister)
        .map(|d| d.value)
}

/// The register an S_SETPC_B64 jumps through.
fn return_link(i: &Instruction) -> Option<u32> {
    if i.opcode != Opcode::SSetpcB64 {
        return None;
    }
    i.sources
        .first()
        .filter(|s| s.kind == OperandKind::ScalarRegister)
        .map(|s| s.value)
}

/// S_SETPC_B64 through `link`.
fn returns_through(i: &Instruction, link: u32) -> bool {
    return_link(i) == Some(link)
}

/// Dwords a scalar register operand of `i` covers.
fn operand_width(i: &Instruction, wave64: bool) -> u32 {
    let name = i.opcode.name();
    if name.contains("64") {
        return 2;
    }
    if wave64
        && matches!(
            i.encoding,
            Encoding::Vop2 | Encoding::Vop3 | Encoding::Vopc | Encoding::Vop3p
        )
    {
        return 2;
    }
    1
}

/// Dwords source `index` of `i` covers when it is a scalar register. A
/// vector instruction broadcasts a scalar source as one dword to every
/// lane; only a lane mask (the selector of V_CNDMASK_B32, the carry-in of
/// an add or subtract with carry: source 2 of the VOP3 form) and the
/// operands of 64-bit operations span a register pair.
fn source_width(i: &Instruction, index: usize, wave64: bool) -> u32 {
    if !matches!(
        i.encoding,
        Encoding::Vop1 | Encoding::Vop2 | Encoding::Vop3 | Encoding::Vopc | Encoding::Vop3p
    ) {
        return operand_width(i, wave64);
    }
    if i.opcode.name().contains("64") {
        return 2;
    }
    let mask = index == 2
        && matches!(
            i.opcode,
            Opcode::VCndmaskB32
                | Opcode::VAddcU32
                | Opcode::VSubbU32
                | Opcode::VSubbrevU32
                | Opcode::VAddCoCiU32
                | Opcode::VSubCoCiU32
                | Opcode::VSubrevCoCiU32
        );
    if mask && wave64 { 2 } else { 1 }
}

/// Scalar load destination width (dwords).
fn load_width(i: &Instruction) -> u32 {
    let name = i.opcode.name();
    for (suffix, n) in [("x16", 16), ("x8", 8), ("x4", 4), ("x3", 3), ("x2", 2)] {
        if name.to_ascii_lowercase().ends_with(suffix) {
            return n;
        }
    }
    1
}

fn overlaps(first: u32, count: u32, reg: u32) -> bool {
    reg >= first && reg - first < count
}

/// `i` writes SGPR `reg`.
pub(crate) fn writes(i: &Instruction, reg: u32, wave64: bool) -> bool {
    if is_call(i) || i.opcode == Opcode::SGetpcB64 {
        return link_of(i).is_some_and(|l| overlaps(l, 2, reg));
    }
    if i.opcode.is_computed_jump() {
        return false;
    }
    // A relative write can reach any register from its base on.
    if matches!(
        i.opcode,
        Opcode::SMovreldB32 | Opcode::SMovreldB64 | Opcode::SMovrelsd2B32
    ) {
        return i
            .destinations
            .first()
            .is_some_and(|d| d.kind == OperandKind::ScalarRegister && reg >= d.value);
    }
    let width = match i.encoding {
        // Scalar memory destinations list every register written.
        Encoding::Smem | Encoding::Smrd if i.destinations.len() > 1 => 1,
        Encoding::Smem | Encoding::Smrd => match (&i.control, i.opcode) {
            (_, Opcode::SMemtime | Opcode::SMemrealtime) => 2,
            (Some(Control::ScalarMemory(m)), _) if m.destination_count > 0 => m.destination_count,
            _ => load_width(i),
        },
        Encoding::Vop1 | Encoding::Vop2 | Encoding::Vop3 | Encoding::Vop3p | Encoding::Vopc => {
            if matches!(i.opcode, Opcode::VReadlaneB32 | Opcode::VReadfirstlaneB32) {
                1
            } else {
                operand_width(i, wave64)
            }
        }
        _ => operand_width(i, wave64),
    };
    i.destinations
        .iter()
        .any(|d| d.kind == OperandKind::ScalarRegister && overlaps(d.value, width, reg))
        || i.control
            .as_ref()
            .and_then(Control::scalar_destination)
            .is_some_and(|d| overlaps(d, width, reg))
}

/// `i` writes all of SGPR `reg` without reading it.
fn overwrites(i: &Instruction, reg: u32, wave64: bool) -> bool {
    match i.opcode {
        Opcode::SCmovB32
        | Opcode::SCmovB64
        | Opcode::SBitset0B32
        | Opcode::SBitset0B64
        | Opcode::SBitset1B32
        | Opcode::SBitset1B64
        | Opcode::SMovreldB32
        | Opcode::SMovreldB64 => false,
        _ if i.encoding == Encoding::Sopk => i.opcode == Opcode::SMovkI32 && writes(i, reg, wave64),
        _ => writes(i, reg, wave64),
    }
}

/// `i` reads SGPR `reg`.
fn reads(i: &Instruction, reg: u32, wave64: bool) -> bool {
    // A relative read can reach any register.
    if matches!(
        i.opcode,
        Opcode::SMovrelsB32 | Opcode::SMovrelsB64 | Opcode::SMovrelsd2B32
    ) {
        return true;
    }
    let width = operand_width(i, wave64);
    let jump = if i.opcode.is_computed_jump() { 2 } else { 1 };
    if i.sources.iter().enumerate().any(|(k, s)| {
        s.kind == OperandKind::ScalarRegister
            && overlaps(s.value, source_width(i, k, wave64).max(jump), reg)
    }) {
        return true;
    }
    // Instructions that read the register they name as destination.
    let reads_destination = (i.encoding == Encoding::Sopk && i.opcode != Opcode::SMovkI32)
        || matches!(
            i.opcode,
            Opcode::SCmovB32
                | Opcode::SCmovB64
                | Opcode::SBitset0B32
                | Opcode::SBitset0B64
                | Opcode::SBitset1B32
                | Opcode::SBitset1B64
        );
    if reads_destination
        && !is_call(i)
        && i.destinations
            .iter()
            .any(|d| d.kind == OperandKind::ScalarRegister && overlaps(d.value, width, reg))
    {
        return true;
    }
    match &i.control {
        Some(Control::ScalarMemory(m)) => {
            let base = i
                .sources
                .first()
                .filter(|s| s.kind == OperandKind::ScalarRegister)
                .map(|s| s.value);
            let base_width = if i.opcode.name().starts_with("SBuffer") {
                4
            } else {
                2
            };
            base.is_some_and(|b| overlaps(b, base_width, reg))
                || m.dynamic_offset_register == Some(reg)
        }
        Some(Control::Image(image)) => {
            overlaps(image.scalar_resource, 8, reg) || overlaps(image.scalar_sampler, 4, reg)
        }
        Some(Control::BufferMemory(buffer)) => overlaps(buffer.scalar_resource, 4, reg),
        Some(Control::GlobalMemory(global)) => {
            global.scalar_address < 255 && overlaps(global.scalar_address, 2, reg)
        }
        _ => false,
    }
}

fn touches(i: &Instruction, link: u32, wave64: bool) -> bool {
    (0..2).any(|k| writes(i, link + k, wave64) || reads(i, link + k, wave64))
}

/// Instruction indices a computed or direct transfer at `index` goes to
/// (`None`: an unresolvable jump).
fn transfer_targets(
    p: &Program,
    index: usize,
    calls: &[ScalarCall],
    at: &At,
    index_of: &HashMap<u32, usize>,
    offset_index: &HashMap<u64, usize>,
) -> Option<Vec<usize>> {
    let i = &p.instructions[index];
    let n = p.instructions.len();
    let next = index + 1;
    let mut out = Vec::new();
    if i.opcode.is_program_end() {
        return Some(out);
    }
    if let Some(call) = calls.get(at.call[index]) {
        out.push(call.target);
    } else if let Some(call) = calls.get(at.ret[index]) {
        out.push(call.call + 1);
    } else if branch::is_unconditional_branch(i) || branch::is_conditional(i) {
        if let Some(&t) = branch::branch_target(i).and_then(|t| index_of.get(&t)) {
            out.push(t);
        } else if branch::branch_target(i) == p.instructions.last().map(|l| l.next_pc()) {
            out.push(n);
        }
        if branch::is_conditional(i) {
            out.push(next);
        }
    } else if i.opcode.is_computed_jump() {
        let off = direct_setpc_target(&p.instructions, index)?;
        out.push(offset_index.get(&off).copied().unwrap_or(n));
    } else {
        out.push(next);
    }
    Some(out)
}

/// Per instruction: the call made there and the first call returning
/// there (indices into the calls, `usize::MAX` for none).
struct At {
    call: Vec<usize>,
    ret: Vec<usize>,
}

/// Index of a link register (an aligned pair s0..s104) in per-link arrays.
fn slot(link: u32) -> usize {
    link as usize / 2
}

const LINKS: usize = 53;

fn err(p: &Program, index: usize, reason: impl Into<String>) -> CallError {
    CallError {
        pc: p.instructions[index].pc,
        reason: reason.into(),
    }
}

/// The calls of `p` and their returns. `wave64` widens the lane-mask
/// destinations of vector instructions to SGPR pairs.
///
/// O(L·n) for n instructions and L links (at most 53), plus O(C²) for C
/// calls in the pairwise checks (C is bounded by the control flow limit).
pub fn analyze(p: &Program, wave64: bool) -> Result<Vec<ScalarCall>, CallError> {
    let ins = &p.instructions;
    if !ins.iter().any(is_call) {
        return Ok(Vec::new());
    }
    let index_of: HashMap<u32, usize> = ins.iter().enumerate().map(|(k, i)| (i.pc, k)).collect();
    let offset_index: HashMap<u64, usize> = ins
        .iter()
        .enumerate()
        .map(|(k, i)| (i.program_offset(), k))
        .collect();
    let mut calls: Vec<ScalarCall> = Vec::new();
    for (k, i) in ins.iter().enumerate() {
        if !is_call(i) {
            continue;
        }
        let link = link_of(i).filter(|&l| l % 2 == 0 && l <= 104).ok_or_else(|| {
            err(p, k, "unsupported link register: the link must be an ordinary aligned scalar register pair")
        })?;
        let target = if i.opcode == Opcode::SCallB64 {
            let pc = call_offset_target(i);
            pc.and_then(|t| index_of.get(&t).copied()).ok_or_else(|| {
                err(
                    p,
                    k,
                    format!("s_call_b64 targets invalid instruction boundary {pc:#x?}"),
                )
            })?
        } else {
            let off = direct_setpc_target(&p.instructions, k).ok_or_else(|| {
                err(
                    p,
                    k,
                    "computed/data-dependent s_swappc_b64 call target is not statically resolvable",
                )
            })?;
            offset_index.get(&off).copied().ok_or_else(|| {
                err(
                    p,
                    k,
                    format!(
                        "s_swappc_b64 targets offset {off:#x}, not an instruction of the program"
                    ),
                )
            })?
        };
        calls.push(ScalarCall {
            call: k,
            target,
            ret: usize::MAX,
            link,
        });
    }

    let mut per_link = [0usize; LINKS];
    for c in &calls {
        per_link[slot(c.link)] += 1;
    }
    let shares = |c: &ScalarCall| per_link[slot(c.link)] > 1;
    // The returns through each link, in program order.
    let mut link_returns: Vec<Vec<usize>> = vec![Vec::new(); LINKS];
    for (k, i) in ins.iter().enumerate() {
        if let Some(link) = return_link(i).filter(|&l| l % 2 == 0 && slot(l) < LINKS) {
            link_returns[slot(link)].push(k);
        }
    }
    let mut at = At {
        call: vec![usize::MAX; ins.len()],
        ret: vec![usize::MAX; ins.len()],
    };
    for (a, c) in calls.iter().enumerate() {
        at.call[c.call] = a;
    }
    for c in calls.iter_mut() {
        let link_returns = &link_returns[slot(c.link)];
        if shares(c) {
            let first = link_returns.partition_point(|&k| k < c.target);
            c.ret = link_returns.get(first).copied().ok_or_else(|| {
                err(
                    p,
                    c.call,
                    format!(
                        "no paired s_setpc_b64 return reads link register s[{}]",
                        c.link
                    ),
                )
            })?;
            continue;
        }
        let returns: Vec<usize> = link_returns
            .iter()
            .copied()
            .filter(|&k| k != c.call)
            .collect();
        // With exactly one return after the target, the link may be reused
        // outside the region; otherwise it must not be touched anywhere.
        // (A link of one call: this scan runs at most once per link.)
        let region_end = (returns.len() == 1 && returns[0] >= c.target).then(|| returns[0]);
        let mut seen = 0;
        for (k, i) in ins.iter().enumerate() {
            if k == c.call {
                continue;
            }
            if returns_through(i, c.link) {
                seen += 1;
                if seen > 1 {
                    return Err(err(
                        p,
                        c.call,
                        format!(
                            "multiple s_setpc_b64 returns read link register s[{}]",
                            c.link
                        ),
                    ));
                }
                continue;
            }
            if region_end.is_some_and(|end| k < c.target || k > end) {
                continue;
            }
            if touches(i, c.link, wave64) {
                return Err(err(
                    p,
                    c.call,
                    format!(
                        "link register s[{}] escapes the call/return model (used at {:#x})",
                        c.link, i.pc
                    ),
                ));
            }
        }
        if returns.is_empty() {
            return Err(err(
                p,
                c.call,
                format!(
                    "no paired s_setpc_b64 return reads link register s[{}]",
                    c.link
                ),
            ));
        }
        if returns[0] < c.target {
            return Err(err(p, c.call, "return precedes the call target"));
        }
        c.ret = returns[0];
    }

    for (a, c) in calls.iter().enumerate().rev() {
        at.ret[c.ret] = a;
    }

    // Calls sharing a link: their regions are disjoint and nothing else in
    // them touches the link (so the scans of a link's regions add up to at
    // most n).
    for c in &calls {
        if !shares(c) {
            continue;
        }
        for o in calls
            .iter()
            .filter(|o| o.link == c.link && o.call != c.call)
        {
            let call_inside = o.call >= c.target && o.call <= c.ret;
            let meet = o.target <= c.ret && c.target <= o.ret;
            if call_inside || meet {
                return Err(err(
                    p,
                    o.call,
                    format!("link register s[{}] is shared with another call", c.link),
                ));
            }
        }
        #[allow(
            clippy::needless_range_loop,
            reason = "preserve upstream algorithm and interface for provenance review"
        )]
        for k in c.target..c.ret {
            if calls.get(at.call[k]).is_some_and(|o| o.link == c.link) {
                continue;
            }
            if touches(&ins[k], c.link, wave64) {
                return Err(err(
                    p,
                    c.call,
                    format!(
                        "link register s[{}] escapes the call/return model (used at {:#x})",
                        c.link, ins[k].pc
                    ),
                ));
            }
        }
    }

    // A return address never reaches a reader outside its call regions.
    let succ: Vec<Vec<usize>> = (0..ins.len())
        .map(|k| {
            transfer_targets(p, k, &calls, &at, &index_of, &offset_index)
                .unwrap_or_default()
                .into_iter()
                .filter(|&s| s < ins.len())
                .collect()
        })
        .collect();
    let mut links: Vec<u32> = calls.iter().map(|c| c.link).collect();
    links.sort_unstable();
    links.dedup();
    // Per link: +1 where one of its regions starts, -1 after it ends.
    let mut region_edges = vec![0i32; ins.len() + 1];
    for &link in &links {
        let defines = |k: usize| calls.get(at.call[k]).is_some_and(|c| c.link == link);
        region_edges.fill(0);
        for c in calls.iter().filter(|c| c.link == link) {
            region_edges[c.target] += 1;
            region_edges[c.ret + 1] -= 1;
        }
        let mut holds = vec![0u8; ins.len()];
        let mut work: Vec<usize> = (0..ins.len()).filter(|&k| defines(k)).collect();
        let after = |k: usize, holds: &[u8]| -> u8 {
            if defines(k) {
                return 3;
            }
            let mut v = holds[k];
            if overwrites(&ins[k], link, wave64) {
                v &= 2;
            }
            if overwrites(&ins[k], link + 1, wave64) {
                v &= 1;
            }
            v
        };
        while let Some(k) = work.pop() {
            let v = after(k, &holds);
            for &s in &succ[k] {
                if holds[s] | v != holds[s] {
                    holds[s] |= v;
                    work.push(s);
                }
            }
        }
        let mut regions = 0;
        for (k, i) in ins.iter().enumerate() {
            regions += region_edges[k];
            if holds[k] == 0
                || defines(k)
                || i.encoding == Encoding::Sopc
                || at.ret[k] != usize::MAX
            {
                continue;
            }
            let inside = regions > 0;
            let reads_held = (holds[k] & 1 != 0 && reads(i, link, wave64))
                || (holds[k] & 2 != 0 && reads(i, link + 1, wave64));
            if !inside && reads_held {
                let owner = calls.iter().find(|c| c.link == link).unwrap();
                return Err(err(
                    p,
                    owner.call,
                    format!(
                        "link register s[{link}] escapes the call/return model (used at {:#x})",
                        i.pc
                    ),
                ));
            }
        }
    }

    // No recursion; regions nest or are disjoint.
    for (a, ca) in calls.iter().enumerate() {
        if ca.call >= ca.target && ca.call <= ca.ret {
            return Err(err(
                p,
                ca.call,
                "recursive scalar call: the call executes inside its own call region",
            ));
        }
        for cb in &calls[a + 1..] {
            let disjoint = ca.ret < cb.target || cb.ret < ca.target;
            let a_holds_b = ca.target <= cb.target && cb.ret <= ca.ret;
            let b_holds_a = cb.target <= ca.target && ca.ret <= cb.ret;
            if !disjoint && !a_holds_b && !b_holds_a {
                return Err(err(
                    p,
                    ca.call,
                    format!(
                        "recursive scalar calls at {:#x} and {:#x}: call regions interleave",
                        ins[ca.call].pc, ins[cb.call].pc
                    ),
                ));
            }
        }
    }

    // Control enters a region only through its call and leaves only
    // through its return. The regions nest, so the regions holding an
    // instruction are the innermost one and those around it: a transfer
    // between instructions with the same innermost region (`inner`, by a
    // sweep) crosses none. The others are checked against every call:
    // without an error, they are only calls and returns.
    let mut nested: Vec<usize> = (0..calls.len()).collect();
    nested.sort_unstable_by_key(|&a| (calls[a].target, std::cmp::Reverse(calls[a].ret)));
    let mut inner = vec![usize::MAX; ins.len() + 1];
    let (mut open, mut next) = (Vec::new(), 0);
    for (k, inner) in inner.iter_mut().enumerate() {
        while open.last().is_some_and(|&a: &usize| calls[a].ret < k) {
            open.pop();
        }
        while let Some(&a) = nested.get(next).filter(|&&a| calls[a].target == k) {
            open.push(a);
            next += 1;
        }
        *inner = open.last().copied().unwrap_or(usize::MAX);
    }
    #[allow(
        clippy::needless_range_loop,
        reason = "preserve upstream algorithm and interface for provenance review"
    )]
    for k in 0..ins.len() {
        let targets = transfer_targets(p, k, &calls, &at, &index_of, &offset_index)
            .ok_or_else(|| err(p, k, "dynamic s_setpc_b64 in a program with calls cannot be confined to a call region"))?;
        if targets.iter().all(|&t| inner[t] == inner[k]) {
            continue;
        }
        #[cfg(test)]
        tests::STEPS.set(tests::STEPS.get() + calls.len());
        for c in &calls {
            let source_inside = k >= c.target && k <= c.ret;
            for &t in &targets {
                let target_inside = t >= c.target && t <= c.ret;
                if !source_inside && target_inside && k != c.call {
                    return Err(err(
                        p,
                        c.call,
                        format!("control flow enters the call region from {:#x}", ins[k].pc),
                    ));
                }
                if source_inside && !target_inside && k != c.ret {
                    return Err(err(
                        p,
                        c.call,
                        format!("control flow leaves the call region at {:#x}", ins[k].pc),
                    ));
                }
            }
        }
    }
    Ok(calls)
}

/// Pc each call and return transfers to, for the resource analysis' graph:
/// `(instruction pc, target pc)`.
pub fn transfer_pcs(p: &Program, calls: &[ScalarCall]) -> HashMap<u32, u32> {
    let ins = &p.instructions;
    let mut out = HashMap::new();
    for c in calls {
        out.insert(ins[c.call].pc, ins[c.target].pc);
        out.insert(ins[c.ret].pc, ins[c.call].next_pc());
    }
    out
}

/// Branch resolver that also follows calls and their returns.
#[derive(Clone, Debug, Default)]
pub struct CallResolver {
    transfers: HashMap<u32, u32>,
}

impl CallResolver {
    /// The resolver for `p`; a program whose calls are not accepted (its
    /// translation fails) gets the plain branch resolver.
    pub fn new(p: &Program, wave64: bool) -> CallResolver {
        let transfers = analyze(p, wave64)
            .map(|calls| transfer_pcs(p, &calls))
            .unwrap_or_default();
        CallResolver { transfers }
    }
}

impl branch::BranchResolver for CallResolver {
    fn is_branch(&self, i: &Instruction) -> bool {
        self.transfers.contains_key(&i.pc) || branch::is_branch(i)
    }

    fn is_conditional(&self, i: &Instruction) -> bool {
        !self.transfers.contains_key(&i.pc) && branch::is_conditional(i)
    }

    fn branch_target(&self, i: &Instruction) -> Option<u32> {
        self.transfers
            .get(&i.pc)
            .copied()
            .or_else(|| branch::branch_target(i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::{CodeSlice, decode_segment};
    use crate::testing::asm::*;

    thread_local! {
        /// Calls the per-instruction checks of [`analyze`] have looked at.
        pub(super) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// `words` and a final S_ENDPGM (`None`: a transfer past the end).
    fn try_program(words: &[u32]) -> Option<Program> {
        let bytes: Vec<u8> = words
            .iter()
            .chain(&[ENDPGM])
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let code = CodeSlice::new(0x1000, &bytes);
        let p = decode_segment(&code, 0x1000, Some(bytes.len() as u32), false);
        Some(p.ok()?.0)
    }

    fn program(words: &[u32]) -> Program {
        try_program(words).unwrap()
    }

    const NOP: u32 = 0xbf80_0000;
    const ENDPGM: u32 = 0xbf81_0000;

    fn call(link: u32, from: usize, to: usize) -> u32 {
        sopk(0x16, link, (to as i32 - from as i32 - 1) as u32 & 0xffff)
    }

    fn branch(op: u32, from: usize, to: usize) -> u32 {
        sopp(op, (to as i32 - from as i32 - 1) as u32 & 0xffff)
    }

    /// One random instruction (or, for an S_SWAPPC_B64 call, the three
    /// that build its target) at dword `at` of `len`; `subs` are the
    /// starts of the subroutines.
    fn item(next: &mut impl FnMut(u64) -> u64, at: usize, len: usize, subs: &[usize]) -> Vec<u32> {
        const LINKS: [u32; 16] = [0, 2, 4, 6, 0, 2, 4, 6, 0, 2, 4, 6, 0, 2, 9, 106];
        let reg = |r: u64| [0, 1, 2, 3, 4, 5, 8, 9][r as usize];
        let link = LINKS[next(16) as usize];
        let to = if next(4) == 0 {
            next(len as u64 + 2) as usize
        } else {
            subs[next(subs.len() as u64) as usize]
        };
        match next(16) {
            0..=3 => vec![call(link, at, to)],
            4 if at + 3 < len => {
                // s_getpc_b64 s[10:11]; s_add_u32 s10, s10, 4 * d;
                // s_swappc_b64 link, s[10:11]: d dwords after the add.
                let d = (to as i64 - at as i64 - 1).clamp(0, 16) as u32;
                vec![
                    sop1(0x1f, 10, 0),
                    sop2(0, 10, 10, inline_u32(4 * d)),
                    sop1(0x21, link, 10),
                ]
            }
            5 => vec![sop1(0x20, 0, link.min(104))],
            6 => vec![sop1(3, reg(next(8)), reg(next(8)))],
            7 => vec![sop1(4, reg(next(8)) & !1, reg(next(8)) & !1)],
            8 => vec![sopc(6, reg(next(8)), inline_u32(1))],
            9 => vec![vop1(1, 0, reg(next(8)))],
            10 => vec![branch(
                2 + 3 * next(2) as u32,
                at,
                next(len as u64 + 1) as usize,
            )],
            11 => vec![ENDPGM],
            12 => vec![sop1(0x1f, reg(next(8)) & !1, 0)],
            _ => vec![NOP],
        }
    }

    /// A main part that calls subroutines and ends, then the subroutines,
    /// each ending in a return through one of the links; random
    /// instructions anywhere touch links, branch, call or return.
    fn random_program(seed: u64) -> Vec<u32> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m.max(1)
        };
        // Who calls each subroutine s through link 2s: the main part (0) or
        // an earlier subroutine (its index + 1); now and then a second
        // caller.
        let count = 1 + next(4) as usize;
        let mut callers: Vec<Vec<usize>> = vec![Vec::new(); count + 1];
        for s in 0..count {
            callers[next(s as u64 + 1) as usize].push(s);
            if next(8) == 0 {
                callers[next(count as u64 + 1) as usize].push(s);
            }
        }
        let size = |c: &Vec<usize>, next: &mut dyn FnMut(u64) -> u64| c.len() + next(6) as usize;
        let main = size(&callers[0], &mut next) + 1;
        let sizes: Vec<usize> = callers[1..]
            .iter()
            .map(|c| size(c, &mut next) + 1)
            .collect();
        let mut subs = Vec::new();
        let mut start = main + 1;
        for &s in &sizes {
            subs.push(start);
            start += s + 1;
        }
        let len = start;
        // Random instructions in eighths of the slots (none in a quarter of
        // the programs).
        let noise = next(4);
        let mut words = Vec::new();
        // `size` slots: the `calls` (most of them), random instructions,
        // no-ops.
        let mut fill = |words: &mut Vec<u32>, size: usize, mut calls: Vec<usize>| {
            let end = words.len() + size;
            while words.len() < end {
                let at = words.len();
                let it = if !calls.is_empty() && next(16) != 0 {
                    let s = calls.pop().unwrap();
                    vec![call(2 * s as u32, at, subs[s])]
                } else if next(8) < noise {
                    item(&mut next, at, len, &subs)
                } else {
                    vec![NOP]
                };
                words.extend(if at + it.len() <= end { it } else { vec![NOP] });
            }
        };
        let mut callers = callers.into_iter();
        fill(&mut words, main, callers.next().unwrap());
        words.push(ENDPGM);
        for (s, (&size, calls)) in sizes.iter().zip(callers).enumerate() {
            fill(&mut words, size, calls);
            words.push(sop1(0x20, 0, 2 * s as u32));
        }
        words
    }

    /// Subroutines nested `depth` deep, each inside its caller's region
    /// (the caller branches over it), with a few random instructions.
    fn nested_program(seed: u64) -> Vec<u32> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m.max(1)
        };
        let depth = 1 + next(4) as usize;
        // Subroutine d at `start(d)`: [call d+1, branch past d+1, (d+1),
        // nop, return]; the innermost is [nop, return].
        let size = |d: usize| 2 + (depth - 1 - d) * 4;
        let mut words = vec![call(0, 0, 2), ENDPGM];
        for d in 0..depth {
            let at = words.len();
            if d + 1 < depth {
                words.push(call(2 * (d as u32 + 1), at, at + 2));
                words.push(branch(2, at + 1, at + 2 + size(d + 1)));
            }
        }
        for d in (0..depth).rev() {
            words.push(NOP);
            words.push(sop1(0x20, 0, 2 * d as u32));
        }
        let len = words.len();
        for _ in 0..next(4).saturating_sub(1) {
            let at = next(len as u64) as usize;
            let it = item(&mut next, at, len, &[2]);
            if at + it.len() <= len {
                words.splice(at..at + it.len(), it);
            }
        }
        words
    }

    /// The analysis gives what the version before the per-instruction
    /// arrays gave, errors and their messages included.
    #[test]
    fn matches_reference() {
        let (mut accepted, mut nested, mut undecoded) = (0, 0, 0);
        let mut reasons = std::collections::BTreeMap::new();
        for seed in 0..30_000 {
            let words = if seed % 3 == 0 {
                nested_program(seed)
            } else {
                random_program(seed)
            };
            let Some(p) = try_program(&words) else {
                undecoded += 1;
                continue;
            };
            for wave64 in [false, true] {
                let got = analyze(&p, wave64);
                assert_eq!(got, analyze_reference(&p, wave64), "seed {seed}");
                match got {
                    Ok(calls) => {
                        accepted += !calls.is_empty() as usize;
                        nested += calls
                            .iter()
                            .any(|c| calls.iter().any(|o| o.target > c.target && o.ret < c.ret))
                            as usize;
                    }
                    Err(e) => {
                        let kind: String = e.reason.chars().take(24).collect();
                        *reasons.entry(kind).or_insert(0) += 1;
                    }
                }
            }
        }
        assert!(
            accepted > 5_000,
            "{accepted} accepted {undecoded} {reasons:?}"
        );
        assert!(undecoded < 3_000, "{undecoded} not decoded");
        assert!(nested > 1_000, "{nested} with nested regions");
        assert!(
            reasons.len() >= 14 && reasons.values().all(|&n| n >= 5),
            "{reasons:?}"
        );
        assert_eq!(analyze(&program(&[ENDPGM]), true), Ok(Vec::new()));
    }

    /// Two regions with one target (an outer call A and an inner call B
    /// made inside A after B's code), and a branch from A into B before
    /// either call: the first error is that branch's, which needs the
    /// innermost region of the shared target to be B.
    #[test]
    fn same_target_regions() {
        let words = [
            branch(2, 0, 6),
            NOP,
            sop1(0x20, 0, 2),
            branch(2, 3, 1),
            call(2, 4, 1),
            sop1(0x20, 0, 0),
            call(0, 6, 1),
        ];
        let p = program(&words);
        for wave64 in [false, true] {
            let got = analyze(&p, wave64);
            assert_eq!(got, analyze_reference(&p, wave64));
            let e = got.unwrap_err();
            assert_eq!(
                (e.pc, e.reason.as_str()),
                (
                    p.instructions[4].pc,
                    "control flow enters the call region from 0xc"
                )
            );
        }
    }

    /// C calls on 50 links shared by several calls each, then a long
    /// filler: every check is linear in the program for each link, and
    /// only calls and returns are checked against every call.
    #[test]
    fn many_calls_are_linear() {
        let (calls, fill) = (500, 15_000);
        let main = calls + fill + 1;
        let mut words: Vec<u32> = (0..calls)
            .map(|i| call(2 * (i % 50) as u32, i, main + 2 * i))
            .collect();
        words.extend(vec![NOP; fill]);
        words.push(ENDPGM);
        for i in 0..calls {
            words.push(NOP);
            words.push(sop1(0x20, 0, 2 * (i % 50) as u32));
        }
        let p = program(&words);
        STEPS.set(0);
        assert_eq!(analyze(&p, true).map(|c| c.len()), Ok(calls));
        let steps = STEPS.get();
        // Before: each instruction against each call, for each link.
        assert!(steps <= 4 * calls * (calls + 1), "{steps} steps");
    }

    // The version before the per-instruction arrays, unchanged.
    /// Instruction indices a computed or direct transfer at `index` goes to
    /// (`None`: an unresolvable jump).
    fn transfer_targets_reference(
        p: &Program,
        index: usize,
        calls: &[ScalarCall],
        index_of: &HashMap<u32, usize>,
        offset_index: &HashMap<u64, usize>,
    ) -> Option<Vec<usize>> {
        let i = &p.instructions[index];
        let n = p.instructions.len();
        let next = index + 1;
        let mut out = Vec::new();
        if i.opcode.is_program_end() {
            return Some(out);
        }
        if let Some(call) = calls.iter().find(|c| c.call == index) {
            out.push(call.target);
        } else if let Some(call) = calls.iter().find(|c| c.ret == index) {
            out.push(call.call + 1);
        } else if branch::is_unconditional_branch(i) || branch::is_conditional(i) {
            if let Some(&t) = branch::branch_target(i).and_then(|t| index_of.get(&t)) {
                out.push(t);
            } else if branch::branch_target(i) == p.instructions.last().map(|l| l.next_pc()) {
                out.push(n);
            }
            if branch::is_conditional(i) {
                out.push(next);
            }
        } else if i.opcode.is_computed_jump() {
            let off = direct_setpc_target(&p.instructions, index)?;
            out.push(offset_index.get(&off).copied().unwrap_or(n));
        } else {
            out.push(next);
        }
        Some(out)
    }
    /// The calls of `p` and their returns. `wave64` widens the lane-mask
    /// destinations of vector instructions to SGPR pairs.
    fn analyze_reference(p: &Program, wave64: bool) -> Result<Vec<ScalarCall>, CallError> {
        let ins = &p.instructions;
        if !ins.iter().any(is_call) {
            return Ok(Vec::new());
        }
        let index_of: HashMap<u32, usize> =
            ins.iter().enumerate().map(|(k, i)| (i.pc, k)).collect();
        let offset_index: HashMap<u64, usize> = ins
            .iter()
            .enumerate()
            .map(|(k, i)| (i.program_offset(), k))
            .collect();
        let mut calls: Vec<ScalarCall> = Vec::new();
        for (k, i) in ins.iter().enumerate() {
            if !is_call(i) {
                continue;
            }
            let link = link_of(i).filter(|&l| l % 2 == 0 && l <= 104).ok_or_else(|| {
            err(p, k, "unsupported link register: the link must be an ordinary aligned scalar register pair")
        })?;
            let target = if i.opcode == Opcode::SCallB64 {
                let pc = call_offset_target(i);
                pc.and_then(|t| index_of.get(&t).copied()).ok_or_else(|| {
                    err(
                        p,
                        k,
                        format!("s_call_b64 targets invalid instruction boundary {pc:#x?}"),
                    )
                })?
            } else {
                let off = direct_setpc_target(&p.instructions, k).ok_or_else(|| {
                err(
                    p,
                    k,
                    "computed/data-dependent s_swappc_b64 call target is not statically resolvable",
                )
            })?;
                offset_index.get(&off).copied().ok_or_else(|| {
                err(
                    p,
                    k,
                    format!(
                        "s_swappc_b64 targets offset {off:#x}, not an instruction of the program"
                    ),
                )
            })?
            };
            calls.push(ScalarCall {
                call: k,
                target,
                ret: usize::MAX,
                link,
            });
        }

        let shares = |calls: &[ScalarCall], c: &ScalarCall| {
            calls.iter().filter(|o| o.link == c.link).count() > 1
        };
        let snapshot = calls.clone();
        for c in calls.iter_mut() {
            if shares(&snapshot, c) {
                c.ret = (c.target..ins.len())
                    .find(|&k| returns_through(&ins[k], c.link))
                    .ok_or_else(|| {
                        err(
                            p,
                            c.call,
                            format!(
                                "no paired s_setpc_b64 return reads link register s[{}]",
                                c.link
                            ),
                        )
                    })?;
                continue;
            }
            let returns: Vec<usize> = (0..ins.len())
                .filter(|&k| k != c.call && returns_through(&ins[k], c.link))
                .collect();
            // With exactly one return after the target, the link may be reused
            // outside the region; otherwise it must not be touched anywhere.
            let region_end = (returns.len() == 1 && returns[0] >= c.target).then(|| returns[0]);
            let mut seen = 0;
            for (k, i) in ins.iter().enumerate() {
                if k == c.call {
                    continue;
                }
                if returns_through(i, c.link) {
                    seen += 1;
                    if seen > 1 {
                        return Err(err(
                            p,
                            c.call,
                            format!(
                                "multiple s_setpc_b64 returns read link register s[{}]",
                                c.link
                            ),
                        ));
                    }
                    continue;
                }
                if region_end.is_some_and(|end| k < c.target || k > end) {
                    continue;
                }
                if touches(i, c.link, wave64) {
                    return Err(err(
                        p,
                        c.call,
                        format!(
                            "link register s[{}] escapes the call/return model (used at {:#x})",
                            c.link, i.pc
                        ),
                    ));
                }
            }
            if returns.is_empty() {
                return Err(err(
                    p,
                    c.call,
                    format!(
                        "no paired s_setpc_b64 return reads link register s[{}]",
                        c.link
                    ),
                ));
            }
            if returns[0] < c.target {
                return Err(err(p, c.call, "return precedes the call target"));
            }
            c.ret = returns[0];
        }

        // Calls sharing a link: their regions are disjoint and nothing else in
        // them touches the link.
        for c in &calls {
            if !shares(&calls, c) {
                continue;
            }
            for o in calls
                .iter()
                .filter(|o| o.link == c.link && o.call != c.call)
            {
                let call_inside = o.call >= c.target && o.call <= c.ret;
                let meet = o.target <= c.ret && c.target <= o.ret;
                if call_inside || meet {
                    return Err(err(
                        p,
                        o.call,
                        format!("link register s[{}] is shared with another call", c.link),
                    ));
                }
            }
            #[allow(
                clippy::needless_range_loop,
                reason = "preserve upstream algorithm and interface for provenance review"
            )]
            for k in c.target..c.ret {
                if calls.iter().any(|o| o.call == k && o.link == c.link) {
                    continue;
                }
                if touches(&ins[k], c.link, wave64) {
                    return Err(err(
                        p,
                        c.call,
                        format!(
                            "link register s[{}] escapes the call/return model (used at {:#x})",
                            c.link, ins[k].pc
                        ),
                    ));
                }
            }
        }

        // A return address never reaches a reader outside its call regions.
        let succ: Vec<Vec<usize>> = (0..ins.len())
            .map(|k| {
                transfer_targets_reference(p, k, &calls, &index_of, &offset_index)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|&s| s < ins.len())
                    .collect()
            })
            .collect();
        let mut links: Vec<u32> = calls.iter().map(|c| c.link).collect();
        links.sort_unstable();
        links.dedup();
        for &link in &links {
            let defines = |k: usize| calls.iter().any(|c| c.call == k && c.link == link);
            let mut holds = vec![0u8; ins.len()];
            let mut work: Vec<usize> = (0..ins.len()).filter(|&k| defines(k)).collect();
            let after = |k: usize, holds: &[u8]| -> u8 {
                if defines(k) {
                    return 3;
                }
                let mut v = holds[k];
                if overwrites(&ins[k], link, wave64) {
                    v &= 2;
                }
                if overwrites(&ins[k], link + 1, wave64) {
                    v &= 1;
                }
                v
            };
            while let Some(k) = work.pop() {
                let v = after(k, &holds);
                for &s in &succ[k] {
                    if holds[s] | v != holds[s] {
                        holds[s] |= v;
                        work.push(s);
                    }
                }
            }
            for (k, i) in ins.iter().enumerate() {
                if holds[k] == 0
                    || defines(k)
                    || i.encoding == Encoding::Sopc
                    || calls.iter().any(|c| c.ret == k)
                {
                    continue;
                }
                let inside = calls
                    .iter()
                    .any(|c| c.link == link && k >= c.target && k <= c.ret);
                let reads_held = (holds[k] & 1 != 0 && reads(i, link, wave64))
                    || (holds[k] & 2 != 0 && reads(i, link + 1, wave64));
                if !inside && reads_held {
                    let owner = calls.iter().find(|c| c.link == link).unwrap();
                    return Err(err(
                        p,
                        owner.call,
                        format!(
                            "link register s[{link}] escapes the call/return model (used at {:#x})",
                            i.pc
                        ),
                    ));
                }
            }
        }

        // No recursion; regions nest or are disjoint.
        for (a, ca) in calls.iter().enumerate() {
            if ca.call >= ca.target && ca.call <= ca.ret {
                return Err(err(
                    p,
                    ca.call,
                    "recursive scalar call: the call executes inside its own call region",
                ));
            }
            for cb in &calls[a + 1..] {
                let disjoint = ca.ret < cb.target || cb.ret < ca.target;
                let a_holds_b = ca.target <= cb.target && cb.ret <= ca.ret;
                let b_holds_a = cb.target <= ca.target && ca.ret <= cb.ret;
                if !disjoint && !a_holds_b && !b_holds_a {
                    return Err(err(
                        p,
                        ca.call,
                        format!(
                            "recursive scalar calls at {:#x} and {:#x}: call regions interleave",
                            ins[ca.call].pc, ins[cb.call].pc
                        ),
                    ));
                }
            }
        }

        // Control enters a region only through its call and leaves only
        // through its return.
        #[allow(
            clippy::needless_range_loop,
            reason = "preserve upstream algorithm and interface for provenance review"
        )]
        for k in 0..ins.len() {
            let targets = transfer_targets_reference(p, k, &calls, &index_of, &offset_index)
            .ok_or_else(|| err(p, k, "dynamic s_setpc_b64 in a program with calls cannot be confined to a call region"))?;
            for c in &calls {
                let source_inside = k >= c.target && k <= c.ret;
                for &t in &targets {
                    let target_inside = t >= c.target && t <= c.ret;
                    if !source_inside && target_inside && k != c.call {
                        return Err(err(
                            p,
                            c.call,
                            format!("control flow enters the call region from {:#x}", ins[k].pc),
                        ));
                    }
                    if source_inside && !target_inside && k != c.ret {
                        return Err(err(
                            p,
                            c.call,
                            format!("control flow leaves the call region at {:#x}", ins[k].pc),
                        ));
                    }
                }
            }
        }
        Ok(calls)
    }
}
