//! Deterministic two-phase semaphore replies with real participant threads.
use super::*;

#[test]
fn semaphore_parked_success_deletion_and_errno_are_exact() {
    let mut d = Driver::new(false);
    let sem = d.dispatcher.waits().semaphore(0, 2).unwrap().raw();
    let mut waiting = Vec::new();
    // Park in a known order; signal must grant the first, delete only the second.
    for i in 0..2 {
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, move |g| {
            g.fill(g.errno, 4, 0x5a);
            let answer = g.call(Service::KernelSemaphoreWait, &[sem, 1, 0]);
            (answer, g.read(g.errno, 4))
        });
        waiting.push(worker);
        d.run_until_waiting((i + 1) as usize);
    }
    let guest = d.guests(1).pop().unwrap();
    let owner = d.spawn(guest, move |g| {
        assert_eq!(
            g.call(Service::KernelSemaphoreSignal, &[sem, 3]),
            Ok(-2147352554)
        ); // EINVAL
        assert_eq!(g.call(Service::KernelSemaphoreSignal, &[sem, 1]), Ok(0));
        assert_eq!(g.call(Service::KernelSemaphoreDelete, &[sem]), Ok(0));
    });
    d.run(3).unwrap();
    owner.join().unwrap();
    let got: Vec<_> = waiting.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        got,
        [(Ok(0), vec![0x5a; 4]), (Ok(-2147352563), vec![0x5a; 4])]
    ); // EACCES
    assert_eq!(d.end(), 0);
}

#[test]
fn semaphore_session_cancellation_drains_its_parked_token() {
    let mut d = Driver::new(false);
    let sem = d.dispatcher.waits().semaphore(0, 1).unwrap().raw();
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, move |g| {
        g.call(Service::KernelSemaphoreWait, &[sem, 1, 0])
    });
    d.run_until_waiting(1);
    assert_eq!(d.cancel(), 1);
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    d.close();
}
