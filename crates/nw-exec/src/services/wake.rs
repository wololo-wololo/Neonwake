//! The driver's wake (#67 slice 7).
//!
//! Host reader threads finish read slices while the driver waits. Without a
//! wake, a slice sits until the driver's next timed poll: about 15.6 ms on
//! Windows, whatever the requested timeout. A [`Wake`] is a generation
//! counter the reader pool bumps when a slice lands. While reads are in
//! flight the driver blocks on it, and a [`RequestWatch`] thread bumps it
//! when a participant requests a stop, so the driver wakes for "a slice
//! landed, a participant called, or the deadline passed". The coordinator
//! has no external notify, so the watch is the bridge for requests.
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Default)]
struct State {
    /// Bumped by every signal.
    signals: u64,
    /// Bumped by the driver after each epoch.
    epochs: u64,
}

/// A generation counter with a condition variable. Every operation is O(1).
#[derive(Default)]
pub struct Wake {
    state: Mutex<State>,
    changed: Condvar,
}
impl Wake {
    /// Every update leaves the counters valid, so a poisoned lock is usable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Wakes every waiter.
    pub fn signal(&self) {
        self.lock().signals += 1;
        self.changed.notify_all();
    }
    /// The current generation. Read it before checking for work, then wait
    /// with it, so a signal between the check and the wait is not lost.
    pub fn generation(&self) -> u64 {
        self.lock().signals
    }
    /// Blocks until the generation differs from `seen` or `timeout` passes.
    /// Returns whether it was signalled.
    pub fn wait(&self, seen: u64, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.lock();
        while state.signals == seen {
            let left = match deadline {
                Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => left,
                    _ => return false,
                },
                None => Duration::from_secs(3600),
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
    /// The driver calls this after every epoch (resume, close or abort).
    pub fn epoch_done(&self) {
        self.lock().epochs += 1;
        self.changed.notify_all();
    }
    fn epochs(&self) -> u64 {
        self.lock().epochs
    }
    /// Blocks until an epoch after `seen` is done, `stop` is set or
    /// `timeout` passes.
    fn wait_epoch(&self, seen: u64, stop: &AtomicBool, timeout: Duration) {
        let mut state = self.lock();
        while state.epochs == seen && !stop.load(Ordering::Acquire) {
            let (next, result) = self
                .changed
                .wait_timeout(state, timeout)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if result.timed_out() {
                return;
            }
        }
    }
}

/// How long the watch blocks in `wait_for_request` before it rechecks its
/// stop flag; also the longest a drop waits for the thread.
const WATCH_POLL: Duration = Duration::from_millis(10);

/// A thread that signals a [`Wake`] whenever a participant requests a stop.
/// After a signal it waits for the driver's next `epoch_done`, so one
/// request is one signal. Dropping it stops and joins the thread (within
/// one `WATCH_POLL`). It ends by itself when the session ends.
pub struct RequestWatch {
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}
impl RequestWatch {
    pub fn start<P: MemoryPort + Send + 'static>(
        coordinator: Arc<Coordinator<P>>,
        wake: Arc<Wake>,
    ) -> Result<Self, Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let (t_stop, t_wake) = (stop.clone(), wake.clone());
        let thread = thread::Builder::new()
            .name("nw-request-watch".into())
            .spawn(move || watch(&coordinator, &t_wake, &t_stop))
            .map_err(|_| Error::Thread)?;
        Ok(Self {
            stop,
            wake,
            thread: Some(thread),
        })
    }
}
impl Drop for RequestWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn watch<P: MemoryPort>(coordinator: &Coordinator<P>, wake: &Wake, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let epochs = wake.epochs();
        match coordinator.wait_for_request(WATCH_POLL) {
            Ok(false) => {}
            Ok(true) => {
                wake.signal();
                // The stop stays requested until the driver resumes; wait
                // for that epoch instead of signalling it again.
                wake.wait_epoch(epochs, stop, WATCH_POLL);
            }
            Err(_) => {
                wake.signal();
                return;
            }
        }
    }
}
