//! No unsafe parsing, decoding or guest address casts.
#![forbid(unsafe_code)]
use crate::coordinator::ImportId;
use crate::*;
use nw_loader::LoadedProgram;
use nw_memory::{ByteRange, CpuLease};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub struct Function {
    pub address: GuestVa,
    pub bytes: usize,
}

/// Validated translations retain read leases on code and imported pointer slots.
/// This prevents stale code after writes through any canonical backing alias.
pub struct Plan {
    pub(crate) code: BTreeMap<GuestVa, Translation>,
    /// Import call sites, indexed by the site number each translated import
    /// call passes in R10D.
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub(crate) sites: Vec<Site>,
    /// Each import slot the plan calls through, with its `ImportId`.
    pub(crate) imports: BTreeMap<GuestVa, ImportId>,
    pub(crate) leases: Vec<CpuLease>,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub(crate) memory: nw_memory::Memory,
}
impl Plan {
    pub fn functions(&self) -> usize {
        self.code.len()
    }
    pub fn translated_bytes(&self) -> usize {
        self.code.values().map(|t| t.bytes.len()).sum()
    }
    /// The `ImportId` of an import slot the plan calls through. Ids are the
    /// slots' ranks by guest address, 0 to I - 1: the fixture binds every
    /// slot to one service token, so the slot is its only identity until
    /// #65's linker assigns provider indices. O(log I).
    pub fn import_id(&self, slot: GuestVa) -> Option<ImportId> {
        self.imports.get(&slot).copied()
    }
}

/// One translated import call: its callee and the guest return address (the
/// instruction after the call), which a participant's request reports.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Site {
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub import: ImportId,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub ret: GuestVa,
}

/// O(B + F log F + I log H) time, O(B + F + I) metadata, for capped bytes B,
/// functions F, import calls I and memory mappings H. No guest control-flow walk.
/// Assigning import ids adds O(I log I).
pub fn audit(program: &LoadedProgram, functions: &[Function]) -> Result<Plan, Error> {
    if functions.is_empty() || functions.len() > MAX_FUNCTIONS {
        return Err(Error::Limit);
    }
    let mut total = 0usize;
    let mut extents = Vec::new();
    for function in functions {
        if function.bytes == 0 || function.bytes > MAX_FUNCTION_BYTES {
            return Err(Error::Limit);
        }
        total = total.checked_add(function.bytes).ok_or(Error::Limit)?;
        if total > MAX_CODE_BYTES {
            return Err(Error::Limit);
        }
        let end = function
            .address
            .0
            .checked_add(function.bytes as u64)
            .ok_or(Error::Range)?;
        extents.push((function.address.0, end));
    }
    extents.sort_unstable();
    if extents.windows(2).any(|p| p[0].1 > p[1].0) {
        return Err(Error::Range);
    }
    let mut executable: Vec<_> = program
        .modules()
        .iter()
        .flat_map(|m| m.segments())
        .filter(|s| s.segment().executable())
        .collect();
    executable.sort_unstable_by_key(|s| s.segment().range().start());
    let memory = program.memory();
    let mut plan = Plan {
        code: BTreeMap::new(),
        sites: Vec::new(),
        imports: BTreeMap::new(),
        leases: Vec::new(),
        memory: memory.clone(),
    };
    // The slot of each site, until every slot is known and ranked.
    let mut slots = Vec::new();
    let mut translated = 0usize;
    for function in functions {
        let index = executable.partition_point(|s| s.segment().range().start() <= function.address);
        let segment = index
            .checked_sub(1)
            .and_then(|i| executable.get(i))
            .ok_or(Error::Range)?;
        let offset = function.address.0 - segment.segment().range().start().0;
        if offset + function.bytes as u64 > segment.segment().initialized_bytes() as u64 {
            return Err(Error::Range);
        }
        let lease = memory.try_lease_read(segment.mapping())?;
        let mut bytes = vec![0; function.bytes];
        lease.read(function.address, &mut bytes)?;
        plan.leases.push(lease);
        let code = translate(&bytes, function.address, |slot, ret| {
            if !plan.imports.contains_key(&slot) {
                let mapping = memory.resolve(ByteRange::new(slot, 8)?)?;
                let lease = memory.try_lease_read(mapping)?;
                let mut value = [0; 8];
                lease.read(slot, &mut value)?;
                if u64::from_le_bytes(value) != SERVICE.0 {
                    return Err(Error::MissingImport);
                }
                plan.leases.push(lease);
                plan.imports.insert(slot, ImportId(0));
            }
            let site = u32::try_from(slots.len()).map_err(|_| Error::Limit)?;
            slots.push((slot, ret));
            Ok(site)
        })?;
        translated = translated
            .checked_add(code.bytes.len())
            .ok_or(Error::Limit)?;
        if translated > MAX_CODE_BYTES * 8 {
            return Err(Error::Limit);
        }
        plan.code.insert(function.address, code);
    }
    for (rank, id) in plan.imports.values_mut().enumerate() {
        *id = ImportId(u32::try_from(rank).map_err(|_| Error::Limit)?);
    }
    plan.sites = slots
        .into_iter()
        .map(|(slot, ret)| Site {
            import: plan.imports[&slot],
            ret,
        })
        .collect();
    Ok(plan)
}

// Translated import calls, TLS loads and safepoint polls contain reserved
// eight-byte patch slots. Only the native backend fills them, with our own
// helpers' addresses.
/// # Safety-usable invariant
///
/// A `Translation` is only built by `translate`. Its `bytes` are a function
/// made only of the encodings `translate` accepts and the poll sequences it
/// inserts. Patch every `imports` slot with the address of
/// `nw_exec_import_entry` (an `Entry`-ABI stub that also reads R10D and the
/// stack argument slot, and returns RAX and RDX), every `tls` slot with the address of `nw_exec_tls_load` and every
/// `polls` slot with the address of `nw_exec_poll`. Enter the bytes at their
/// first byte with the `Entry` ABI: six u64 SysV register arguments and a
/// seventh, stack, argument (at entry RSP + 8) that is the address of a poll
/// cell, an aligned pointer-sized word holding the address of an `AtomicBool`,
/// both live for the call. Then the bytes access only registers, a fixed-size
/// stack frame below the entry RSP, the seventh argument's slot, the cell and
/// the byte it points to (both read only), call only those patched targets,
/// and return with RSP restored.
///
/// Polls. Every backward branch targets an earlier instruction start of the
/// same function at the same stack depth and is preceded by a poll, and every
/// import call is followed by one. A poll reads the flag byte through the cell;
/// when it is nonzero it calls `nw_exec_poll`, and a nonzero result in R11
/// returns from the function at once with RSP restored (`xor eax, eax; ret`),
/// so no further guest instruction of that frame runs. A back-edge poll
/// preserves every guest register and the flags except R11; an import poll
/// also changes the flags, which a SysV call clobbers anyway, and keeps RAX
/// and RDX (the import's result pair).
/// R11 is never a guest-visible register: no admitted encoding reads it.
///
/// Imports. Each import call is `mov r10d, site; mov r11, <patched>; call r11`,
/// at guest stack depth 8, followed by its poll. `site` indexes the plan's
/// `sites`. R10 is never guest visible either (no admitted encoding uses it),
/// and a SysV call clobbers it anyway. At the call, the guest's stack
/// argument slot (its `[rsp]`, the seventh argument) is at physical
/// `[rsp + RED_ZONE]`, because guest stack addresses below the entry RSP are
/// physical addresses and the translation lowers RSP by `RED_ZONE`.
pub(crate) struct Translation {
    pub bytes: Vec<u8>,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub imports: Vec<usize>,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub tls: Vec<usize>,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub polls: Vec<usize>,
}

/// The most bytes one guest instruction translates to (a depth-8 back-edge
/// takes 75); the per-function cap check keeps this margin.
const MAX_EXPANSION: usize = 128;
/// Stack bytes between the physical RSP at guest stack depth zero and the
/// entry RSP: the relocated red zone. The poll cell's address is at
/// entry RSP + 8.
const RED_ZONE: usize = 128;
/// The only guest stack depth at which an import call is admitted. There the
/// guest's `[rsp]` (its seventh argument slot) is the 8 bytes it reserved
/// with `sub rsp, 8`: guest data. At depth 0 it would be the entry's return
/// address, a host address, so admitting another depth needs a new proof.
pub(crate) const IMPORT_DEPTH: usize = 8;
/// Where `nw_exec_import_entry` reads that slot: `[rsp + IMPORT_SLOT]` on
/// entry, past the return address its call pushed (8) and the relocated red
/// zone (guest stack addresses below the entry RSP are physical addresses,
/// and the translation lowers RSP by `RED_ZONE`).
#[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
pub(crate) const IMPORT_SLOT: usize = RED_ZONE + 8;
/// Whether an import call is admitted at guest stack depth `depth`: the
/// translation's only import guard.
const fn import_admitted(depth: usize) -> bool {
    depth == IMPORT_DEPTH
}
// The stub's offset and the guard are proved only for depth 8: changing
// `IMPORT_DEPTH` or `IMPORT_SLOT`, or admitting any other depth through
// `import_admitted`, fails to build.
const _: () =
    assert!(IMPORT_DEPTH == 8 && IMPORT_SLOT == 136 && import_admitted(8) && !import_admitted(0));
/// `starts` packs `translated offset << 1 | (depth == 8)` into a `u16`, with
/// `NOT_START` for bytes that do not begin an instruction.
const NOT_START: u16 = u16::MAX;
const _: () = assert!((MAX_FUNCTION_BYTES * 8 - MAX_EXPANSION) * 2 + 1 < NOT_START as usize);

/// The slow path shared by every poll: `mov r11, nw_exec_poll; call r11`
/// (with RSP lowered by 8 around the call if `align`), then `test r11, r11;
/// jz continue; lea rsp, [rsp+exit]; xor eax, eax; ret`. `exit` is the
/// distance from RSP at the TEST to the entry RSP.
fn slow_poll(out: &mut Vec<u8>, polls: &mut Vec<usize>, align: bool, exit: usize) {
    if align {
        out.extend_from_slice(&[0x48, 0x8d, 0x64, 0x24, 0xf8]);
    }
    out.extend_from_slice(&[0x49, 0xbb]);
    polls.push(out.len());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&[0x41, 0xff, 0xd3]);
    if align {
        out.extend_from_slice(&[0x48, 0x8d, 0x64, 0x24, 8]);
    }
    out.extend_from_slice(&[0x4d, 0x85, 0xdb, 0x74, 11, 0x48, 0x8d, 0xa4, 0x24]);
    out.extend_from_slice(&(exit as i32).to_le_bytes());
    out.extend_from_slice(&[0x31, 0xc0, 0xc3]);
}

/// Emits a safepoint poll, then the guest's backward conditional branch
/// `condition` from the instruction at `at` (`length` bytes) to `target`.
/// `starts` packs each earlier guest instruction start's translated offset
/// and stack depth (see `NOT_START`), so the lookup is O(1).
#[allow(clippy::too_many_arguments)]
fn back_edge(
    out: &mut Vec<u8>,
    polls: &mut Vec<usize>,
    starts: &[u16],
    at: usize,
    length: usize,
    displacement: i64,
    condition: u8,
    stack: usize,
) -> Result<(), Error> {
    let target = (at + length) as i64 + displacement;
    // Forward and out-of-function targets stay rejected, as before loops.
    if target < 0 || target >= at as i64 {
        return Err(Error::UnsupportedInstruction);
    }
    let start = starts[target as usize];
    if start == NOT_START {
        return Err(Error::Range);
    }
    if usize::from(start & 1) * 8 != stack {
        return Err(Error::Stack);
    }
    let to = usize::from(start >> 1);
    // Physical RSP here is entry RSP - RED_ZONE - stack; entry RSP is 8 mod 16.
    let cell = (RED_ZONE + stack + 8) as i32;
    // Fast path, flag-free: mov r11, rcx; mov rcx, [rsp+cell]; mov rcx, [rcx];
    // movzx ecx, byte [rcx]; jrcxz fast.
    out.extend_from_slice(&[0x49, 0x89, 0xcb, 0x48, 0x8b, 0x8c, 0x24]);
    out.extend_from_slice(&cell.to_le_bytes());
    out.extend_from_slice(&[0x48, 0x8b, 0x09, 0x0f, 0xb6, 0x09, 0xe3, 0]);
    let skip = out.len() - 1;
    // Slow path: mov rcx, r11; pushfq. RSP is now entry - 136 - stack, which
    // is 0 mod 16 at depth 0 and needs 8 more at depth 8 for the call.
    out.extend_from_slice(&[0x4c, 0x89, 0xd9, 0x9c]);
    slow_poll(out, polls, stack == 8, RED_ZONE + stack + 8);
    // continue: popfq; mov r11, rcx. fast: mov rcx, r11; jcc rel32 target.
    out.extend_from_slice(&[0x9d, 0x49, 0x89, 0xcb]);
    out[skip] = (out.len() - skip - 1) as u8;
    out.extend_from_slice(&[0x4c, 0x89, 0xd9, 0x0f, 0x80 | condition]);
    let displacement = to as i64 - (out.len() + 4) as i64;
    out.extend_from_slice(&(displacement as i32).to_le_bytes());
    Ok(())
}

/// Emits the poll that follows an import call (always at guest stack depth 8,
/// so RSP is entry - 136, 0 mod 16). It changes only R11 and the flags, both
/// dead after a SysV call; RAX and RDX (the result) are preserved by
/// `nw_exec_poll`. A sticky error raised by the import re-points the poll
/// cell at a set flag, so the frame leaves here instead of running more guest
/// code.
fn import_poll(out: &mut Vec<u8>, polls: &mut Vec<usize>) {
    let cell = (RED_ZONE + IMPORT_DEPTH + 8) as i32;
    // mov r11, [rsp+cell]; mov r11, [r11]; cmp byte [r11], 0; je continue.
    out.extend_from_slice(&[0x4c, 0x8b, 0x9c, 0x24]);
    out.extend_from_slice(&cell.to_le_bytes());
    out.extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0x80, 0x3b, 0, 0x74, 0]);
    let skip = out.len() - 1;
    slow_poll(out, polls, false, RED_ZONE + IMPORT_DEPTH);
    out[skip] = (out.len() - skip - 1) as u8;
}

/// `import(slot, ret)` validates an import call through `slot` whose guest
/// return address is `ret`, and returns its site number.
fn translate(
    bytes: &[u8],
    address: GuestVa,
    mut import: impl FnMut(GuestVa, GuestVa) -> Result<u32, Error>,
) -> Result<Translation, Error> {
    // LEA preserves guest flags and reserves a full red zone above physical RSP.
    let mut out = vec![0x48, 0x8d, 0xa4, 0x24, 0x80, 0xff, 0xff, 0xff];
    let mut at = 0;
    let mut stack = 0;
    let mut imports = Vec::new();
    let mut tls = Vec::new();
    let mut polls = Vec::new();
    // O(B) index of instruction starts for backward-branch targets, two
    // bytes per input byte.
    let mut starts = vec![NOT_START; bytes.len()];
    while at < bytes.len() {
        if out.len() > MAX_FUNCTION_BYTES * 8 - MAX_EXPANSION {
            return Err(Error::Limit);
        }
        // Fits: out.len() <= the cap minus MAX_EXPANSION (checked above).
        starts[at] = (out.len() as u16) << 1 | u16::from(stack == 8);
        let tail = &bytes[at..];
        let length;
        match tail {
            [0xc3] if stack == 0 => {
                out.extend_from_slice(&[0x48, 0x8d, 0xa4, 0x24, 0x80, 0, 0, 0, 0xc3]);
                return Ok(Translation {
                    bytes: out,
                    imports,
                    tls,
                    polls,
                });
            }
            [0xc3, ..] => return Err(Error::Stack),
            [0x90, ..] => length = 1,
            // Only volatile integer registers; never RSP or SysV nonvolatiles.
            [opcode @ (0xb8..=0xba | 0xbe..=0xbf), _, _, _, _, ..] => {
                let _ = opcode;
                length = 5;
            }
            [0x41, 0xb8..=0xb9, _, _, _, _, ..] => length = 6,
            [0x48, 0x89, 0xf8 | 0xf0 | 0xd0 | 0xc7 | 0xc6, ..] => length = 3,
            [0x48, 0x01, 0xf8 | 0xf0 | 0xd0 | 0xc8, ..] => length = 3,
            [0x4c, 0x01, 0xc0 | 0xc8, ..] => length = 3,
            [0x48, 0x83, 0xc0 | 0xd0, _, ..] => length = 4,
            // DEC of a volatile register (eax, ecx, edx, esi, edi), 32 or 64 bit.
            [0xff, 0xc8..=0xca | 0xce | 0xcf, ..] => length = 2,
            [0x48, 0xff, 0xc8..=0xca | 0xce | 0xcf, ..] => length = 3,
            // The one admitted loop form: a backward Jcc rel8/rel32, polled.
            [opcode @ 0x70..=0x7f, displacement, ..] => {
                let displacement = *displacement as i8 as i64;
                back_edge(
                    &mut out,
                    &mut polls,
                    &starts,
                    at,
                    2,
                    displacement,
                    opcode & 15,
                    stack,
                )?;
                at += 2;
                continue;
            }
            [0x0f, opcode @ 0x80..=0x8f, a, b, c, d, ..] => {
                let displacement = i32::from_le_bytes([*a, *b, *c, *d]) as i64;
                back_edge(
                    &mut out,
                    &mut polls,
                    &starts,
                    at,
                    6,
                    displacement,
                    opcode & 15,
                    stack,
                )?;
                at += 6;
                continue;
            }
            [0x05, _, _, _, _, ..] => length = 5,
            // Only expose alignment, not a raw host stack pointer.
            [0x48, 0x89, 0xe0, 0x83, 0xe0, 0x0f, ..] => length = 6,
            [0x48, 0x83, 0xec, 8, ..] if stack == 0 => {
                stack = 8;
                length = 4;
            }
            [0x48, 0x83, 0xc4, 8, ..] if stack == 8 => {
                stack = 0;
                length = 4;
            }
            // Static TLS load at a bounded negative offset from the guest thread
            // pointer. Never emit native FS access or change the Windows FS/GS.
            [0x64, 0x48, 0x8b, 0x04, 0x25, a, b, c, d, ..] => {
                let offset = i32::from_le_bytes([*a, *b, *c, *d]);
                if !(-64..=-8).contains(&offset) {
                    return Err(Error::Range);
                }
                out.extend_from_slice(&[0x9c, 0x41, 0x53]); // save flags and r11
                if stack == 0 {
                    out.extend_from_slice(&[0x48, 0x8d, 0x64, 0x24, 0xf8]);
                }
                out.extend_from_slice(&[0x41, 0xbb]);
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&[0x48, 0xb8]);
                tls.push(out.len());
                out.extend_from_slice(&[0; 8]);
                out.extend_from_slice(&[0xff, 0xd0]);
                if stack == 0 {
                    out.extend_from_slice(&[0x48, 0x8d, 0x64, 0x24, 8]);
                }
                out.extend_from_slice(&[0x41, 0x5b, 0x9d]); // restore r11 and flags
                at += 9;
                continue;
            }
            // MOV rax <-> [guest RSP+disp8], within the 128-byte red zone.
            [0x48, op @ (0x89 | 0x8b), 0x44, 0x24, displacement, ..] => {
                let displacement = *displacement as i8 as i32;
                if !(-128..=-8).contains(&displacement) {
                    return Err(Error::Stack);
                }
                out.extend_from_slice(&[0x48, *op, 0x84, 0x24]);
                out.extend_from_slice(&(displacement + 128).to_le_bytes());
                at += 5;
                continue;
            }
            // RIP-relative call through a loader-resolved, pinned import slot.
            [0xff, 0x15, a, b, c, d, ..] if import_admitted(stack) => {
                let next = address.0.checked_add(at as u64 + 6).ok_or(Error::Range)?;
                let slot = next
                    .checked_add_signed(i32::from_le_bytes([*a, *b, *c, *d]) as i64)
                    .ok_or(Error::Range)?;
                let site = import(GuestVa(slot), GuestVa(next))?;
                // mov r10d, site; mov r11, imm64; call r11.
                out.extend_from_slice(&[0x41, 0xba]);
                out.extend_from_slice(&site.to_le_bytes());
                out.extend_from_slice(&[0x49, 0xbb]);
                imports.push(out.len());
                out.extend_from_slice(&[0; 8]);
                out.extend_from_slice(&[0x41, 0xff, 0xd3]);
                import_poll(&mut out, &mut polls);
                at += 6;
                continue;
            }
            // PXOR xmmN,xmmN: SysV permits all XMM registers to be clobbered.
            [0x66, 0x0f, 0xef, operand, ..]
                if *operand >= 0xc0 && (*operand >> 3 & 7) == (*operand & 7) =>
            {
                length = 4
            }
            [0x66, 0x45, 0x0f, 0xef, operand, ..]
                if *operand >= 0xc0 && (*operand >> 3 & 7) == (*operand & 7) =>
            {
                length = 5
            }
            _ => return Err(Error::UnsupportedInstruction),
        }
        out.extend_from_slice(&tail[..length]);
        at += length;
    }
    Err(Error::Stack) // no final RET, including truncated instructions
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_dangerous_truncated_and_unbalanced_code() {
        for bytes in [
            &[0x0f, 0x05, 0xc3][..],
            &[0x64, 0x48, 0x8b, 0, 0xc3],
            &[0xeb, 0xfe],
            &[0x48, 0x89, 0xe0, 0xc3],
            &[0xb8, 1, 2],
            &[0x48, 0x83, 0xec, 8, 0xc3],
            &[0x48, 0x89, 0x44, 0x24, 0xff, 0xc3],
            &[0xc3, 0x90],
        ] {
            assert!(translate(bytes, GuestVa(0x10000), |_, _| Ok(0)).is_err());
        }
    }
    #[test]
    fn redzone_and_growth_are_bounded() {
        for size in [16, 256, 4096] {
            let mut bytes = vec![0x90; size - 1];
            bytes.push(0xc3);
            assert_eq!(
                translate(&bytes, GuestVa(0x10000), |_, _| Ok(0))
                    .unwrap()
                    .bytes
                    .len(),
                size + 16
            );
        }
        let out = translate(
            &[0x48, 0x89, 0x44, 0x24, 0x80, 0xc3],
            GuestVa(0x10000),
            |_, _| Ok(0),
        )
        .unwrap();
        assert_eq!(&out.bytes[8..16], &[0x48, 0x89, 0x84, 0x24, 0, 0, 0, 0]);
    }
    #[test]
    fn back_edges_land_on_the_target_start_after_one_poll() {
        // mov eax, 1; L: dec edi; jnz L (rel8 and rel32); ret.
        for jnz in [&[0x75, 0xfc][..], &[0x0f, 0x85, 0xf8, 0xff, 0xff, 0xff]] {
            let bytes = [&[0xb8, 1, 0, 0, 0, 0xff, 0xcf][..], jnz, &[0xc3]].concat();
            let out = translate(&bytes, GuestVa(0x10000), |_, _| Ok(0)).unwrap();
            // Prologue (8) and MOV (5): L starts at 13; DEC ends at 15.
            assert_eq!(&out.bytes[13..15], &[0xff, 0xcf]);
            // Fast path (19), then MOV RCX, R11 and PUSHFQ (4), then MOV R11, imm64.
            assert_eq!(out.polls, [15 + 23 + 2]);
            let end = out.bytes.len() - 9; // before the epilogue
            assert_eq!(&out.bytes[end - 6..end - 4], &[0x0f, 0x85]);
            let rel = i32::from_le_bytes(out.bytes[end - 4..end].try_into().unwrap());
            assert_eq!(end as i64 + rel as i64, 13);
        }
    }

    /// Every encoding form `translate` accepts, with the decoder's instruction
    /// lengths. The alignment query is one audited unit of two instructions.
    fn accepted() -> Vec<(Vec<u8>, Vec<u16>)> {
        let mut forms: Vec<(Vec<u8>, Vec<u16>)> = vec![
            (vec![0x90], vec![1]),
            (vec![0x05, 1, 2, 3, 4], vec![5]),
            (vec![0x48, 0x89, 0xe0, 0x83, 0xe0, 0x0f], vec![3, 3]),
        ];
        for opcode in [0xb8, 0xb9, 0xba, 0xbe, 0xbf] {
            forms.push((vec![opcode, 1, 2, 3, 4], vec![5]));
        }
        for opcode in [0xb8, 0xb9] {
            forms.push((vec![0x41, opcode, 1, 2, 3, 4], vec![6]));
        }
        for operand in [0xf8, 0xf0, 0xd0, 0xc7, 0xc6] {
            forms.push((vec![0x48, 0x89, operand], vec![3]));
        }
        for operand in [0xf8, 0xf0, 0xd0, 0xc8] {
            forms.push((vec![0x48, 0x01, operand], vec![3]));
        }
        for operand in [0xc0, 0xc8] {
            forms.push((vec![0x4c, 0x01, operand], vec![3]));
        }
        for operand in [0xc0, 0xd0] {
            forms.push((vec![0x48, 0x83, operand, 0x7f], vec![4]));
        }
        for offset in -64i32..=-8 {
            let mut bytes = vec![0x64, 0x48, 0x8b, 0x04, 0x25];
            bytes.extend_from_slice(&offset.to_le_bytes());
            forms.push((bytes, vec![9]));
        }
        for op in [0x89, 0x8b] {
            for displacement in -128i8..=-8 {
                forms.push((vec![0x48, op, 0x44, 0x24, displacement as u8], vec![5]));
            }
        }
        for register in 0..8u8 {
            let operand = 0xc0 | register << 3 | register;
            forms.push((vec![0x66, 0x0f, 0xef, operand], vec![4]));
            forms.push((vec![0x66, 0x45, 0x0f, 0xef, operand], vec![5]));
        }
        forms
    }

    #[test]
    fn decoder_agrees_with_every_accepted_encoding() {
        use crate::decode::{Flow, Traits, decode};
        let address = GuestVa(0x10000);
        let mut cases = accepted();
        // The stack adjustments and import call need a balanced frame.
        cases.push((
            vec![
                0x48, 0x83, 0xec, 8, 0xff, 0x15, 0xf0, 0xff, 0xff, 0xff, 0x48, 0x83, 0xc4, 8,
            ],
            vec![4, 6, 4],
        ));
        for (bytes, lengths) in &mut cases {
            bytes.push(0xc3);
            lengths.push(1);
        }
        assert_eq!(cases.len(), 3 + 5 + 2 + 5 + 4 + 2 + 2 + 57 + 242 + 16 + 1);
        for (bytes, lengths) in &cases {
            let mut slots = Vec::new();
            translate(bytes, address, |slot, _ret| {
                slots.push(slot);
                Ok(0)
            })
            .unwrap_or_else(|e| panic!("{bytes:02x?}: {e:?}"));
            let decoded = decode(address, bytes).unwrap();
            let got: Vec<u16> = decoded.iter().map(|d| d.length).collect();
            assert_eq!(&got, lengths, "{bytes:02x?}");
            assert_eq!(decoded.last().unwrap().flow, Flow::Return(0));
            // The decoder resolves the same import slot the auditor pinned.
            let rips: Vec<GuestVa> = decoded
                .iter()
                .filter(|d| d.flow == Flow::IndirectCall)
                .filter_map(|d| d.rip)
                .collect();
            assert_eq!(rips, slots, "{bytes:02x?}");
            let tls = bytes[0] == 0x64;
            assert_eq!(decoded[0].traits.contains(Traits::SEGMENT), tls);
        }
    }
}
