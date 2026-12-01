use nw_kernel::{Kernel, Reset};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

fn main() {
    let k = Kernel::default();
    let s = k.services();
    let event = s.event(Reset::Auto, false).unwrap();
    let (tx, rx) = mpsc::channel();
    let worker = k
        .spawn(move |c| {
            for _ in 0..1000 {
                c.services().wait_event(event, None, None)?;
                tx.send(()).unwrap();
            }
            Ok(0)
        })
        .unwrap();
    let mut samples = Vec::with_capacity(1000);
    for _ in 0..1000 {
        let start = Instant::now();
        s.signal(event).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        samples.push(start.elapsed().as_nanos());
    }
    s.join(worker, None).unwrap();
    samples.sort_unstable();
    println!(
        "event signal/worker/ack roundtrip_ns p50={} p95={} p99={}",
        samples[500], samples[950], samples[990]
    );

    let path = std::env::temp_dir().join(format!("nw-bench-{}.bin", std::process::id()));
    let bytes = vec![0x5a; 1024 * 1024];
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut file, &bytes).unwrap();
    drop(file);
    s.mount_files(
        "input",
        vec![("data".into(), std::fs::File::open(&path).unwrap())],
    )
    .unwrap();
    let handle = s.open_file("/input/data").unwrap();
    let m = Memory::new(bytes.len());
    let b = m.allocate(bytes.len()).unwrap();
    let view = m
        .map(
            ByteRange::new(GuestVa(0), bytes.len() as u64).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let mut buffer = vec![0; bytes.len()];
    let start = Instant::now();
    for _ in 0..256 {
        let mut offset = 0;
        while offset < buffer.len() {
            let n = s
                .read_at(handle, offset as u64, &mut buffer[offset..])
                .unwrap();
            assert_ne!(n, 0, "unexpected EOF");
            offset += n;
        }
        let version = m.lease_read(view).unwrap().backing_version().unwrap().1;
        let mut completion = m
            .begin_publication(view, view.range(), version)
            .unwrap()
            .submit()
            .unwrap();
        completion.publish(&buffer).unwrap();
    }
    println!(
        "cached_file_read_and_publish GiB_s={:.2} bytes_per_iteration={} iterations=256 max_inflight=1",
        0.25 / start.elapsed().as_secs_f64(),
        bytes.len()
    );
    m.lease_read(view)
        .unwrap()
        .read(GuestVa(0), &mut buffer)
        .unwrap();
    assert_eq!(buffer, bytes);
    k.shutdown(Duration::from_secs(5)).unwrap();
    m.shutdown().unwrap();
    std::fs::remove_file(path).unwrap();
}
