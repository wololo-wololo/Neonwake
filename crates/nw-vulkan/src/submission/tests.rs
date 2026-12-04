//! Transactional binding admission, with real Vulkan prefix publication.
//! No rejected command may change the ownership of an accepted earlier copy.
use super::*;
use nw_memory::{Backend, Protection};

const SOURCE: u32 = 0x1234_abcd;
const DESTINATION: u32 = 0x5555_aaaa;
const UNRELATED: u32 = 0x9876_4321;

#[test]
fn byte_budget_checks_canonical_holes_and_write_promotion_without_committing() {
    let memory = Memory::with_backend(100, Backend::Model);
    let backing = memory.allocate(100).unwrap();
    let mut batch = Batch::default();
    let ranges: Vec<_> = [(0x1000, 0), (0x2000, 96)]
        .into_iter()
        .map(|(address, offset)| {
            let range = ByteRange::new(GuestVa(address), 4).unwrap();
            memory
                .map(range, backing, offset, Protection::ReadWrite)
                .unwrap();
            assert!(matches!(
                batch.bind(&memory, range, false, 0),
                Ok(Bound::Index(_))
            ));
            range
        })
        .collect();
    assert!(
        batch
            .fits_budget(&[], &[], OperationCost::default(), 300)
            .unwrap()
    );
    let promotion = [(ranges[0], true)];
    assert!(
        !batch
            .fits_budget(&[0], &promotion, OperationCost::default(), 499)
            .unwrap()
    );
    assert!(
        batch
            .fits_budget(&[0], &promotion, OperationCost::default(), 500)
            .unwrap()
    );
    assert!(batch.bindings.iter().all(|binding| !binding.write));
    assert_eq!(memory.stats().unwrap().pending_publications, 0);

    // Two virtual aliases occupy one four-byte canonical window, but prepare
    // still checks their eight raw binding bytes against available / 3.
    let alias = ByteRange::new(GuestVa(0x3000), 4).unwrap();
    memory
        .map(alias, backing, 0, Protection::ReadWrite)
        .unwrap();
    let mut aliases = Batch::default();
    for range in [ranges[0], alias] {
        assert!(matches!(
            aliases.bind(&memory, range, false, 0),
            Ok(Bound::Index(_))
        ));
    }
    assert!(
        !aliases
            .fits_budget(&[], &[], OperationCost::default(), 23)
            .unwrap()
    );
    assert!(
        aliases
            .fits_budget(&[], &[], OperationCost::default(), 24)
            .unwrap()
    );

    // Both stages can refer to the same buffers: references are not unique
    // bindings. Their write intent still upgrades the canonical window once.
    let mut repeated = Batch::default();
    assert!(matches!(
        repeated.bind(&memory, ranges[0], false, 0),
        Ok(Bound::Index(0))
    ));
    let indices = vec![0; MAX_BINDINGS + 1];
    let mut references = vec![(ranges[0], false); indices.len()];
    references[MAX_BINDINGS].1 = true;
    assert!(
        !repeated
            .fits_budget(&indices, &references, OperationCost::default(), 19)
            .unwrap()
    );
    assert!(
        repeated
            .fits_budget(&indices, &references, OperationCost::default(), 20)
            .unwrap()
    );
    assert!(!repeated.bindings[0].write);
}

#[test]
fn mesh_run_variants_share_one_pinned_program_generation() {
    use nw_gpu::ngg::{OutputPrimitive, Passthrough, ProvokingVertex};
    use nw_shader::testing::{
        asm::{F_HALF, F_ONE, OP_V_MOV_B32, vop1},
        ngg,
    };
    use nw_shader::wave::WaveLowering;
    use std::sync::Arc;

    let words = ngg::program(false);
    let position_w = words
        .iter()
        .position(|&word| word == vop1(OP_V_MOV_B32, 23, F_ONE))
        .unwrap();
    let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let memory = Memory::with_backend(bytes.len(), Backend::Model);
    let backing = memory.allocate(bytes.len()).unwrap();
    let map = |at| {
        let range = ByteRange::new(GuestVa(at), bytes.len() as u64).unwrap();
        memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap()
    };
    let code = map(ngg::CODE_ADDRESS);
    let alias = map(ngg::CODE_ADDRESS + 0x1000);
    let writer = memory.clone();
    memory.write_exact(code.range().start(), &bytes).unwrap();

    let ngg = ngg::module(
        OutputPrimitive::TriStrip,
        ProvokingVertex::First,
        Passthrough::Off,
    );
    let mut options = TranslateOptions::ngg(&ngg);
    options.shared_vgpr_blocks = Some(0);
    options.strict_mode_writes = true;
    let mut cache = ModuleCache::new();
    let mut lower = |waves| {
        cache
            .module(
                &memory,
                code,
                code.range(),
                &options,
                Lowering::Mesh {
                    ngg,
                    mesh: MeshLowering {
                        wave: WaveLowering::Paired,
                        waves,
                    },
                },
            )
            .map_err(|error| Error::Module { command: 0, error })
    };
    let (one, two) = with_pinned_mesh_code(&memory, code, 0, || {
        let one = lower(1)?;
        assert!(matches!(
            writer.try_lease(alias),
            Err(nw_memory::Error::Busy)
        ));
        let two = lower(2)?;
        assert!(matches!(
            writer.try_lease(alias),
            Err(nw_memory::Error::Busy)
        ));
        Ok((one, two))
    })
    .unwrap();
    assert_eq!(one.module.interface().host_local_size, [32, 1, 1]);
    assert_eq!(two.module.interface().host_local_size, [32, 2, 1]);

    let mut edit = writer.try_lease(alias).unwrap();
    let address = GuestVa(alias.range().start().0 + (position_w * 4) as u64);
    edit.write(address, &vop1(OP_V_MOV_B32, 23, F_HALF).to_le_bytes())
        .unwrap();
    drop(edit);
    let fresh = with_pinned_mesh_code(&memory, code, 0, || lower(1)).unwrap();
    assert!(!Arc::ptr_eq(&one, &fresh));
    assert_ne!(one.module.bytes(), fresh.module.bytes());
    assert_eq!(cache.statistics().evicted, 2);
}

struct Fixture {
    memory: Memory,
    a: ByteRange,
    b: ByteRange,
    c: ByteRange,
    large: ByteRange,
}
impl Fixture {
    fn new() -> Self {
        let memory = Memory::with_backend(16 << 20, Backend::Model);
        let map = |at, len| {
            let range = ByteRange::new(GuestVa(at), len).unwrap();
            let backing = memory.allocate(len as usize).unwrap();
            memory
                .map(range, backing, 0, Protection::ReadWrite)
                .unwrap();
            range
        };
        let (a, b, c) = (map(0x1000, 4), map(0x2000, 4), map(0x3000, 4));
        let large = map(0x10_0000, (8 << 20) + 4);
        for (range, value) in [(a, SOURCE), (b, DESTINATION), (c, UNRELATED)] {
            memory
                .write_exact(range.start(), &value.to_le_bytes())
                .unwrap();
        }
        memory
            .protect(memory.resolve(a).unwrap(), Protection::Read)
            .unwrap();
        Self {
            memory,
            a,
            b,
            c,
            large,
        }
    }

    fn version(&self, range: ByteRange) -> (BackingId, u64) {
        self.memory
            .try_lease_read(self.memory.resolve(range).unwrap())
            .unwrap()
            .backing_version()
            .unwrap()
    }

    fn word(&self, range: ByteRange) -> u32 {
        let mut bytes = [0; 4];
        self.memory.read_exact(range.start(), &mut bytes).unwrap();
        u32::from_le_bytes(bytes)
    }

    fn queue_copy(
        &self,
        scheduler: &mut Scheduler,
        executor: &mut Executor,
        batch: &mut Batch,
        report: &mut Report,
    ) {
        let indices = executor
            .bind_ranges(
                scheduler,
                batch,
                0,
                &[(self.a, false), (self.b, true)],
                report,
            )
            .unwrap();
        batch.first = Some(0);
        batch.operations.push(Operation::Copy {
            source: indices[0],
            target: indices[1],
        });
    }

    fn check_prefix(&self, scheduler: &Scheduler, report: &Report, before: [(BackingId, u64); 3]) {
        assert_eq!(
            report.tokens.len(),
            1,
            "exactly the accepted copy published"
        );
        assert_eq!(
            scheduler.status(report.tokens[0]).unwrap(),
            Status::CpuVisible
        );
        assert_eq!(scheduler.stats().published, 1);
        assert_eq!(scheduler.stats().live_batches, 0);
        assert_eq!(self.word(self.a), SOURCE);
        assert_eq!(self.word(self.b), SOURCE);
        assert_eq!(self.word(self.c), UNRELATED);
        assert_eq!(
            self.version(self.a),
            before[0],
            "read-only input was not published"
        );
        assert_eq!(self.version(self.b), (before[1].0, before[1].1 + 1));
        assert_eq!(
            self.version(self.c),
            before[2],
            "provisional output was not published"
        );
        assert_eq!(self.memory.stats().unwrap().pending_publications, 0);
        assert!(scheduler.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn binding_split_does_not_promote_the_readonly_prefix_source() {
    let mut ran = 0;
    for device in 0..crate::discover().unwrap().len() {
        let f = Fixture::new();
        let Ok(mut scheduler) = Scheduler::new(f.memory.clone(), device, 2, 64 << 20) else {
            continue;
        };
        let before = [f.version(f.a), f.version(f.b), f.version(f.c)];
        let large_before = f.version(f.large);
        let mut executor = Executor::new(scheduler.device_waves());
        let mut batch = Batch::default();
        let mut report = Report::default();
        f.queue_copy(&mut scheduler, &mut executor, &mut batch, &mut report);
        assert!(report.tokens.is_empty());
        assert_eq!(
            f.word(f.b),
            DESTINATION,
            "copy is queued, not yet published"
        );

        let indices = executor
            .bind_ranges(
                &mut scheduler,
                &mut batch,
                1,
                &[(f.a, true), (f.large, true)],
                &mut report,
            )
            .unwrap();
        f.check_prefix(&scheduler, &report, before);
        assert_eq!(indices.len(), 2);
        assert_eq!(batch.bindings[indices[0]].range, f.a);
        assert!(batch.bindings[indices[0]].write);
        assert_eq!(batch.bindings[indices[1]].range, f.large);
        assert!(batch.bindings[indices[1]].write);
        assert_eq!(f.version(f.large), large_before);
        // No incoming operation was queued: flushing only its bindings must
        // not submit another batch or turn the read-only input into an output.
        executor
            .flush(&mut scheduler, &mut batch, 2, &mut report)
            .unwrap();
        f.check_prefix(&scheduler, &report, before);
        scheduler.finish().unwrap();
        assert_eq!(scheduler.retained_device_objects(), 0);
        ran += 1;
    }
    assert!(ran > 0, "no device published the copy prefix");
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn binding_error_discards_provisional_outputs_before_prefix_flush() {
    let mut ran = 0;
    for device in 0..crate::discover().unwrap().len() {
        let f = Fixture::new();
        let Ok(mut scheduler) = Scheduler::new(f.memory.clone(), device, 2, 64 << 20) else {
            continue;
        };
        let before = [f.version(f.a), f.version(f.b), f.version(f.c)];
        let mut executor = Executor::new(scheduler.device_waves());
        let mut batch = Batch::default();
        let mut report = Report::default();
        f.queue_copy(&mut scheduler, &mut executor, &mut batch, &mut report);
        let unmapped = ByteRange::new(GuestVa(0x200_0000), 4).unwrap();
        assert_eq!(
            executor.bind_ranges(
                &mut scheduler,
                &mut batch,
                1,
                &[(f.a, true), (f.c, true), (unmapped, false)],
                &mut report
            ),
            Err(Error::Memory {
                command: 1,
                error: nw_memory::Error::OutOfBounds
            })
        );
        assert!(report.tokens.is_empty());
        assert_eq!(f.word(f.b), DESTINATION);
        assert_eq!(f.memory.stats().unwrap().pending_publications, 0);

        // This is the caller's command-error path: publish accepted earlier
        // work before returning the original memory error to its caller.
        executor
            .flush(&mut scheduler, &mut batch, 1, &mut report)
            .unwrap();
        f.check_prefix(&scheduler, &report, before);
        scheduler.finish().unwrap();
        assert_eq!(scheduler.retained_device_objects(), 0);
        ran += 1;
    }
    assert!(ran > 0, "no device published the copy prefix");
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn successful_binding_reuse_publishes_the_new_write_once() {
    let mut ran = 0;
    for device in 0..crate::discover().unwrap().len() {
        let f = Fixture::new();
        f.memory
            .protect(f.memory.resolve(f.a).unwrap(), Protection::ReadWrite)
            .unwrap();
        let Ok(mut scheduler) = Scheduler::new(f.memory.clone(), device, 2, 64 << 20) else {
            continue;
        };
        let before = [f.version(f.a), f.version(f.b), f.version(f.c)];
        let mut executor = Executor::new(scheduler.device_waves());
        let mut batch = Batch::default();
        let mut report = Report::default();
        f.queue_copy(&mut scheduler, &mut executor, &mut batch, &mut report);
        let indices = executor
            .bind_ranges(&mut scheduler, &mut batch, 1, &[(f.a, true)], &mut report)
            .unwrap();
        batch.operations.push(Operation::Fill {
            target: indices[0],
            value: 0x8765_4321,
        });
        executor
            .flush(&mut scheduler, &mut batch, 2, &mut report)
            .unwrap();
        assert_eq!(report.tokens.len(), 1);
        assert_eq!(scheduler.stats().published, 1);
        assert_eq!(f.word(f.a), 0x8765_4321);
        assert_eq!(f.word(f.b), SOURCE, "copy reads before the later fill");
        assert_eq!(f.version(f.a), (before[0].0, before[0].1 + 1));
        assert_eq!(f.version(f.b), (before[1].0, before[1].1 + 1));
        assert_eq!(f.version(f.c), before[2]);
        assert_eq!(f.memory.stats().unwrap().pending_publications, 0);
        assert!(scheduler.validation_messages().is_empty());
        scheduler.finish().unwrap();
        assert_eq!(scheduler.retained_device_objects(), 0);
        ran += 1;
    }
    assert!(ran > 0, "no device published the read-to-write transition");
}
