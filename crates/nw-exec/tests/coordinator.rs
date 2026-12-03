//! Coordinator phase, safepoint and import-boundary proofs over the model port.
//! Model evidence only: no native access, no GPU. See EXECUTION_COORDINATOR.md.
use nw_exec::Error;
use nw_exec::coordinator::{
    AddressMode, Call, Coordinator, ImportId, MAX_CALLBACK_DEPTH, MAX_PARTICIPANTS, MemoryPort,
    ModelPort, Operation, Participant, ParticipantId, PortKind, QuiescedEpoch, Reply, Request,
    Sealed, WaitToken, Wakeup,
};
use nw_memory::{Backend, BackingId, ByteRange, Error as MemoryError, GuestVa, Memory, Protection};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread::{self, JoinHandle};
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
/// The guest stack pointer used by calls that pass no stack arguments.
const STACK: GuestVa = GuestVa(DATA.0 + 0x800);
fn request(import: u32, args: [u64; 6]) -> Request {
    Request {
        import: ImportId(import),
        args,
        rsp: STACK,
    }
}
/// A guest return value in RAX, with RDX zero.
fn value(rax: u64) -> Reply {
    Reply::Return { rax, rdx: 0 }
}
/// A guest error code the test services choose: an ordinary return value.
const EFAULT: u64 = -14i64 as u64;
fn seal_now(coordinator: &Coordinator<ModelPort>) -> Sealed {
    let quiesced = coordinator.quiesce(LONG).unwrap();
    coordinator.seal(quiesced).map_err(|e| e.1).unwrap()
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
    assert_eq!(quiesced.calls(), []);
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
        while !quiescing.wait_for_request(LONG).unwrap().is_request() {}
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
            while !poll.wait_for_request(LONG).unwrap().is_request() {}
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
        let result = guest.call(request(1, [1, DATA.0, 0, 0, 0, 0]));
        let mut out = [0; 8];
        guest.read(DATA, &mut out).unwrap();
        guest.exit();
        (result, u64_at(out))
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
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
    coordinator.respond(&mut sealed, id, value(result)).unwrap();
    assert_eq!(
        coordinator.respond(&mut sealed, id, value(0)),
        Err(Error::OutOfOrder),
        "a request is answered once"
    );
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), (Ok(value(42)), 42));
}

#[test]
fn cancelled_service_writes_nothing_and_never_readmits() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(request(6, [6, 0, 0, 0, 0, 0]));
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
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
    coordinator.respond(&mut sealed, id, value(0)).unwrap();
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
        while !parked.wait_for_request(LONG).unwrap().is_request() {}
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
        while !waiter.wait_for_request(LONG).unwrap().is_request() {}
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
        let result = guest.call(request(0, [0; 6]));
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    assert_eq!(coordinator.enter().err(), Some(Error::Busy));
    let mut sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let (id, _) = sealed.requests().next().unwrap();
    coordinator.respond(&mut sealed, id, value(5)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(value(5)));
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
        let result = parked.call(request(0, [0; 6]));
        parked.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let crash = thread::spawn(move || faulty.write(DATA, &[1]));
    assert!(crash.join().is_err());
    assert_eq!(waiter.join().unwrap(), Err(Error::Closed));
    assert_eq!(coordinator.failure(), Some(Error::Host));
    assert_eq!(coordinator.quiesce(LONG).err(), Some(Error::Closed));
}

#[test]
fn import_id_and_rsp_reach_the_service_and_stack_arguments_are_checked() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let rsp = GuestVa(DATA.0 + 0x100);
    // At the call, the seventh integer argument is at rsp + 8.
    guest
        .write(GuestVa(rsp.0 + 8), &700u64.to_le_bytes())
        .unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(Request {
            import: ImportId(7),
            args: [1, 2, 3, 4, 5, 6],
            rsp,
        });
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let mut sealed = seal_now(&coordinator);
    let (id, call) = sealed.requests().next().unwrap();
    assert_eq!((call.import, call.rsp), (ImportId(7), rsp));
    let seventh = coordinator
        .service(&mut sealed, |access| {
            let mut out = [0; 8];
            access.read(GuestVa(call.rsp.0 + 8), &mut out)?;
            Ok(u64_at(out))
        })
        .unwrap();
    // A stack argument outside guest memory is a checked error, not a read.
    let outside = coordinator.service(&mut sealed, |access| {
        access.read(GuestVa(CODE.0 + 4096 - 4), &mut [0; 8])
    });
    assert_eq!(outside, Err(Error::Memory(MemoryError::OutOfBounds)));
    let sum = call.args.iter().sum::<u64>() + seventh;
    coordinator.respond(&mut sealed, id, value(sum)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(value(721)));
}

#[test]
fn a_guest_error_is_a_return_value_and_a_host_failure_aborts() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let first = guest.call(request(1, [0; 6]));
        // The guest goes on after a guest error code.
        let write = guest.write(DATA, &3u64.to_le_bytes());
        let second = guest.call(request(2, [0; 6]));
        guest.exit();
        (first, write, second)
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let mut sealed = seal_now(&coordinator);
    let (id, _) = sealed.requests().next().unwrap();
    let einval = Reply::Return {
        rax: -22i64 as u64,
        rdx: 0,
    };
    coordinator.respond(&mut sealed, id, einval).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let sealed = seal_now(&coordinator);
    assert_eq!(coordinator.failure(), None);
    assert_eq!(sealed.requests().next().unwrap().1.import, ImportId(2));
    // A host failure never reaches the guest as a reply: it aborts.
    let other = start(&self::memory());
    let (sealed, error) = other.abort(sealed, Error::Host).unwrap_err();
    assert_eq!(
        error,
        Error::StaleCapability,
        "a rejected seal is handed back"
    );
    coordinator
        .abort(sealed, Error::Host)
        .map_err(|e| e.1)
        .unwrap();
    assert_eq!(coordinator.failure(), Some(Error::Host));
    let (first, write, second) = worker.join().unwrap();
    assert_eq!(first, Ok(einval));
    assert_eq!(write, Ok(()));
    assert_eq!(second, Err(Error::Closed));
    assert_eq!(coordinator.quiesce(LONG).err(), Some(Error::Closed));
    let sealed = seal_now(&other);
    other.close(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn a_panicking_service_ends_the_session() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(request(1, [0; 6]));
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let mut sealed = seal_now(&coordinator);
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        coordinator.service(&mut sealed, |_| -> Result<(), Error> { panic!("host bug") })
    }));
    assert!(panicked.is_err());
    assert_eq!(coordinator.failure(), Some(Error::ImportPanic));
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    let (_, error) = coordinator.close(sealed).unwrap_err();
    assert_eq!(error, Error::Closed);
}

/// Admits one participant that calls `import` and is answered with a block.
/// Returns in the CPU phase, with the participant blocked.
fn block_one(
    coordinator: &Coordinator<ModelPort>,
    import: u32,
) -> (WaitToken, JoinHandle<Result<Reply, Error>>) {
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(request(import, [0; 6]));
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let mut sealed = seal_now(coordinator);
    let (id, _) = sealed.requests().next().unwrap();
    let token = coordinator.block(&mut sealed, id).unwrap();
    assert_eq!(token.participant(), id);
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    (token, worker)
}

#[test]
fn a_blocked_wait_lets_others_run_and_completes_after_a_later_epoch() {
    let memory = memory();
    let coordinator = start(&memory);
    let out = GuestVa(DATA.0 + 0x200);
    let mut waiter = coordinator.enter().unwrap();
    let mut writer = coordinator.enter().unwrap();
    let writer_id = writer.id();
    let waiting = thread::spawn(move || {
        let result = waiter.call(request(1, [out.0, 0, 0, 0, 0, 0]));
        let mut bytes = [0; 8];
        let read = waiter.read(out, &mut bytes).map(|()| u64_at(bytes));
        waiter.exit();
        (result, read)
    });
    let (progress, written) = mpsc::sync_channel(1);
    let writing = thread::spawn(move || {
        let mut counter = 0u64;
        loop {
            counter += 1;
            let step = writer.write(DATA, &counter.to_le_bytes());
            if let Err(error) = step.and_then(|()| writer.safepoint()) {
                writer.exit();
                return error;
            }
            let _ = progress.try_send(counter);
        }
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let mut sealed = seal_now(&coordinator);
    let requests: Vec<_> = sealed.requests().collect();
    assert_eq!(requests.len(), 1);
    let (id, call) = requests[0];
    let token = coordinator.block(&mut sealed, id).unwrap();
    // A request is answered once, by `block` or `respond`.
    assert_eq!(
        coordinator.block(&mut sealed, id).err(),
        Some(Error::OutOfOrder)
    );
    assert_eq!(
        coordinator.respond(&mut sealed, id, value(0)),
        Err(Error::OutOfOrder)
    );
    // Completing in the epoch that blocked is out of order: no wait yet.
    let (token, error) = coordinator
        .complete(&mut sealed, token, value(0))
        .unwrap_err();
    assert_eq!(error, Error::OutOfOrder);
    while written.try_recv().is_ok() {}
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    // The writer runs while the waiter is blocked, across epochs that do not
    // complete the wait: the waiter stays blocked through their resumes.
    written.recv_timeout(LONG).unwrap();
    for _ in 0..2 {
        let sealed = seal_now(&coordinator);
        while written.try_recv().is_ok() {}
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        written.recv_timeout(LONG).unwrap();
    }
    // Quiescence waits for the writer only.
    let quiesced = coordinator.quiesce(LONG).unwrap();
    assert_eq!(quiesced.roster(), 1 << writer_id.index());
    assert!(quiesced.calls().is_empty());
    let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    // Revalidate under this epoch's access and copy the result out.
    let latest = coordinator
        .service(&mut sealed, |access| {
            let destination = GuestVa(call.args[0]);
            access.check(destination, 8, true)?;
            let mut bytes = [0; 8];
            access.read(DATA, &mut bytes)?;
            let latest = u64_at(bytes);
            access.write(destination, &(latest + 1000).to_le_bytes())?;
            Ok(latest)
        })
        .unwrap();
    assert!(latest >= 1);
    coordinator
        .complete(&mut sealed, token, value(latest))
        .unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let (result, read) = waiting.join().unwrap();
    assert_eq!(result, Ok(value(latest)));
    assert_eq!(read, Ok(latest + 1000));
    coordinator.cancel();
    assert_eq!(writing.join().unwrap(), Error::Cancelled);
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn stale_and_early_completions_reject_and_hand_the_token_back() {
    let first = start(&memory());
    let second = start(&memory());
    // The same slot in both coordinators: only the identity differs.
    let (a, a_worker) = block_one(&first, 1);
    let (b, b_worker) = block_one(&second, 2);
    let mut a_sealed = seal_now(&first);
    let mut b_sealed = seal_now(&second);
    let (b, error) = first.complete(&mut a_sealed, b, value(1)).unwrap_err();
    assert_eq!(error, Error::StaleCapability);
    let (a, error) = second.complete(&mut a_sealed, a, value(1)).unwrap_err();
    assert_eq!(
        error,
        Error::StaleCapability,
        "sealed epoch of another coordinator"
    );
    let (a, error) = first.complete(&mut b_sealed, a, value(1)).unwrap_err();
    assert_eq!(error, Error::StaleCapability, "own token, another's seal");
    // The rejected tokens still complete their own waits.
    first.complete(&mut a_sealed, a, value(10)).unwrap();
    second.complete(&mut b_sealed, b, value(20)).unwrap();
    first.resume(a_sealed).map_err(|e| e.1).unwrap();
    second.resume(b_sealed).map_err(|e| e.1).unwrap();
    assert_eq!(a_worker.join().unwrap(), Ok(value(10)));
    assert_eq!(b_worker.join().unwrap(), Ok(value(20)));
    for coordinator in [first, second] {
        let sealed = seal_now(&coordinator);
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
    }
}

#[test]
fn cancel_wakes_a_blocked_waiter_and_rejects_its_token() {
    let memory = memory();
    let coordinator = start(&memory);
    let (token, worker) = block_one(&coordinator, 1);
    coordinator.cancel();
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    let mut sealed = seal_now(&coordinator);
    let (_, error) = coordinator
        .complete(&mut sealed, token, value(1))
        .unwrap_err();
    assert_eq!(error, Error::Cancelled);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn a_completed_wait_rejoins_only_at_resume_and_close_wakes_it() {
    let memory = memory();
    let coordinator = start(&memory);
    let (token, worker) = block_one(&coordinator, 1);
    let mut sealed = seal_now(&coordinator);
    coordinator.complete(&mut sealed, token, value(1)).unwrap();
    // Closing instead of resuming never runs the completed participant.
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
}

#[test]
fn one_eight_and_sixty_four_blocked_waiters() {
    for count in [1, 8, MAX_PARTICIPANTS] {
        let memory = memory();
        let coordinator = start(&memory);
        // Admit all before any calls: a pending call closes admission.
        let guests: Vec<_> = (0..count).map(|_| coordinator.enter().unwrap()).collect();
        if count == MAX_PARTICIPANTS {
            assert_eq!(coordinator.enter().err(), Some(Error::Limit));
        }
        let workers: Vec<_> = (0..count as u64)
            .zip(guests)
            .map(|(index, mut guest)| {
                thread::spawn(move || {
                    let result = guest.call(request(1, [index, 0, 0, 0, 0, 0]));
                    guest.exit();
                    (index, result)
                })
            })
            .collect();
        assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
        let mut sealed = seal_now(&coordinator);
        let calls: Vec<_> = sealed.requests().collect();
        assert_eq!(calls.len(), count);
        let tokens: Vec<_> = calls
            .iter()
            .map(|&(id, call)| (coordinator.block(&mut sealed, id).unwrap(), call.args[0]))
            .collect();
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        // Every participant is blocked: quiescence has nobody to wait for.
        let quiesced = coordinator.quiesce(Duration::ZERO).unwrap();
        assert_eq!((quiesced.roster(), quiesced.calls().len()), (0, 0));
        let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        for (token, index) in tokens {
            coordinator
                .complete(&mut sealed, token, value(index * 2 + 1))
                .unwrap();
        }
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        for worker in workers {
            let (index, result) = worker.join().unwrap();
            assert_eq!(result, Ok(value(index * 2 + 1)), "{count} waiters");
        }
        let sealed = seal_now(&coordinator);
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
    }
}

#[test]
fn check_makes_multi_output_services_all_or_nothing() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let first = GuestVa(DATA.0 + 0x300);
    let worker = thread::spawn(move || {
        // Two outputs: the second is read-only code.
        let bad = guest.call(request(1, [first.0, CODE.0, 0, 0, 0, 0]));
        let good = guest.call(request(1, [first.0, first.0 + 8, 0, 0, 0, 0]));
        guest.exit();
        (bad, good)
    });
    // A bad destination is the guest's error: the service returns a guest
    // code after checking every output, before writing any.
    let outputs = |access: &mut nw_exec::coordinator::ServiceAccess<'_, ModelPort>,
                   call: Request|
     -> Result<u64, Error> {
        let destinations = [GuestVa(call.args[0]), GuestVa(call.args[1])];
        for destination in destinations {
            if access.check(destination, 8, true).is_err() {
                return Ok(EFAULT);
            }
        }
        for (index, destination) in destinations.into_iter().enumerate() {
            access.write(destination, &(index as u64 + 1).to_le_bytes())?;
        }
        Ok(0)
    };
    let mut replies = Vec::new();
    for _ in 0..2 {
        assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
        let mut sealed = seal_now(&coordinator);
        let (id, call) = sealed.requests().next().unwrap();
        let reply = value(
            coordinator
                .service(&mut sealed, |access| outputs(access, call))
                .unwrap(),
        );
        let first_output = coordinator
            .service(&mut sealed, |access| {
                let mut bytes = [0; 8];
                access.read(first, &mut bytes)?;
                Ok(u64_at(bytes))
            })
            .unwrap();
        replies.push((reply, first_output));
        coordinator.respond(&mut sealed, id, reply).unwrap();
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    }
    assert_eq!(
        replies,
        [
            // Nothing was written when the second destination was invalid.
            (value(EFAULT), 0),
            (value(0), 1),
        ]
    );
    let (bad, good) = worker.join().unwrap();
    assert_eq!(bad, Ok(value(EFAULT)));
    assert_eq!(good, Ok(value(0)));
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    let mut second = [0; 8];
    memory
        .read_exact(GuestVa(first.0 + 8), &mut second)
        .unwrap();
    assert_eq!(u64_at(second), 2);
}

#[test]
fn a_copy_that_fails_after_a_write_ends_the_session() {
    // Two writable backings; the test holds a read lease on the second.
    let memory = memory();
    let second = memory.allocate(4096).unwrap();
    let range = ByteRange::new(GuestVa(0x50000), 4096).unwrap();
    let mapping = memory.map(range, second, 0, Protection::ReadWrite).unwrap();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(request(1, [DATA.0, 0x50000, 0, 0, 0, 0]));
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
    let mut sealed = seal_now(&coordinator);
    let (_, call) = sealed.requests().next().unwrap();
    // Another owner reads the second backing while the epoch is sealed.
    let reader = memory.try_lease_read(mapping).unwrap();
    // Before any write, a failed copy is an ordinary, recoverable error.
    let early = coordinator.service(&mut sealed, |access| {
        access.read(GuestVa(0x60000), &mut [0; 8])
    });
    assert_eq!(early, Err(Error::Memory(MemoryError::OutOfBounds)));
    assert_eq!(coordinator.failure(), None);
    let copies = coordinator.service(&mut sealed, |access| {
        let destinations = [GuestVa(call.args[0]), GuestVa(call.args[1])];
        for destination in destinations {
            access.check(destination, 8, true)?; // contention is not checked
        }
        let first = access.write(destinations[0], &1u64.to_le_bytes());
        let second = access.write(destinations[1], &2u64.to_le_bytes());
        Ok((first, second))
    });
    // The second write found the backing Busy after the first landed: the
    // session failed instead of handing a partial result back.
    assert_eq!(copies, Err(Error::Closed));
    assert_eq!(coordinator.failure(), Some(Error::Host));
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    drop(reader);
    let (_, error) = coordinator.close(sealed).unwrap_err();
    assert_eq!(error, Error::Closed);
}

#[test]
fn dropping_an_uncompleted_wait_token_ends_the_session() {
    let memory = memory();
    let coordinator = start(&memory);
    let (token, worker) = block_one(&coordinator, 1);
    drop(token);
    assert_eq!(coordinator.failure(), Some(Error::ParticipantLost));
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    assert_eq!(coordinator.quiesce(LONG).err(), Some(Error::Closed));
}

#[test]
fn a_notification_wakes_the_driver_and_is_not_lost_before_the_wait() {
    let memory = memory();
    let coordinator = start(&memory);
    let notifier = coordinator.notifier();
    // Sent before the wait: the wait returns at once, and only once.
    notifier.notify();
    let started = Instant::now();
    assert_eq!(coordinator.wait_for_request(LONG), Ok(Wakeup::Notified));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        coordinator.wait_for_request(Duration::ZERO),
        Ok(Wakeup::Timeout)
    );
    // Sent while the driver waits, from another thread.
    let remote = notifier.clone();
    let sender = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        remote.notify();
    });
    let started = Instant::now();
    assert_eq!(coordinator.wait_for_request(LONG), Ok(Wakeup::Notified));
    assert!(started.elapsed() < Duration::from_secs(5));
    sender.join().unwrap();
}

/// A notification sent while the driver spins (its lock released, before
/// it sleeps) wakes it too: without a generation bump the driver went to
/// sleep with the notification pending until its timeout.
#[test]
fn a_notification_during_the_wait_spin_is_not_lost() {
    let memory = memory();
    let coordinator = start(&memory);
    let notifier = coordinator.notifier();
    let barrier = Arc::new(Barrier::new(2));
    let (remote, gate) = (notifier.clone(), barrier.clone());
    let rounds = 2000;
    let sender = thread::spawn(move || {
        for _ in 0..rounds {
            gate.wait();
            remote.notify();
        }
    });
    // Each wakeup takes microseconds. A lost one still returns `Notified`
    // at the deadline (the flag is read first), so only the time shows
    // it: the first lost wakeup fails the test at its 5 s deadline.
    for round in 0..rounds {
        barrier.wait();
        let started = Instant::now();
        let wake = coordinator.wait_for_request(Duration::from_secs(5));
        let took = started.elapsed();
        assert_eq!(wake, Ok(Wakeup::Notified), "round {round}");
        assert!(took < Duration::from_secs(1), "round {round}: {took:?}");
    }
    sender.join().unwrap();
}

#[test]
fn a_request_wins_over_a_pending_notification_which_stays() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    coordinator.notifier().notify();
    let worker = thread::spawn(move || {
        let reply = guest.call(request(1, [0; 6]));
        guest.exit();
        reply
    });
    // The request may arrive after the notification is seen.
    let mut seen = Vec::new();
    while !seen.contains(&Wakeup::Request) {
        seen.push(coordinator.wait_for_request(LONG).unwrap());
    }
    let mut sealed = seal_now(&coordinator);
    let (id, _) = sealed.requests().next().unwrap();
    coordinator.respond(&mut sealed, id, value(7)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(value(7)));
    // The notification was taken exactly once.
    let notified = seen.iter().filter(|w| **w == Wakeup::Notified).count();
    let pending = coordinator.wait_for_request(Duration::ZERO).unwrap();
    assert_eq!(notified + usize::from(pending == Wakeup::Notified), 1);
}

#[test]
fn a_notifier_outliving_its_coordinator_does_nothing() {
    let memory = memory();
    let coordinator = start(&memory);
    let notifier = coordinator.notifier();
    drop(coordinator);
    notifier.notify();
}

#[test]
fn a_reserved_participant_runs_only_from_the_next_resume() {
    let memory = memory();
    let coordinator = start(&memory);
    // A participant asks for a thread; the service reserves it.
    let mut creator = coordinator.enter().unwrap();
    let creating = thread::spawn(move || {
        let reply = creator.call(request(0, [0; 6]));
        (creator, reply)
    });
    let mut sealed = seal_now(&coordinator);
    let (id, _) = sealed.requests().next().unwrap();
    let mut reserved = coordinator.reserve(&sealed).unwrap();
    assert_ne!(reserved.id(), id);
    // Before `resume` it has no memory access and cannot park; the service
    // writes its initial state.
    assert_eq!(reserved.write(DATA, &[1]), Err(Error::OutOfOrder));
    assert_eq!(reserved.safepoint(), Err(Error::OutOfOrder));
    coordinator
        .service(&mut sealed, |access| access.write(DATA, &[0x42]))
        .unwrap();
    coordinator.respond(&mut sealed, id, value(9)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let (mut creator, reply) = creating.join().unwrap();
    assert_eq!(reply, Ok(value(9)));
    // Now it runs: it sees the service's write, and the next quiescence
    // waits for it like any running participant.
    let mut byte = [0];
    reserved.read(DATA, &mut byte).unwrap();
    assert_eq!(byte, [0x42]);
    let worker = thread::spawn(move || {
        let reply = reserved.call(request(1, [0; 6]));
        (reserved, reply)
    });
    let creating = thread::spawn(move || {
        while creator.safepoint().is_ok() {}
        creator
    });
    let mut sealed = seal_now(&coordinator);
    let (id, request) = sealed.requests().next().unwrap();
    assert_eq!(request.import, ImportId(1));
    coordinator.respond(&mut sealed, id, value(3)).unwrap();
    coordinator.cancel();
    let _ = coordinator.resume(sealed);
    let (reserved, reply) = worker.join().unwrap();
    assert_eq!(reply, Err(Error::Cancelled));
    reserved.exit();
    creating.join().unwrap().exit();
    assert_eq!(coordinator.failure(), None);
}

#[test]
fn reservations_count_toward_the_limit_and_need_a_sealed_epoch() {
    let memory = memory();
    let coordinator = start(&memory);
    let sealed = seal_now(&coordinator);
    let mut reserved: Vec<_> = (0..MAX_PARTICIPANTS)
        .map(|_| coordinator.reserve(&sealed).unwrap())
        .collect();
    assert_eq!(coordinator.reserve(&sealed).err(), Some(Error::Limit));
    // Quiescence does not wait for reserved slots: an exit before resume
    // frees one at once.
    reserved.pop().unwrap().exit();
    let again = coordinator.reserve(&sealed).unwrap();
    reserved.push(again);
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    // After the resume every reservation is running, so admission is full
    // and a reservation needs the next seal.
    assert_eq!(coordinator.enter().err(), Some(Error::Limit));
    for participant in reserved {
        participant.exit();
    }
    let other = start(&self::memory());
    let foreign = seal_now(&other);
    let quiesced = coordinator.quiesce(LONG).unwrap();
    let sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    assert_eq!(
        coordinator.reserve(&foreign).err(),
        Some(Error::StaleCapability)
    );
    // A reservation exited before resume never runs, and the session goes on.
    coordinator.reserve(&sealed).unwrap().exit();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(coordinator.failure(), None);
    other.close(foreign).map_err(|e| e.1).unwrap();
}

/// A scripted participant's callbacks, as the native runtime runs them: a
/// callback's body makes one import (import 1, with the callback's
/// arguments) and returns that import's RAX. Returns the first answer that
/// is not a callback.
fn follow(guest: &mut Participant<ModelPort>, mut reply: Reply) -> Result<Reply, Error> {
    while let Reply::Callback { args, .. } = reply {
        let inner = guest.call(request(1, args))?;
        let rax = match follow(guest, inner)? {
            Reply::Return { rax, .. } => rax,
            other => return Ok(other),
        };
        reply = guest.returned(rax)?;
    }
    Ok(reply)
}

#[test]
fn callbacks_nest_to_the_bound_and_each_result_continues_the_sequence() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    // No callback is in progress: a result is out of order, nothing parks.
    assert_eq!(guest.returned(0), Err(Error::OutOfOrder));
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]))?;
        let reply = follow(&mut guest, reply);
        guest.exit();
        reply
    });
    // Import 0 starts a callback; each callback's import (its depth in
    // args[0]) starts the next, up to the bound; the one beyond it is
    // refused and answered with 100; each result r is answered r + 1.
    let callback = |depth: u64| Reply::Callback {
        entry: CODE,
        args: [depth, 0, 0, 0, 0, 0],
    };
    let (mut refused, mut returned) = (0, Vec::new());
    while !worker.is_finished() {
        let Ok(quiesced) = coordinator.quiesce(LONG) else {
            break;
        };
        let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        let calls: Vec<_> = sealed.calls().collect();
        for (id, call) in calls {
            let reply = match call {
                Call::Import(r) if r.import == ImportId(0) => callback(1),
                Call::Import(r) if r.args[0] < u64::from(MAX_CALLBACK_DEPTH) => {
                    callback(r.args[0] + 1)
                }
                Call::Import(r) => {
                    let refusal = coordinator.respond(&mut sealed, id, callback(r.args[0] + 1));
                    assert_eq!(refusal, Err(Error::CallbackDepth));
                    refused += 1;
                    value(100)
                }
                Call::Returned { rax } => {
                    returned.push(rax);
                    value(rax + 1)
                }
                Call::Exiting { .. } => panic!("no exit call was asked for"),
            };
            coordinator.respond(&mut sealed, id, reply).unwrap();
        }
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    }
    // Eight results unwound the eight callbacks; import 0 got 108.
    assert_eq!(worker.join().unwrap(), Ok(value(108)));
    assert_eq!(refused, 1);
    assert_eq!(returned, [100, 101, 102, 103, 104, 105, 106, 107]);
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(coordinator.failure(), None);
}

#[test]
fn exit_calls_are_opt_in_and_answered_only_by_callbacks_or_exit() {
    let memory = memory();
    let coordinator = start(&memory);
    // Not asked for: the end is not a call, and nothing parks.
    let mut plain = coordinator.enter().unwrap();
    assert_eq!(plain.exiting(5), Ok(None));
    let slot = plain.id();
    plain.exit();
    let mut guest = coordinator.enter().unwrap();
    assert_eq!(guest.id(), slot);
    let extra = coordinator.enter().unwrap();
    let free = extra.id();
    extra.exit();
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]));
        tx.send(reply).unwrap();
        let reply = guest.exiting(9).map(|reply| reply.unwrap());
        let reply = reply.and_then(|reply| follow(&mut guest, reply));
        // An exit-level call is posted once.
        let again = guest.exiting(9);
        guest.exit();
        (reply, again)
    });
    let mut sealed = seal_now(&coordinator);
    let (id, call) = sealed.calls().next().unwrap();
    assert!(matches!(call, Call::Import(_)));
    // Only a slot of this epoch, of this session, can be asked.
    let other = start(&self::memory());
    let foreign = seal_now(&other);
    assert_eq!(
        coordinator.call_at_exit(&foreign, id),
        Err(Error::StaleCapability)
    );
    assert_eq!(
        coordinator.call_at_exit(&sealed, free),
        Err(Error::OutOfOrder)
    );
    coordinator.call_at_exit(&sealed, id).unwrap();
    coordinator.call_at_exit(&sealed, id).unwrap();
    coordinator.respond(&mut sealed, id, value(0)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(rx.recv().unwrap(), Ok(value(0)));
    // The end is a call: Return has no import to return to.
    let mut sealed = seal_now(&coordinator);
    let calls: Vec<_> = sealed.calls().collect();
    assert_eq!(calls, [(id, Call::Exiting { value: 9 })]);
    assert_eq!(sealed.requests().count(), 0);
    assert_eq!(
        coordinator.respond(&mut sealed, id, value(1)),
        Err(Error::OutOfOrder)
    );
    let callback = Reply::Callback {
        entry: CODE,
        args: [7, 0, 0, 0, 0, 0],
    };
    coordinator.respond(&mut sealed, id, callback).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    // The callback's import, then its result: still exit-level.
    let mut sealed = seal_now(&coordinator);
    let calls: Vec<_> = sealed.calls().collect();
    assert_eq!(calls, [(id, Call::Import(request(1, [7, 0, 0, 0, 0, 0])))]);
    coordinator.respond(&mut sealed, id, value(3)).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let mut sealed = seal_now(&coordinator);
    let calls: Vec<_> = sealed.calls().collect();
    assert_eq!(calls, [(id, Call::Returned { rax: 3 })]);
    assert_eq!(
        coordinator.respond(&mut sealed, id, value(1)),
        Err(Error::OutOfOrder)
    );
    coordinator
        .respond(&mut sealed, id, Reply::Exit { value: 9 })
        .unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let (reply, again) = worker.join().unwrap();
    assert_eq!(reply, Ok(Reply::Exit { value: 9 }));
    assert_eq!(again, Err(Error::OutOfOrder));
    // The slot's next participant starts without the request.
    let mut next = coordinator.enter().unwrap();
    assert_eq!((next.id(), next.exiting(1)), (id, Ok(None)));
    next.exit();
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(coordinator.failure(), None);
    other.close(foreign).map_err(|e| e.1).unwrap();
}

/// Drives epochs until `worker` ends, answering every call with `answer`.
fn drive<T>(
    coordinator: &Coordinator<ModelPort>,
    worker: &JoinHandle<T>,
    mut answer: impl FnMut(&mut Sealed, ParticipantId, Call) -> Reply,
) {
    while !worker.is_finished() {
        let Ok(quiesced) = coordinator.quiesce(LONG) else {
            break;
        };
        let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        let calls: Vec<_> = sealed.calls().collect();
        for (id, call) in calls {
            let reply = answer(&mut sealed, id, call);
            coordinator.respond(&mut sealed, id, reply).unwrap();
        }
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    }
}

/// A slot's next participant starts with no callback depth and no exit
/// call, whatever its previous one ended inside.
#[test]
fn a_reused_slot_starts_without_callback_depth_or_exit_call() {
    let memory = memory();
    let coordinator = start(&memory);
    let callback = |depth: u64| Reply::Callback {
        entry: CODE,
        args: [depth, 0, 0, 0, 0, 0],
    };
    let bound = u64::from(MAX_CALLBACK_DEPTH);
    // 1: ends by Exit inside eight nested callbacks.
    let mut guest = coordinator.enter().unwrap();
    let slot = guest.id();
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]));
        let reply = reply.and_then(|reply| follow(&mut guest, reply));
        guest.exit();
        reply
    });
    drive(&coordinator, &worker, |_, _, call| match call {
        Call::Import(r) if r.import == ImportId(0) => callback(1),
        Call::Import(r) if r.args[0] < bound => callback(r.args[0] + 1),
        Call::Import(_) => Reply::Exit { value: 1 },
        other => panic!("{other:?}"),
    });
    assert_eq!(worker.join().unwrap(), Ok(Reply::Exit { value: 1 }));
    // 2: ends after its exit call (Exiting answered by Exit).
    let mut guest = coordinator.enter().unwrap();
    assert_eq!(guest.id(), slot);
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]));
        let exit = guest.exiting(2);
        guest.exit();
        (reply, exit)
    });
    drive(&coordinator, &worker, |sealed, id, call| match call {
        Call::Import(_) => {
            coordinator.call_at_exit(sealed, id).unwrap();
            value(0)
        }
        Call::Exiting { value } => Reply::Exit { value },
        other => panic!("{other:?}"),
    });
    let ended = (Ok(value(0)), Ok(Some(Reply::Exit { value: 2 })));
    assert_eq!(worker.join().unwrap(), ended);
    // 3: the same slot nests eight callbacks again, returns to its import
    // (Return at depth 0 is allowed: not exit level), then its own exit
    // call is posted once.
    let mut guest = coordinator.enter().unwrap();
    assert_eq!(guest.id(), slot);
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]));
        let reply = reply.and_then(|reply| follow(&mut guest, reply));
        let exit = guest.exiting(3);
        guest.exit();
        (reply, exit)
    });
    drive(&coordinator, &worker, |sealed, id, call| match call {
        Call::Import(r) if r.import == ImportId(0) => {
            coordinator.call_at_exit(sealed, id).unwrap();
            callback(1)
        }
        Call::Import(r) if r.args[0] < bound => callback(r.args[0] + 1),
        Call::Import(_) => value(100),
        Call::Returned { rax } => value(rax + 1),
        Call::Exiting { value } => Reply::Exit { value },
    });
    let ended = (Ok(value(108)), Ok(Some(Reply::Exit { value: 3 })));
    assert_eq!(worker.join().unwrap(), ended);
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(coordinator.failure(), None);
}

/// A `Call::Returned` or `Call::Exiting` park wakes a driver asleep in
/// `wait_for_request` like an import does (targeted wakeups: the driver
/// queue), well before its deadline.
#[test]
fn returned_and_exiting_calls_wake_a_sleeping_driver() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]));
        // Posted once the driver sleeps (it waits up to 5 s).
        thread::sleep(Duration::from_millis(100));
        let returned = guest.returned(5);
        thread::sleep(Duration::from_millis(100));
        let exiting = guest.exiting(9);
        guest.exit();
        (reply, returned, exiting)
    });
    let mut sealed = seal_now(&coordinator);
    let (id, _) = sealed.calls().next().unwrap();
    coordinator.call_at_exit(&sealed, id).unwrap();
    let callback = Reply::Callback {
        entry: CODE,
        args: [0; 6],
    };
    coordinator.respond(&mut sealed, id, callback).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    for (expected, reply) in [
        (Call::Returned { rax: 5 }, value(6)),
        (Call::Exiting { value: 9 }, Reply::Exit { value: 9 }),
    ] {
        let started = Instant::now();
        let wake = coordinator.wait_for_request(Duration::from_secs(5));
        let took = started.elapsed();
        assert_eq!(wake, Ok(Wakeup::Request), "{expected:?}");
        assert!(took < Duration::from_secs(1), "{expected:?}: {took:?}");
        let mut sealed = seal_now(&coordinator);
        assert_eq!(sealed.calls().collect::<Vec<_>>(), [(id, expected)]);
        coordinator.respond(&mut sealed, id, reply).unwrap();
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    }
    let ended = (
        Ok(callback),
        Ok(value(6)),
        Ok(Some(Reply::Exit { value: 9 })),
    );
    assert_eq!(worker.join().unwrap(), ended);
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(coordinator.failure(), None);
}

#[test]
fn a_blocked_wait_can_complete_with_a_callback() {
    let memory = memory();
    let coordinator = start(&memory);
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let reply = guest.call(request(0, [0; 6]));
        let reply = reply.and_then(|reply| follow(&mut guest, reply));
        guest.exit();
        reply
    });
    let mut sealed = seal_now(&coordinator);
    let (id, _) = sealed.calls().next().unwrap();
    let token = coordinator.block(&mut sealed, id).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    let mut sealed = seal_now(&coordinator);
    let callback = Reply::Callback {
        entry: CODE,
        args: [5, 0, 0, 0, 0, 0],
    };
    coordinator.complete(&mut sealed, token, callback).unwrap();
    coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    for (expected, reply) in [
        (Call::Import(request(1, [5, 0, 0, 0, 0, 0])), value(3)),
        (Call::Returned { rax: 3 }, value(4)),
    ] {
        let mut sealed = seal_now(&coordinator);
        assert_eq!(sealed.calls().collect::<Vec<_>>(), [(id, expected)]);
        coordinator.respond(&mut sealed, id, reply).unwrap();
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    }
    assert_eq!(worker.join().unwrap(), Ok(value(4)));
    let sealed = seal_now(&coordinator);
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(coordinator.failure(), None);
}

/// A deterministic generator (xorshift64*) for the stress test below.
struct Rng(u64);
impl Rng {
    fn new(round: u64, stream: u64) -> Self {
        Self((round << 8 | stream).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// Targeted wakeups lose no wakeup: 64 participants make random import
/// calls and safepoint polls and some exit early, while the driver answers
/// each call at random with a reply or a block, completes earlier blocks at
/// random, notifies itself, and ends every round with cancellation (in the
/// CPU or sealed phase), close or abort. A readmitted participant that was
/// never woken keeps `quiesce` waiting (bounded by LONG); a driver that was
/// never woken does too; every reply is checked against its own caller.
#[test]
fn sixty_four_participants_under_random_traffic_lose_no_wakeup() {
    const ROUNDS: u64 = 16;
    const EPOCHS: u64 = 200;
    let answer = |call: Request| value(call.args[0] ^ call.args[1]);
    for round in 0..ROUNDS {
        let coordinator = start(&memory());
        let notifier = coordinator.notifier();
        let guests: Vec<_> = (0..MAX_PARTICIPANTS)
            .map(|_| coordinator.enter().unwrap())
            .collect();
        let (done, results) = mpsc::channel();
        for (index, mut guest) in (0..).zip(guests) {
            let done = done.clone();
            thread::spawn(move || {
                let mut rng = Rng::new(round, index);
                let mut calls = 0u64;
                let result = 'run: loop {
                    match rng.below(256) {
                        0 => break Ok(calls),
                        1..160 => {
                            let call = request(1, [rng.next(), index, 0, 0, 0, 0]);
                            match guest.call(call) {
                                Ok(reply) => {
                                    assert_eq!(reply, answer(call), "slot {index}");
                                    calls += 1;
                                }
                                Err(error) => break Err(error),
                            }
                        }
                        _ => {
                            for _ in 0..rng.below(64) {
                                if let Err(error) = guest.safepoint() {
                                    break 'run Err(error);
                                }
                            }
                        }
                    }
                };
                guest.exit();
                done.send(result).unwrap();
            });
        }
        drop(done);
        // Another host thread notifies every few microseconds, so a driver
        // wait always has a wake coming: one that outlasts a second was lost.
        let stop = Arc::new(AtomicBool::new(false));
        let pinger = {
            let stop = stop.clone();
            thread::spawn(move || {
                let mut rng = Rng::new(round, 254);
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..rng.below(20_000) {
                        std::hint::spin_loop();
                    }
                    notifier.notify();
                }
            })
        };
        let mut rng = Rng::new(round, 255);
        let mut tokens: Vec<(WaitToken, Request, u64)> = Vec::new();
        let last = EPOCHS / 2 + rng.below(EPOCHS / 2);
        let ending = rng.below(4);
        for epoch in 0..=last {
            if rng.below(2) == 0 {
                let started = Instant::now();
                coordinator.wait_for_request(LONG).unwrap();
                let took = started.elapsed();
                assert!(took < Duration::from_secs(1), "round {round}: {took:?}");
            }
            if epoch == last && ending == 0 {
                coordinator.cancel(); // in the CPU phase, participants running
            }
            let mut sealed = seal_now(&coordinator);
            if epoch == last {
                match ending {
                    0 => coordinator.close(sealed).map_err(|e| e.1).unwrap(),
                    1 => {
                        coordinator.cancel();
                        coordinator.close(sealed).map_err(|e| e.1).unwrap();
                    }
                    2 => coordinator.close(sealed).map_err(|e| e.1).unwrap(),
                    _ => coordinator
                        .abort(sealed, Error::Host)
                        .map_err(|e| e.1)
                        .unwrap(),
                }
                break;
            }
            for (id, call) in sealed.requests().collect::<Vec<_>>() {
                if rng.below(4) == 0 {
                    let token = coordinator.block(&mut sealed, id).unwrap();
                    tokens.push((token, call, epoch));
                } else {
                    coordinator.respond(&mut sealed, id, answer(call)).unwrap();
                }
            }
            let mut kept = Vec::new();
            for (token, call, blocked) in tokens.drain(..) {
                if blocked < epoch && rng.below(2) == 0 {
                    let reply = answer(call);
                    coordinator.complete(&mut sealed, token, reply).unwrap();
                } else {
                    kept.push((token, call, blocked));
                }
            }
            tokens = kept;
            coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        }
        // Every participant ends: an early exit, or the round's ending.
        for _ in 0..MAX_PARTICIPANTS {
            let result = results.recv_timeout(LONG).expect("a participant hung");
            assert!(
                matches!(result, Ok(_) | Err(Error::Cancelled | Error::Closed)),
                "round {round}: {result:?}"
            );
        }
        stop.store(true, Ordering::Relaxed);
        pinger.join().unwrap();
        drop(tokens);
    }
}
