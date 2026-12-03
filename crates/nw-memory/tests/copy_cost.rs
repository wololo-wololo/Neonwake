//! Informational exact-copy cost; ignored because timings are not CI limits.
//! Run: `cargo test --release --locked -p nw-memory --test copy_cost -- --ignored --nocapture`
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::{hint::black_box, time::Instant};

const SPAN: u64 = 8192;
const ROUNDS: usize = 7;
const COPIED: usize = 64 << 20;

/// One mapping of `SPAN` bytes at 0, or two adjacent mappings of separate
/// backings meeting at `SPAN`. Copies start at offset 0, or straddle the seam.
fn space(backend: Backend, mappings: u64) -> (Memory, u64) {
    let m = Memory::with_backend((SPAN * mappings) as usize, backend);
    for i in 0..mappings {
        let b = m.allocate(SPAN as usize).unwrap();
        let r = ByteRange::new(GuestVa(i * SPAN), SPAN).unwrap();
        m.map(r, b, 0, Protection::ReadWrite).unwrap();
    }
    (m, if mappings == 1 { 0 } else { SPAN })
}

/// Best mean over `ROUNDS`, in ns per call.
fn best(iterations: usize, mut op: impl FnMut()) -> f64 {
    (0..ROUNDS)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..iterations {
                op();
            }
            start.elapsed().as_nanos() as f64 / iterations as f64
        })
        .fold(f64::INFINITY, f64::min)
}

#[test]
#[ignore = "timing report; run in release with --ignored --nocapture"]
fn exact_copy_ns_per_call() {
    println!("backend mappings bytes read_ns write_ns (best of {ROUNDS} rounds)");
    for backend in [Backend::Model, Backend::Host] {
        for mappings in [1, 2] {
            for size in [8usize, 64, 4096] {
                let (m, seam) = space(backend, mappings);
                let at = GuestVa(seam - (seam.min(size as u64 / 2)));
                let iterations = (COPIED / size).clamp(20_000, 1_000_000);
                let input = vec![7u8; size];
                let mut output = vec![0u8; size];
                let write = best(iterations, || {
                    m.write_exact(black_box(at), black_box(&input)).unwrap()
                });
                let read = best(iterations, || {
                    m.read_exact(black_box(at), black_box(&mut output)).unwrap()
                });
                assert_eq!(output, input);
                println!("{backend:?} {mappings} {size} {read:.1} {write:.1}");
            }
        }
    }
}
