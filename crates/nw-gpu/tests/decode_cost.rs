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
    decode::{Decoded, Error, Queue, decode, reg},
    pm4::op,
    type3_header,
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
    ALLOCATIONS.with(|c| c.set(c.get() + 1));
}

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

// SAFETY: every call forwards to `System` with the caller's arguments, so
// `System`'s guarantees hold; the counter doesn't touch the memory.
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

/// FNV-1a over the debug form, which spells out every decoded field.
fn digest(result: &Result<Decoded, Error>) -> u64 {
    format!("{result:?}")
        .bytes()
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

/// The one-shot decoder's output on 2,000 random authored submissions is
/// byte-for-byte what the decoder produced before #111 (digest recorded on
/// that revision), including every strict failure.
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

fn percentile(sorted: &[u64], p: usize) -> u64 {
    sorted[(sorted.len() - 1) * p / 100]
}

/// Prints ns per frame, packet and draw (p50/p95/p99 over repeated decodes
/// of the same frame) and heap allocations per frame.
#[test]
#[ignore = "benchmark; timing, not a correctness check"]
fn decode_benchmark() {
    let m = memory();
    println!(
        "| draws | packets | dwords | min frame | p50 frame | p95 | p99 | p50 ns/packet | p50 ns/draw | allocations/frame |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    for draws in [1_000, 4_000, 16_000] {
        let f = frame(draws);
        put(&m, BASE, &f.words);
        let len = f.words.len() as u32;
        let runs = 500;
        let mut times = Vec::with_capacity(runs);
        let mut allocs = 0;
        for _ in 0..runs {
            let before = allocations();
            let start = Instant::now();
            let d = decode(&m, Queue::Graphics, GuestVa(BASE), len).unwrap();
            let elapsed = start.elapsed().as_nanos() as u64;
            allocs = allocations() - before;
            std::hint::black_box(&d);
            times.push(elapsed);
        }
        times.sort_unstable();
        let p50 = percentile(&times, 50);
        println!(
            "| {} | {} | {} | {:.1} µs | {:.1} µs | {:.1} µs | {:.1} µs | {:.1} | {:.1} | {} |",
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
        );
        let _ = (f.dispatches, f.register_values);
    }
}
