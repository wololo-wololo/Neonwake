#![cfg(all(windows, target_arch = "x86_64"))]
use nw_exec::coordinator::{AddressMode, Coordinator, MemoryPort, ModelPort};
use nw_exec::{Error, Runtime, audit, fixture};
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(5);

#[test]
fn canonical_stack_aliases_are_exclusive_across_runtimes() {
    let (program, functions) = fixture::load(&[
        fixture::import_frame(fixture::TEXT, fixture::GOT),
        fixture::import_frame(fixture::TEXT + 4096, fixture::GOT2),
    ])
    .unwrap();
    let first = Runtime::new(audit(&program, &functions).unwrap()).unwrap();
    let second = Runtime::new(audit(&program, &functions).unwrap()).unwrap();
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let backing = memory.allocate(4096).unwrap();
    for base in [0x20000, 0x30000] {
        memory
            .map(
                ByteRange::new(GuestVa(base), 4096).unwrap(),
                backing,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
    }
    let coordinator =
        Coordinator::start(ModelPort::new(memory), AddressMode::CheckedTranslated).unwrap();
    let a = coordinator.enter().unwrap();
    let b = coordinator.enter().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            first.run_participant(functions[0].address, [0; 6], &[], a, GuestVa(0x20ff8))
        });
        assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
        // The first import is parked with its frame retained before the other
        // Runtime attempts the same canonical bytes through a different alias.
        assert_eq!(
            second.run_participant(functions[1].address, [0; 6], &[], b, GuestVa(0x30ff8)),
            Err(Error::Stack)
        );
        let quiesced = coordinator.quiesce(LONG).unwrap();
        let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        let requests: Vec<_> = sealed.requests().collect();
        assert_eq!(requests.len(), 1);
        let request = requests[0].1;
        let ret = coordinator
            .service(&mut sealed, |access| {
                let mut out = [0; 8];
                access.read(request.rsp, &mut out)?;
                Ok(u64::from_le_bytes(out))
            })
            .unwrap();
        assert_eq!(ret, fixture::TEXT + fixture::IMPORT_FRAME_RETURN);
        coordinator.cancel();
        assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
    });
}

#[test]
fn canonical_claims_validate_permissions_and_allow_distinct_spaces() {
    for backend in [Backend::Model, Backend::Host] {
        let mut ports = Vec::new();
        for _ in 0..2 {
            let memory = Memory::with_backend(4096, backend);
            let backing = memory.allocate(4096).unwrap();
            for (base, offset, permission) in [
                (0x20000, 0, Protection::ReadWrite),
                (0x30000, 8, Protection::ReadWrite),
                (0x40000, 0, Protection::Read),
            ] {
                memory
                    .map(
                        ByteRange::new(GuestVa(base), 64).unwrap(),
                        backing,
                        offset,
                        permission,
                    )
                    .unwrap();
            }
            let mut port = ModelPort::new(memory);
            let space = port
                .prepare_address_space(AddressMode::CheckedTranslated)
                .unwrap();
            let epoch = port.begin_cpu_epoch(space).unwrap();
            ports.push((port, epoch));
        }
        let a = ports[0]
            .0
            .claim_stack_frame(ports[0].1, GuestVa(0x20010))
            .unwrap();
        let b = ports[1]
            .0
            .claim_stack_frame(ports[1].1, GuestVa(0x20010))
            .unwrap();
        assert!(matches!(
            ports[0].0.claim_stack_frame(ports[0].1, GuestVa(0x30010)),
            Err(Error::Stack)
        ));
        assert!(matches!(
            ports[0].0.claim_stack_frame(ports[0].1, GuestVa(0x40010)),
            Err(Error::Memory(nw_memory::Error::Permission))
        ));
        assert!(matches!(
            ports[0].0.claim_stack_frame(ports[0].1, GuestVa(0x20038)),
            Err(Error::UnsupportedProfile)
        ));
        drop((a, b));
        drop(
            ports[0]
                .0
                .claim_stack_frame(ports[0].1, GuestVa(0x30010))
                .unwrap(),
        );
    }
}

#[test]
fn failure_after_claim_releases_frame_for_retry() {
    let (program, functions) =
        fixture::load(&[fixture::import_frame(fixture::TEXT, fixture::GOT)]).unwrap();
    let runtime = Runtime::new(audit(&program, &functions).unwrap()).unwrap();
    let memory = Memory::with_backend(4096, Backend::Model);
    let backing = memory.allocate(4096).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(0x20000), 4096).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let coordinator =
        Coordinator::start(ModelPort::new(memory), AddressMode::CheckedTranslated).unwrap();
    for _ in 0..2 {
        assert_eq!(
            runtime.run_participant(
                GuestVa(0xdead),
                [0; 6],
                &[],
                coordinator.enter().unwrap(),
                GuestVa(0x20ff8)
            ),
            Err(Error::MissingFunction)
        );
    }
    let quiesced = coordinator.quiesce(LONG).unwrap();
    let sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    coordinator.close(sealed).map_err(|e| e.1).unwrap();
}
