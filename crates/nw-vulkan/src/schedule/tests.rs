use super::*;
use nw_memory::{Backend, GuestVa, Protection};

#[derive(Default)]
struct Fake {
    done: u64,
    retired: usize,
    calls: usize,
    submit_error: Option<bool>,
    read_error: bool,
    finish_error: bool,
}
impl Driver for Fake {
    type Batch = Vec<Vec<u8>>;
    fn prepare(&mut self, p: &Plan) -> Result<Self::Batch, Error> {
        self.calls += 1;
        let mut bytes = p.inputs.clone();
        for &op in &p.operations {
            match op {
                Operation::Transform { words } => {
                    let s = p.slices[words];
                    for (i, w) in bytes[s.group][s.offset..s.offset + s.len]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .enumerate()
                    {
                        let v = u32::from_le_bytes(*w);
                        w.copy_from_slice(
                            &(v.wrapping_mul(3).wrapping_add(i as u32) ^ 0xa5a5a5a5).to_le_bytes(),
                        );
                    }
                }
                _ => return Err(Error::Unsupported),
            }
        }
        Ok(bytes)
    }
    fn submit(&mut self, _: &mut Self::Batch, _: u64) -> Result<(), SubmitError> {
        match self.submit_error {
            Some(true) => Err(SubmitError::Unknown(Error::DeviceLost)),
            Some(false) => Err(SubmitError::Rejected(Error::Capacity)),
            None => Ok(()),
        }
    }
    fn completed(&mut self) -> Result<u64, Error> {
        Ok(self.done)
    }
    fn readback(&mut self, b: &mut Self::Batch) -> Result<Vec<Vec<u8>>, Error> {
        if self.read_error {
            Err(Error::Publication)
        } else {
            Ok(b.clone())
        }
    }
    fn retire(&mut self, _: Self::Batch) -> Result<(), Error> {
        self.retired += 1;
        Ok(())
    }
    fn finish(&mut self) -> Result<(), Error> {
        if self.finish_error {
            Err(Error::DeviceLost)
        } else {
            Ok(())
        }
    }
    fn max_difference(&self) -> u64 {
        64
    }
}
fn fixture(backend: Backend) -> (Memory, Binding, Mapping) {
    let m = Memory::with_backend(64, backend);
    let id = m.allocate(64).unwrap();
    let range = ByteRange::new(GuestVa(0), 64).unwrap();
    let a = m.map(range, id, 0, Protection::ReadWrite).unwrap();
    let b = m
        .map(
            ByteRange::new(GuestVa(128), 64).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    m.write_exact(GuestVa(0), &[0x55; 64]).unwrap();
    (
        m,
        Binding {
            mapping: a,
            range: ByteRange::new(GuestVa(8), 16).unwrap(),
            write: true,
        },
        b,
    )
}
#[test]
fn delayed_completion_pins_aliases_and_preserves_holes() {
    for backend in [Backend::Model, Backend::Host] {
        let (m, b, alias) = fixture(backend);
        let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
        let token = c
            .submit(&[b], &[Operation::Transform { words: 0 }])
            .unwrap();
        assert_eq!(c.poll().unwrap().published, 0);
        assert_eq!(c.status(token), Ok(Status::Submitted));
        assert_eq!(m.unmap(alias), Err(nw_memory::Error::Busy));
        assert!(matches!(
            m.try_lease_read(alias),
            Err(nw_memory::Error::Busy)
        ));
        assert_eq!(c.finish(), Err(Error::Timeout));
        assert_eq!(c.driver.retired, 0);
        c.driver.done = 1;
        c.poll().unwrap();
        assert_eq!(c.status(token), Ok(Status::CpuVisible));
        assert_eq!(c.driver.retired, 1);
        let mut bytes = [0; 64];
        m.read_exact(GuestVa(128), &mut bytes).unwrap();
        assert_eq!(&bytes[..8], &[0x55; 8]);
        assert_eq!(&bytes[24..], &[0x55; 40]);
        assert_eq!(&bytes[8..12], &0x5a5a5a5au32.to_le_bytes());
        assert_eq!(m.pending_operations(), Ok(0));
        assert_eq!(c.stats.live_bytes, 0);
        c.finish().unwrap();
    }
}
#[test]
fn rejected_submission_rolls_back_but_unknown_submission_quarantines() {
    for unknown in [false, true] {
        let (m, b, _) = fixture(Backend::Model);
        let mut c = Core::new(
            Fake {
                submit_error: Some(unknown),
                ..Default::default()
            },
            m.clone(),
            2,
            4096,
        )
        .unwrap();
        assert!(
            c.submit(&[b], &[Operation::Transform { words: 0 }])
                .is_err()
        );
        assert_eq!(m.pending_operations(), Ok(usize::from(unknown)));
        assert_eq!(c.driver.retired, usize::from(!unknown));
        if unknown {
            assert_eq!(c.poll(), Err(Error::DeviceLost));
        }
    }
}
#[test]
fn publication_and_finalization_errors_cannot_pass() {
    let (m, b, _) = fixture(Backend::Model);
    let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
    let token = c
        .submit(&[b], &[Operation::Transform { words: 0 }])
        .unwrap();
    c.driver.done = 1;
    c.driver.read_error = true;
    assert_eq!(c.poll(), Err(Error::Publication));
    assert_eq!(c.status(token), Err(Error::Publication));
    assert_eq!(c.driver.retired, 0);
    assert_eq!(m.pending_operations(), Ok(1));
    let mut c = Core::new(
        Fake {
            finish_error: true,
            ..Default::default()
        },
        Memory::new(64),
        2,
        4096,
    )
    .unwrap();
    assert_eq!(c.finish(), Err(Error::DeviceLost));
}
#[test]
fn invalid_operations_capacity_and_cpu_contention_never_reach_driver() {
    let (m, b, _) = fixture(Backend::Model);
    let mut c = Core::new(Fake::default(), m.clone(), 1, 4096).unwrap();
    assert_eq!(
        c.submit(&[b], &[Operation::Transform { words: 1 }]),
        Err(Error::Invalid)
    );
    assert_eq!(m.pending_operations(), Ok(0));
    let held = m.try_lease(b.mapping).unwrap();
    assert_eq!(
        c.submit(&[b], &[Operation::Transform { words: 0 }]),
        Err(Error::Memory(nw_memory::Error::Busy))
    );
    drop(held);
    assert_eq!(c.driver.calls, 0);
    let token = c
        .submit(&[b], &[Operation::Transform { words: 0 }])
        .unwrap();
    assert_eq!(
        c.submit(&[b], &[Operation::Transform { words: 0 }]),
        Err(Error::Capacity)
    );
    let other = Core::new(Fake::default(), Memory::new(64), 1, 4096).unwrap();
    assert_eq!(other.status(token), Err(Error::StaleToken));
    c.driver.done = 2;
    assert_eq!(c.poll(), Err(Error::CompletionUnknown));
}
#[test]
fn hazards_retain_all_reader_scopes_and_alias_backing_identity() {
    let slices = [
        Slice {
            group: 0,
            offset: 0,
            len: 24,
            write: true,
        },
        Slice {
            group: 1,
            offset: 0,
            len: 16384,
            write: true,
        },
        Slice {
            group: 0,
            offset: 24,
            len: 16,
            write: true,
        },
    ];
    let ops = [
        Operation::Draw {
            vertices: 0,
            target: 1,
            arguments: Some(2),
        },
        Operation::Transform { words: 0 },
    ];
    let deps = dependencies(&slices, &ops, 2).unwrap();
    assert!(deps[1].iter().any(|d| d.before == Access::VertexRead));
    assert!(deps[1].iter().any(|d| d.before == Access::IndirectRead));
    assert!(deps[1].iter().all(|d| d.after == Access::ComputeReadWrite));
}
#[test]
fn atom_ranges_cover_only_owned_atoms_and_allocation_tail() {
    assert_eq!(atom_range(65, 2, 256, 64), Ok((64, 64)));
    assert_eq!(atom_range(192, 13, 205, 64), Ok((192, 13)));
    assert_eq!(atom_range(63, 2, 256, 64), Ok((0, 128)));
    for args in [
        (0, 0, 256, 64),
        (0, 1, 256, 3),
        (u64::MAX, 2, u64::MAX, 64),
        (255, 2, 256, 64),
    ] {
        assert!(atom_range(args.0, args.1, args.2, args.3).is_err());
    }
}
