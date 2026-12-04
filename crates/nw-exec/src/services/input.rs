//! Local-user and input-device providers (#136).
//!
//! Users come only from an explicit [`Profile`] that the bootstrap builds;
//! none is invented. Devices come only from a [`Source`]: a port the source
//! does not report connected reads as disconnected, so there is no
//! always-connected controller. A connected device whose host window lacks
//! focus reads as intercepted with neutral controls, so no control stays
//! held across a focus loss.
//!
//! Every guest record here is Neonwake's own authored layout (little
//! endian). Binding a console import to one of them is the private
//! requirement matrix's decision; an unproven console record stays refused.
use super::errno::Errno;
use crate::Error;

/// The most local users a profile names, and the most devices open at once.
pub const USERS_MAX: usize = 4;
/// Device ports `0..PORTS`. A profile user owns at most one port.
pub const PORTS: u8 = 4;
/// The user id that names no user: an unused user-list slot.
pub const NO_USER: u32 = u32::MAX;
/// The user-list record: `USERS_MAX` u32 ids, unused slots `NO_USER`.
pub const USER_LIST_LEN: usize = USERS_MAX * 4;
/// The device state record; see [`Local::read`].
pub const STATE_LEN: usize = 32;
/// The most steps an authored fixture holds.
pub const FIXTURE_MAX: usize = 1 << 16;

/// State-record flag: the device is connected.
pub const CONNECTED: u8 = 1;
/// State-record flag: the device is connected but the host window lacks
/// focus, so its controls read neutral.
pub const INTERCEPTED: u8 = 2;

/// Button bits of the state record. Names are positional, not console names.
pub mod buttons {
    pub const SOUTH: u32 = 1 << 0;
    pub const EAST: u32 = 1 << 1;
    pub const WEST: u32 = 1 << 2;
    pub const NORTH: u32 = 1 << 3;
    pub const UP: u32 = 1 << 4;
    pub const DOWN: u32 = 1 << 5;
    pub const LEFT: u32 = 1 << 6;
    pub const RIGHT: u32 = 1 << 7;
    pub const L1: u32 = 1 << 8;
    pub const R1: u32 = 1 << 9;
    pub const L3: u32 = 1 << 10;
    pub const R3: u32 = 1 << 11;
    pub const START: u32 = 1 << 12;
    pub const SELECT: u32 = 1 << 13;
    /// Every defined bit.
    pub const ALL: u32 = (1 << 14) - 1;
}

/// One device's controls. Sticks are `[left x, left y, right x, right y]`,
/// 0 to 255 with 128 centred; triggers are `[left, right]`, 0 released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Controls {
    pub buttons: u32,
    pub sticks: [u8; 4],
    pub triggers: [u8; 2],
}
/// Nothing pressed, sticks centred.
pub const NEUTRAL: Controls = Controls {
    buttons: 0,
    sticks: [128; 4],
    triggers: [0; 2],
};

/// What a source reports for one port at one read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    /// No device is connected at the port.
    Disconnected,
    /// A device is connected; `focused` is whether the host window has focus.
    Connected { controls: Controls, focused: bool },
}

/// A host input source. `sample` is called once per guest read of an open
/// device on `port` (`< PORTS`), on the driver thread. `Err` is a host
/// failure and ends the session; it never reaches the guest as a code.
pub trait Source: Send {
    fn sample(&mut self, port: u8) -> Result<Sample, Error>;
}

/// Why a profile was refused. Redacted: input indexes only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileError {
    /// More than [`USERS_MAX`] users.
    TooMany,
    /// A user id of 0 or `NO_USER`.
    User(usize),
    /// A port at or above `PORTS`.
    Port(usize),
    /// The input index of a repeated user id or port.
    Duplicate(usize),
}

/// The local users the bootstrap configured, each with its device port.
/// The first user is the initial user. An empty profile has no users.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Profile {
    users: [Option<(u32, u8)>; USERS_MAX],
}
impl Profile {
    /// `(user id, port)` pairs in login order. O(U^2) for U <= USERS_MAX.
    pub fn new(users: &[(u32, u8)]) -> Result<Self, ProfileError> {
        if users.len() > USERS_MAX {
            return Err(ProfileError::TooMany);
        }
        let mut profile = Self::default();
        for (i, &(id, port)) in users.iter().enumerate() {
            if id == 0 || id == NO_USER {
                return Err(ProfileError::User(i));
            }
            if port >= PORTS {
                return Err(ProfileError::Port(i));
            }
            if users[..i].iter().any(|&(u, p)| u == id || p == port) {
                return Err(ProfileError::Duplicate(i));
            }
            profile.users[i] = Some((id, port));
        }
        Ok(profile)
    }
    fn slot(&self, id: u32) -> Option<usize> {
        self.users
            .iter()
            .position(|u| matches!(u, Some((user, _)) if *user == id))
    }
}

/// An open device: its guest handle and how many reads it served.
#[derive(Clone, Copy, Debug)]
struct Open {
    handle: u32,
    samples: u64,
}

/// The user and device provider state of one session.
pub struct Local {
    profile: Profile,
    source: Option<Box<dyn Source>>,
    users_ready: bool,
    input_ready: bool,
    /// Indexed like the profile's users.
    open: [Option<Open>; USERS_MAX],
    /// The next device handle. Handles start at 1 and are never reused.
    next: u32,
}
impl Local {
    /// `source` is `None` when the host has no supported input source:
    /// input initialization is then ENODEV.
    pub fn new(profile: Profile, source: Option<Box<dyn Source>>) -> Self {
        Self {
            profile,
            source,
            users_ready: false,
            input_ready: false,
            open: [None; USERS_MAX],
            next: 1,
        }
    }

    /// User-service initialization: EALREADY when repeated.
    pub fn user_init(&mut self) -> Result<u64, Errno> {
        if std::mem::replace(&mut self.users_ready, true) {
            return Err(Errno::EALREADY);
        }
        Ok(0)
    }

    /// Whether `id` is a user of this console's profile, whether or not the
    /// guest initialized its user service. O(USERS_MAX).
    pub fn known_user(&self, id: u32) -> bool {
        self.profile.slot(id).is_some()
    }

    /// The console's initial user as system libraries see it: the
    /// profile's first user, whether or not the guest initialized its user
    /// service. `None` with no user. O(1).
    pub fn first_user(&self) -> Option<u32> {
        self.profile.users[0].map(|(id, _)| id)
    }

    /// The initial user: ENXIO before `user_init`, ENOENT with no user.
    pub fn initial_user(&self) -> Result<u32, Errno> {
        if !self.users_ready {
            return Err(Errno::ENXIO);
        }
        match self.profile.users[0] {
            Some((id, _)) => Ok(id),
            None => Err(Errno::ENOENT),
        }
    }

    /// The user-list record and the user count: ENXIO before `user_init`.
    /// An empty profile is a count of 0, not an error.
    pub fn user_list(&self) -> Result<([u8; USER_LIST_LEN], u64), Errno> {
        if !self.users_ready {
            return Err(Errno::ENXIO);
        }
        let mut record = [0xff; USER_LIST_LEN];
        let mut count = 0;
        for (chunk, (id, _)) in record
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.profile.users.iter().flatten())
        {
            chunk.copy_from_slice(&id.to_le_bytes());
            count += 1;
        }
        Ok((record, count))
    }

    /// Input-service initialization: ENODEV without a host source,
    /// EALREADY when repeated.
    pub fn input_init(&mut self) -> Result<u64, Errno> {
        if self.source.is_none() {
            return Err(Errno::ENODEV);
        }
        if std::mem::replace(&mut self.input_ready, true) {
            return Err(Errno::EALREADY);
        }
        Ok(0)
    }

    /// Opens the device of profile user `user`: ENXIO before `input_init`,
    /// EINVAL for a user outside the profile, EBUSY when that user's device
    /// is open, EAGAIN when handles are exhausted. Opening never checks the
    /// connection: a disconnected device opens and reads disconnected.
    pub fn open(&mut self, user: u32) -> Result<u64, Errno> {
        if !self.input_ready {
            return Err(Errno::ENXIO);
        }
        let slot = self.profile.slot(user).ok_or(Errno::EINVAL)?;
        if self.open[slot].is_some() {
            return Err(Errno::EBUSY);
        }
        let handle = self.next;
        self.next = handle.checked_add(1).ok_or(Errno::EAGAIN)?;
        self.open[slot] = Some(Open { handle, samples: 0 });
        Ok(u64::from(handle))
    }

    fn find(&self, handle: u64) -> Result<usize, Errno> {
        self.open
            .iter()
            .position(|o| matches!(o, Some(o) if u64::from(o.handle) == handle))
            .ok_or(Errno::EBADF)
    }

    /// Closes a device handle: EBADF if it is not open.
    pub fn close(&mut self, handle: u64) -> Result<u64, Errno> {
        let slot = self.find(handle)?;
        self.open[slot] = None;
        Ok(0)
    }

    /// Samples the device and returns its state record (EBADF if the handle
    /// is not open):
    ///
    /// | Bytes | Field |
    /// | --- | --- |
    /// | 0..4 | buttons (u32) |
    /// | 4..8 | sticks |
    /// | 8..10 | triggers |
    /// | 10 | flags: `CONNECTED`, `INTERCEPTED` |
    /// | 11..16 | zero |
    /// | 16..24 | this handle's sample number, from 1 (u64) |
    /// | 24..32 | `now()`, the guest monotonic time of the read (u64) |
    ///
    /// Disconnected and intercepted reads have neutral controls.
    /// `now` is called only for an open handle, before the device is
    /// sampled; its failure ends the session.
    pub fn read(
        &mut self,
        handle: u64,
        now: impl FnOnce() -> Result<u64, Error>,
    ) -> Result<Result<[u8; STATE_LEN], Errno>, Error> {
        let slot = match self.find(handle) {
            Ok(slot) => slot,
            Err(errno) => return Ok(Err(errno)),
        };
        let now_ns = now()?;
        let (_, port) = self.profile.users[slot].ok_or(Error::Host)?;
        let source = self.source.as_mut().ok_or(Error::Host)?;
        let sample = source.sample(port)?;
        // A source reporting undefined bits is a host bug, focused or not.
        if let Sample::Connected { controls, .. } = sample
            && controls.buttons & !buttons::ALL != 0
        {
            return Err(Error::Host);
        }
        let (controls, flags) = match sample {
            Sample::Disconnected => (NEUTRAL, 0),
            Sample::Connected {
                controls,
                focused: true,
            } => (controls, CONNECTED),
            Sample::Connected { focused: false, .. } => (NEUTRAL, CONNECTED | INTERCEPTED),
        };
        let open = self.open[slot].as_mut().ok_or(Error::Host)?;
        open.samples = open.samples.checked_add(1).ok_or(Error::Host)?;
        let mut record = [0; STATE_LEN];
        record[..4].copy_from_slice(&controls.buttons.to_le_bytes());
        record[4..8].copy_from_slice(&controls.sticks);
        record[8..10].copy_from_slice(&controls.triggers);
        record[10] = flags;
        record[16..24].copy_from_slice(&open.samples.to_le_bytes());
        record[24..32].copy_from_slice(&now_ns.to_le_bytes());
        Ok(Ok(record))
    }
}

/// One authored fixture step: from the port's `at`-th sample (counted from
/// 0) on, the port reports `sample`, until its next step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub port: u8,
    pub at: u64,
    pub sample: Sample,
}

/// Why a fixture was refused. Redacted: step indexes only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureError {
    /// More than [`FIXTURE_MAX`] steps.
    TooMany,
    /// A port at or above `PORTS`.
    Port(usize),
    /// Button bits outside `buttons::ALL`.
    Buttons(usize),
    /// A step not strictly after the previous one in (port, at) order.
    Order(usize),
    /// The step allocation failed.
    Allocation,
}

/// A deterministic authored input source. Each port counts its own
/// samples; the result depends only on the steps and that count, never on
/// time. A port before its first step, or with no step, is disconnected.
pub struct Fixture {
    steps: Box<[Step]>,
    samples: [u64; PORTS as usize],
}
impl Fixture {
    /// Steps sorted strictly by (port, at). O(F) checks, O(F) memory.
    pub fn new(steps: &[Step]) -> Result<Self, FixtureError> {
        if steps.len() > FIXTURE_MAX {
            return Err(FixtureError::TooMany);
        }
        for (i, step) in steps.iter().enumerate() {
            if step.port >= PORTS {
                return Err(FixtureError::Port(i));
            }
            if let Sample::Connected { controls, .. } = step.sample
                && controls.buttons & !buttons::ALL != 0
            {
                return Err(FixtureError::Buttons(i));
            }
            if i > 0 && (steps[i - 1].port, steps[i - 1].at) >= (step.port, step.at) {
                return Err(FixtureError::Order(i));
            }
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(steps.len())
            .map_err(|_| FixtureError::Allocation)?;
        owned.extend_from_slice(steps);
        Ok(Self {
            steps: owned.into_boxed_slice(),
            samples: [0; PORTS as usize],
        })
    }
}
impl Source for Fixture {
    /// O(log F) for F steps.
    fn sample(&mut self, port: u8) -> Result<Sample, Error> {
        let count = self.samples.get_mut(port as usize).ok_or(Error::Host)?;
        let n = *count;
        *count = n.checked_add(1).ok_or(Error::Host)?;
        let after = self.steps.partition_point(|s| (s.port, s.at) <= (port, n));
        Ok(match after.checked_sub(1).map(|i| self.steps[i]) {
            Some(step) if step.port == port => step.sample,
            _ => Sample::Disconnected,
        })
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
const _: () = assert!(PORTS == nw_host::xinput::PORTS);

/// How long a port the host reported empty stays disconnected before the
/// host is asked again. XInput re-enumerates devices when an empty slot is
/// read, so polling one every frame would stall the driver thread.
#[cfg(all(windows, target_arch = "x86_64"))]
pub const REPROBE: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether a port last seen empty at `empty` must be asked again at `now`.
#[cfg(all(windows, target_arch = "x86_64"))]
fn due(empty: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    empty.is_none_or(|at| now.saturating_duration_since(at) >= REPROBE)
}

/// The supported host input source: XInput gamepads, ports 0 to 3. Focus
/// is the window owner's flag; it starts unfocused, so input reaches the
/// guest only after the host window reports focus. A connected port is
/// read every time; an empty one again only after [`REPROBE`].
#[cfg(all(windows, target_arch = "x86_64"))]
pub struct Host {
    focus: std::sync::Arc<std::sync::atomic::AtomicBool>,
    empty: [Option<std::time::Instant>; PORTS as usize],
}
#[cfg(all(windows, target_arch = "x86_64"))]
impl Host {
    /// `focus` is set by the host window's owner while it has focus.
    pub fn new(focus: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            focus,
            empty: [None; PORTS as usize],
        }
    }
}
/// Maps a host gamepad: buttons by position, sticks with y pointing down
/// (128 centred), triggers as they are. O(1).
#[cfg(all(windows, target_arch = "x86_64"))]
fn host_controls(pad: &nw_host::xinput::Gamepad) -> Controls {
    let buttons = nw_host::xinput::BUTTONS
        .iter()
        .enumerate()
        .filter(|(_, mask)| pad.buttons & **mask != 0)
        .fold(0, |bits, (i, _)| bits | 1 << i);
    let axis = |v: i16| ((i32::from(v) + 32768) >> 8) as u8;
    let [lx, ly, rx, ry] = pad.sticks;
    // Negating y keeps 0 at 128; MIN saturates to MAX, so up is 0, down 255.
    Controls {
        buttons,
        sticks: [
            axis(lx),
            axis(ly.saturating_neg()),
            axis(rx),
            axis(ry.saturating_neg()),
        ],
        triggers: pad.triggers,
    }
}
#[cfg(all(windows, target_arch = "x86_64"))]
impl Source for Host {
    fn sample(&mut self, port: u8) -> Result<Sample, Error> {
        let empty = self.empty.get_mut(port as usize).ok_or(Error::Host)?;
        let now = std::time::Instant::now();
        if !due(*empty, now) {
            return Ok(Sample::Disconnected);
        }
        Ok(
            match nw_host::xinput::read(port).map_err(|_| Error::Host)? {
                None => {
                    *empty = Some(now);
                    Sample::Disconnected
                }
                Some(pad) => {
                    *empty = None;
                    Sample::Connected {
                        controls: host_controls(&pad),
                        // The flag publishes no other data.
                        focused: self.focus.load(std::sync::atomic::Ordering::Relaxed),
                    }
                }
            },
        )
    }
}

#[cfg(test)]
mod tests;
