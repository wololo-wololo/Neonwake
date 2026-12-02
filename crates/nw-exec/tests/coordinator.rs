//! Coordinator phase, safepoint and import-boundary proofs over the model port.
//! Model evidence only: no native access, no GPU. See EXECUTION_COORDINATOR.md.
use nw_exec::Error;
use nw_exec::coordinator::{
    AddressMode, Coordinator, MAX_PARTICIPANTS, MemoryPort, ModelPort, Operation, PortKind,
    QuiescedEpoch, Request,
};
use nw_memory::{Backend, BackingId, ByteRange, Error as MemoryError, GuestVa, Memory, Protection};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const DATA: GuestVa = GuestVa(0x10000);
const ALIAS: GuestVa = GuestVa(0x20000);
const CODE: GuestVa = GuestVa(0x30000);
const LONG: Duration = Duration::from_secs(10);

/// One writable backing at DATA with a read-only alias at ALIAS, and a
/// read-only code backing at CODE.
fn memory() -> Memory {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let data = memory.allocate(4096).unwrap();
    let code = memory.allocate(4096).unwrap();
    for (start, backing, protection) in [
        (DATA, data, Protection::ReadWrite),
        (ALIAS, data, Protection::Read),
        (CODE, code, Protection::Read),
    ] {
        let range = ByteRange::new(start, 4096).unwrap();
        memory.map(range, backing, 0, protection).unwrap();
    }
    memory
}
fn start(memory: &Memory) -> Arc<Coordinator<ModelPort>> {
    let port = ModelPort::new(memory.clone());
    Arc::new(Coordinator::start(port, AddressMode::CheckedTranslated).unwrap())
}
fn u64_at(bytes: [u8; 8]) -> u64 {
    u64::from_le_bytes(bytes)
}

#[test]
fn model_port_is_never_native_and_logs_the_full_cycle() {
    let memory = memory();
    let native = Coordinator::start(ModelPort::new(memory.clone()), AddressMode::ExactNative);
    assert_eq!(native.err(), Some(Error::UnsupportedProfile));
    let coordinator = start(&memory);
    assert_eq!(coordinator.port_kind(), PortKind::Model);
    let mut guest = coordinator.enter().unwrap();
    guest.write(DATA, &7u64.to_le_bytes()).unwrap();
    let mut alias = [0; 8];
    guest.read(ALIAS, &mut alias).unwrap();
    assert_eq!(u64_at(alias), 7); // one canonical backing behind both aliases
    // A participant may continue until it reaches its safepoint.
    let worker = thread::spawn(move || {
        while guest.safepoint().is_ok() {}
        guest
    });
    let quiesced = coordinator.quiesce(LONG).unwrap();
    assert_eq!(quiesced.requests(), []);
    let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    assert_eq!(sealed.versions().len(), 1);
    coordinator
        .service(&mut sealed, |access| {
            access.write(DATA, &9u64.to_le_bytes())
        })
        .unwrap();
    coordinator.cancel();
    let guest = worker.join().unwrap();
    guest.exit();
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    let (log, overflow) = coordinator.model_log();
    assert!(!overflow);
    let operations: Vec<_> = log.iter().map(|op| (op.operation, op.result)).collect();
    assert_eq!(
        operations,
        [
            (Operation::Prepare, Ok(())),
            (Operation::Begin, Ok(())),
            (Operation::Seal, Ok(())),
            (Operation::Lend, Ok(())),
            (Operation::Release, Ok(())),
            (Operation::Close, Ok(())),
        ]
    );
    // Closing released ownership; the service write is canonical.
    let mut out = [0; 8];
    memory.read_exact(DATA, &mut out).unwrap();
    assert_eq!(u64_at(out), 9);
}

#[test]
fn tight_loop_stops_at_its_safepoint_without_an_import() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || -> Result<(), Error> {
        let mut counter = 0u64;
        loop {
            counter += 1;
            guest.write(DATA, &counter.to_le_bytes())?;
            if let Err(error) = guest.safepoint() {
                guest.exit();
                return Err(error);
            }
        }
    });
    for round in 0..3 {
        let mut sealed = coordinator
            .seal(coordinator.quiesce(LONG).unwrap())
            .map_err(|e| e.1)
            .unwrap();
        // Parked: the counter cannot change across two separate services.
        let read = |sealed: &mut _| {
            coordinator
                .service(sealed, |access| {
                    let mut out = [0; 8];
                    access.read(DATA, &mut out)?;
                    Ok(u64_at(out))
                })
                .unwrap()
        };
        let first = read(&mut sealed);
        thread::yield_now();
        assert_eq!(read(&mut sealed), first, "round {round}");
        let version = sealed.versions()[0].1;
        assert_eq!(version, first); // each guest write advanced the version once
        if round < 2 {
            coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        } else {
            coordinator.cancel();
            assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
            coordinator.close(sealed).map_err(|e| e.1).unwrap();
            return;
        }
    }
}

#[test]
fn admission_rejects_late_entry_and_callback_reentry() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let (tx, rx) = mpsc::channel();
    let quiescing = coordinator.clone();
    let worker = thread::spawn(move || {
        // Late entry while the driver waits for this participant's ack.
        while !quiescing.wait_for_request(LONG).unwrap() {}
        tx.send(quiescing.enter().err()).unwrap();
        let result = guest.safepoint();
        (guest, result)
    });
    let mut sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    assert_eq!(rx.recv().unwrap(), Some(Error::Busy));
    assert_eq!(coordinator.enter().err(), Some(Error::Busy)); // sealed
    let reentry = coordinator.service(&mut sealed, |_| Ok(coordinator.enter().err()));
    assert_eq!(reentry, Ok(Some(Error::Reentry)));
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let (guest, result) = worker.join().unwrap();
    assert_eq!(result, Ok(()));
    // Readmitted: admission is open again until the roster limit.
    let mut extra = vec![guest];
    while extra.len() < MAX_PARTICIPANTS {
        extra.push(coordinator.enter().unwrap());
    }
    assert_eq!(coordinator.enter().err(), Some(Error::Limit));
    extra.into_iter().for_each(|p| p.exit());
}

#[test]
fn unacknowledged_helper_times_out_and_closes_the_session() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut helper = coordinator.enter().unwrap();
    let (release, blocked) = mpsc::channel::<()>();
    let worker = thread::spawn(move || {
        blocked.recv().unwrap(); // never polls while the driver waits
        let late = helper.write(DATA, &[1]);
        let poll = helper.safepoint();
        helper.exit();
        (late, poll)
    });
    let result = coordinator.quiesce(Duration::from_millis(50));
    assert_eq!(result.err(), Some(Error::QuiescenceTimeout));
    assert_eq!(coordinator.failure(), Some(Error::QuiescenceTimeout));
    assert_eq!(coordinator.enter().err(), Some(Error::Closed));
    assert_eq!(
        coordinator.quiesce(LONG).err(),
        Some(Error::Closed),
        "timeout is terminal, not retried"
    );
    release.send(()).unwrap();
    let (late, poll) = worker.join().unwrap();
    assert_eq!(late, Err(Error::Closed)); // the late writer cannot write
    assert_eq!(poll, Err(Error::Closed));
    // Ownership is retained (quarantined), not released to ordinary writers.
    assert_eq!(
        memory.write_exact(DATA, &[1]),
        Err(MemoryError::Busy),
        "an unproved stop keeps the backing owned"
    );
}

#[test]
fn lost_participant_is_not_an_acknowledgment() {
    let memory = memory();
    let coordinator = start(&memory);
    let guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let _guest = guest;
        panic!("guest worker died");
    });
    assert!(worker.join().is_err());
    assert_eq!(
        coordinator.quiesce(LONG).err(),
        Some(Error::ParticipantLost)
    );
    assert_eq!(coordinator.failure(), Some(Error::ParticipantLost));
}

#[test]
fn every_participant_acknowledges_and_a_late_writer_is_sealed() {
    let memory = memory();
    let coordinator = start(&memory);
    let workers = 4;
    let barrier = Arc::new(Barrier::new(workers + 1));
    let mut handles = Vec::new();
    for index in 0..workers as u64 {
        let mut guest = coordinator.enter().unwrap();
        let barrier = barrier.clone();
        let poll = coordinator.clone();
        handles.push(thread::spawn(move || -> Result<(), Error> {
            barrier.wait();
            // Each writes after the stop request and before its own ack.
            while !poll.wait_for_request(LONG).unwrap() {}
            guest.write(GuestVa(DATA.0 + 8 * index), &(index + 1).to_le_bytes())?;
            loop {
                if let Err(error) = guest.safepoint() {
                    guest.exit();
                    return Err(error);
                }
            }
        }));
    }
    barrier.wait();
    let quiesced = coordinator.quiesce(LONG).unwrap();
    let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    let bytes = coordinator
        .service(&mut sealed, |access| {
            let mut out = [0; 32];
            access.read(DATA, &mut out)?;
            Ok(out)
        })
        .unwrap();
    for index in 0..workers {
        let value = u64::from_le_bytes(bytes[index * 8..][..8].try_into().unwrap());
        assert_eq!(value, index as u64 + 1, "write before ack was lost");
    }
    // Four writes, each advancing the one writable backing's version.
    assert_eq!(sealed.versions()[0].1, 4);
    coordinator.cancel();
    for handle in handles {
        assert_eq!(handle.join().unwrap(), Err(Error::Cancelled));
    }
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn import_is_a_phase_transfer_with_a_blocking_wait_outside_access() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    guest.write(DATA, &40u64.to_le_bytes()).unwrap();
    // During the CPU epoch ordinary checked writers cannot touch guest memory.
    assert_eq!(memory.write_exact(DATA, &[0]), Err(MemoryError::Busy));
    let worker = thread::spawn(move || {
        let result = guest.call(Request {
            args: [1, DATA.0, 0, 0, 0, 0],
        });
        let mut out = [0; 8];
        guest.read(DATA, &mut out).unwrap();
        guest.exit();
        (result, u64_at(out))
    });
    assert!(coordinator.wait_for_request(LONG).unwrap());
    let mut sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let requests: Vec<_> = sealed.requests().collect();
    assert_eq!(requests.len(), 1);
    let (id, request) = requests[0];
    let address = GuestVa(request.args[1]);
    // Copy in, then block with no memory access lent: others may write.
    let input = coordinator
        .service(&mut sealed, |access| {
            let mut out = [0; 8];
            access.read(address, &mut out)?;
            Ok(u64_at(out))
        })
        .unwrap();
    memory.write_exact(DATA, &1u64.to_le_bytes()).unwrap();
    // Copy out after revalidating the bytes under fresh access.
    let result = coordinator
        .service(&mut sealed, |access| {
            let mut out = [0; 8];
            access.read(address, &mut out)?;
            let value = input + u64_at(out) + 1;
            access.write(address, &value.to_le_bytes())?;
            Ok(value)
        })
        .unwrap();
    coordinator.respond(&mut sealed, id, Ok(result)).unwrap();
    assert_eq!(
        coordinator.respond(&mut sealed, id, Ok(0)),
        Err(Error::OutOfOrder),
        "a request is answered once"
    );
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), (Ok(42), 42));
}

#[test]
fn cancelled_service_writes_nothing_and_never_readmits() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(Request {
            args: [6, 0, 0, 0, 0, 0],
        });
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap());
    let mut sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let (id, _) = sealed.requests().next().unwrap();
    // Unanswered requests block resume and keep the seal.
    let (back, error) = coordinator.resume(sealed).unwrap_err();
    assert_eq!(error, Error::OutOfOrder);
    sealed = back;
    // Cancellation arrives while a service holds access: access is still
    // released, and nothing is written after the cancellation is observed.
    let written = coordinator
        .service(&mut sealed, |access| {
            coordinator.cancel();
            let mut out = [0; 8];
            access.read(DATA, &mut out)?;
            Ok(false)
        })
        .unwrap();
    assert!(!written);
    let (log, _) = coordinator.model_log();
    let last = log.last().unwrap();
    assert_eq!((last.operation, last.result), (Operation::Release, Ok(())));
    // The participant was woken by cancellation, not by a response.
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    coordinator
        .respond(&mut sealed, id, Err(Error::Cancelled))
        .unwrap();
    let (sealed, error) = coordinator.resume(sealed).unwrap_err();
    assert_eq!(error, Error::Cancelled);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    let mut out = [0; 8];
    memory.read_exact(DATA, &mut out).unwrap();
    assert_eq!(u64_at(out), 0);
}

#[test]
fn code_pins_block_epochs_and_writers_of_their_backing_until_released() {
    let memory = memory();
    let code = memory.resolve(ByteRange::new(CODE, 8).unwrap()).unwrap();
    // A writable alias of the code backing, as code/data sharing would make.
    let backing = memory.snapshot_mappings(8).unwrap().entries()[2].backing;
    let range = ByteRange::new(GuestVa(0x40000), 4096).unwrap();
    memory
        .map(range, backing, 0, Protection::ReadWrite)
        .unwrap();
    // The audited executor retains read leases on code it translated.
    let pin = memory.try_lease_read(code).unwrap();
    let port = ModelPort::new(memory.clone());
    let started = Coordinator::start(port, AddressMode::CheckedTranslated);
    assert_eq!(started.err(), Some(Error::Memory(MemoryError::Busy)));
    assert_eq!(
        memory.write_exact(GuestVa(0x40000), &[0x90]),
        Err(MemoryError::Busy)
    );
    drop(pin);
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    guest.write(GuestVa(0x40000), &[0x90]).unwrap();
    guest.exit();
}

#[test]
fn resume_busy_keeps_the_seal_for_a_later_attempt() {
    let memory = memory();
    let coordinator = start(&memory);
    let guest = coordinator.enter().unwrap();
    let parked = coordinator.clone();
    let worker = thread::spawn(move || {
        let mut guest = guest;
        while !parked.wait_for_request(LONG).unwrap() {}
        let result = guest.safepoint();
        guest.exit();
        result
    });
    let sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    // An external writer holds the data backing: resume is Busy, kept sealed.
    let data = memory.resolve(ByteRange::new(DATA, 8).unwrap()).unwrap();
    let writer = memory.try_lease(data).unwrap();
    let (sealed, error) = coordinator.resume(sealed).unwrap_err();
    assert_eq!(error, Error::Memory(MemoryError::Busy));
    assert_eq!(coordinator.failure(), None);
    drop(writer);
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(()));
}

#[test]
fn capabilities_from_another_coordinator_are_stale() {
    let first = start(&memory());
    let second = start(&memory());
    let a = first
        .seal(first.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let b = second.quiesce(LONG).unwrap();
    // A rejected capability is handed back intact, so its owner can go on.
    let (b, error) = first.seal(b).err().unwrap();
    assert_eq!(error, Error::StaleCapability);
    let (a, error) = second.resume(a).unwrap_err();
    assert_eq!(error, Error::StaleCapability);
    let (a, error) = second.close(a).unwrap_err();
    assert_eq!(error, Error::StaleCapability);
    first.close(a).map_err(|e| e.1).unwrap();
    let b = second.seal(b).map_err(|e| e.1).unwrap();
    second.close(b).map_err(|e| e.1).unwrap();
}

#[test]
fn a_lost_participant_ends_quiescence_without_waiting_for_the_timeout() {
    let memory = memory();
    let coordinator = start(&memory);
    let helper = coordinator.enter().unwrap(); // never acknowledges
    let lost = coordinator.enter().unwrap();
    let waiter = coordinator.clone();
    let dropper = thread::spawn(move || {
        while !waiter.wait_for_request(LONG).unwrap() {}
        drop(lost);
    });
    let started = Instant::now();
    assert_eq!(
        coordinator.quiesce(LONG).err(),
        Some(Error::ParticipantLost)
    );
    assert!(started.elapsed() < LONG / 2, "waited for the timeout");
    dropper.join().unwrap();
    helper.exit();
}

#[test]
fn a_pending_import_closes_admission_before_quiescence() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(Request { args: [0; 6] });
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap());
    assert_eq!(coordinator.enter().err(), Some(Error::Busy));
    let mut sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let (id, _) = sealed.requests().next().unwrap();
    coordinator.respond(&mut sealed, id, Ok(5)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(5));
}

#[test]
fn cancellation_in_the_cpu_phase_stops_a_running_loop() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = loop {
            if let Err(error) = guest.write(DATA, &[1]).and_then(|_| guest.safepoint()) {
                break error;
            }
        };
        guest.exit();
        result
    });
    coordinator.cancel();
    assert_eq!(worker.join().unwrap(), Error::Cancelled);
    assert_eq!(coordinator.enter().err(), Some(Error::Cancelled));
    let sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn unbounded_timeouts_wait_without_a_deadline_instead_of_panicking() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        while guest.safepoint().is_ok() {}
        guest.exit();
    });
    let sealed = coordinator
        .seal(coordinator.quiesce(Duration::MAX).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    coordinator.cancel();
    worker.join().unwrap();
    assert_eq!(
        coordinator.wait_for_request(Duration::MAX),
        Err(Error::Cancelled)
    );
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
}

/// A port whose guest writes panic, standing in for a provider bug.
struct PanickingPort(ModelPort);
impl MemoryPort for PanickingPort {
    fn kind(&self) -> PortKind {
        self.0.kind()
    }
    fn prepare_address_space(&mut self, mode: AddressMode) -> Result<u64, Error> {
        self.0.prepare_address_space(mode)
    }
    fn begin_cpu_epoch(&mut self, space: u64) -> Result<u64, Error> {
        self.0.begin_cpu_epoch(space)
    }
    fn read(&mut self, epoch: u64, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        self.0.read(epoch, address, out)
    }
    fn write(&mut self, _: u64, _: GuestVa, _: &[u8]) -> Result<(), Error> {
        panic!("provider bug")
    }
    fn check(&self, epoch: u64, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        self.0.check(epoch, address, len, write)
    }
    fn seal_cpu_epoch(&mut self, quiesced: &QuiescedEpoch) -> Result<Vec<(BackingId, u64)>, Error> {
        self.0.seal_cpu_epoch(quiesced)
    }
    fn lend_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        self.0.lend_service_access(epoch)
    }
    fn release_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        self.0.release_service_access(epoch)
    }
    fn resume_cpu_epoch(&mut self, epoch: u64) -> Result<u64, Error> {
        self.0.resume_cpu_epoch(epoch)
    }
    fn close(&mut self, epoch: u64) -> Result<(), Error> {
        self.0.close(epoch)
    }
}

#[test]
fn a_panic_under_the_lock_ends_the_session_and_wakes_parked_participants() {
    let memory = memory();
    let port = PanickingPort(ModelPort::new(memory.clone()));
    let coordinator = Arc::new(Coordinator::start(port, AddressMode::CheckedTranslated).unwrap());
    let mut parked = coordinator.enter().unwrap();
    let mut faulty = coordinator.enter().unwrap();
    let waiter = thread::spawn(move || {
        let result = parked.call(Request { args: [0; 6] });
        parked.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap());
    let crash = thread::spawn(move || faulty.write(DATA, &[1]));
    assert!(crash.join().is_err());
    assert_eq!(waiter.join().unwrap(), Err(Error::Closed));
    assert_eq!(coordinator.failure(), Some(Error::Host));
    assert_eq!(coordinator.quiesce(LONG).err(), Some(Error::Closed));
}
