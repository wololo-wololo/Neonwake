//! Two-phase waits over the model-port coordinator with real participant
//! threads (#67 slice 5). The import ids, argument layout and guest codes
//! are authored for these tests only; they are not a console ABI.
use nw_exec::Error;
use nw_exec::coordinator::{
    AddressMode, Coordinator, ImportId, MAX_PARTICIPANTS, ModelPort, Participant, ParticipantId,
    Reply, Request, Sealed, ServiceAccess, WaitToken,
};
use nw_exec::services::waits::{
    Handle, Limits, Outcome, Timeout, Wait, WaitError, Waits, deadline, now,
};
use nw_kernel::{GuestClock, Kernel, Reset};
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA: GuestVa = GuestVa(0x10000);
const STACK: GuestVa = GuestVa(DATA.0 + 0xf00);
/// Read-only: a completion that writes here gets EFAULT.
const ROM: GuestVa = GuestVa(0x20000);
const LONG: Duration = Duration::from_secs(20);

// Authored test imports. args: [handle, timeout kind, timeout value, output
// address (0 = none), extra, caller thread].
const SIGNAL: u32 = 1;
const WAIT: u32 = 2;
const LOCK: u32 = 3;
const UNLOCK: u32 = 4;
const SLEEP: u32 = 5;
const JOIN: u32 = 6;
const EXIT: u32 = 7;
const CLOSE: u32 = 8;
const INFINITE: u64 = 0;
const AFTER: u64 = 1;
const AT_WALL: u64 = 2;

// Authored guest result codes.
const OK: u64 = 0;
const fn neg(code: i64) -> u64 {
    code as u64
}
const TIMEOUT: u64 = neg(-110);
const DELETED: u64 = neg(-125);
const ABANDONED: u64 = neg(-130);
const INVALID: u64 = neg(-9);
const BUSY: u64 = neg(-16);
const EFAULT: u64 = neg(-14);
const OTHER: u64 = neg(-22);

fn code(outcome: Outcome) -> u64 {
    match outcome {
        Outcome::Signaled | Outcome::Acquired | Outcome::Slept => OK,
        Outcome::Joined(value) => value,
        Outcome::Timeout => TIMEOUT,
        Outcome::Deleted => DELETED,
        Outcome::Abandoned => ABANDONED,
    }
}
fn error(error: WaitError) -> u64 {
    match error {
        WaitError::InvalidHandle => INVALID,
        WaitError::Busy => BUSY,
        _ => OTHER,
    }
}

fn memory() -> Memory {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let data = memory.allocate(4096).unwrap();
    let rom = memory.allocate(4096).unwrap();
    for (start, backing, protection) in [
        (DATA, data, Protection::ReadWrite),
        (ROM, rom, Protection::Read),
    ] {
        let range = ByteRange::new(start, 4096).unwrap();
        memory.map(range, backing, 0, protection).unwrap();
    }
    memory
}
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn out(slot: usize) -> u64 {
    DATA.0 + 8 * slot as u64
}
fn value(rax: u64) -> Reply {
    Reply::Return { rax, rdx: 0 }
}
/// Copies a result to `address` (0 = none) through the lent access. A
/// destination that fails `check` is the guest's fault and its code is
/// EFAULT; a write that fails after a passed check is a host failure.
fn copy_out(
    access: &mut ServiceAccess<'_, ModelPort>,
    address: u64,
    result: u64,
) -> Result<u64, Error> {
    if address == 0 {
        return Ok(result);
    }
    if access.check(GuestVa(address), 8, true).is_err() {
        return Ok(EFAULT);
    }
    access.write(GuestVa(address), &result.to_le_bytes())?;
    Ok(result)
}

/// One guest thread: its participant and its wait-table thread handle.
struct Guest {
    participant: Participant<ModelPort>,
    thread: Handle,
}
impl Guest {
    fn call(&mut self, import: u32, args: [u64; 5]) -> Result<u64, Error> {
        let [a, b, c, d, e] = args;
        let request = Request {
            import: ImportId(import),
            args: [a, b, c, d, e, self.thread.raw()],
            rsp: STACK,
        };
        match self.participant.call(request)? {
            Reply::Return { rax, .. } => Ok(rax),
            Reply::Exit { .. } | Reply::Callback { .. } => Err(Error::Host),
        }
    }
    fn read(&mut self, address: u64) -> Result<u64, Error> {
        let mut bytes = [0; 8];
        self.participant.read(GuestVa(address), &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }
    fn write(&mut self, address: u64, v: u64) -> Result<(), Error> {
        self.participant.write(GuestVa(address), &v.to_le_bytes())
    }
}

/// The driver: owns the coordinator phases, the wait table and the clock.
struct Driver {
    coordinator: Arc<Coordinator<ModelPort>>,
    waits: Waits<WaitToken>,
    kernel: Kernel,
    clock: GuestClock,
    finished: Arc<AtomicUsize>,
}
impl Driver {
    fn new(manual_clock: bool) -> Self {
        let port = ModelPort::new(memory());
        let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated).unwrap();
        let kernel = Kernel::new(manual_clock);
        let clock = GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap());
        Self {
            coordinator: Arc::new(coordinator),
            waits: Waits::new(Limits::DEFAULT),
            kernel,
            clock,
            finished: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn advance(&self, by: Duration) {
        self.kernel.services().advance(by).unwrap();
    }
    /// Admits `count` guests. All are admitted before any of them calls,
    /// since a pending call closes admission.
    fn guests(&mut self, count: usize) -> Vec<Guest> {
        (0..count)
            .map(|_| Guest {
                participant: self.coordinator.enter().unwrap(),
                thread: self.waits.thread().unwrap(),
            })
            .collect()
    }
    fn spawn<T: Send + 'static>(
        &self,
        mut guest: Guest,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let finished = self.finished.clone();
        thread::spawn(move || {
            let result = body(&mut guest);
            guest.participant.exit();
            finished.fetch_add(1, Ordering::SeqCst);
            result
        })
    }
    fn seal(&self) -> Sealed {
        let quiesced = self.coordinator.quiesce(LONG).unwrap();
        self.coordinator.seal(quiesced).map_err(|e| e.1).unwrap()
    }
    /// One sealed epoch: expire, serve every request, complete resolved
    /// waits from earlier epochs, resume. Returns the completions. A host
    /// failure aborts the session, which wakes every participant.
    fn epoch(&mut self) -> usize {
        let mut sealed = self.seal();
        self.waits.expire(now(&self.clock).unwrap());
        let requests: Vec<_> = sealed.requests().collect();
        let mut served = Ok(());
        for (id, request) in requests {
            served = served.and_then(|()| self.serve(&mut sealed, id, request));
        }
        match served.and_then(|()| self.complete(&mut sealed)) {
            Ok(done) => {
                self.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
                done
            }
            Err(error) => {
                self.coordinator
                    .abort(sealed, error)
                    .map_err(|e| e.1)
                    .unwrap();
                panic!("host failure: {error:?}");
            }
        }
    }
    fn complete(&mut self, sealed: &mut Sealed) -> Result<usize, Error> {
        self.waits
            .complete_ready(&self.coordinator, sealed, |access, completion| {
                // Revalidated and copied only now, in this epoch's service.
                copy_out(access, completion.cookie, code(completion.outcome)).map(value)
            })
            .map_err(|(_, error)| error)
    }
    fn serve(
        &mut self,
        sealed: &mut Sealed,
        id: ParticipantId,
        request: Request,
    ) -> Result<(), Error> {
        let [raw, kind, amount, output, extra, caller] = request.args;
        let handle = Handle::from_raw(raw).ok_or(WaitError::InvalidHandle);
        let caller = Handle::from_raw(caller).unwrap();
        let result = match request.import.0 {
            SIGNAL => handle.and_then(|h| self.waits.signal(h)).map(|n| n as u64),
            UNLOCK => handle
                .and_then(|h| self.waits.unlock(h, caller))
                .map(u64::from),
            CLOSE => handle.and_then(|h| self.waits.close(h)).map(|n| n as u64),
            EXIT => self.waits.exit(caller, extra).map(|n| n as u64),
            import => {
                let on = match import {
                    WAIT => handle.map(Wait::Event),
                    LOCK => handle.map(Wait::Lock),
                    JOIN => handle.map(Wait::Join),
                    SLEEP => Ok(Wait::Sleep),
                    _ => unreachable!("authored imports only"),
                };
                let timeout = match kind {
                    INFINITE => Timeout::Infinite,
                    AFTER => Timeout::After(Duration::from_nanos(amount)),
                    AT_WALL => Timeout::AtWall(amount),
                    _ => unreachable!(),
                };
                let (now, deadline) = deadline(&self.clock, timeout).unwrap();
                let coordinator = &*self.coordinator;
                let started = on.and_then(|on| {
                    self.waits.wait(caller, on, deadline, now, output, || {
                        coordinator.block(sealed, id)
                    })
                });
                match started {
                    Ok(None) => return Ok(()),
                    Ok(Some(outcome)) => Ok(self
                        .coordinator
                        .service(sealed, |access| copy_out(access, output, code(outcome)))?),
                    Err(e) => Err(e),
                }
            }
        };
        let rax = result.unwrap_or_else(error);
        self.coordinator.respond(sealed, id, value(rax))
    }
    /// Runs epochs while `busy` holds, under a time limit.
    fn run_while(&mut self, mut busy: impl FnMut(&Self) -> bool) {
        let limit = Instant::now() + LONG;
        while busy(self) {
            assert!(Instant::now() < limit, "driver timed out");
            if self.waits.has_ready()
                || self
                    .coordinator
                    .wait_for_request(ms(2))
                    .unwrap()
                    .is_request()
            {
                self.epoch();
            }
        }
    }
    /// Runs epochs until `count` guests have finished.
    fn run(&mut self, count: usize) {
        self.run_while(|d| d.finished.load(Ordering::SeqCst) < count);
    }
    /// Runs epochs until `count` waits are recorded and nothing is pending.
    fn run_until_waiting(&mut self, count: usize) {
        self.run_while(|d| d.waits.waiting() < count || d.waits.has_ready());
    }
    fn close(mut self) {
        let sealed = self.seal();
        self.coordinator.close(sealed).map_err(|e| e.1).unwrap();
        assert!(self.waits.drain().is_empty());
    }
}

#[test]
fn a_signal_racing_a_wait_is_never_lost_and_consumed_once() {
    for round in 0..64u64 {
        let mut d = Driver::new(false);
        let event = d.waits.event(Reset::Auto, false).unwrap();
        let mut guests = d.guests(2);
        // Alternate which slot (and so which serving order) waits.
        if round % 2 == 1 {
            guests.swap(0, 1);
        }
        let [waiter, signaller]: [Guest; 2] = guests.try_into().ok().unwrap();
        let start = Arc::new(Barrier::new(2));
        let go = start.clone();
        let waiting = d.spawn(waiter, move |g| {
            go.wait();
            g.call(WAIT, [event.raw(), INFINITE, 0, out(0), 0])
                .and_then(|rax| Ok((rax, g.read(out(0))?)))
        });
        let spins = round % 3;
        let signalling = d.spawn(signaller, move |g| {
            start.wait();
            for _ in 0..spins {
                g.participant.safepoint()?;
                thread::yield_now();
            }
            g.call(SIGNAL, [event.raw(), 0, 0, 0, 0])
        });
        d.run(2);
        assert_eq!(waiting.join().unwrap(), Ok((OK, OK)), "round {round}");
        assert!(signalling.join().unwrap().unwrap() <= 1);
        // The one signal was consumed exactly once.
        let probe = d.waits.thread().unwrap();
        let polled = d
            .waits
            .wait(probe, Wait::Event(event), Some(ms(0)), ms(0), 0, || {
                panic!("blocked")
            });
        assert_eq!(polled, Ok(Some(Outcome::Timeout)));
        d.close();
    }
}

#[test]
fn a_signal_served_after_the_block_in_the_same_epoch_completes_next_epoch() {
    let mut d = Driver::new(false);
    let event = d.waits.event(Reset::Auto, false).unwrap();
    let [waiter, signaller]: [Guest; 2] = d.guests(2).try_into().ok().unwrap();
    let waiting = d.spawn(waiter, move |g| {
        g.call(WAIT, [event.raw(), INFINITE, 0, 0, 0])
    });
    let signalling = d.spawn(signaller, move |g| {
        g.call(SIGNAL, [event.raw(), 0, 0, 0, 0])
    });
    // Both participants are admitted, so quiescence waits for both calls:
    // the waiter (slot 0) is served first and blocks, then the signal
    // resolves it in the same epoch, where it cannot complete yet.
    let mut sealed = d.seal();
    let requests: Vec<_> = sealed.requests().collect();
    assert_eq!(requests.len(), 2);
    for (id, request) in requests {
        d.serve(&mut sealed, id, request).unwrap();
    }
    assert!(d.waits.has_ready());
    assert_eq!(d.complete(&mut sealed), Ok(0));
    d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(signalling.join().unwrap(), Ok(1));
    // No participant calls now; the resolved wait alone needs an epoch.
    assert!(d.waits.has_ready());
    assert_eq!(d.epoch(), 1);
    assert_eq!(waiting.join().unwrap(), Ok(OK));
    d.close();
}

/// Blocks `count` guests on `event` (output slot = their index) and returns
/// their threads, which report the code and the written output.
fn block_on_event(
    d: &mut Driver,
    event: Handle,
    count: usize,
) -> Vec<JoinHandle<Result<(u64, u64), Error>>> {
    let guests = d.guests(count);
    let workers = guests
        .into_iter()
        .enumerate()
        .map(|(i, guest)| {
            d.spawn(guest, move |g| {
                let rax = g.call(WAIT, [event.raw(), INFINITE, 0, out(i), 0])?;
                Ok((rax, g.read(out(i))?))
            })
        })
        .collect();
    d.run_until_waiting(count);
    workers
}

#[test]
fn cancel_and_close_wake_every_blocked_waiter() {
    for cancel in [true, false] {
        let mut d = Driver::new(false);
        let event = d.waits.event(Reset::Manual, false).unwrap();
        let workers = block_on_event(&mut d, event, 8);
        let expected = if cancel {
            d.coordinator.cancel();
            // Tokens are dropped only after cancellation: no session loss.
            assert_eq!(d.waits.drain().len(), 8);
            Error::Cancelled
        } else {
            let sealed = d.seal();
            d.coordinator.close(sealed).map_err(|e| e.1).unwrap();
            assert_eq!(d.waits.drain().len(), 8);
            Error::Closed
        };
        for worker in workers {
            assert_eq!(worker.join().unwrap(), Err(expected));
        }
        assert_eq!(d.coordinator.failure(), None);
        if cancel {
            d.close();
        }
    }
}

#[test]
fn draining_before_cancel_loses_the_session() {
    let mut d = Driver::new(false);
    let event = d.waits.event(Reset::Manual, false).unwrap();
    let workers = block_on_event(&mut d, event, 2);
    drop(d.waits.drain());
    assert_eq!(d.coordinator.failure(), Some(Error::ParticipantLost));
    for worker in workers {
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    }
}

#[test]
fn deleting_an_event_wakes_its_waiters_with_a_guest_error() {
    let mut d = Driver::new(false);
    let event = d.waits.event(Reset::Auto, false).unwrap();
    let workers = block_on_event(&mut d, event, 3);
    let [closer]: [Guest; 1] = d.guests(1).try_into().ok().unwrap();
    // The closer was admitted after the waiters blocked; it closes, then
    // waits on the stale handle.
    let closing = d.spawn(closer, move |g| {
        let woken = g.call(CLOSE, [event.raw(), 0, 0, 0, 0])?;
        Ok::<_, Error>((woken, g.call(WAIT, [event.raw(), INFINITE, 0, 0, 0])?))
    });
    d.run(4);
    assert_eq!(closing.join().unwrap(), Ok((3, INVALID)));
    for worker in workers {
        assert_eq!(worker.join().unwrap(), Ok((DELETED, DELETED)));
    }
    d.close();
}

#[test]
fn zero_and_expired_timeouts_answer_without_blocking_and_expiry_is_exact() {
    let mut d = Driver::new(true);
    d.advance(ms(100));
    d.clock.set_wall(1_000_000_000_000).unwrap();
    let event = d.waits.event(Reset::Auto, false).unwrap();
    let [guest]: [Guest; 1] = d.guests(1).try_into().ok().unwrap();
    let worker = d.spawn(guest, move |g| {
        let e = event.raw();
        Ok::<_, Error>([
            g.call(WAIT, [e, AFTER, 0, out(0), 0])?,
            g.call(WAIT, [e, AT_WALL, 1, 0, 0])?,
            g.call(SLEEP, [0, AFTER, 0, 0, 0])?,
            // An output the guest cannot write: the code is EFAULT.
            g.call(WAIT, [e, AFTER, 0, ROM.0, 0])?,
            g.read(out(0))?,
            // Blocks: due at exactly 100 ms + 5 ns.
            g.call(WAIT, [e, AFTER, 5, 0, 0])?,
        ])
    });
    // Each immediate answer takes one epoch and records no wait.
    for _ in 0..4 {
        assert!(d.coordinator.wait_for_request(LONG).unwrap().is_request());
        assert_eq!(d.epoch(), 0);
        assert_eq!(d.waits.waiting(), 0);
    }
    d.run_until_waiting(1);
    assert_eq!(
        d.waits.next_deadline(),
        Some(ms(100) + Duration::from_nanos(5))
    );
    d.advance(Duration::from_nanos(4));
    assert_eq!(d.epoch(), 0, "one nanosecond early");
    d.advance(Duration::from_nanos(1));
    assert_eq!(d.epoch(), 1);
    d.run(1);
    assert_eq!(
        worker.join().unwrap(),
        Ok([TIMEOUT, TIMEOUT, OK, EFAULT, TIMEOUT, TIMEOUT])
    );
    d.close();
}

#[test]
fn wall_clock_changes_do_not_move_monotonic_deadlines() {
    let mut d = Driver::new(true);
    let wall = 5_000_000_000;
    d.clock.set_wall(wall).unwrap();
    let event = d.waits.event(Reset::Manual, false).unwrap();
    let [a, b]: [Guest; 2] = d.guests(2).try_into().ok().unwrap();
    let at_wall = d.spawn(a, move |g| {
        g.call(WAIT, [event.raw(), AT_WALL, wall + 10_000_000, 0, 0])
    });
    let relative = d.spawn(b, move |g| g.call(SLEEP, [0, AFTER, 10_000_000, 0, 0]));
    d.run_until_waiting(2);
    for set in [0, u64::MAX, wall + 1_000_000_000] {
        d.clock.set_wall(set).unwrap();
        assert_eq!(d.epoch(), 0);
    }
    d.advance(ms(9));
    assert_eq!(d.epoch(), 0);
    d.clock.set_wall(0).unwrap();
    d.advance(ms(1));
    assert_eq!(d.epoch(), 2);
    d.run(2);
    assert_eq!(at_wall.join().unwrap(), Ok(TIMEOUT));
    assert_eq!(relative.join().unwrap(), Ok(OK));
    d.close();
}

#[test]
fn one_eight_and_sixty_four_waiters_wake_by_reset_mode() {
    for count in [1, 8, MAX_PARTICIPANTS] {
        for reset in [Reset::Manual, Reset::Auto] {
            let mut d = Driver::new(false);
            let event = d.waits.event(reset, false).unwrap();
            let workers = block_on_event(&mut d, event, count);
            // The driver signals (as another service would) in a sealed epoch.
            let mut order = Vec::new();
            // Exactly as many signals as the mode needs: one manual, one
            // auto signal per waiter. A wrong count fails instead of looping.
            let signals = if reset == Reset::Manual { 1 } else { count };
            for round in 0..signals {
                let mut sealed = d.seal();
                let woken = d.waits.signal(event).unwrap();
                assert_eq!(woken, if reset == Reset::Manual { count } else { 1 });
                let completed = drain_order(&mut d, &mut sealed);
                assert_eq!(completed.len(), woken, "round {round}");
                order.extend(completed);
                d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
            }
            // FIFO: block (slot) order, each waiter exactly once.
            assert_eq!(order, (0..count).collect::<Vec<_>>(), "{count} {reset:?}");
            for worker in workers {
                assert_eq!(worker.join().unwrap(), Ok((OK, OK)));
            }
            d.close();
        }
    }
}
/// Completes the resolved waits and returns their output slots in order.
fn drain_order(d: &mut Driver, sealed: &mut Sealed) -> Vec<usize> {
    let mut order = Vec::new();
    d.waits
        .complete_ready(&d.coordinator, sealed, |access, c| {
            order.push(((c.cookie - DATA.0) / 8) as usize);
            access.write(GuestVa(c.cookie), &code(c.outcome).to_le_bytes())?;
            Ok(value(code(c.outcome)))
        })
        .unwrap();
    order
}

#[test]
fn mutex_handoff_keeps_exactly_one_owner() {
    const GUESTS: usize = 8;
    const ROUNDS: u64 = 25;
    let mut d = Driver::new(false);
    let mutex = d.waits.mutex().unwrap();
    let counter = out(63);
    let workers: Vec<_> = d
        .guests(GUESTS)
        .into_iter()
        .map(|guest| {
            d.spawn(guest, move |g| {
                for _ in 0..ROUNDS {
                    assert_eq!(g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?, OK);
                    // Read, let other guests run, write: only exclusion
                    // keeps every increment.
                    let seen = g.read(counter)?;
                    g.participant.safepoint()?;
                    thread::yield_now();
                    g.participant.safepoint()?;
                    g.write(counter, seen + 1)?;
                    // 1 when handed to a waiter, else 0.
                    assert!(g.call(UNLOCK, [mutex.raw(), 0, 0, 0, 0])? <= 1);
                }
                Ok::<_, Error>(())
            })
        })
        .collect();
    d.run(GUESTS);
    for worker in workers {
        worker.join().unwrap().unwrap();
    }
    let mut sealed = d.seal();
    let total = d
        .coordinator
        .service(&mut sealed, |access| {
            let mut bytes = [0; 8];
            access.read(GuestVa(counter), &mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        })
        .unwrap();
    assert_eq!(total, GUESTS as u64 * ROUNDS);
    d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();

    d.close();
}

#[test]
fn an_exiting_owner_abandons_its_mutex_and_hands_its_value_to_the_joiner() {
    let mut d = Driver::new(false);
    let mutex = d.waits.mutex().unwrap();
    let go = d.waits.event(Reset::Manual, false).unwrap();
    let [owner]: [Guest; 1] = d.guests(1).try_into().ok().unwrap();
    let owner_thread = owner.thread;
    // The owner locks, then blocks on `go` while holding the mutex.
    let owning = d.spawn(owner, move |g| {
        Ok::<_, Error>((
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
            g.call(WAIT, [go.raw(), INFINITE, 0, 0, 0])?,
            g.call(EXIT, [0, 0, 0, 0, 77])?,
        ))
    });
    d.run_until_waiting(1);
    // Admitted while nobody has a pending call: contend and join.
    let [contender, joiner]: [Guest; 2] = d.guests(2).try_into().ok().unwrap();
    let contending = d.spawn(contender, move |g| {
        Ok::<_, Error>((
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
        ))
    });
    let joining = d.spawn(joiner, move |g| {
        g.call(JOIN, [owner_thread.raw(), INFINITE, 0, 0, 0])
    });
    d.run_until_waiting(3);
    let mut sealed = d.seal();
    assert_eq!(d.waits.signal(go), Ok(1));
    assert_eq!(d.complete(&mut sealed), Ok(1));
    d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    d.run(3);
    // The exit woke the contender (abandoned) and the joiner (value).
    assert_eq!(owning.join().unwrap(), Ok((OK, OK, 2)));
    assert_eq!(contending.join().unwrap(), Ok((ABANDONED, ABANDONED)));
    assert_eq!(joining.join().unwrap(), Ok(77));
    d.close();
}

#[test]
fn a_mutex_received_by_handoff_is_abandoned_when_its_new_owner_exits() {
    let mut d = Driver::new(false);
    let mutex = d.waits.mutex().unwrap();
    let (first, second) = (
        d.waits.event(Reset::Manual, false).unwrap(),
        d.waits.event(Reset::Manual, false).unwrap(),
    );
    // a locks and holds the mutex until `first`, then unlocks.
    let [a]: [Guest; 1] = d.guests(1).try_into().ok().unwrap();
    let releasing = d.spawn(a, move |g| {
        Ok::<_, Error>((
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
            g.call(WAIT, [first.raw(), INFINITE, 0, 0, 0])?,
            g.call(UNLOCK, [mutex.raw(), 0, 0, 0, 0])?,
        ))
    });
    d.run_until_waiting(1);
    // b queues first and receives it by handoff, holds it until `second`
    // and exits; c queues behind b.
    let [b]: [Guest; 1] = d.guests(1).try_into().ok().unwrap();
    let exiting = d.spawn(b, move |g| {
        Ok::<_, Error>((
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
            g.call(WAIT, [second.raw(), INFINITE, 0, 0, 0])?,
            g.call(EXIT, [0, 0, 0, 0, 5])?,
        ))
    });
    d.run_until_waiting(2);
    let [c]: [Guest; 1] = d.guests(1).try_into().ok().unwrap();
    let contending = d.spawn(c, move |g| {
        Ok::<_, Error>((
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
            g.call(LOCK, [mutex.raw(), INFINITE, 0, 0, 0])?,
        ))
    });
    d.run_until_waiting(3);
    let mut sealed = d.seal();
    assert_eq!(d.waits.signal(first), Ok(1));
    assert_eq!(d.complete(&mut sealed), Ok(1));
    d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    // a unlocks (handing off to b) and finishes; b then waits on `second`.
    d.run_while(|d| {
        d.finished.load(Ordering::SeqCst) < 1 || d.waits.waiting() < 2 || d.waits.has_ready()
    });
    assert_eq!(releasing.join().unwrap(), Ok((OK, OK, 1)));
    let mut sealed = d.seal();
    assert_eq!(d.waits.signal(second), Ok(1));
    assert_eq!(d.complete(&mut sealed), Ok(1));
    d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    d.run(3);
    assert_eq!(exiting.join().unwrap(), Ok((OK, OK, 1)));
    assert_eq!(contending.join().unwrap(), Ok((ABANDONED, ABANDONED)));
    d.close();
}
#[test]
fn foreign_wait_token_cannot_write_into_another_session() {
    let mut origin = Driver::new(true);
    let event = origin.waits.event(Reset::Manual, false).unwrap();
    let blocked = block_on_event(&mut origin, event, 1);
    assert_eq!(origin.waits.signal(event), Ok(1));
    let other = Driver::new(true);
    let mut sealed = other.seal();
    let mut callbacks = 0;
    let result =
        origin
            .waits
            .complete_ready(&other.coordinator, &mut sealed, |access, completion| {
                callbacks += 1;
                copy_out(access, completion.cookie, 42).map(value)
            });
    let actual = other.coordinator.service(&mut sealed, |access| {
        let mut bytes = [0; 8];
        access.read(DATA, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    });
    other.coordinator.close(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(callbacks, 0);
    assert_eq!(origin.waits.waiting(), 1);
    origin.coordinator.cancel();
    drop(origin.waits.drain());
    for guest in blocked {
        assert_eq!(guest.join().unwrap(), Err(Error::Cancelled));
    }
    origin.close();
    assert_eq!(result, Err((0, Error::StaleCapability)));
    assert_eq!(actual, Ok(0));
}

#[test]
fn relative_deadline_must_be_representable_in_wait_clock() {
    let driver = Driver::new(true);
    assert_eq!(
        deadline(
            &driver.clock,
            Timeout::After(Duration::from_nanos(u64::MAX))
        ),
        Ok((Duration::ZERO, Some(Duration::from_nanos(u64::MAX))))
    );
    driver.advance(Duration::from_nanos(1));
    assert_eq!(
        deadline(
            &driver.clock,
            Timeout::After(Duration::from_nanos(u64::MAX))
        ),
        Err(nw_kernel::Error::Overflow)
    );
}
