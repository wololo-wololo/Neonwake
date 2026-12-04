//! Swapchain lifecycle and per-slot staging resource planning for [`super::WindowScreen`].

use ash::vk;

use super::WindowScreen;
use super::record::Transfer;
use crate::Error;
use crate::display::{Attributes, FlipId, Frame, PixelFormat};
use crate::gpu::{Buffer, Call, Object, injected};

pub(super) struct Chain {
    pub(super) handle: vk::SwapchainKHR,
    pub(super) images: Vec<vk::Image>,
    pub(super) extent: vk::Extent2D,
    pub(super) format: vk::Format,
}

/// A slot's reusable staging buffer and, for scaled frames, image.
pub(super) struct Staging {
    pub(super) buffer: Buffer,
    /// The retained batch holding `buffer`.
    pub(super) batch: u64,
    /// The image, its size and format, and the batch holding it.
    pub(super) image: Option<(vk::Image, vk::Extent2D, vk::Format, u64)>,
    /// The flip whose pixels `buffer` holds, so that a frame offered again
    /// after `NotReady` is not copied twice.
    pub(super) holds: Option<FlipId>,
}

pub(super) fn format_of(format: PixelFormat) -> vk::Format {
    match format {
        PixelFormat::Bgra8Srgb => vk::Format::B8G8R8A8_UNORM,
        PixelFormat::Rgba8Srgb => vk::Format::R8G8B8A8_UNORM,
    }
}

/// The largest rectangle of `size`'s aspect ratio centered in `extent`.
pub(super) fn fit(size: vk::Extent2D, extent: vk::Extent2D) -> [vk::Offset3D; 2] {
    let (w, h) = (u64::from(size.width), u64::from(size.height));
    let (ew, eh) = (u64::from(extent.width), u64::from(extent.height));
    let (dw, dh) = if ew * h <= eh * w {
        (ew, (ew * h / w).max(1))
    } else {
        ((eh * w / h).max(1), eh)
    };
    let (x, y) = ((ew - dw) / 2, (eh - dh) / 2);
    // Every coordinate is at most `extent`, checked with `i32::try_from`.
    let offset = |x: u64, y: u64| vk::Offset3D {
        x: i32::try_from(x).unwrap_or(i32::MAX),
        y: i32::try_from(y).unwrap_or(i32::MAX),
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
    /// Replaces the swapchain with one of `caps.current_extent` and `format`.
    /// Returns `Ok(false)` if creation reported `VK_ERROR_OUT_OF_DATE_KHR` so
    /// the caller can re-query capabilities and retry.
    pub(super) fn recreate(
        &mut self,
        caps: &vk::SurfaceCapabilitiesKHR,
        format: vk::Format,
    ) -> Result<bool, Error> {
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
            0 => caps.min_image_count.saturating_add(1),
            max => caps.min_image_count.saturating_add(1).min(max),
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
        let handle = match created {
            Ok(handle) => handle,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.stale = true;
                self.stats.out_of_date += 1;
                return Ok(false);
            }
            Err(e) => {
                self.stale = true;
                return Err(e.into());
            }
        };
        self.stats.recreated += u64::from(replaced);
        // Stored at once, so that teardown destroys it if a later step fails.
        self.chain = Some(Chain {
            handle,
            images: Vec::new(),
            extent: caps.current_extent,
            format,
        });
        // Until its images are known, the swapchain must be replaced before
        // use, even when the one it replaced was not stale.
        self.stale = true;
        injected(Call::SwapchainImages)?;
        // SAFETY: `handle` is a live swapchain of this device.
        let images = unsafe { self.swapchain_fns.get_swapchain_images(handle) }?;
        if let Some(chain) = &mut self.chain {
            chain.images = images;
        }
        self.stale = false;
        Ok(true)
    }

    fn require_idle_slot(&self, index: usize) -> Result<(), Error> {
        if self.slots.get(index).is_none_or(|s| s.busy.is_some()) {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }

    /// Returns slot `index`'s staging buffer of exactly `bytes`, replacing it
    /// if its size differs. Refuses if the slot is busy.
    pub(super) fn staging_buffer(&mut self, index: usize, bytes: usize) -> Result<Buffer, Error> {
        self.require_idle_slot(index)?;
        if let Some(staging) = &self.slots[index].staging
            && staging.buffer.size == bytes
        {
            return Ok(staging.buffer);
        }
        if let Some(staging) = self.slots[index].staging.take() {
            let image = staging.image.map(|image| image.3);
            for batch in image.into_iter().chain([staging.batch]) {
                // SAFETY: `require_idle_slot` proved the slot is idle, so no
                // pending work uses its staging resources.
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
    /// it if needed. Refuses if the slot is busy or has no staging buffer.
    fn staging_image(
        &mut self,
        index: usize,
        size: vk::Extent2D,
        format: vk::Format,
    ) -> Result<vk::Image, Error> {
        self.require_idle_slot(index)?;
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
            // SAFETY: `require_idle_slot` proved the slot is idle, so no
            // pending work uses its image.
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
        // SAFETY: a live device. `plan` verified transfer and blit format
        // features and `maxImageDimension2D`.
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
    pub(super) fn plan(&mut self, index: usize, frame: &Frame) -> Result<Transfer, Error> {
        self.require_idle_slot(index)?;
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
        if !source.contains(
            vk::FormatFeatureFlags::TRANSFER_SRC
                | vk::FormatFeatureFlags::TRANSFER_DST
                | vk::FormatFeatureFlags::BLIT_SRC,
        ) || !target.contains(vk::FormatFeatureFlags::BLIT_DST)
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
        if width > limit || height > limit || extent.width > limit || extent.height > limit {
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
