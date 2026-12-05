//! Checked provider: no native pointers, driver calls or waiting for owners.
use super::{AddressMode, Error, MemoryPort, PortKind, QuiescedEpoch, StackFrameClaim};
use nw_memory::{BackingId, CpuEpoch, GuestVa, MAX_CPU_EPOCH_MAPPINGS, MappingSnapshot, Memory};
use std::sync::Arc;

enum State {
    Idle,
    Frozen,
    Active(CpuEpoch),
    Sealed { epoch: u64, lent: bool },
    Editing,
    Closed,
}

/// The real checked provider over canonical CPU epochs, on Model or Host storage.
///
/// CPU writes seal once per writable backing; every alias retains its own extent
/// and permissions. Services use the existing complete-range checked copies.
/// This API grants no native pointer and rejects exact-native execution.
pub struct CheckedCanonicalPort {
    memory: Memory,
    space: Option<Arc<MappingSnapshot>>,
    state: State,
    mode: AddressMode,
    native: Option<nw_memory::NativeMappings>,
}

impl CheckedCanonicalPort {
    pub(super) fn native_counts(&self) -> Option<nw_memory::NativeCounts> {
        match &self.state {
            State::Active(epoch) => epoch.native_counts(),
            _ => self.native.as_ref().and_then(|n| n.counts()),
        }
    }
    #[cfg(feature = "gpu")]
    pub(super) fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn new(memory: Memory) -> Self {
        Self {
            memory,
            space: None,
            state: State::Idle,
            mode: AddressMode::CheckedTranslated,
            native: None,
        }
    }

    /// Real exact-address section aliases. Every scalar operand is still checked;
    /// this does not authorize unchecked guest instructions or host-stack use.
    pub fn native(memory: Memory) -> Self {
        Self {
            mode: AddressMode::ExactNative,
            ..Self::new(memory)
        }
    }

    fn acquire(&mut self) -> Result<CpuEpoch, Error> {
        let mut epoch = self.memory.begin_cpu_epoch(self.snapshot()?)?;
        if self.mode == AddressMode::ExactNative {
            if let Some(native) = self.native.take() {
                epoch.attach_native(native)?;
            } else {
                epoch.enable_native()?;
            }
        }
        Ok(epoch)
    }

    fn snapshot(&self) -> Result<&Arc<MappingSnapshot>, Error> {
        self.space.as_ref().ok_or(Error::OutOfOrder)
    }

    fn sealed(&self, epoch: u64, expected_lent: bool) -> Result<(), Error> {
        match self.state {
            State::Sealed {
                epoch: current,
                lent,
            } if lent == expected_lent => {
                if current != epoch {
                    Err(Error::StaleCapability)
                } else {
                    Ok(())
                }
            }
            State::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        }
    }

    fn access(&self, identity: u64) -> Result<Option<&CpuEpoch>, Error> {
        match &self.state {
            State::Active(epoch) => {
                if identity != epoch.identity() {
                    return Err(Error::StaleCapability);
                }
                Ok(Some(epoch))
            }
            State::Sealed { .. } => {
                self.sealed(identity, true)?;
                Ok(None)
            }
            State::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        }
    }

    pub(super) fn terminal(&mut self) {
        // All access is synchronous and pointer-free. Closing Memory precedes
        // dropping the epoch; no unfinished copy can outlive &mut self.
        let _ = self.memory.shutdown();
        self.state = State::Closed;
    }

    pub(super) fn begin_edit(&mut self, epoch: u64) -> Result<Memory, Error> {
        self.sealed(epoch, false)?;
        self.state = State::Editing;
        if let Some(native) = self.native.take() {
            native.close()?;
        }
        self.space = None;
        Ok(self.memory.clone())
    }

    pub(super) fn end_edit(&mut self) -> Result<u64, Error> {
        if !matches!(self.state, State::Editing) {
            return Err(Error::OutOfOrder);
        }
        let space = Arc::new(self.memory.snapshot_mappings(MAX_CPU_EPOCH_MAPPINGS)?);
        let identity = space.version();
        self.space = Some(space);
        self.state = State::Sealed {
            epoch: identity,
            lent: false,
        };
        Ok(identity)
    }

    fn finish_copy(&mut self, result: Result<(), nw_memory::Error>) -> Result<(), Error> {
        if let Err(error) = result {
            // Range/permission errors were preflighted; Busy is a clean failure
            // of ordinary service-copy admission. Storage failure is terminal.
            if error != nw_memory::Error::Busy {
                self.terminal();
            }
            return Err(error.into());
        }
        Ok(())
    }
}

impl MemoryPort for CheckedCanonicalPort {
    #[cfg(all(windows, target_arch = "x86_64"))]
    fn run_native_block(
        &mut self,
        identity: u64,
        process: &mut nw_host::worker::native::BlockProcess,
        block: &nw_host::native::block::Block,
        registers: nw_host::worker::native::Registers,
        timeout: std::time::Duration,
    ) -> Result<nw_host::worker::native::Registers, Error> {
        match &mut self.state {
            State::Active(epoch) if epoch.identity() == identity => epoch
                .run_native_block(process, block, registers, timeout)
                .map_err(Into::into),
            _ => Err(Error::StaleCapability),
        }
    }
    fn kind(&self) -> PortKind {
        if self.mode == AddressMode::ExactNative {
            PortKind::NativeCanonical
        } else {
            PortKind::CheckedCanonical
        }
    }

    fn service_edits(&self) -> bool {
        self.mode == AddressMode::CheckedTranslated
    }

    fn begin_service_edit(&mut self, epoch: u64) -> Result<Memory, Error> {
        if !self.service_edits() {
            return Err(Error::UnsupportedProfile);
        }
        self.begin_edit(epoch)
    }

    fn end_service_edit(&mut self) -> Result<u64, Error> {
        self.end_edit()
    }

    fn fail_service_edit(&mut self) {
        self.terminal();
    }

    fn check_memory(&self, memory: &Memory) -> Result<(), Error> {
        if self.memory.same_address_space(memory) {
            Ok(())
        } else {
            Err(Error::StaleCapability)
        }
    }

    fn prepare_address_space(&mut self, mode: AddressMode) -> Result<u64, Error> {
        match self.state {
            State::Idle => {}
            State::Closed => return Err(Error::Closed),
            _ => return Err(Error::OutOfOrder),
        }
        if mode != self.mode {
            return Err(Error::UnsupportedProfile);
        }
        let snapshot = Arc::new(self.memory.snapshot_mappings(MAX_CPU_EPOCH_MAPPINGS)?);
        let identity = snapshot.version();
        self.space = Some(snapshot);
        self.state = State::Frozen;
        Ok(identity)
    }

    fn begin_cpu_epoch(&mut self, space: u64) -> Result<u64, Error> {
        match self.state {
            State::Frozen => {}
            State::Closed => return Err(Error::Closed),
            _ => return Err(Error::OutOfOrder),
        }
        if self.snapshot()?.version() != space {
            return Err(Error::StaleCapability);
        }
        let epoch = self.acquire()?;
        let identity = epoch.identity();
        self.state = State::Active(epoch);
        Ok(identity)
    }

    fn check(&self, epoch: u64, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        match self.access(epoch)? {
            Some(epoch) => Ok(epoch.check(address, len, write)?),
            None => Ok(self.snapshot()?.check_access(address, len, write)?),
        }
    }
    fn ranges_overlap(
        &self,
        epoch: u64,
        a: nw_memory::ByteRange,
        b: nw_memory::ByteRange,
    ) -> Result<bool, Error> {
        self.access(epoch)?;
        Ok(self.snapshot()?.overlaps(a, b)?)
    }
    fn range_has_aliases(&self, epoch: u64, range: nw_memory::ByteRange) -> Result<bool, Error> {
        self.access(epoch)?;
        Ok(self.snapshot()?.range_has_aliases(range)?)
    }
    fn copy_backwards(
        &self,
        epoch: u64,
        src: nw_memory::ByteRange,
        dst: nw_memory::ByteRange,
    ) -> Result<bool, Error> {
        self.access(epoch)?;
        self.snapshot()?
            .copy_backwards(src, dst)?
            .ok_or(Error::UnsupportedProfile)
    }

    fn read(&mut self, epoch: u64, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        self.check(epoch, address, out.len(), false)?;
        let result = match &mut self.state {
            State::Active(epoch) => epoch.read(address, out),
            _ => self.memory.read_exact(address, out),
        };
        self.finish_copy(result)
    }

    fn write(&mut self, epoch: u64, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.check(epoch, address, bytes.len(), true)?;
        let result = match &mut self.state {
            State::Active(epoch) => epoch.write(address, bytes),
            _ => self.memory.write_exact(address, bytes),
        };
        self.finish_copy(result)
    }

    fn atomic(
        &mut self,
        identity: u64,
        address: GuestVa,
        width: usize,
        op: super::AtomicOp,
    ) -> Result<u64, Error> {
        if !matches!(width, 1 | 2 | 4 | 8) || !address.0.is_multiple_of(width as u64) {
            return Err(Error::UnsupportedProfile);
        }
        self.access(identity)?
            .ok_or(Error::OutOfOrder)?
            .check(address, width, true)?;
        let mut bytes = [0; 8];
        self.read(identity, address, &mut bytes[..width])?;
        let old = u64::from_le_bytes(bytes);
        let value = match op {
            super::AtomicOp::Exchange(value) => value,
            super::AtomicOp::Add(value) => old.wrapping_add(value),
            super::AtomicOp::CompareExchange {
                expected,
                replacement,
            } => {
                let mask = u64::MAX >> (64 - width * 8);
                if old != expected & mask {
                    return Ok(old);
                }
                replacement
            }
        };
        self.write(identity, address, &value.to_le_bytes()[..width])?;
        Ok(old)
    }

    fn compare_exchange128(
        &mut self,
        identity: u64,
        address: GuestVa,
        expected: u128,
        replacement: u128,
    ) -> Result<u128, Error> {
        if !address.0.is_multiple_of(16) {
            return Err(Error::Range);
        }
        self.access(identity)?
            .ok_or(Error::OutOfOrder)?
            .check(address, 16, true)?;
        let mut bytes = [0; 16];
        self.read(identity, address, &mut bytes)?;
        let old = u128::from_le_bytes(bytes);
        // CMPXCHG16B has a write cycle even when comparison fails.
        let value = if old == expected { replacement } else { old };
        self.write(identity, address, &value.to_le_bytes())?;
        Ok(old)
    }

    fn claim_stack_frame(&self, identity: u64, address: GuestVa) -> Result<StackFrameClaim, Error> {
        let epoch = self.access(identity)?.ok_or(Error::OutOfOrder)?;
        epoch.check(address, 16, true)?;
        let info = self.snapshot()?.mapping_at(address)?;
        let offset = info.offset as u64 + (address.0 - info.mapping.range().start().0);
        StackFrameClaim::new(info.backing, offset)
    }

    fn seal_cpu_epoch(&mut self, quiesced: &QuiescedEpoch) -> Result<Vec<(BackingId, u64)>, Error> {
        self.access(quiesced.epoch())?.ok_or(Error::OutOfOrder)?;
        let State::Active(epoch) = std::mem::replace(&mut self.state, State::Closed) else {
            unreachable!("active epoch checked above")
        };
        let seal = epoch.seal_retaining_native()?;
        self.native = seal.native;
        self.state = State::Sealed {
            epoch: quiesced.epoch(),
            lent: false,
        };
        Ok(seal.versions)
    }

    fn lend_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        self.sealed(epoch, false)?;
        self.state = State::Sealed { epoch, lent: true };
        Ok(())
    }

    fn release_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        self.sealed(epoch, true)?;
        self.state = State::Sealed { epoch, lent: false };
        Ok(())
    }

    fn resume_cpu_epoch(&mut self, epoch: u64) -> Result<u64, Error> {
        self.sealed(epoch, false)?;
        let next = self.acquire()?;
        let identity = next.identity();
        self.state = State::Active(next);
        Ok(identity)
    }

    fn close(&mut self, epoch: u64) -> Result<(), Error> {
        self.sealed(epoch, false)?;
        self.state = State::Closed;
        if let Some(native) = self.native.take() {
            native.close()?;
        }
        self.space = None;
        Ok(())
    }
}
