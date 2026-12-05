//! GPU submission and display provider backends on the ordered executor
//! (#141 on #142's handoff).
//!
//! These are the handlers the guest services of `nw_exec` call. They take
//! typed arguments; the guest-facing signatures, records and answers are
//! the services' (see `docs/GPU_PROVIDERS.md`). A submission is decoded
//! from canonical memory at its fetch point and executed on Vulkan through
//! [`Executor`]; it is complete only once its effects are published. A
//! registered display buffer is a checked canonical range; a flip is
//! accepted only for a registered, still-mapped buffer, after every earlier
//! submission published, and records the backing version it shows. A flip
//! a submission carries ([`nw_gpu::builder`]) is the same flip, performed
//! once every earlier command of that submission published. Optional capture
//! uses the same ordered flip point and the display module's canonical copy path.
//! A
//! buffer's size is its pitch times its height times its format's bytes per
//! pixel, and its format must be one the device can present
//! ([`Provider::supports`]).
//!
//! Optional Windows presentation queues canonical snapshots on the owning thread.
//! Not done: vblank timing
//! and asynchronous completion (submissions complete before they return).

use crate::schedule::Scheduler;
mod capture;
#[cfg(windows)]
mod presentation;
use crate::submission::{self, Executor, Report};
pub use capture::{Capture, CaptureStatus};
use nw_gpu::decode::{self, Queue};
use nw_memory::{ByteRange, GuestVa, Mapping, Memory};
#[cfg(windows)]
pub use presentation::{PresentationObserver, PresentationStatus};

/// Displays one provider opens at once.
pub const MAX_DISPLAYS: usize = 4;
/// Buffers registered per display.
pub const MAX_BUFFERS: usize = 16;
/// Largest display buffer edge, in pixels.
pub const MAX_EXTENT: u32 = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No open display has this handle.
    InvalidDisplay,
    /// The index is out of range or holds no buffer.
    InvalidBuffer,
    /// The index already holds a buffer.
    BufferInUse,
    /// The registered range was unmapped or remapped since registration.
    StaleBuffer,
    /// Attributes outside the supported set or limits.
    InvalidAttributes,
    /// The device lacks the optimal-tiling features a display buffer of this
    /// format needs: transfer destination and source, and blit source.
    UnsupportedFormat(PixelFormat),
    /// The buffer's range is not mapped readable in one mapping.
    InvalidRange(nw_memory::Error),
    Capacity,
    Capture(crate::display::Error),
    Presentation(crate::display::Error),
    Shutdown,
    Decode(decode::Error),
    Execute(submission::Error),
}

/// Pixel formats a display buffer can have. Others are refused. Each is a
/// little-endian memory layout, named by its channels from the lowest
/// address or bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// 8-bit R, G, B, A in byte order.
    Rgba8,
    /// 8-bit B, G, R, A in byte order.
    Bgra8,
    /// One little-endian 32-bit word per pixel: 10-bit unsigned normalized
    /// R in bits 0-9, G in 10-19, B in 20-29 and 2-bit A in 30-31.
    Rgb10A2,
    /// 16-bit IEEE half-float R, G, B, A in that order: 8 bytes per pixel.
    Rgba16f,
}

impl PixelFormat {
    /// Every format, in declaration order (`format as usize` indexes it).
    pub const ALL: [Self; 4] = [Self::Rgba8, Self::Bgra8, Self::Rgb10A2, Self::Rgba16f];

    /// What a device must support for this format with optimal tiling to
    /// present a display buffer on the planned presentation path: a copy of
    /// the buffer's bytes into an image (`TRANSFER_DST`) and a converting
    /// blit from that image into the presentation image's format
    /// (`BLIT_SRC`, whose source image needs transfer-source usage:
    /// `TRANSFER_SRC`). The provider tests model that path; revisit this set
    /// when presentation is implemented.
    pub(crate) const DISPLAY_FEATURES: ash::vk::FormatFeatureFlags =
        ash::vk::FormatFeatureFlags::from_raw(
            ash::vk::FormatFeatureFlags::TRANSFER_DST.as_raw()
                | ash::vk::FormatFeatureFlags::TRANSFER_SRC.as_raw()
                | ash::vk::FormatFeatureFlags::BLIT_SRC.as_raw(),
        );

    /// Bytes one pixel takes in memory.
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Bgra8 | Self::Rgb10A2 => 4,
            Self::Rgba16f => 8,
        }
    }

    /// The Vulkan format that reads this memory layout. Vulkan names a
    /// packed format's components from the most significant bit, so the
    /// layout with R in the low bits is `A2B10G10R10`; byte-order formats
    /// are named from the lowest address, as here.
    pub(crate) const fn vk_format(self) -> ash::vk::Format {
        use ash::vk::Format;
        match self {
            Self::Rgba8 => Format::R8G8B8A8_UNORM,
            Self::Bgra8 => Format::B8G8R8A8_UNORM,
            Self::Rgb10A2 => Format::A2B10G10R10_UNORM_PACK32,
            Self::Rgba16f => Format::R16G16B16A16_SFLOAT,
        }
    }

    /// Whether `features` (a format's optimal-tiling features) let a
    /// device present a display buffer of the format.
    pub(crate) fn displayable(features: ash::vk::FormatFeatureFlags) -> bool {
        features.contains(Self::DISPLAY_FEATURES)
    }
}

// `ALL[i] as usize == i`, so a table built in `ALL` order is indexed by
// `format as usize`.
const _: () = {
    let mut i = 0;
    while i < PixelFormat::ALL.len() {
        assert!(PixelFormat::ALL[i] as usize == i);
        i += 1;
    }
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub width: u32,
    pub height: u32,
    /// Row pitch in pixels; at least `width`.
    pub pitch: u32,
    pub format: PixelFormat,
}

impl Attributes {
    /// Bytes of a buffer with these attributes, or `None` outside limits:
    /// the pitch in pixels times the height times the format's bytes per
    /// pixel. At most 8192 * 8192 * 8 bytes, so it cannot overflow.
    fn bytes(self) -> Option<u64> {
        let ok = (1..=MAX_EXTENT).contains(&self.width)
            && (1..=MAX_EXTENT).contains(&self.height)
            && (self.width..=MAX_EXTENT).contains(&self.pitch);
        ok.then(|| {
            u64::from(self.pitch)
                * u64::from(self.height)
                * u64::from(self.format.bytes_per_pixel())
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct Registered {
    mapping: Mapping,
    range: ByteRange,
    attributes: Attributes,
}

/// The last accepted flip of a display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flip {
    /// The buffer shown, or `None` for a blank flip.
    pub shown: Option<Shown>,
    /// The caller's flip argument, returned unchanged.
    pub argument: u64,
    /// The submission count when the flip was accepted. A flip a submission
    /// carries counts that submission, whose earlier commands published
    /// before it and whose later ones run after it.
    pub after: u64,
}

/// The buffer a flip shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub index: u32,
    /// The buffer's canonical backing version when the flip was accepted:
    /// it includes every earlier submission's writes.
    pub version: u64,
}

#[derive(Debug, Default)]
struct Display {
    buffers: [Option<Registered>; MAX_BUFFERS],
    flips: u64,
    last: Option<Flip>,
}

type Displays = [Option<Display>; MAX_DISPLAYS];

/// One queue's submission and display state.
pub struct Provider {
    scheduler: Scheduler,
    capture: Option<Capture>,
    #[cfg(windows)]
    presentation: Option<presentation::Presentation>,
    finished: Option<Result<(), crate::schedule::Error>>,
    executor: Executor,
    displays: Displays,
    /// Submissions accepted, each complete before `submit` returned.
    submitted: u64,
    /// Whether the device can present a display buffer of each format,
    /// indexed by `format as usize`. Queried once, when the device was
    /// created.
    displayable: [bool; PixelFormat::ALL.len()],
}

impl Provider {
    pub fn new(scheduler: Scheduler) -> Self {
        let executor = Executor::new(scheduler.device_waves());
        let displayable = scheduler.display_formats();
        Self {
            scheduler,
            capture: None,
            #[cfg(windows)]
            presentation: None,
            finished: None,
            executor,
            displays: Default::default(),
            submitted: 0,
            displayable,
        }
    }

    /// Select bounded offscreen capture before any display or submission exists.
    /// Only linear sRGB RGBA8/BGRA8 layouts are admitted in this mode.
    pub fn enable_capture(&mut self) -> Result<Capture, Error> {
        if self.output_selected()
            || self.displays.iter().any(Option::is_some)
            || self.submitted != 0
            || self.finished.is_some()
        {
            return Err(Error::BufferInUse);
        }
        let capture = Capture::default();
        self.capture = Some(capture.clone());
        Ok(capture)
    }

    fn output_selected(&self) -> bool {
        #[cfg(windows)]
        if self.presentation.is_some() {
            return true;
        }
        self.capture.is_some()
    }

    /// Install a window owned by the session's calling thread before admission.
    /// Capture and presentation are exclusive. At most one guest display is open.
    #[cfg(windows)]
    pub fn enable_presentation(
        &mut self,
        screen: crate::screen::WindowScreen,
    ) -> Result<PresentationObserver, Error> {
        if self.output_selected()
            || self.displays.iter().any(Option::is_some)
            || self.submitted != 0
            || self.finished.is_some()
        {
            return Err(Error::BufferInUse);
        }
        let presentation = presentation::Presentation::new(self.memory().clone(), screen);
        let observer = presentation.observer.clone();
        self.presentation = Some(presentation);
        Ok(observer)
    }

    /// Pump only owned snapshots and window messages, without guest memory access.
    /// None means no window; Some(true) requests orderly session cancellation.
    #[cfg(windows)]
    pub fn poll_presentation(&mut self) -> Result<Option<bool>, Error> {
        if self.finished.is_some() {
            return Ok(None);
        }
        self.presentation
            .as_mut()
            .map(|p| p.pump().map_err(Error::Presentation))
            .transpose()
    }

    /// Stop admission and finish the scheduler before canonical storage closes.
    /// A failed finish remains failed; Drop never turns it into a success.
    pub fn finish(&mut self) -> Result<(), crate::schedule::Error> {
        if let Some(result) = self.finished {
            return result;
        }
        let result = self.scheduler.finish();
        #[cfg(windows)]
        let result = if let Some(p) = &mut self.presentation {
            let presented = p.finish();
            let result = result.and(presented);
            p.observer.finished(result.is_ok());
            result
        } else {
            result
        };
        self.finished = Some(result);
        if let Some(capture) = &self.capture {
            capture.finished(result.is_ok());
        }
        result
    }

    /// Whether the device can present a display buffer of `format`
    /// ([`Error::UnsupportedFormat`] names the features this needs). O(1).
    pub fn supports(&self, format: PixelFormat) -> bool {
        self.displayable[format as usize]
    }

    pub fn scheduler(&mut self) -> &mut Scheduler {
        &mut self.scheduler
    }

    fn memory(&self) -> &Memory {
        self.scheduler.memory()
    }

    /// Opens a display and returns its handle. O(MAX_DISPLAYS).
    pub fn open_display(&mut self) -> Result<u32, Error> {
        if self.finished.is_some() {
            return Err(Error::Shutdown);
        }
        #[cfg(windows)]
        if self.presentation.is_some() && self.displays.iter().any(Option::is_some) {
            return Err(Error::Capacity);
        }
        let slot = self
            .displays
            .iter()
            .position(Option::is_none)
            .ok_or(Error::Capacity)?;
        self.displays[slot] = Some(Display::default());
        Ok(slot as u32 + 1)
    }

    /// Closes a display, dropping its registrations. A closed handle is
    /// invalid until it is returned by a later open.
    pub fn close_display(&mut self, display: u32) -> Result<(), Error> {
        let slot = slot(&self.displays, display)?;
        self.displays[slot] = None;
        Ok(())
    }

    /// Whether `display` is an open display's handle. O(1).
    pub fn is_open(&self, display: u32) -> bool {
        slot(&self.displays, display).is_ok()
    }

    fn display(&mut self, display: u32) -> Result<&mut Display, Error> {
        let slot = slot(&self.displays, display)?;
        self.displays[slot].as_mut().ok_or(Error::InvalidDisplay)
    }

    /// Registers the buffer at `address` with `attributes` as `index` of
    /// `display`. The device must support its format ([`Self::supports`]),
    /// and its whole range (pitch * height * bytes per pixel) must be mapped
    /// readable in one mapping. O(log M) for M mappings.
    pub fn register_buffer(
        &mut self,
        display: u32,
        index: u32,
        address: GuestVa,
        attributes: Attributes,
    ) -> Result<(), Error> {
        if self.finished.is_some() {
            return Err(Error::Shutdown);
        }
        let bytes = attributes.bytes().ok_or(Error::InvalidAttributes)?;
        if self.output_selected() {
            capture::attributes(attributes)?
                .bytes()
                .map_err(Error::Capture)?;
        }
        // Checked with the attributes, before the display, as the other
        // attribute and range errors are; the registration service checks
        // the handle first, so a guest sees `EBADF` for a closed display.
        if !self.supports(attributes.format) {
            return Err(Error::UnsupportedFormat(attributes.format));
        }
        let range = ByteRange::new(address, bytes).map_err(Error::InvalidRange)?;
        let mapping = self.memory().resolve(range).map_err(Error::InvalidRange)?;
        // A read lease proves the range is readable now.
        self.memory()
            .try_lease_read(mapping)
            .map_err(Error::InvalidRange)?;
        let d = self.display(display)?;
        let entry = d
            .buffers
            .get_mut(index as usize)
            .ok_or(Error::InvalidBuffer)?;
        if entry.is_some() {
            return Err(Error::BufferInUse);
        }
        *entry = Some(Registered {
            mapping,
            range,
            attributes,
        });
        Ok(())
    }

    pub fn unregister_buffer(&mut self, display: u32, index: u32) -> Result<(), Error> {
        let d = self.display(display)?;
        match d.buffers.get_mut(index as usize) {
            Some(entry @ Some(_)) => {
                *entry = None;
                Ok(())
            }
            _ => Err(Error::InvalidBuffer),
        }
    }

    pub fn attributes(&mut self, display: u32, index: u32) -> Result<Attributes, Error> {
        let d = self.display(display)?;
        d.buffers
            .get(index as usize)
            .copied()
            .flatten()
            .map(|r| r.attributes)
            .ok_or(Error::InvalidBuffer)
    }

    /// Decodes the `dwords` of commands at `commands` from canonical memory
    /// and executes them in order. Every earlier submission has published,
    /// so this is the commands' fetch point. A flip the commands carry is
    /// [`Provider::show`] at its place in that order; its refusal is
    /// [`submission::Error::Flip`]. Returns the submission number and what
    /// it did; on failure nothing after the refused command ran, and the
    /// number is not issued: the next submission takes it, so a flip the
    /// refused submission performed counts that next submission too.
    pub fn submit(
        &mut self,
        queue: Queue,
        commands: GuestVa,
        dwords: u32,
    ) -> Result<(u64, Report), Error> {
        if self.finished.is_some() {
            return Err(Error::Shutdown);
        }
        let decoded =
            decode::decode(self.memory(), queue, commands, dwords).map_err(Error::Decode)?;
        let Self {
            scheduler,
            executor,
            displays,
            capture,
            #[cfg(windows)]
            presentation,
            submitted,
            ..
        } = self;
        let after = *submitted + 1;
        let report = executor
            .execute_presenting(scheduler, &decoded, |memory, command, flip| {
                show(
                    memory,
                    displays,
                    capture.as_ref(),
                    #[cfg(windows)]
                    presentation.as_mut(),
                    flip.display,
                    (flip.index, flip.argument),
                    after,
                )
                .map(drop)
                .map_err(|error| submission::Error::Flip {
                    command,
                    error: Box::new(error),
                })
            })
            .map_err(Error::Execute)?;
        *submitted = after;
        if let Some(capture) = capture {
            capture.submitted(after);
        }
        #[cfg(windows)]
        if let Some(p) = presentation {
            p.observer.submitted(after);
        }
        Ok((after, report))
    }

    /// Whether submission `id` completed: every accepted submission did
    /// before `submit` returned. An id never returned is not complete.
    pub fn completed(&self, id: u64) -> bool {
        (1..=self.submitted).contains(&id)
    }

    /// Flips `display` to buffer `index`, after every earlier submission.
    /// Fails with [`Error::StaleBuffer`] if its range was unmapped or
    /// remapped since registration, and with [`Error::InvalidRange`] while
    /// it can't be read (`Busy` under a CPU writer's lease). O(log M).
    pub fn flip(&mut self, display: u32, index: u32, argument: u64) -> Result<Flip, Error> {
        // No index above `i32::MAX` is registered.
        let index = i32::try_from(index).unwrap_or(i32::MIN);
        self.show(display, index, argument)
    }

    /// Flips `display` to no buffer (a blank output), after every earlier
    /// submission. O(1).
    pub fn blank(&mut self, display: u32, argument: u64) -> Result<Flip, Error> {
        self.show(display, BLANK, argument)
    }

    /// [`Provider::flip`] for an index of at least 0, [`Provider::blank`]
    /// for -1, and [`Error::InvalidBuffer`] for any other index of an open
    /// display. The display is checked first. O(log M).
    pub fn show(&mut self, display: u32, index: i32, argument: u64) -> Result<Flip, Error> {
        if self.finished.is_some() {
            return Err(Error::Shutdown);
        }
        let memory = self.scheduler.memory();
        show(
            memory,
            &mut self.displays,
            self.capture.as_ref(),
            #[cfg(windows)]
            self.presentation.as_mut(),
            display,
            (index, argument),
            self.submitted,
        )
    }

    /// Flips accepted on `display` and the last one.
    pub fn flip_status(&mut self, display: u32) -> Result<(u64, Option<Flip>), Error> {
        let d = self.display(display)?;
        Ok((d.flips, d.last))
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        // Also covers launcher refusal before the session takes ownership.
        // Scheduler failure keeps its existing quarantine/drop semantics.
        let _ = self.finish();
    }
}

/// The buffer index of a blank flip.
const BLANK: i32 = -1;

/// The slot of open display `display`. O(1).
fn slot(displays: &Displays, display: u32) -> Result<usize, Error> {
    let slot = (display as usize).wrapping_sub(1);
    match displays.get(slot) {
        Some(Some(_)) => Ok(slot),
        _ => Err(Error::InvalidDisplay),
    }
}

/// Flips `display` to buffer `index` (-1: blank) and records the flip as
/// accepted after `after` submissions. See [`Provider::show`]. O(log M).
fn show(
    memory: &Memory,
    displays: &mut Displays,
    capture: Option<&Capture>,
    #[cfg(windows)] mut presentation: Option<&mut presentation::Presentation>,
    display: u32,
    request: (i32, u64),
    after: u64,
) -> Result<Flip, Error> {
    let (index, argument) = request;
    let slot = slot(displays, display)?;
    #[cfg(windows)]
    if let Some(p) = &presentation {
        p.admit().map_err(Error::Presentation)?;
    }
    let d = displays[slot].as_mut().ok_or(Error::InvalidDisplay)?;
    let shown = match index {
        BLANK => {
            #[cfg(windows)]
            if let Some(p) = &mut presentation {
                p.accept(
                    crate::display::Frame {
                        attributes: None,
                        pixels: Vec::new(),
                        version: None,
                    },
                    argument,
                )
                .map_err(Error::Presentation)?;
            }
            if let Some(capture) = capture {
                capture.blank();
            }
            None
        }
        ..BLANK => return Err(Error::InvalidBuffer),
        _ => {
            let registered = d
                .buffers
                .get(index as usize)
                .copied()
                .flatten()
                .ok_or(Error::InvalidBuffer)?;
            if memory.resolve(registered.range).ok() != Some(registered.mapping) {
                return Err(Error::StaleBuffer);
            }
            // Only a retired mapping is stale; a busy one (a CPU writer holds
            // it) is a transient refusal, not a changed buffer.
            let lease = memory
                .try_lease_read(registered.mapping)
                .map_err(|e| match e {
                    nw_memory::Error::StaleMapping => Error::StaleBuffer,
                    e => Error::InvalidRange(e),
                })?;
            let (_, version) = lease.backing_version().map_err(Error::InvalidRange)?;
            if let Some(capture) = capture {
                // The retained lease also pins the accepted flip's version.
                let frame = crate::display::Frame::capture_registered(
                    memory,
                    registered.mapping,
                    registered.range,
                    capture::attributes(registered.attributes)?,
                )
                .map_err(Error::Capture)?;
                capture.accept(frame);
            }
            #[cfg(windows)]
            if let Some(p) = &mut presentation {
                let frame = crate::display::Frame::capture_registered(
                    memory,
                    registered.mapping,
                    registered.range,
                    capture::attributes(registered.attributes)?,
                )
                .map_err(Error::Presentation)?;
                p.accept(frame, argument).map_err(Error::Presentation)?;
            }
            Some(Shown {
                index: index as u32,
                version,
            })
        }
    };
    let flip = Flip {
        shown,
        argument,
        after,
    };
    d.flips += 1;
    d.last = Some(flip);
    Ok(flip)
}
#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "provider/capture_tests.rs"]
mod capture_tests;

#[cfg(all(test, windows))]
#[path = "provider/presentation_tests.rs"]
mod presentation_tests;
