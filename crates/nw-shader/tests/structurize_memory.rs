//! Peak heap of structurizing hostile loop nests. This binary counts every
//! allocation, so it holds a single test.

use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use nw_shader::cfg::CfgError;
use nw_shader::cfg::structurize::MAX_LOWERED_VALUES;
use nw_shader::memory::{self, Error, Snapshot};
use nw_shader::testing::asm::{LITERAL, inline_u32, sop1, sop2};
use nw_shader::translate::{TranslateError, TranslateOptions};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Relaxed) + bytes;
    PEAK.fetch_max(live, Relaxed);
}

// SAFETY: every call forwards to `System` with the caller's arguments, so
// `System`'s guarantees hold; the counters don't touch the memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        grow(size);
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const S_NOP: u32 = 0xbf80_0000;
const S_ENDPGM: u32 = 0xbf81_0000;
const S_CBRANCH_SCC1: u32 = 0xbf85_0000;
/// Byte offset the jump-table entries are subtracted from.
const BASE: i32 = 0x2_0000;

/// `loops` nested loops around `tables` jump tables in a row, each with
/// `targets` distinct targets after the loops and one more to the next table.
/// An early branch past the loops makes the entry dominate every target.
fn loop_escapes(loops: usize, tables: usize, targets: usize) -> Vec<u32> {
    let mut words = vec![0];
    words.extend(std::iter::repeat_n(S_NOP, loops));
    let mut loads = Vec::new();
    let mut starts = Vec::new();
    for _ in 0..tables {
        starts.push(words.len() * 4);
        let after_getpc = words.len() as i32 * 4 + 16;
        words.extend([
            sop2(0x07, 4, 4, LITERAL), // s_min_u32 s4, s4, targets
            targets as u32,
            sop2(0x1e, 4, 4, inline_u32(2)), // s_lshl_b32 s4, s4, 2
            sop1(0x1f, 2, 0),                // s_getpc_b64 s[2:3]
            sop2(0x00, 2, 2, LITERAL),       // s_add_u32 s2, s2, BASE
            (BASE - after_getpc) as u32,
            sop2(0x04, 3, 3, inline_u32(0)), // s_addc_u32 s3, s3, 0
        ]);
        loads.push(words.len());
        words.extend([
            0xf400_0000 | 6 << 6 | 1, // s_load_dword s6, s[2:3], s4 offset:...
            4 << 25,
            sop2(0x01, 2, 2, 6),             // s_sub_u32 s2, s2, s6
            sop2(0x05, 3, 3, inline_u32(0)), // s_subb_u32 s3, s3, 0
            sop1(0x20, 0, 2),                // s_setpc_b64 s[2:3]
        ]);
    }
    starts.push(words.len() * 4);
    words.push(S_NOP);
    // Innermost loop first.
    for i in 0..loops {
        let back = (loops - i) as i32 - words.len() as i32 - 1;
        words.push(S_CBRANCH_SCC1 | (back as u32 & 0xffff));
    }
    words[0] = S_CBRANCH_SCC1 | (words.len() - 1) as u32;
    let first = words.len() * 4;
    words.extend(std::iter::repeat_n(S_NOP, tables * targets));
    words.push(S_ENDPGM);
    for (table, &load) in loads.iter().enumerate() {
        let entries = words.len() as i32 * 4 - BASE;
        words[load + 1] |= entries as u32 & 0x1f_ffff;
        let target = |k: usize| first + 4 * (table * targets + k);
        let to = (0..targets).map(target).chain([starts[table + 1]]);
        words.extend(to.map(|x| (BASE - x as i32) as u32));
    }
    words.push(S_ENDPGM);
    words
}

fn snapshot(words: &[u32]) -> Snapshot {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let memory = Memory::with_backend(bytes.len(), Backend::Model);
    let range = ByteRange::new(GuestVa(0x1000), bytes.len() as u64).unwrap();
    let backing = memory.allocate(bytes.len()).unwrap();
    let mapping = memory
        .map(range, backing, 0, Protection::ReadWrite)
        .unwrap();
    memory.write_exact(range.start(), &bytes).unwrap();
    Snapshot::capture(&memory, mapping, range).unwrap()
}

/// Compiles `words`, and returns the values lowering counted with the peak
/// heap the compilation reached.
fn compile_peak(words: &[u32]) -> (Result<usize, Error>, usize) {
    let mut options = TranslateOptions::compute(32, 16);
    options.strict_mode_writes = true;
    let code = snapshot(words);
    PEAK.store(LIVE.load(Relaxed), Relaxed);
    let before = LIVE.load(Relaxed);
    let result = memory::compile(code, &options)
        .map(|shader| shader.compiled.structured.stats.lowered_values as usize);
    (result, PEAK.load(Relaxed) - before)
}

#[test]
fn loop_escapes_are_rejected_in_little_memory() {
    const LIMIT: usize = 64 << 20;
    let rejected = |e: CfgError| Err(Error::Translate(TranslateError::Cfg(e)));
    // Before the lowering limits, these took 1.4 GB or more and 495 MB.
    let cases = [
        ((512, 12, 250), rejected(CfgError::TooDeep)),
        ((0, 15, 250), rejected(CfgError::TooComplex)),
    ];
    for ((loops, tables, targets), expected) in cases {
        let (result, peak) = compile_peak(&loop_escapes(loops, tables, targets));
        assert_eq!(result, expected, "{loops} {tables} {targets}");
        assert!(peak < LIMIT, "{loops} {tables} {targets}: {peak} bytes");
        eprintln!("{loops} loops, {tables} tables of {targets}: peak {peak} bytes");
    }
    // Such programs go over the IR budget in translation long before they
    // come near the lowering budget. These are about the largest that
    // compile.
    for (loops, tables, targets) in [(4, 1, 250), (8, 1, 128), (16, 1, 32)] {
        let (result, peak) = compile_peak(&loop_escapes(loops, tables, targets));
        let values = result.unwrap();
        assert!(values <= MAX_LOWERED_VALUES / 8, "{values}");
        eprintln!("{loops} loops, {tables} table of {targets}: {values} values, peak {peak} bytes");
    }
}
