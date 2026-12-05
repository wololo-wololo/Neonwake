use super::*;
use crate::{
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator, Safepoint},
    machine::{Machine, Registers},
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use std::{sync::mpsc, time::Duration};

#[test]
fn affinity_cpu_capacity_growth_and_unwind_release() {
    for bad in [0, 65, 255] {
        assert_eq!(CpuTopology::new(bad), Err(Error::Limit));
    }
    for count in [1, 8, 64] {
        let topology = CpuTopology::new(count).unwrap();
        assert_eq!(topology.count(), count);
        assert_eq!(topology.mask().count_ones(), u32::from(count));
        let cpus = Arc::new(Cpus::new(topology));
        let permits: Vec<_> = (0..count).map(|_| cpus.acquire().unwrap()).collect();
        assert_eq!(
            permits.iter().fold(0, |mask, p| mask | p.bit),
            topology.mask()
        );
        assert!(cpus.acquire().is_none());
        drop(permits);
        assert_eq!(cpus.occupied.load(Ordering::Relaxed), 0);
        let caught = std::panic::catch_unwind(|| {
            let _permit = cpus.acquire().unwrap();
            panic!("authored unwind");
        });
        assert!(caught.is_err());
        assert_eq!(cpus.occupied.load(Ordering::Relaxed), 0);
        // Test builds add one observation counter; production has only topology/occupancy.
        assert_eq!(std::mem::size_of_val(cpus.as_ref()), 24);
    }
}

#[test]
fn affinity_machine_waits_for_cpu_and_waiter_can_quiesce_and_cancel() {
    for cancel in [false, true] {
        let memory = Memory::new(1 << 20);
        let range = ByteRange::new(GuestVa(0x10000), 4096).unwrap();
        let backing = memory.allocate(4096).unwrap();
        let mapping = memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        memory.write_exact(range.start(), &[0x90]).unwrap();
        memory.protect(mapping, Protection::Read).unwrap();
        let machine =
            Machine::from_ranges(&memory, &[ByteRange::new(range.start(), 1).unwrap()], &[])
                .unwrap();
        let c = Coordinator::start_with_cpus(
            CheckedCanonicalPort::new(memory.clone()),
            AddressMode::CheckedTranslated,
            CpuTopology::new(1).unwrap(),
        )
        .unwrap();
        let mut p = c.enter().unwrap();
        assert_eq!(p.native_profile(), Err(Error::UnsupportedProfile));
        let held = c.inner.cpus.as_ref().unwrap().acquire().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut r = Registers {
                rip: range.start().0,
                ..Default::default()
            };
            ready_tx.send(()).unwrap();
            let result = machine.step(&mut p, &mut r);
            p.exit();
            done_tx.send((result, r.rip)).unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while c
            .inner
            .cpus
            .as_ref()
            .unwrap()
            .failed_attempts
            .load(Ordering::Relaxed)
            == 0
        {
            assert!(
                std::time::Instant::now() < deadline,
                "Machine never attempted the occupied CPU"
            );
            std::thread::yield_now();
        }
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        if cancel {
            let sealed = c
                .seal(c.quiesce(Duration::from_secs(3)).unwrap())
                .map_err(|(_, e)| e)
                .unwrap();
            c.cancel();
            assert_eq!(
                done_rx.recv_timeout(Duration::from_secs(3)).unwrap().0,
                Err(Error::Cancelled)
            );
            worker.join().unwrap();
            drop(held);
            c.close(sealed).map_err(|(_, e)| e).unwrap();
        } else {
            drop(held);
            let (result, rip) = done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(result.is_ok());
            assert_eq!(rip, range.start().0 + 1);
            worker.join().unwrap();
            let sealed = c
                .seal(c.quiesce(Duration::from_secs(3)).unwrap())
                .map_err(|(_, e)| e)
                .unwrap();
            c.close(sealed).map_err(|(_, e)| e).unwrap();
        }
        assert_eq!(
            c.inner
                .cpus
                .as_ref()
                .unwrap()
                .occupied
                .load(Ordering::Relaxed),
            0
        );
        drop(c);
        memory.shutdown().unwrap();
    }
}
