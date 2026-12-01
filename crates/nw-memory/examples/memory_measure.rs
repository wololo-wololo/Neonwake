//! Informational release microbenchmarks; not portable CI latency assertions.
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::{hint::black_box, time::Instant};
fn range(start: u64, size: usize) -> ByteRange {
    ByteRange::new(GuestVa(start), size as u64).unwrap()
}
fn main() {
    println!("metadata lookup: Vec storage, same address-space implementation as host");
    for count in [1, 1_000, 100_000] {
        let m = Memory::with_backend(1, Backend::Model);
        let b = m.allocate(1).unwrap();
        for i in 0..count {
            m.map(range(i * 2, 1), b, 0, Protection::Read).unwrap();
        }
        let start = Instant::now();
        for i in 0..100_000 {
            black_box(m.resolve(range(((i * 7919) % count) * 2, 1)).unwrap());
        }
        println!(
            "lookup mappings={count} mean_ns={:.1}",
            start.elapsed().as_nanos() as f64 / 100_000.0
        );
    }
    for size in [4096, 65536, 1048576, 16777216] {
        let m = Memory::new(size);
        let b = m.allocate(size).unwrap();
        let view = m.map(range(0, size), b, 0, Protection::ReadWrite).unwrap();
        let mut lease = m.lease(view).unwrap();
        let input = vec![3; size];
        let mut output = vec![0; size];
        lease.write(GuestVa(0), &input).unwrap();
        let iterations = (64 * 1024 * 1024 / size).max(4);
        let start = Instant::now();
        for _ in 0..iterations {
            lease.write(GuestVa(0), black_box(&input)).unwrap();
            lease.read(GuestVa(0), black_box(&mut output)).unwrap();
        }
        println!(
            "host copy bytes={size} read_plus_write_GiB_s={:.2}",
            (size * iterations * 2) as f64 / start.elapsed().as_secs_f64() / 1073741824.0
        );
        assert_eq!(output, input);
    }
    for workers in [1, 2, 4, 8] {
        let m = Memory::new(workers * 65536);
        let mappings: Vec<_> = (0..workers)
            .map(|i| {
                let b = m.allocate(65536).unwrap();
                m.map(range(i as u64 * 65536, 65536), b, 0, Protection::ReadWrite)
                    .unwrap()
            })
            .collect();
        let barrier = std::sync::Barrier::new(workers);
        let start = Instant::now();
        let mut waits = std::thread::scope(|scope| {
            let handles: Vec<_> = mappings
                .into_iter()
                .map(|view| {
                    let m = &m;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let input = [7; 65536];
                        let mut waits = Vec::with_capacity(1000);
                        barrier.wait();
                        for _ in 0..1000 {
                            let start = Instant::now();
                            let mut lease = m.lease(view).unwrap();
                            waits.push(start.elapsed().as_nanos());
                            lease.write(view.range().start(), &input).unwrap();
                        }
                        waits
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        let elapsed = start.elapsed().as_secs_f64();
        waits.sort_unstable();
        println!(
            "independent workers={workers} GiB_s={:.2} lease_ns_p50={} p95={} p99={}",
            (workers * 1000 * 65536) as f64 / elapsed / 1073741824.0,
            waits[waits.len() / 2],
            waits[waits.len() * 95 / 100],
            waits[waits.len() * 99 / 100]
        );
    }
    let m = Memory::new(4096);
    let b = m.allocate(4096).unwrap();
    let start = Instant::now();
    for _ in 0..1000 {
        let view = m.map(range(0, 4096), b, 0, Protection::ReadWrite).unwrap();
        let version = m.lease_read(view).unwrap().backing_version().unwrap().1;
        let mut completion = m
            .begin_publication(view, range(3, 4), version)
            .unwrap()
            .submit()
            .unwrap();
        completion.publish(&[1, 2, 3, 4]).unwrap();
        m.protect(view, Protection::Read).unwrap();
        m.unmap(view).unwrap();
    }
    println!(
        "host map/publish4B/protect/unmap mean_us={:.2}",
        start.elapsed().as_micros() as f64 / 1000.0
    );
    m.free(b).unwrap();
    assert_eq!(m.allocated_bytes().unwrap(), 0);
}
