//! No unsafe parsing, decoding or guest address casts.
#![forbid(unsafe_code)]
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
}

/// O(B + F log F + I log H) time, O(B + F + I) metadata, for capped bytes B,
/// functions F, import calls I and memory mappings H. No guest control-flow walk.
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
        leases: Vec::new(),
        memory: memory.clone(),
    };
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
        let code = translate(&bytes, function.address, |slot| {
            let mapping = memory.resolve(ByteRange::new(slot, 8)?)?;
            let lease = memory.try_lease_read(mapping)?;
            let mut value = [0; 8];
            lease.read(slot, &mut value)?;
            if u64::from_le_bytes(value) != SERVICE.0 {
                return Err(Error::MissingImport);
            }
            plan.leases.push(lease);
            Ok(())
        })?;
        translated = translated
            .checked_add(code.bytes.len())
            .ok_or(Error::Limit)?;
        if translated > MAX_CODE_BYTES * 8 {
            return Err(Error::Limit);
        }
        plan.code.insert(function.address, code);
    }
    Ok(plan)
}

// Translated import calls contain a reserved eight-byte patch slot. It is filled
// only by the native backend with our own service bridge's address.
/// # Safety-usable invariant
///
/// A `Translation` is only built by `translate`. Its `bytes` are a function
/// made only of the encodings `translate` accepts, ending in one RET at stack
/// depth zero. Patch every `imports` slot with the address of an `Entry`-ABI
/// function and every `tls` slot with the address of `nw_exec_tls_load`, and
/// the bytes, entered at their first byte with the six-u64 SysV `Entry` ABI,
/// access only registers and a fixed-size stack frame below the entry RSP,
/// call only those patched targets, and return with RSP restored.
pub(crate) struct Translation {
    pub bytes: Vec<u8>,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub imports: Vec<usize>,
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub tls: Vec<usize>,
}

fn translate(
    bytes: &[u8],
    address: GuestVa,
    mut import: impl FnMut(GuestVa) -> Result<(), Error>,
) -> Result<Translation, Error> {
    // LEA preserves guest flags and reserves a full red zone above physical RSP.
    let mut out = vec![0x48, 0x8d, 0xa4, 0x24, 0x80, 0xff, 0xff, 0xff];
    let mut at = 0;
    let mut stack = 0;
    let mut imports = Vec::new();
    let mut tls = Vec::new();
    while at < bytes.len() {
        if out.len() > MAX_FUNCTION_BYTES * 8 - 64 {
            return Err(Error::Limit);
        }
        let tail = &bytes[at..];
        let length;
        match tail {
            [0xc3] if stack == 0 => {
                out.extend_from_slice(&[0x48, 0x8d, 0xa4, 0x24, 0x80, 0, 0, 0, 0xc3]);
                return Ok(Translation {
                    bytes: out,
                    imports,
                    tls,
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
            [0xff, 0x15, a, b, c, d, ..] if stack == 8 => {
                let next = address.0.checked_add(at as u64 + 6).ok_or(Error::Range)?;
                let slot = next
                    .checked_add_signed(i32::from_le_bytes([*a, *b, *c, *d]) as i64)
                    .ok_or(Error::Range)?;
                import(GuestVa(slot))?;
                out.extend_from_slice(&[0x49, 0xbb]);
                imports.push(out.len());
                out.extend_from_slice(&[0; 8]);
                out.extend_from_slice(&[0x41, 0xff, 0xd3]);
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
            assert!(translate(bytes, GuestVa(0x10000), |_| Ok(())).is_err());
        }
    }
    #[test]
    fn redzone_and_growth_are_bounded() {
        for size in [16, 256, 4096] {
            let mut bytes = vec![0x90; size - 1];
            bytes.push(0xc3);
            assert_eq!(
                translate(&bytes, GuestVa(0x10000), |_| Ok(()))
                    .unwrap()
                    .bytes
                    .len(),
                size + 16
            );
        }
        let out = translate(
            &[0x48, 0x89, 0x44, 0x24, 0x80, 0xc3],
            GuestVa(0x10000),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(&out.bytes[8..16], &[0x48, 0x89, 0x84, 0x24, 0, 0, 0, 0]);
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
            translate(bytes, address, |slot| {
                slots.push(slot);
                Ok(())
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
