// SPDX-License-Identifier: GPL-2.0-only

//! Single-flight compile jobs: one job per key, the same result for every
//! requester, and no waiter left behind by failure, cancellation, shutdown
//! or code that changes while its job is in flight. Authored fixtures only.

use nw_memory::{ByteRange, GuestVa, Mapping, Memory, Protection};
use nw_shader::{
    compile_jobs::{JobError, JobState, MAX_JOBS, SharedModuleCache, Ticket},
    module_cache::{Error, Lowered, Lowering, ModuleCache},
    spirv,
    ssa::Stage,
    testing::{asm::*, int_programs::store},
    translate::{InitialExec, TranslateOptions},
    wave::WaveLowering,
};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const CODE: u64 = 0x1000;
const THREADS: usize = 8;

fn local(width: u32) -> Lowering {
    Lowering::Compute {
        local_size: [width, 1, 1],
        lds_bytes: 0,
        wave: WaveLowering::Native { subgroup: 32 },
    }
}

/// `v_mov_b32 v1, value`, stored through the output V# at s[4:7].
fn program(value: u32) -> Vec<u8> {
    let mut code = vec![vop1(0x01, 1, LITERAL), value];
    code.extend(store(1));
    code.push(S_ENDPGM);
    code.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Memory holding `code` at [`CODE`], and its mapping.
fn fixture(code: &[u8]) -> (Memory, Mapping) {
    let mem = Memory::new(code.len());
    let backing = mem.allocate(code.len()).unwrap();
    let range = ByteRange::new(GuestVa(CODE), code.len() as u64).unwrap();
    let mapping = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
    mem.write_exact(GuestVa(CODE), code).unwrap();
    (mem, mapping)
}

fn options(lowering: Lowering) -> TranslateOptions {
    let mut options = TranslateOptions::compute(32, 8);
    options.strict_mode_writes = true;
    if let Lowering::Compute { local_size, .. } = lowering {
        options.initial_exec = InitialExec::compute(32, local_size[0]);
    }
    options
}

#[test]
fn pending_jobs_distinguish_wave_lowerings() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(0, 0);
    let mut options = TranslateOptions::compute(64, 8);
    options.strict_mode_writes = true;
    let request = |wave| {
        cache.request(
            &mem,
            mapping,
            mapping.range(),
            &options,
            Lowering::Compute {
                local_size: [64, 1, 1],
                lds_bytes: 0,
                wave,
            },
        )
    };
    let native_wave = WaveLowering::Native { subgroup: 64 };
    let native_ticket = request(native_wave);
    let paired_ticket = request(WaveLowering::Paired);
    let stats = cache.statistics();
    assert_eq!((stats.started, stats.joined), (2, 0));
    let joined = request(WaveLowering::Paired);
    let stats = cache.statistics();
    assert_eq!((stats.started, stats.joined), (2, 1));

    let native = native_ticket.wait().unwrap();
    let paired = paired_ticket.wait().unwrap();
    assert!(!Arc::ptr_eq(&native, &paired));
    assert_ne!(native.module.words(), paired.module.words());
    assert!(Arc::ptr_eq(&paired, &joined.wait().unwrap()));
    assert_eq!(native.module.interface().wave_lowering, Some(native_wave));
    assert_eq!(
        paired.module.interface().wave_lowering,
        Some(WaveLowering::Paired)
    );
    assert_eq!(native.module.interface().host_local_size, [64, 1, 1]);
    assert_eq!(paired.module.interface().host_local_size, [32, 1, 1]);
    assert_eq!(cache.jobs(), 0);
}

#[test]
fn invalid_options_do_not_create_compile_jobs() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(128, 0);
    let mut invalid = options(local(32));
    invalid
        .sgprs
        .resize(1024, (0, nw_shader::translate::InputValue::Const(0)));
    let ticket = cache.request(&mem, mapping, mapping.range(), &invalid, local(32));
    assert!(matches!(
        ticket.poll(),
        JobState::Failed(JobError::Compile(Error::Memory(
            nw_shader::memory::Error::InvalidOptions
        )))
    ));
    assert_eq!(cache.statistics().started, 0);
    assert_eq!(cache.jobs(), 0);
}

#[test]
fn oversized_code_does_not_create_compile_jobs() {
    let bytes = (nw_shader::memory::MAX_COMPILE_INSTRUCTIONS + 1) * 4;
    let (mem, mapping) = fixture(&vec![0; bytes]);
    let cache = SharedModuleCache::new(0, 0);
    let ticket = request(&cache, &mem, mapping, local(32));
    assert_eq!(
        ticket.wait().unwrap_err(),
        JobError::Compile(Error::Memory(nw_shader::memory::Error::CompileBudget))
    );
    assert_eq!(cache.statistics().started, 0);
    assert_eq!(cache.jobs(), 0);
}

#[test]
fn job_limit_still_allows_hits_and_joins() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(1, 0);
    let cached = request(&cache, &mem, mapping, local(1)).wait().unwrap();
    let mut tickets: Vec<_> = (0..MAX_JOBS)
        .map(|i| request(&cache, &mem, mapping, local(32 + i as u32)))
        .collect();
    assert_eq!(cache.jobs(), MAX_JOBS);
    let overflow = local(32 + MAX_JOBS as u32);
    assert_eq!(
        request(&cache, &mem, mapping, overflow).wait().unwrap_err(),
        JobError::AtCapacity
    );
    assert!(Arc::ptr_eq(
        &cached,
        &request(&cache, &mem, mapping, local(1)).wait().unwrap()
    ));
    let joined = request(&cache, &mem, mapping, local(32));
    assert_eq!(cache.statistics().joined, 1);
    let module = joined.wait().unwrap();
    assert_eq!(cache.jobs(), MAX_JOBS);
    drop(tickets.pop().unwrap());
    let retry = request(&cache, &mem, mapping, overflow);
    assert!(matches!(retry.poll(), JobState::Pending));
    assert_eq!(cache.jobs(), MAX_JOBS);
    let first = tickets.swap_remove(0).wait().unwrap();
    assert!(Arc::ptr_eq(&module, &first));
    drop((tickets, retry));
    assert_eq!(cache.jobs(), 0);
}

fn request(
    cache: &SharedModuleCache,
    mem: &Memory,
    mapping: Mapping,
    lowering: Lowering,
) -> Ticket {
    cache.request(mem, mapping, mapping.range(), &options(lowering), lowering)
}

/// The words the synchronous cache produces for the code now at [`CODE`].
fn expected(mem: &Memory, mapping: Mapping, lowering: Lowering) -> Vec<u32> {
    ModuleCache::new()
        .module(mem, mapping, mapping.range(), &options(lowering), lowering)
        .unwrap()
        .module
        .words()
        .to_vec()
}

/// Waits for every ticket on its own thread, all at once.
fn wait_all(tickets: Vec<Ticket>) -> Vec<Result<Arc<Lowered>, JobError>> {
    let barrier = Barrier::new(tickets.len());
    std::thread::scope(|scope| {
        let waiters: Vec<_> = tickets
            .into_iter()
            .map(|ticket| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    ticket.wait()
                })
            })
            .collect();
        waiters.into_iter().map(|w| w.join().unwrap()).collect()
    })
}

fn same_module(results: &[Result<Arc<Lowered>, JobError>]) -> Arc<Lowered> {
    let first = results[0].clone().unwrap();
    for result in results {
        assert!(Arc::ptr_eq(&first, result.as_ref().unwrap()));
    }
    first
}

/// Threads that request and wait at once share one compilation, on the
/// caller threads alone or with workers.
#[test]
fn concurrent_requests_share_one_job() {
    for workers in [0, 2] {
        let code = program(7);
        let (mem, mapping) = fixture(&code);
        let cache = SharedModuleCache::new(128, workers);
        let barrier = Barrier::new(THREADS);
        let results: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        request(&cache, &mem, mapping, local(32)).wait()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let lowered = same_module(&results);
        assert_eq!(lowered.module.words(), expected(&mem, mapping, local(32)));
        let stats = cache.statistics();
        assert_eq!(stats.started, 1, "{workers} workers");
        assert_eq!(stats.cache.misses, 1);
        assert_eq!(
            stats.started + stats.joined + stats.cache.hits + stats.cache.revalidated,
            THREADS as u64
        );
        assert_eq!(cache.jobs(), 0);
        assert_eq!(cache.len(), 1);
    }
}

/// Requests of one key made before any wait join one job, and a failure
/// reaches every waiter as the same error; nothing is retained.
#[test]
fn a_failure_reaches_every_waiter() {
    for workers in [0, 2] {
        let (mem, mapping) = fixture(&program(7));
        let cache = SharedModuleCache::new(128, workers);
        // A compute function lowered as a vertex module.
        let tickets = (0..THREADS)
            .map(|_| request(&cache, &mem, mapping, Lowering::Vertex))
            .collect();
        let error = JobError::Compile(Error::Emit(spirv::Error::Stage(Stage::Compute)));
        for result in wait_all(tickets) {
            assert_eq!(result.err(), Some(error.clone()));
        }
        let stats = cache.statistics();
        assert_eq!(stats.started + stats.joined, THREADS as u64);
        if workers == 0 {
            // Exact only without workers: one may finish the job before
            // the last request, which then starts another.
            assert_eq!(stats.started, 1);
        }
        assert_eq!(cache.jobs(), 0);
        assert!(cache.is_empty());
        // A later request is a new job, failing the same way.
        let again = request(&cache, &mem, mapping, Lowering::Vertex);
        assert!(matches!(
            again.poll(),
            JobState::Pending | JobState::Failed(_)
        ));
        assert_eq!(again.wait().err(), Some(error));
        assert_eq!(cache.statistics().started, stats.started + 1);
    }
}

/// Successful joined requests receive one module, and later requests hit.
#[test]
fn joined_requests_receive_one_module_then_hit() {
    for workers in [0, 2] {
        let (mem, mapping) = fixture(&program(7));
        let cache = SharedModuleCache::new(128, workers);
        let tickets = (0..THREADS)
            .map(|_| request(&cache, &mem, mapping, local(32)))
            .collect();
        let lowered = same_module(&wait_all(tickets));
        let hit = request(&cache, &mem, mapping, local(32));
        match hit.poll() {
            JobState::Ready(ready) => assert!(Arc::ptr_eq(&ready, &lowered)),
            _ => panic!("a retained, current module is ready"),
        }
        // Rewriting the same bytes revalidates instead of compiling.
        mem.write_exact(GuestVa(CODE), &program(7)).unwrap();
        let revalidated = request(&cache, &mem, mapping, local(32)).wait().unwrap();
        assert!(Arc::ptr_eq(&revalidated, &lowered));
        // Without workers every early request joins; with them, a request
        // after the job finished hits instead.
        let stats = cache.statistics();
        assert_eq!(stats.started, 1);
        assert_eq!(
            stats.started + stats.joined + stats.cache.hits,
            THREADS as u64 + 1
        );
        assert!(workers > 0 || stats.joined == THREADS as u64 - 1);
        assert_eq!(stats.cache.revalidated, 1);
        // New bytes evict the retained module and compile again.
        mem.write_exact(GuestVa(CODE), &program(9)).unwrap();
        let changed = request(&cache, &mem, mapping, local(32)).wait().unwrap();
        assert!(!Arc::ptr_eq(&changed, &lowered));
        assert_eq!(changed.module.words(), expected(&mem, mapping, local(32)));
        let stats = cache.statistics();
        assert_eq!((stats.started, stats.cache.evicted), (2, 1));
    }
}

/// Withdrawing one requester leaves the job to the others; withdrawing all
/// of a queued job's requesters cancels it, holding nothing.
#[test]
fn withdrawn_requesters_cancel_only_unwanted_jobs() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(128, 0);
    let kept = request(&cache, &mem, mapping, local(32));
    drop(request(&cache, &mem, mapping, local(32)));
    assert!(matches!(kept.poll(), JobState::Pending));
    kept.wait().unwrap();
    let stats = cache.statistics();
    assert_eq!((stats.started, stats.joined, stats.cancelled), (1, 1, 0));

    let a = request(&cache, &mem, mapping, local(64));
    let b = request(&cache, &mem, mapping, local(64));
    assert_eq!(cache.jobs(), 1);
    drop(a);
    drop(b);
    assert_eq!(cache.jobs(), 0);
    let stats = cache.statistics();
    assert_eq!(
        (stats.started, stats.cancelled, stats.cache.misses),
        (2, 1, 1)
    );
    // The key is free again: a new request is a new job.
    let fresh = request(&cache, &mem, mapping, local(64)).wait().unwrap();
    assert_eq!(fresh.module.words(), expected(&mem, mapping, local(64)));
    assert_eq!(cache.statistics().started, 3);
    assert_eq!(cache.jobs(), 0);
}

/// Requesters that withdraw while others wait concurrently never strand
/// the waiters or leak the job.
#[test]
fn withdrawals_during_waits_strand_no_waiter() {
    for workers in [0, 2] {
        let (mem, mapping) = fixture(&program(7));
        let cache = SharedModuleCache::new(128, workers);
        let mut tickets: Vec<_> = (0..2 * THREADS)
            .map(|_| request(&cache, &mem, mapping, local(32)))
            .collect();
        let withdrawn = tickets.split_off(THREADS);
        let barrier = Barrier::new(2);
        let results = std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                drop(withdrawn);
            });
            barrier.wait();
            wait_all(tickets)
        });
        same_module(&results);
        assert_eq!(cache.statistics().started, 1);
        assert_eq!(cache.jobs(), 0);
    }
}

/// Shutdown fails queued jobs and new requests, releases retained modules,
/// and holds no job once the tickets are gone.
#[test]
fn shutdown_fails_queued_jobs_and_new_requests() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(128, 0);
    let retained = request(&cache, &mem, mapping, local(32)).wait().unwrap();
    let queued: Vec<_> = (0..3)
        .map(|_| request(&cache, &mem, mapping, local(64)))
        .collect();
    assert_eq!(cache.len(), 1);
    cache.shutdown();
    cache.shutdown();
    assert!(cache.is_empty());
    for ticket in &queued {
        assert!(matches!(
            ticket.poll(),
            JobState::Failed(JobError::ShutDown)
        ));
    }
    for ticket in queued {
        assert_eq!(ticket.wait().err(), Some(JobError::ShutDown));
    }
    let late = request(&cache, &mem, mapping, local(32));
    assert!(matches!(late.poll(), JobState::Failed(JobError::ShutDown)));
    assert_eq!(late.wait().err(), Some(JobError::ShutDown));
    assert_eq!(cache.jobs(), 0);
    // Modules already handed out stay valid.
    assert_eq!(retained.module.words(), expected(&mem, mapping, local(32)));
    // Shutdown is reported before any memory access: an unmapped range
    // still fails with `ShutDown`, not a capture error.
    mem.unmap(mapping).unwrap();
    let unmapped = request(&cache, &mem, mapping, local(32));
    assert_eq!(unmapped.wait().err(), Some(JobError::ShutDown));
}

/// Shutdown racing many waiters: every requester of a job gets the same
/// result, a module or `ShutDown`, and none hangs.
#[test]
fn shutdown_during_waits_hangs_no_waiter() {
    for workers in [0, 2] {
        let (mem, mapping) = fixture(&program(7));
        let cache = SharedModuleCache::new(128, workers);
        let widths = [1, 2, 4, 8, 16, 32, 64, 128];
        let tickets: Vec<Vec<_>> = widths
            .iter()
            .map(|&w| {
                (0..4)
                    .map(|_| request(&cache, &mem, mapping, local(w)))
                    .collect()
            })
            .collect();
        let barrier = Barrier::new(widths.len() * 4 + 1);
        let results: Vec<Vec<_>> = std::thread::scope(|scope| {
            let threads: Vec<Vec<_>> = tickets
                .into_iter()
                .map(|group| {
                    group
                        .into_iter()
                        .map(|ticket| {
                            let barrier = &barrier;
                            scope.spawn(move || {
                                barrier.wait();
                                ticket.wait()
                            })
                        })
                        .collect()
                })
                .collect();
            barrier.wait();
            cache.shutdown();
            threads
                .into_iter()
                .map(|group| group.into_iter().map(|t| t.join().unwrap()).collect())
                .collect()
        });
        for (group, width) in results.iter().zip(widths) {
            match &group[0] {
                Ok(_) => {
                    let lowered = same_module(group);
                    assert_eq!(
                        lowered.module.words(),
                        expected(&mem, mapping, local(width))
                    );
                }
                Err(error) => {
                    assert_eq!(*error, JobError::ShutDown);
                    assert!(group.iter().all(|r| r.as_ref().err() == Some(error)));
                }
            }
        }
        assert_eq!(cache.jobs(), 0);
        assert!(cache.is_empty());
    }
}

/// A job compiles the bytes its requesters captured. If the code changes
/// while it is in flight, its result reaches them but is not retained, and
/// a request for the new bytes is another job.
#[test]
fn results_for_changed_code_are_not_retained() {
    let (mem, mapping) = fixture(&program(7));
    let old = expected(&mem, mapping, local(32));
    let cache = SharedModuleCache::new(128, 0);
    let first = request(&cache, &mem, mapping, local(32));
    mem.write_exact(GuestVa(CODE), &program(9)).unwrap();
    let second = request(&cache, &mem, mapping, local(32));
    let new = expected(&mem, mapping, local(32));
    assert_ne!(old, new);
    assert_eq!(cache.statistics().joined, 0);
    assert_eq!(first.wait().unwrap().module.words(), old);
    let stats = cache.statistics();
    assert_eq!((stats.started, stats.stale, stats.cache.misses), (2, 1, 0));
    assert!(cache.is_empty());
    let current = second.wait().unwrap();
    assert_eq!(current.module.words(), new);
    assert_eq!(cache.len(), 1);
    let hit = request(&cache, &mem, mapping, local(32)).wait().unwrap();
    assert!(Arc::ptr_eq(&hit, &current));

    // Rewriting the same bytes in flight changes the backing version but
    // not the code: the job recaptures equal bytes and retains its result.
    let width = local(64);
    let pending = request(&cache, &mem, mapping, width);
    mem.write_exact(GuestVa(CODE), &program(9)).unwrap();
    assert_eq!(
        pending.wait().unwrap().module.words(),
        expected(&mem, mapping, width)
    );
    assert_eq!(cache.statistics().stale, 1);
    assert_eq!(cache.len(), 2);
}

/// Retention follows the capacity rule, and results are unchanged by it.
#[test]
fn retention_is_bounded_by_capacity() {
    let (mem, mapping) = fixture(&program(7));
    for capacity in [0, 1, 3] {
        let cache = SharedModuleCache::new(capacity, 2);
        for width in [1, 2, 4, 8, 16, 32, 64] {
            for _ in 0..2 {
                let lowered = request(&cache, &mem, mapping, local(width)).wait().unwrap();
                assert_eq!(
                    lowered.module.words(),
                    expected(&mem, mapping, local(width))
                );
                assert!(cache.len() <= capacity);
            }
        }
        assert_eq!(cache.len(), capacity);
        assert_eq!(cache.jobs(), 0);
    }
}

/// A request started early completes in the background before its wait.
#[test]
fn early_requests_complete_in_the_background() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(128, 1);
    let ticket = request(&cache, &mem, mapping, local(32));
    let deadline = Instant::now() + Duration::from_secs(60);
    let ready = loop {
        match ticket.poll() {
            JobState::Ready(lowered) => break lowered,
            JobState::Pending if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => panic!("not compiled in the background: {other:?}"),
        }
    };
    assert!(Arc::ptr_eq(&ready, &ticket.wait().unwrap()));
    assert_eq!(cache.statistics().cache.misses, 1);
}

/// A request that cannot capture its code fails at once and starts nothing.
#[test]
fn capture_failures_start_no_job() {
    let (mem, mapping) = fixture(&program(7));
    let cache = SharedModuleCache::new(128, 0);
    mem.unmap(mapping).unwrap();
    let ticket = request(&cache, &mem, mapping, local(32));
    assert!(matches!(
        ticket.poll(),
        JobState::Failed(JobError::Compile(Error::Memory(_)))
    ));
    assert_eq!(cache.statistics().started, 0);
    assert_eq!(cache.jobs(), 0);
}

/// A thread holding an exclusive lease on the code's backing can wait for a
/// job, run it itself, and shut the cache down: jobs never wait for a lease.
/// The result is correct but, unable to recheck the code, not retained.
#[test]
fn waits_under_an_exclusive_lease_do_not_deadlock() {
    for workers in [0, 1] {
        let (mem, mapping) = fixture(&program(7));
        let words = expected(&mem, mapping, local(32));
        let cache = SharedModuleCache::new(128, workers);
        let ticket = request(&cache, &mem, mapping, local(32));
        let lease = mem.lease(mapping).unwrap();
        assert_eq!(ticket.wait().unwrap().module.words(), words);
        if workers == 0 {
            // A worker may have finished before the lease was taken.
            assert_eq!(cache.statistics().stale, 1);
            assert!(cache.is_empty());
        }
        cache.shutdown();
        drop(lease);
    }
}

/// A write elsewhere in the code's backing moves its version but not its
/// bytes: the job's result is still retained, as a lookup would revalidate.
#[test]
fn unrelated_writes_to_the_backing_keep_results() {
    let code = program(7);
    let size = code.len() + 64;
    let mem = Memory::new(size);
    let backing = mem.allocate(size).unwrap();
    let whole = ByteRange::new(GuestVa(CODE), size as u64).unwrap();
    let mapping = mem.map(whole, backing, 0, Protection::ReadWrite).unwrap();
    mem.write_exact(GuestVa(CODE), &code).unwrap();
    let range = ByteRange::new(GuestVa(CODE), code.len() as u64).unwrap();
    let data = GuestVa(CODE + code.len() as u64);
    let cache = SharedModuleCache::new(128, 0);
    for value in 0..4u32 {
        let ticket = cache.request(&mem, mapping, range, &options(local(32)), local(32));
        mem.write_exact(data, &value.to_le_bytes()).unwrap();
        ticket.wait().unwrap();
    }
    let stats = cache.statistics();
    assert_eq!((stats.started, stats.stale, stats.cache.misses), (1, 0, 1));
    // The first lookup after publication is a hit: publication recaptured
    // after the write. Later ones revalidate.
    assert_eq!((stats.cache.hits, stats.cache.revalidated), (1, 2));
    assert_eq!(cache.len(), 1);
}
