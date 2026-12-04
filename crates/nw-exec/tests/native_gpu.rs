#![cfg(feature = "gpu")]
use nw_exec::{
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator},
    machine::Machine,
    tls::{Entry, RETURN_SENTINEL, TcbGuard},
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_vulkan::schedule::{Binding, Operation, Scheduler};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires actual Vulkan GPU and synchronization validation"]
fn guest_pointer_store_gpu_publication_and_guest_pointer_load_are_canonical() {
    assert_eq!(nw_vulkan::check_devices().passed(), Some(true));
    let mut devices = 0;
    for (device, profile) in nw_vulkan::discover().unwrap().iter().enumerate() {
        if !profile.is_supported() {
            continue;
        }
        devices += 1;
        for words in [1, 64, 1024] {
            let m = Memory::new(65536 * 3);
            let code = m.allocate(65536).unwrap();
            let data = m.allocate(65536).unwrap();
            let stack = m.allocate(65536).unwrap();
            let base = 0x0000_0070_0000_0000u64;
            let code_map = m
                .map(
                    ByteRange::new(GuestVa(base), 65536).unwrap(),
                    code,
                    0,
                    Protection::ReadWrite,
                )
                .unwrap();
            // store RSI's low32 through RDI, return; load low32 through RDI, return.
            m.write_exact(GuestVa(base), &[0x89, 0x37, 0xc3, 0x8b, 0x07, 0xc3])
                .unwrap();
            m.protect(code_map, Protection::Read).unwrap();
            let a = m
                .map(
                    ByteRange::new(GuestVa(base + 0x10000), 65536).unwrap(),
                    data,
                    0,
                    Protection::ReadWrite,
                )
                .unwrap();
            let b = m
                .map(
                    ByteRange::new(GuestVa(base + 0x20000), 65536).unwrap(),
                    data,
                    0,
                    Protection::ReadWrite,
                )
                .unwrap();
            m.map(
                ByteRange::new(GuestVa(base + 0x30000), 65536).unwrap(),
                stack,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
            let rsp = base + 0x40000 - 8;
            m.write_exact(GuestVa(rsp), &RETURN_SENTINEL.0.to_le_bytes())
                .unwrap();
            let machine =
                Machine::from_ranges(&m, &[ByteRange::new(GuestVa(base), 6).unwrap()], &[])
                    .unwrap();
            let c = Coordinator::start(
                CheckedCanonicalPort::native(m.clone()),
                AddressMode::ExactNative,
            )
            .unwrap();
            let mut scheduler = Scheduler::new(m.clone(), device, 2, 1 << 20).unwrap();
            let initial = c.native_counts().unwrap();
            let mut entry = Entry {
                pc: GuestVa(base),
                rsp: GuestVa(rsp),
                args: [0; 6],
                tp: GuestVa(0),
                tcb: TcbGuard::NONE,
                return_to: Some(RETURN_SENTINEL),
            };
            for index in 0..words {
                entry.args[0] = base + 0x10000 + index * 4;
                entry.args[1] = index * 17 + 3;
                machine.run(c.enter().unwrap(), entry, 8).unwrap();
            }
            let mut sealed = c
                .seal(c.quiesce(Duration::from_secs(5)).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            c.service(&mut sealed, |access| {
                access.write(GuestVa(base + 0x20000), &99u32.to_le_bytes())
            })
            .unwrap();
            let mut phase = c
                .begin_gpu(sealed, &mut scheduler)
                .map_err(|e| e.1)
                .unwrap();
            phase
                .submit(
                    &[Binding {
                        mapping: b,
                        range: ByteRange::new(GuestVa(base + 0x20000), words * 4).unwrap(),
                        write: true,
                    }],
                    &[Operation::Transform { words: 0 }],
                )
                .unwrap();
            let until = Instant::now() + Duration::from_secs(10);
            let sealed = loop {
                match phase.finish() {
                    Ok(s) => break s,
                    Err(nw_exec::coordinator::gpu::Failure::Pending) => {}
                    Err(e) => panic!("{e:?}"),
                };
                assert!(Instant::now() < until);
                std::thread::yield_now();
            };
            drop(phase);
            assert_eq!(scheduler.stats().published, 1);
            assert_eq!(scheduler.stats().gpu_complete, 1);
            c.resume(sealed).map_err(|e| e.1).unwrap();
            assert_eq!(
                c.native_counts().unwrap().reservations,
                initial.reservations
            );
            assert_eq!(c.native_counts().unwrap().mappings, initial.mappings);
            entry.pc = GuestVa(base + 3);
            for index in 0..words {
                entry.args[0] = base + 0x10000 + index * 4;
                let result = machine
                    .run(c.enter().unwrap(), entry, 8)
                    .unwrap()
                    .registers
                    .gpr[0] as u32;
                let input = if index == 0 {
                    99
                } else {
                    (index * 17 + 3) as u32
                };
                assert_eq!(
                    result,
                    input.wrapping_mul(3).wrapping_add(index as u32) ^ 0xa5a5a5a5
                );
            }
            let sealed = c
                .seal(c.quiesce(Duration::from_secs(5)).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            c.close(sealed).map_err(|e| e.1).unwrap();
            scheduler.finish().unwrap();
            assert_eq!(
                m.try_lease_read(a).unwrap().backing_version().unwrap().0,
                data
            );
            assert!(scheduler.validation_messages().is_empty());
        }
    }
    assert!(devices > 0);
}
