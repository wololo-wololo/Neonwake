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
//!
//! A registered state callback owes the current state once: *disconnected*
//! for the connection library, *signed out* for the account library. The
//! library's check call delivers what is owed as guest callbacks on the
//! calling thread, one at a time ([`Reply::Callback`] then
//! [`crate::coordinator::Call::Returned`]), and then returns 0. The state
//! never changes offline, so nothing else is ever owed.
//! See docs/NETWORK_SERVICES.md for the contract and its sources.
use super::{Args, Service, dispatch::int, input::Local};
use crate::{
    Error,
    coordinator::{MAX_PARTICIPANTS, MemoryPort, ParticipantId, Reply, ServiceAccess},
};
use nw_memory::GuestVa;

/// Connection-state callback slots.
pub const NET_CALLBACKS: usize = 8;
/// Account-state callback slots.
pub const NP_CALLBACKS: usize = 8;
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
    /// The event a new registration is owed offline: the console is
    /// disconnected (the event numbers are 1 disconnected, 2 disconnect
    /// finished, 3 address obtained).
    pub const EVENT_DISCONNECTED: u64 = 1;
}
/// Online-identity results.
pub mod np {
    /// A null pointer, user id `-1`, or a request that cannot take the call.
    pub const INVALID_ARGUMENT: u32 = 0x8055_0003;
    /// No online account is signed in.
    pub const SIGNED_OUT: u32 = 0x8055_0006;
    /// The user id names no user of this console.
    pub const USER_NOT_FOUND: u32 = 0x8055_0007;
    /// The callback function is already registered.
    pub const CALLBACK_ALREADY_REGISTERED: u32 = 0x8055_0008;
    /// No callback is registered under this id.
    pub const CALLBACK_NOT_REGISTERED: u32 = 0x8055_0009;
    /// Every account-state callback slot is taken.
    pub const CALLBACK_MAX: u32 = 0x8055_001D;
    /// A parameter structure whose size word does not match the expected size.
    pub const INVALID_SIZE: u32 = 0x8055_0011;
    /// The request was aborted before a data call consumed it.
    pub const ABORTED: u32 = 0x8055_0012;
    /// Every online-identity request slot is in use.
    pub const REQUEST_MAX: u32 = 0x8055_0013;
    /// No live online-identity request has this id.
    pub const REQUEST_NOT_FOUND: u32 = 0x8055_0014;
    /// A poll of a request that has not finished (unused or aborted), or a
    /// callback id outside 1 to [`super::NP_CALLBACKS`].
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

/// A state-callback registration. `serial` orders it against a check in
/// progress; `owed` until its one delivery of the current state is consumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Registration {
    function: u64,
    argument: u64,
    serial: u64,
    owed: bool,
}

/// The library whose check call delivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Library {
    Net,
    Np,
}

/// A check in progress on one participant. It delivers the registrations
/// that were owed when it began (`serial <= cutoff`), lowest slot first;
/// one made during the check waits for the next check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Delivery {
    library: Library,
    cutoff: u64,
    /// The account-state callbacks' user argument.
    user: u64,
}

/// The next answer of a check: a callback for `slot`, or the check's
/// final 0 (`slot` is `None`). Committed with [`Network::commit`] only after
/// the coordinator accepted the reply.
#[derive(Clone, Copy, Debug)]
pub(super) struct Next {
    participant: usize,
    delivery: Delivery,
    slot: Option<usize>,
    pub(super) reply: Reply,
}

/// The offline network state of one dispatcher: fixed tables, no heap.
pub(super) struct Network {
    callbacks: [Option<Registration>; NET_CALLBACKS],
    np_callbacks: [Option<Registration>; NP_CALLBACKS],
    /// The serial of the last registration; registrations never reuse one.
    serial: u64,
    /// The check in progress on each participant slot, at most one.
    deliveries: [Option<Delivery>; MAX_PARTICIPANTS],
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
            callbacks: [None; NET_CALLBACKS],
            np_callbacks: [None; NP_CALLBACKS],
            serial: 0,
            deliveries: [None; MAX_PARTICIPANTS],
            np: Requests::new(np::REQUEST_BASE, &NP_CODES),
            auth: Requests::new(auth::REQUEST_BASE, &AUTH_CODES),
        }
    }
    /// Live (registrations, identity requests, authorization requests).
    pub(super) fn live(&self) -> (usize, usize, usize) {
        (
            self.callbacks.iter().flatten().count(),
            self.np.live(),
            self.auth.live(),
        )
    }
    /// Live account-state registrations, owed deliveries of both libraries,
    /// and checks in progress.
    pub(super) fn callbacks_live(&self) -> (usize, usize, usize) {
        let owed = self
            .callbacks
            .iter()
            .chain(&self.np_callbacks)
            .flatten()
            .filter(|r| r.owed)
            .count();
        (
            self.np_callbacks.iter().flatten().count(),
            owed,
            self.deliveries.iter().flatten().count(),
        )
    }
    /// Whether a check is delivering on `participant`: its calls of
    /// `Returned` belong to that check.
    pub(super) fn delivering(&self, participant: ParticipantId) -> bool {
        self.deliveries
            .get(participant.index())
            .is_some_and(Option::is_some)
    }
    fn table(&self, library: Library) -> &[Option<Registration>] {
        match library {
            Library::Net => &self.callbacks,
            Library::Np => &self.np_callbacks,
        }
    }
    /// A new registration's serial. A u64 counter of registrations cannot
    /// wrap.
    fn serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
    /// Begins a check call (`service` is one of the two check services) on
    /// `participant`. `user` is the console's initial user, which the
    /// account-state callbacks receive; without one, a check that owes a
    /// delivery is [`Error::UnsupportedProfile`], since no truthful user id
    /// exists. A second check on a participant that is still delivering is
    /// `UnsupportedProfile` too (unverified). O(slots).
    pub(super) fn check(
        &self,
        participant: ParticipantId,
        service: Service,
        user: Option<u32>,
    ) -> Result<Next, Error> {
        if self.delivering(participant) {
            return Err(Error::UnsupportedProfile);
        }
        let library = match service {
            Service::NetCallbackCheck => Library::Net,
            Service::NpCallbackCheck => Library::Np,
            _ => return Err(Error::Host),
        };
        let cutoff = self.serial;
        let owed = self.table(library).iter().flatten().any(|r| r.owed);
        let user = match (library, user) {
            (Library::Np, None) if owed => return Err(Error::UnsupportedProfile),
            (Library::Np, Some(user)) => u64::from(user),
            _ => 0,
        };
        let delivery = Delivery {
            library,
            cutoff,
            user,
        };
        Ok(self.next(participant.index(), delivery))
    }
    /// The answer to the `Returned` of the callback a check on
    /// `participant` delivered. `OutOfOrder` if none is in progress.
    pub(super) fn returned(&self, participant: ParticipantId) -> Result<Next, Error> {
        let delivery = self
            .deliveries
            .get(participant.index())
            .copied()
            .flatten()
            .ok_or(Error::OutOfOrder)?;
        Ok(self.next(participant.index(), delivery))
    }
    /// The lowest slot still owed under `delivery`'s cutoff, as a callback,
    /// else the check's final 0.
    fn next(&self, participant: usize, delivery: Delivery) -> Next {
        let found = self
            .table(delivery.library)
            .iter()
            .enumerate()
            .find_map(|(slot, r)| {
                r.filter(|r| r.owed && r.serial <= delivery.cutoff)
                    .map(|r| (slot, r))
            });
        let (slot, reply) = match found {
            Some((slot, r)) => {
                let args = match delivery.library {
                    // (event, argument)
                    Library::Net => [net::EVENT_DISCONNECTED, r.argument, 0, 0, 0, 0],
                    // (user, state, user data)
                    Library::Np => [
                        delivery.user,
                        u64::from(np::STATE_SIGNED_OUT),
                        r.argument,
                        0,
                        0,
                        0,
                    ],
                };
                let entry = GuestVa(r.function);
                (Some(slot), Reply::Callback { entry, args })
            }
            None => {
                let check = match delivery.library {
                    Library::Net => Service::NetCallbackCheck,
                    Library::Np => Service::NpCallbackCheck,
                };
                (None, check.signature().ret.reply(0))
            }
        };
        Next {
            participant,
            delivery,
            slot,
            reply,
        }
    }
    /// Records an accepted [`Next`]: the delivered registration owes
    /// nothing more (consumed before the guest runs, so a re-entrant call
    /// never sees it twice), and the check stays in progress until its
    /// final answer. O(1).
    pub(super) fn commit(&mut self, next: Next) {
        match next.slot {
            Some(slot) => {
                let table = match next.delivery.library {
                    Library::Net => &mut self.callbacks,
                    Library::Np => &mut self.np_callbacks,
                };
                if let Some(r) = &mut table[slot] {
                    r.owed = false;
                }
                self.deliveries[next.participant] = Some(next.delivery);
            }
            None => self.deliveries[next.participant] = None,
        }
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
        local: &Local,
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
                let (function, argument, id) =
                    (address(args, 0)?, address(args, 1)?, address(args, 2)?);
                if function == 0 || id == 0 {
                    net::INVALID_ADDR
                } else if let Some(slot) = self.callbacks.iter().position(Option::is_none) {
                    // Written first, so a fault registers nothing.
                    access.write(GuestVa(id), &(slot as u32).to_le_bytes())?;
                    let serial = self.serial();
                    self.callbacks[slot] = Some(Registration {
                        function,
                        argument,
                        serial,
                        owed: true,
                    });
                    0
                } else {
                    net::CALLBACK_MAX
                }
            }
            NetCallbackUnregister => {
                let id = int(args, 0)?;
                match usize::try_from(id).ok().filter(|&id| id < NET_CALLBACKS) {
                    None => net::INVALID_ID,
                    Some(slot) if self.callbacks[slot].is_none() => net::ID_NOT_FOUND,
                    Some(slot) => {
                        self.callbacks[slot] = None;
                        0
                    }
                }
            }
            NpStateCallbackRegister => {
                let (function, argument) = (address(args, 0)?, address(args, 1)?);
                let mut live = self.np_callbacks.iter().flatten();
                if function == 0 {
                    np::INVALID_ARGUMENT
                } else if live.any(|r| r.function == function) {
                    np::CALLBACK_ALREADY_REGISTERED
                } else if let Some(slot) = self.np_callbacks.iter().position(Option::is_none) {
                    let serial = self.serial();
                    self.np_callbacks[slot] = Some(Registration {
                        function,
                        argument,
                        serial,
                        owed: true,
                    });
                    slot as u32 + 1
                } else {
                    np::CALLBACK_MAX
                }
            }
            NpStateCallbackUnregister => {
                let id = int(args, 0)?;
                let slot = id
                    .checked_sub(1)
                    .and_then(|slot| usize::try_from(slot).ok())
                    .filter(|&slot| slot < NP_CALLBACKS);
                match slot {
                    None => np::INVALID_ID,
                    Some(slot) if self.np_callbacks[slot].is_none() => np::CALLBACK_NOT_REGISTERED,
                    Some(slot) => {
                        self.np_callbacks[slot] = None;
                        0
                    }
                }
            }
            // A user of this console has no online account signed in; any
            // other id names no user. The output is never written. The id is
            // the 32-bit value the user services take (`as u32`, as there).
            NpAccountCountryGet => {
                let (user, out) = (int(args, 0)?, address(args, 1)?);
                if user == NO_USER || out == 0 {
                    np::INVALID_ARGUMENT
                } else if local.known_user(user as u32) {
                    np::SIGNED_OUT
                } else {
                    np::USER_NOT_FOUND
                }
            }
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
