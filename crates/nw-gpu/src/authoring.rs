//! Builders for self-authored PM4 fixtures in the subset [`crate::decode`]
//! accepts. Shared by this crate's tests and the Vulkan executor's tests;
//! every packet here is written from the public AMD packet layouts the
//! decoder documents, not captured from a title.

use crate::decode::reg;
use crate::ordered::reg as launch;
use crate::pm4::op;
use crate::type3_header;

/// `COMPUTE_SHADER_EN` and `FORCE_START_AT_000`.
pub const INITIATOR: u32 = 1 | 1 << 2;
/// `CS_W32_EN`.
pub const WAVE32: u32 = 1 << 15;
/// Bottom-of-pipe end-of-pipe release, event index 5.
pub const BOTTOM_OF_PIPE_EOP: u32 = 0x28 | 5 << 8;

pub fn packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let length = u32::try_from(payload.len() + 1).expect("authored packet length");
    let mut words = vec![type3_header(length, opcode, 0, false, false).expect("authored header")];
    words.extend_from_slice(payload);
    words
}

/// A packet with the header's shader-type bit set (compute).
pub fn compute_packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = packet(opcode, payload);
    words[0] |= 2;
    words
}

/// `SET_SH_REG` of consecutive registers from `offset`.
pub fn sh(offset: u32, values: &[u32]) -> Vec<u32> {
    let mut payload = vec![offset];
    payload.extend_from_slice(values);
    packet(op::SET_SH_REG, &payload)
}

/// `COMPUTE_PGM_RSRC2` with `user` user SGPRs, the workgroup-ID SGPRs
/// `ids` enabled, `tid` thread-ID VGPRs and `lds_blocks` 512-byte blocks.
pub const fn rsrc2(user: u32, ids: [bool; 3], tid: u32, lds_blocks: u32) -> u32 {
    user << 1
        | (ids[0] as u32) << 7
        | (ids[1] as u32) << 8
        | (ids[2] as u32) << 9
        | (tid - 1) << 11
        | lds_blocks << 15
}

/// The registers of one compute program: thread counts, its 256-byte
/// aligned address, RSRC1/2 and RSRC3 with no shared VGPRs.
pub fn compute_program(shader: u64, threads: [u32; 3], rsrc1: u32, rsrc2: u32) -> Vec<u32> {
    assert!(shader.is_multiple_of(256), "program address alignment");
    [
        sh(reg::COMPUTE_NUM_THREAD_X, &threads),
        sh(
            reg::COMPUTE_PGM_LO,
            &[(shader >> 8) as u32, (shader >> 40) as u32],
        ),
        sh(launch::COMPUTE_PGM_RSRC1, &[rsrc1, rsrc2]),
        sh(crate::waves::reg::COMPUTE_PGM_RSRC3, &[0]),
    ]
    .concat()
}

/// `COMPUTE_USER_DATA_*` from register 0.
pub fn user_data(words: &[u32]) -> Vec<u32> {
    sh(launch::COMPUTE_USER_DATA_0, words)
}

pub fn dispatch(groups: [u32; 3], wave32: bool) -> Vec<u32> {
    let initiator = INITIATOR | if wave32 { WAVE32 } else { 0 };
    packet(
        op::DISPATCH_DIRECT,
        &[groups[0], groups[1], groups[2], initiator],
    )
}

/// A compute-queue indirect dispatch reading three group counts at `args`.
pub fn dispatch_indirect(args: u64, wave32: bool) -> Vec<u32> {
    let initiator = INITIATOR | if wave32 { WAVE32 } else { 0 };
    compute_packet(
        op::DISPATCH_INDIRECT,
        &[args as u32, (args >> 32) as u32, initiator],
    )
}

/// `WRITE_DATA` of `words` to memory at `address`, incrementing.
pub fn write_data(address: u64, words: &[u32]) -> Vec<u32> {
    let mut payload = vec![5 << 8, address as u32, (address >> 32) as u32];
    payload.extend_from_slice(words);
    packet(op::WRITE_DATA, &payload)
}

/// `DMA_DATA` copying `bytes` from `src` to `dst`.
pub fn copy(src: u64, dst: u64, bytes: u32) -> Vec<u32> {
    packet(
        op::DMA_DATA,
        &[
            0,
            src as u32,
            (src >> 32) as u32,
            dst as u32,
            (dst >> 32) as u32,
            bytes,
        ],
    )
}

/// `DMA_DATA` filling `bytes` at `dst` with `value`.
pub fn fill(dst: u64, value: u32, bytes: u32) -> Vec<u32> {
    packet(
        op::DMA_DATA,
        &[2 << 29, value, 0, dst as u32, (dst >> 32) as u32, bytes],
    )
}

/// `RELEASE_MEM` writing the 32-bit `value` at `dst` after all prior work,
/// then interrupting.
pub fn release(dst: u64, value: u32) -> Vec<u32> {
    packet(
        op::RELEASE_MEM,
        &[
            BOTTOM_OF_PIPE_EOP,
            1 << 29 | 2 << 24,
            dst as u32,
            (dst >> 32) as u32,
            value,
            0,
            0,
        ],
    )
}

/// `WAIT_REG_MEM` until the dword at `address` equals `reference`.
pub fn wait_equal(address: u64, reference: u32) -> Vec<u32> {
    packet(
        op::WAIT_REG_MEM,
        &[
            1 << 4 | 3,
            address as u32,
            (address >> 32) as u32,
            reference,
            !0,
            10,
        ],
    )
}
