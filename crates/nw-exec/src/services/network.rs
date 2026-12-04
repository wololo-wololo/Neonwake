//! Offline network and online-identity providers (#138).
//!
//! The emulated console has no network connection and no signed-in online
//! account. These providers answer as such a console does, from public
//! sources graded in docs/NETWORK_SERVICES_PLAN.md: connection state is
//! *disconnected*, account state is *signed out*, and every request for an
//! online identity, reachability, authorization code or token finishes with
//! the signed-out result. Nothing here opens a host socket, invents an
//! identity or reports a network operation that did not happen.
//!
//! Results are the console libraries' own 32-bit result codes (0 or a
//! negative `0x8xxxxxxx` value), not negated errno values. Requests,
//! registrations and their tables are local bookkeeping with fixed caps; no
//! call blocks, allocates or waits. A sub-path whose offline result is not
//! verified ends the session with [`Error::UnsupportedProfile`] instead of a
//! guessed code. A non-null guest pointer that cannot be read or written ends
//! the session as a native dereference would; no code is invented for it.
//! See docs/NETWORK_SERVICES.md for the contract and its sources.
use super::{Args, Service, dispatch::int};
use crate::{
    Error,
    coordinator::{MemoryPort, ServiceAccess},
};
use nw_memory::GuestVa;

/// Connection-state callback slots.
pub const NET_CALLBACKS: usize = 8;
/// Live online-identity requests.
pub const NP_REQUESTS: usize = 32;
/// Live authorization requests.
pub const AUTH_REQUESTS: usize = 16;

/// Connection-state results.
pub mod net {
    /// A null output pointer.
    pub const INVALID_ADDR: u32 = 0x8041_2107;
    /// An information code outside 1 to 21.
    pub const INVALID_CODE: u32 = 0x8041_2106;
    /// The console is not connected.
    pub const NOT_CONNECTED: u32 = 0x8041_2108;
    /// Every callback slot is taken.
    pub const CALLBACK_MAX: u32 = 0x8041_2103;
    /// A callback id outside the slot range.
    pub const INVALID_ID: u32 = 0x8041_2105;
    /// A callback id whose slot is empty.
    pub const ID_NOT_FOUND: u32 = 0x8041_2104;
    /// The only connection state offline.
    pub const STATE_DISCONNECTED: u32 = 0;
}
/// Online-identity results.
pub mod np {
    /// A null pointer, user id `-1`, or a request that cannot take the call.
    pub const INVALID_ARGUMENT: u32 = 0x8055_0003;
    /// No online account is signed in.
    pub const SIGNED_OUT: u32 = 0x8055_0006;
    /// A parameter structure whose size word does not match the expected size.
    pub const INVALID_SIZE: u32 = 0x8055_0011;
    /// The request was aborted before a data call consumed it.
    pub const ABORTED: u32 = 0x8055_0012;
    /// Every online-identity request slot is in use.
    pub const REQUEST_MAX: u32 = 0x8055_0013;
    /// No live online-identity request has this id.
    pub const REQUEST_NOT_FOUND: u32 = 0x8055_0014;
    /// A poll of a request that has not finished: unused or aborted.
    pub const INVALID_ID: u32 = 0x8055_0015;
    /// The only account state offline.
    pub const STATE_SIGNED_OUT: u32 = 1;
    /// The first identity request id.
    pub const REQUEST_BASE: u32 = 0x2000_0001;
    /// The size word of an asynchronous request parameter.
    pub const REQUEST_PARAM_SIZE: u64 = 0x18;
}
/// Authorization results. A signed-out console answers with [`np::SIGNED_OUT`].
pub mod auth {
    /// A null pointer, user id `-1`, a request id of 0 or below, or a request
    /// that cannot take the call.
    pub const INVALID_ARGUMENT: u32 = 0x8055_0301;
    /// A parameter structure whose size word does not match the expected size.
    pub const INVALID_SIZE: u32 = 0x8055_0302;
    /// The authorization request was aborted before a data call consumed it.
    pub const ABORTED: u32 = 0x8055_0304;
    /// Every authorization request slot is in use.
    pub const REQUEST_MAX: u32 = 0x8055_0305;
    /// No live authorization request has this id.
    pub const REQUEST_NOT_FOUND: u32 = 0x8055_0306;
    /// A poll of an authorization request that has not finished: unused or
    /// aborted.
    pub const INVALID_ID: u32 = 0x8055_0307;
    /// The first authorization request id.
    pub const REQUEST_BASE: u32 = 0x1000_0001;
    /// The size word of an asynchronous authorization request parameter.
    pub const REQUEST_PARAM_SIZE: u64 = 0x18;
    /// `{ size, user id, client id pointer, scope pointer }`.
    pub const CODE_PARAM_SIZE: u64 = 0x20;
    /// `{ size, user id, client id, client secret and scope pointers }`.
    pub const TOKEN_PARAM_SIZE: u64 = 0x28;
}
/// The user id every online-identity call refuses as invalid.
const NO_USER: i64 = -1;

/// A request's life: created, aborted before use, or used once and finished
/// with a result its poll reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Ready,
    Aborted,
    Done(u32),
}
/// The result codes one request table answers with.
struct Codes {
    invalid_argument: u32,
    invalid_size: u32,
    aborted: u32,
    max: u32,
    not_found: u32,
    invalid_id: u32,
}
const NP_CODES: Codes = Codes {
    invalid_argument: np::INVALID_ARGUMENT,
    invalid_size: np::INVALID_SIZE,
    aborted: np::ABORTED,
    max: np::REQUEST_MAX,
    not_found: np::REQUEST_NOT_FOUND,
    invalid_id: np::INVALID_ID,
};
const AUTH_CODES: Codes = Codes {
    invalid_argument: auth::INVALID_ARGUMENT,
    invalid_size: auth::INVALID_SIZE,
    aborted: auth::ABORTED,
    max: auth::REQUEST_MAX,
    not_found: auth::REQUEST_NOT_FOUND,
    invalid_id: auth::INVALID_ID,
};

/// A fixed table of requests; an id is `base + slot`, the lowest free slot
/// is reused, and every operation is O(N) or better for N <= 32 slots.
struct Requests<const N: usize> {
    base: u32,
    codes: &'static Codes,
    slots: [Option<Request>; N],
}
impl<const N: usize> Requests<N> {
    const fn new(base: u32, codes: &'static Codes) -> Self {
        Self {
            base,
            codes,
            slots: [None; N],
        }
    }
    fn live(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }
    /// The slot of a live request id, else REQUEST_NOT_FOUND.
    fn slot(&self, id: i64) -> Result<usize, u32> {
        id.checked_sub(i64::from(self.base))
            .and_then(|slot| usize::try_from(slot).ok())
            .filter(|&slot| self.slots.get(slot).is_some_and(Option::is_some))
            .ok_or(self.codes.not_found)
    }
    /// A new request after its parameter's size word checks. Null is an
    /// invalid argument, any other size than `size` is INVALID_SIZE.
    fn create<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        param: u64,
        size: u64,
    ) -> Result<u32, Error> {
        if param == 0 {
            return Ok(self.codes.invalid_argument);
        }
        if word(access, param)? != size {
            return Ok(self.codes.invalid_size);
        }
        let Some(slot) = self.slots.iter().position(Option::is_none) else {
            return Ok(self.codes.max);
        };
        self.slots[slot] = Some(Request::Ready);
        Ok(self.base + slot as u32)
    }
    /// One use of a request: the offline operation finishes at once with
    /// SIGNED_OUT, which the poll reports. A used request is an invalid
    /// argument and an aborted one is ABORTED.
    fn use_once(&mut self, id: i64) -> u32 {
        let slot = match self.slot(id) {
            Ok(slot) => slot,
            Err(code) => return code,
        };
        match self.slots[slot] {
            Some(Request::Ready) => {
                self.slots[slot] = Some(Request::Done(np::SIGNED_OUT));
                0
            }
            Some(Request::Aborted) => self.codes.aborted,
            Some(Request::Done(_)) | None => self.codes.invalid_argument,
        }
    }
    /// 0 (finished) with the result written for a used request; INVALID_ID
    /// for one never used. A request never runs offline, so a poll never
    /// answers 1 (running).
    fn poll<P: MemoryPort>(
        &self,
        access: &mut ServiceAccess<'_, P>,
        id: i64,
        result: u64,
    ) -> Result<u32, Error> {
        let slot = match self.slot(id) {
            Ok(slot) => slot,
            Err(code) => return Ok(code),
        };
        match self.slots[slot] {
            Some(Request::Done(code)) => {
                access.write(GuestVa(result), &code.to_le_bytes())?;
                Ok(0)
            }
            Some(Request::Ready | Request::Aborted) | None => Ok(self.codes.invalid_id),
        }
    }
    /// Marks an unused request aborted; a used one keeps its result.
    fn abort(&mut self, id: i64) -> u32 {
        match self.slot(id) {
            Ok(slot) => {
                if self.slots[slot] == Some(Request::Ready) {
                    self.slots[slot] = Some(Request::Aborted);
                }
                0
            }
            Err(code) => code,
        }
    }
    fn delete(&mut self, id: i64) -> u32 {
        match self.slot(id) {
            Ok(slot) => {
                self.slots[slot] = None;
                0
            }
            Err(code) => code,
        }
    }
}

// Every request id is a positive i32, so it survives the 32-bit result.
const _: () = assert!(np::REQUEST_BASE as u64 + NP_REQUESTS as u64 <= i32::MAX as u64);
const _: () = assert!(auth::REQUEST_BASE as u64 + AUTH_REQUESTS as u64 <= i32::MAX as u64);

/// The offline network state of one dispatcher: fixed tables, no heap.
pub(super) struct Network {
    callbacks: [bool; NET_CALLBACKS],
    np: Requests<NP_REQUESTS>,
    auth: Requests<AUTH_REQUESTS>,
}

/// A guest address argument.
fn address(args: &Args, i: usize) -> Result<u64, Error> {
    int(args, i).map(|v| v as u64)
}
/// The little-endian word at `at`; a fault ends the session.
fn word<P: MemoryPort>(access: &mut ServiceAccess<'_, P>, at: u64) -> Result<u64, Error> {
    let mut bytes = [0; 8];
    access.read(GuestVa(at), &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}
/// Reads an authorization parameter record of `size` bytes after its size
/// word matched: the user id at 8 and pointer words from 16. Returns whether
/// the user id is -1 or any pointer word is null.
fn auth_param_invalid<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    param: u64,
    size: u64,
) -> Result<bool, Error> {
    let mut record = [0; auth::TOKEN_PARAM_SIZE as usize];
    let record = &mut record[..size as usize];
    access.read(GuestVa(param), record)?;
    let user = i32::from_le_bytes(record[8..12].try_into().map_err(|_| Error::Host)?);
    let null_pointer = record[16..]
        .as_chunks::<8>()
        .0
        .iter()
        .any(|w| u64::from_le_bytes(*w) == 0);
    Ok(i64::from(user) == NO_USER || null_pointer)
}

impl Network {
    pub(super) const fn new() -> Self {
        Self {
            callbacks: [false; NET_CALLBACKS],
            np: Requests::new(np::REQUEST_BASE, &NP_CODES),
            auth: Requests::new(auth::REQUEST_BASE, &AUTH_CODES),
        }
    }
    /// Live (registrations, identity requests, authorization requests).
    pub(super) fn live(&self) -> (usize, usize, usize) {
        (
            self.callbacks.iter().filter(|&&c| c).count(),
            self.np.live(),
            self.auth.live(),
        )
    }

    /// Answers one call of a network service with its raw 32-bit result.
    /// O(1) for queries, O(N) table scans for N <= 32 request or 8 callback
    /// slots, and at most two guest reads (an 8-byte size word, then a record
    /// of at most 40 bytes) plus one 4-byte write. Never blocks.
    pub(super) fn call<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        service: Service,
        args: &Args,
    ) -> Result<u32, Error> {
        use Service::*;
        Ok(match service {
            NetStateGet => {
                let state = address(args, 0)?;
                if state == 0 {
                    net::INVALID_ADDR
                } else {
                    access.write(GuestVa(state), &net::STATE_DISCONNECTED.to_le_bytes())?;
                    0
                }
            }
            NetInfoGet => {
                let (code, info) = (int(args, 0)?, address(args, 1)?);
                if info == 0 {
                    net::INVALID_ADDR
                } else if !(1..=21).contains(&code) {
                    net::INVALID_CODE
                } else if code <= 4 {
                    // Device, hardware address, MTU and link: a console may
                    // answer these offline; no verified value exists.
                    return Err(Error::UnsupportedProfile);
                } else {
                    net::NOT_CONNECTED
                }
            }
            NetCallbackRegister => {
                let (function, id) = (address(args, 0)?, address(args, 2)?);
                if function == 0 || id == 0 {
                    net::INVALID_ADDR
                } else if let Some(slot) = self.callbacks.iter().position(|&c| !c) {
                    // Written first, so a fault registers nothing.
                    access.write(GuestVa(id), &(slot as u32).to_le_bytes())?;
                    self.callbacks[slot] = true;
                    0
                } else {
                    net::CALLBACK_MAX
                }
            }
            NetCallbackUnregister => {
                let id = int(args, 0)?;
                match usize::try_from(id).ok().filter(|&id| id < NET_CALLBACKS) {
                    None => net::INVALID_ID,
                    Some(slot) if !self.callbacks[slot] => net::ID_NOT_FOUND,
                    Some(slot) => {
                        self.callbacks[slot] = false;
                        0
                    }
                }
            }
            // The state never changes offline, so no callback is owed.
            NetCallbackCheck => 0,
            NpStateGet => {
                let (user, state) = (int(args, 0)?, address(args, 1)?);
                if state == 0 || user == NO_USER {
                    np::INVALID_ARGUMENT
                } else {
                    access.write(GuestVa(state), &np::STATE_SIGNED_OUT.to_le_bytes())?;
                    0
                }
            }
            // No identity exists to write; the output stays untouched.
            NpOnlineIdGet | NpAccountIdGet => {
                if int(args, 0)? == NO_USER || address(args, 1)? == 0 {
                    np::INVALID_ARGUMENT
                } else {
                    np::SIGNED_OUT
                }
            }
            NpRequestCreate => self
                .np
                .create(access, address(args, 0)?, np::REQUEST_PARAM_SIZE)?,
            NpRequestDelete => self.np.delete(int(args, 0)?),
            NpRequestAbort => self.np.abort(int(args, 0)?),
            NpRequestPoll => {
                let (id, result) = (int(args, 0)?, address(args, 1)?);
                if result == 0 {
                    np::INVALID_ARGUMENT
                } else {
                    self.np.poll(access, id, result)?
                }
            }
            NpReachabilityCheck => {
                let (id, user) = (int(args, 0)?, int(args, 1)?);
                if user == NO_USER || id == 0 {
                    np::INVALID_ARGUMENT
                } else {
                    self.np.use_once(id)
                }
            }
            NpAccountAgeGet => {
                let (id, user, age) = (int(args, 0)?, int(args, 1)?, address(args, 2)?);
                if user == NO_USER || age == 0 {
                    np::INVALID_ARGUMENT
                } else {
                    self.np.use_once(id)
                }
            }
            NpAuthRequestCreate => {
                self.auth
                    .create(access, address(args, 0)?, auth::REQUEST_PARAM_SIZE)?
            }
            NpAuthCodeGet | NpAuthIdTokenGet => {
                let (id, param, output) = (int(args, 0)?, address(args, 1)?, address(args, 2)?);
                let size = match service {
                    NpAuthCodeGet => auth::CODE_PARAM_SIZE,
                    _ => auth::TOKEN_PARAM_SIZE,
                };
                // Only the parameter and the code or token output are checked.
                // The issuer pointer is neither checked nor written offline.
                if param == 0 || output == 0 {
                    auth::INVALID_ARGUMENT
                } else if word(access, param)? != size {
                    auth::INVALID_SIZE
                } else if auth_param_invalid(access, param, size)? || id <= 0 {
                    auth::INVALID_ARGUMENT
                } else {
                    self.auth.use_once(id)
                }
            }
            NpAuthRequestPoll => {
                let (id, result) = (int(args, 0)?, address(args, 1)?);
                if result == 0 || id <= 0 {
                    auth::INVALID_ARGUMENT
                } else {
                    self.auth.poll(access, id, result)?
                }
            }
            NpAuthRequestAbort | NpAuthRequestDelete => {
                let id = int(args, 0)?;
                if id <= 0 {
                    auth::INVALID_ARGUMENT
                } else if service == NpAuthRequestAbort {
                    self.auth.abort(id)
                } else {
                    self.auth.delete(id)
                }
            }
            _ => return Err(Error::Host),
        })
    }
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
