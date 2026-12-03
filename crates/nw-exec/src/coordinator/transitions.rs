//! Topology transitions with admission closed; callbacks run outside the mutex.
use super::*;

struct EditGuard<'a> {
    coordinator: &'a Coordinator<CheckedCanonicalPort>,
    done: bool,
}
impl Drop for EditGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            let mut state = self.coordinator.inner.lock();
            state.port.terminal();
            self.coordinator.inner.fail(&mut state, Error::ImportPanic);
        }
    }
}

impl Coordinator<CheckedCanonicalPort> {
    /// Actual native reservation/map/protection syscall counts, not residency.
    pub fn native_counts(&self) -> Option<nw_memory::NativeCounts> {
        self.inner.lock().port.native_counts()
    }
    /// Edit topology and freeze a fresh space while admission stays closed.
    ///
    /// Requires an empty participant roster (also no blocked/parked frames).
    /// Existing external code/table pins still constrain edits. The callback
    /// runs outside the coordinator lock; it must not wait for guest progress.
    /// Any callback or refreeze failure is terminal: partial topology edits are
    /// never rolled back implicitly or treated as a resumable old address space.
    /// Panic closes Memory and the coordinator before unwinding to the caller.
    /// O(P + M) metadata plus the callback's checked operations.
    pub fn refreeze<T>(
        &self,
        sealed: &mut Sealed,
        edit: impl FnOnce(&Memory) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let memory = {
            let mut state = self.inner.lock();
            self.inner.check(&state, sealed.coordinator, sealed.epoch)?;
            state.live()?;
            if state.phase != Phase::Sealed {
                return Err(Error::OutOfOrder);
            }
            if state.slots.iter().any(|slot| !matches!(slot, Slot::Free)) {
                return Err(Error::Busy);
            }
            let memory = match state.port.begin_edit(sealed.epoch) {
                Ok(memory) => memory,
                Err(error) => {
                    state.port.terminal();
                    self.inner.fail(&mut state, error);
                    return Err(error);
                }
            };
            state.phase = Phase::Editing;
            memory
        };
        let mut guard = EditGuard {
            coordinator: self,
            done: false,
        };
        let result = edit(&memory);
        let mut state = self.inner.lock();
        let result = result.and_then(|value| {
            state.live()?;
            let epoch = state.port.end_edit()?;
            state.epoch = epoch;
            sealed.epoch = epoch;
            state.phase = Phase::Sealed;
            Ok(value)
        });
        if let Err(error) = &result {
            state.port.terminal();
            self.inner.fail(&mut state, *error);
        }
        guard.done = true;
        result
    }
}
