//! Heap allocations per exact copy. This binary counts every allocation, so it
//! holds a single test.
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static CALLS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call forwards to `System` with the caller's arguments, so
// `System`'s guarantees hold; the counter doesn't touch the memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations made by `calls` repetitions of `op`.
fn allocations(calls: usize, mut op: impl FnMut()) -> usize {
    let before = CALLS.load(Relaxed);
    for _ in 0..calls {
        op();
    }
    CALLS.load(Relaxed) - before
}

#[test]
fn copies_within_one_mapping_never_allocate() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8192, backend);
        for start in [0, 4096] {
            let b = m.allocate(4096).unwrap();
            let r = ByteRange::new(GuestVa(start), 4096).unwrap();
            m.map(r, b, 0, Protection::ReadWrite).unwrap();
        }
        let mut out = vec![0; 4096];
        for size in [2, 8, 64, 4096] {
            let input = vec![7; size];
            let within = allocations(100, || {
                m.write_exact(GuestVa(0), &input).unwrap();
                m.read_exact(GuestVa(0), &mut out[..size]).unwrap();
            });
            assert_eq!(within, 0, "{backend:?} {size}");
            // Spanning mappings allocates segment metadata: the segments, their
            // backings, the backing locks and the view locks, whatever the size.
            let across = allocations(100, || {
                m.write_exact(GuestVa(4096 - size as u64 / 2), &input)
                    .unwrap();
            });
            assert_eq!(across, 100 * 4, "{backend:?} {size}");
        }
    }
}
