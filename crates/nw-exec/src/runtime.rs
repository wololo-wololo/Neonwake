use crate::{Error, Plan, native};
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Memory, Protection};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

/// Per-worker TLS pages live in windows of 64 pages, one per worker slot, in
/// the guest range [TLS_BASE, SERVICE). Several runtimes can share a Memory.
const TLS_BASE: u64 = 0x60000000;
const TLS_WINDOW_BYTES: u64 = 64 * 4096;
const TLS_WINDOWS: u64 = (crate::SERVICE.0 - TLS_BASE) / TLS_WINDOW_BYTES;

pub struct Runtime {
    // Safety invariant: each `Code` holds a `Translation` from `audit` with
    // every import slot patched to `nw_exec_service` and every TLS slot to
    // `native::tls_address()`, as the `Translation` invariant requires.
    code: BTreeMap<GuestVa, native::Code>,
    // Safety invariant: maps each `code` key to that entry's `Code::address`.
    // Built once; each run shares it instead of rebuilding it.
    callbacks: Arc<BTreeMap<GuestVa, usize>>,
    // Keep source code/import slots pinned for the entire code-cache lifetime.
    plan: Option<Plan>,
    pending_tls: Mutex<BTreeMap<u32, TlsOwner>>,
    close_error: Option<Error>,
    slots: AtomicU64,
    /// The TLS window that last mapped; a hint, not a reservation.
    tls_window: AtomicU64,
    calls: Arc<AtomicU64>,
}
struct TlsOwner {
    mapping: Option<Mapping>,
    backing: BackingId,
}
impl TlsOwner {
    fn release(&mut self, memory: &Memory) -> Result<(), Error> {
        if let Some(mapping) = self.mapping {
            match memory.unmap(mapping) {
                Ok(()) | Err(nw_memory::Error::StaleMapping) => self.mapping = None,
                Err(error) => return Err(error.into()),
            }
        }
        match memory.free(self.backing) {
            Ok(()) | Err(nw_memory::Error::UnknownBacking) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

struct State {
    memory: Memory,
    tls: Mapping,
    // Safety invariant: every value is `Code::address` of a `Runtime::code`
    // entry, and that `Runtime` is borrowed for as long as this `State` is set.
    callbacks: Arc<BTreeMap<GuestVa, usize>>,
    cancel: Arc<AtomicBool>,
    depth: usize,
    error: Option<Error>,
    calls: Arc<AtomicU64>,
}
thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }

impl Runtime {
    pub fn new(mut plan: Plan) -> Result<Self, Error> {
        let mut code = BTreeMap::new();
        for (address, bytes) in plan.patched_code() {
            // Audit exclusively owns the encodings and patches fixed bridge addresses.
            let native = native::Code::new(bytes).map_err(|_| Error::Host)?;
            code.insert(address, native);
        }
        let callbacks = Arc::new(code.iter().map(|(&key, c)| (key, c.address())).collect());
        Ok(Self {
            code,
            callbacks,
            plan: Some(plan),
            pending_tls: Mutex::new(BTreeMap::new()),
            close_error: None,
            slots: AtomicU64::new(0),
            tls_window: AtomicU64::new(0),
            calls: Arc::new(AtomicU64::new(0)),
        })
    }
    pub fn import_calls(&self) -> u64 {
        self.calls.load(Ordering::Acquire)
    }
    /// Checks Windows nonvolatiles around the host call wrapper. Runs on a worker
    /// with the same TLS, import and cancellation context as [`Self::run`].
    pub fn check_host_preservation(&self, entry: GuestVa) -> Result<(), Error> {
        self.check(entry, [0; 6], &[], 0)
    }
    /// Dedicated OS thread/guarded stack, canonical per-thread TLS, finite audited
    /// guest code and cooperative cancellation. A parent process must still enforce
    /// its own deadline; this function is not a general native-code sandbox.
    pub fn run(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        template: &[u8],
        cancel: Arc<AtomicBool>,
    ) -> Result<u64, Error> {
        self.run_checked(entry, args, template, cancel, None)
    }
    pub fn check_guest_preservation(&self, entry: GuestVa, callback: GuestVa) -> Result<(), Error> {
        self.check(entry, [2, 25, callback.0, 0, 0, 0], &[], 1)
    }
    pub fn check_tls_preservation(&self, entry: GuestVa) -> Result<(), Error> {
        self.check(entry, [0; 6], &42u64.to_le_bytes(), 2)
    }
    /// Runs the sentinel harness in `mode` (see `native::sentinels`). Any
    /// service error or cancellation is reported before the sentinel result.
    fn check(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        template: &[u8],
        mode: u64,
    ) -> Result<(), Error> {
        let cancel = Arc::new(AtomicBool::new(false));
        match self.run_checked(entry, args, template, cancel, Some(mode))? {
            0 => Ok(()),
            _ => Err(Error::Host),
        }
    }
    /// `sentinels` is `None` for a plain call, or the sentinel harness mode.
    fn run_checked(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        template: &[u8],
        cancel: Arc<AtomicBool>,
        sentinels: Option<u64>,
    ) -> Result<u64, Error> {
        let memory = self.plan.as_ref().ok_or(Error::Closed)?.memory();
        self.collect_tls()?;
        if template.len() > 64 {
            return Err(Error::Limit);
        }
        let code = self.code.get(&entry).ok_or(Error::MissingFunction)?;
        let old = self
            .slots
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                if bits == u64::MAX {
                    None
                } else {
                    Some(bits | (1 << bits.trailing_ones()))
                }
            })
            .map_err(|_| Error::Limit)?;
        let slot = old.trailing_ones();
        struct Slot<'a>(&'a AtomicU64, u32, bool);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                if self.2 {
                    self.0.fetch_and(!(1 << self.1), Ordering::Release);
                }
            }
        }
        let mut slot_owner = Slot(&self.slots, slot, true);
        let backing = memory.allocate(64)?;
        // Map this slot's page in the first TLS window, starting from the last
        // one that worked, that no other mapping of this Memory overlaps.
        // Memory::map checks overlap atomically, so it is the allocator.
        let first = self.tls_window.load(Ordering::Relaxed);
        let mut mapped = Err(Error::Memory(nw_memory::Error::Overlap));
        for step in 0..TLS_WINDOWS {
            let window = (first + step) % TLS_WINDOWS;
            let tls = GuestVa(TLS_BASE + window * TLS_WINDOW_BYTES + u64::from(slot) * 4096);
            match ByteRange::new(tls, 64)
                .and_then(|range| memory.map(range, backing, 0, Protection::ReadWrite))
            {
                Ok(mapping) => {
                    self.tls_window.store(window, Ordering::Relaxed);
                    mapped = Ok((tls, mapping));
                    break;
                }
                Err(nw_memory::Error::Overlap) => {}
                Err(error) => {
                    mapped = Err(error.into());
                    break;
                }
            }
        }
        let (tls, mapping) = match mapped {
            Ok(mapped) => mapped,
            Err(error) => {
                memory.free(backing)?;
                return Err(error);
            }
        };
        let result = (|| {
            if !template.is_empty() {
                memory.try_lease(mapping)?.write(tls, template)?;
            }
            let callbacks = self.callbacks.clone();
            std::thread::scope(|scope| {
                let worker = std::thread::Builder::new()
                    .name("guest-fixture".into())
                    .stack_size(1 << 20)
                    .spawn_scoped(scope, move || {
                        if cancel.load(Ordering::Acquire) {
                            return Err(Error::Cancelled);
                        }
                        STATE.with(|cell| {
                            if cell.borrow().is_some() {
                                return Err(Error::Reentry);
                            }
                            *cell.borrow_mut() = Some(State {
                                memory: memory.clone(),
                                tls: mapping,
                                callbacks,
                                cancel,
                                depth: 0,
                                error: None,
                                calls: self.calls.clone(),
                            });
                            // SAFETY: `invoke` and `sentinels` need `code.address()`
                            // to be a `Code` holding a patched translation that stays
                            // live until the call returns. `code` is a `self.code`
                            // entry, so the `code` invariant gives the first part.
                            // `self` is borrowed until this scoped thread is joined,
                            // and closing a `Code` needs the `Runtime` by value.
                            let value = unsafe {
                                match sentinels {
                                    Some(mode) => native::sentinels(code.address(), args[2], mode),
                                    None => native::invoke(code.address(), args),
                                }
                            };
                            let state = cell.borrow_mut().take().ok_or(Error::Reentry)?;
                            if state.cancel.load(Ordering::Acquire) {
                                return Err(Error::Cancelled);
                            }
                            match state.error {
                                Some(error) => Err(error),
                                None => Ok(value),
                            }
                        })
                    })
                    .map_err(|_| Error::Thread)?;
                worker.join().map_err(|_| Error::Thread)?
            })
        })();
        // Cleanup failures invalidate success. No source leases are dropped until
        // the worker and every synchronous callback has finished.
        let mut owner = TlsOwner {
            mapping: Some(mapping),
            backing,
        };
        if let Err(error) = owner.release(memory) {
            // Keep the worker slot reserved until both unmap and free succeed.
            self.pending_tls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(slot, owner);
            slot_owner.2 = false;
            return Err(error);
        }
        result
    }
    /// Retry completed workers' TLS cleanup. Busy keeps ownership and the slot;
    /// at most 64 owners can remain, and new work first retries this queue.
    pub fn collect_tls(&self) -> Result<(), Error> {
        let Some(plan) = &self.plan else {
            return Ok(());
        };
        let mut error = None;
        self.pending_tls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&slot, owner| match owner.release(plan.memory()) {
                Ok(()) => {
                    self.slots.fetch_and(!(1 << slot), Ordering::Release);
                    false
                }
                Err(e) => {
                    error.get_or_insert(e);
                    true
                }
            });
        error.map_or(Ok(()), Err)
    }
    /// Busy/BackingInUse leaves this runtime intact: release external pins or aliases
    /// and retry.
    /// Dropping instead can retain TLS in shared Memory until Memory shutdown.
    /// Native close failure is terminal and remains an error on later calls.
    pub fn close(&mut self) -> Result<(), Error> {
        if let Some(error) = self.close_error {
            return Err(error);
        }
        self.collect_tls()?;
        self.callbacks = Arc::new(BTreeMap::new());
        for (_, code) in std::mem::take(&mut self.code) {
            if code.close().is_err() {
                self.close_error = Some(Error::Host);
            }
        }
        self.plan.take();
        self.close_error.map_or(Ok(()), Err)
    }
}

pub(crate) fn service_address() -> usize {
    nw_exec_service as *const () as usize
}

fn dispatch(operation: u64, x: u64, y: u64) -> Result<u64, Error> {
    // Release the TLS borrow before entering a native callback. Callback depth
    // limits recursion independently of input, including indirect service calls.
    if operation == 2 {
        let address = STATE.with(|cell| {
            let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
            let state = state.as_mut().ok_or(Error::Reentry)?;
            if state.cancel.load(Ordering::Acquire) {
                return Err(Error::Cancelled);
            }
            if state.depth != 0 {
                return Err(Error::Reentry);
            }
            let address = *state
                .callbacks
                .get(&GuestVa(y))
                .ok_or(Error::MissingFunction)?;
            state.depth = 1;
            Ok(address)
        })?;
        // SAFETY: `invoke` needs `address` to be a `Code` holding a patched
        // translation that stays live until the call returns. `address` came
        // from `State::callbacks`, so by its invariant it is a `Runtime::code`
        // entry of a `Runtime` borrowed while `State` is set. `State` is set
        // here: it was read above and only the outer `run_checked` call, which
        // is still waiting for this call, clears it.
        let value = unsafe { native::invoke(address, [x, 0, 0, 0, 0, 0]) };
        STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.depth = 0;
            }
        });
        return value.checked_add(10).ok_or(Error::Range);
    }
    STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
        let state = state.as_mut().ok_or(Error::Reentry)?;
        if state.cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let read = |address| {
            let mut bytes = [0; 8];
            state.memory.read_exact(address, &mut bytes)?;
            Ok::<_, Error>(u64::from_le_bytes(bytes))
        };
        let read_tls = |offset| {
            let mut bytes = [0; 8];
            state
                .memory
                .try_lease_read(state.tls)?
                .read(GuestVa(state.tls.range().start().0 + offset), &mut bytes)?;
            Ok::<_, Error>(u64::from_le_bytes(bytes))
        };
        match operation {
            0 => read_tls(0),
            1 => {
                let mut lease = state.memory.try_lease(state.tls)?;
                let mut bytes = [0; 8];
                lease.read(state.tls.range().start(), &mut bytes)?;
                let value = u64::from_le_bytes(bytes)
                    .checked_add(x)
                    .ok_or(Error::Range)?;
                lease.write(state.tls.range().start(), &value.to_le_bytes())?;
                Ok(value)
            }
            3 => {
                state.memory.write_exact(GuestVa(x), &y.to_le_bytes())?;
                read(GuestVa(x))
            }
            4 => read(GuestVa(x)),
            // Explicit diagnostic operations of the fixture ABI, never title imports.
            5 => panic!("authored import panic probe"),
            6 => {
                while !state.cancel.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(Error::Cancelled)
            }
            7 => read_tls(8), // zero-fill evidence
            8 => {
                let offset = x as i64;
                if !(-64..=-8).contains(&offset) {
                    return Err(Error::Range);
                }
                read_tls((offset + 64) as u64)
            }
            _ => Err(Error::MissingImport),
        }
    })
}

// SAFETY: `no_mangle` needs the symbol to be unique in the linked artifact.
// `nw_exec_service` is defined only here; the workspace builds one `nw-exec`
// (a path dependency, never published), and no linked library uses the
// `nw_exec_` prefix. `nw_exec_tls_load` calls it with this SysV signature.
#[unsafe(no_mangle)]
extern "sysv64" fn nw_exec_service(operation: u64, x: u64, y: u64, _: u64, _: u64, _: u64) -> u64 {
    let result = std::panic::catch_unwind(|| {
        STATE.with(|cell| {
            if let Some(state) = cell.borrow().as_ref() {
                state.calls.fetch_add(1, Ordering::Release);
            }
        });
        dispatch(operation, x, y)
    })
    .unwrap_or(Err(Error::ImportPanic));
    match result {
        Ok(value) => value,
        Err(error) => {
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut()
                    && let Some(state) = state.as_mut()
                {
                    state.error.get_or_insert(error);
                }
            });
            0 // error is sticky and run returns Err, never a successful zero result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tls_access_and_retirement_use_the_original_mapping_identity() {
        let memory = Memory::with_backend(128, nw_memory::Backend::Model);
        let backing = memory.allocate(64).unwrap();
        let range = ByteRange::new(GuestVa(TLS_BASE), 64).unwrap();
        let old = memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        memory.unmap(old).unwrap();
        memory.free(backing).unwrap();
        let fresh = memory.allocate(64).unwrap();
        let replacement = memory.map(range, fresh, 0, Protection::ReadWrite).unwrap();
        memory.write_exact(range.start(), &[9; 64]).unwrap();
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                memory: memory.clone(),
                tls: old,
                callbacks: Arc::new(BTreeMap::new()),
                cancel: Arc::new(AtomicBool::new(false)),
                depth: 0,
                error: None,
                calls: Arc::new(AtomicU64::new(0)),
            })
        });
        for (operation, x) in [(0, 0), (1, 1), (7, 0), (8, (-64i64) as u64)] {
            assert_eq!(
                dispatch(operation, x, 0),
                Err(Error::Memory(nw_memory::Error::StaleMapping))
            );
        }
        STATE.with(|cell| cell.borrow_mut().take());
        let mut owner = TlsOwner {
            mapping: Some(old),
            backing,
        };
        owner.release(&memory).unwrap();
        assert!(owner.mapping.is_none());
        let mut bytes = [0; 64];
        memory.read_exact(range.start(), &mut bytes).unwrap();
        assert_eq!(bytes, [9; 64]);
        memory.unmap(replacement).unwrap();
        memory.free(fresh).unwrap();
    }
}
