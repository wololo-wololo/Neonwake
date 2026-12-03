//! Topology transitions with admission closed; callbacks run outside the mutex.
use super::*;

/// Ends the session if a service edit unwinds before it finished.
struct ServiceEditGuard<'a, P: MemoryPort> {
    coordinator: &'a Coordinator<P>,
    done: bool,
}
impl<P: MemoryPort> Drop for ServiceEditGuard<'_, P> {
    fn drop(&mut self) {
        if !self.done {
            let mut state = self.coordinator.inner.lock();
            state.port.fail_service_edit();
            self.coordinator.inner.fail(&mut state, Error::ImportPanic);
        }
    }
}

impl<P: MemoryPort> Coordinator<P> {
    /// Edits topology for a service call of the sealed epoch and freezes a
    /// fresh space, while parked, blocked and reserved participants stay
    /// live (#131). Unlike [`Coordinator::refreeze`] the roster need not be
    /// empty, so the edit must keep every address a live participant or the
    /// host already relies on (stacks, TLS, images, code): it may only add
    /// mappings in holes or change mappings its service created, never
    /// executable ones. The crate's direct-memory provider is the only
    /// caller and enforces that ownership. Refuses with `UnsupportedProfile`
    /// before any change when the port lends pointers or retains native
    /// views across a seal, with `OutOfOrder` while service access is lent
    /// (the phase is not sealed), and with `Busy` while a participant is
    /// running, readmitted or lost. The callback runs outside
    /// the coordinator lock and must not wait for guest progress. A callback
    /// `Err` or a failed refreeze is terminal, as for `refreeze`: a callback
    /// that can fail cleanly returns its own rolled-back outcome inside `Ok`.
    /// The sealed token moves to the fresh epoch. O(P + M) metadata plus the
    /// callback's work, for P participants and M mappings.
    pub(crate) fn edit_service<T>(
        &self,
        sealed: &mut Sealed,
        edit: impl FnOnce(&Memory) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let memory =
            {
                let mut state = self.inner.lock();
                self.inner.check(&state, sealed.coordinator, sealed.epoch)?;
                state.live()?;
                if state.phase != Phase::Sealed {
                    return Err(Error::OutOfOrder);
                }
                if !state.port.service_edits() {
                    return Err(Error::UnsupportedProfile);
                }
                if state.slots.iter().any(|slot| {
                    matches!(slot, Slot::Running | Slot::Readmitted { .. } | Slot::Lost)
                }) {
                    return Err(Error::Busy);
                }
                let memory = match state.port.begin_service_edit(sealed.epoch) {
                    Ok(memory) => memory,
                    Err(error) => {
                        state.port.fail_service_edit();
                        self.inner.fail(&mut state, error);
                        return Err(error);
                    }
                };
                state.phase = Phase::Editing;
                memory
            };
        let mut guard = ServiceEditGuard {
            coordinator: self,
            done: false,
        };
        let result = edit(&memory);
        drop(memory);
        let mut state = self.inner.lock();
        let result = result.and_then(|value| {
            state.live()?;
            let epoch = state.port.end_service_edit()?;
            state.epoch = epoch;
            sealed.epoch = epoch;
            state.phase = Phase::Sealed;
            Ok(value)
        });
        if let Err(error) = &result {
            state.port.fail_service_edit();
            self.inner.fail(&mut state, *error);
        }
        guard.done = true;
        result
    }
}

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

#[cfg(test)]
#[path = "service_edit_tests.rs"]
mod service_edit_tests;
