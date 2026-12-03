//! Exclusive GPU phase over the existing actual Vulkan scheduler.
use super::*;
use nw_vulkan::schedule::{self, Binding, Operation, Scheduler, Token};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    Coordinator(Error),
    Gpu(schedule::Error),
    /// Work is still pending. Retain the phase and deliberately poll again.
    Pending,
    Capacity,
}

/// Move-only phase authority. Guest admission stays closed until every submitted
/// token is published and the scheduler freshly proves healthy and drained.
/// Dropping an unfinished phase closes the coordinator and canonical Memory;
/// the scheduler retains/quarantines any possibly live GPU work itself.
#[must_use = "an unfinished GPU phase closes the CPU session"]
pub struct GpuPhase<'a> {
    coordinator: &'a Coordinator<CheckedCanonicalPort>,
    scheduler: &'a mut Scheduler,
    memory: Memory,
    sealed: Option<Sealed>,
    tokens: Vec<Token>,
}

impl Coordinator<CheckedCanonicalPort> {
    /// Transfer a sealed CPU epoch to bounded GPU work. Existing required
    /// service work runs before this transition. The scheduler must already be
    /// healthy/drained and use the same canonical Memory. Driver calls and
    /// polling run outside the coordinator lock. No presentation or CPU-dependent
    /// GPU waits are admitted by this bounded operation interface.
    pub fn begin_gpu<'a>(
        &'a self,
        sealed: Sealed,
        scheduler: &'a mut Scheduler,
    ) -> Result<GpuPhase<'a>, (Sealed, Failure)> {
        let memory = {
            let state = self.inner.lock();
            let checked = self
                .inner
                .check(&state, sealed.coordinator, sealed.epoch)
                .and_then(|()| state.live())
                .and_then(|()| {
                    if state.phase == Phase::Sealed {
                        Ok(())
                    } else {
                        Err(Error::OutOfOrder)
                    }
                });
            if let Err(e) = checked {
                return Err((sealed, Failure::Coordinator(e)));
            }
            state.port.memory().clone()
        };
        let mut tokens = Vec::new();
        if tokens
            .try_reserve_exact(schedule::MAX_WALK_OUTCOMES)
            .is_err()
        {
            return Err((sealed, Failure::Capacity));
        }
        match scheduler.cpu_readmission(&memory, &[]) {
            Ok(true) => {}
            Ok(false) => return Err((sealed, Failure::Pending)),
            Err(error) => return Err((sealed, Failure::Gpu(error))),
        }
        let mut state = self.inner.lock();
        let checked = self
            .inner
            .check(&state, sealed.coordinator, sealed.epoch)
            .and_then(|()| state.live())
            .and_then(|()| {
                if state.phase == Phase::Sealed {
                    Ok(())
                } else {
                    Err(Error::OutOfOrder)
                }
            });
        if let Err(e) = checked {
            return Err((sealed, Failure::Coordinator(e)));
        }
        state.phase = Phase::Gpu;
        Ok(GpuPhase {
            coordinator: self,
            scheduler,
            memory,
            sealed: Some(sealed),
            tokens,
        })
    }
}

impl GpuPhase<'_> {
    fn live(&self) -> Result<(), Failure> {
        let sealed = self
            .sealed
            .as_ref()
            .ok_or(Failure::Coordinator(Error::OutOfOrder))?;
        let state = self.coordinator.inner.lock();
        self.coordinator
            .inner
            .check(&state, sealed.coordinator, sealed.epoch)
            .map_err(Failure::Coordinator)?;
        state.live().map_err(Failure::Coordinator)?;
        if state.phase != Phase::Gpu {
            return Err(Failure::Coordinator(Error::OutOfOrder));
        }
        Ok(())
    }

    /// Record a successful bounded scheduler submission before another may run.
    /// Inputs are read from current canonical bytes, including prior service
    /// writes. The historical CPU seal version vector is never used as input.
    pub fn submit(
        &mut self,
        bindings: &[Binding],
        operations: &[Operation],
    ) -> Result<Token, Failure> {
        self.live()?;
        if self.tokens.len() == schedule::MAX_WALK_OUTCOMES {
            return Err(Failure::Capacity);
        }
        let token = self
            .scheduler
            .submit(bindings, operations)
            .map_err(Failure::Gpu)?;
        self.tokens.push(token);
        Ok(token)
    }

    /// Progress without granting access. No driver call holds the coordinator lock.
    pub fn poll(&mut self) -> Result<schedule::Stats, Failure> {
        self.live()?;
        self.scheduler.poll().map_err(Failure::Gpu)
    }

    /// Freshly validate health, required publication and retirement. A pending
    /// result keeps this phase intact. On success the returned sealed epoch
    /// can run services or reacquire fresh CPU ownership through `resume`.
    pub fn finish(&mut self) -> Result<Sealed, Failure> {
        self.live()?;
        match self.scheduler.cpu_readmission(&self.memory, &self.tokens) {
            Ok(true) => {}
            Ok(false) => return Err(Failure::Pending),
            Err(error) => return Err(Failure::Gpu(error)),
        }
        let mut state = self.coordinator.inner.lock();
        if let Err(error) = state.live() {
            drop(state);
            return Err(Failure::Coordinator(error));
        }
        state.phase = Phase::Sealed;
        Ok(self.sealed.take().expect("GPU phase owns its seal"))
    }
}

impl Drop for GpuPhase<'_> {
    fn drop(&mut self) {
        if self.sealed.is_some() {
            let mut state = self.coordinator.inner.lock();
            state.port.terminal();
            self.coordinator.inner.fail(&mut state, Error::Closed);
        }
    }
}
