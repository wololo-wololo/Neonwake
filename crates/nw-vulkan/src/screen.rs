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

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use ash::khr::{surface, swapchain};
use ash::vk;
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, SW_RESTORE};

use crate::check::{COPY_WRITE, HOST_READ, color_range, image_barrier};
use crate::display::{Attributes, FlipId, Frame, PixelFormat, Screen, Shown};
use crate::gpu::{Buffer, Call, Features, Gpu, Object, TIMEOUT_NS, injected};
use crate::messages::Messages;
use crate::present::Window;
use crate::{Context, Error};

#[cfg(test)]
mod tests;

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

struct Chain {
    handle: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    format: vk::Format,
}

/// A slot's reusable staging buffer and, for scaled frames, image.
struct Staging {
    buffer: Buffer,
    /// The retained batch holding `buffer`.
    batch: u64,
    /// The image, its size and format, and the batch holding it.
    image: Option<(vk::Image, vk::Extent2D, vk::Format, u64)>,
    /// The flip whose pixels `buffer` holds, so that a frame offered again
    /// after `NotReady` is not copied twice.
    holds: Option<FlipId>,
}

struct Busy {
    /// Timeline value of the frame's submission and id of its batch.
    value: u64,
    /// Whether a presentation will signal the slot's fence.
    presenting: bool,
    /// The flip to report when the slot retires; none after out of date.
    id: Option<FlipId>,
    readback: Option<(Buffer, vk::Extent2D, vk::Format)>,
}

struct Slot {
    // Safety invariant: owned by `gpu`. Unsignaled with no pending operation
    // while `busy` is none.
    acquired: vk::Semaphore,
    rendered: vk::Semaphore,
    // Safety invariant: owned by `gpu`, unsignaled while `busy` is none, and
    // attached to at most one presentation.
    fence: vk::Fence,
    busy: Option<Busy>,
    staging: Option<Staging>,
}

/// How a frame reaches the swapchain image.
enum Transfer {
    Blank,
    Direct {
        buffer: Buffer,
        pitch: u32,
    },
    Scaled {
        buffer: Buffer,
        pitch: u32,
        image: vk::Image,
        size: vk::Extent2D,
        target: [vk::Offset3D; 2],
        filter: vk::Filter,
    },
}

pub struct WindowScreen {
    // Safety invariant: created with the swapchain and swapchain-maintenance
    // extensions, from an instance with the surface extensions.
    gpu: Gpu,
    // Safety invariant: `surface` was created for this window.
    window: ManuallyDrop<Window>,
    surface_fns: surface::Instance,
    // Safety invariant: live child of the instance in `gpu`, or null once
    // destroyed.
    surface: vk::SurfaceKHR,
    swapchain_fns: swapchain::Device,
    // Safety invariant: if present, a live swapchain of `surface` and `gpu`.
    chain: Option<Chain>,
    stale: bool,
    /// Consecutive frames whose byte order differs from the swapchain's,
    /// and the last flip counted.
    other_format: u32,
    counted: Option<FlipId>,
    physical: vk::PhysicalDevice,
    /// Supported 8-bit UNORM surface formats with the sRGB color space.
    formats: Vec<vk::Format>,
    slots: Vec<Slot>,
    /// Slots with an unretired presented frame, in show order.
    order: VecDeque<usize>,
    /// The last timeline value submitted.
    value: u64,
    batch: u64,
    readback: bool,
    captures: VecDeque<Capture>,
    stats: ScreenStats,
    messages: Messages,
    failed: bool,
}

impl Drop for WindowScreen {
    fn drop(&mut self) {
        if self.surface == vk::SurfaceKHR::null() {
            return;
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

fn format_of(format: PixelFormat) -> vk::Format {
    match format {
        PixelFormat::Bgra8Srgb => vk::Format::B8G8R8A8_UNORM,
        PixelFormat::Rgba8Srgb => vk::Format::R8G8B8A8_UNORM,
    }
}

/// The largest rectangle of `size`'s aspect ratio centered in `extent`.
fn fit(size: vk::Extent2D, extent: vk::Extent2D) -> [vk::Offset3D; 2] {
    let (w, h) = (u64::from(size.width), u64::from(size.height));
    let (ew, eh) = (u64::from(extent.width), u64::from(extent.height));
    let (dw, dh) = if ew * h <= eh * w {
        (ew, (ew * h / w).max(1))
    } else {
        ((eh * w / h).max(1), eh)
    };
    let (x, y) = ((ew - dw) / 2, (eh - dh) / 2);
    // Every value is at most the extent, which fits i32 for any surface.
    let offset = |x: u64, y: u64| vk::Offset3D {
        x: x as i32,
        y: y as i32,
        z: 0,
    };
    [
        offset(x, y),
        vk::Offset3D {
            z: 1,
            ..offset(x + dw, y + dh)
        },
    ]
}

impl WindowScreen {
    /// Opens a window of outer size `size` and a validated device at
    /// `device_index` that presents to it. With `readback`, every presented
    /// image is also copied back for [`Self::take_captures`].
    pub fn new(device_index: usize, size: (i32, i32), readback: bool) -> Result<Self, Error> {
        let context = Context::new(true, true)?;
        let devices = context.devices()?;
        let &physical = devices.get(device_index).ok_or(Error::DevicesChanged)?;
        // SAFETY: `physical` was enumerated from `context`.
        let profile = unsafe { context.profile(physical) };
        // SAFETY: as above.
        let family = unsafe { context.graphics_compute_family(physical) };
        let (Some(family), true) = (family, profile.is_supported()) else {
            return Err(Error::UnsupportedDevice);
        };
        let window = Window::new(size)?;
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
                &[swapchain::NAME, ash::ext::swapchain_maintenance1::NAME],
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
        let swapchain_fns = swapchain::Device::new(&context.instance, gpu.device());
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
            failed: false,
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

    pub fn stats(&self) -> ScreenStats {
        self.stats
    }

    /// Validation messages so far. Nothing is submitted after one.
    pub fn messages(&self) -> Vec<String> {
        self.messages.snapshot()
    }

    /// Objects held by retained batches: staging resources and frames in flight.
    pub fn retained_objects(&self) -> usize {
        self.gpu.retained_objects()
    }

    pub fn take_captures(&mut self) -> Vec<Capture> {
        self.captures.drain(..).collect()
    }

    /// The window's current drawable size, `(0, 0)` while minimized.
    pub fn surface_extent(&mut self) -> Result<(u32, u32), Error> {
        let caps = self.capabilities()?;
        Ok((caps.current_extent.width, caps.current_extent.height))
    }

    pub fn resize_window(&mut self, size: (i32, i32)) -> Result<(), Error> {
        self.window.resize(size)
    }

    pub fn minimize_window(&mut self) {
        self.window.show(SW_MINIMIZE);
    }

    pub fn restore_window(&mut self) {
        self.window.show(SW_RESTORE);
    }

    fn capabilities(&mut self) -> Result<vk::SurfaceCapabilitiesKHR, Error> {
        self.window.pump();
        // SAFETY: `physical` belongs to this instance and the surface is live.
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

    fn next_batch(&mut self) -> u64 {
        self.batch += 1;
        self.batch
    }

    /// Waits until slot `index`'s submission and presentation have finished.
    fn wait_slot(&mut self, index: usize) -> Result<(), Error> {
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

    fn destroy_surface(&mut self) {
        if self.surface == vk::SurfaceKHR::null() {
            return;
        }
        if let Some(chain) = self.chain.take() {
            // SAFETY: every presentation's fence has signaled and the queue is idle.
            unsafe { self.swapchain_fns.destroy_swapchain(chain.handle, None) };
        }
        // SAFETY: a live surface with no swapchain left. The window outlives it.
        unsafe {
            self.surface_fns.destroy_surface(self.surface, None);
            ManuallyDrop::drop(&mut self.window);
        }
        self.surface = vk::SurfaceKHR::null();
    }

    /// Replaces the swapchain with one of `caps.current_extent` and `format`.
    fn recreate(
        &mut self,
        caps: &vk::SurfaceCapabilitiesKHR,
        format: vk::Format,
    ) -> Result<(), Error> {
        let mut usage = vk::ImageUsageFlags::TRANSFER_DST;
        if self.readback {
            usage |= vk::ImageUsageFlags::TRANSFER_SRC;
        }
        let alpha = [
            vk::CompositeAlphaFlagsKHR::OPAQUE,
            vk::CompositeAlphaFlagsKHR::INHERIT,
        ]
        .into_iter()
        .find(|&alpha| caps.supported_composite_alpha.contains(alpha));
        let (true, Some(alpha)) = (caps.supported_usage_flags.contains(usage), alpha) else {
            return Err(Error::UnsupportedSurface);
        };
        // The old swapchain's images may still be presented by busy slots.
        for index in 0..self.slots.len() {
            self.wait_slot(index)?;
        }
        let count = match caps.max_image_count {
            0 => caps.min_image_count + 1,
            max => (caps.min_image_count + 1).min(max),
        };
        let old = self.chain.take();
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(count)
            .image_format(format)
            .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .image_extent(caps.current_extent)
            .image_array_layers(1)
            .image_usage(usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(alpha)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(false)
            .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |c| c.handle));
        // SAFETY: a live surface supported by this device and family, with a
        // format and color space it reported and settings from `caps`. FIFO is
        // always supported. The old swapchain belongs to the same surface.
        let created = unsafe { self.swapchain_fns.create_swapchain(&info, None) };
        let replaced = old.is_some();
        if let Some(old) = old {
            // SAFETY: creation retired the old swapchain even if it failed,
            // and every slot's submission and presentation fence has signaled.
            unsafe { self.swapchain_fns.destroy_swapchain(old.handle, None) };
        }
        let handle = created?;
        self.stats.recreated += u64::from(replaced);
        // Stored at once, so that teardown destroys it if a later step fails.
        self.chain = Some(Chain {
            handle,
            images: Vec::new(),
            extent: caps.current_extent,
            format,
        });
        // SAFETY: `handle` is a live swapchain of this device.
        let images = unsafe { self.swapchain_fns.get_swapchain_images(handle) }?;
        if let Some(chain) = &mut self.chain {
            chain.images = images;
        }
        self.stale = false;
        Ok(())
    }

    /// Returns slot `index`'s staging buffer of exactly `bytes`, replacing it
    /// if its size differs. The slot must be idle.
    fn staging_buffer(&mut self, index: usize, bytes: usize) -> Result<Buffer, Error> {
        debug_assert!(self.slots[index].busy.is_none());
        if let Some(staging) = &self.slots[index].staging
            && staging.buffer.size == bytes
        {
            return Ok(staging.buffer);
        }
        if let Some(staging) = self.slots[index].staging.take() {
            let image = staging.image.map(|image| image.3);
            for batch in image.into_iter().chain([staging.batch]) {
                // SAFETY: the slot is idle, so no pending work uses its staging.
                unsafe { self.gpu.retire(batch) };
            }
        }
        let checkpoint = self.gpu.checkpoint();
        // SAFETY: `bytes` is a non-zero frame size and the usage is one transfer flag.
        let buffer = unsafe {
            self.gpu.buffer(
                bytes,
                vk::BufferUsageFlags::TRANSFER_SRC,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            )
        };
        let batch = self.next_batch();
        // Seal even after a failure, so that partial objects are retired too.
        // SAFETY: `checkpoint` precedes only `buffer` created on `self.gpu`
        // above; `batch` is fresh and never used by pending work.
        unsafe { self.gpu.seal(checkpoint, batch) }?;
        let buffer = match buffer {
            Ok(buffer) => buffer,
            Err(e) => {
                // SAFETY: never used by any submission.
                unsafe { self.gpu.retire(batch) };
                return Err(e);
            }
        };
        self.slots[index].staging = Some(Staging {
            buffer,
            batch,
            image: None,
            holds: None,
        });
        Ok(buffer)
    }

    /// Returns slot `index`'s staging image of `size` and `format`, creating
    /// it if needed. The slot must be idle and have a staging buffer.
    fn staging_image(
        &mut self,
        index: usize,
        size: vk::Extent2D,
        format: vk::Format,
    ) -> Result<vk::Image, Error> {
        debug_assert!(self.slots[index].busy.is_none());
        let Some(staging) = &mut self.slots[index].staging else {
            return Err(Error::InvalidRequest);
        };
        if let Some((image, s, f, _)) = staging.image
            && s == size
            && f == format
        {
            return Ok(image);
        }
        if let Some((.., old)) = staging.image.take() {
            // SAFETY: the slot is idle, so no pending work uses its image.
            unsafe { self.gpu.retire(old) };
        }
        let checkpoint = self.gpu.checkpoint();
        let created = self.create_image(size, format);
        let batch = self.next_batch();
        // SAFETY: `checkpoint` precedes only the staging image/view created on
        // `self.gpu` above; `batch` is fresh and never used by pending work.
        unsafe { self.gpu.seal(checkpoint, batch) }?;
        let image = match created {
            Ok(image) => image,
            Err(e) => {
                // SAFETY: never used by any submission.
                unsafe { self.gpu.retire(batch) };
                return Err(e);
            }
        };
        if let Some(staging) = &mut self.slots[index].staging {
            staging.image = Some((image, size, format, batch));
        }
        Ok(image)
    }

    fn create_image(&mut self, size: vk::Extent2D, format: vk::Format) -> Result<vk::Image, Error> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(size.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC);
        // SAFETY: a live device. Both formats support transfer usage with
        // optimal tiling in every Vulkan implementation, and `plan` checked the
        // size against `maxImageDimension2D`.
        let image = unsafe { self.gpu.device().create_image(&info, None) }?;
        // SAFETY: a new, unowned child of this device.
        unsafe { self.gpu.own(Object::Image(image)) };
        // SAFETY: a live image of this device.
        let needs = unsafe { self.gpu.device().get_image_memory_requirements(image) };
        // SAFETY: `needs` came from an image of this device.
        let memory = unsafe {
            self.gpu
                .allocate(needs, vk::MemoryPropertyFlags::DEVICE_LOCAL)
        }?;
        // SAFETY: a new unbound image and memory of an allowed type and size.
        unsafe { self.gpu.device().bind_image_memory(image, memory, 0) }?;
        Ok(image)
    }

    fn features(&self, format: vk::Format) -> vk::FormatFeatureFlags {
        // SAFETY: `physical` belongs to this instance.
        unsafe {
            self.gpu
                .context()
                .instance
                .get_physical_device_format_properties(self.physical, format)
        }
        .optimal_tiling_features
    }

    /// Chooses how to copy `frame` into the current swapchain, creating
    /// staging resources in idle slot `index` as needed.
    fn plan(&mut self, index: usize, frame: &Frame) -> Result<Transfer, Error> {
        let Some(attributes) = frame.attributes else {
            return Ok(Transfer::Blank);
        };
        let Attributes {
            format,
            width,
            height,
            pitch,
            ..
        } = attributes;
        let buffer = self.staging_buffer(index, frame.pixels.len())?;
        let chain = self.chain.as_ref().ok_or(Error::InvalidRequest)?;
        let (extent, target_format) = (chain.extent, chain.format);
        let size = vk::Extent2D { width, height };
        let format = format_of(format);
        if size == extent && format == target_format {
            return Ok(Transfer::Direct { buffer, pitch });
        }
        let source = self.features(format);
        let target = self.features(target_format);
        if !source.contains(vk::FormatFeatureFlags::BLIT_SRC)
            || !target.contains(vk::FormatFeatureFlags::BLIT_DST)
        {
            return Err(Error::UnsupportedSurface);
        }
        // SAFETY: `physical` belongs to this instance.
        let limit = unsafe {
            self.gpu
                .context()
                .instance
                .get_physical_device_properties(self.physical)
        }
        .limits
        .max_image_dimension2_d;
        if width > limit || height > limit {
            return Err(Error::UnsupportedSurface);
        }
        let filter = if source.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR) {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };
        let image = self.staging_image(index, size, format)?;
        Ok(Transfer::Scaled {
            buffer,
            pitch,
            image,
            size,
            target: fit(size, extent),
            filter,
        })
    }
}

/// Records the frame's copy into `target` and prepares it to present.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on the
/// `Gpu` that owns `device` and is recording, with exclusive access to its
/// pool, that `target` is an image of the current swapchain of `extent`, just
/// acquired with a pending signal of the semaphore that the submission waits
/// for at `ALL_TRANSFER`, that every resource in `copy` belongs to an idle
/// slot and holds the frame, and that `readback`, if any, has room for
/// `extent` pixels.
unsafe fn record(
    device: &ash::Device,
    commands: vk::CommandBuffer,
    target: vk::Image,
    extent: vk::Extent2D,
    copy: &Transfer,
    readback: Option<Buffer>,
) {
    use vk::AccessFlags2 as Access;
    use vk::ImageLayout as Layout;
    use vk::PipelineStageFlags2 as Stage;
    let write = (Stage::ALL_TRANSFER, Access::TRANSFER_WRITE);
    let barrier = |barriers: &[vk::ImageMemoryBarrier2]| {
        let info = vk::DependencyInfo::default().image_memory_barriers(barriers);
        // SAFETY: a recording command buffer outside rendering, with
        // synchronization2 enabled and exclusive pool access through
        // the precondition. Barriers name live images and their only subresource.
        unsafe { device.cmd_pipeline_barrier2(commands, &info) };
    };
    // Waits for the acquire, whose semaphore wait stage is `ALL_TRANSFER`.
    barrier(&[image_barrier(
        target,
        (Stage::ALL_TRANSFER, Access::NONE),
        write,
        (Layout::UNDEFINED, Layout::TRANSFER_DST_OPTIMAL),
    )]);
    let layers = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1);
    let black = vk::ClearColorValue {
        float32: [0.0, 0.0, 0.0, 1.0],
    };
    match *copy {
        Transfer::Blank => {
            // SAFETY: as for the barriers; the image is in the layout the
            // first barrier set.
            unsafe {
                device.cmd_clear_color_image(
                    commands,
                    target,
                    Layout::TRANSFER_DST_OPTIMAL,
                    &black,
                    &[color_range()],
                )
            };
        }
        Transfer::Direct { buffer, pitch } => {
            let region = vk::BufferImageCopy::default()
                .buffer_row_length(pitch)
                .image_subresource(layers)
                .image_extent(extent.into());
            // SAFETY: the staging buffer holds `pitch * height` pixels of
            // a frame of exactly `extent`, and the image is in its layout.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    commands,
                    buffer.handle,
                    target,
                    Layout::TRANSFER_DST_OPTIMAL,
                    &[region],
                )
            };
        }
        Transfer::Scaled {
            buffer,
            pitch,
            image,
            size,
            target: rectangle,
            filter,
        } => {
            barrier(&[image_barrier(
                image,
                (Stage::NONE, Access::NONE),
                (Stage::COPY, Access::TRANSFER_WRITE),
                (Layout::UNDEFINED, Layout::TRANSFER_DST_OPTIMAL),
            )]);
            let region = vk::BufferImageCopy::default()
                .buffer_row_length(pitch)
                .image_subresource(layers)
                .image_extent(size.into());
            let full = vk::Offset3D {
                x: size.width as i32,
                y: size.height as i32,
                z: 1,
            };
            let blit = vk::ImageBlit::default()
                .src_subresource(layers)
                .src_offsets([vk::Offset3D::default(), full])
                .dst_subresource(layers)
                .dst_offsets(rectangle);
            // SAFETY: the staging buffer holds the frame of `size`, the
            // staging image has that size and both images are in the
            // layouts the barriers set. The blit stays inside both images
            // and the format features were checked by `plan`.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    commands,
                    buffer.handle,
                    image,
                    Layout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
                device.cmd_clear_color_image(
                    commands,
                    target,
                    Layout::TRANSFER_DST_OPTIMAL,
                    &black,
                    &[color_range()],
                );
            }
            barrier(&[
                image_barrier(
                    image,
                    (Stage::COPY, Access::TRANSFER_WRITE),
                    (Stage::BLIT, Access::TRANSFER_READ),
                    (Layout::TRANSFER_DST_OPTIMAL, Layout::TRANSFER_SRC_OPTIMAL),
                ),
                image_barrier(
                    target,
                    (Stage::CLEAR, Access::TRANSFER_WRITE),
                    (Stage::BLIT, Access::TRANSFER_WRITE),
                    (Layout::TRANSFER_DST_OPTIMAL, Layout::TRANSFER_DST_OPTIMAL),
                ),
            ]);
            // SAFETY: as above.
            unsafe {
                device.cmd_blit_image(
                    commands,
                    image,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    target,
                    Layout::TRANSFER_DST_OPTIMAL,
                    &[blit],
                    filter,
                )
            };
        }
    }
    let present = Layout::PRESENT_SRC_KHR;
    match readback {
        None => barrier(&[image_barrier(
            target,
            write,
            (Stage::NONE, Access::NONE),
            (Layout::TRANSFER_DST_OPTIMAL, present),
        )]),
        Some(readback) => {
            barrier(&[image_barrier(
                target,
                write,
                (Stage::COPY, Access::TRANSFER_READ),
                (Layout::TRANSFER_DST_OPTIMAL, Layout::TRANSFER_SRC_OPTIMAL),
            )]);
            let region = vk::BufferImageCopy::default()
                .image_subresource(layers)
                .image_extent(extent.into());
            // SAFETY: `readback` has room for every pixel of `extent`, and
            // the image is in the layout the barrier set.
            unsafe {
                device.cmd_copy_image_to_buffer(
                    commands,
                    target,
                    Layout::TRANSFER_SRC_OPTIMAL,
                    readback.handle,
                    &[region],
                )
            };
            barrier(&[image_barrier(
                target,
                (Stage::COPY, Access::NONE),
                (Stage::NONE, Access::NONE),
                (Layout::TRANSFER_SRC_OPTIMAL, present),
            )]);
            let host = [vk::MemoryBarrier2::default()
                .src_stage_mask(COPY_WRITE.0)
                .src_access_mask(COPY_WRITE.1)
                .dst_stage_mask(HOST_READ.0)
                .dst_access_mask(HOST_READ.1)];
            let info = vk::DependencyInfo::default().memory_barriers(&host);
            // SAFETY: as for the barriers; it makes the copy available to the host.
            unsafe { device.cmd_pipeline_barrier2(commands, &info) };
        }
    }
}

impl WindowScreen {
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
            self.recreate(caps, format)?;
            self.other_format = 0;
        }
        let copy = self.plan(index, frame)?;
        if let Transfer::Direct { buffer, .. } | Transfer::Scaled { buffer, .. } = copy {
            let staging = self.slots[index].staging.as_ref();
            if staging.is_none_or(|s| s.holds != Some(id)) {
                // SAFETY: the slot is idle, so no pending work uses its staging
                // buffer, which has exactly the frame's size and is unmapped.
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
        let target = self.chain.as_ref().map(|c| c.images[image as usize]);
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
        let readback = self.readback.then(|| {
            // SAFETY: a non-zero size and one transfer flag.
            unsafe {
                self.gpu.buffer(
                    extent.width as usize * extent.height as usize * 4,
                    vk::BufferUsageFlags::TRANSFER_DST,
                    vk::MemoryPropertyFlags::HOST_VISIBLE,
                )
            }
        });
        let recorded = readback.transpose().and_then(|readback| {
            let commands = self.gpu.begin()?;
            // SAFETY: `commands` is recording; the caller acquired `target`
            // with a pending signal of `acquired`, waited for below at
            // `ALL_TRANSFER`; `copy` holds idle slot resources with the frame.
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
        if self.failed {
            return Err(Error::CompletionUnknown);
        }
        Ok(self.slots.iter().any(|slot| slot.busy.is_none()))
    }

    fn show(&mut self, id: FlipId, frame: &Frame) -> Result<Option<Shown>, Error> {
        if self.failed {
            return Err(Error::CompletionUnknown);
        }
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
        if self.failed {
            return Err(Error::CompletionUnknown);
        }
        self.window.pump();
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

    fn finish(&mut self) -> Result<(), Error> {
        if self.surface == vk::SurfaceKHR::null() {
            return Ok(());
        }
        if self.failed {
            return Err(Error::CompletionUnknown);
        }
        for index in 0..self.slots.len() {
            self.wait_slot(index)?;
            // SAFETY: `wait_slot` observed both signals.
            unsafe { self.release_slot(index) }.map_err(|e| self.fail(e))?;
        }
        self.order.clear();
        // SAFETY: exclusive access to `self.gpu`; every slot was already waited
        // and retired above, and `destroy_surface` needs the device idle first.
        unsafe { self.gpu.device().device_wait_idle() }.map_err(|e| self.fail(Error::from(e)))?;
        self.destroy_surface();
        self.gpu.finish()?;
        self.check_messages()
    }
}
