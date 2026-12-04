use super::*;
use nw_memory::{Backend, GuestVa, Protection};

#[test]
fn logical_cost_counts_canonical_windows_and_provisional_writes_at_bounded_sizes() {
    for count in [1, 8, 64] {
        // Repeated aliases, holes, multiple identities and mixed write intent.
        let entries: Vec<_> = (0..count)
            .map(|i| {
                let start = (i / 8 * 16 + i % 2 * 4) as u64;
                (i % 4, start, start + 4, i % 7 == 0)
            })
            .collect();
        let visits = std::cell::Cell::new(0);
        let result = canonical_bytes(
            entries
                .iter()
                .copied()
                .inspect(|_| visits.set(visits.get() + 1)),
        )
        .unwrap();
        // Independent byte enumeration finds each backing's allocated window;
        // gaps still cost storage, and any output makes the entire window readback.
        let (mut input, mut output) = (0, 0);
        for id in 0..4 {
            let occupied: Vec<_> = (0..256u64)
                .filter(|byte| {
                    entries
                        .iter()
                        .any(|&(key, start, end, _)| key == id && (start..end).contains(byte))
                })
                .collect();
            if let (Some(first), Some(last)) = (occupied.first(), occupied.last()) {
                let len = (last - first + 1) as usize;
                input += len;
                if entries.iter().any(|&(key, _, _, write)| key == id && write) {
                    output += len;
                }
            }
        }
        assert_eq!(result, (count * 4, input, output));
        assert_eq!(visits.get(), count);
        let operations: Vec<_> = (0..count)
            .map(|i| Operation::Draw {
                vertices: 0,
                target: 1,
                arguments: (i % 2 == 0).then_some(2),
            })
            .collect();
        let cost = operation_cost(&operations, &[], &[], None).unwrap();
        assert_eq!(
            cost.bytes(input, output).unwrap(),
            input * 3 + output * 2 + count * 16384 + count.div_ceil(2) * 40
        );
        eprintln!("logical cost: {count} canonical visits, {count} operation visits");
    }
    let visits = std::cell::Cell::new(0);
    assert_eq!(
        canonical_bytes(
            std::iter::repeat((0, 0, 4, false)).inspect(|_| visits.set(visits.get() + 1))
        ),
        Err(Error::Capacity)
    );
    assert_eq!(visits.get(), MAX_BINDINGS + 1);
    assert!(matches!(
        operation_cost(
            &vec![
                Operation::Fill {
                    target: 0,
                    value: 0
                };
                MAX_OPERATIONS + 1
            ],
            &[],
            &[],
            None
        ),
        Err(Error::Capacity)
    ));
}

#[test]
fn logical_cost_checks_auxiliary_arithmetic_and_combined_scratch() {
    let a = OperationCost::draw(2, 3, 5, [0, 0, 100, 1]).unwrap();
    let b = OperationCost::draw(7, 11, 13, [0, 0, 1, 100]).unwrap();
    assert_eq!(a.bytes(0, 0).unwrap(), 40 + 1800);
    assert_eq!(a.checked_add(b).unwrap().bytes(0, 0).unwrap(), 164 + 180000);
    assert_eq!(
        OperationCost::draw(0, 0, 0, [u32::MAX, u32::MAX, 0, 1])
            .unwrap()
            .bytes(0, 0),
        Ok(18)
    );
    assert!(matches!(
        OperationCost::draw(0, 0, 0, [u32::MAX, 0, 1, 1]),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        OperationCost::draw(usize::MAX, 1, 0, [0; 4]),
        Err(Error::Capacity)
    ));
    assert!(matches!(
        OperationCost::compute(usize::MAX, true),
        Err(Error::Capacity)
    ));
    assert_eq!(OperationCost::compute(4, true).unwrap().bytes(8, 4), Ok(88));
    assert_eq!(
        OperationCost::default().bytes(usize::MAX, 0),
        Err(Error::Capacity)
    );
    assert_eq!(
        OperationCost::default().bytes(0, usize::MAX),
        Err(Error::Capacity)
    );
    assert_eq!(canonical_bytes([(0, 4, 4, true)]), Err(Error::Invalid));
    assert_eq!(canonical_bytes([(0, 8, 4, true)]), Err(Error::Invalid));
}

#[test]
fn cpu_readmission_requires_fresh_health_publication_and_retirement() {
    for failure in 0..4 {
        let (memory, binding, _) = fixture(Backend::Model);
        let mut core = Core::new(Fake::default(), memory.clone(), 2, 4096).unwrap();
        let first = core
            .submit(&[binding], &[Operation::Transform { words: 0 }])
            .unwrap();
        assert_eq!(core.cpu_readmission(&memory, &[first]), Ok(false));
        core.driver.done = 1;
        assert_eq!(core.cpu_readmission(&memory, &[first]), Ok(true));
        assert_eq!(core.driver.retired, 1);
        let second = core
            .submit(&[binding], &[Operation::Transform { words: 0 }])
            .unwrap();
        // Historical success cannot authorize readmission with newer work.
        assert_eq!(core.status(first), Ok(Status::CpuVisible));
        assert_eq!(core.cpu_readmission(&memory, &[first]), Ok(false));
        core.driver.done = 2;
        match failure {
            0 => core.driver.query_error = true,
            1 => core.driver.read_error = Some(Error::Publication),
            2 => core.driver.retire_error = true,
            _ => core.driver.read_error = Some(Error::NoHit),
        }
        assert!(core.cpu_readmission(&memory, &[first, second]).is_err());
    }
}

#[test]
fn cpu_readmission_rejects_foreign_memory_tokens_and_terminal_scheduler() {
    let (memory, binding, _) = fixture(Backend::Model);
    let mut core = Core::new(Fake::default(), memory.clone(), 2, 4096).unwrap();
    assert_eq!(
        core.cpu_readmission(&Memory::with_backend(64, Backend::Model), &[]),
        Err(Error::Invalid)
    );
    let token = core
        .submit(&[binding], &[Operation::Transform { words: 0 }])
        .unwrap();
    core.driver.done = 1;
    assert_eq!(core.cpu_readmission(&memory, &[token]), Ok(true));
    assert_eq!(
        core.cpu_readmission(
            &memory,
            &[Token {
                epoch: token.epoch + 1,
                value: token.value
            }]
        ),
        Err(Error::StaleToken)
    );
    core.finish().unwrap();
    assert_eq!(
        core.cpu_readmission(&memory, &[token]),
        Err(Error::Shutdown)
    );
}

#[test]
fn invalid_limits_are_rejected_before_device_discovery() {
    for (capacity, budget) in [(0, 1), (65, 1), (1, 0), (1, MAX_BUDGET + 1)] {
        assert!(matches!(
            Scheduler::new(
                Memory::with_backend(64, Backend::Model),
                usize::MAX,
                capacity,
                budget
            ),
            Err(Error::Capacity)
        ));
    }
}

#[test]
fn first_access_retains_table_through_completion_and_releases_on_rejection() {
    use crate::residency::{Walk, admit};
    for rejected in [false, true] {
        let m = Memory::with_backend(128, Backend::Model);
        let id = m.allocate(64).unwrap();
        let mapping = m
            .map(
                ByteRange::new(GuestVa(0x1000), 64).unwrap(),
                id,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let b = Binding {
            mapping,
            range: ByteRange::new(GuestVa(0x1000), 8).unwrap(),
            write: true,
        };
        let new_id = m.allocate(8).unwrap();
        let walk = Walk {
            root: b.range.start(),
            selector: 0,
            max_steps: 1,
        };
        let (snapshot, bindings, op) = admit(&m, &[b.range], walk, b).unwrap();
        let mut c = Core::new(
            Fake {
                submit_error: if rejected { Some(false) } else { None },
                ..Fake::default()
            },
            m.clone(),
            1,
            8192,
        )
        .unwrap();
        let t = c.submit_with_snapshot(&bindings, &[op], Some(snapshot));
        if rejected {
            assert_eq!(t, Err(Error::Capacity));
            assert_eq!(m.pending_operations().unwrap(), 0);
        } else {
            let t = t.unwrap();
            c.poll().unwrap();
            assert_eq!(c.status(t), Ok(Status::Submitted));
            assert_eq!(
                m.protect(b.mapping, Protection::None),
                Err(nw_memory::Error::Busy)
            );
            assert_eq!(m.unmap(b.mapping), Err(nw_memory::Error::Busy));
            assert_eq!(
                m.map(
                    ByteRange::new(GuestVa(0x2000), 8).unwrap(),
                    new_id,
                    0,
                    Protection::Read
                ),
                Err(nw_memory::Error::Busy)
            );
            c.driver.done = 1;
            c.poll().unwrap();
        }
        m.unmap(b.mapping).unwrap();
        m.map(
            ByteRange::new(GuestVa(0x2000), 8).unwrap(),
            new_id,
            0,
            Protection::Read,
        )
        .unwrap();
    }
}

#[test]
fn first_access_requires_full_declared_ranges_and_never_uses_partial_hints() {
    use crate::residency::{Walk, admit};
    let m = Memory::with_backend(256, Backend::Model);
    let id = m.allocate(256).unwrap();
    let first = ByteRange::new(GuestVa(0x1000), 64).unwrap();
    let a = m.map(first, id, 0, Protection::ReadWrite).unwrap();
    let second = ByteRange::new(GuestVa(0x1040), 64).unwrap();
    let b = m.map(second, id, 64, Protection::Read).unwrap();
    let output = Binding {
        mapping: a,
        range: ByteRange::new(GuestVa(0x1000), 8).unwrap(),
        write: true,
    };
    let walk = Walk {
        root: GuestVa(0x1000),
        selector: 0,
        max_steps: 1,
    };
    let (snapshot, bindings, op) = admit(
        &m,
        &[ByteRange::new(GuestVa(0x1000), 128).unwrap()],
        walk,
        output,
    )
    .unwrap();
    assert_eq!(bindings.len(), 3);
    assert_eq!(bindings[1].range, second);
    let (mut plan, _, _) = prepare(&m, &bindings, &[op], Guest::default(), 8192).unwrap();
    plan.table = Some(crate::residency::AddressTable::build(&snapshot, &plan, &bindings).unwrap());
    let table = plan.table.unwrap();
    assert_eq!(table.arena_bytes, 128); // adjacent aliases deduplicate the backing
    assert_eq!(table.words[4], 0);
    assert_eq!(table.words[10], 16);
    drop(snapshot);
    assert!(matches!(
        admit(
            &m,
            &[ByteRange::new(GuestVa(0x1000), 132).unwrap()],
            walk,
            output
        ),
        Err(Error::InvalidGuestAddress)
    ));
    m.protect(b, Protection::None).unwrap();
    assert!(matches!(
        admit(&m, &[second], walk, output),
        Err(Error::GuestPermission)
    ));
}

#[test]
fn table_rows_must_name_the_leased_mapping_and_its_whole_range() {
    use crate::residency::{Walk, admit};
    let m = Memory::with_backend(128, Backend::Model);
    let id = m.allocate(128).unwrap();
    let a = m
        .map(
            ByteRange::new(GuestVa(0x1000), 64).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    m.map(
        ByteRange::new(GuestVa(0x2000), 64).unwrap(),
        id,
        64,
        Protection::Read,
    )
    .unwrap();
    let output = Binding {
        mapping: a,
        range: ByteRange::new(GuestVa(0x1000), 8).unwrap(),
        write: true,
    };
    let walk = Walk {
        root: GuestVa(0x1000),
        selector: 0,
        max_steps: 1,
    };
    let mut c = Core::new(Fake::default(), m.clone(), 2, 8192).unwrap();
    // Rows in another order, or a row backed by only part of its mapping, would
    // translate guest addresses to the wrong arena bytes.
    let swapped = |b: &mut Vec<Binding>| b.swap(0, 1);
    let partial = |b: &mut Vec<Binding>| {
        b[1].range = ByteRange::new(GuestVa(0x2000), 32).unwrap();
    };
    for change in [&swapped as &dyn Fn(&mut Vec<Binding>), &partial] {
        let (snapshot, mut bindings, op) = admit(&m, &[], walk, output).unwrap();
        change(&mut bindings);
        assert_eq!(
            c.submit_with_snapshot(&bindings, &[op], Some(snapshot)),
            Err(Error::Invalid)
        );
        assert_eq!(c.driver.calls, 0);
        assert_eq!(m.pending_operations(), Ok(0));
    }
    let (snapshot, bindings, op) = admit(&m, &[], walk, output).unwrap();
    c.submit_with_snapshot(&bindings, &[op], Some(snapshot))
        .unwrap();
}

#[test]
fn first_access_capacity_and_unknown_submit_have_no_replay() {
    use crate::residency::{Walk, admit};
    let (m, mut b, _) = fixture(Backend::Model);
    b.range = ByteRange::new(b.mapping.range().start(), 8).unwrap();
    let walk = Walk {
        root: b.range.start(),
        selector: 0,
        max_steps: 1,
    };
    let (snapshot, bindings, op) = admit(&m, &[], walk, b).unwrap();
    let mut c = Core::new(Fake::default(), m.clone(), 1, 1).unwrap();
    assert_eq!(
        c.submit_with_snapshot(&bindings, &[op], Some(snapshot)),
        Err(Error::Capacity)
    );
    assert_eq!(c.driver.calls, 0);
    assert_eq!(m.pending_operations().unwrap(), 0);
    m.protect(b.mapping, Protection::ReadWrite).unwrap();
    let (snapshot, bindings, op) = admit(&m, &[], walk, b).unwrap();
    let mut c = Core::new(
        Fake {
            submit_error: Some(false),
            ..Fake::default()
        },
        m.clone(),
        1,
        8192,
    )
    .unwrap();
    // Unknown submission retains the mapping table and byte ownership indefinitely.
    c.driver.submit_error = Some(true);
    assert_eq!(
        c.submit_with_snapshot(&bindings, &[op], Some(snapshot)),
        Err(Error::DeviceLost)
    );
    assert_eq!(c.stats.submitted, 0);
    assert_eq!(c.stats.uncertain_submissions, 1);
    assert_eq!(c.driver.calls, 1);
    drop(c);
    assert_eq!(m.unmap(b.mapping), Err(nw_memory::Error::Busy));
}

#[test]
fn a_walk_without_a_leaf_is_its_own_outcome_but_bad_addresses_stop_the_run() {
    use crate::residency::{Walk, admit};
    for outcome in [
        Error::NoHit,
        Error::TraversalLimit,
        Error::TraversalDepth,
        Error::InvalidGuestAddress,
        Error::GuestPermission,
        Error::GuestAlignment,
    ] {
        let (m, mut b, alias) = fixture(Backend::Model);
        b.range = ByteRange::new(b.mapping.range().start(), 8).unwrap();
        let walk = Walk {
            root: b.range.start(),
            selector: 0,
            max_steps: 1,
        };
        let mut c = Core::new(Fake::default(), m.clone(), 2, 8192).unwrap();
        let (snapshot, bindings, op) = admit(&m, &[], walk, b).unwrap();
        let t = c
            .submit_with_snapshot(&bindings, &[op], Some(snapshot))
            .unwrap();
        c.driver.done = 1;
        c.driver.read_error = Some(outcome);
        let fatal = !matches!(
            outcome,
            Error::NoHit | Error::TraversalLimit | Error::TraversalDepth
        );
        assert_eq!(
            c.poll().map(|_| ()),
            if fatal { Err(outcome) } else { Ok(()) }
        );
        // Either way the token reports the outcome, nothing was published and
        // the batch, its leases and its table were released.
        assert_eq!(c.status(t), Err(outcome));
        assert_eq!(c.stats.published, 0);
        assert_eq!(c.driver.retired, 1);
        assert_eq!(c.stats.live_bytes, 0);
        assert_eq!(m.pending_operations(), Ok(0));
        let mut bytes = [0; 8];
        if fatal {
            assert!(matches!(
                m.try_lease_read(alias),
                Err(nw_memory::Error::Shutdown)
            ));
            continue;
        }
        m.read_exact(b.range.start(), &mut bytes).unwrap();
        assert_eq!(bytes, [0x55; 8]);
        // Memory and the scheduler stay usable: a later walk and a later
        // ordinary submission both publish.
        c.driver.read_error = None;
        let (snapshot, bindings, op) = admit(&m, &[], walk, b).unwrap();
        let walked = c
            .submit_with_snapshot(&bindings, &[op], Some(snapshot))
            .unwrap();
        c.driver.done = 2;
        c.poll().unwrap();
        assert_eq!(c.status(walked), Ok(Status::CpuVisible));
        assert_eq!(
            (c.stats.submitted, c.stats.gpu_complete, c.stats.published),
            (2, 2, 1)
        );
        let transformed = c
            .submit(&[b], &[Operation::Transform { words: 0 }])
            .unwrap();
        c.driver.done = 3;
        c.poll().unwrap();
        assert_eq!(c.status(transformed), Ok(Status::CpuVisible));
        assert_eq!(c.stats.published, 2);
        assert_eq!(c.status(t), Err(outcome));
        m.read_exact(b.range.start(), &mut bytes).unwrap();
        assert_ne!(bytes, [0x55; 8]);
        m.unmap(alias).unwrap();
        c.finish().unwrap();
    }
}

#[test]
fn walk_outcomes_are_bounded_and_evicted_tokens_are_stale() {
    use crate::residency::{Walk, admit};
    let (m, mut b, alias) = fixture(Backend::Model);
    b.range = ByteRange::new(b.mapping.range().start(), 8).unwrap();
    let walk = Walk {
        root: b.range.start(),
        selector: 0,
        max_steps: 1,
    };
    let mut c = Core::new(Fake::default(), m.clone(), 2, 8192).unwrap();
    c.driver.read_error = Some(Error::NoHit);
    let mut tokens = Vec::new();
    for done in 1..=super::MAX_WALK_OUTCOMES as u64 + 1 {
        let (snapshot, bindings, op) = admit(&m, &[], walk, b).unwrap();
        tokens.push(
            c.submit_with_snapshot(&bindings, &[op], Some(snapshot))
                .unwrap(),
        );
        c.driver.done = done;
        c.poll().unwrap();
    }
    assert_eq!(c.rejected.len(), super::MAX_WALK_OUTCOMES);
    assert_eq!(c.status(tokens[0]), Err(Error::StaleToken));
    assert_eq!(c.status(tokens[1]), Err(Error::NoHit));
    assert_eq!(c.status(*tokens.last().unwrap()), Err(Error::NoHit));
    assert_eq!(c.stats.published, 0);
    m.unmap(alias).unwrap();
    c.finish().unwrap();
}

#[test]
fn cancellations_are_reported_in_order_with_publications_and_never_expire() {
    use std::sync::{Arc, Mutex};
    let (m, binding, alias) = fixture(Backend::Model);
    let mut c = Core::new(Fake::default(), m.clone(), 2, 8192).unwrap();
    // Each retired token: `None` for a publication, the cancellation's error
    // otherwise.
    type Retired = Vec<(Token, Option<Error>)>;
    let seen: Arc<Mutex<Retired>> = Arc::default();
    let sink = seen.clone();
    c.set_observer(Some(Box::new(move |p: Published<'_>| {
        sink.lock().unwrap().push((p.token, None));
    })));
    let sink = seen.clone();
    assert!(
        c.set_cancellation_observer(Some(Box::new(move |token, error| {
            sink.lock().unwrap().push((token, Some(error)));
        })))
        .is_none()
    );
    let op = [Operation::Transform { words: 0 }];
    let mut expected = Vec::new();
    // A publication, then more cancellations than `status` keeps, then
    // another publication.
    for (done, outcome) in std::iter::once(None)
        .chain(std::iter::repeat_n(
            Some(Error::NoHit),
            super::MAX_WALK_OUTCOMES + 1,
        ))
        .chain([Some(Error::GuestStatus(2)), None])
        .enumerate()
    {
        c.driver.read_error = outcome;
        let token = c.submit(&[binding], &op).unwrap();
        c.driver.done = done as u64 + 1;
        c.poll().unwrap();
        expected.push((token, outcome));
    }
    assert_eq!(*seen.lock().unwrap(), expected);
    assert_eq!(c.status(expected[1].0), Err(Error::StaleToken));
    assert_eq!(c.stats.published, 2);
    // The publication observer alone is never told about cancellations.
    assert!(c.set_cancellation_observer(None).is_some());
    c.driver.read_error = Some(Error::NoHit);
    let token = c.submit(&[binding], &op).unwrap();
    c.driver.done += 1;
    c.poll().unwrap();
    assert_eq!(c.status(token), Err(Error::NoHit));
    assert_eq!(seen.lock().unwrap().len(), expected.len());
    m.unmap(alias).unwrap();
    c.finish().unwrap();
}

#[test]
fn a_cancellation_is_recorded_before_its_observer_runs() {
    let (m, binding, alias) = fixture(Backend::Model);
    let mut c = Core::new(Fake::default(), m.clone(), 2, 8192).unwrap();
    c.set_cancellation_observer(Some(Box::new(|_, _| panic!("observer"))));
    c.driver.read_error = Some(Error::NoHit);
    let token = c
        .submit(&[binding], &[Operation::Transform { words: 0 }])
        .unwrap();
    c.driver.done = 1;
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c.poll()));
    assert!(unwound.is_err());
    // The outcome survives the observer's unwind.
    assert_eq!(c.status(token), Err(Error::NoHit));
    c.set_cancellation_observer(None);
    m.unmap(alias).unwrap();
    c.finish().unwrap();
}

/// Model driver. Completion advances only when a test sets `done`.
#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) done: u64,
    pub(crate) retired: usize,
    calls: usize,
    submit_error: Option<bool>,
    pub(crate) read_error: Option<Error>,
    finish_error: bool,
    prepare_error: bool,
    pub(crate) query_error: bool,
    retire_error: bool,
    truncate: bool,
}
impl Driver for Fake {
    type Batch = Vec<Vec<u8>>;
    fn prepare(&mut self, p: &Plan) -> Result<Self::Batch, Error> {
        self.calls += 1;
        if self.prepare_error {
            return Err(Error::Capacity);
        }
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
                Operation::Fill { target, value } => {
                    let s = p.slices[target];
                    for w in bytes[s.group][s.offset..s.offset + s.len]
                        .as_chunks_mut::<4>()
                        .0
                    {
                        *w = value.to_le_bytes();
                    }
                }
                // Lifetime-only model: pointer semantics are checked independently
                // by the hardware suite against authored expected values.
                Operation::Walk { .. } => {}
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
        if self.query_error {
            return Err(Error::DeviceLost);
        }
        Ok(self.done)
    }
    fn readback(&mut self, b: &mut Self::Batch) -> Result<Vec<Vec<u8>>, Error> {
        if let Some(e) = self.read_error {
            Err(e)
        } else {
            let mut out = b.clone();
            if self.truncate {
                out[0].clear();
            }
            Ok(out)
        }
    }
    fn retire(&mut self, _: Self::Batch) -> Result<(), Error> {
        self.retired += 1;
        if self.retire_error {
            return Err(Error::Vulkan(crate::Error::Validation));
        }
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
            assert_eq!(c.stats.submitted, 0);
            assert_eq!(c.stats.uncertain_submissions, 1);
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
    c.driver.read_error = Some(Error::Publication);
    assert_eq!(c.poll(), Err(Error::Publication));
    assert_eq!(c.status(token), Err(Error::Publication));
    assert_eq!(c.driver.retired, 1);
    assert_eq!(m.pending_operations(), Ok(0));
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
/// A walk keeps its 8 MiB admission bound (`docs/FIRST_ACCESS.md`) after
/// other admissions grew to 64 MiB: an 8 MiB readable mapping and the
/// 8-byte output exceed it.
#[test]
fn a_walk_keeps_its_eight_mib_admission_bound() {
    use crate::residency::{Walk, admit};
    let m = Memory::with_backend(9 << 20, Backend::Model);
    let map = |start, len| {
        let id = m.allocate(len as usize).unwrap();
        let range = ByteRange::new(GuestVa(start), len).unwrap();
        (m.map(range, id, 0, Protection::ReadWrite).unwrap(), range)
    };
    let (_, readable) = map(0x10_0000, 8 << 20);
    let (mapping, range) = map(0x100_0000, 8);
    let output = Binding {
        mapping,
        range,
        write: true,
    };
    let walk = Walk {
        root: readable.start(),
        selector: 0,
        max_steps: 1,
    };
    let (snapshot, bindings, op) = admit(&m, &[readable], walk, output).unwrap();
    let mut c = Core::new(Fake::default(), m.clone(), 1, MAX_BUDGET).unwrap();
    assert_eq!(
        c.submit_with_snapshot(&bindings, &[op], Some(snapshot)),
        Err(Error::Capacity)
    );
    assert_eq!(c.driver.calls, 0);
}
/// A word operation runs in one dispatch of at most 65535 groups, so its
/// slice holds at most `MAX_WORD_BYTES` now that a binding may be 64 MiB.
#[test]
fn word_slices_fit_one_dispatch() {
    // 65535 groups of 64 words, then one block more.
    let len = 65_535 * 256 + 256;
    let m = Memory::with_backend(len as usize, Backend::Model);
    let id = m.allocate(len as usize).unwrap();
    let range = ByteRange::new(GuestVa(0x10_0000), len).unwrap();
    let mapping = m.map(range, id, 0, Protection::ReadWrite).unwrap();
    let mut c = Core::new(Fake::default(), m, 1, MAX_BUDGET).unwrap();
    for (bytes, expected) in [(len, Err(Error::Unsupported)), (len - 256, Ok(()))] {
        let b = Binding {
            mapping,
            range: ByteRange::new(range.start(), bytes).unwrap(),
            write: true,
        };
        let result = c.submit(&[b], &[Operation::Transform { words: 0 }]);
        assert_eq!(result.map(|_| ()), expected, "{bytes} bytes");
    }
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
fn reads_in_separate_operations_all_precede_the_next_write() {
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
            group: 2,
            offset: 0,
            len: 24,
            write: true,
        },
    ];
    // Two different readers of group 0, each in its own operation, then a writer.
    let ops = [
        Operation::Draw {
            vertices: 0,
            target: 1,
            arguments: None,
        },
        Operation::Copy {
            source: 0,
            target: 2,
        },
        Operation::Fill {
            target: 0,
            value: 0,
        },
    ];
    let deps = dependencies(&slices, &ops, 3).unwrap();
    let group0 = |i: usize| -> Vec<_> {
        deps[i]
            .iter()
            .filter(|d| d.group == 0)
            .map(|d| (d.before, d.after))
            .collect()
    };
    // Reads after the initial upload, but no read-after-read edge.
    assert_eq!(group0(0), [(Access::CopyWrite, Access::VertexRead)]);
    assert_eq!(group0(1), [(Access::CopyWrite, Access::CopyRead)]);
    assert_eq!(
        group0(2),
        [
            (Access::CopyWrite, Access::FillWrite),
            (Access::VertexRead, Access::FillWrite),
            (Access::CopyRead, Access::FillWrite),
        ]
    );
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

#[test]
fn preparation_query_readback_and_retirement_failures_preserve_authority() {
    for mode in 0..4 {
        let (m, b, _) = fixture(Backend::Model);
        let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
        if mode == 0 {
            c.driver.prepare_error = true;
            assert_eq!(
                c.submit(&[b], &[Operation::Transform { words: 0 }]),
                Err(Error::Capacity)
            );
            assert_eq!(m.pending_operations(), Ok(0));
            assert!(m.try_lease_read(b.mapping).is_ok());
            continue;
        }
        let t = c
            .submit(&[b], &[Operation::Transform { words: 0 }])
            .unwrap();
        if mode == 1 {
            c.driver.query_error = true;
        } else {
            c.driver.done = 1;
            if mode == 2 {
                c.driver.truncate = true;
            } else {
                c.driver.retire_error = true;
            }
        }
        assert!(c.poll().is_err());
        assert!(c.status(t).is_err());
        assert_eq!(c.stats.published, 0);
        assert_eq!(m.pending_operations(), Ok(usize::from(mode == 1)));
        assert!(matches!(
            m.try_lease_read(b.mapping),
            Err(nw_memory::Error::Shutdown)
        ));
    }
}

#[test]
fn disjoint_publication_aliases_and_readonly_inputs_share_one_backing() {
    let (m, b, alias) = fixture(Backend::Model);
    let other = Binding {
        mapping: alias,
        range: ByteRange::new(GuestVa(160), 8).unwrap(),
        write: true,
    };
    let read = Binding {
        mapping: alias,
        range: ByteRange::new(GuestVa(136), 16).unwrap(),
        write: false,
    };
    let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
    c.submit(
        &[b, other, read],
        &[
            Operation::Transform { words: 0 },
            Operation::Transform { words: 1 },
        ],
    )
    .unwrap();
    assert_eq!(m.pending_operations(), Ok(1));
    c.driver.done = 1;
    c.poll().unwrap();
    let lease = m.try_lease_read(b.mapping).unwrap();
    assert_eq!(lease.backing_version().unwrap().1, 2);
    let mut hole = [0; 8];
    lease.read(GuestVa(24), &mut hole).unwrap();
    assert_eq!(hole, [0x55; 8]);
}

#[test]
fn multibacking_busy_rolls_back_without_waiting_and_does_not_block_retirement() {
    let m = Memory::with_backend(128, Backend::Model);
    let mut bindings = Vec::new();
    for i in 0..2 {
        let id = m.allocate(64).unwrap();
        let r = ByteRange::new(GuestVa(i * 128), 64).unwrap();
        let mapping = m.map(r, id, 0, Protection::ReadWrite).unwrap();
        bindings.push(Binding {
            mapping,
            range: r,
            write: true,
        });
    }
    let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
    c.submit(&[bindings[1]], &[Operation::Transform { words: 0 }])
        .unwrap();
    assert_eq!(
        c.submit(&bindings, &[Operation::Transform { words: 0 }]),
        Err(Error::Memory(nw_memory::Error::Busy))
    );
    assert_eq!(m.pending_operations(), Ok(1));
    assert!(m.try_lease(bindings[0].mapping).is_ok());
    c.driver.done = 1;
    c.poll().unwrap();
    c.submit(
        &bindings,
        &[
            Operation::Transform { words: 0 },
            Operation::Transform { words: 1 },
        ],
    )
    .unwrap();
    c.driver.done = 2;
    c.poll().unwrap();
    assert_eq!(m.pending_operations(), Ok(0));
}

#[test]
fn bounded_growth_and_retirement_counts_at_three_sizes() {
    for count in [4usize, 16, 64] {
        let m = Memory::with_backend(count * 64, Backend::Model);
        let mut bindings = Vec::new();
        for i in 0..count {
            let id = m.allocate(64).unwrap();
            let r = ByteRange::new(GuestVa((i * 128) as u64), 64).unwrap();
            let mapping = m.map(r, id, 0, Protection::ReadWrite).unwrap();
            bindings.push(Binding {
                mapping,
                range: r,
                write: true,
            });
        }
        let mut c = Core::new(Fake::default(), m.clone(), count, count * 64 * 5).unwrap();
        for b in &bindings {
            c.submit(&[*b], &[Operation::Transform { words: 0 }])
                .unwrap();
        }
        assert_eq!(c.stats.live_batches, count);
        assert_eq!(c.stats.peak_bytes, count * 64 * 5);
        assert_eq!(m.pending_operations(), Ok(count));
        c.driver.done = count as u64;
        c.poll().unwrap();
        assert_eq!(c.driver.retired, count);
        assert_eq!(c.stats.live_bytes, 0);
        assert_eq!(m.pending_operations(), Ok(0));
        eprintln!(
            "growth batches={count} driver_prepares={} retired={} peak_logical_bytes={}",
            c.driver.calls, c.driver.retired, c.stats.peak_bytes
        );
    }
    for count in [16usize, 64, 256] {
        let (m, b, _) = fixture(Backend::Model);
        let ops = vec![Operation::Transform { words: 0 }; count];
        let (p, _, _) = prepare(&m, &[b], &ops, Guest::default(), 4096).unwrap();
        let barriers: usize = p.barriers.iter().map(Vec::len).sum();
        assert_eq!(barriers, count);
        eprintln!(
            "growth operations={count} dependencies={barriers} input_bytes={}",
            p.inputs[0].len()
        );
    }
}

#[test]
fn remap_rejects_old_generation_and_timeline_limit_cannot_wrap() {
    let (m, b, _) = fixture(Backend::Model);
    m.unmap(b.mapping).unwrap();
    let id = m.allocate(1);
    assert!(id.is_err());
    let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
    assert_eq!(
        c.submit(&[b], &[Operation::Transform { words: 0 }]),
        Err(Error::Memory(nw_memory::Error::StaleMapping))
    );
    c.stats.submitted = u64::MAX;
    assert_eq!(
        c.submit(&[b], &[Operation::Transform { words: 0 }]),
        Err(Error::Capacity)
    );
    c.stats.submitted = 64;
    c.stats.gpu_complete = 0;
    assert_eq!(
        c.submit(&[b], &[Operation::Transform { words: 0 }]),
        Err(Error::Capacity)
    );
}

#[test]
fn dropped_scheduler_does_not_release_pending_mapping_leases() {
    let (m, b, _) = fixture(Backend::Model);
    let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
    c.submit(&[b], &[Operation::Transform { words: 0 }])
        .unwrap();
    drop(c);
    assert_eq!(m.pending_operations(), Ok(1));
    assert_eq!(m.shutdown(), Err(nw_memory::Error::Busy));
}

// One oracle drives both the model and actual GPU, with expected arithmetic
// computed independently from the canonical backing's word indices.
fn overlapping_alias_contract<D: Driver>(mut c: Core<D>, mut complete: impl FnMut(&mut D, u64)) {
    let m = c.memory.clone();
    let id = m.allocate(128).unwrap();
    let a = m
        .map(
            ByteRange::new(GuestVa(0), 128).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let alias = m
        .map(
            ByteRange::new(GuestVa(256), 128).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let intervals = [(8u64, 32u64), (24, 32), (28, 8), (80, 16)];
    let bindings: Vec<_> = intervals
        .iter()
        .enumerate()
        .map(|(i, &(start, len))| Binding {
            mapping: if i % 2 == 0 { a } else { alias },
            range: ByteRange::new(GuestVa(start + if i % 2 == 0 { 0 } else { 256 }), len).unwrap(),
            write: true,
        })
        .collect();
    let ops: Vec<_> = (0..bindings.len())
        .map(|words| Operation::Transform { words })
        .collect();
    let mut expected = [0u32; 32];
    for round in 1..=2u64 {
        // CPU overwrite after retirement must be the next GPU input, even in holes.
        for (i, w) in expected.iter_mut().enumerate() {
            *w = i as u32 + round as u32 * 100;
        }
        let bytes: Vec<_> = expected.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.write_exact(GuestVa(256), &bytes).unwrap();
        let version = m.try_lease_read(a).unwrap().backing_version().unwrap().1;
        let t = c.submit(&bindings, &ops).unwrap();
        assert_eq!(m.unmap(alias), Err(nw_memory::Error::Busy));
        assert!(matches!(m.try_lease(a), Err(nw_memory::Error::Busy)));
        complete(&mut c.driver, round);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while c.status(t).unwrap() != Status::CpuVisible {
            c.poll().unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        for &(start, len) in &intervals {
            for i in 0..len / 4 {
                let word = &mut expected[(start / 4 + i) as usize];
                *word = word.wrapping_mul(3).wrapping_add(i as u32) ^ 0xa5a5a5a5;
            }
        }
        let expected_bytes: Vec<_> = expected.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut actual = [0; 128];
        m.read_exact(GuestVa(0), &mut actual).unwrap();
        assert_eq!(actual.as_slice(), expected_bytes);
        m.read_exact(GuestVa(256), &mut actual).unwrap();
        assert_eq!(actual.as_slice(), expected_bytes);
        assert_eq!(
            m.try_lease_read(a).unwrap().backing_version().unwrap().1,
            version + 1
        );
        assert_eq!(m.pending_operations(), Ok(0));
        assert_eq!(c.stats.live_bytes, 0);
    }
    m.unmap(a).unwrap();
    m.unmap(alias).unwrap();
    let fresh = m.allocate(128).unwrap();
    let new = m.map(a.range(), fresh, 0, Protection::ReadWrite).unwrap();
    assert!(matches!(
        m.try_lease_read(a),
        Err(nw_memory::Error::StaleMapping)
    ));
    let mut bytes = [1; 128];
    m.read_exact(new.range().start(), &mut bytes).unwrap();
    assert_eq!(bytes, [0; 128]);
    assert!(matches!(
        c.submit(&bindings, &ops),
        Err(Error::Memory(nw_memory::Error::StaleMapping))
    ));
    let t = c
        .submit(
            &[Binding {
                mapping: new,
                range: new.range(),
                write: true,
            }],
            &[Operation::Transform { words: 0 }],
        )
        .unwrap();
    complete(&mut c.driver, 3);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while c.status(t).unwrap() != Status::CpuVisible {
        c.poll().unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    m.read_exact(GuestVa(0), &mut bytes).unwrap();
    let expected: Vec<_> = (0..32u32)
        .flat_map(|i| (i ^ 0xa5a5a5a5).to_le_bytes())
        .collect();
    assert_eq!(bytes.as_slice(), expected);
    c.finish().unwrap();
}

#[test]
fn overlapping_aliases_publish_once_preserve_holes_and_refresh_cpu_writes() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(512, backend);
        overlapping_alias_contract(Core::new(Fake::default(), m, 2, 4096).unwrap(), |d, v| {
            d.done = v
        });
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn gpu_overlapping_aliases_publish_once_preserve_holes_and_refresh_cpu_writes() {
    let m = Memory::new(512);
    overlapping_alias_contract(
        Core::new(crate::schedule_driver::Vulkan::new(0).unwrap(), m, 2, 4096).unwrap(),
        |_, _| {},
    );
}

#[test]
fn alias_union_growth_is_bounded_and_covers_each_byte_once() {
    for n in [1, 8, 64] {
        let m = Memory::with_backend(1024, Backend::Model);
        let id = m.allocate(1024).unwrap();
        let a = m
            .map(
                ByteRange::new(GuestVa(0), 1024).unwrap(),
                id,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let bindings: Vec<_> = (0..n)
            .map(|i| Binding {
                mapping: a,
                range: ByteRange::new(GuestVa(i * 4), 16).unwrap(),
                write: true,
            })
            .collect();
        let (p, o, bytes) = prepare(
            &m,
            &bindings,
            &[Operation::Transform { words: 0 }],
            Guest::default(),
            4096,
        )
        .unwrap();
        assert_eq!(bytes, (n as usize - 1) * 4 + 16);
        assert_eq!(p.inputs.len(), 1);
        assert_eq!(o.parts.len(), 1);
        assert_eq!(o.parts[0].len(), n as usize);
        assert_eq!(o.parts[0].iter().map(|p| p.len).sum::<usize>(), bytes);
        let mut end = 0;
        for part in &o.parts[0] {
            assert_eq!(part.offset, end);
            end += part.len;
        }
    }
}

impl Plan {
    pub(crate) fn test_transform() -> Self {
        Plan {
            table: None,
            inputs: vec![vec![0; 64]],
            outputs: vec![true],
            slices: vec![Slice {
                group: 0,
                offset: 0,
                len: 64,
                write: true,
            }],
            operations: vec![Operation::Transform { words: 0 }],
            barriers: vec![vec![Dependency {
                group: 0,
                before: Access::CopyWrite,
                after: Access::ComputeReadWrite,
            }]],
            guest: Guest::default(),
            draw_extent: None,
        }
    }
    pub(crate) fn test_walk() -> Self {
        Plan {
            table: Some(crate::residency::AddressTable {
                words: vec![0, 0, 64, 0, 0, 1],
                arena_bytes: 64,
            }),
            inputs: vec![vec![0; 64]],
            outputs: vec![true],
            slices: vec![
                Slice {
                    group: 0,
                    offset: 0,
                    len: 64,
                    write: false,
                },
                Slice {
                    group: 0,
                    offset: 48,
                    len: 8,
                    write: true,
                },
            ],
            operations: vec![Operation::Walk {
                root: 0,
                selector: 0,
                max_steps: 1,
                output: 1,
            }],
            barriers: vec![vec![]],
            guest: Guest::default(),
            draw_extent: None,
        }
    }
}

#[test]
fn fully_covered_write_view_cannot_borrow_another_alias_permission() {
    for backend in [Backend::Model, Backend::Host] {
        let (m, mut b, alias) = fixture(backend);
        b.range = b.mapping.range();
        m.protect(alias, Protection::Read).unwrap();
        let covered = Binding {
            mapping: alias,
            range: ByteRange::new(GuestVa(136), 8).unwrap(),
            write: true,
        };
        let mut c = Core::new(Fake::default(), m.clone(), 2, 4096).unwrap();
        assert_eq!(
            c.submit(&[b, covered], &[Operation::Transform { words: 1 }]),
            Err(Error::Memory(nw_memory::Error::Permission))
        );
        assert_eq!(c.driver.calls, 0);
        assert_eq!(m.pending_operations(), Ok(0));
        let mut bytes = [0; 64];
        m.read_exact(GuestVa(0), &mut bytes).unwrap();
        assert_eq!(bytes, [0x55; 64]);
    }
}

#[test]
fn only_output_groups_are_charged_for_readback() {
    let m = Memory::with_backend(256, Backend::Model);
    let mut bindings = Vec::new();
    for (i, write) in [(0u64, false), (1, true)] {
        let id = m.allocate(64).unwrap();
        let r = ByteRange::new(GuestVa(i * 128), 64).unwrap();
        let mapping = m.map(r, id, 0, Protection::ReadWrite).unwrap();
        bindings.push(Binding {
            mapping,
            range: r,
            write,
        });
    }
    // 3 * 64 for the read-only group and 5 * 64 for the output group. The
    // budget is too small to charge a readback for both.
    let mut c = Core::new(Fake::default(), m.clone(), 2, 8 * 64).unwrap();
    let plan = prepare(
        &m,
        &bindings,
        &[Operation::Transform { words: 1 }],
        Guest::default(),
        4096,
    )
    .unwrap()
    .0;
    assert_eq!(plan.outputs, [false, true]);
    drop(plan);
    c.submit(&bindings, &[Operation::Transform { words: 1 }])
        .unwrap();
    assert_eq!(c.stats.live_bytes, 8 * 64);
    c.driver.done = 1;
    c.poll().unwrap();
    assert_eq!(c.stats.live_bytes, 0);
    assert_eq!(m.pending_operations(), Ok(0));
}

impl Plan {
    /// A plan with zeroed output groups of these sizes, using real hazards.
    pub(crate) fn test_operations(
        groups: &[usize],
        slices: Vec<Slice>,
        operations: Vec<Operation>,
    ) -> Plan {
        let barriers = crate::schedule::dependencies(&slices, &operations, groups.len()).unwrap();
        let mut outputs = vec![false; groups.len()];
        for s in &slices {
            outputs[s.group] |= s.write;
        }
        Plan {
            table: None,
            inputs: groups.iter().map(|&n| vec![0; n]).collect(),
            outputs,
            slices,
            operations,
            barriers,
            guest: Guest::default(),
            draw_extent: None,
        }
    }
}

type Seen = Vec<(
    Token,
    Vec<(BackingId, u64)>,
    Vec<(BackingId, usize, Vec<u8>)>,
)>;

#[test]
fn every_publication_path_reports_exact_versions_and_bytes() {
    let memory = Memory::with_backend(256, Backend::Model);
    let id = memory.allocate(64).unwrap();
    let mapping = memory
        .map(
            ByteRange::new(GuestVa(0), 64).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let binding = Binding {
        mapping,
        range: ByteRange::new(GuestVa(8), 16).unwrap(),
        write: true,
    };
    let other = memory.allocate(16).unwrap();
    let input = memory
        .map(
            ByteRange::new(GuestVa(512), 16).unwrap(),
            other,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let read = Binding {
        mapping: input,
        range: input.range(),
        write: false,
    };
    let version = |mapping| {
        memory
            .try_lease_read(mapping)
            .unwrap()
            .backing_version()
            .unwrap()
    };
    let (backing, base) = version(binding.mapping);
    let mut core = Core::new(Fake::default(), memory.clone(), 4, 4096).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Seen::new()));
    let (sink, observed) = (seen.clone(), memory.clone());
    assert!(
        core.set_observer(Some(Box::new(move |p: Published<'_>| {
            // Observed between this publication and any later one, and the
            // written bytes are the canonical bytes at that version.
            let lease = observed.try_lease_read(mapping).unwrap();
            let (b, v) = lease.backing_version().unwrap();
            assert_eq!(p.outputs, &[(b, v)]);
            for w in p.writes {
                let mut now = vec![0; w.bytes.len()];
                lease.read(GuestVa(w.offset as u64), &mut now).unwrap();
                assert_eq!(now, w.bytes);
            }
            let writes = p.writes.iter();
            let writes = writes.map(|w| (w.backing, w.offset, w.bytes.to_vec()));
            sink.lock()
                .unwrap()
                .push((p.token, p.outputs.to_vec(), writes.collect()));
        })))
        .is_none()
    );
    let op = [Operation::Transform { words: 0 }];
    let first = core.submit(&[binding, read], &op).unwrap();
    core.poll().unwrap();
    assert!(seen.lock().unwrap().is_empty(), "nothing completed yet");
    core.driver.done = 1;
    core.poll().unwrap();
    let second = core.submit(&[binding], &op).unwrap();
    let third = core.submit(&[read], &op[..0]);
    assert!(third.is_err(), "operations are required");
    core.driver.done = 2;
    // CPU readmission publishes too, and is observed.
    assert!(core.cpu_readmission(&memory, &[second]).unwrap());
    let third = core.submit(&[binding], &op).unwrap();
    core.driver.done = 3;
    // So is the publication made by shutdown.
    core.finish().unwrap();
    let seen = seen.lock().unwrap();
    let tokens: Vec<_> = seen.iter().map(|s| (s.0, s.1.clone())).collect();
    // The read-only backing is never listed as an output.
    assert_eq!(
        tokens,
        vec![
            (first, vec![(backing, base + 1)]),
            (second, vec![(backing, base + 2)]),
            (third, vec![(backing, base + 3)])
        ]
    );
    for (_, _, writes) in seen.iter() {
        assert_eq!(writes.len(), 1);
        assert_eq!(
            (writes[0].0, writes[0].1, writes[0].2.len()),
            (backing, 8, 16)
        );
    }
    assert_eq!(version(binding.mapping), (backing, base + 3));
}

/// A minimal scheduled triangle, with no stage storage bindings.
fn guest_triangle() -> GuestDraw {
    use nw_shader::{
        module_cache::Lowered,
        spirv::{emit_pixel, emit_vertex},
        ssa::{Stage, SystemValue},
        testing::{asm::*, compile_planned, graphics_programs},
        translate::{InputValue, TranslateOptions},
    };
    use std::sync::Arc;

    let [vertex, pixel] = [Stage::Vertex, Stage::Pixel].map(|stage| {
        let mut options = TranslateOptions::with_user_data(32, stage, 0);
        let code = if stage == Stage::Vertex {
            options.vgprs = vec![(0, InputValue::System(SystemValue::VertexIndex))];
            graphics_programs::vertex()
        } else {
            let mut code = vec![vop1(OP_V_MOV_B32, 0, inline_u32(0))];
            code.extend(exp(0, 0xF, [0; 4], true, true));
            code.push(S_ENDPGM);
            code
        };
        let (function, plan) = compile_planned(&code, 0x1000, &options).unwrap();
        let module = if stage == Stage::Vertex {
            emit_vertex(&function, &plan)
        } else {
            emit_pixel(&function, &plan)
        }
        .unwrap();
        assert_eq!(module.interface().buffers, 0);
        GuestStage {
            control: vec![0; module.interface().control_words() as usize],
            module: Arc::new(Lowered { plan, module }),
            buffers: Vec::new(),
        }
    });
    GuestDraw {
        vertex,
        pixel,
        target: 0,
        width: 1,
        height: 1,
        bgra: false,
        viewport: [0.0, 0.0, 1.0, 1.0],
        scissor: [0, 0, 1, 1],
        cull_front: false,
        cull_back: false,
        front_clockwise: false,
        vertices: 3,
        instances: 1,
        indices: None,
        mesh: None,
    }
}

/// A writable target with precisely these dimensions, without a GPU.
fn draw_target(width: u32, height: u32) -> (Memory, Binding) {
    let len = u64::from(width) * u64::from(height) * 4;
    let memory = Memory::with_backend(len as usize, Backend::Model);
    let backing = memory.allocate(len as usize).unwrap();
    let range = ByteRange::new(GuestVa(0x10_0000), len).unwrap();
    let mapping = memory
        .map(range, backing, 0, Protection::ReadWrite)
        .unwrap();
    (
        memory,
        Binding {
            mapping,
            range,
            write: true,
        },
    )
}

#[test]
fn unused_draw_records_never_size_images_or_invalidate_a_fill() {
    let mut unused = guest_triangle();
    unused.scissor = [0, 0, u32::MAX, u32::MAX];
    unused.width = u32::MAX;
    unused.height = u32::MAX;
    unused.target = usize::MAX;
    for records in [1, 8, 64] {
        let (memory, binding) = draw_target(1, 1);
        let mut core = Core::new(Fake::default(), memory.clone(), 1, 20).unwrap();
        let token = core
            .submit_planned(
                &[binding],
                &[Operation::Fill {
                    target: 0,
                    value: 0x1234_5678,
                }],
                None,
                Guest {
                    draws: vec![unused.clone(); records],
                    ..Guest::default()
                },
            )
            .unwrap();
        assert_eq!(core.stats.live_bytes, 20, "unused records {records}");
        core.driver.done = token.value;
        core.poll().unwrap();
        let mut bytes = [0; 4];
        memory
            .read_exact(binding.range.start(), &mut bytes)
            .unwrap();
        assert_eq!(bytes, 0x1234_5678u32.to_le_bytes());
        core.finish().unwrap();
    }
}

#[test]
fn mesh_features_follow_bounded_operation_references() {
    let vertex = guest_triangle();
    let mut mesh = vertex.clone();
    // Deliberately invalid unused metadata must not require mesh support.
    mesh.mesh = Some(GuestMesh {
        records: Vec::new(),
        words: 0,
    });
    for count in [1, 8, 64] {
        let mut draws = vec![mesh.clone(); count];
        draws.push(vertex.clone());
        assert_eq!(
            referenced_mesh(
                &[Operation::Fill {
                    target: 0,
                    value: 7
                }],
                &draws
            ),
            Ok(false)
        );
        assert_eq!(
            referenced_mesh(&[Operation::GuestDraw { draw: count }; 256], &draws),
            Ok(false)
        );
        assert_eq!(
            referenced_mesh(&[Operation::GuestDraw { draw: 0 }], &draws),
            Ok(true)
        );
        assert_eq!(
            referenced_mesh(&[Operation::GuestDraw { draw: count + 1 }], &draws),
            Err(Error::Invalid)
        );
        assert_eq!(
            referenced_mesh(&[Operation::GuestDraw { draw: count }; 257], &draws),
            Err(Error::Capacity)
        );
    }
}

#[test]
fn planned_draw_extent_uses_only_validated_operation_references() {
    let (memory, binding) = draw_target(8, 8);
    let mut draw = guest_triangle();
    draw.width = 8;
    draw.height = 8;
    let mut unused = draw.clone();
    unused.scissor = [u32::MAX; 4];
    for (scissor, operations, expected) in [
        (
            [0, 0, 8, 8],
            vec![Operation::Fill {
                target: 0,
                value: 0,
            }],
            None,
        ),
        (
            [8, 7, 0, 1],
            vec![Operation::GuestDraw { draw: 1 }],
            Some([1, 1]),
        ),
        (
            [7, 8, 1, 0],
            vec![Operation::GuestDraw { draw: 1 }],
            Some([1, 1]),
        ),
        (
            [2, 3, 4, 2],
            vec![Operation::GuestDraw { draw: 1 }; 8],
            Some([6, 5]),
        ),
    ] {
        draw.scissor = scissor;
        let (plan, ownership, _) = prepare(
            &memory,
            &[binding],
            &operations,
            Guest {
                draws: vec![unused.clone(), draw.clone()],
                ..Guest::default()
            },
            MAX_BYTES,
        )
        .unwrap();
        assert_eq!(plan.draw_extent(), expected);
        drop((plan, ownership));
    }
    draw.scissor = [7, 0, 2, 1];
    assert!(matches!(
        prepare(
            &memory,
            &[binding],
            &[Operation::GuestDraw { draw: 0 }],
            Guest {
                draws: vec![draw.clone()],
                ..Guest::default()
            },
            MAX_BYTES,
        ),
        Err(Error::Invalid)
    ));
    draw.scissor = [0, 0, 1, 1];
    assert!(matches!(
        prepare(
            &memory,
            &[binding],
            &[Operation::GuestDraw { draw: 0 }; MAX_OPERATIONS + 1],
            Guest {
                draws: vec![draw],
                ..Guest::default()
            },
            MAX_BYTES,
        ),
        Err(Error::Capacity)
    ));
    assert_eq!(draw_image_bytes(None), Ok(0));
    assert_eq!(draw_image_bytes(Some([1, 1])), Ok(18));
    assert_eq!(draw_image_bytes(Some([u32::MAX; 2])), Err(Error::Capacity));
}

/// The rejecting driver distinguishes admission from recording without
/// pretending to render: exact budget reaches it; one byte less does not.
fn check_draw_budget(draws: Vec<GuestDraw>, operations: Vec<Operation>, expected: usize) {
    let (memory, binding) = draw_target(draws[0].width, draws[0].height);
    for (budget, calls) in [(expected - 1, 0), (expected, 1)] {
        let mut core = Core::new(
            Fake {
                prepare_error: true,
                ..Fake::default()
            },
            memory.clone(),
            1,
            budget,
        )
        .unwrap();
        assert_eq!(
            core.submit_planned(
                &[binding],
                &operations,
                None,
                Guest {
                    draws: draws.clone(),
                    ..Guest::default()
                },
            ),
            Err(Error::Capacity)
        );
        assert_eq!(core.driver.calls, calls, "budget {budget}");
        // Both admission refusal and driver refusal release canonical ownership.
        memory
            .write_exact(binding.range.start(), &[0x5a; 4])
            .unwrap();
    }
}

#[test]
fn shared_draw_images_charge_one_cross_combined_extent_and_per_draw_controls() {
    let mut draw = guest_triangle();
    draw.width = 8;
    draw.height = 8;
    draw.scissor = [2, 3, 4, 2];
    let control = (draw.vertex.control.len() + draw.pixel.control.len()) * 4;
    for count in [1, 8, 64] {
        // Canonical target: 256 bytes with five representations. Scratch
        // image: right edge 6, bottom edge 5, 16-byte color plus 2-byte depth.
        let expected = 1280 + 540 + count * control;
        check_draw_budget(
            vec![draw.clone()],
            vec![Operation::GuestDraw { draw: 0 }; count],
            expected,
        );
        eprintln!(
            "{count} draw references: scratch 540 bytes, controls {} bytes",
            count * control
        );
    }
    let mut empty = draw.clone();
    empty.scissor = [8, 8, 0, 0];
    check_draw_budget(
        vec![empty],
        vec![Operation::GuestDraw { draw: 0 }],
        1280 + 18 + control,
    );
    // The full operation bound remains admitted for repeated references.
    check_draw_budget(
        vec![draw.clone()],
        vec![Operation::GuestDraw { draw: 0 }; MAX_OPERATIONS],
        1280 + 540 + MAX_OPERATIONS * control,
    );
    draw.width = 64;
    draw.height = 1;
    draw.scissor = [48, 0, 16, 1];
    let mut tall = draw.clone();
    tall.width = 1;
    tall.height = 64;
    tall.scissor = [0, 48, 1, 16];
    // Two individually narrow draws need a 64x64 shared rectangle, not
    // the sum of their areas or the largest individual area.
    check_draw_budget(
        vec![draw, tall],
        vec![
            Operation::GuestDraw { draw: 0 },
            Operation::GuestDraw { draw: 1 },
        ],
        1280 + 73728 + 2 * control,
    );
}

#[test]
fn target_extent_overflow_is_refused_before_recording() {
    let mut draw = guest_triangle();
    let slice = |_| {
        Ok(Slice {
            group: 0,
            offset: 0,
            len: 4,
            write: true,
        })
    };
    assert_eq!(validate_draw(&draw, slice), Ok(()));
    for (width, height) in [
        ((1 << 31) - 1, (1 << 31) + 1),
        (1 << 31, 1 << 31),
        (u32::MAX, u32::MAX),
    ] {
        draw.width = width;
        draw.height = height;
        assert_eq!(validate_draw(&draw, slice), Err(Error::Invalid));
    }
}

#[test]
fn indexed_draw_refuses_stage_storage_aliases_but_allows_adjacent_bytes() {
    use nw_shader::{
        module_cache::Lowered,
        spirv::emit_vertex,
        ssa::{Stage, SystemValue},
        testing::{asm::*, compile_planned, graphics_programs},
        translate::{InputValue, TranslateOptions},
    };
    use std::sync::Arc;

    let mut draw = guest_triangle();
    let mut options = TranslateOptions::with_user_data(32, Stage::Vertex, 4);
    options.vgprs = vec![(0, InputValue::System(SystemValue::VertexIndex))];
    let mut code = mubuf(
        OP_BUFFER_STORE_DWORD,
        0,
        0,
        0,
        inline_u32(0),
        0,
        true,
        false,
        false,
    );
    code.extend(graphics_programs::vertex());
    let (function, plan) = compile_planned(&code, 0x1000, &options).unwrap();
    let module = emit_vertex(&function, &plan).unwrap();
    assert_eq!(module.interface().buffers, 1);
    draw.vertex = GuestStage {
        control: vec![0; module.interface().control_words() as usize],
        module: Arc::new(Lowered { plan, module }),
        buffers: vec![1],
    };
    draw.indices = Some((2, true));

    let target = Slice {
        group: 0,
        offset: 0,
        len: 4,
        write: true,
    };
    let storage = Slice {
        group: 1,
        offset: 16,
        len: 12,
        write: true,
    };
    for (group, offset, result) in [
        (1, 16, Err(Error::Invalid)),
        (1, 20, Err(Error::Invalid)),
        (1, 4, Ok(())),
        (1, 28, Ok(())),
        (2, 16, Ok(())),
    ] {
        let slices = [
            target,
            storage,
            Slice {
                group,
                offset,
                len: 12,
                write: false,
            },
        ];
        assert_eq!(
            validate_draw(&draw, |i| slices.get(i).copied().ok_or(Error::Invalid)),
            result,
            "group {group}, offset {offset}"
        );
    }
}

#[test]
fn repeated_draw_bindings_keep_one_dependency_per_access_pair() {
    use Access::{ComputeReadWrite, CopyWrite, GraphicsReadWrite, IndexRead};
    let slices = [
        Slice {
            group: 0,
            offset: 0,
            len: 4,
            write: true,
        },
        Slice {
            group: 1,
            offset: 0,
            len: 16,
            write: true,
        },
        Slice {
            group: 1,
            offset: 16,
            len: 8,
            write: false,
        },
    ];
    let mut draw = guest_triangle();
    draw.indices = Some((2, false));
    let op = Operation::GuestDraw { draw: 0 };
    for slots in [1, 8, 32] {
        // Model multiple descriptor slots naming the same canonical buffer.
        draw.vertex.buffers = vec![1; slots];
        draw.pixel.buffers = vec![1; slots];
        let guest = Guest {
            draws: vec![draw.clone()],
            ..Guest::default()
        };
        let dependencies = dependencies_with(&slices, &[op, op], &guest, 2).unwrap();
        let edges = |i: usize| {
            dependencies[i]
                .iter()
                .map(|edge| (edge.group, edge.before, edge.after))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            edges(0),
            [
                (0, CopyWrite, ComputeReadWrite),
                (1, CopyWrite, GraphicsReadWrite),
                (1, CopyWrite, IndexRead),
            ],
            "{slots} descriptor slots per stage"
        );
        assert_eq!(
            edges(1),
            [
                (0, ComputeReadWrite, ComputeReadWrite),
                (1, GraphicsReadWrite, GraphicsReadWrite),
                (1, IndexRead, GraphicsReadWrite),
                (1, GraphicsReadWrite, IndexRead),
            ],
            "{slots} descriptor slots per stage"
        );
    }
}

#[test]
fn draw_work_caps_each_draw_and_the_batch() {
    // A vertex draw's work, as `GuestDraw::work` computes it.
    let draw_work = |vertices: u32, instances: u32, scissor| {
        let (v, i) = (u64::from(vertices), u64::from(instances));
        draw_work((v * i, v.div_ceil(3) * i), scissor)
    };
    // The logical work profile is independent of the enlarged binding budget.
    let vertex_cap = 2_097_152;
    assert_eq!(
        draw_work(vertex_cap, 1, [0; 2]),
        Ok((u64::from(vertex_cap), 0))
    );
    assert_eq!(draw_work(vertex_cap + 1, 1, [0; 2]), Err(Error::Capacity));

    let instances = (MAX_DRAW_RASTER_WORK / 256) as u32;
    assert_eq!(
        draw_work(3, instances, [16, 16]),
        Ok((3 * u64::from(instances), MAX_DRAW_RASTER_WORK))
    );
    assert_eq!(draw_work(3, instances + 1, [16, 16]), Err(Error::Capacity));
    assert_eq!(draw_work(3, 2, [u32::MAX; 2]), Err(Error::Capacity));

    let mut draw = guest_triangle();
    let op = Operation::GuestDraw { draw: 0 };
    for (vertices, instances, scissor) in [(vertex_cap, 1, [0; 4]), (3, instances, [0, 0, 16, 16])]
    {
        draw.vertices = vertices;
        draw.instances = instances;
        draw.scissor = scissor;
        let guest = Guest {
            draws: vec![draw.clone()],
            ..Guest::default()
        };
        assert_eq!(validate_draw_work(&[op], &guest), Ok(()));
        assert_eq!(validate_draw_work(&[op, op], &guest), Err(Error::Capacity));
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn odd_sized_draw_preserves_exact_coverage() {
    use std::time::{Duration, Instant};

    let (memory, mut binding, _) = fixture(Backend::Model);
    let start = binding.range.start();
    binding.range = ByteRange::new(start, 4).unwrap();
    let mut ran = 0;
    for device in 0..crate::discover().unwrap().len() {
        let Ok(mut scheduler) = Scheduler::new(memory.clone(), device, 1, 4096) else {
            continue;
        };
        let mut draw = guest_triangle();
        // Even a referenced draw must ignore unrelated side-table geometry
        // when the driver allocates its shared images.
        let mut unused = draw.clone();
        unused.scissor = [0, 0, u32::MAX, u32::MAX];
        for culled in [false, true] {
            memory.write_exact(start, &[0xa5; 8]).unwrap();
            draw.cull_front = culled;
            draw.cull_back = culled;
            let token = match scheduler.submit_guest(
                &[binding],
                &[Operation::GuestDraw { draw: 0 }],
                Vec::new(),
                Vec::new(),
                vec![draw.clone(), unused.clone()],
            ) {
                Ok(token) => token,
                Err(Error::Unsupported) if !culled => break,
                Err(error) => panic!("device {device}: {error:?}"),
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while scheduler.status(token).unwrap() != Status::CpuVisible {
                scheduler.poll().unwrap();
                assert!(Instant::now() < deadline, "GPU wait timed out");
                std::thread::yield_now();
            }
            let mut bytes = [0; 8];
            memory.read_exact(start, &mut bytes).unwrap();
            let pixel = if culled { [0xa5; 4] } else { [0; 4] };
            assert_eq!(bytes[..4], pixel, "device {device}, culled {culled}");
            assert_eq!(bytes[4..], [0xa5; 4], "neighbor stays unchanged");
            ran += 1;
        }
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
    assert!(ran > 0, "no supported device rendered the odd target");
}

#[test]
fn published_writes_are_maximal_contiguous_runs() {
    let memory = Memory::with_backend(256, Backend::Model);
    let (a, b) = (memory.allocate(64).unwrap(), memory.allocate(64).unwrap());
    let part = |group, offset, len, backing, at| Part {
        group,
        offset,
        len,
        backing,
        at,
    };
    let bytes = vec![(0..64).collect::<Vec<u8>>(), (100..164).collect()];
    let parts = vec![
        vec![
            // Two tails of overlapping bindings, then an adjacent binding.
            part(0, 0, 8, a, 16),
            part(0, 8, 8, a, 24),
            part(0, 16, 4, a, 32),
            // A gap, then another run.
            part(0, 24, 4, a, 40),
            // Adjacent in staging but not in the backing.
            part(0, 28, 4, a, 48),
            // Adjacent in the backing but not in staging.
            part(0, 40, 4, a, 52),
        ],
        // Adjacent in both, but another group and backing.
        vec![part(1, 44, 4, b, 56)],
    ];
    let runs: Vec<_> = written(&parts, &bytes)
        .iter()
        .map(|w| (w.backing, w.offset, w.bytes.to_vec()))
        .collect();
    assert_eq!(
        runs,
        vec![
            (a, 16, (0..20).collect()),
            (a, 40, (24..28).collect()),
            (a, 48, (28..32).collect()),
            (a, 52, (40..44).collect()),
            (b, 56, (144..148).collect()),
        ]
    );
    assert!(written(&[], &bytes).is_empty());
}
