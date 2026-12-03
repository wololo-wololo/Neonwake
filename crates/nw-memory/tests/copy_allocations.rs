//! Calling-thread heap allocations per synchronous exact copy.
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

struct Counting;

thread_local! {
    // Const initialization and no destructor keep the allocator hook allocation-free.
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

fn increment(counter: &Cell<usize>) {
    counter.set(counter.get().wrapping_add(1));
}

fn count() {
    let _ = CALLS.try_with(increment);
}

// SAFETY: every call forwards unchanged arguments to System and leaves memory
// ownership with that allocator. The counter updates a destructor-free TLS
// Cell without allocating or touching the managed memory. try_with tolerates
// unavailable TLS and wrapping arithmetic cannot unwind.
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

/// Allocations on this thread during `calls` repetitions of `op`.
fn allocations(calls: usize, mut op: impl FnMut()) -> usize {
    let before = CALLS.with(Cell::get);
    for _ in 0..calls {
        op();
    }
    CALLS.with(Cell::get).wrapping_sub(before)
}

#[test]
fn allocation_counter_wraps_without_unwinding() {
    let counter = Cell::new(usize::MAX);
    increment(&counter);
    assert_eq!(counter.get(), 0);
}

#[test]
fn allocations_on_another_thread_are_excluded() {
    let measure = AtomicBool::new(false);
    let measured = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    let wait = |flag: &AtomicBool| {
        while !flag.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "allocation probe timed out");
            std::thread::yield_now();
        }
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            wait(&measure);
            let count = allocations(1, || drop(std::hint::black_box(vec![7u8; 4096])));
            measured.store(true, Ordering::Release);
            count
        });
        let count = allocations(1, || {
            measure.store(true, Ordering::Release);
            wait(&measured);
        });
        assert_eq!(worker.join().unwrap(), 1);
        assert_eq!(count, 0);
    });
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
