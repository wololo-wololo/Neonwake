//! Command-buffer recording for guest frame presentation and optional readback.

use ash::vk;

use crate::check::{COPY_WRITE, HOST_READ, color_range, image_barrier};
use crate::gpu::Buffer;

/// How a frame reaches the swapchain image.
pub(super) enum Transfer {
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

/// Records the frame's copy into `target` and prepares it to present.
///
/// # Safety
///
/// The caller must ensure that:
/// - `device` is the live logical device that owns `commands`, `target`, and
///   every buffer/image in `copy` and `readback`;
/// - `commands` came from [`crate::gpu::Gpu::begin`] on that device, is in the
///   recording state, and the caller holds exclusive access to its pool;
/// - `target` is an image of a live swapchain with extent `extent` and
///   `TRANSFER_DST` usage (and `TRANSFER_SRC` if `readback` is `Some`), just
///   acquired with a pending signal on the semaphore that the submission waits
///   for at `ALL_TRANSFER`;
/// - for `Transfer::Direct`, `buffer` is a live `TRANSFER_SRC` buffer holding at
///   least `pitch * extent.height * 4` bytes (with `pitch >= extent.width`);
/// - for `Transfer::Scaled`, `buffer` is a live `TRANSFER_SRC` buffer holding at
///   least `pitch * size.height * 4` bytes, `image` is a live
///   `TRANSFER_DST | TRANSFER_SRC` image of extent `size` whose format supports
///   those usages and `BLIT_SRC` (and linear filtering when `filter` is
///   `LINEAR`), `target`'s format supports `BLIT_DST`, and `target` offsets lie
///   within `(0, 0, 0)..=(extent.width, extent.height, 1)`;
/// - `readback`, if `Some`, is a live `TRANSFER_DST` buffer holding at least
///   `extent.width * extent.height * 4` bytes;
/// - no other pending GPU work accesses `copy`'s staging resources or `readback`.
pub(super) unsafe fn record(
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
            // SAFETY: as for the barriers; `target` is in `TRANSFER_DST_OPTIMAL`.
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
            // SAFETY: by precondition, `buffer` holds `pitch * height * 4`
            // bytes of a frame of `extent`, and `target` is in `TRANSFER_DST_OPTIMAL`.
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
            // SAFETY: by precondition, `buffer` holds `pitch * size.height * 4`
            // bytes, `image` has extent `size` and is in `TRANSFER_DST_OPTIMAL`,
            // and `target` is in `TRANSFER_DST_OPTIMAL`.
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
            // SAFETY: `image` is in `TRANSFER_SRC_OPTIMAL`, `target` is in
            // `TRANSFER_DST_OPTIMAL`, `rectangle` lies within `extent`, and
            // blit/filter format features were verified by `plan`.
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
            // SAFETY: by precondition, `readback` holds `extent.width *
            // extent.height * 4` bytes and `target` is in `TRANSFER_SRC_OPTIMAL`.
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
            // SAFETY: as for the barriers; makes the readback copy visible to host reads.
            unsafe { device.cmd_pipeline_barrier2(commands, &info) };
        }
    }
}
