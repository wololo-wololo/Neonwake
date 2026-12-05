//! Checked lifecycle for opaque default objects with no admitted mutation.
use super::*;

pub(super) fn create<P: MemoryPort, T: Default>(
    access: &mut ServiceAccess<'_, P>,
    slot: u64,
    objects: &mut BTreeMap<u64, T>,
    next: &mut u64,
    cap: usize,
) -> Result<Result<u64, Errno>, Error> {
    if slot == 0 {
        return Ok(Err(Errno::EINVAL));
    }
    if checked(access.check(GuestVa(slot), 8, true))?.is_err() {
        return Ok(Err(Errno::EFAULT));
    }
    if objects.len() >= cap {
        return Ok(Err(Errno::ENOMEM));
    }
    let id = *next;
    let after = id.checked_add(8).ok_or(Error::Host)?;
    access.write(GuestVa(slot), &id.to_le_bytes())?;
    objects.insert(id, T::default());
    *next = after;
    Ok(Ok(0))
}

pub(super) fn destroy<P: MemoryPort, T>(
    access: &mut ServiceAccess<'_, P>,
    slot: u64,
    objects: &mut BTreeMap<u64, T>,
    destroyed: u64,
    static_zero: bool,
) -> Result<Result<u64, Errno>, Error> {
    let id = match slot_value(access, slot)? {
        Ok(id) => id,
        Err(e) => return Ok(Err(e)),
    };
    if id == 0 && static_zero {
        return Ok(Ok(0));
    }
    if !objects.contains_key(&id) {
        return Ok(Err(Errno::EINVAL));
    }
    if checked(access.check(GuestVa(slot), 8, true))?.is_err() {
        return Ok(Err(Errno::EFAULT));
    }
    access.write(GuestVa(slot), &destroyed.to_le_bytes())?;
    objects.remove(&id);
    Ok(Ok(0))
}

impl Pthreads {
    pub(in crate::services) fn thread_attribute_affinity<P: MemoryPort>(
        &self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
        output: u64,
        default: Option<crate::coordinator::CpuTopology>,
    ) -> Result<Result<u64, Errno>, Error> {
        let id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        let Some(record) = self.thread_attributes.get(&id) else {
            return Ok(Err(Errno::EINVAL));
        };
        if output == 0 {
            return Ok(Err(Errno::EINVAL));
        }
        if checked(access.check(GuestVa(output), 8, true))?.is_err() {
            return Ok(Err(Errno::EFAULT));
        }
        let topology = match record {
            Some(snapshot) => snapshot.affinity,
            None => default,
        }
        .ok_or(Error::UnsupportedProfile)?;
        access.write(GuestVa(output), &topology.mask().to_le_bytes())?;
        Ok(Ok(0))
    }

    pub(in crate::services) fn thread_attribute<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
        init: bool,
    ) -> Result<Result<u64, Errno>, Error> {
        if init {
            create(
                access,
                slot,
                &mut self.thread_attributes,
                &mut self.next,
                MAX_ATTRIBUTES,
            )
        } else {
            destroy(access, slot, &mut self.thread_attributes, 0, false)
        }
    }
}

impl Pthreads {
    pub(in crate::services) fn thread_attribute_get<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
        snapshot: super::super::threads::Snapshot,
    ) -> Result<Result<u64, Errno>, Error> {
        let id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        let Some(record) = self.thread_attributes.get_mut(&id) else {
            return Ok(Err(Errno::EINVAL));
        };
        *record = Some(snapshot);
        Ok(Ok(0))
    }
    pub(in crate::services) fn thread_attribute_stack<P: MemoryPort>(
        &self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
        address: u64,
        size: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let id = match slot_value(access, slot)? {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        let Some(record) = self.thread_attributes.get(&id) else {
            return Ok(Err(Errno::EINVAL));
        };
        let snapshot = record.ok_or(Error::UnsupportedProfile)?;
        if address == 0 || size == 0 {
            return Ok(Err(Errno::EINVAL));
        }
        for at in [address, size] {
            if checked(access.check(GuestVa(at), 8, true))?.is_err() {
                return Ok(Err(Errno::EFAULT));
            }
        }
        access.write(GuestVa(address), &snapshot.stack.start().0.to_le_bytes())?;
        access.write(GuestVa(size), &snapshot.stack.len().to_le_bytes())?;
        Ok(Ok(0))
    }
}
