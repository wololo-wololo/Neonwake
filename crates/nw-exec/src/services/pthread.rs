//! Bounded opaque pthread attributes. The guest owns an eight-byte handle
//! slot; it never receives a host pointer. See docs/PTHREAD_ADAPTER.md.
use super::{
    Service,
    errno::Errno,
    marshal::checked,
    sync::Objects,
    waits::{Handle, MutexKind},
};
use crate::{
    Error,
    coordinator::{MemoryPort, ServiceAccess},
};
use nw_memory::GuestVa;
use std::collections::{BTreeMap, BTreeSet};

const MAX_ATTRIBUTES: usize = 1024;
const MAX_MUTEXES: usize = 1024;
const MAX_CONDITIONS: usize = 1024;
const MAX_RWLOCKS: usize = 1024;
mod opaque;
mod rwlock;
const FIRST_ATTRIBUTE: u64 = 0x6fff_0000_0000;

pub(super) struct Pthreads {
    attributes: BTreeMap<u64, u32>,
    conditions: BTreeSet<u64>,
    // Every live rwlock is unlocked: no acquiring operation is admitted yet.
    rwlocks: BTreeMap<u64, ()>,
    // Default objects or snapshots of actual pool-backed thread attributes.
    thread_attributes: BTreeMap<u64, Option<super::threads::Snapshot>>,
    next: u64,
    mutexes: BTreeMap<u64, Handle>,
}
impl Pthreads {
    pub(super) fn new() -> Self {
        Self {
            attributes: BTreeMap::new(),
            conditions: BTreeSet::new(),
            rwlocks: BTreeMap::new(),
            thread_attributes: BTreeMap::new(),
            next: FIRST_ATTRIBUTE,
            mutexes: BTreeMap::new(),
        }
    }

    pub(super) fn attribute<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        service: Service,
        slot: u64,
        value: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        if slot == 0 {
            return Ok(Err(Errno::EINVAL));
        }
        let init = service == Service::KernelMutexAttrInit;
        let destroy = service == Service::KernelMutexAttrDestroy;
        let at = GuestVa(slot);
        if checked(access.check(at, 8, init || destroy))?.is_err() {
            return Ok(Err(Errno::EFAULT));
        }
        if init {
            if self.attributes.len() == MAX_ATTRIBUTES {
                return Ok(Err(Errno::ENOMEM));
            }
            let id = self.next;
            let Some(next) = id.checked_add(8) else {
                return Err(Error::Host);
            };
            access.write(at, &id.to_le_bytes())?;
            self.attributes.insert(id, 1); // error-checking, the console default
            self.next = next;
            return Ok(Ok(0));
        }
        // A writable slot need not be readable on every memory backend.
        if checked(access.check(at, 8, false))?.is_err() {
            return Ok(Err(Errno::EFAULT));
        }
        let mut bytes = [0; 8];
        access.read(at, &mut bytes)?;
        let id = u64::from_le_bytes(bytes);
        let Some(kind) = self.attributes.get_mut(&id) else {
            return Ok(Err(Errno::EINVAL));
        };
        match service {
            Service::KernelMutexAttrDestroy => {
                access.write(at, &[0; 8])?;
                self.attributes.remove(&id);
            }
            Service::KernelMutexAttrSetType => {
                let requested = value as u32;
                if !(1..=4).contains(&requested) {
                    return Ok(Err(Errno::EINVAL));
                }
                *kind = requested;
            }
            Service::KernelMutexAttrGetType => {
                if value == 0 || checked(access.check(GuestVa(value), 4, true))?.is_err() {
                    return Ok(Err(Errno::EFAULT));
                }
                access.write(GuestVa(value), &kind.to_le_bytes())?;
            }
            _ => return Err(Error::UnsupportedProfile),
        }
        Ok(Ok(0))
    }
}

fn slot_value<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    slot: u64,
) -> Result<Result<u64, Errno>, Error> {
    if slot == 0 {
        return Ok(Err(Errno::EINVAL));
    }
    if checked(access.check(GuestVa(slot), 8, false))?.is_err() {
        return Ok(Err(Errno::EFAULT));
    }
    let mut bytes = [0; 8];
    access.read(GuestVa(slot), &mut bytes)?;
    Ok(Ok(u64::from_le_bytes(bytes)))
}

impl Pthreads {
    pub(super) fn mutex_init<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        sync: &mut Objects,
        slot: u64,
        attr: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let kind = if attr == 0 {
            1
        } else {
            let id = match slot_value(access, attr)? {
                Ok(id) => id,
                Err(e) => return Ok(Err(e)),
            };
            match self.attributes.get(&id) {
                Some(&kind) => kind,
                None => return Ok(Err(Errno::EINVAL)),
            }
        };
        self.create_mutex(access, sync, slot, kind)
    }
    fn create_mutex<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        sync: &mut Objects,
        slot: u64,
        kind: u32,
    ) -> Result<Result<u64, Errno>, Error> {
        if slot == 0 {
            return Ok(Err(Errno::EINVAL));
        }
        if checked(access.check(GuestVa(slot), 8, true))?.is_err() {
            return Ok(Err(Errno::EFAULT));
        }
        let kind = match kind {
            1 | 4 => MutexKind::ErrorChecking,
            2 => MutexKind::Recursive,
            3 => MutexKind::Normal,
            _ => return Ok(Err(Errno::EINVAL)),
        };
        if self.mutexes.len() >= MAX_MUTEXES {
            return Ok(Err(Errno::ENOMEM));
        }
        let id = self.next;
        let next = id.checked_add(8).ok_or(Error::Host)?;
        let handle = match sync.waits.mutex_with_kind(kind) {
            Ok(h) => h,
            Err(e) => return Ok(Err(super::sync::refused(e)?)),
        };
        if let Err(e) = access.write(GuestVa(slot), &id.to_le_bytes()) {
            sync.undo(handle)?;
            return Err(e);
        }
        self.mutexes.insert(id, handle);
        self.next = next;
        Ok(Ok(0))
    }
    pub(super) fn mutex_handle<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        sync: &mut Objects,
        slot: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let mut id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        if id <= 1 {
            let kind = if id == 0 { 1 } else { 4 };
            if let Err(e) = self.create_mutex(access, sync, slot, kind)? {
                return Ok(Err(e));
            }
            id = match slot_value(access, slot)? {
                Ok(id) => id,
                Err(e) => return Ok(Err(e)),
            };
        }
        Ok(self.mutexes.get(&id).map(|h| h.raw()).ok_or(Errno::EINVAL))
    }
    pub(super) fn mutex_destroy<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        sync: &mut Objects,
        slot: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        if id <= 1 {
            return Ok(Ok(0));
        }
        let Some(&handle) = self.mutexes.get(&id) else {
            return Ok(Err(Errno::EINVAL));
        };
        if checked(access.check(GuestVa(slot), 8, true))?.is_err() {
            return Ok(Err(Errno::EFAULT));
        }
        if let Err(e) = sync.close(handle.raw(), super::waits::Kind::Mutex)? {
            return Ok(Err(e));
        }
        access.write(GuestVa(slot), &2u64.to_le_bytes())?;
        self.mutexes.remove(&id);
        Ok(Ok(0))
    }
}

impl Pthreads {
    pub(super) fn mutex_unlock<P: MemoryPort>(
        &self,
        access: &mut ServiceAccess<'_, P>,
        sync: &mut Objects,
        participant: crate::coordinator::ParticipantId,
        slot: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        if id <= 1 {
            return Ok(Err(Errno::EPERM));
        }
        match self.mutexes.get(&id) {
            Some(handle) => sync.unlock(participant, handle.raw()),
            None => Ok(Err(Errno::EINVAL)),
        }
    }
}

impl Pthreads {
    pub(super) fn cond_broadcast<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        if id == 0 {
            if checked(access.check(GuestVa(slot), 8, true))?.is_err() {
                return Ok(Err(Errno::EFAULT));
            }
            if self.conditions.len() >= MAX_CONDITIONS {
                return Ok(Err(Errno::ENOMEM));
            }
            let id = self.next;
            let next = id.checked_add(8).ok_or(Error::Host)?;
            access.write(GuestVa(slot), &id.to_le_bytes())?;
            self.conditions.insert(id);
            self.next = next;
        } else if !self.conditions.contains(&id) {
            return Ok(Err(Errno::EINVAL));
        }
        // No condition-wait service is admitted by this profile. Thus every
        // registered condition has an empty wait set; future wait support
        // must add atomic mutex release, parking and reacquisition here.
        Ok(Ok(0))
    }
}
