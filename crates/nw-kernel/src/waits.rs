//! Targeted wake-ups. Each blocked thread has its own condition variable, so a
//! wake-up reaches only the threads it is meant for. All of this is protected by
//! the kernel state mutex, so a wake-up can't be lost before a thread waits.

use super::*;

/// What a blocked thread can be woken by, besides its deadline and shutdown.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WaitKey {
    Event(EventHandle),
    Mutex(MutexHandle),
    Worker(ThreadHandle),
    Cancel(CancelHandle),
}

/// One blocked thread and the index entries to remove when it wakes.
pub struct Waiter {
    id: u64,
    pub wake: Arc<Condvar>,
    keys: [Option<WaitKey>; 2],
    deadline: Option<Duration>,
}

#[derive(Default)]
pub struct Waits {
    next: u64,
    pub blocked: BTreeMap<u64, Arc<Condvar>>,
    /// Ordered by key, then by arrival.
    pub keys: BTreeSet<(WaitKey, u64)>,
    /// Manual-clock deadlines only. Real deadlines use a timed wait.
    deadlines: BTreeSet<(Duration, u64)>,
    /// Every waiter that was signalled. Threads can also wake by themselves,
    /// so tests can't tell this from which threads woke.
    #[cfg(test)]
    pub notified: BTreeSet<u64>,
    /// What every waiter so far has waited for.
    #[cfg(test)]
    pub history: BTreeMap<u64, [Option<WaitKey>; 2]>,
}

impl Waits {
    pub fn register(
        &mut self,
        keys: [Option<WaitKey>; 2],
        deadline: Option<Duration>,
    ) -> Result<Waiter, Error> {
        let id = self.next;
        self.next = id.checked_add(1).ok_or(Error::Overflow)?;
        let wake = Arc::new(Condvar::new());
        self.blocked.insert(id, wake.clone());
        #[cfg(test)]
        self.history.insert(id, keys);
        self.keys
            .extend(keys.into_iter().flatten().map(|key| (key, id)));
        self.deadlines.extend(deadline.map(|time| (time, id)));
        Ok(Waiter {
            id,
            wake,
            keys,
            deadline,
        })
    }

    pub fn unregister(&mut self, waiter: &Waiter) {
        self.blocked.remove(&waiter.id);
        for key in waiter.keys.into_iter().flatten() {
            self.keys.remove(&(key, waiter.id));
        }
        if let Some(time) = waiter.deadline {
            self.deadlines.remove(&(time, waiter.id));
        }
    }

    fn notify(&mut self, id: u64) {
        if let Some(wake) = self.blocked.get(&id) {
            wake.notify_one();
            #[cfg(test)]
            self.notified.insert(id);
        }
    }

    /// Wakes the longest-waiting thread for `key` in O(log n). It stops waiting
    /// for `key`, so the next call wakes a different thread.
    pub fn wake_one(&mut self, key: WaitKey) -> bool {
        let next = self.keys.range((key, 0)..=(key, u64::MAX)).next().copied();
        if let Some(entry) = next {
            self.keys.remove(&entry);
            self.notify(entry.1);
        }
        next.is_some()
    }

    /// Wakes every thread waiting for `key`, in O(log n) each.
    pub fn wake_all(&mut self, key: WaitKey) {
        while self.wake_one(key) {}
    }

    /// Wakes every thread whose manual deadline has passed, in O(log n) each.
    pub fn wake_due(&mut self, now: Duration) {
        while let Some(&(time, id)) = self.deadlines.first()
            && time <= now
        {
            self.deadlines.pop_first();
            self.notify(id);
        }
    }

    /// Wakes every blocked thread, for shutdown.
    pub fn wake_everyone(&mut self) {
        for wake in self.blocked.values() {
            wake.notify_one();
        }
        #[cfg(test)]
        self.notified.extend(self.blocked.keys());
    }
}
