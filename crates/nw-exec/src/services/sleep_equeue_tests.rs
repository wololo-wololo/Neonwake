//! The kernel sleep and event queue services over the model-port harness of
//! `dispatch_tests`, on the manual guest clock: real participant threads,
//! and time moves only when the test advances it. Flip events need a GPU
//! provider and are in dispatch_gpu_tests.rs.
use super::*;

/// Where a created queue handle, a wait's count and its timeout word go.
const QUEUE_OUT: u64 = DATA + 0x800;
const COUNT: u64 = DATA + 0x808;
const TIMEOUT: u64 = DATA + 0x810;
/// The event array: no service ever writes it.
const EVENTS: u64 = DATA + 0x840;
const EVENTS_LEN: usize = 0x80;
/// The title's wait timeout, in microseconds.
const FRAME_TIMEOUT: u64 = 60_000;

impl Guest {
    /// Creates a queue and returns its handle.
    fn queue(&mut self) -> u64 {
        assert_eq!(
            self.bridged(Service::EventQueueCreate, &[QUEUE_OUT, 0]),
            (0, ERRNO_SENTINEL)
        );
        self.word(QUEUE_OUT)
    }
    /// Waits on `queue` for one event with `timeout` microseconds (`None`:
    /// a null timeout) and the count at `count`, prefilled with 0xEE.
    /// Returns (RAX, errno word, count word).
    fn queue_wait(&mut self, queue: u64, timeout: Option<u32>, count: u64) -> (i64, u64, u64) {
        self.fill(count, 8, 0xee);
        let at = match timeout {
            Some(micros) => {
                let word = micros.to_le_bytes();
                self.participant.write(GuestVa(TIMEOUT), &word).unwrap();
                TIMEOUT
            }
            None => 0,
        };
        let (rax, errno) = self.bridged(Service::EventQueueWait, &[queue, EVENTS, 1, count, at]);
        (rax, errno, self.word(count))
    }
}

/// The count word after a write of `count`: 4 bytes over the 0xEE fill.
fn count_word(count: u32) -> u64 {
    0xeeee_eeee_0000_0000 | u64::from(count)
}

/// Lets a second guest seal one epoch per step, so deadlines are expired by
/// the driver after each clock advance (the harness expires only in epochs).
fn ticker(
    d: &mut Driver,
    guest: Guest,
    step: &Arc<AtomicUsize>,
    done: &Arc<AtomicUsize>,
    n: usize,
) -> JoinHandle<Result<(), Error>> {
    let (step, done) = (step.clone(), done.clone());
    d.spawn(guest, move |g| {
        for i in 1..=n {
            await_step(g, &step, i)?;
            assert_eq!(g.call(Service::FileClose, &[99])?, err(Errno::EBADF));
            done.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    })
}

#[test]
fn a_sleep_parks_on_the_guest_clock_until_its_deadline_and_zero_returns_at_once() {
    let mut d = Driver::new(true);
    let [sleeper, tick]: [Guest; 2] = d.guests(2).try_into().ok().unwrap();
    let (step, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let s = d.spawn(sleeper, |g| {
        [
            g.bridged(Service::SleepMicros, &[0]),
            g.bridged(Service::SleepMicros, &[10]),
            // `u32` microseconds: the upper register half is not part of it.
            g.bridged(Service::SleepMicros, &[0xdead_beef_0000_0001]),
        ]
    });
    let t = ticker(&mut d, tick, &step, &done, 3);
    // Zero answered at once; ten microseconds parked on the guest clock.
    d.run_until_waiting(1);
    let deadline = |d: &mut Driver| d.dispatcher.waits().next_deadline();
    assert_eq!(deadline(&mut d), Some(Duration::from_micros(10)));
    d.advance(Duration::from_micros(9));
    step.store(1, Ordering::SeqCst);
    d.run_while(|_| done.load(Ordering::SeqCst) < 1).unwrap();
    assert_eq!(d.dispatcher.waits().waiting(), 1, "woke early");
    d.advance(Duration::from_micros(1));
    step.store(2, Ordering::SeqCst);
    d.run_while(|d| done.load(Ordering::SeqCst) < 2 || d.dispatcher.waits().waiting() < 1)
        .unwrap();
    // The last sleep started at 10 us: its deadline is one microsecond on.
    assert_eq!(deadline(&mut d), Some(Duration::from_micros(11)));
    d.advance(Duration::from_micros(1));
    step.store(3, Ordering::SeqCst);
    let first = d.finished.load(Ordering::SeqCst);
    d.run(first + 2).unwrap();
    assert_eq!(s.join().unwrap(), [(0, ERRNO_SENTINEL); 3]);
    assert_eq!(t.join().unwrap(), Ok(()));
    assert_eq!(d.end(), 0);
}

#[test]
fn an_event_queue_wait_times_out_on_the_guest_clock_with_count_zero() {
    let mut d = Driver::new(true);
    let queue = d.solo(|g| g.queue());
    assert_ne!(queue, 0);
    let [waiter, deleter, tick]: [Guest; 3] = d.guests(3).try_into().ok().unwrap();
    let (step, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let w = d.spawn(waiter, move |g| {
        g.fill(EVENTS, EVENTS_LEN, 0x5c);
        let steps = [
            g.queue_wait(queue, Some(FRAME_TIMEOUT as u32), COUNT),
            // A zero timeout polls.
            g.queue_wait(queue, Some(0), COUNT),
            // A null timeout never expires; deleting the queue ends it.
            g.queue_wait(queue, None, COUNT),
            // The deleted handle is no queue now.
            g.queue_wait(queue, Some(0), COUNT),
        ];
        (steps, g.read(EVENTS, EVENTS_LEN))
    });
    let (d_step, d_done) = (step.clone(), done.clone());
    let del = d.spawn(deleter, move |g| {
        await_step(g, &d_step, 3)?;
        // An event service cannot reach a queue.
        let signal = g.call(Service::EventSignal, &[queue])?;
        let deleted = g.bridged(Service::EventQueueDelete, &[queue]);
        let again = g.bridged(Service::EventQueueDelete, &[queue]);
        d_done.fetch_add(1, Ordering::SeqCst);
        Ok::<_, Error>((signal, deleted, again))
    });
    let t = ticker(&mut d, tick, &step, &done, 2);
    d.run_until_waiting(1);
    let deadline = Duration::from_micros(FRAME_TIMEOUT);
    assert_eq!(d.dispatcher.waits().next_deadline(), Some(deadline));
    d.advance(deadline - Duration::from_micros(1));
    step.store(1, Ordering::SeqCst);
    d.run_while(|_| done.load(Ordering::SeqCst) < 1).unwrap();
    assert_eq!(d.dispatcher.waits().waiting(), 1, "timed out early");
    d.advance(Duration::from_micros(1));
    step.store(2, Ordering::SeqCst);
    // The infinite wait parks after the timeout and the poll.
    d.run_while(|d| done.load(Ordering::SeqCst) < 2 || d.dispatcher.waits().waiting() < 1)
        .unwrap();
    assert_eq!(d.dispatcher.waits().next_deadline(), None);
    d.advance(Duration::from_secs(3600));
    step.store(3, Ordering::SeqCst);
    d.run_while(|_| !(w.is_finished() && del.is_finished() && t.is_finished()))
        .unwrap();
    let failed = |errno| (-1, errno_word(errno), count_word(0));
    let (steps, events) = w.join().unwrap();
    assert_eq!(
        steps,
        [
            failed(Errno::ETIMEDOUT),
            failed(Errno::ETIMEDOUT),
            failed(Errno::ECANCELED),
            failed(Errno::EINVAL),
        ]
    );
    assert_eq!(events, [0x5c; EVENTS_LEN], "no event record is written");
    assert_eq!(
        del.join().unwrap(),
        Ok((
            err(Errno::EINVAL),
            (0, ERRNO_SENTINEL),
            (-1, errno_word(Errno::EINVAL))
        ))
    );
    assert_eq!(t.join().unwrap(), Ok(()));
    assert_eq!(d.end(), 0);
}

#[test]
fn a_queue_wait_without_a_writable_count_is_efault_and_consumes_nothing() {
    let mut d = Driver::new(false);
    let (rom, null, kept) = d.solo(|g| {
        let queue = g.queue();
        let rom = g.bridged(Service::EventQueueWait, &[queue, EVENTS, 1, ROM, 0]);
        let null = g.bridged(Service::EventQueueWait, &[queue, EVENTS, 1, 0, 0]);
        // The refusals parked nothing and left the queue usable.
        let kept = g.queue_wait(queue, Some(0), COUNT);
        (rom, null, kept)
    });
    let fault = (-1, errno_word(Errno::EFAULT));
    assert_eq!((rom, null), (fault, fault));
    assert_eq!(kept, (-1, errno_word(Errno::ETIMEDOUT), count_word(0)));
    assert_eq!(d.dispatcher.waits().waiting(), 0);
    assert_eq!(d.end(), 0);
}

#[test]
fn queue_calls_outside_the_proven_shapes_end_the_session() {
    // (events, max): only a non-null array and a positive count are proven.
    let cases = [
        ("null events", 0, 1),
        ("no event asked for", EVENTS, 0),
        ("negative count", EVENTS, u64::from(u32::MAX)),
    ];
    for (case, events, max) in cases {
        let mut d = Driver::new(false);
        let done = d.finished.load(Ordering::SeqCst);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, move |g| {
            let queue = g.queue();
            g.call(Service::EventQueueWait, &[queue, events, max, COUNT, 0])
        });
        assert_eq!(d.run(done + 1), Err(Error::UnsupportedProfile), "{case}");
        assert_eq!(worker.join().unwrap(), Err(Error::Closed), "{case}");
        assert_eq!(d.coordinator.failure(), Some(Error::UnsupportedProfile));
    }
}
