use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_vulkan::schedule::{Binding, Error, Operation, Scheduler, Status};
use std::time::{Duration, Instant};

fn binding(memory: &Memory, address: u64, bytes: &[u8], write: bool) -> Binding {
    let b = memory.allocate(bytes.len() + 64).unwrap();
    let range = ByteRange::new(GuestVa(address), (bytes.len() + 64) as u64).unwrap();
    let mapping = memory.map(range, b, 0, Protection::ReadWrite).unwrap();
    memory
        .write_exact(GuestVa(address), &vec![0x55; bytes.len() + 64])
        .unwrap();
    memory.write_exact(GuestVa(address + 32), bytes).unwrap();
    Binding {
        mapping,
        range: ByteRange::new(GuestVa(address + 32), bytes.len() as u64).unwrap(),
        write,
    }
}
fn bytes(memory: &Memory, b: Binding) -> Vec<u8> {
    let mut output = vec![0; b.range.len() as usize];
    memory.read_exact(b.range.start(), &mut output).unwrap();
    let mut guard = [0; 32];
    memory
        .read_exact(b.mapping.range().start(), &mut guard)
        .unwrap();
    assert_eq!(guard, [0x55; 32]);
    memory
        .read_exact(GuestVa(b.range.start().0 + b.range.len()), &mut guard)
        .unwrap();
    assert_eq!(guard, [0x55; 32]);
    output
}
fn wait(s: &mut Scheduler, token: nw_vulkan::schedule::Token) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        s.poll()?;
        if s.status(token)? == Status::CpuVisible {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "GPU wait timed out");
        std::thread::yield_now();
    }
}
fn transformed(input: &[u8]) -> Vec<u8> {
    input
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .flat_map(|(i, w)| {
            (u32::from_le_bytes(*w)
                .wrapping_mul(3)
                .wrapping_add(i as u32)
                ^ 0xa5a5a5a5)
                .to_le_bytes()
        })
        .collect()
}
fn inverse(input: &[u8]) -> Vec<u8> {
    input
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .flat_map(|(i, w)| {
            (u32::from_le_bytes(*w) ^ 0xa5a5a5a5)
                .wrapping_sub(i as u32)
                .wrapping_mul(0xaaaaaaab)
                .to_le_bytes()
        })
        .collect()
}
fn expected_image() -> Vec<u8> {
    (0..64)
        .flat_map(|y| {
            (0..64).flat_map(move |x| {
                if x + 2 * y <= 62 {
                    [255, 0, 51, 153]
                } else {
                    [0, 0, 0, 255]
                }
            })
        })
        .collect()
}

#[test]
#[ignore = "requires Vulkan GPU and synchronization validation"]
fn actual_gpu_ordering_publication_and_reuse() {
    // Must fail if validation was missing or disabled; probes are never submitted.
    let baseline = nw_vulkan::check_devices();
    assert_eq!(baseline.passed(), Some(true), "{baseline:?}");
    for (device, p) in nw_vulkan::discover().unwrap().iter().enumerate() {
        if !p.is_supported() {
            continue;
        }
        let m = Memory::new(1024 * 1024);
        let input: Vec<u8> = (0..257u32)
            .flat_map(|i| i.wrapping_mul(0x98765431).to_le_bytes())
            .collect();
        let a = binding(&m, 0, &input, true);
        let copy = binding(&m, 4096, &vec![0; input.len()], true);
        let vertices: Vec<u8> = [-1f32, -1., 1., -1., -1., 0.]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let v = binding(&m, 8192, &inverse(&vertices), true);
        let args: Vec<u8> = [3u32, 1, 0, 0]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let args = binding(&m, 12288, &inverse(&args), true);
        let image = binding(&m, 16384, &vec![0; 16384], true);
        let dispatch: Vec<u8> = [5u32, 1, 1].iter().flat_map(|w| w.to_le_bytes()).collect();
        let dispatch = binding(&m, 65536, &inverse(&dispatch), true);
        let mut s = Scheduler::new(m.clone(), device, 4, 1024 * 1024).unwrap();
        eprintln!(
            "noncoherent_host_memory_available={}",
            s.noncoherent_host_memory_available()
        );
        let token = s
            .submit(
                &[a, copy],
                &[
                    Operation::Transform { words: 0 },
                    Operation::Transform { words: 0 },
                    Operation::Copy {
                        source: 0,
                        target: 1,
                    },
                ],
            )
            .unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
        assert_eq!(s.status(token), Ok(Status::Submitted));
        assert_eq!(m.unmap(a.mapping), Err(nw_memory::Error::Busy));
        wait(&mut s, token).unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
        assert_eq!(bytes(&m, a), transformed(&transformed(&input)));
        assert_eq!(bytes(&m, a), bytes(&m, copy));
        let token = s
            .submit(
                &[v, args, image],
                &[
                    Operation::Transform { words: 0 },
                    Operation::Transform { words: 1 },
                    Operation::Draw {
                        vertices: 0,
                        target: 2,
                        arguments: Some(1),
                    },
                ],
            )
            .unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
        wait(&mut s, token).unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
        assert_eq!(bytes(&m, v), vertices);
        assert_eq!(bytes(&m, image), expected_image());
        let before = bytes(&m, a);
        let token = s
            .submit(
                &[a, dispatch],
                &[
                    Operation::Transform { words: 1 },
                    Operation::DispatchIndirect {
                        words: 0,
                        arguments: 1,
                    },
                ],
            )
            .unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
        wait(&mut s, token).unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
        assert_eq!(bytes(&m, a), transformed(&before));
        // Two independent backings in flight, then 100 reuse epochs; accounting
        // must return to zero without recreating the device.
        for _ in 0..100 {
            let before = bytes(&m, a);
            let t = s
                .submit(&[a], &[Operation::Transform { words: 0 }])
                .unwrap();
            let u = s
                .submit(&[copy], &[Operation::Transform { words: 0 }])
                .unwrap();
            assert_eq!(s.stats().live_batches, 2);
            wait(&mut s, t).unwrap();
            wait(&mut s, u).unwrap();
            assert_eq!(bytes(&m, a), transformed(&before));
            assert_eq!(s.stats().live_bytes, 0);
            assert_eq!(s.retained_device_objects(), 0);
        }
        assert_eq!(m.pending_operations(), Ok(0));
        s.finish().unwrap();
        assert!(s.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan GPU and synchronization validation"]
fn invalid_indirect_arguments_never_publish() {
    let m = Memory::new(4096);
    let words = binding(&m, 0, &[0; 256], true);
    let args = binding(&m, 1024, &[255; 12], false);
    let mut s = Scheduler::new(m.clone(), 0, 2, 65536).unwrap();
    let t = s
        .submit(
            &[words, args],
            &[Operation::DispatchIndirect {
                words: 0,
                arguments: 1,
            }],
        )
        .unwrap();
    assert_eq!(wait(&mut s, t), Err(Error::Invalid));
    assert_eq!(s.stats().published, 0);
    assert_eq!(m.pending_operations(), Ok(0));
    assert!(matches!(
        m.try_lease_read(words.mapping),
        Err(nw_memory::Error::Shutdown)
    ));
    assert!(s.validation_messages().is_empty());
}

#[test]
#[ignore = "requires Vulkan GPU and synchronization validation"]
fn different_readers_in_separate_operations_precede_the_next_writer() {
    let m = Memory::new(65536);
    let vertices: Vec<u8> = [-1f32, -1., 1., -1., -1., 0.]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let v = binding(&m, 0, &vertices, true);
    let image = binding(&m, 4096, &[0; 16384], true);
    let copy = binding(&m, 32768, &[0; 24], true);
    let mut s = Scheduler::new(m.clone(), 0, 2, 1024 * 1024).unwrap();
    // A copy and a vertex fetch both read `v`, then a dispatch overwrites it.
    // Image barriers in the draw already order its vertex fetch, so the copy is
    // first: only the retained copy read orders it before the dispatch.
    let t = s
        .submit(
            &[v, image, copy],
            &[
                Operation::Copy {
                    source: 0,
                    target: 2,
                },
                Operation::Draw {
                    vertices: 0,
                    target: 1,
                    arguments: None,
                },
                Operation::Transform { words: 0 },
            ],
        )
        .unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
    wait(&mut s, t).unwrap_or_else(|e| panic!("{e:?} {:?}", s.validation_messages()));
    assert_eq!(bytes(&m, copy), vertices);
    assert_eq!(bytes(&m, image), expected_image());
    assert_eq!(bytes(&m, v), transformed(&vertices));
    s.finish().unwrap();
    assert!(s.validation_messages().is_empty());
}
