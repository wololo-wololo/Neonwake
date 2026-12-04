use std::{
    cell::{Cell, RefCell},
    sync::{Arc, Barrier},
};

use nw_loader::container::dynamic::Tls;
use nw_memory::{Backend, MemoryStats};

use super::*;
use crate::tls::{
    TlsCaps, TlsLayout,
    tests::{LAYOUT, tls},
};

pub(in crate::tls) const BACKENDS: [Backend; 2] = [Backend::Model, Backend::Host];
const BASE: GuestVa = GuestVa(0x4000_0000);
const STACK: u64 = LAYOUT_PAGE;
const MODULES: [(u64, u64, u64); 4] = [(5, 13, 8), (0, 0, 1), (24, 40, 32), (3, 3, 1)];
// Offsets: 16, 16, 64, 67; tp alignment 32, so static_bytes = 96.

fn modules() -> Vec<Tls> {
    MODULES
        .iter()
        .map(|&(init, memory, align)| tls(0, init, memory, align))
        .collect()
}
fn templates() -> Vec<Vec<u8>> {
    MODULES
        .iter()
        .enumerate()
        .map(|(m, &(init, _, _))| (0..init as u8).map(|b| 0x10 * (m as u8 + 1) + b).collect())
        .collect()
}
fn plan() -> StaticTlsPlan {
    let m = modules();
    let refs: Vec<&Tls> = m.iter().collect();
    StaticTlsPlan::new(&refs, LAYOUT, TlsCaps::MAX).unwrap()
}
fn config(slots: usize) -> PoolConfig {
    PoolConfig {
        base: BASE,
        slots,
        stack_bytes: STACK,
        guard_bytes: LAYOUT_PAGE,
    }
}
pub(in crate::tls) fn pool(memory: &Memory, slots: usize) -> Result<ThreadPool, Error> {
    let t = templates();
    let refs: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
    ThreadPool::new(memory, plan(), &refs, config(slots)).map_err(|error| {
        assert_eq!(error.pending_regions(), 0);
        error.error()
    })
}
pub(in crate::tls) fn read(memory: &Memory, range: ByteRange) -> Vec<u8> {
    let mut out = vec![0; range.len() as usize];
    memory.read_exact(range.start(), &mut out).unwrap();
    out
}
pub(in crate::tls) fn word(bytes: &[u8], at: u64) -> u64 {
    u64::from_le_bytes(bytes[at as usize..at as usize + 8].try_into().unwrap())
}

/// Checks a block from the descriptors alone, not from the pool's image.
fn assert_exact_block(memory: &Memory, pool: &ThreadPool, block: &ThreadBlock) {
    let p = pool.plan();
    let bytes = read(memory, block.block());
    let base = block.block().start().0;
    let tp = block.tp().0;
    assert_eq!(tp - base, p.static_bytes());
    assert!(tp.is_multiple_of(16), "amd64 TLS_TCB_ALIGN");
    assert!(tp.is_multiple_of(p.alignment()));
    // Variant II offsets recomputed from the descriptors.
    let mut offset = 0;
    let offsets: Vec<u64> = MODULES
        .iter()
        .map(|&(_, size, align)| {
            offset = (offset + size).div_ceil(align) * align;
            offset
        })
        .collect();
    let mut covered = vec![false; bytes.len()];
    let t = templates();
    for (m, template) in t.iter().enumerate() {
        let at = (tp - offsets[m] - base) as usize;
        assert!((base + at as u64).is_multiple_of(MODULES[m].2));
        assert_eq!(&bytes[at..at + template.len()], template.as_slice());
        covered[at..at + template.len()].fill(true);
    }
    let tcb = p.static_bytes();
    assert_eq!(word(&bytes, tcb), tp, "self-pointer");
    let dtv = word(&bytes, tcb + 8) - base;
    assert_eq!(Some(dtv), p.dtv_offset());
    assert!(dtv.is_multiple_of(8));
    // FreeBSD rtld amd64 DTV: generation, highest index, then module m at m + 1.
    assert_eq!(word(&bytes, dtv), p.generation());
    assert_eq!(word(&bytes, dtv + 8), MODULES.len() as u64);
    for at in [tcb, tcb + 8, dtv, dtv + 8] {
        covered[at as usize..at as usize + 8].fill(true);
    }
    for (m, offset) in offsets.iter().enumerate() {
        let index = m as u64 + 1;
        assert_eq!(u64::from(p.module_id(m).unwrap().index()), index);
        let at = dtv + 8 * (index + 1);
        assert_eq!(word(&bytes, at), tp - offset);
        covered[at as usize..at as usize + 8].fill(true);
    }
    assert_eq!(bytes.len() as u64, dtv + 8 * (MODULES.len() as u64 + 2));
    // Zero tails, padding and the rest of the TCB.
    for (i, byte) in bytes.iter().enumerate() {
        if !covered[i] {
            assert_eq!(*byte, 0, "byte {i} not zero");
        }
    }
}

#[test]
fn started_blocks_hold_exact_templates_zero_tails_and_tp_words() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 3).unwrap();
        assert_eq!(pool.plan().static_bytes(), 96);
        let blocks: Vec<_> = (0..3).map(|_| pool.start().unwrap()).collect();
        for block in &blocks {
            assert_exact_block(&memory, &pool, block);
        }
        assert_ne!(blocks[0].tp(), blocks[1].tp());
        for block in blocks {
            pool.exit(block).unwrap();
        }
        pool.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn threads_are_isolated_from_2_to_64() {
    for backend in BACKENDS {
        for count in [2, 3, 17, 64] {
            let memory = Memory::with_backend(64 << 20, backend);
            let mut pool = pool(&memory, count).unwrap();
            let blocks: Vec<_> = (0..count).map(|_| pool.start().unwrap()).collect();
            let barrier = Arc::new(Barrier::new(count));
            std::thread::scope(|scope| {
                for (i, block) in blocks.iter().enumerate() {
                    let memory = memory.clone();
                    let barrier = barrier.clone();
                    let tls =
                        ByteRange::new(block.block().start(), pool.plan().static_bytes()).unwrap();
                    let stack = block.stack();
                    scope.spawn(move || {
                        let mark = i as u8 + 1;
                        barrier.wait();
                        for _ in 0..4 {
                            memory
                                .write_exact(tls.start(), &vec![mark; tls.len() as usize])
                                .unwrap();
                            memory
                                .write_exact(stack.start(), &vec![mark; stack.len() as usize])
                                .unwrap();
                            assert!(read(&memory, tls).iter().all(|&b| b == mark));
                        }
                    });
                }
            });
            for (i, block) in blocks.iter().enumerate() {
                let mark = i as u8 + 1;
                let tls =
                    ByteRange::new(block.block().start(), pool.plan().static_bytes()).unwrap();
                assert!(read(&memory, tls).iter().all(|&b| b == mark));
                assert!(read(&memory, block.stack()).iter().all(|&b| b == mark));
                // The TCB above tp was not touched by any thread.
                let tcb = ByteRange::new(block.tp(), 8).unwrap();
                assert_eq!(word(&read(&memory, tcb), 0), block.tp().0);
            }
            for block in blocks {
                pool.exit(block).unwrap();
            }
            pool.close().unwrap();
            assert_eq!(memory.stats().unwrap(), MemoryStats::default());
        }
    }
}

#[test]
fn guard_gaps_around_every_stack_are_unmapped() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 4).unwrap();
        let blocks: Vec<_> = (0..4).map(|_| pool.start().unwrap()).collect();
        for block in &blocks {
            let stack = block.stack();
            let below = GuestVa(stack.start().0 - LAYOUT_PAGE);
            let above = GuestVa(stack.start().0 + stack.len());
            for gap in [below, above] {
                let range = ByteRange::new(gap, LAYOUT_PAGE).unwrap();
                assert_eq!(memory.resolve(range), Err(MemoryError::OutOfBounds));
                for at in [gap.0, gap.0 + LAYOUT_PAGE / 2, gap.0 + LAYOUT_PAGE - 1] {
                    assert_eq!(
                        memory.write_exact(GuestVa(at), &[1]),
                        Err(MemoryError::OutOfBounds)
                    );
                    assert_eq!(
                        memory.read_exact(GuestVa(at), &mut [0]),
                        Err(MemoryError::OutOfBounds)
                    );
                }
            }
            // Accesses that run off either end of the stack fail without writing.
            assert_eq!(
                memory.write_exact(GuestVa(above.0 - 4), &[7; 8]),
                Err(MemoryError::OutOfBounds)
            );
            assert_eq!(
                memory.write_exact(GuestVa(stack.start().0 - 4), &[7; 8]),
                Err(MemoryError::OutOfBounds)
            );
            assert!(read(&memory, stack).iter().all(|&b| b == 0));
        }
        for block in blocks {
            pool.exit(block).unwrap();
        }
        pool.close().unwrap();
    }
}

#[test]
fn foreign_mapping_in_a_guard_gap_rejects_and_rolls_back() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let foreign = memory.allocate(16).unwrap();
        // Inside slot 1's lower guard gap.
        let stride = {
            let mut probe = pool(&memory, 2).unwrap();
            let a = probe.start().unwrap();
            let b = probe.start().unwrap();
            let stride = b.stack().start().0 - a.stack().start().0;
            probe.exit(a).unwrap();
            probe.exit(b).unwrap();
            probe.close().unwrap();
            stride
        };
        let gap = GuestVa(BASE.0 + stride + 8);
        let mapping = memory
            .map(
                ByteRange::new(gap, 16).unwrap(),
                foreign,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let baseline = memory.stats().unwrap();
        assert!(matches!(
            pool(&memory, 2),
            Err(Error::Memory(MemoryError::Overlap))
        ));
        assert_eq!(memory.stats().unwrap(), baseline);
        memory.unmap(mapping).unwrap();
        // A mapping that collides with a stack fails in map itself.
        let stack = ByteRange::new(GuestVa(BASE.0 + LAYOUT_PAGE), 16).unwrap();
        let mapping = memory
            .map(stack, foreign, 0, Protection::ReadWrite)
            .unwrap();
        let baseline = memory.stats().unwrap();
        assert!(matches!(
            pool(&memory, 2),
            Err(Error::Memory(MemoryError::Overlap))
        ));
        assert_eq!(memory.stats().unwrap(), baseline);
        memory.unmap(mapping).unwrap();
        memory.free(foreign).unwrap();
        let mut ok = pool(&memory, 2).unwrap();
        ok.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn slot_and_budget_exhaustion_start_no_thread() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 2).unwrap();
        let a = pool.start().unwrap();
        let b = pool.start().unwrap();
        assert_eq!(pool.start().err(), Some(Error::Exhausted));
        assert_eq!(pool.running(), 2);
        let freed = a.tp();
        pool.exit(a).unwrap();
        let c = pool.start().unwrap();
        assert_eq!(c.tp(), freed);
        pool.exit(b).unwrap();
        pool.exit(c).unwrap();
        pool.close().unwrap();

        // The memory budget runs out part way through creation.
        let per_slot = STACK + thread_bytes(&plan()).unwrap().1;
        let small = Memory::with_backend((3 * per_slot) as usize, backend);
        assert!(matches!(
            self::pool(&small, 4),
            Err(Error::Memory(MemoryError::Capacity))
        ));
        assert_eq!(small.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn invalid_configs_and_templates_reject_before_allocation() {
    let memory = Memory::with_backend(16 << 20, Backend::Model);
    let t = templates();
    let refs: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
    for bad in [
        PoolConfig {
            slots: 0,
            ..config(1)
        },
        PoolConfig {
            slots: MAX_THREAD_SLOTS + 1,
            ..config(1)
        },
        PoolConfig {
            stack_bytes: 0,
            ..config(1)
        },
        PoolConfig {
            stack_bytes: MAX_STACK_BYTES + LAYOUT_PAGE,
            ..config(1)
        },
        PoolConfig {
            stack_bytes: STACK + 8,
            ..config(1)
        },
        PoolConfig {
            guard_bytes: 0,
            ..config(1)
        },
        PoolConfig {
            guard_bytes: 4096,
            ..config(1)
        },
        PoolConfig {
            base: GuestVa(BASE.0 + 4096),
            ..config(1)
        },
    ] {
        assert_eq!(
            ThreadPool::new(&memory, plan(), &refs, bad)
                .err()
                .map(|error| error.error()),
            Some(Error::Config),
            "{bad:?}"
        );
    }
    let end = PoolConfig {
        base: GuestVa(u64::MAX - LAYOUT_PAGE * 4 + 1),
        ..config(1)
    };
    assert_eq!(
        ThreadPool::new(&memory, plan(), &refs, end)
            .err()
            .map(|error| error.error()),
        Some(Error::Overflow)
    );
    // Missing, extra and wrongly sized templates never substitute zeroes.
    let short: Vec<&[u8]> = refs[..3].to_vec();
    let mut wrong = refs.clone();
    wrong[2] = &refs[2][..23];
    let mut extra = refs.clone();
    extra.push(&[]);
    for templates in [short, wrong, extra] {
        assert_eq!(
            ThreadPool::new(&memory, plan(), &templates, config(1))
                .err()
                .map(|error| error.error()),
            Some(Error::Template)
        );
    }
    assert_eq!(memory.stats().unwrap(), MemoryStats::default());
}

/// Fails operation number `fail_at` (and every later one if `sticky`).
pub(in crate::tls) struct Faulty<'a> {
    memory: &'a Memory,
    fail_at: usize,
    sticky: bool,
    calls: Cell<usize>,
    writes: Cell<usize>,
    written: Cell<usize>,
}
impl<'a> Faulty<'a> {
    pub(in crate::tls) fn new(memory: &'a Memory, fail_at: usize, sticky: bool) -> Self {
        Self {
            memory,
            fail_at,
            sticky,
            calls: Cell::new(0),
            writes: Cell::new(0),
            written: Cell::new(0),
        }
    }
    fn step(&self) -> Result<(), MemoryError> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        if n == self.fail_at || (self.sticky && n > self.fail_at) {
            Err(MemoryError::Host(-7))
        } else {
            Ok(())
        }
    }
}
impl Port for Faulty<'_> {
    fn allocate(&self, size: usize) -> Result<BackingId, MemoryError> {
        self.step()?;
        Port::allocate(self.memory, size)
    }
    fn map(&self, range: ByteRange, backing: BackingId) -> Result<Mapping, MemoryError> {
        self.step()?;
        Port::map(self.memory, range, backing)
    }
    fn write(&self, address: GuestVa, bytes: &[u8]) -> Result<(), MemoryError> {
        self.step()?;
        self.writes.set(self.writes.get() + 1);
        self.written.set(self.written.get() + bytes.len());
        Port::write(self.memory, address, bytes)
    }
    fn unmap(&self, mapping: Mapping) -> Result<(), MemoryError> {
        self.step()?;
        Port::unmap(self.memory, mapping)
    }
    fn free(&self, backing: BackingId) -> Result<(), MemoryError> {
        self.step()?;
        Port::free(self.memory, backing)
    }
}
fn pool_with(port: &Faulty, slots: usize) -> Result<ThreadPool, PoolCreateError> {
    let t = templates();
    let refs: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
    ThreadPool::new_with(port, port.memory, plan(), &refs, config(slots))
}

#[test]
fn every_injected_creation_failure_rolls_back_to_baseline() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let slots = 3;
        // 2 allocate + 2 map per slot.
        let steps = 4 * slots;
        for fail_at in 0..steps {
            let port = Faulty::new(&memory, fail_at, false);
            assert_eq!(
                pool_with(&port, slots).err().map(|error| error.error()),
                Some(Error::Memory(MemoryError::Host(-7))),
                "{fail_at}"
            );
            assert_eq!(memory.stats().unwrap(), MemoryStats::default(), "{fail_at}");
        }
        let port = Faulty::new(&memory, steps, false);
        let mut pool = pool_with(&port, slots).unwrap();
        assert_eq!(port.calls.get(), steps);
        pool.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());

        // When cleanup fails too, both errors and the remaining resources are
        // retained. Retry through the real memory after the injected failures.
        let leaky = Memory::with_backend(16 << 20, backend);
        let port = Faulty::new(&leaky, 5, true);
        let mut failure = pool_with(&port, slots).err().unwrap();
        assert_eq!(
            failure.error(),
            Error::Rollback {
                cause: MemoryError::Host(-7),
                cleanup: MemoryError::Host(-7),
            }
        );
        assert!(failure.pending_regions() > 0);
        assert_ne!(leaky.stats().unwrap(), MemoryStats::default());
        failure.retry_cleanup().unwrap();
        assert_eq!(failure.pending_regions(), 0);
        assert_eq!(leaky.stats().unwrap(), MemoryStats::default());
    }
}

/// A real snapshot or read lease acquired after the first mapping makes
/// rollback temporarily impossible. The error must keep that ownership.
#[test]
fn blocked_creation_cleanup_keeps_handles_until_retry_succeeds() {
    struct Interposed<'a> {
        memory: &'a Memory,
        use_lease: bool,
        mapped: Cell<bool>,
        snapshot: RefCell<Option<nw_memory::MappingSnapshot>>,
        lease: RefCell<Option<nw_memory::CpuLease>>,
    }
    impl Port for Interposed<'_> {
        fn allocate(&self, n: usize) -> Result<BackingId, MemoryError> {
            if self.use_lease && self.mapped.get() {
                return Err(MemoryError::Busy);
            }
            Port::allocate(self.memory, n)
        }
        fn map(&self, range: ByteRange, backing: BackingId) -> Result<Mapping, MemoryError> {
            let map = Port::map(self.memory, range, backing)?;
            self.mapped.set(true);
            if self.use_lease {
                self.lease.replace(Some(self.memory.try_lease_read(map)?));
            } else {
                self.snapshot
                    .replace(Some(self.memory.snapshot_mappings(128)?));
            }
            Ok(map)
        }
        fn write(&self, address: GuestVa, bytes: &[u8]) -> Result<(), MemoryError> {
            Port::write(self.memory, address, bytes)
        }
        fn unmap(&self, map: Mapping) -> Result<(), MemoryError> {
            Port::unmap(self.memory, map)
        }
        fn free(&self, backing: BackingId) -> Result<(), MemoryError> {
            Port::free(self.memory, backing)
        }
    }
    for backend in BACKENDS {
        for use_lease in [false, true] {
            let memory = Memory::with_backend(1 << 20, backend);
            let port = Interposed {
                memory: &memory,
                use_lease,
                mapped: Cell::new(false),
                snapshot: RefCell::new(None),
                lease: RefCell::new(None),
            };
            let t = templates();
            let refs: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
            let mut error = ThreadPool::new_with(&port, &memory, plan(), &refs, config(1))
                .err()
                .unwrap();
            assert_eq!(
                error.error(),
                Error::Rollback {
                    cause: MemoryError::Busy,
                    cleanup: MemoryError::Busy
                }
            );
            assert_eq!(error.pending_regions(), 1);
            let blocked = memory.stats().unwrap();
            assert_eq!((blocked.mappings, blocked.backings), (1, 1));
            assert_eq!(error.retry_cleanup(), Err(Error::Memory(MemoryError::Busy)));
            assert_eq!(error.pending_regions(), 1);
            assert_eq!(memory.stats().unwrap(), blocked);
            drop(port.snapshot.take());
            drop(port.lease.take());
            error.retry_cleanup().unwrap();
            error.retry_cleanup().unwrap();
            assert_eq!(error.pending_regions(), 0);
            assert_eq!(memory.stats().unwrap(), MemoryStats::default());
            let mut retry = ThreadPool::new(&memory, plan(), &refs, config(1)).unwrap();
            retry.close().unwrap();
            assert_eq!(memory.stats().unwrap(), MemoryStats::default());
        }
    }
}

#[test]
fn creation_cleanup_retries_free_without_repeating_a_successful_unmap() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(1 << 20, backend);
        let mut regions = Vec::new();
        add_region(&memory, &mut regions, BASE.0, STACK).unwrap();
        let port = Faulty::new(&memory, 1, false); // unmap succeeds, free fails
        assert_eq!(
            release_regions(&port, &mut regions),
            Err(MemoryError::Host(-7))
        );
        assert_eq!(regions.len(), 1);
        assert!(regions[0].mapping.is_none());
        let mut error = PoolCreateError {
            error: Error::Rollback {
                cause: MemoryError::Busy,
                cleanup: MemoryError::Host(-7),
            },
            cleanup: Some(Cleanup {
                memory: memory.clone(),
                regions,
            }),
        };
        let before = memory.stats().unwrap();
        assert_eq!((before.mappings, before.backings), (0, 1));
        error.retry_cleanup().unwrap();
        assert_eq!(error.pending_regions(), 0);
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn retained_cleanup_calls_scale_with_remaining_regions() {
    for slots in [1, 8, 64] {
        let memory = Memory::with_backend(16 << 20, Backend::Model);
        // Fail the last map and all cleanup calls: every allocated region is
        // retained, with exactly one backing that was never mapped.
        let failed = Faulty::new(&memory, 4 * slots - 1, true);
        let mut error = pool_with(&failed, slots).err().unwrap();
        assert_eq!(error.pending_regions(), 2 * slots);
        let retry = Faulty::new(&memory, usize::MAX, false);
        error.retry_cleanup_with(&retry).unwrap();
        assert_eq!(retry.calls.get(), 4 * slots - 1);
        assert_eq!(error.pending_regions(), 0);
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
        error.retry_cleanup_with(&retry).unwrap();
        assert_eq!(retry.calls.get(), 4 * slots - 1);
    }
}

#[test]
fn injected_write_failure_publishes_nothing_and_close_failures_retry() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 2).unwrap();
        let port = Faulty::new(&memory, 0, false);
        assert_eq!(
            pool.start_with(&port).err(),
            Some(Error::Memory(MemoryError::Host(-7)))
        );
        assert_eq!(pool.running(), 0);
        let block = pool.start().unwrap();
        assert_exact_block(&memory, &pool, &block);
        assert_eq!(pool.close(), Err(Error::Busy));
        pool.exit(block).unwrap();

        // The third release step fails; the next close finishes the rest.
        let port = Faulty::new(&memory, 2, false);
        assert_eq!(
            pool.close_with(&port),
            Err(Error::Memory(MemoryError::Host(-7)))
        );
        assert_eq!(pool.start().err(), Some(Error::Exhausted));
        assert_ne!(memory.stats().unwrap(), MemoryStats::default());
        pool.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn reused_block_is_fully_rewritten_and_stale_blocks_reject() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 1).unwrap();
        let first = pool.start().unwrap();
        let range = first.block();
        memory
            .write_exact(range.start(), &vec![0xaa; range.len() as usize])
            .unwrap();
        pool.exit(first).unwrap();
        let second = pool.start().unwrap();
        assert_eq!(second.block(), range);
        assert_exact_block(&memory, &pool, &second);

        let mut other = self::pool(&Memory::with_backend(16 << 20, backend), 1).unwrap();
        let foreign = other.start().unwrap();
        // Same slot index in both pools, different start tokens.
        assert_eq!(pool.exit(foreign), Err(Error::StaleThread));
        pool.exit(second).unwrap();
        pool.close().unwrap();
    }
}

#[test]
fn tls_layout_parameter_moves_words_without_changing_the_pool() {
    let memory = Memory::with_backend(16 << 20, Backend::Model);
    let layout = TlsLayout {
        tcb_bytes: 32,
        tcb_align: 64,
        self_pointer: Some(24),
        dtv_pointer: None,
    };
    let m = modules();
    let refs: Vec<&Tls> = m.iter().collect();
    let plan = StaticTlsPlan::new(&refs, layout, TlsCaps::MAX).unwrap();
    let t = templates();
    let t: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
    let mut pool = ThreadPool::new(&memory, plan, &t, config(1)).unwrap();
    let block = pool.start().unwrap();
    assert!(block.tp().0.is_multiple_of(64));
    let tcb = read(&memory, ByteRange::new(block.tp(), 32).unwrap());
    assert_eq!(word(&tcb, 24), block.tp().0);
    assert!(tcb[..24].iter().all(|&b| b == 0));
    assert_eq!(block.block().len(), pool.plan().static_bytes() + 32);
    pool.exit(block).unwrap();
    pool.close().unwrap();
}

/// Counts, not timings: backings, mappings and bytes for 1, 8 and 64 threads
/// with 1, 16 and 256 modules.
#[test]
fn costs_scale_linearly_in_threads_and_template_bytes() {
    for backend in BACKENDS {
        for modules in [1usize, 16, 256] {
            let descriptor = tls(0, 48, 64, 16);
            let refs = vec![&descriptor; modules];
            let template = [0x5a; 48];
            let templates = vec![&template[..]; modules];
            for threads in [1usize, 8, 64] {
                let memory = Memory::with_backend(64 << 20, backend);
                let plan = StaticTlsPlan::new(&refs, LAYOUT, TlsCaps::MAX).unwrap();
                assert_eq!(
                    plan.block_bytes(),
                    64 * modules as u64 + 64 + 8 * (modules as u64 + 2)
                );
                // The block plus the 8-byte errno word (already 8-aligned).
                let block = thread_bytes(&plan).unwrap().1;
                assert_eq!(
                    block,
                    (plan.block_bytes() + ERRNO_BYTES).next_multiple_of(LAYOUT_PAGE)
                );
                let port = Faulty::new(&memory, usize::MAX, false);
                let mut pool =
                    ThreadPool::new_with(&port, &memory, plan, &templates, config(threads))
                        .unwrap();
                assert_eq!(port.calls.get(), 4 * threads);
                let stats = memory.stats().unwrap();
                assert_eq!(stats.backings, 2 * threads);
                assert_eq!(stats.mappings, 2 * threads);
                assert_eq!(stats.logical_bytes as u64, threads as u64 * (STACK + block));
                let started: Vec<_> = (0..threads)
                    .map(|_| pool.start_with(&port).unwrap())
                    .collect();
                assert_eq!(port.writes.get(), threads);
                assert_eq!(port.written.get() as u64, threads as u64 * block);
                if backend == Backend::Host {
                    eprintln!(
                        "tls-cost modules={modules} threads={threads} block={block} \
                         backings={} mappings={} logical={} rounded={} mapped={} \
                         start_writes={} start_bytes={}",
                        stats.backings,
                        stats.mappings,
                        stats.logical_bytes,
                        stats.rounded_backing_bytes,
                        stats.mapped_view_bytes,
                        port.writes.get(),
                        port.written.get(),
                    );
                }
                for block in started {
                    pool.exit(block).unwrap();
                }
                pool.close().unwrap();
                assert_eq!(memory.stats().unwrap(), MemoryStats::default());
            }
        }
    }
}

/// The end of the window `[BASE, BASE + slots * stride)` for a pool of `slots`.
fn window_end(slots: usize) -> u64 {
    let p = plan();
    let unit = LAYOUT_PAGE.max(p.alignment());
    let block_offset = (2 * LAYOUT_PAGE + STACK).div_ceil(unit) * unit;
    let stride = (block_offset + thread_bytes(&p).unwrap().1).div_ceil(unit) * unit;
    BASE.0 + slots as u64 * stride
}

#[test]
fn window_edges_admit_neighbours_and_reject_one_byte_overlaps() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let foreign = memory.allocate(32).unwrap();
        let end = window_end(2);
        let map = |start: u64| {
            memory
                .map(
                    ByteRange::new(GuestVa(start), 16).unwrap(),
                    foreign,
                    0,
                    Protection::ReadWrite,
                )
                .unwrap()
        };
        // Ending exactly at base and starting exactly at the end: accepted.
        let below = map(BASE.0 - 16);
        let above = map(end);
        let mut ok = pool(&memory, 2).unwrap();
        ok.close().unwrap();
        memory.unmap(below).unwrap();
        memory.unmap(above).unwrap();
        // One byte into slot 0's lower guard, or into the slack after the last
        // block: rejected, with nothing left behind.
        for start in [BASE.0 - 15, end - 1] {
            let mapping = map(start);
            let baseline = memory.stats().unwrap();
            assert!(
                matches!(pool(&memory, 2), Err(Error::Memory(MemoryError::Overlap))),
                "{start:#x}"
            );
            assert_eq!(memory.stats().unwrap(), baseline);
            memory.unmap(mapping).unwrap();
        }
        memory.free(foreign).unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn window_over_the_fixture_tls_range_is_rejected() {
    let memory = Memory::with_backend(16 << 20, Backend::Model);
    let t = templates();
    let refs: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
    let span = window_end(1) - BASE.0;
    let at = |base: u64| PoolConfig {
        base: GuestVa(base),
        ..config(1)
    };
    for base in [
        0x6000_0000 - span + LAYOUT_PAGE,
        0x6000_0000,
        crate::SERVICE.0 - LAYOUT_PAGE * 4,
    ] {
        assert_eq!(
            ThreadPool::new(&memory, plan(), &refs, at(base))
                .err()
                .map(|error| error.error()),
            Some(Error::Config),
            "{base:#x}"
        );
    }
    for base in [0x6000_0000 - span, crate::SERVICE.0] {
        let mut ok = ThreadPool::new(&memory, plan(), &refs, at(base)).unwrap();
        ok.close().unwrap();
    }
    assert_eq!(memory.stats().unwrap(), MemoryStats::default());
}

#[test]
fn concurrent_snapshot_fails_creation_busy_and_retry_succeeds() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let table = memory.snapshot_mappings(16).unwrap();
        assert!(matches!(
            pool(&memory, 2),
            Err(Error::Memory(MemoryError::Busy))
        ));
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
        drop(table);
        let mut ok = pool(&memory, 2).unwrap();
        ok.close().unwrap();
    }
}

#[test]
fn drop_closes_an_idle_pool_and_leaves_a_busy_one_to_shutdown() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut idle = pool(&memory, 3).unwrap();
        let block = idle.start().unwrap();
        idle.exit(block).unwrap();
        drop(idle);
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());

        let mut busy = pool(&memory, 3).unwrap();
        let running = busy.start().unwrap();
        let held = memory.stats().unwrap();
        drop(busy);
        // A running thread may still use its block: nothing is released.
        assert_eq!(memory.stats().unwrap(), held);
        assert_eq!(held.mappings, 6);
        let _ = running;
        memory.shutdown().unwrap();
        assert_eq!(memory.stats().unwrap().backings, 0);
    }
}

/// Entry frames start at the stack end without rounding (tls::entry relies on
/// it): every stack ends on a layout page, so on 16 bytes.
#[test]
fn every_stack_ends_on_a_layout_page() {
    let memory = Memory::with_backend(64 << 20, Backend::Model);
    for (stack_bytes, guard_bytes) in [(STACK, LAYOUT_PAGE), (3 * STACK, 2 * LAYOUT_PAGE)] {
        let t = templates();
        let refs: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
        let config = PoolConfig {
            stack_bytes,
            guard_bytes,
            ..config(5)
        };
        let mut pool = ThreadPool::new(&memory, plan(), &refs, config).unwrap();
        let blocks: Vec<_> = (0..5).map(|_| pool.start().unwrap()).collect();
        for block in blocks {
            let end = block.stack().start().0 + block.stack().len();
            assert!(end.is_multiple_of(LAYOUT_PAGE));
            assert!(end.is_multiple_of(16));
            pool.exit(block).unwrap();
        }
        pool.close().unwrap();
    }
}

/// The first-profile FreeBSD amd64 layout through the pool: self word at tp,
/// DTV address at tp + 8, a zero thread word at tp + 16 and no other word.
#[test]
fn freebsd_amd64_layout_writes_only_self_and_dtv_words() {
    let memory = Memory::with_backend(16 << 20, Backend::Model);
    let m = modules();
    let refs: Vec<&Tls> = m.iter().collect();
    let plan = StaticTlsPlan::new(&refs, TlsLayout::FREEBSD_AMD64, TlsCaps::MAX).unwrap();
    let dtv = plan.dtv_offset().unwrap();
    let t = templates();
    let t: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
    let mut pool = ThreadPool::new(&memory, plan, &t, config(1)).unwrap();
    let block = pool.start().unwrap();
    let tp = block.tp().0;
    let tcb = read(&memory, ByteRange::new(block.tp(), 24).unwrap());
    assert_eq!(word(&tcb, 0), tp);
    assert_eq!(word(&tcb, 8), block.block().start().0 + dtv);
    assert_eq!(word(&tcb, 16), 0, "tcb_thread is the guest's");
    assert_eq!(dtv, tp - block.block().start().0 + 24);
    pool.exit(block).unwrap();
    pool.close().unwrap();
}

#[test]
fn every_thread_has_its_own_errno_word_zeroed_at_each_start() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let plan = plan();
        let (offset, bytes) = thread_bytes(&plan).unwrap();
        // Right after the block, 8-aligned, never inside the TLS block.
        assert_eq!(offset, plan.block_bytes().next_multiple_of(8));
        assert_eq!(bytes, (offset + ERRNO_BYTES).next_multiple_of(LAYOUT_PAGE));
        let mut pool = pool(&memory, 3).unwrap();
        let threads: Vec<_> = (0..3).map(|_| pool.start().unwrap()).collect();
        let mut seen = Vec::new();
        for thread in &threads {
            let errno = thread.errno().0;
            let block = thread.block();
            assert_eq!(errno, block.start().0 + offset);
            assert!(errno >= block.start().0 + block.len());
            assert!(!seen.contains(&errno));
            seen.push(errno);
            let word = read(&memory, ByteRange::new(thread.errno(), 8).unwrap());
            assert_eq!(word, [0; 8]);
            // The guest's own errno write stays in this thread's word.
            memory.write_exact(thread.errno(), &[0x5a; 8]).unwrap();
        }
        for thread in &threads {
            let word = read(&memory, ByteRange::new(thread.errno(), 8).unwrap());
            assert_eq!(word, [0x5a; 8]);
        }
        // A reused slot starts with a zero errno word again.
        let errno = threads[1].errno();
        let mut threads = threads.into_iter();
        let (a, b, c) = (
            threads.next().unwrap(),
            threads.next().unwrap(),
            threads.next().unwrap(),
        );
        pool.exit(b).unwrap();
        let again = pool.start().unwrap();
        assert_eq!(again.errno(), errno);
        let word = read(&memory, ByteRange::new(errno, 8).unwrap());
        assert_eq!(word, [0; 8]);
        for thread in [a, again, c] {
            pool.exit(thread).unwrap();
        }
        pool.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn page_padding_is_charged_zeroed_and_reinitialized_on_slot_reuse() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(1 << 20, backend);
        let mut pool = pool(&memory, 1).unwrap();
        let t = pool.start().unwrap();
        let logical_end = t.errno().0 + ERRNO_BYTES;
        let end = logical_end.next_multiple_of(LAYOUT_PAGE);
        assert!(end > logical_end);
        let pad = ByteRange::new(GuestVa(logical_end), end - logical_end).unwrap();
        assert_eq!(read(&memory, pad), vec![0; pad.len() as usize]);
        memory
            .write_exact(pad.start(), &vec![0xa5; pad.len() as usize])
            .unwrap();
        pool.exit(t).unwrap();
        let t = pool.start().unwrap();
        assert_eq!(read(&memory, pad), vec![0; pad.len() as usize]);
        assert_eq!(
            memory.stats().unwrap().logical_bytes as u64,
            STACK + LAYOUT_PAGE
        );
        assert!(memory.read_exact(GuestVa(end), &mut [0]).is_err());
        pool.exit(t).unwrap();
        pool.close().unwrap();
    }
}

#[test]
fn static_address_checks_live_owner_generation_and_module_extent() {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let mut p = pool(&memory, 2).unwrap();
    let first = p.start().unwrap();
    let second = p.start().unwrap();
    let identity = p.identity(&first).unwrap();
    let other = p.identity(&second).unwrap();
    // Independently computed from the four descriptors above.
    for (module, distance, size) in [(1, 16, 13), (3, 64, 40), (4, 67, 3)] {
        for offset in [0, size - 1] {
            assert_eq!(
                p.static_address(&identity, module, offset),
                Ok(GuestVa(first.tp().0 - distance + offset))
            );
            assert_eq!(
                p.static_address(&other, module, offset),
                Ok(GuestVa(second.tp().0 - distance + offset))
            );
        }
        for offset in [size, size + 1, u64::MAX] {
            assert_eq!(
                p.static_address(&identity, module, offset),
                Err(Error::AddressRange)
            );
        }
    }
    assert_eq!(p.static_address(&identity, 2, 0), Err(Error::AddressRange));
    for module in [0, 5, u64::MAX] {
        assert_eq!(
            p.static_address(&identity, module, 0),
            Err(Error::StaleModule)
        );
    }
    let wrong = ThreadIdentity {
        generation: identity.generation + 1,
        slot: identity.slot,
        token: identity.token,
    };
    assert_eq!(p.static_address(&wrong, 1, 0), Err(Error::StaleModule));
    // Guest DTV corruption cannot redirect this explicitly static profile.
    memory
        .write_exact(GuestVa(first.tp().0 + 8), &u64::MAX.to_le_bytes())
        .unwrap();
    assert_eq!(
        p.static_address(&identity, 1, 0),
        Ok(GuestVa(first.tp().0 - 16))
    );
    p.exit(first).unwrap();
    assert_eq!(p.static_address(&identity, 1, 0), Err(Error::StaleThread));
    let reused = p.start().unwrap();
    assert_eq!(reused.tp(), GuestVa(p.slots[identity.slot].tp.0));
    assert_eq!(p.static_address(&identity, 1, 0), Err(Error::StaleThread));
    let other_memory = Memory::with_backend(1 << 20, Backend::Model);
    let mut other_pool = pool(&other_memory, 2).unwrap();
    let foreign = other_pool.start().unwrap();
    let foreign_identity = other_pool.identity(&foreign).unwrap();
    assert_eq!(
        p.static_address(&foreign_identity, 1, 0),
        Err(Error::StaleThread)
    );
    p.exit(reused).unwrap();
    p.exit(second).unwrap();
    other_pool.exit(foreign).unwrap();
}

#[test]
fn static_address_module_growth_never_allocates_or_changes_canonical_bytes() {
    for count in [1, 8, 64] {
        let descriptors: Vec<_> = (0..count).map(|_| tls(0, 8, 8, 16)).collect();
        let templates: Vec<Vec<u8>> = (0..count)
            .map(|i| (100 + i as u64).to_le_bytes().to_vec())
            .collect();
        let plan = StaticTlsPlan::new(
            &descriptors.iter().collect::<Vec<_>>(),
            LAYOUT,
            TlsCaps::MAX,
        )
        .unwrap();
        let memory = Memory::with_backend(1 << 20, Backend::Model);
        let mut p = ThreadPool::new(
            &memory,
            plan,
            &templates.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            config(1),
        )
        .unwrap();
        let block = p.start().unwrap();
        let identity = p.identity(&block).unwrap();
        let before = memory.stats().unwrap();
        let bytes = read(&memory, block.block());
        for module in 1..=count as u64 {
            let address = p.static_address(&identity, module, 0).unwrap();
            // Every 8-byte module aligned to16 consumes exactly16 bytes.
            assert_eq!(address.0, block.tp().0 - module * 16);
            let mut word = [0; 8];
            memory.read_exact(address, &mut word).unwrap();
            assert_eq!(u64::from_le_bytes(word), 99 + module);
        }
        assert_eq!(read(&memory, block.block()), bytes);
        assert_eq!(memory.stats().unwrap(), before);
        p.exit(block).unwrap();
    }
}

/// `live` replaced the inline liveness checks of `is_running` and
/// `static_address`; both old forms are oracles over running, exited, reused,
/// out-of-range and wrong-token identities.
#[test]
fn live_matches_both_replaced_inline_checks() {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let mut p = pool(&memory, 2).unwrap();
    let check = |p: &ThreadPool| {
        let tokens: Vec<u64> = p.slots.iter().map(|s| s.token).collect();
        for slot in 0..p.slots.len() + 2 {
            let base = tokens.get(slot).copied().unwrap_or(0);
            for token in [
                base,
                base.wrapping_add(1),
                base.wrapping_sub(1),
                0,
                u64::MAX,
            ] {
                let running = p
                    .slots
                    .get(slot)
                    .is_some_and(|s| p.busy & (1 << slot) != 0 && s.token == token);
                let resolver = p
                    .slots
                    .get(slot)
                    .ok_or(())
                    .and_then(|s| {
                        if p.busy & (1 << slot) == 0 || s.token != token {
                            Err(())
                        } else {
                            Ok(s.tp)
                        }
                    })
                    .ok();
                let live = p.live(slot, token);
                assert_eq!(live.is_some(), running, "slot {slot} token {token}");
                assert_eq!(live.map(|s| s.tp), resolver, "slot {slot} token {token}");
            }
        }
    };
    check(&p);
    let first = p.start().unwrap();
    let second = p.start().unwrap();
    check(&p);
    p.exit(first).unwrap();
    check(&p);
    let reused = p.start().unwrap();
    check(&p);
    p.exit(second).unwrap();
    p.exit(reused).unwrap();
    check(&p);
}

/// The TCB guard against a brute-force oracle over every slot: an access is
/// refused iff it overlaps some slot's `[tp, tp + extent)`, except an 8-byte
/// read of that tp when the self word is at 0. The extent is written from the
/// layout, not read from the plan: FreeBSD's 24-byte TCB is followed directly
/// (8-aligned) by K + 2 DTV words; a layout without a DTV guards its TCB.
#[test]
fn tcb_guard_refuses_every_unproven_control_word_of_every_slot() {
    let memory = Memory::with_backend(16 << 20, Backend::Model);
    let k = MODULES.len() as u64;
    let self_at_8 = TlsLayout {
        tcb_bytes: 32,
        tcb_align: 64,
        self_pointer: Some(8),
        dtv_pointer: None,
    };
    for (layout, extent, self_word) in [
        (TlsLayout::FREEBSD_AMD64, 24 + 8 * (k + 2), true),
        (LAYOUT, 64 + 8 * (k + 2), true),
        (self_at_8, 32, false),
    ] {
        let m = modules();
        let refs: Vec<&Tls> = m.iter().collect();
        let plan = StaticTlsPlan::new(&refs, layout, TlsCaps::MAX).unwrap();
        let t = templates();
        let t: Vec<&[u8]> = t.iter().map(Vec::as_slice).collect();
        let mut pool = ThreadPool::new(&memory, plan, &t, config(4)).unwrap();
        let blocks: Vec<_> = (0..4).map(|_| pool.start().unwrap()).collect();
        let tps: Vec<u64> = blocks.iter().map(|b| b.tp().0).collect();
        let guard = blocks[0].tcb();
        assert!(blocks.iter().all(|b| b.tcb() == guard));
        assert_eq!(guard.bytes(), extent);
        for (block, &tp) in blocks.iter().zip(&tps) {
            // The static TLS below tp and the errno word stay admitted.
            assert!(block.errno().0 >= tp + extent);
            let window = (tp - 24)..(block.errno().0 + 16);
            for address in window {
                for len in [1, 2, 4, 8, 16] {
                    for write in [false, true] {
                        let overlaps = tps
                            .iter()
                            .any(|&t| address < t + extent && address + len > t);
                        let self_read = self_word && !write && len == 8 && tps.contains(&address);
                        let expected = if overlaps && !self_read {
                            Err(Error::UnprovenTcb)
                        } else {
                            Ok(())
                        };
                        assert_eq!(
                            guard.check(GuestVa(address), len, write),
                            expected,
                            "{address:#x} {len} {write}"
                        );
                    }
                }
            }
        }
        // Where a fifth slot's words would be lies outside this pool.
        let stride = tps[1] - tps[0];
        assert!(tps.windows(2).all(|w| w[1] - w[0] == stride));
        assert_eq!(guard.check(GuestVa(tps[3] + stride + 8), 8, true), Ok(()));
        // Outside the pool window and zero-length accesses are admitted.
        assert_eq!(guard.check(GuestVa(0), 8, true), Ok(()));
        assert_eq!(guard.check(GuestVa(tps[0] + 8), 0, true), Ok(()));
        assert_eq!(guard.check(GuestVa(u64::MAX - 4), 8, false), Ok(()));
        assert_eq!(TcbGuard::NONE.check(GuestVa(tps[0] + 8), 8, true), Ok(()));
        for block in blocks {
            pool.exit(block).unwrap();
        }
        pool.close().unwrap();
    }
}
