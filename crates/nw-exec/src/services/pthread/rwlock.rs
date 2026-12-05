//! Default opaque reader/writer-lock lifecycle. Acquisition remains unbound.
use super::*;
impl Pthreads {
    pub(in crate::services) fn rwlock_init<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
        attributes: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        if attributes != 0 {
            return Err(Error::UnsupportedProfile);
        }
        super::opaque::create(access, slot, &mut self.rwlocks, &mut self.next, MAX_RWLOCKS)
    }

    pub(in crate::services) fn rwlock_destroy<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        slot: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        super::opaque::destroy(access, slot, &mut self.rwlocks, 1, true)
    }
}
