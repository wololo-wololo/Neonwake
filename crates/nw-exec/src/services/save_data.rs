//! Save-data memory providers (#135).
//!
//! Save-data memory is a small per-user, per-slot byte area that the console
//! keeps for an application across runs. These providers implement the
//! subset on which two independent public implementations agree, compared
//! call by call in docs/CONTENT_SAVE_SERVICES_PLAN.md, over the durable host
//! store in [`super::save_store`]. Every sub-path where they disagree ends
//! the session with [`Error::UnsupportedProfile`] instead of a guessed code.
//!
//! Results are the save-data library's own 32-bit codes (0 or a negative
//! `0x809F00xx` value), sign-extended into RAX. Guest records are read and
//! written through the canonical service access, so every CPU or GPU alias
//! of a guest buffer sees one ordered version. A non-null pointer that
//! cannot be accessed ends the session with the memory error, as a native
//! dereference would. A host I/O failure ends it with [`Error::Host`]: no
//! console code is invented for it, and the live slot is unchanged (see
//! [`SaveStore::commit`] for what is on disk). See
//! docs/CONTENT_SAVE_SERVICES.md.
use super::save_store::{Load, MAX_DATA, PARAM_LEN, SaveStore};
use super::{Args, Service, dispatch::int};
use crate::{
    Error,
    coordinator::{MemoryPort, ServiceAccess},
};
use nw_memory::GuestVa;

/// Save-data memory slots per user (ids 0 to 3).
pub const SLOTS: u32 = 4;
/// The most data ranges one set call copies.
pub const MAX_RANGES: u32 = 5;
/// The largest memory size a setup accepts: [`MAX_DATA`].
pub const MAX_MEMORY: u64 = MAX_DATA;
/// Prepared slots at once, across users. One source answers a further
/// setup with a limitation error, the other has no limit: past it, a setup
/// is refused.
pub const MAX_PREPARED: usize = 4;
/// Total prepared memory, a double-buffered slot counting twice. The same
/// source bounds it; past it, a setup is refused.
pub const MAX_TOTAL: u64 = MAX_DATA;
/// Table entries, stale markers included; past it, a setup is refused.
pub const MAX_ENTRIES: usize = 64;
/// Bytes of the setup result record.
const RESULT_LEN: usize = 24;

/// Save-data result codes.
pub mod code {
    /// A null record pointer.
    pub const PARAMETER: u32 = 0x809F_0000;
    /// A stored slot failed its integrity checks.
    pub const BROKEN: u32 = 0x809F_000F;
    /// Get or set of a slot that no setup has prepared.
    pub const MEMORY_NOT_READY: u32 = 0x809F_0012;
}

/// Option bit 0: a parameter record is kept with the data.
pub const OPTION_SET_PARAM: u32 = 1;
/// Option bit 1: double buffering; the slot counts twice towards
/// [`MAX_TOTAL`].
pub const OPTION_DOUBLE_BUFFER: u32 = 2;
/// Byte offset of the mtime word in the parameter record.
const MTIME: usize = 1288;
/// Bytes of the setup record up to and including the slot id.
const SETUP_LEN: usize = 44;
/// Bytes of the get record up to and including the slot id.
const GET_LEN: usize = 36;
/// Bytes of the set record up to and including the slot id.
const SET_LEN: usize = 40;
/// Bytes of a data range record that are read: buffer, size, offset.
const RANGE_LEN: usize = 24;
/// Stride between data range records.
const RANGE_STRIDE: u64 = 64;

/// One prepared slot.
struct Slot {
    user: u32,
    slot: u32,
    option: u32,
    data: Vec<u8>,
    /// The parameter record, when one is known: stored, or given at setup.
    param: Option<Box<[u8; PARAM_LEN]>>,
    /// Prepared before the last terminate; the sources disagree on what a
    /// later get or set sees, so it is refused. Its data is released.
    stale: bool,
}
impl Slot {
    /// What the slot counts towards [`MAX_TOTAL`]; 0 once stale.
    fn cost(&self) -> u64 {
        match (self.stale, self.option & OPTION_DOUBLE_BUFFER != 0) {
            (true, _) => 0,
            (false, false) => self.data.len() as u64,
            (false, true) => 2 * self.data.len() as u64,
        }
    }
}

/// The save-data memory state of one dispatcher.
pub(super) struct SaveMemory {
    store: Option<SaveStore>,
    initialized: bool,
    slots: Vec<Slot>,
}

fn address(args: &Args, i: usize) -> Result<u64, Error> {
    int(args, i).map(|v| v as u64)
}
fn u32_at(record: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]])
}
fn u64_at(record: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&record[at..at + 8]);
    u64::from_le_bytes(word)
}
/// The checked (user, slot) of a record: a negative user or a slot above 3
/// is a sub-path the sources answer differently.
fn identity(user: u32, slot: u32) -> Result<(u32, u32), Error> {
    if (user as i32) < 0 || slot >= SLOTS {
        return Err(Error::UnsupportedProfile);
    }
    Ok((user, slot))
}
/// A data range `{ buffer, size, offset }` inside `len` bytes, else refused.
fn range(record: &[u8; RANGE_LEN], len: usize) -> Result<(u64, usize, usize), Error> {
    let (buffer, size, offset) = (u64_at(record, 0), u64_at(record, 8), u64_at(record, 16));
    let offset = i64::from_le_bytes(offset.to_le_bytes());
    let len = len as u64;
    match u64::try_from(offset) {
        Ok(offset) if buffer != 0 && offset <= len && size <= len - offset => {
            Ok((buffer, size as usize, offset as usize))
        }
        _ => Err(Error::UnsupportedProfile),
    }
}
fn read_param<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: u64,
) -> Result<Box<[u8; PARAM_LEN]>, Error> {
    let mut record = Box::new([0u8; PARAM_LEN]);
    access.read(GuestVa(at), &mut record[..])?;
    Ok(record)
}

impl SaveMemory {
    pub(super) const fn new() -> Self {
        Self {
            store: None,
            initialized: false,
            slots: Vec::new(),
        }
    }
    /// Attaches the host store; `false` if one is already attached.
    pub(super) fn install(&mut self, store: SaveStore) -> bool {
        if self.store.is_some() {
            return false;
        }
        self.store = Some(store);
        true
    }
    /// (initialized, prepared slots that are not stale).
    pub(super) fn live(&self) -> (bool, usize) {
        (
            self.initialized,
            self.slots.iter().filter(|s| !s.stale).count(),
        )
    }
    /// Host bytes held for slot data and parameters.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.slots
            .iter()
            .map(|s| s.data.len() + s.param.as_ref().map_or(0, |_| PARAM_LEN))
            .sum()
    }
    fn find(&self, user: u32, slot: u32) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.user == user && s.slot == slot)
    }
    /// The prepared, non-stale slot for a get or set; MEMORY_NOT_READY when
    /// none was prepared.
    fn prepared(&self, user: u32, slot: u32) -> Result<Result<usize, u32>, Error> {
        match self.find(user, slot) {
            None => Ok(Err(code::MEMORY_NOT_READY)),
            Some(i) if self.slots[i].stale => Err(Error::UnsupportedProfile),
            Some(i) => Ok(Ok(i)),
        }
    }

    /// Answers one save-data call with its raw 32-bit result. Initialize and
    /// terminate are O(slots); setup is O(n) in the stored size; get is O(n)
    /// in the bytes copied out; set is O(m + r) for an m-byte slot and r
    /// copied bytes, plus one durable commit of the m-byte image.
    pub(super) fn call<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        service: Service,
        args: &Args,
    ) -> Result<u32, Error> {
        if service == Service::SaveDataInitialize {
            // The parameter is not interpreted; a repeat is not an error.
            self.initialized = true;
            return Ok(0);
        }
        // Calls before initialization, and a terminate without one, are
        // answered differently by the sources.
        if !self.initialized {
            return Err(Error::UnsupportedProfile);
        }
        match service {
            Service::SaveDataTerminate => {
                self.initialized = false;
                for slot in &mut self.slots {
                    slot.stale = true;
                    slot.data = Vec::new();
                    slot.param = None;
                }
                Ok(0)
            }
            Service::SaveDataMemorySetup => self.setup(access, args),
            Service::SaveDataMemoryGet => self.get(access, args),
            Service::SaveDataMemorySet => self.set(access, args),
            _ => Err(Error::Host),
        }
    }

    fn setup<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        args: &Args,
    ) -> Result<u32, Error> {
        let (at, result) = (address(args, 0)?, address(args, 1)?);
        if at == 0 {
            return Ok(code::PARAMETER);
        }
        let mut record = [0u8; SETUP_LEN];
        access.read(GuestVa(at), &mut record)?;
        let option = u32_at(&record, 0);
        let (user, slot) = identity(u32_at(&record, 4), u32_at(&record, 40))?;
        let size = u64_at(&record, 8);
        let init_param = u64_at(&record, 24);
        if option & !(OPTION_SET_PARAM | OPTION_DOUBLE_BUFFER) != 0
            || size == 0
            || size > MAX_MEMORY
            || (init_param != 0 && option & OPTION_SET_PARAM == 0)
        {
            return Err(Error::UnsupportedProfile);
        }
        // A second setup of a live slot: one source refuses, one resets.
        let replaced = self.find(user, slot);
        if replaced.is_some_and(|i| !self.slots[i].stale) {
            return Err(Error::UnsupportedProfile);
        }
        // The prepared count and total size limits of one source; the other
        // has none, so a setup past them is refused.
        let cost = if option & OPTION_DOUBLE_BUFFER != 0 {
            2 * size
        } else {
            size
        };
        let total: u64 = self.slots.iter().map(Slot::cost).sum();
        if self.live().1 >= MAX_PREPARED
            || total + cost > MAX_TOTAL
            || (replaced.is_none() && self.slots.len() >= MAX_ENTRIES)
        {
            return Err(Error::UnsupportedProfile);
        }
        let store = self.store.as_ref().ok_or(Error::UnsupportedProfile)?;
        // The initial icon is not stored; get and set refuse icons.
        let initial = match init_param {
            0 => None,
            at => Some(read_param(access, at)?),
        };
        let (data, param, existed) = match store.load(user, slot).map_err(|_| Error::Host)? {
            Load::Broken => return Ok(code::BROKEN),
            Load::Absent => {
                let mut data = Vec::new();
                data.try_reserve_exact(size as usize)
                    .map_err(|_| Error::Host)?;
                data.resize(size as usize, 0);
                let param = initial.map(|mut p| {
                    p[MTIME..MTIME + 8].fill(0);
                    p
                });
                (data, param, 0)
            }
            Load::Present { mut data, param } => {
                let existed = data.len() as u64;
                // Truncating stored data would lose it.
                if existed > size {
                    return Err(Error::UnsupportedProfile);
                }
                data.try_reserve_exact((size - existed) as usize)
                    .map_err(|_| Error::Host)?;
                data.resize(size as usize, 0);
                (data, param, existed)
            }
        };
        if result != 0 {
            // The stored length, then zeroed reserved bytes.
            let mut out = [0u8; RESULT_LEN];
            out[..8].copy_from_slice(&existed.to_le_bytes());
            access.write(GuestVa(result), &out)?;
        }
        let prepared = Slot {
            user,
            slot,
            option,
            data,
            param,
            stale: false,
        };
        match replaced {
            Some(i) => self.slots[i] = prepared,
            None => self.slots.push(prepared),
        }
        Ok(0)
    }

    fn get<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        args: &Args,
    ) -> Result<u32, Error> {
        let at = address(args, 0)?;
        if at == 0 {
            return Ok(code::PARAMETER);
        }
        let mut record = [0u8; GET_LEN];
        access.read(GuestVa(at), &mut record)?;
        let (user, slot) = identity(u32_at(&record, 0), u32_at(&record, 32))?;
        let (data_at, param_at, icon_at) =
            (u64_at(&record, 8), u64_at(&record, 16), u64_at(&record, 24));
        let i = match self.prepared(user, slot)? {
            Ok(i) => i,
            Err(code) => return Ok(code),
        };
        let slot = &self.slots[i];
        if icon_at != 0
            || (param_at != 0 && (slot.option & OPTION_SET_PARAM == 0 || slot.param.is_none()))
        {
            return Err(Error::UnsupportedProfile);
        }
        let data_write = if data_at != 0 {
            let mut range_record = [0u8; RANGE_LEN];
            access.read(GuestVa(data_at), &mut range_record)?;
            let (buffer, size, offset) = range(&range_record, slot.data.len())?;
            // An empty range copies nothing and touches no guest page.
            if size != 0 {
                access.check(GuestVa(buffer), size, true)?;
                Some((buffer, offset, size))
            } else {
                None
            }
        } else {
            None
        };
        let param_write = slot.param.as_deref().filter(|_| param_at != 0);
        if param_write.is_some() {
            access.check(GuestVa(param_at), PARAM_LEN, true)?;
        }
        if let Some((buffer, offset, size)) = data_write {
            access.write(GuestVa(buffer), &slot.data[offset..offset + size])?;
        }
        if let Some(param) = param_write {
            access.write(GuestVa(param_at), param)?;
        }
        Ok(0)
    }

    fn set<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        args: &Args,
    ) -> Result<u32, Error> {
        let at = address(args, 0)?;
        if at == 0 {
            return Ok(code::PARAMETER);
        }
        let mut record = [0u8; SET_LEN];
        access.read(GuestVa(at), &mut record)?;
        let (user, slot) = identity(u32_at(&record, 0), u32_at(&record, 36))?;
        let (data_at, param_at, icon_at) =
            (u64_at(&record, 8), u64_at(&record, 16), u64_at(&record, 24));
        // A data pointer with a zero count is one range in both sources.
        // A bad count is checked before the slot lookup, as in the source
        // that checks it at all.
        let count = match (data_at, u32_at(&record, 32)) {
            (0, 0) => 0,
            (0, _) => return Err(Error::UnsupportedProfile),
            (_, 0) => 1,
            (_, n) if n > MAX_RANGES => return Err(Error::UnsupportedProfile),
            (_, n) => n,
        };
        let i = match self.prepared(user, slot)? {
            Ok(i) => i,
            Err(code) => return Ok(code),
        };
        let current = &self.slots[i];
        if icon_at != 0 || (param_at != 0 && current.option & OPTION_SET_PARAM == 0) {
            return Err(Error::UnsupportedProfile);
        }
        // Every range is checked before any byte changes.
        let mut ranges = [(0u64, 0usize, 0usize); MAX_RANGES as usize];
        for (k, entry) in ranges.iter_mut().take(count as usize).enumerate() {
            let mut range_record = [0u8; RANGE_LEN];
            let at = data_at
                .checked_add(k as u64 * RANGE_STRIDE)
                .ok_or(Error::UnsupportedProfile)?;
            access.read(GuestVa(at), &mut range_record)?;
            *entry = range(&range_record, current.data.len())?;
        }
        let new_param = match param_at {
            0 => None,
            at => Some(read_param(access, at)?),
        };
        if count == 0 && new_param.is_none() {
            return Ok(0);
        }
        // The complete new image is built aside and committed durably
        // before the live slot changes.
        let mut data = Vec::new();
        data.try_reserve_exact(current.data.len())
            .map_err(|_| Error::Host)?;
        data.extend_from_slice(&current.data);
        for &(buffer, size, offset) in &ranges[..count as usize] {
            if size != 0 {
                access.read(GuestVa(buffer), &mut data[offset..offset + size])?;
            }
        }
        let store = self.store.as_ref().ok_or(Error::UnsupportedProfile)?;
        let mut param = new_param.or_else(|| current.param.clone());
        if let Some(param) = param.as_deref_mut() {
            param[MTIME..MTIME + 8].copy_from_slice(&store.now().to_le_bytes());
        }
        store
            .commit(user, slot, &data, param.as_deref())
            .map_err(|_| Error::Host)?;
        let current = &mut self.slots[i];
        current.data = data;
        current.param = param;
        Ok(0)
    }
}

#[cfg(test)]
#[path = "save_data_tests.rs"]
mod tests;
