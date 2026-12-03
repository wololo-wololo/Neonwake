//! Decode cost (#111): authored frames with thousands of draws, heap
//! allocations counted per thread, and decoded output pinned to the
//! pre-#111 decoder.
//!
//! The benchmark is ignored, so it never runs in CI. Run it in release:
//!
//! `cargo test --release -p nw-gpu --test decode_cost -- --ignored --nocapture`
//!
//! Every fixture here is authored: register offsets and values are arbitrary
//! and no captured command buffer is used.
use nw_gpu::{
    decode::{Decoded, Decoder, Error, Op, Queue, Reason, RegSpace, decode, reg},
    pm4::op,
    type3_header, waves,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

/// Counts the calling thread's heap allocations (alloc, alloc_zeroed and
/// realloc). Thread-local, so tests running in parallel don't disturb it.
struct Counting;
thread_local! {
    // Const-initialized with no destructor: reading it never allocates.
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn count() {
    // GlobalAlloc must not unwind, including during TLS teardown. A missing
    // counter then affects only instrumentation, not System's allocation.
    let _ = ALLOCATIONS.try_with(increment);
}

fn increment(counter: &Cell<u64>) {
    counter.set(counter.get().wrapping_add(1));
}

#[test]
fn allocation_counter_wraps_without_unwinding() {
    // Test a local cell so a failing regression cannot leave the global
    // allocator's counter overflowing while the test runner reports it.
    let counter = Cell::new(u64::MAX);
    increment(&counter);
    assert_eq!(counter.get(), 0);
}

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

// SAFETY: all allocation/deallocation calls forward unchanged to System, so
// pointers, layouts and ownership stay within that allocator. Instrumentation
// uses const TLS without a destructor, handles unavailable TLS with try_with,
// and updates only a Cell with wrapping arithmetic: it cannot unwind, allocate
// recursively or touch the managed memory. No references to the Cell escape.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

const BASE: u64 = 0x40_0000_0000;
const SIZE: usize = 8 * 1024 * 1024;
/// Second buffer for calls, in the same mapping.
const CHILD: u64 = BASE + 0x40_0000;
/// Destination of authored WRITE_DATA packets.
const SCRATCH: u64 = BASE + 0x70_0000;
const INDICES: u64 = 0x80_0000_0000;
/// COMPUTE_SHADER_EN and FORCE_START_AT_000.
const INITIATOR: u32 = 1 | 1 << 2;

fn memory() -> Memory {
    let m = Memory::new(SIZE);
    let b = m.allocate(SIZE).unwrap();
    m.map(
        ByteRange::new(GuestVa(BASE), SIZE as u64).unwrap(),
        b,
        0,
        Protection::ReadWrite,
    )
    .unwrap();
    m
}

fn put(m: &Memory, address: u64, words: &[u32]) {
    if words.is_empty() {
        return;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.write_exact(GuestVa(address), &bytes).unwrap();
}

fn packet(out: &mut Vec<u32>, opcode: u32, payload: &[u32]) {
    out.push(type3_header(payload.len() as u32 + 1, opcode, 0, false, false).unwrap());
    out.extend_from_slice(payload);
}

fn set(out: &mut Vec<u32>, opcode: u32, offset: u32, values: &[u32]) {
    out.push(type3_header(values.len() as u32 + 2, opcode, 0, false, false).unwrap());
    out.push(offset);
    out.extend_from_slice(values);
}

fn compute_state(out: &mut Vec<u32>) {
    set(out, op::SET_SH_REG, reg::COMPUTE_NUM_THREAD_X, &[64, 1, 1]);
    set(out, op::SET_SH_REG, reg::COMPUTE_PGM_LO, &[0x1234_5600, 0]);
}

/// Shape of an authored frame: how many draws, and how often state changes.
pub struct Frame {
    pub draws: u32,
    pub packets: u64,
    pub dispatches: u64,
    pub register_values: u64,
    pub words: Vec<u32>,
}

impl Frame {
    fn draws_and_dispatches(&self) -> u64 {
        u64::from(self.draws) + self.dispatches
    }
}

/// One authored frame. Each draw sets four per-draw user-data registers;
/// blend state changes every 4th draw, the viewport every 16th, the pixel
/// shader every 64th, and every 32nd draw is followed by a dispatch.
fn frame(draws: u32) -> Frame {
    let mut w = Vec::new();
    let mut packets = 0u64;
    let mut values = 0u64;
    let mut dispatches = 0u64;
    packet(&mut w, op::INDEX_TYPE, &[0]);
    packet(&mut w, op::NUM_INSTANCES, &[1]);
    compute_state(&mut w);
    packets += 4;
    values += 5;
    for i in 0..draws {
        // SPI_SHADER_USER_DATA_PS_0..3.
        set(&mut w, op::SET_SH_REG, 0x0C, &[i, i ^ 0x55, i << 4, 7]);
        packets += 1;
        values += 4;
        if i % 4 == 0 {
            // CB_BLEND0_CONTROL.
            set(&mut w, op::SET_CONTEXT_REG, 0x1E0, &[i / 4 % 3]);
            packets += 1;
            values += 1;
        }
        if i % 16 == 0 {
            // PA_CL_VPORT_XSCALE..ZOFFSET.
            set(&mut w, op::SET_CONTEXT_REG, 0x10F, &[i, 2, 3, 4, 5, 6]);
            packets += 1;
            values += 6;
        }
        if i % 64 == 0 {
            // SPI_SHADER_PGM_LO/HI_PS.
            set(&mut w, op::SET_SH_REG, 0x08, &[0x10_0000 + i / 64, 0]);
            packets += 1;
            values += 2;
        }
        let index = INDICES + u64::from(i) * 64;
        packet(
            &mut w,
            op::DRAW_INDEX_2,
            &[32, index as u32, (index >> 32) as u32, 3 + i % 29, 0],
        );
        packets += 1;
        if i % 32 == 31 {
            packet(&mut w, op::DISPATCH_DIRECT, &[i % 7 + 1, 1, 1, INITIATOR]);
            packets += 1;
            dispatches += 1;
        }
    }
    Frame {
        draws,
        packets,
        dispatches,
        register_values: values,
        words: w,
    }
}

/// xorshift64, deterministic across platforms.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// A random authored submission: register writes in every space, index and
/// instance state, draws, dispatches, writes, clears and NOPs, sometimes
/// calling a child buffer first and sometimes ending in a packet the decoder
/// rejects. Returns the root and child words.
fn random_submission(rng: &mut Rng, queue: Queue) -> (Vec<u32>, Vec<u32>) {
    let mut root = Vec::new();
    let mut child = Vec::new();
    if rng.next(3) == 0 {
        set(&mut child, op::SET_SH_REG, 0x4C, &[rng.next(9) as u32]);
        packet(&mut child, op::NOP, &[]);
        let control = child.len() as u32
            | match queue {
                Queue::Graphics => 0,
                Queue::Compute => 1 << 23,
            };
        packet(
            &mut root,
            op::INDIRECT_BUFFER,
            &[CHILD as u32, (CHILD >> 32) as u32, control],
        );
    }
    let graphics = queue == Queue::Graphics;
    if graphics && rng.next(4) != 0 {
        packet(&mut root, op::INDEX_TYPE, &[rng.next(3) as u32]);
        packet(&mut root, op::NUM_INSTANCES, &[1]);
    }
    if rng.next(4) != 0 {
        compute_state(&mut root);
    }
    let mut written = 0u64;
    for _ in 0..rng.next(40) {
        match rng.next(13) {
            0 => {
                let n = 1 + rng.next(4) as u32;
                let offset = rng.next(u64::from(0x400 - n)) as u32;
                let values: Vec<u32> = (0..n).map(|_| rng.next(4) as u32).collect();
                set(&mut root, op::SET_SH_REG, offset, &values);
            }
            1 if graphics => {
                let n = 1 + rng.next(6) as u32;
                let offset = rng.next(u64::from(0x400 - n)) as u32;
                let values: Vec<u32> = (0..n).map(|_| rng.next(4) as u32).collect();
                set(&mut root, op::SET_CONTEXT_REG, offset, &values);
            }
            2 => set(
                &mut root,
                op::SET_CONFIG_REG,
                rng.next(0xC00) as u32,
                &[rng.next(3) as u32],
            ),
            3 => set(
                &mut root,
                op::SET_UCONFIG_REG,
                rng.next(0x4000) as u32,
                &[rng.next(3) as u32],
            ),
            4 => compute_state(&mut root),
            5 => packet(
                &mut root,
                op::DISPATCH_DIRECT,
                &[1 + rng.next(3) as u32, 1, 1, INITIATOR],
            ),
            6 if graphics => packet(&mut root, op::INDEX_TYPE, &[rng.next(3) as u32]),
            7 if graphics => packet(&mut root, op::NUM_INSTANCES, &[1 + rng.next(2) as u32]),
            8 if graphics => packet(&mut root, op::DRAW_INDEX_AUTO, &[rng.next(9) as u32, 2]),
            9 if graphics => {
                let base = INDICES + rng.next(64) * 4;
                packet(
                    &mut root,
                    op::DRAW_INDEX_2,
                    &[8, base as u32, (base >> 32) as u32, rng.next(9) as u32, 0],
                );
            }
            10 => {
                let dst = SCRATCH + written;
                written += 8;
                packet(
                    &mut root,
                    op::WRITE_DATA,
                    &[5 << 8, dst as u32, (dst >> 32) as u32, 1, 2],
                );
            }
            11 if graphics => packet(&mut root, op::CLEAR_STATE, &[0]),
            _ => packet(&mut root, op::NOP, &[rng.next(5) as u32]),
        }
    }
    if rng.next(8) == 0 {
        // Strict failure: an opcode outside the subset.
        packet(&mut root, op::COND_EXEC, &[0, 0, 0, 0]);
    }
    if root.is_empty() {
        packet(&mut root, op::NOP, &[]);
    }
    (root, child)
}

/// FNV-1a over the debug form of fields present in the pre-#111 reference.
fn digest(result: &Result<Decoded, Error>) -> u64 {
    // The reference predates the shared-VGPR field. Preserve every other
    // byte of the old representation. The same seed can write RSRC3.
    let debug = format!("{result:?}");
    let mut parts = debug.split(", shared_vgprs: ");
    let first = parts.next().expect("debug text");
    let rest = parts.map(|part| {
        part.strip_prefix("None")
            .or_else(|| {
                part.strip_prefix("Some(")
                    .and_then(|value| value.split_once(')').map(|(_, suffix)| suffix))
            })
            .expect("shared-VGPR Option in the debug representation")
    });
    std::iter::once(first)
        .chain(rest)
        .flat_map(str::bytes)
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        })
}

fn submissions(seed: u64, count: usize) -> Vec<(Queue, Vec<u32>, Vec<u32>)> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let queue = if rng.next(4) == 0 {
                Queue::Compute
            } else {
                Queue::Graphics
            };
            let (root, child) = random_submission(&mut rng, queue);
            (queue, root, child)
        })
        .collect()
}

/// The digest of every random submission's result, combined in order.
fn corpus_digest(results: impl Iterator<Item = Result<Decoded, Error>>) -> (u64, usize, usize) {
    let mut ok = 0;
    let mut failed = 0;
    let combined = results.fold(0u64, |h, r| {
        if r.is_ok() {
            ok += 1;
        } else {
            failed += 1;
        }
        h.rotate_left(7) ^ digest(&r)
    });
    (combined, ok, failed)
}

/// The legacy fields and strict failures from 2,000 authored submissions
/// match the recorded pre-#111 decoder.
#[test]
fn output_matches_the_pre_111_decoder() {
    let m = memory();
    let corpus = submissions(0x9E37_79B9_7F4A_7C15, 2000);
    let results = corpus.iter().map(|(queue, root, child)| {
        put(&m, CHILD, child);
        put(&m, BASE, root);
        decode(&m, *queue, GuestVa(BASE), root.len() as u32)
    });
    let (combined, ok, failed) = corpus_digest(results);
    println!("digest {combined:#018x}, {ok} decoded, {failed} rejected");
    assert_eq!((combined, ok, failed), PRE_111_DIGEST);
}

/// Recorded with the decoder of origin/main before #111.
const PRE_111_DIGEST: (u64, usize, usize) = (0xe2dc_065e_7a66_6ea5, 1344, 656);

/// A reused `Decoder` gives every random submission exactly the one-shot
/// result, and the same pipeline keys as a fresh decoder: no state carries
/// over between submissions, including after strict failures.
#[test]
fn reused_decoder_matches_one_shot_decoding() {
    let m = memory();
    let mut reused = Decoder::new();
    let mut keyed = 0;
    for (queue, root, child) in submissions(0x9E37_79B9_7F4A_7C15, 2000) {
        put(&m, CHILD, &child);
        put(&m, BASE, &root);
        let len = root.len() as u32;
        let one_shot = decode(&m, queue, GuestVa(BASE), len);
        let mut fresh = Decoder::new();
        let fresh_result = fresh.decode(&m, queue, GuestVa(BASE), len).cloned();
        assert_eq!(fresh_result, one_shot);
        assert_eq!(
            reused.decode(&m, queue, GuestVa(BASE), len).cloned(),
            one_shot
        );
        assert_eq!(reused.stats().packets, fresh.stats().packets);
        if one_shot.is_ok() {
            assert_eq!(reused.pipeline_keys(), fresh.pipeline_keys());
            keyed += reused.pipeline_keys().len();
        }
    }
    assert!(keyed > 1000, "{keyed}");
}

#[test]
fn shared_vgpr_state_survives_context_clear_and_resets_per_submission() {
    let m = memory();
    let mut reused = Decoder::new();
    let register = waves::reg::COMPUTE_PGM_RSRC3;
    for (raw, expected) in [
        (Some(0), Some(0)),
        (Some(0xFFFF_FFF5), Some(5)),
        (None, None),
    ] {
        let mut words = Vec::new();
        compute_state(&mut words);
        if let Some(value) = raw {
            set(&mut words, op::SET_SH_REG, register, &[value]);
        }
        packet(&mut words, op::CLEAR_STATE, &[0]);
        packet(
            &mut words,
            op::DISPATCH_DIRECT,
            &[1, 1, 1, INITIATOR | 1 << 15],
        );
        put(&m, BASE, &words);
        let len = words.len() as u32;
        let one_shot = decode(&m, Queue::Graphics, GuestVa(BASE), len).unwrap();
        assert!(matches!(
            &one_shot.commands.last().unwrap().op,
            Op::Dispatch {
                wave32: true,
                shared_vgprs,
                ..
            } if *shared_vgprs == expected
        ));
        assert_eq!(
            reused
                .decode(&m, Queue::Graphics, GuestVa(BASE), len)
                .unwrap(),
            &one_shot
        );
        assert_eq!(reused.register(RegSpace::Sh, register), raw);
    }
}

/// Linked buffers, one after another in the same mapping.
const LINKED: [u64; 4] = [CHILD, CHILD + 0x1000, CHILD + 0x2000, CHILD + 0x3000];
/// Indirect arguments and index data, never written by the fixtures.
const ARGS: u64 = BASE + 0x60_0000;

fn link(out: &mut Vec<u32>, queue: Queue, address: u64, dwords: u32, chain: bool) {
    let valid = match queue {
        Queue::Graphics => 0,
        Queue::Compute => 1 << 23,
    };
    let control = dwords | valid | u32::from(chain) << 20;
    packet(
        out,
        op::INDIRECT_BUFFER,
        &[address as u32, (address >> 32) as u32, control],
    );
}

/// State, memory writes and indirect-argument setup, valid on `queue`.
fn state_ops(rng: &mut Rng, queue: Queue, out: &mut Vec<u32>, written: &mut u64) {
    let graphics = queue == Queue::Graphics;
    for _ in 0..rng.next(8) {
        match rng.next(9) {
            0 => set(
                out,
                op::SET_SH_REG,
                rng.next(0x3F0) as u32,
                &[rng.next(3) as u32],
            ),
            1 if graphics => set(
                out,
                op::SET_CONTEXT_REG,
                rng.next(0x3F0) as u32,
                &[rng.next(3) as u32, 1],
            ),
            2 => compute_state(out),
            3 if graphics => {
                packet(out, op::INDEX_TYPE, &[rng.next(3) as u32]);
                packet(out, op::NUM_INSTANCES, &[1]);
                packet(out, op::INDEX_BASE, &[ARGS as u32, (ARGS >> 32) as u32]);
                packet(out, op::INDEX_BUFFER_SIZE, &[1 + rng.next(8) as u32]);
            }
            4 if graphics => packet(
                out,
                op::SET_BASE,
                &[1, ARGS as u32 + 4 * rng.next(4) as u32, (ARGS >> 32) as u32],
            ),
            5 => {
                let dst = SCRATCH + *written;
                *written += 16;
                packet(
                    out,
                    op::DMA_DATA,
                    &[
                        0,
                        ARGS as u32,
                        (ARGS >> 32) as u32,
                        dst as u32,
                        (dst >> 32) as u32,
                        16,
                    ],
                );
            }
            6 => {
                let dst = SCRATCH + *written;
                *written += 8;
                packet(
                    out,
                    op::RELEASE_MEM,
                    &[
                        0x28 | 5 << 8,
                        1 << 29,
                        dst as u32,
                        (dst >> 32) as u32,
                        7,
                        0,
                        0,
                    ],
                );
            }
            _ => packet(out, op::NOP, &[]),
        }
    }
}

/// Draws and dispatches, direct and indirect, valid on `queue`.
fn work_ops(rng: &mut Rng, queue: Queue, out: &mut Vec<u32>) {
    for _ in 0..rng.next(6) {
        match (rng.next(4), queue) {
            (0, Queue::Graphics) => packet(out, op::DRAW_INDEX_AUTO, &[3, 2]),
            (1, Queue::Graphics) => packet(out, op::DRAW_INDIRECT, &[0, 0, 0, 2]),
            (2, Queue::Graphics) => packet(out, op::DRAW_INDEX_INDIRECT, &[0, 0, 0, 0]),
            (_, Queue::Compute) if rng.next(2) == 0 => packet(
                out,
                op::DISPATCH_INDIRECT,
                &[ARGS as u32, (ARGS >> 32) as u32, INITIATOR],
            ),
            _ => packet(out, op::DISPATCH_DIRECT, &[1, 2, 1, INITIATOR]),
        }
    }
}

/// A submission whose root calls or chains into up to four linked buffers,
/// which may themselves call (rejected: too deep) or chain. Returns every
/// buffer with its address, the root first.
fn linked_submission(rng: &mut Rng, queue: Queue) -> Vec<(u64, Vec<u32>)> {
    let mut written = 0;
    let mut buffers = vec![(0, Vec::new()); LINKED.len()];
    for i in (0..LINKED.len()).rev() {
        let mut w = Vec::new();
        state_ops(rng, queue, &mut w, &mut written);
        if i + 1 < LINKED.len() && rng.next(2) == 0 {
            let target = i + 1 + rng.next((LINKED.len() - i - 1) as u64) as usize;
            let dwords = buffers[target].1.len() as u32;
            link(&mut w, queue, LINKED[target], dwords, rng.next(3) != 0);
        }
        if w.is_empty() {
            packet(&mut w, op::NOP, &[]);
        }
        buffers[i] = (LINKED[i], w);
    }
    let mut root = Vec::new();
    state_ops(rng, queue, &mut root, &mut written);
    let target = rng.next(LINKED.len() as u64) as usize;
    let dwords = buffers[target].1.len() as u32;
    link(&mut root, queue, LINKED[target], dwords, rng.next(4) == 0);
    work_ops(rng, queue, &mut root);
    buffers.insert(0, (BASE, root));
    buffers
}

/// As above, on submissions with chains, calls from called buffers, indirect
/// draws and dispatches, DMA and releases, so the per-level word buffers are
/// reused across chains, calls and submissions.
#[test]
fn reused_decoder_matches_one_shot_on_linked_buffers() {
    let m = memory();
    put(&m, ARGS, &[3, 1, 0, 0, 0, 0, 0, 0]);
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    let mut reused = Decoder::new();
    let (mut ok, mut linked, mut keyed) = (0, 0, 0);
    for _ in 0..2000 {
        let queue = if rng.next(3) == 0 {
            Queue::Compute
        } else {
            Queue::Graphics
        };
        let buffers = linked_submission(&mut rng, queue);
        for (address, words) in &buffers {
            put(&m, *address, words);
        }
        let len = buffers[0].1.len() as u32;
        let one_shot = decode(&m, queue, GuestVa(BASE), len);
        let mut fresh = Decoder::new();
        assert_eq!(
            fresh.decode(&m, queue, GuestVa(BASE), len).cloned(),
            one_shot
        );
        assert_eq!(
            reused.decode(&m, queue, GuestVa(BASE), len).cloned(),
            one_shot
        );
        assert_eq!(reused.pipeline_keys(), fresh.pipeline_keys());
        if let Ok(d) = &one_shot {
            ok += 1;
            linked += usize::from(d.buffers.len() > 2);
            keyed += reused.pipeline_keys().len();
        } else {
            assert!(reused.pipeline_keys().is_empty());
        }
    }
    assert!(
        ok > 500 && linked > 200 && keyed > 500,
        "{ok} {linked} {keyed}"
    );
}

/// Decision: every submission starts with no register written. A dispatch
/// whose program registers were set only by an earlier submission fails
/// with `MissingState`, as with one-shot decoding.
#[test]
fn register_state_does_not_carry_over() {
    let m = memory();
    let mut d = Decoder::new();
    let mut with_state = Vec::new();
    compute_state(&mut with_state);
    packet(&mut with_state, op::DISPATCH_DIRECT, &[1, 1, 1, INITIATOR]);
    put(&m, BASE, &with_state);
    d.decode(&m, Queue::Compute, GuestVa(BASE), with_state.len() as u32)
        .unwrap();
    assert_eq!(
        d.register(RegSpace::Sh, reg::COMPUTE_PGM_LO),
        Some(0x1234_5600)
    );
    let mut without = Vec::new();
    packet(&mut without, op::DISPATCH_DIRECT, &[1, 1, 1, INITIATOR]);
    put(&m, BASE, &without);
    let error = d
        .decode(&m, Queue::Compute, GuestVa(BASE), without.len() as u32)
        .unwrap_err();
    assert_eq!(
        error.reason,
        Reason::MissingState {
            what: "COMPUTE_PGM_LO"
        }
    );
    assert_eq!(d.register(RegSpace::Sh, reg::COMPUTE_PGM_LO), None);
    assert_eq!(d.register(RegSpace::Sh, 0x400), None);
}

fn graphics_keys(m: &Memory, d: &mut Decoder, words: &[u32]) -> Vec<u64> {
    put(m, BASE, words);
    d.decode(m, Queue::Graphics, GuestVa(BASE), words.len() as u32)
        .unwrap();
    d.pipeline_keys().iter().map(|k| k.key).collect()
}

/// Decisions: the key covers every graphics register, user data included,
/// and `CLEAR_STATE` makes context registers unwritten rather than guessing
/// their defaults, so a cleared register keys like one never written and
/// unlike a written zero. Compute registers don't affect a draw's key.
#[test]
fn draw_keys_follow_register_state() {
    let m = memory();
    let mut d = Decoder::new();
    let mut w = Vec::new();
    packet(&mut w, op::NUM_INSTANCES, &[1]);
    let draw = |w: &mut Vec<u32>| packet(w, op::DRAW_INDEX_AUTO, &[3, 2]);
    draw(&mut w); // 0: nothing written
    set(&mut w, op::SET_CONTEXT_REG, 0x1E0, &[0]);
    draw(&mut w); // 1: blend written as zero
    set(&mut w, op::SET_SH_REG, reg::COMPUTE_PGM_LO, &[5]);
    draw(&mut w); // 2: compute register only
    set(&mut w, op::SET_SH_REG, 0x0C, &[1]);
    draw(&mut w); // 3: user data
    set(&mut w, op::SET_SH_REG, 0x0C, &[1]);
    draw(&mut w); // 4: same value again
    packet(&mut w, op::CLEAR_STATE, &[0]);
    draw(&mut w); // 5: context cleared, user data kept
    let keys = graphics_keys(&m, &mut d, &w);
    assert_ne!(keys[0], keys[1]);
    assert_eq!(keys[1], keys[2]);
    assert_ne!(keys[2], keys[3]);
    assert_eq!(keys[3], keys[4]);
    assert_eq!(d.register(RegSpace::Context, 0x1E0), None);
    assert_eq!(d.register(RegSpace::Sh, 0x0C), Some(1));
    // Cleared blend keys as never written: same as user data alone.
    let mut only_user_data = Vec::new();
    packet(&mut only_user_data, op::NUM_INSTANCES, &[1]);
    set(
        &mut only_user_data,
        op::SET_SH_REG,
        reg::COMPUTE_PGM_LO,
        &[5],
    );
    set(&mut only_user_data, op::SET_SH_REG, 0x0C, &[1]);
    draw(&mut only_user_data);
    assert_eq!(graphics_keys(&m, &mut d, &only_user_data), [keys[5]]);
    assert_eq!(d.pipeline_keys()[0].command, 2);
}

/// Every space reaches the shadow. Config and uconfig registers change both
/// keys; context registers change only a draw's key, and compute registers
/// only a dispatch's.
#[test]
fn every_space_feeds_the_keys_it_affects() {
    let m = memory();
    let mut d = Decoder::new();
    let mut w = Vec::new();
    packet(&mut w, op::NUM_INSTANCES, &[1]);
    compute_state(&mut w);
    let both = |w: &mut Vec<u32>| {
        packet(w, op::DRAW_INDEX_AUTO, &[3, 2]);
        packet(w, op::DISPATCH_DIRECT, &[1, 1, 1, INITIATOR]);
    };
    both(&mut w);
    set(&mut w, op::SET_UCONFIG_REG, 0x242, &[4]); // VGT_PRIMITIVE_TYPE
    both(&mut w);
    set(&mut w, op::SET_CONFIG_REG, 0x10, &[4]);
    both(&mut w);
    set(&mut w, op::SET_CONTEXT_REG, 0x1E0, &[4]);
    both(&mut w);
    set(&mut w, op::SET_SH_REG, 0x240, &[4]); // COMPUTE_USER_DATA_0
    both(&mut w);
    // The decoder fetches no more buffers after shader work, so one buffer
    // carries all five steps.
    put(&m, BASE, &w);
    d.decode(&m, Queue::Graphics, GuestVa(BASE), w.len() as u32)
        .unwrap();
    let keys: Vec<u64> = d.pipeline_keys().iter().map(|k| k.key).collect();
    let (draws, dispatches): (Vec<_>, Vec<_>) = (
        keys.iter().step_by(2).collect(),
        keys.iter().skip(1).step_by(2).collect(),
    );
    let changed = |k: &[&u64]| k.windows(2).map(|p| p[0] != p[1]).collect::<Vec<_>>();
    assert_eq!(changed(&draws), [true, true, true, false]);
    assert_eq!(changed(&dispatches), [true, true, false, true]);
    assert_eq!(d.register(RegSpace::Uconfig, 0x242), Some(4));
    assert_eq!(d.register(RegSpace::Config, 0x10), Some(4));
}

/// The counters of an authored frame are exact, and each draw rehashes only
/// the groups its packets changed: the pixel user data every draw, blend
/// every 4th, the viewport every 16th and the pixel program every 64th, plus
/// the compute program once, at the first draw.
#[test]
fn frame_counters_are_exact() {
    let m = memory();
    let mut d = Decoder::new();
    for draws in [1, 100, 1_000] {
        let f = frame(draws);
        put(&m, BASE, &f.words);
        d.decode(&m, Queue::Graphics, GuestVa(BASE), f.words.len() as u32)
            .unwrap();
        let s = d.stats();
        assert_eq!(s.packets, f.packets);
        assert_eq!(s.draws, u64::from(draws));
        assert_eq!(s.dispatches, f.dispatches);
        assert_eq!(s.register_writes, f.register_values);
        assert_eq!((s.buffers, s.dwords), (1, f.words.len() as u64));
        let every = |n: u32| u64::from(draws.div_ceil(n));
        assert_eq!(
            s.groups_rehashed,
            every(1) + every(4) + every(16) + every(64) + 1
        );
        assert_eq!(d.pipeline_keys().len() as u64, f.draws_and_dispatches());
    }
}

/// Decoding register writes, draws and dispatches allocates nothing in
/// steady state: once a decoder has seen a frame, decoding it again costs a
/// fixed number of allocations per submission (the memory snapshot and its
/// hazard sets), the same for 1,000 and 16,000 draws, and no buffer grows.
#[test]
fn steady_state_decoding_does_not_allocate_per_packet() {
    let m = memory();
    let mut d = Decoder::new();
    let mut per_frame = Vec::new();
    for draws in [16_000, 1_000, 4_000, 16_000] {
        let f = frame(draws);
        put(&m, BASE, &f.words);
        let len = f.words.len() as u32;
        d.decode(&m, Queue::Graphics, GuestVa(BASE), len).unwrap();
        let before = allocations();
        d.decode(&m, Queue::Graphics, GuestVa(BASE), len).unwrap();
        per_frame.push(allocations() - before);
        assert_eq!(d.stats().buffer_growths, 0);
    }
    assert!(
        per_frame.iter().all(|&n| n == per_frame[0]),
        "{per_frame:?}"
    );
    println!("allocations per steady-state frame: {per_frame:?}");
    assert_eq!(per_frame[0], STEADY_ALLOCATIONS);
    // A first decode grows each reused buffer O(log n) times.
    let mut cold = Decoder::new();
    let f = frame(1_000);
    put(&m, BASE, &f.words);
    cold.decode(&m, Queue::Graphics, GuestVa(BASE), f.words.len() as u32)
        .unwrap();
    assert!(cold.stats().buffer_growths > 0);
}

/// Allocations of one steady-state submission of a single buffer with no
/// writes: the mapping snapshot, the span list, and one node each of the
/// lease map, the fetched-backing map and that backing's interval set. A
/// tripwire: the property is that the count doesn't grow with the frame,
/// asserted above, but a change here (including in how std's maps allocate)
/// should be looked at.
const STEADY_ALLOCATIONS: u64 = 5;

fn percentile(sorted: &[u64], p: usize) -> u64 {
    sorted[(sorted.len() - 1) * p / 100]
}

/// Prints ns per frame, packet and draw (p50/p95/p99 over repeated decodes
/// of the same frame) and heap allocations per frame, for one-shot
/// `decode` and a reused `Decoder`.
#[test]
#[ignore = "benchmark; timing, not a correctness check"]
fn decode_benchmark() {
    let m = memory();
    println!(
        "| mode | draws | packets | dwords | min frame | p50 frame | p95 | p99 | p50 ns/packet | p50 ns/draw | allocations/frame | groups rehashed/draw |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let mut reused = Decoder::new();
    for draws in [1_000, 4_000, 16_000] {
        let f = frame(draws);
        put(&m, BASE, &f.words);
        let len = f.words.len() as u32;
        for mode in ["one-shot", "reused"] {
            let runs = 500;
            // Untimed warm-up, so the heap and caches settle first.
            for _ in 0..50 {
                if mode == "reused" {
                    reused
                        .decode(&m, Queue::Graphics, GuestVa(BASE), len)
                        .unwrap();
                } else {
                    decode(&m, Queue::Graphics, GuestVa(BASE), len).unwrap();
                }
            }
            let mut times = Vec::with_capacity(runs);
            let mut allocs = 0;
            for _ in 0..runs {
                let before = allocations();
                let start = Instant::now();
                // The one-shot output is dropped after timing, as in the
                // pre-#111 benchmark: decode cost, not deallocation.
                let mut one_shot = None;
                if mode == "reused" {
                    std::hint::black_box(reused.decode(&m, Queue::Graphics, GuestVa(BASE), len))
                        .unwrap();
                } else {
                    one_shot = Some(decode(&m, Queue::Graphics, GuestVa(BASE), len).unwrap());
                }
                let elapsed = start.elapsed().as_nanos() as u64;
                allocs = allocations() - before;
                std::hint::black_box(one_shot);
                times.push(elapsed);
            }
            times.sort_unstable();
            let p50 = percentile(&times, 50);
            println!(
                "| {mode} | {} | {} | {} | {:.1} µs | {:.1} µs | {:.1} µs | {:.1} µs | {:.1} | {:.1} | {} | {} |",
                f.draws,
                f.packets,
                f.words.len(),
                times[0] as f64 / 1e3,
                p50 as f64 / 1e3,
                percentile(&times, 95) as f64 / 1e3,
                percentile(&times, 99) as f64 / 1e3,
                p50 as f64 / f.packets as f64,
                p50 as f64 / f64::from(f.draws),
                allocs,
                if mode == "reused" {
                    format!(
                        "{:.2}",
                        reused.stats().groups_rehashed as f64 / f64::from(f.draws)
                    )
                } else {
                    "-".into()
                },
            );
        }
    }
}

/// Decision: one-shot `decode` can't return keys, so it builds no shadow
/// register file and no key list. It allocates exactly one block less than a
/// fresh `Decoder` (the shadow) and, on a frame, as many times as before #111.
#[test]
fn one_shot_decoding_builds_no_shadow() {
    let m = memory();
    let mut w = Vec::new();
    packet(&mut w, op::NOP, &[]);
    put(&m, BASE, &w);
    let before = allocations();
    decode(&m, Queue::Graphics, GuestVa(BASE), 1).unwrap();
    let one_shot = allocations() - before;
    let before = allocations();
    Decoder::new()
        .decode(&m, Queue::Graphics, GuestVa(BASE), 1)
        .unwrap();
    assert_eq!(one_shot + 1, allocations() - before);
    for (draws, pre_111) in [(1_000, 32), (4_000, 36), (16_000, 40)] {
        let f = frame(draws);
        put(&m, BASE, &f.words);
        let before = allocations();
        decode(&m, Queue::Graphics, GuestVa(BASE), f.words.len() as u32).unwrap();
        assert_eq!(allocations() - before, pre_111, "{draws} draws");
    }
}
