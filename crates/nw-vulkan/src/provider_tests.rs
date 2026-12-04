//! Display formats without a device; the device's format support; and the
//! presentation path on every supported device with validation and
//! synchronization validation on: each format's guest bytes, copied into an
//! image of its Vulkan format and blitted to the RGBA8 presentation format,
//! read back as the colors its documented layout names.

use super::*;
use crate::check::{COPY_WRITE, HOST_READ, copy_region, image_barrier};
use crate::gpu::{Buffer, Features, Gpu, Object};
use crate::messages::Messages;
use crate::{Context, Error as VkError};
use ash::vk;
use nw_memory::Protection;
use vk::{
    AccessFlags2 as Access, BufferUsageFlags as Usage, FormatFeatureFlags as Feature,
    ImageLayout as Layout, ImageUsageFlags as ImageUsage, MemoryPropertyFlags as Property,
    PipelineStageFlags2 as Stage,
};

/// The presentation image's format: every display buffer is blitted to it.
/// A presentation swapchain has this format or its BGRA twin.
const PRESENTED: vk::Format = vk::Format::R8G8B8A8_UNORM;
const WIDTH: u32 = 4;
const HEIGHT: u32 = 2;
const FRAME: u64 = 0x20_0010_0000;

/// Each pixel's R, G and B in quarters (0..=4) and A as 0 or 1, values every
/// format holds to within one 8-bit step. R and B differ in most pixels and
/// A differs from the colors, so a swapped component order fails.
const PIXELS: [[u8; 4]; (WIDTH * HEIGHT) as usize] = [
    [4, 0, 0, 1],
    [0, 4, 0, 1],
    [0, 0, 4, 1],
    [1, 2, 3, 0],
    [3, 2, 1, 1],
    [4, 4, 4, 1],
    [0, 0, 0, 0],
    [2, 1, 4, 1],
];

/// `quarters / 4` of `max`, rounded to nearest (halves up).
fn unorm(quarters: u8, max: u32) -> u32 {
    (u32::from(quarters) * max + 2) / 4
}

/// The guest's bytes for `PIXELS` in `format`, encoded from the layout
/// documented on [`PixelFormat`], independently of `vk_format`.
fn guest_bytes(format: PixelFormat) -> Vec<u8> {
    // IEEE half floats of 0, 0.25, 0.5, 0.75 and 1.
    const HALF: [u16; 5] = [0x0000, 0x3400, 0x3800, 0x3A00, 0x3C00];
    PIXELS
        .iter()
        .flat_map(|&[r, g, b, a]| {
            let byte = |q| unorm(q, 255) as u8;
            let alpha = u32::from(a);
            match format {
                PixelFormat::Rgba8 => vec![byte(r), byte(g), byte(b), a * 255],
                PixelFormat::Bgra8 => vec![byte(b), byte(g), byte(r), a * 255],
                PixelFormat::Rgb10A2 => {
                    let ten = |q| unorm(q, 1023);
                    let word = ten(r) | ten(g) << 10 | ten(b) << 20 | (alpha * 3) << 30;
                    word.to_le_bytes().to_vec()
                }
                PixelFormat::Rgba16f => [r, g, b, a * 4]
                    .iter()
                    .flat_map(|&q| HALF[usize::from(q)].to_le_bytes())
                    .collect(),
            }
        })
        .collect()
}

/// The RGBA8 bytes a presentation of `PIXELS` shows.
fn presented() -> Vec<u8> {
    PIXELS
        .iter()
        .flat_map(|&[r, g, b, a]| {
            [r, g, b]
                .map(|q| unorm(q, 255) as u8)
                .into_iter()
                .chain([a * 255])
        })
        .collect()
}

/// Whether every byte of `shown` is within one step of `expected`: a
/// conversion between bit depths may round either way.
fn close(shown: &[u8], expected: &[u8]) -> bool {
    shown.len() == expected.len()
        && shown
            .iter()
            .zip(expected)
            .all(|(&s, &e)| s.abs_diff(e) <= 1)
}

#[test]
fn guest_bytes_take_each_formats_own_size() {
    for format in PixelFormat::ALL {
        let per_pixel = format.bytes_per_pixel() as usize;
        assert_eq!(
            guest_bytes(format).len(),
            PIXELS.len() * per_pixel,
            "{format:?}"
        );
    }
    assert_eq!(presented().len(), PIXELS.len() * 4);
    // A 10:10:10:2 pixel is one word, R lowest: red is 0x3ff, alpha the top.
    assert_eq!(
        guest_bytes(PixelFormat::Rgb10A2)[..4],
        0xC000_03FFu32.to_le_bytes()
    );
    // A half-float pixel is R, G, B, A in that order: red is 1.0 first.
    assert_eq!(
        guest_bytes(PixelFormat::Rgba16f)[..8],
        [0x00, 0x3C, 0, 0, 0, 0, 0x00, 0x3C]
    );
    assert!(close(&[1, 255], &[0, 254]) && !close(&[2], &[0]) && !close(&[0], &[0, 0]));
}

#[test]
fn display_formats_need_transfer_both_ways_and_blit_source() {
    let needed = [
        Feature::TRANSFER_DST,
        Feature::TRANSFER_SRC,
        Feature::BLIT_SRC,
    ];
    let all = needed.iter().fold(Feature::empty(), |a, &f| a | f);
    assert!(PixelFormat::displayable(all));
    assert!(PixelFormat::displayable(all | Feature::SAMPLED_IMAGE));
    for missing in needed {
        assert!(
            !PixelFormat::displayable(all & !missing),
            "{:#x}",
            missing.as_raw()
        );
    }
    assert!(!PixelFormat::displayable(Feature::empty()));
}

#[test]
fn a_buffer_is_pitch_times_height_times_its_formats_bytes_per_pixel() {
    let bytes = |format, width, pitch, height| {
        Attributes {
            width,
            height,
            pitch,
            format,
        }
        .bytes()
    };
    let expected = [
        (PixelFormat::Rgba8, 4),
        (PixelFormat::Bgra8, 4),
        (PixelFormat::Rgb10A2, 4),
        (PixelFormat::Rgba16f, 8),
    ];
    assert_eq!(
        expected.map(|(f, _)| f),
        PixelFormat::ALL,
        "ALL is in order"
    );
    for (format, per_pixel) in expected {
        assert_eq!(format.bytes_per_pixel(), per_pixel, "{format:?}");
        let per_pixel = u64::from(per_pixel);
        assert_eq!(bytes(format, 16, 20, 8), Some(20 * 8 * per_pixel));
        let max = u64::from(MAX_EXTENT);
        assert_eq!(
            bytes(format, MAX_EXTENT, MAX_EXTENT, MAX_EXTENT),
            Some(max * max * per_pixel)
        );
        assert_eq!(bytes(format, 16, 15, 8), None, "pitch under the width");
        assert_eq!(bytes(format, 16, 16, 0), None);
    }
}

/// Creates a `WIDTH` x `HEIGHT` optimal-tiling 2D image of `format` with
/// `usage`, bound to its own device-local memory and owned by `gpu`.
///
/// # Safety
///
/// The caller must ensure that `gpu`'s physical device supports `format`
/// with optimal tiling for the features each `usage` flag needs.
///
/// If this succeeds, the image is live, bound and in the `UNDEFINED` layout
/// until `gpu` is dropped.
unsafe fn image(
    gpu: &mut Gpu,
    format: vk::Format,
    usage: ImageUsage,
) -> Result<vk::Image, VkError> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width: WIDTH,
            height: HEIGHT,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage);
    // SAFETY: `vkCreateImage` needs a live device (the safety-usable
    // invariant of `Gpu::device`), a format supported with optimal tiling for
    // the usage (this function's precondition) and an extent within the
    // limits, which 4x2 with one level and layer always is. The defaults are
    // exclusive sharing and the `UNDEFINED` layout.
    let image = unsafe { gpu.device().create_image(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child of its device, which
    // `image` is.
    unsafe { gpu.own(Object::Image(image)) };
    // SAFETY: `vkGetImageMemoryRequirements` needs a live image of this
    // device, created above.
    let needs = unsafe { gpu.device().get_image_memory_requirements(image) };
    // SAFETY: `Gpu::allocate` needs requirements from a resource of this
    // device, which `needs` is.
    let memory = unsafe { gpu.allocate(needs, Property::DEVICE_LOCAL) }?;
    // SAFETY: `vkBindImageMemory` needs an unbound image and memory of a type
    // it allows with enough space at an aligned offset. Both are new, and
    // `allocate`'s postcondition gives the type and `needs.size` bytes; 0 is
    // aligned.
    unsafe { gpu.device().bind_image_memory(image, memory, 0) }?;
    Ok(image)
}

/// Records the presentation path: `upload` is copied into `source`, which is
/// blitted to `target`, which is copied to `readback` and made available to
/// the host.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on `gpu`
/// and is recording outside rendering; that `source` and `target` are
/// images from [`image`] on `gpu` in the `UNDEFINED` layout, both with
/// transfer source and destination usage, `source` of a format with
/// [`PixelFormat::DISPLAY_FEATURES`] and `target` of `PRESENTED` with blit
/// destination support; that `upload` is a buffer of `gpu` with transfer
/// source usage and at least `WIDTH * HEIGHT` pixels of `source`'s format;
/// and that `readback` is a buffer of `gpu` with transfer destination usage
/// and at least `WIDTH * HEIGHT * 4` bytes.
unsafe fn record(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    upload: Buffer,
    (source, target): (vk::Image, vk::Image),
    readback: Buffer,
) {
    let extent = vk::Extent2D {
        width: WIDTH,
        height: HEIGHT,
    };
    let copy_write = (Stage::COPY, Access::TRANSFER_WRITE);
    let blit_read = (Stage::BLIT, Access::TRANSFER_READ);
    let blit_write = (Stage::BLIT, Access::TRANSFER_WRITE);
    let to_dst = (Layout::UNDEFINED, Layout::TRANSFER_DST_OPTIMAL);
    let dst_to_src = (Layout::TRANSFER_DST_OPTIMAL, Layout::TRANSFER_SRC_OPTIMAL);
    let none = (Stage::NONE, Access::NONE);
    // The upload's host write is visible to the device by submission order.
    let prepare = [
        image_barrier(source, none, copy_write, to_dst),
        image_barrier(target, none, blit_write, to_dst),
    ];
    let copied = [image_barrier(source, copy_write, blit_read, dst_to_src)];
    let blitted = [image_barrier(
        target,
        blit_write,
        (Stage::COPY, Access::TRANSFER_READ),
        dst_to_src,
    )];
    let layers = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1);
    let corner = vk::Offset3D {
        x: WIDTH as i32,
        y: HEIGHT as i32,
        z: 1,
    };
    let blit = [vk::ImageBlit::default()
        .src_subresource(layers)
        .src_offsets([vk::Offset3D::default(), corner])
        .dst_subresource(layers)
        .dst_offsets([vk::Offset3D::default(), corner])];
    let dependency = |b| vk::DependencyInfo::default().image_memory_barriers(b);
    let device = gpu.device();
    // SAFETY: each command needs a recording command buffer outside
    // rendering, on a queue family with transfer and graphics support, and
    // exclusive access to its pool: the preconditions and `Gpu::begin`'s
    // safety-usable invariant give these, and `&mut Gpu` the access. The
    // barriers name live images and their only subresource with stages a
    // graphics queue supports. Each copy and the blit use the layouts the
    // barriers before it set, regions inside both resources (the
    // preconditions' sizes), images with the usage and format features
    // they need (the preconditions), and a `NEAREST` filter, which every
    // blit allows. Every read is ordered after the write it reads.
    unsafe {
        device.cmd_pipeline_barrier2(commands, &dependency(&prepare));
        device.cmd_copy_buffer_to_image(
            commands,
            upload.handle,
            source,
            Layout::TRANSFER_DST_OPTIMAL,
            &[copy_region(extent)],
        );
        device.cmd_pipeline_barrier2(commands, &dependency(&copied));
        device.cmd_blit_image(
            commands,
            source,
            Layout::TRANSFER_SRC_OPTIMAL,
            target,
            Layout::TRANSFER_DST_OPTIMAL,
            &blit,
            vk::Filter::NEAREST,
        );
        device.cmd_pipeline_barrier2(commands, &dependency(&blitted));
        device.cmd_copy_image_to_buffer(
            commands,
            target,
            Layout::TRANSFER_SRC_OPTIMAL,
            readback.handle,
            &[copy_region(extent)],
        );
    }
    // SAFETY: `Gpu::barrier` needs a recording command buffer from `gpu`
    // outside rendering, given by the preconditions, and copy and host stages
    // with their accesses, which are always available.
    unsafe { gpu.barrier(commands, COPY_WRITE, HOST_READ) };
}

/// Presents `format`'s guest bytes for `PIXELS` and returns the RGBA8 bytes
/// shown. Never submits after a validation message.
///
/// # Safety
///
/// The caller must ensure that `gpu`'s device supports `format.vk_format()`
/// with [`PixelFormat::DISPLAY_FEATURES`] and `PRESENTED` with transfer
/// source, transfer destination and blit destination, all with optimal
/// tiling, and that every earlier submission on `gpu` succeeded.
unsafe fn present(
    gpu: &mut Gpu,
    messages: &Messages,
    format: PixelFormat,
) -> Result<Vec<u8>, VkError> {
    let bytes = guest_bytes(format);
    let usage = ImageUsage::TRANSFER_SRC | ImageUsage::TRANSFER_DST;
    // SAFETY: neither size is zero, and each usage is one transfer flag.
    let (upload, readback) = unsafe {
        (
            gpu.buffer(bytes.len(), Usage::TRANSFER_SRC, Property::HOST_VISIBLE)?,
            gpu.buffer(
                PIXELS.len() * 4,
                Usage::TRANSFER_DST,
                Property::HOST_VISIBLE,
            )?,
        )
    };
    // SAFETY: by the precondition both formats support transfer source and
    // destination with optimal tiling, the features these usages need.
    let images = unsafe {
        (
            image(gpu, format.vk_format(), usage)?,
            image(gpu, PRESENTED, usage)?,
        )
    };
    // SAFETY: `Gpu::upload` needs a new, unmapped, host-visible buffer of
    // `gpu` exactly `bytes.len()` long that no pending work uses: `upload`
    // was just created with that size, and no work is pending (every earlier
    // submission completed, by the precondition).
    unsafe { gpu.upload(upload, &bytes) }?;
    let commands = gpu.begin()?;
    // SAFETY: `commands` is recording outside rendering (`begin`). The images
    // are new from `image` with both transfer usages, the source's format has
    // the display features and `PRESENTED` blit destination (the
    // precondition). `upload` holds `PIXELS.len()` pixels of the format
    // (`guest_bytes`), and `readback` 4 bytes for each.
    unsafe { record(gpu, commands, upload, images, readback) };
    // SAFETY: `vkEndCommandBuffer` needs a recording command buffer outside
    // rendering and queries, and exclusive access to its pool: as above, no
    // queries are used, and `&mut Gpu` gives the access.
    unsafe { gpu.device().end_command_buffer(commands) }?;
    if !messages.is_empty() {
        return Err(VkError::Validation);
    }
    // SAFETY: `commands` is executable, came from `gpu` and was never
    // submitted; `record` synchronizes every access; `gpu` owns every object
    // used; there are no semaphores; and every earlier submission succeeded.
    unsafe { gpu.submit(commands, &[], &[]) }?;
    // SAFETY: `readback` is an unmapped host-visible buffer of `gpu`. The
    // completed copy wrote all its bytes, the last barrier made them
    // available to the host, and nothing is pending.
    unsafe { gpu.download(readback) }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn each_format_presents_the_colors_its_layout_names() {
    let count = Context::new(true, false).unwrap().devices().unwrap().len();
    let mut tested = 0;
    for index in 0..count {
        let context = Context::new(true, false).unwrap();
        let messages = context.messages();
        let physical = context.devices().unwrap()[index];
        // SAFETY: `physical` was enumerated from `context` (the safety-usable
        // invariant of `devices`).
        let (profile, family) = unsafe {
            (
                context.profile(physical),
                context.graphics_compute_family(physical),
            )
        };
        let (true, Some(family)) = (profile.is_supported(), family) else {
            continue;
        };
        let features = |format| {
            // SAFETY: as above; every format queried is a core Vulkan 1.0 one.
            unsafe {
                context
                    .instance
                    .get_physical_device_format_properties(physical, format)
            }
            .optimal_tiling_features
        };
        let presented_features = Feature::TRANSFER_SRC | Feature::TRANSFER_DST | Feature::BLIT_DST;
        assert!(features(PRESENTED).contains(presented_features));
        for format in PixelFormat::ALL {
            assert!(
                PixelFormat::displayable(features(format.vk_format())),
                "{format:?}"
            );
        }
        // SAFETY: `Gpu::new` needs `physical` from `context`'s instance with
        // Vulkan 1.3, `synchronization2`, `dynamicRendering` and timeline
        // semaphores (a supported profile), and `family` a graphics and
        // compute family of it; no extension or optional feature is asked.
        let mut gpu =
            unsafe { Gpu::new(context, physical, family, &[], Features::default()) }.unwrap();
        for format in PixelFormat::ALL {
            // SAFETY: every format was just checked for the display features
            // and `PRESENTED` for the rest; each earlier `present` succeeded
            // (it unwrapped), so every earlier submission did.
            let shown = unsafe { present(&mut gpu, &messages, format) }.unwrap();
            assert!(
                close(&shown, &presented()),
                "{format:?}: {shown:?} != {:?}",
                presented()
            );
        }
        drop(gpu);
        let messages = messages.take();
        assert!(messages.is_empty(), "{messages:?}");
        tested += 1;
    }
    assert!(tested > 0, "no supported device");
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_format_the_device_cannot_present_is_refused_and_registers_nothing() {
    let m = Memory::new(1 << 20);
    let backing = m.allocate(4096).unwrap();
    let range = ByteRange::new(GuestVa(FRAME), 4096).unwrap();
    m.map(range, backing, 0, Protection::ReadWrite).unwrap();
    let count = crate::discover().unwrap().len();
    let mut tested = 0;
    for index in 0..count {
        let Ok(scheduler) = Scheduler::new(m.clone(), index, 8, 64 << 20) else {
            continue;
        };
        let mut p = Provider::new(scheduler);
        // All four formats are within Vulkan's required support, so every
        // supported device reports them: refusal is forced here.
        assert!(PixelFormat::ALL.into_iter().all(|f| p.supports(f)));
        let refused = PixelFormat::Rgba16f;
        p.displayable[refused as usize] = false;
        assert!(!p.supports(refused));
        let display = p.open_display().unwrap();
        let attributes = Attributes {
            width: 16,
            height: 8,
            pitch: 16,
            format: refused,
        };
        assert_eq!(
            p.register_buffer(display, 0, GuestVa(FRAME), attributes),
            Err(Error::UnsupportedFormat(refused))
        );
        assert_eq!(p.attributes(display, 0), Err(Error::InvalidBuffer));
        // Other formats are unaffected.
        let packed = Attributes {
            format: PixelFormat::Rgb10A2,
            ..attributes
        };
        p.register_buffer(display, 0, GuestVa(FRAME), packed)
            .unwrap();
        assert_eq!(p.attributes(display, 0), Ok(packed));
        assert!(p.scheduler().validation_messages().is_empty());
        p.scheduler().finish().unwrap();
        tested += 1;
    }
    assert!(tested > 0, "no supported device");
}
