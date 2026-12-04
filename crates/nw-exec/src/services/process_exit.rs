//! One contained process's authored Itanium-ABI termination registrations.
use super::{Ret, Service, waits::Handle};
use crate::{
    Error,
    coordinator::{Coordinator, MAX_CALLBACK_DEPTH, MemoryPort, ParticipantId, Reply, Sealed},
};
use nw_memory::GuestVa;
use std::collections::{BTreeMap, BTreeSet};

/// Bound pending registrations independently of guest callback nesting.
pub const MAX_PROCESS_EXIT_CALLBACKS: usize = 256;

#[derive(Clone, Copy)]
struct Entry {
    function: GuestVa,
    context: u64,
    dso: u64,
}

#[derive(Clone, Copy)]
enum Scope {
    Explicit(u64),
    MainReturn(u64),
}

impl Scope {
    fn filter(self) -> u64 {
        match self {
            Self::Explicit(dso) => dso,
            Self::MainReturn(_) => 0,
        }
    }

    fn complete(self) -> Reply {
        match self {
            Self::Explicit(_) => Ret::Void.reply(0),
            Self::MainReturn(value) => Reply::Exit { value },
        }
    }
}

pub(super) struct ProcessExit {
    pub(super) main: Option<(ParticipantId, Handle)>,
    armed: bool,
    main_return_started: bool,
    serial: u64,
    entries: BTreeMap<u64, Entry>,
    by_dso: BTreeMap<u64, BTreeSet<u64>>,
    owner: Option<Handle>,
    scopes: Vec<Scope>,
}

impl ProcessExit {
    pub(super) fn new() -> Self {
        Self {
            main: None,
            armed: false,
            main_return_started: false,
            serial: 0,
            entries: BTreeMap::new(),
            by_dso: BTreeMap::new(),
            owner: None,
            scopes: Vec::with_capacity(MAX_CALLBACK_DEPTH as usize),
        }
    }

    pub(super) fn owns(&self, handle: Handle) -> bool {
        self.owner == Some(handle)
    }

    /// Main has entered its terminal callback sequence. The flag persists
    /// after the final answer while the worker is still retiring.
    pub(super) fn main_return_started(&self) -> bool {
        self.main_return_started
    }

    pub(super) fn register<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        function: GuestVa,
        context: u64,
        dso: u64,
    ) -> Result<(), Error> {
        let reply = Service::CxaExitRegister.signature().ret;
        let serial = self
            .serial
            .checked_add(1)
            .filter(|_| self.entries.len() < MAX_PROCESS_EXIT_CALLBACKS);
        let Some(serial) = serial else {
            // The ABI requires nonzero on failure, with no errno contract.
            return coordinator.respond(sealed, participant, reply.reply(u64::MAX));
        };
        let (main, _) = self.main.ok_or(Error::UnsupportedProfile)?;
        if !self.armed {
            coordinator.call_at_exit(sealed, main)?;
        }
        coordinator.respond(sealed, participant, reply.reply(0))?;
        self.armed = true;
        self.serial = serial;
        self.entries.insert(
            serial,
            Entry {
                function,
                context,
                dso,
            },
        );
        self.by_dso.entry(dso).or_default().insert(serial);
        Ok(())
    }

    pub(super) fn finalize<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        handle: Handle,
        dso: u64,
    ) -> Result<(), Error> {
        self.begin(
            coordinator,
            sealed,
            participant,
            handle,
            Scope::Explicit(dso),
        )
    }

    pub(super) fn main_return<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        handle: Handle,
        value: u64,
    ) -> Result<(), Error> {
        if self.main != Some((participant, handle)) || !self.armed || self.main_return_started {
            return Err(Error::OutOfOrder);
        }
        self.begin(
            coordinator,
            sealed,
            participant,
            handle,
            Scope::MainReturn(value),
        )?;
        self.main_return_started = true;
        Ok(())
    }

    fn begin<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        handle: Handle,
        scope: Scope,
    ) -> Result<(), Error> {
        if self.owner.is_some_and(|owner| owner != handle) {
            return Err(Error::UnsupportedProfile);
        }
        if self.step(coordinator, sealed, participant, scope, true)? {
            self.scopes.push(scope);
            self.owner = Some(handle);
        }
        Ok(())
    }

    pub(super) fn returned<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
    ) -> Result<(), Error> {
        let scope = *self.scopes.last().ok_or(Error::OutOfOrder)?;
        if !self.step(coordinator, sealed, participant, scope, false)? {
            self.scopes.pop();
            if self.scopes.is_empty() {
                self.owner = None;
            }
        }
        Ok(())
    }

    /// True if this sequence issued a callback. Select and validate before
    /// consuming the entry, and remove it before the guest can reenter.
    fn step<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        participant: ParticipantId,
        scope: Scope,
        starts_scope: bool,
    ) -> Result<bool, Error> {
        let serial = match scope.filter() {
            0 => self.entries.last_key_value().map(|(serial, _)| *serial),
            dso => self.by_dso.get(&dso).and_then(|set| set.last().copied()),
        };
        let Some(serial) = serial else {
            coordinator.respond(sealed, participant, scope.complete())?;
            return Ok(false);
        };
        if starts_scope && self.scopes.len() >= MAX_CALLBACK_DEPTH as usize {
            return Err(Error::CallbackDepth);
        }
        let entry = *self.entries.get(&serial).ok_or(Error::Host)?;
        let dso_entries = self.by_dso.get_mut(&entry.dso).ok_or(Error::Host)?;
        if !dso_entries.contains(&serial) {
            return Err(Error::Host);
        }
        coordinator.respond(
            sealed,
            participant,
            Reply::Callback {
                entry: entry.function,
                args: [entry.context, 0, 0, 0, 0, 0],
            },
        )?;
        self.entries.remove(&serial);
        dso_entries.remove(&serial);
        if dso_entries.is_empty() {
            self.by_dso.remove(&entry.dso);
        }
        Ok(true)
    }

    // The normal driver must not succeed if a participant lost its
    // pending finalization protocol. Faults/cancellation retain their cause.
    pub(super) fn check_successful_exit(&self, tag: u64) -> Result<(), Error> {
        let unfinished_main = self.main.is_some_and(|(_, main)| {
            main.raw() == tag && (!self.entries.is_empty() || self.owner.is_some())
        });
        if unfinished_main || self.owner.is_some_and(|handle| handle.raw() == tag) {
            return Err(Error::OutOfOrder);
        }
        Ok(())
    }
}
