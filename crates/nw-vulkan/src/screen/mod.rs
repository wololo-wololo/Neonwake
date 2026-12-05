//! Presents captured guest display frames in a Win32 window (#144). Windows only.
//!
//! Each frame in flight owns a slot: its staging memory, an acquire and a
//! render semaphore and a present fence. A slot, and the flip it showed,
//! retires only when both its submission's timeline value and its present
//! fence have signaled. Frames of the window's size and format are copied
//! straight into the swapchain image; others are scaled with a blit, keeping
//! their aspect ratio. A window with no area shows nothing and reports
//! `Shown::Hidden`. Any failure with unknown completion quarantines the
//! device, the surface and the window until the process exits.

mod record;
mod swapchain;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use ash::khr::{surface, swapchain as khr_swapchain};
use ash::vk;
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, SW_RESTORE};

use self::record::{Transfer, record};
use self::swapchain::{Chain, Staging, format_of};
use crate::display::{FlipId, Frame, PixelFormat, Screen, Shown};
use crate::gpu::{Buffer, Call, Features, Gpu, Object, TIMEOUT_NS, injected};
use crate::messages::Messages;
use crate::present::Window;
use crate::{Context, Error};

/// Frames that can be queued for presentation at once.
pub const SLOTS: usize = 2;
/// Swapchain replacements per `show` while it is out of date. After that the
/// frame is offered again at the next pump.
const ATTEMPTS: u32 = 4;
/// Consecutive frames of another supported byte order before the swapchain
/// switches to it. Until then, those frames are converted by the blit.
const FORMAT_SWITCH: u32 = 8;
/// Read-back images kept for diagnostics; older ones are dropped.
pub const MAX_CAPTURES: usize = 16;
/// Batch ids of staging resources. Frame batches use timeline values, which
/// stay far below this.
const RESOURCE_BATCH: u64 = 1 << 62;

/// Counters describing presentation and swapchain activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenStats {
    pub presented: u64,
    pub hidden: u64,
    /// Frames copied unscaled into the swapchain image.
    pub direct: u64,
    /// Frames scaled or converted with a blit.
    pub scaled: u64,
    pub blank: u64,
    /// Swapchains replaced after the first.
    pub recreated: u64,
    pub out_of_date: u64,
    pub suboptimal: u64,
    /// `show` calls that found no swapchain image free and queued nothing.
    pub not_ready: u64,
}

/// Whether a screen's Vulkan instance runs the Khronos validation layer.
/// Tests and diagnostics validate; an ordinary host need not have the layer.
/// The choice is explicit and reported by [`WindowScreen::validation`], never
/// taken from the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Validation {
    /// Core and synchronization validation; creation fails without the
    /// layer, and any message fails the screen.
    Enabled,
    /// No layer or messenger is requested, so no message can be reported.
    Disabled,
}

/// What one attempt to present did.
enum Attempt {
    Presented,
    /// Nothing was queued and the slot is idle again: retry after replacing
    /// the swapchain.
    OutOfDate,
    /// No swapchain image is free yet; nothing was queued.
    NotReady,
}

/// A presented swapchain image, read back after its presentation retired.
#[derive(Debug)]
pub struct Capture {
    pub id: FlipId,
    pub extent: (u32, u32),
    /// The swapchain's byte order.
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
}

pub(in crate::screen) struct Busy {
    /// Timeline value of the frame's submission and id of its batch.
    value: u64,
    /// Whether a presentation will signal the slot's fence.
    presenting: bool,
    /// The flip to report when the slot retires; none after out of date.
    id: Option<FlipId>,
    readback: Option<(Buffer, vk::Extent2D, vk::Format)>,
}

pub(in crate::screen) struct Slot {
    // Safety invariant: owned by `gpu`. Unsignaled with no pending operation
    // while `busy` is none.
    acquired: vk::Semaphore,
    rendered: vk::Semaphore,
    // Safety invariant: owned by `gpu`, unsignaled while `busy` is none, and
    // attached to at most one presentation.
    fence: vk::Fence,
    pub(in crate::screen) busy: Option<Busy>,
    pub(in crate::screen) staging: Option<Staging>,
}

pub struct WindowScreen {
    // Safety invariant: created with the swapchain and swapchain-maintenance
    // extensions, from an instance with the surface extensions.
    pub(in crate::screen) gpu: Gpu,
    // Safety invariant: `window` is initialized iff `self.surface != vk::SurfaceKHR::null()`,
    // and `surface` was created for this window.
    window: ManuallyDrop<Window>,
    surface_fns: surface::Instance,
    // Safety invariant: live child of the instance in `gpu`, or null once
    // destroyed.
    pub(in crate::screen) surface: vk::SurfaceKHR,
    pub(in crate::screen) swapchain_fns: khr_swapchain::Device,
    // Safety invariant: if present, a live swapchain of `surface` and `gpu`.
    pub(in crate::screen) chain: Option<Chain>,
    pub(in crate::screen) stale: bool,
    /// Consecutive frames whose byte order differs from the swapchain's,
    /// and the last flip counted.
    other_format: u32,
    counted: Option<FlipId>,
    pub(in crate::screen) physical: vk::PhysicalDevice,
    /// Supported 8-bit UNORM surface formats with the sRGB color space.
    formats: Vec<vk::Format>,
    pub(in crate::screen) slots: Vec<Slot>,
    /// Slots with an unretired presented frame, in show order.
    order: VecDeque<usize>,
    /// The last timeline value submitted.
    value: u64,
    batch: u64,
    pub(in crate::screen) readback: bool,
    captures: VecDeque<Capture>,
    pub(in crate::screen) stats: ScreenStats,
    messages: Messages,
    /// Actual instance choice, retained after the GPU context is finalized.
    validation: Validation,
    failed: bool,
    /// The result of the teardown in `finish`, returned again by later calls.
    finished: Option<Result<(), Error>>,
}

impl Drop for WindowScreen {
    fn drop(&mut self) {
        if self.surface == vk::SurfaceKHR::null() {
            return;
        }
        // Presentations that have finished are released first, with the same
        // non-waiting checks as `retire`, so a screen dropped without
        // `retire` or `finish` keeps only work whose completion is unknown.
        // A failed check marks the screen failed, and everything is kept.
        if !self.failed {
            // Nobody can take captures of frames retired here, so they are not
            // downloaded. Their buffers stay owned by their batches.
            for busy in self.slots.iter_mut().filter_map(|slot| slot.busy.as_mut()) {
                busy.readback = None;
            }
            let _ = self.retire_finished(&mut Vec::new());
        }
        let presenting = self
            .slots
            .iter()
            .any(|slot| slot.busy.as_ref().is_some_and(|busy| busy.presenting));
        if self.gpu.is_idle() && !presenting {
            self.destroy_surface();
        } else {
            // Unknown completion retains every dependent object.
            self.gpu.mark_unknown();
        }
    }
}

impl WindowScreen {
    /// Opens a window of outer size `size` and a validated device at
    /// `device_index` that presents to it. With `readback`, every presented
    /// image is also copied back for [`Self::take_captures`]. The same as
    /// [`Self::with_validation`] with [`Validation::Enabled`].
    pub fn new(device_index: usize, size: (i32, i32), readback: bool) -> Result<Self, Error> {
        Self::with_validation(device_index, size, readback, Validation::Enabled)
    }

    /// As [`Self::new`], with an explicit validation choice.
    pub fn with_validation(
        device_index: usize,
        size: (i32, i32),
        readback: bool,
        validation: Validation,
    ) -> Result<Self, Error> {
        let context = Context::new(validation == Validation::Enabled, true)?;
        let validation = if context.validating() {
            Validation::Enabled
        } else {
            Validation::Disabled
        };
        let devices = context.devices()?;
        let &physical = devices.get(device_index).ok_or(Error::DevicesChanged)?;
        // SAFETY: `physical` was enumerated from `context`.
        let profile = unsafe { context.profile(physical) };
        // SAFETY: as above.
        let family = unsafe { context.graphics_compute_family(physical) };
        let (Some(family), true) = (family, profile.is_supported()) else {
            return Err(Error::UnsupportedDevice);
        };
        let window = Window::with_names(size, "NeonwakeGuestScreen", "Neonwake")?;
        let messages = context.messages();
        // SAFETY: a supported profile means Vulkan 1.3 with `synchronization2`,
        // `dynamicRendering` and timeline semaphores; `family` is a graphics
        // and compute family of `physical`, which came from `context`, whose
        // surface extensions the swapchain extension depends on.
        let gpu = unsafe {
            Gpu::new(
                context,
                physical,
                family,
                &[khr_swapchain::NAME, ash::ext::swapchain_maintenance1::NAME],
                Features::default(),
            )
        }?;
        let context = gpu.context();
        let (surface_fns, win32) = context.surface_fns();
        let info = vk::Win32SurfaceCreateInfoKHR::default()
            .hinstance(window.module as vk::HINSTANCE)
            .hwnd(window.hwnd as vk::HWND);
        // SAFETY: a live instance with the Win32 surface extension and a live
        // window of this thread, destroyed only after the surface. On failure
        // no surface exists, and `gpu` and `window` drop normally.
        let surface = unsafe { win32.create_win32_surface(&info, None) }?;
        let swapchain_fns = khr_swapchain::Device::new(&context.instance, gpu.device());
        let mut screen = Self {
            gpu,
            window: ManuallyDrop::new(window),
            surface_fns,
            surface,
            swapchain_fns,
            chain: None,
            stale: true,
            other_format: 0,
            counted: None,
            physical,
            formats: Vec::new(),
            slots: Vec::new(),
            order: VecDeque::new(),
            value: 0,
            batch: RESOURCE_BATCH,
            readback,
            captures: VecDeque::new(),
            stats: ScreenStats::default(),
            messages,
            validation,
            failed: false,
            finished: None,
        };
        // SAFETY: `physical` and `family` belong to this instance, and the
        // surface is live.
        let supported = unsafe {
            screen
                .surface_fns
                .get_physical_device_surface_support(physical, family, surface)
        }?;
        if !supported {
            return Err(Error::UnsupportedSurface);
        }
        // SAFETY: as above.
        let formats = unsafe {
            screen
                .surface_fns
                .get_physical_device_surface_formats(physical, surface)
        }?;
        screen.formats = [vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM]
            .into_iter()
            .filter(|&wanted| {
                formats.iter().any(|f| {
                    f.format == wanted && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
                })
            })
            .collect();
        if screen.formats.is_empty() {
            return Err(Error::UnsupportedSurface);
        }
        for _ in 0..SLOTS {
            let acquired = screen.gpu.semaphore()?;
            let rendered = screen.gpu.semaphore()?;
            // SAFETY: live device and default, unsignaled fence info.
            let fence = unsafe {
                screen
                    .gpu
                    .device()
                    .create_fence(&vk::FenceCreateInfo::default(), None)
            }?;
            // SAFETY: a new, uniquely owned child of this device.
            unsafe { screen.gpu.own(Object::Fence(fence)) };
            screen.slots.push(Slot {
                acquired,
                rendered,
                fence,
                busy: None,
                staging: None,
            });
        }
        Ok(screen)
    }

    fn ensure_open(&self) -> Result<(), Error> {
        if self.surface == vk::SurfaceKHR::null() {
            Err(Error::InvalidState)
        } else if self.failed {
            Err(Error::CompletionUnknown)
        } else {
            Ok(())
        }
    }

    /// Pump the owning thread's messages without destroying the surface's window.
    pub fn close_requested(&self) -> Result<bool, Error> {
        self.ensure_open()?;
        Ok(self.window.close_requested())
    }

    #[cfg(test)]
    pub(crate) fn request_close(&self) {
        self.ensure_open().unwrap();
        // SAFETY: ensure_open proves the manually owned window has not been
        // destroyed. WindowScreen is not Send, so this is its creation thread.
        // WM_CLOSE has no pointer arguments; the callback only sets its flag.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                self.window.hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                0,
                0,
            )
        };
    }

    /// Cumulative presentation and swapchain counters.
    pub fn stats(&self) -> ScreenStats {
        self.stats
    }

    /// Whether this screen's instance runs the validation layer, as created.
    pub fn validation(&self) -> Validation {
        self.validation
    }

    /// Validation messages so far. Nothing is submitted after one. Always
    /// empty without validation.
    pub fn messages(&self) -> Vec<String> {
        self.messages.snapshot()
    }

    /// Objects held by retained batches: staging resources and frames in flight.
    pub fn retained_objects(&self) -> usize {
        self.gpu.retained_objects()
    }

    /// Drains and returns captured read-back images in presentation order.
    pub fn take_captures(&mut self) -> Vec<Capture> {
        self.captures.drain(..).collect()
    }

    /// The window's current drawable size, `(0, 0)` while minimized.
    pub fn surface_extent(&mut self) -> Result<(u32, u32), Error> {
        let caps = self.capabilities()?;
        Ok((caps.current_extent.width, caps.current_extent.height))
    }

    /// Resizes the presentation window's outer dimensions to `size`.
    pub fn resize_window(&mut self, size: (i32, i32)) -> Result<(), Error> {
        self.ensure_open()?;
        self.window.resize(size)
    }

    /// Minimizes the presentation window.
    pub fn minimize_window(&mut self) -> Result<(), Error> {
        self.ensure_open()?;
        self.window.show(SW_MINIMIZE);
        Ok(())
    }

    /// Restores the presentation window from minimized state.
    pub fn restore_window(&mut self) -> Result<(), Error> {
        self.ensure_open()?;
        self.window.show(SW_RESTORE);
        Ok(())
    }

    fn capabilities(&mut self) -> Result<vk::SurfaceCapabilitiesKHR, Error> {
        self.ensure_open()?;
        self.window.pump();
        // SAFETY: `ensure_open` proved `self.surface != null`, `physical`
        // belongs to this instance, and `self.window` is live.
        let caps = unsafe {
            self.surface_fns
                .get_physical_device_surface_capabilities(self.physical, self.surface)
        }?;
        if caps.current_extent.width == u32::MAX {
            // Win32 surfaces always report their window's size.
            return Err(Error::UnsupportedSurface);
        }
        Ok(caps)
    }

    fn fail(&mut self, error: Error) -> Error {
        self.failed = true;
        self.gpu.mark_unknown();
        error
    }

    fn check_messages(&self) -> Result<(), Error> {
        if self.messages.is_empty() {
            Ok(())
        } else {
            Err(Error::Validation)
        }
    }

    pub(super) fn next_batch(&mut self) -> u64 {
        self.batch += 1;
        self.batch
    }

    /// Waits until slot `index`'s submission and presentation have finished.
    pub(super) fn wait_slot(&mut self, index: usize) -> Result<(), Error> {
        let Some(busy) = &self.slots[index].busy else {
            return Ok(());
        };
        let (value, presenting, fence) = (busy.value, busy.presenting, self.slots[index].fence);
        let result = self.gpu.wait(value).and_then(|_| {
            if !presenting {
                return Ok(());
            }
            injected(Call::PresentWait)?;
            // SAFETY: a live owned fence attached to this slot's only presentation.
            unsafe {
                self.gpu
                    .device()
                    .wait_for_fences(&[fence], true, TIMEOUT_NS)
            }
            .map_err(Error::from)
        });
        result.map_err(|e| self.fail(e))
    }

    /// Frees slot `index` after [`Self::wait_slot`] or an observed signal of
    /// both its timeline value and fence, and returns the flip it showed.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the slot's submission and presentation, if
    /// any, have completed.
    unsafe fn release_slot(&mut self, index: usize) -> Result<Option<FlipId>, Error> {
        let Some(busy) = self.slots[index].busy.take() else {
            return Ok(None);
        };
        if let (Some((buffer, extent, format)), Some(id)) = (busy.readback, busy.id) {
            // SAFETY: an unmapped host-visible buffer of `gpu` that the
            // completed submission filled and made available to the host.
            let pixels = unsafe { self.gpu.download(buffer) }?;
            if self.captures.len() == MAX_CAPTURES {
                self.captures.pop_front();
            }
            let format = if format == vk::Format::B8G8R8A8_UNORM {
                PixelFormat::Bgra8Srgb
            } else {
                PixelFormat::Rgba8Srgb
            };
            self.captures.push_back(Capture {
                id,
                extent: (extent.width, extent.height),
                format,
                pixels,
            });
        }
        // SAFETY: the caller proved that the batch's work has completed.
        unsafe { self.gpu.retire(busy.value) };
        if busy.presenting {
            let fence = self.slots[index].fence;
            // SAFETY: the fence's only presentation has signaled it.
            unsafe { self.gpu.device().reset_fences(&[fence]) }?;
        }
        Ok(busy.id)
    }

    /// Releases, in show order, each presented slot whose timeline value has
    /// been reached and whose present fence has signaled, without waiting,
    /// and appends its flip to `done`. A failed check marks the screen failed.
    fn retire_finished(&mut self, done: &mut Vec<FlipId>) -> Result<(), Error> {
        let completed = self.gpu.completed().map_err(|e| self.fail(e))?;
        while let Some(&index) = self.order.front() {
            let Some(busy) = &self.slots[index].busy else {
                return Err(self.fail(Error::InvalidRequest));
            };
            if busy.value > completed {
                break;
            }
            let fence = self.slots[index].fence;
            let status = injected(Call::PresentWait).and_then(|()| {
                // SAFETY: a live fence of this device.
                unsafe { self.gpu.device().get_fence_status(fence) }.map_err(Error::from)
            });
            match status {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => return Err(self.fail(e)),
            }
            // SAFETY: the timeline reached the slot's value and its present
            // fence signaled.
            let id = unsafe { self.release_slot(index) }.map_err(|e| self.fail(e))?;
            self.order.pop_front();
            done.extend(id);
        }
        Ok(())
    }

    fn destroy_surface(&mut self) {
        if self.surface == vk::SurfaceKHR::null() {
            return;
        }
        if let Some(chain) = self.chain.take() {
            // SAFETY: every presentation's fence has signaled and the queue is idle.
            unsafe { self.swapchain_fns.destroy_swapchain(chain.handle, None) };
        }
        // SAFETY:
        // - `self.surface` is a live `VkSurfaceKHR` of `self.gpu`'s instance,
        //   with no swapchain remaining (`self.chain` was destroyed above), and
        //   no swapchain or surface operation is pending.
        // - By field invariant, `self.window` is initialized whenever
        //   `self.surface` is non-null, and `destroy_surface` runs before
        //   `ManuallyDrop::drop(&mut self.window)`.
        // - Setting `self.surface = null` immediately afterwards ensures neither
        //   handle nor `self.window` can be accessed or dropped again.
        unsafe {
            self.surface_fns.destroy_surface(self.surface, None);
            ManuallyDrop::drop(&mut self.window);
        }
        self.surface = vk::SurfaceKHR::null();
    }

    /// The frame's byte order, if the surface supports it.
    fn wanted(&self, frame: &Frame) -> Option<vk::Format> {
        let wanted = format_of(frame.attributes?.format);
        self.formats.contains(&wanted).then_some(wanted)
    }

    /// One attempt to present `frame` in idle slot `index`.
    fn attempt(
        &mut self,
        index: usize,
        id: FlipId,
        frame: &Frame,
        caps: &vk::SurfaceCapabilitiesKHR,
    ) -> Result<Attempt, Error> {
        if self.slots.get(index).is_none_or(|s| s.busy.is_some()) {
            return Err(Error::InvalidRequest);
        }
        let extent = caps.current_extent;
        let current = self.chain.as_ref().map(|c| c.format);
        let resize = self.stale || self.chain.as_ref().is_none_or(|c| c.extent != extent);
        // The byte order follows the frames only when the swapchain is
        // replaced anyway, or after a run of frames in another one, so that
        // alternating formats never replace it on every frame.
        let format = match (current, self.wanted(frame)) {
            (Some(c), Some(w)) if w != c && (resize || self.other_format >= FORMAT_SWITCH) => w,
            (Some(c), _) => c,
            (None, w) => w.unwrap_or(self.formats[0]),
        };
        if resize || current != Some(format) {
            if !self.recreate(caps, format)? {
                return Ok(Attempt::OutOfDate);
            }
            self.other_format = 0;
        }
        let copy = self.plan(index, frame)?;
        if let Transfer::Direct { buffer, .. } | Transfer::Scaled { buffer, .. } = copy {
            let staging = self.slots[index].staging.as_ref();
            if staging.is_none_or(|s| s.holds != Some(id)) {
                // SAFETY: `index` is idle, so no pending work uses its staging
                // buffer, which has `frame.pixels.len()` bytes and is unmapped.
                unsafe { self.gpu.upload(buffer, &frame.pixels) }?;
            }
            if let Some(staging) = self.slots[index].staging.as_mut() {
                staging.holds = Some(id);
            }
        }
        let Some(chain) = &self.chain else {
            return Err(Error::InvalidRequest);
        };
        let (handle, slot) = (chain.handle, &self.slots[index]);
        let (acquired, rendered, fence) = (slot.acquired, slot.rendered, slot.fence);
        // SAFETY: a live swapchain and an unsignaled semaphore with no pending
        // operation: the slot is idle. A zero timeout never waits.
        let result = unsafe {
            self.swapchain_fns
                .acquire_next_image(handle, 0, acquired, vk::Fence::null())
        };
        let image = match result {
            Ok((image, suboptimal)) => {
                self.stale |= suboptimal;
                self.stats.suboptimal += u64::from(suboptimal);
                image
            }
            // No image was acquired, so the semaphore has no pending signal.
            Err(vk::Result::NOT_READY | vk::Result::TIMEOUT) => {
                self.stats.not_ready += 1;
                return Ok(Attempt::NotReady);
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.stale = true;
                self.stats.out_of_date += 1;
                return Ok(Attempt::OutOfDate);
            }
            Err(e) => return Err(self.fail(e.into())),
        };
        // From here the acquire's signal is pending. If the frame stops before
        // a submission waits for it, completion is unknown.
        let target = self
            .chain
            .as_ref()
            .and_then(|c| c.images.get(image as usize).copied());
        let Some(target) = target else {
            return Err(self.fail(Error::InvalidRequest));
        };
        match self.submit(index, id, target, extent, &copy, acquired, rendered) {
            Ok(()) => {}
            Err(e) => return Err(self.fail(e)),
        }
        let (semaphores, swapchains, images) = ([rendered], [handle], [image]);
        let fences = [fence];
        let mut retirement = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
        let info = vk::PresentInfoKHR::default()
            .push_next(&mut retirement)
            .wait_semaphores(&semaphores)
            .swapchains(&swapchains)
            .image_indices(&images);
        if let Some(busy) = &mut self.slots[index].busy {
            busy.presenting = true;
        }
        let queue = self.gpu.queue();
        // SAFETY: a queue that supports presentation to this surface, an
        // acquired image moved to `PRESENT_SRC_KHR` by the submission that
        // signals `rendered`, and an unsignaled fence of this device attached
        // to no other presentation. `&mut self` gives exclusive queue access.
        match unsafe { self.swapchain_fns.queue_present(queue, &info) } {
            Ok(suboptimal) => {
                self.stale |= suboptimal;
                self.stats.suboptimal += u64::from(suboptimal);
                Ok(Attempt::Presented)
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                // The presentation's semaphore wait and fence still run. The
                // frame was not shown: wait, free the slot and try again.
                self.stale = true;
                self.stats.out_of_date += 1;
                if let Some(busy) = &mut self.slots[index].busy {
                    busy.id = None;
                }
                self.wait_slot(index)?;
                // SAFETY: `wait_slot` observed both signals.
                unsafe { self.release_slot(index) }.map_err(|e| self.fail(e))?;
                Ok(Attempt::OutOfDate)
            }
            Err(e) => Err(self.fail(e.into())),
        }
    }

    /// Records and submits the frame into acquired `target`, signaling
    /// `rendered`, and marks slot `index` busy.
    #[expect(clippy::too_many_arguments, reason = "one frame's resources")]
    fn submit(
        &mut self,
        index: usize,
        id: FlipId,
        target: vk::Image,
        extent: vk::Extent2D,
        copy: &Transfer,
        acquired: vk::Semaphore,
        rendered: vk::Semaphore,
    ) -> Result<(), Error> {
        let value = self.value + 1;
        let checkpoint = self.gpu.checkpoint();
        let readback_bytes = usize::try_from(extent.width)
            .ok()
            .and_then(|w| usize::try_from(extent.height).ok()?.checked_mul(w))
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|&n| n > 0)
            .ok_or(Error::UnsupportedSurface)?;
        let readback = self.readback.then(|| {
            // SAFETY: a non-zero size and one transfer flag.
            unsafe {
                self.gpu.buffer(
                    readback_bytes,
                    vk::BufferUsageFlags::TRANSFER_DST,
                    vk::MemoryPropertyFlags::HOST_VISIBLE,
                )
            }
        });
        let recorded = readback.transpose().and_then(|readback| {
            let commands = self.gpu.begin()?;
            // SAFETY: `commands` is recording; `target` was just acquired with
            // a pending signal on `acquired` waited for at `ALL_TRANSFER`; `copy`
            // holds idle slot resources with the frame; `readback` has
            // `readback_bytes` (`extent.width * extent.height * 4`) room.
            unsafe { record(self.gpu.device(), commands, target, extent, copy, readback) };
            // SAFETY: a recording command buffer of this device.
            unsafe { self.gpu.device().end_command_buffer(commands) }?;
            Ok((commands, readback))
        });
        // Seal even after a failure, so that partial objects are retired.
        // SAFETY: `checkpoint` precedes only this submission's command buffer
        // and optional readback buffer; `value` is fresh and not pending.
        unsafe { self.gpu.seal(checkpoint, value) }?;
        let (commands, readback) = recorded?;
        // Never submit after a validation message: the recording may be invalid.
        self.check_messages()?;
        let waits = [vk::SemaphoreSubmitInfo::default()
            .semaphore(acquired)
            .stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)];
        let signals = [vk::SemaphoreSubmitInfo::default()
            .semaphore(rendered)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        // SAFETY: an executable command buffer of a sealed batch, never
        // submitted. `acquired` has a pending signal from the acquire and no
        // wait; `rendered` is unsignaled with no pending operation, as the slot
        // was idle. `value` is the next timeline value.
        unsafe { self.gpu.enqueue_with(&[commands], value, &waits, &signals) }?;
        self.value = value;
        let format = self
            .chain
            .as_ref()
            .map_or(vk::Format::UNDEFINED, |c| c.format);
        self.slots[index].busy = Some(Busy {
            value,
            presenting: false,
            id: Some(id),
            readback: readback.map(|buffer| (buffer, extent, format)),
        });
        match copy {
            Transfer::Blank => self.stats.blank += 1,
            Transfer::Direct { .. } => self.stats.direct += 1,
            Transfer::Scaled { .. } => self.stats.scaled += 1,
        }
        self.check_messages()
    }
}

impl Screen for WindowScreen {
    fn ready(&mut self) -> Result<bool, Error> {
        self.ensure_open()?;
        Ok(self.slots.iter().any(|slot| slot.busy.is_none()))
    }

    fn show(&mut self, id: FlipId, frame: &Frame) -> Result<Option<Shown>, Error> {
        self.ensure_open()?;
        if let Some(attributes) = frame.attributes {
            let bytes = attributes.bytes().map_err(|_| Error::InvalidRequest)?;
            if bytes != frame.pixels.len() {
                return Err(Error::InvalidRequest);
            }
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.busy.is_none())
            .ok_or(Error::InvalidRequest)?;
        let current = self.chain.as_ref().map(|c| c.format);
        if self.counted.replace(id) != Some(id) {
            match (current, self.wanted(frame)) {
                (Some(c), Some(w)) if w != c => self.other_format += 1,
                _ => self.other_format = 0,
            }
        }
        for _ in 0..ATTEMPTS {
            let caps = self.capabilities()?;
            let extent = caps.current_extent;
            if extent.width == 0 || extent.height == 0 {
                self.stats.hidden += 1;
                return Ok(Some(Shown::Hidden));
            }
            match self.attempt(index, id, frame, &caps)? {
                Attempt::Presented => {
                    self.order.push_back(index);
                    self.stats.presented += 1;
                    return Ok(Some(Shown::Presented));
                }
                Attempt::NotReady => return Ok(None),
                Attempt::OutOfDate => {}
            }
        }
        // Still out of date, as during a drag-resize: offer it again later.
        Ok(None)
    }

    fn retire(&mut self, done: &mut Vec<FlipId>) -> Result<(), Error> {
        self.ensure_open()?;
        self.window.pump();
        self.retire_finished(done)
    }

    fn finish(&mut self) -> Result<(), Error> {
        if self.surface == vk::SurfaceKHR::null() {
            return self.finished.unwrap_or(Ok(()));
        }
        if self.failed {
            return Err(Error::CompletionUnknown);
        }
        while let Some(index) = self.order.pop_front() {
            self.wait_slot(index)?;
            // SAFETY: `wait_slot` observed both signals.
            unsafe { self.release_slot(index) }.map_err(|e| self.fail(e))?;
        }
        for index in 0..self.slots.len() {
            self.wait_slot(index)?;
            // SAFETY: `wait_slot` observed both signals.
            unsafe { self.release_slot(index) }.map_err(|e| self.fail(e))?;
        }
        // SAFETY: exclusive access to `self.gpu`; every slot was already waited
        // and retired above, and `destroy_surface` needs the device idle first.
        unsafe { self.gpu.device().device_wait_idle() }.map_err(|e| self.fail(Error::from(e)))?;
        self.destroy_surface();
        let finished = self.gpu.finish().and_then(|()| self.check_messages());
        self.finished = Some(finished);
        finished
    }
}
