#![cfg(feature = "gpu")]
use nw_exec::Error;
use nw_exec::coordinator::gpu::{Failure, GpuPhase};
use nw_exec::coordinator::{AddressMode, CheckedCanonicalPort, Coordinator};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_vulkan::schedule::{Binding, Operation, Scheduler};
use std::time::{Duration, Instant};

fn finish(mut phase: GpuPhase<'_>) -> nw_exec::coordinator::Sealed {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match phase.finish() {
            Ok(sealed) => return sealed,
            Err(Failure::Pending) => {}
            Err(error) => panic!("GPU handoff failed: {error:?}"),
        };
        assert!(Instant::now() < deadline, "GPU handoff timed out");
        std::thread::yield_now();
    }
}

#[test]
#[ignore = "requires actual Vulkan GPU and synchronization validation"]
fn canonical_cpu_service_gpu_cpu_alias_handoff() {
    assert_eq!(nw_vulkan::check_devices().passed(), Some(true));
    let mut devices = 0;
    for (device, profile) in nw_vulkan::discover().unwrap().iter().enumerate() {
        if !profile.is_supported() {
            continue;
        }
        devices += 1;
        for bytes in [32, 256, 4096] {
            let m = Memory::new(bytes + 64);
            let backing = m.allocate(bytes + 64).unwrap();
            let a = m
                .map(
                    ByteRange::new(GuestVa(0x10000), (bytes + 32) as u64).unwrap(),
                    backing,
                    0,
                    Protection::ReadWrite,
                )
                .unwrap();
            let b = m
                .map(
                    ByteRange::new(GuestVa(0x20000), (bytes + 32) as u64).unwrap(),
                    backing,
                    32,
                    Protection::ReadWrite,
                )
                .unwrap();
            m.write_exact(GuestVa(0x10000), &vec![0x55; bytes + 32])
                .unwrap();
            m.write_exact(GuestVa(0x20000), &vec![0x55; bytes + 32])
                .unwrap();
            let initial = m.try_lease_read(a).unwrap().backing_version().unwrap().1;
            let mut scheduler = Scheduler::new(m.clone(), device, 2, 1 << 20).unwrap();
            let c = Coordinator::start(
                CheckedCanonicalPort::new(m.clone()),
                AddressMode::CheckedTranslated,
            )
            .unwrap();
            let input: Vec<u8> = (0..bytes / 4)
                .flat_map(|i| (i as u32 * 17 + 3).to_le_bytes())
                .collect();
            let mut p = c.enter().unwrap();
            p.write(GuestVa(0x10020), &input).unwrap();
            p.exit();
            let mut sealed = c
                .seal(c.quiesce(Duration::from_secs(5)).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            assert_eq!(sealed.versions(), &[(backing, initial + 1)]);
            // GPU must consume this newer service result, not a seal-time copy.
            c.service(&mut sealed, |access| {
                access.write(GuestVa(0x20000), &99u32.to_le_bytes())
            })
            .unwrap();
            let mut phase = c
                .begin_gpu(sealed, &mut scheduler)
                .map_err(|e| e.1)
                .unwrap();
            assert!(matches!(c.enter(), Err(Error::Busy)));
            phase
                .submit(
                    &[Binding {
                        mapping: b,
                        range: ByteRange::new(GuestVa(0x20000), bytes as u64).unwrap(),
                        write: true,
                    }],
                    &[Operation::Transform { words: 0 }],
                )
                .unwrap();
            let sealed = finish(phase);
            let stats = scheduler.stats();
            assert_eq!(
                (
                    stats.submitted,
                    stats.gpu_complete,
                    stats.published,
                    stats.live_batches
                ),
                (1, 1, 1, 0)
            );
            assert_eq!(scheduler.retained_device_objects(), 0);
            assert_eq!(
                m.try_lease_read(a).unwrap().backing_version().unwrap().1,
                initial + 3
            );
            c.resume(sealed).map_err(|e| e.1).unwrap();
            let mut p = c.enter().unwrap();
            let mut actual = vec![0; bytes];
            p.read(GuestVa(0x10020), &mut actual).unwrap();
            let expected: Vec<u8> = (0..bytes / 4)
                .flat_map(|i| {
                    let word = if i == 0 { 99 } else { i as u32 * 17 + 3 };
                    (word.wrapping_mul(3).wrapping_add(i as u32) ^ 0xa5a5a5a5).to_le_bytes()
                })
                .collect();
            assert_eq!(actual, expected);
            let mut guard = [0; 32];
            p.read(GuestVa(0x10000), &mut guard).unwrap();
            assert_eq!(guard, [0x55; 32]);
            p.read(GuestVa(0x20000 + bytes as u64), &mut guard).unwrap();
            assert_eq!(guard, [0x55; 32]);
            p.exit();
            let sealed = c
                .seal(c.quiesce(Duration::from_secs(5)).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            assert_eq!(sealed.versions(), &[(backing, initial + 4)]);
            // A second phase works: the first phase never called terminal finish.
            let phase = c
                .begin_gpu(sealed, &mut scheduler)
                .map_err(|e| e.1)
                .unwrap();
            let sealed = finish(phase);
            c.close(sealed).map_err(|e| e.1).unwrap();
            scheduler.finish().unwrap();
            assert!(
                scheduler.validation_messages().is_empty(),
                "{:?}",
                scheduler.validation_messages()
            );
        }
    }
    assert!(devices > 0);
}

#[test]
#[ignore = "requires actual Vulkan GPU and synchronization validation"]
fn gpu_phase_drop_is_terminal_and_foreign_scheduler_is_rejected() {
    let device = nw_vulkan::discover()
        .unwrap()
        .iter()
        .position(|p| p.is_supported())
        .expect("supported GPU required");
    let memory = Memory::new(64);
    let backing = memory.allocate(64).unwrap();
    let mapping = memory
        .map(
            ByteRange::new(GuestVa(0x1000), 64).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let c = Coordinator::start(
        CheckedCanonicalPort::new(memory.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    let sealed = c
        .seal(c.quiesce(Duration::from_secs(5)).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let mut foreign = Scheduler::new(Memory::new(64), device, 1, 4096).unwrap();
    let sealed = match c.begin_gpu(sealed, &mut foreign) {
        Err((sealed, Failure::Gpu(nw_vulkan::schedule::Error::Invalid))) => sealed,
        _ => panic!("foreign scheduler accepted"),
    };
    let mut scheduler = Scheduler::new(memory.clone(), device, 1, 4096).unwrap();
    let mut phase = c
        .begin_gpu(sealed, &mut scheduler)
        .map_err(|e| e.1)
        .unwrap();
    phase
        .submit(
            &[Binding {
                mapping,
                range: ByteRange::new(GuestVa(0x1000), 64).unwrap(),
                write: true,
            }],
            &[Operation::Transform { words: 0 }],
        )
        .unwrap();
    // Drop before any completion observation: neither the phase nor scheduler
    // may treat this potentially running dispatch as completed/cancelled.
    drop(phase);
    assert_eq!(c.failure(), Some(Error::Closed));
    assert_eq!(
        memory.write_exact(GuestVa(0x1000), &[1]),
        Err(nw_memory::Error::Shutdown)
    );
    assert_eq!(scheduler.stats().live_batches, 1);
    drop(scheduler);
    assert_eq!(memory.pending_operations().unwrap(), 1);
    foreign.finish().unwrap();
}
