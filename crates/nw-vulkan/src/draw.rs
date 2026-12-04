//! Vulkan recording of one guest draw (#142): the translated vertex and
//! pixel modules rendered into a raw `R32G32B32A32_UINT` color image with a
//! D16 coverage image, both copied to buffers for `resolve.comp`, which
//! writes the covered pixels into the guest's target (see
//! `docs/GPU_COMMANDS.md`, Draws).

use crate::Error;
use crate::check::{
    COPY_WRITE, copy_region, image, pipeline_layout, range, shader, single, storage_set_layout,
};
use crate::gpu::{Buffer, Gpu, Object};
use ash::vk;
use nw_shader::spirv::{FIRST_BUFFER_BINDING, Module};
use vk::{AccessFlags2 as Flags, ImageLayout as Layout, PipelineStageFlags2 as Stage};

pub(crate) const COLOR: vk::Format = vk::Format::R32G32B32A32_UINT;
pub(crate) const DEPTH: vk::Format = vk::Format::D16_UNORM;

/// A guest draw's pipeline and its two set layouts (vertex, then pixel).
/// Its objects are owned by the `Gpu` that created it.
#[derive(Clone, Copy)]
pub(crate) struct DrawPipeline {
    pub pipeline: vk::Pipeline,
    pub layout: vk::PipelineLayout,
    pub sets: [vk::DescriptorSetLayout; 2],
}

/// The cull state a draw pipeline is built with.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Raster {
    pub cull_front: bool,
    pub cull_back: bool,
    pub front_clockwise: bool,
}

/// Creates the pipeline of a guest draw: `vertex` and `pixel` drawing
/// triangle lists to one `COLOR` attachment and a `DEPTH` attachment that
/// every fragment writes 0 to (test `ALWAYS`), with dynamic viewport and
/// scissor, `raster`'s culling and no blending.
///
/// # Safety
///
/// The caller must ensure that `vertex` is a vertex module and `pixel` a
/// pixel module from the `nw_shader` emitter that `gpu`'s device supports
/// with the features they need enabled ([`crate::guest::graphics_support`]
/// with one target), that `pixel` exports exactly color target 0 and reads
/// only params `vertex` exports, and that `1 + buffers` of each is within
/// `maxPerStageDescriptorStorageBuffers`.
///
/// On success, the handles remain live until their owner retires the
/// recording batch or destroys the device.
pub(crate) unsafe fn draw_pipeline(
    gpu: &mut Gpu,
    (vertex, pixel): (&Module, &Module),
    raster: Raster,
) -> Result<DrawPipeline, Error> {
    let stages = [vk::ShaderStageFlags::VERTEX, vk::ShaderStageFlags::FRAGMENT];
    let mut sets = [vk::DescriptorSetLayout::null(); 2];
    for (k, (module, stage)) in [vertex, pixel].into_iter().zip(stages).enumerate() {
        let bindings = FIRST_BUFFER_BINDING + module.interface().buffers;
        // SAFETY: the precondition bounds `bindings`, which counts the
        // control binding, so it is at least 1.
        sets[k] = unsafe { storage_set_layout(gpu, bindings, stage) }?;
    }
    // SAFETY: `gpu` owns both set layouts; no push ranges are passed.
    let layout = unsafe { pipeline_layout(gpu, &sets, &[]) }?;
    // SAFETY: the precondition gives modules from the emitter that the
    // device supports with their features enabled. The emitter's output is
    // SPIR-V for Vulkan 1.3 (checked by `spirv-val` over its fixtures, and by
    // the validation layer the GPU tests require).
    let modules = unsafe { (shader(gpu, &vertex.bytes())?, shader(gpu, &pixel.bytes())?) };
    let stage = |stage, module| {
        vk::PipelineShaderStageCreateInfo::default()
            .stage(stage)
            .module(module)
            .name(c"main")
    };
    let stages = [
        stage(vk::ShaderStageFlags::VERTEX, modules.0),
        stage(vk::ShaderStageFlags::FRAGMENT, modules.1),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let mut cull = vk::CullModeFlags::NONE;
    if raster.cull_front {
        cull |= vk::CullModeFlags::FRONT;
    }
    if raster.cull_back {
        cull |= vk::CullModeFlags::BACK;
    }
    let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(cull)
        .front_face(if raster.front_clockwise {
            vk::FrontFace::CLOCKWISE
        } else {
            vk::FrontFace::COUNTER_CLOCKWISE
        })
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let depth = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::ALWAYS);
    let attachments = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
    let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
    let formats = [COLOR];
    let mut rendering = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&formats)
        .depth_attachment_format(DEPTH);
    let infos = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .depth_stencil_state(&depth)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .push_next(&mut rendering)];
    // SAFETY: `vkCreateGraphicsPipelines` needs live objects, existing entry
    // points with matching interfaces, complete state within limits, and
    // `dynamicRendering`, as there is no render pass. The emitter gives the
    // vertex module a `main` vertex entry point with no vertex inputs,
    // writing the position and a `u32x4` output per param, and the pixel
    // module a `main` fragment entry point reading per-vertex `u32x4` inputs
    // at params the vertex module writes and writing a `u32x4` output at
    // location 0 only (the precondition), which matches the one integer
    // `COLOR` attachment. Their resources are their control and buffer
    // bindings at sets 0 and 1, which `layout` holds. `COLOR` supports color
    // attachments and `DEPTH` depth attachments on every device. One
    // viewport and scissor, both dynamic, need no optional feature, and
    // `Gpu::device` enables dynamic rendering. All borrowed state outlives
    // the call.
    let pipeline = single(unsafe {
        gpu.device()
            .create_graphics_pipelines(vk::PipelineCache::null(), &infos, None)
    })?;
    // SAFETY: `Gpu::own` needs a new, unowned child whose parents are owned.
    // `pipeline` is new, and `gpu` owns its layout and modules.
    unsafe { gpu.own(Object::Pipeline(pipeline)) };
    Ok(DrawPipeline {
        pipeline,
        layout,
        sets,
    })
}

/// What [`record_pass`] draws.
pub(crate) struct Pass {
    pub pipeline: DrawPipeline,
    /// Sets for the pipeline's two set layouts.
    pub sets: [vk::DescriptorSet; 2],
    pub extent: vk::Extent2D,
    pub viewport: vk::Viewport,
    pub scissor: vk::Rect2D,
    pub vertices: u32,
    pub instances: u32,
    /// The index buffer, the offset of its first index and its type.
    pub indices: Option<(Buffer, u64, vk::IndexType)>,
    /// Receives the color image's pixels, 16 bytes each, row by row.
    pub colors: Buffer,
    /// Receives tightly packed 2-byte depth values, padded to whole words.
    pub depth: Buffer,
}

/// Records `pass`: new color and depth images, cleared to 0 and 1.0, the
/// draw, and copies of both images to `colors` and `depth`, which end
/// visible to compute shader storage reads.
///
/// # Safety
///
/// The caller must ensure that:
/// - `commands` came from [`Gpu::begin`] on `gpu` and is recording outside
///   rendering;
/// - `pipeline` came from [`draw_pipeline`] on `gpu`, and `sets` are live
///   sets of its set layouts whose buffers the draw only accesses inside,
///   their earlier writes made visible to vertex and fragment shaders;
/// - `extent` is nonzero and within the device's image and framebuffer
///   limits, `scissor` inside it, and `viewport` within the viewport limits
///   with zero depths;
/// - `indices`, if present, is a buffer of `gpu` with index usage holding
///   `vertices` indices of its type from its offset, a multiple of the
///   index size, its earlier writes made visible to index reads. A UINT32
///   binding requires enabled `fullDrawIndexUint32`;
/// - `colors` and `depth` are unused storage buffers of `gpu` with
///   `TRANSFER_DST` usage. `colors` holds 16 bytes per pixel. `depth`
///   holds exactly 2 bytes per pixel, rounded up to a multiple of 4.
pub(crate) unsafe fn record_pass(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    pass: &Pass,
) -> Result<(), Error> {
    let usage = vk::ImageUsageFlags::TRANSFER_SRC;
    // SAFETY: Vulkan requires `COLOR` to support color attachments and
    // `DEPTH` depth attachments with optimal tiling, both with transfer
    // sources; the precondition bounds the extent.
    let (color, color_view) = unsafe {
        image(
            gpu,
            COLOR,
            pass.extent,
            usage | vk::ImageUsageFlags::COLOR_ATTACHMENT,
            vk::ImageAspectFlags::COLOR,
        )
    }?;
    // SAFETY: as above.
    let (depth, depth_view) = unsafe {
        image(
            gpu,
            DEPTH,
            pass.extent,
            usage | vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            vk::ImageAspectFlags::DEPTH,
        )
    }?;
    let color_write = (
        Stage::COLOR_ATTACHMENT_OUTPUT,
        Flags::COLOR_ATTACHMENT_WRITE,
    );
    let depth_write = (
        Stage::EARLY_FRAGMENT_TESTS | Stage::LATE_FRAGMENT_TESTS,
        Flags::DEPTH_STENCIL_ATTACHMENT_READ | Flags::DEPTH_STENCIL_ATTACHMENT_WRITE,
    );
    let copy_read = (Stage::COPY, Flags::TRANSFER_READ);
    let none = (Stage::NONE, Flags::NONE);
    let transition = |image,
                      aspect,
                      (src, src_access): (Stage, Flags),
                      (dst, dst_access): (Stage, Flags),
                      old,
                      new| {
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(src)
            .src_access_mask(src_access)
            .dst_stage_mask(dst)
            .dst_access_mask(dst_access)
            .old_layout(old)
            .new_layout(new)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(range(aspect))
    };
    let color_aspect = vk::ImageAspectFlags::COLOR;
    let depth_aspect = vk::ImageAspectFlags::DEPTH;
    let to_render = [
        transition(
            color,
            color_aspect,
            none,
            color_write,
            Layout::UNDEFINED,
            Layout::COLOR_ATTACHMENT_OPTIMAL,
        ),
        transition(
            depth,
            depth_aspect,
            none,
            depth_write,
            Layout::UNDEFINED,
            Layout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        ),
    ];
    let to_copy = [
        transition(
            color,
            color_aspect,
            color_write,
            copy_read,
            Layout::COLOR_ATTACHMENT_OPTIMAL,
            Layout::TRANSFER_SRC_OPTIMAL,
        ),
        transition(
            depth,
            depth_aspect,
            depth_write,
            copy_read,
            Layout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            Layout::TRANSFER_SRC_OPTIMAL,
        ),
    ];
    let to_render = vk::DependencyInfo::default().image_memory_barriers(&to_render);
    let to_copy = vk::DependencyInfo::default().image_memory_barriers(&to_copy);
    let color_attachment = [vk::RenderingAttachmentInfo::default()
        .image_view(color_view)
        .image_layout(Layout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            color: vk::ClearColorValue { uint32: [0; 4] },
        })];
    let depth_attachment = vk::RenderingAttachmentInfo::default()
        .image_view(depth_view)
        .image_layout(Layout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            depth_stencil: vk::ClearDepthStencilValue {
                depth: 1.0,
                stencil: 0,
            },
        });
    let rendering = vk::RenderingInfo::default()
        .render_area(vk::Rect2D::default().extent(pass.extent))
        .layer_count(1)
        .color_attachments(&color_attachment)
        .depth_attachment(&depth_attachment);
    let color_region = [copy_region(pass.extent)];
    let depth_region = [vk::BufferImageCopy::default()
        .image_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(depth_aspect)
                .layer_count(1),
        )
        .image_extent(pass.extent.into())];
    let odd = !pass.extent.width.is_multiple_of(2) && !pass.extent.height.is_multiple_of(2);
    let bind = vk::PipelineBindPoint::GRAPHICS;
    let device = gpu.device();
    // SAFETY: every command needs a recording command buffer whose queue
    // family supports graphics, given by the precondition and `begin`, and
    // exclusive access to its pool, given by `&mut Gpu`. Borrowed data
    // outlives each call.
    // 1. The first barrier needs `synchronization2` (enabled by
    //    `Gpu::device`) and the images' current `UNDEFINED` layout, which
    //    `image` gives for these new images.
    // 2. Rendering needs `dynamicRendering` and attachments matching their
    //    layout, usage, formats and area: the images were made for them and
    //    transitioned by the first barrier.
    // 3. The draw needs a pipeline made for these formats with all its
    //    state set: `draw_pipeline` made it for `COLOR` and `DEPTH`, the
    //    sets match its layouts (precondition), and the viewport and
    //    scissor, its only dynamic state, are set here within limits. An
    //    indexed draw reads `vertices` indices inside its buffer.
    // 4. The second barrier, outside rendering, makes the attachment writes
    //    visible to the copies and moves both images to `TRANSFER_SRC`.
    // 5. The copies write each image's tightly packed pixels into buffers
    //    with room for them (precondition), the depth aspect alone for the
    //    depth image; a depth copy's buffer offset 0 is a multiple of 4.
    // 6. For odd extents the whole final depth word is in bounds and
    //    four-byte aligned by the size precondition. Fill that word
    //    outside rendering before the copy overwrites its first half,
    //    with a buffer barrier ordering the overlapping writes. Both
    //    commands and the non-sparse transfer destination are from
    //    `gpu` and use the same queue family.
    unsafe {
        device.cmd_pipeline_barrier2(commands, &to_render);
        device.cmd_begin_rendering(commands, &rendering);
        device.cmd_bind_pipeline(commands, bind, pass.pipeline.pipeline);
        device.cmd_bind_descriptor_sets(commands, bind, pass.pipeline.layout, 0, &pass.sets, &[]);
        device.cmd_set_viewport(commands, 0, &[pass.viewport]);
        device.cmd_set_scissor(commands, 0, &[pass.scissor]);
        match pass.indices {
            Some((buffer, offset, kind)) => {
                device.cmd_bind_index_buffer(commands, buffer.handle, offset, kind);
                device.cmd_draw_indexed(commands, pass.vertices, pass.instances, 0, 0, 0);
            }
            None => device.cmd_draw(commands, pass.vertices, pass.instances, 0, 0),
        }
        device.cmd_end_rendering(commands);
        device.cmd_pipeline_barrier2(commands, &to_copy);
        device.cmd_copy_image_to_buffer(
            commands,
            color,
            Layout::TRANSFER_SRC_OPTIMAL,
            pass.colors.handle,
            &color_region,
        );
        if odd {
            // The resolve loads u32 words, including the final padding.
            let offset = pass.depth.size as u64 - 4;
            device.cmd_fill_buffer(commands, pass.depth.handle, offset, 4, 0);
            let tail = [vk::BufferMemoryBarrier2::default()
                .src_stage_mask(Stage::ALL_TRANSFER)
                .src_access_mask(Flags::TRANSFER_WRITE)
                .dst_stage_mask(Stage::COPY)
                .dst_access_mask(Flags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(pass.depth.handle)
                .offset(offset)
                .size(4)];
            let to_depth_copy = vk::DependencyInfo::default().buffer_memory_barriers(&tail);
            device.cmd_pipeline_barrier2(commands, &to_depth_copy);
        }
        device.cmd_copy_image_to_buffer(
            commands,
            depth,
            Layout::TRANSFER_SRC_OPTIMAL,
            pass.depth.handle,
            &depth_region,
        );
    }
    let transfer_write = if odd {
        (Stage::ALL_TRANSFER, Flags::TRANSFER_WRITE)
    } else {
        COPY_WRITE
    };
    // SAFETY: recording outside rendering. This orders the copy writes
    // and, for odd extents, the fill that supplies the padding bytes.
    unsafe {
        gpu.barrier(
            commands,
            transfer_write,
            (Stage::COMPUTE_SHADER, Flags::SHADER_STORAGE_READ),
        )
    };
    Ok(())
}
