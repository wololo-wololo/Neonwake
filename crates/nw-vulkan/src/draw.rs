//! Vulkan recording of one guest draw (#142): the translated vertex and
//! pixel modules rendered into the batch's raw `R32G32B32A32_UINT` color
//! image with a D16 coverage image, which `resolve.comp` samples to write
//! the covered pixels into the guest's target (see `docs/GPU_SCHEDULING.md`,
//! Guest draws).

use crate::Error;
use crate::check::{image, pipeline_layout, range, shader, single, storage_set_layout};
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
/// scissor, `raster`'s culling and no blending. A mesh module (#88) in
/// place of `vertex` makes a mesh pipeline instead, with its required
/// subgroup size and full subgroups, whose set 0 also holds the launch
/// buffer at the module's `launch_binding`.
///
/// # Safety
///
/// The caller must ensure that `vertex` is a vertex or mesh module and
/// `pixel` is a pixel module from the `nw_shader` emitter. Their required
/// features must be enabled on `gpu`'s device. The device must support both
/// stages ([`crate::guest::graphics_support`] for a vertex pipeline, or
/// [`crate::mesh::check`] and [`crate::guest::mesh_pixel_support`] for a mesh
/// pipeline). `pixel` exports exactly target 0 and reads only parameters
/// the first stage exports. Both storage-only sets must fit the device's
/// per-stage storage-buffer and resource limits and the aggregate
/// storage-buffer limit, including the mesh launch buffer when present.
///
/// On success, the handles remain live until their owner retires the
/// recording batch or destroys the device.
pub(crate) unsafe fn draw_pipeline(
    gpu: &mut Gpu,
    (vertex, pixel): (&Module, &Module),
    raster: Raster,
) -> Result<DrawPipeline, Error> {
    let mesh = vertex.interface().mesh_requirements();
    let geometry = if mesh.is_some() {
        vk::ShaderStageFlags::MESH_EXT
    } else {
        vk::ShaderStageFlags::VERTEX
    };
    let stages = [geometry, vk::ShaderStageFlags::FRAGMENT];
    let mut sets = [vk::DescriptorSetLayout::null(); 2];
    for (k, (module, stage)) in [vertex, pixel].into_iter().zip(stages).enumerate() {
        // A mesh module's launch buffer follows its plan buffers.
        let launch = u32::from(module.interface().mesh.is_some());
        let bindings = FIRST_BUFFER_BINDING + module.interface().buffers + launch;
        // SAFETY: the precondition bounds `bindings`, which counts the
        // control binding, so it is at least 1.
        sets[k] = unsafe { storage_set_layout(gpu, bindings, stage) }?;
    }
    // SAFETY: `gpu` owns both storage-only set layouts, whose descriptor
    // counts meet the stage and aggregate limits by the precondition. No
    // push ranges are passed and two sets fit the mandatory set count.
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
    let mut required = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default();
    let mut first = stage(geometry, modules.0);
    if let Some(m) = mesh {
        if m.full_subgroups {
            first = first.flags(vk::PipelineShaderStageCreateFlags::REQUIRE_FULL_SUBGROUPS);
        }
        if let Some(size) = m.subgroup_size {
            required.required_subgroup_size = size;
            first = first.push_next(&mut required);
        }
    }
    let stages = [first, stage(vk::ShaderStageFlags::FRAGMENT, modules.1)];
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
    let info = vk::GraphicsPipelineCreateInfo::default();
    // A mesh pipeline has no vertex input or input assembly state.
    let info = if mesh.is_some() {
        info
    } else {
        info.vertex_input_state(&vertex_input)
            .input_assembly_state(&assembly)
    };
    let infos = [info
        .stages(&stages)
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
    // writing the position and a `u32x4` output per param (a mesh module a
    // `main` mesh entry point writing the same per-vertex outputs and
    // triangle indices, whose required subgroup size, full subgroups and
    // `meshShader` the precondition's `mesh::check` covers; it has no
    // vertex input or assembly state), and the pixel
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

/// A batch's color and depth images, shared by its guest draws in turn.
#[derive(Clone, Copy)]
pub(crate) struct Targets {
    pub color: (vk::Image, vk::ImageView),
    pub depth: (vk::Image, vk::ImageView),
}

/// Creates a batch's `COLOR` and `DEPTH` images of `extent`, usable as
/// attachments and sampled images.
///
/// # Safety
///
/// The caller must ensure that `extent` is nonzero and within
/// `maxImageDimension2D`, `maxFramebufferWidth` and `maxFramebufferHeight`.
/// Every device supports the usages: the Vulkan specification's "Required
/// Format Support" tables require `COLOR_ATTACHMENT` and `SAMPLED_IMAGE` with
/// optimal tiling for `R32G32B32A32_UINT`, and `DEPTH_STENCIL_ATTACHMENT`
/// and `SAMPLED_IMAGE` for `D16_UNORM`.
///
/// # Safety-usable invariant
///
/// Both images are new, single-sampled, with one mip level and layer, of
/// `extent`, with bound memory and the `UNDEFINED` layout, and they and
/// their views of their whole aspect are owned by `gpu` until the batch
/// they are sealed into retires (`Gpu::retire`).
pub(crate) unsafe fn targets(gpu: &mut Gpu, extent: vk::Extent2D) -> Result<Targets, Error> {
    let usage = vk::ImageUsageFlags::SAMPLED;
    // SAFETY: the formats' required support (above) and the precondition's
    // extent; `COLOR`'s only aspect is color.
    let color = unsafe {
        image(
            gpu,
            COLOR,
            extent,
            usage | vk::ImageUsageFlags::COLOR_ATTACHMENT,
            vk::ImageAspectFlags::COLOR,
        )
    }?;
    // SAFETY: as above; `DEPTH`'s only aspect is depth.
    let depth = unsafe {
        image(
            gpu,
            DEPTH,
            extent,
            usage | vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            vk::ImageAspectFlags::DEPTH,
        )
    }?;
    Ok(Targets { color, depth })
}

/// What [`record_pass`] draws.
pub(crate) struct Pass {
    pub pipeline: DrawPipeline,
    /// Sets for the pipeline's two set layouts.
    pub sets: [vk::DescriptorSet; 2],
    pub targets: Targets,
    /// The render area: the scissor, or a 1x1 area when it is empty.
    pub area: vk::Rect2D,
    pub viewport: vk::Viewport,
    pub scissor: vk::Rect2D,
    pub vertices: u32,
    pub instances: u32,
    /// The index buffer, the offset of its first index and its type.
    pub indices: Option<(Buffer, u64, vk::IndexType)>,
    /// A mesh pipeline's draws (#88), in order: each binds its set 0 (the
    /// stage's buffers and one chunk of launch records) and launches that
    /// many workgroups. Empty for a vertex pipeline.
    pub mesh: Vec<(vk::DescriptorSet, u32)>,
}

/// Records `pass`: the targets' `area` cleared to 0 and depth 1.0, the draw,
/// and both images moved to `SHADER_READ_ONLY_OPTIMAL` with the draw's
/// writes visible to compute shader sampled reads.
///
/// # Safety
///
/// The caller must ensure that:
/// - `commands` came from [`Gpu::begin`] on `gpu` and is recording outside
///   rendering;
/// - `pipeline` came from [`draw_pipeline`] on `gpu` and every set bound
///   below is live and matches its pipeline set layout. Each shader stays
///   within its descriptor ranges, with earlier buffer writes made visible
///   to the consuming stage;
/// - `targets` came from [`targets`] on `gpu`, `area` is nonempty and inside
///   their extent, `scissor` inside `area` or empty, and `viewport` within
///   the viewport limits with zero depths;
/// - the targets are unused or each earlier pass made its attachment writes
///   available with a barrier into the compute stage. Only compute shader
///   reads of those targets may follow that pass's barrier;
/// - `indices`, if present, is a buffer of `gpu` with index usage holding
///   `vertices` indices of its type from its offset, a multiple of the
///   index size, its earlier writes made visible to index reads. A UINT32
///   binding requires enabled `fullDrawIndexUint32`.
/// - for a mesh pipeline, `mesh` holds `VK_EXT_mesh_shader`'s commands for
///   `gpu`'s device (made with `meshShader` enabled), `pass.mesh` is
///   nonempty, `indices` is `None`, and each entry's set is a live set of
///   set layout 0 whose launch records cover its count of workgroups, a
///   count from 1 to `maxMeshWorkGroupCount[0]` and
///   `maxMeshWorkGroupTotalCount`; `sets[0]` is not bound. For
///   a vertex pipeline `pass.mesh` is empty.
pub(crate) unsafe fn record_pass(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    pass: &Pass,
    mesh: Option<&ash::ext::mesh_shader::Device>,
) -> Result<(), Error> {
    let color_write = (
        Stage::COLOR_ATTACHMENT_OUTPUT,
        Flags::COLOR_ATTACHMENT_WRITE,
    );
    let depth_write = (
        Stage::EARLY_FRAGMENT_TESTS | Stage::LATE_FRAGMENT_TESTS,
        Flags::DEPTH_STENCIL_ATTACHMENT_READ | Flags::DEPTH_STENCIL_ATTACHMENT_WRITE,
    );
    let sampled = (Stage::COMPUTE_SHADER, Flags::SHADER_SAMPLED_READ);
    // Earlier passes' writes reach the compute stage through their final
    // barrier, and their resolves read in it: all finish before the images
    // are discarded and drawn again.
    let resolved = (Stage::COMPUTE_SHADER, Flags::NONE);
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
    let (color, color_view) = pass.targets.color;
    let (depth, depth_view) = pass.targets.depth;
    let color_aspect = vk::ImageAspectFlags::COLOR;
    let depth_aspect = vk::ImageAspectFlags::DEPTH;
    let to_render = [
        transition(
            color,
            color_aspect,
            resolved,
            color_write,
            Layout::UNDEFINED,
            Layout::COLOR_ATTACHMENT_OPTIMAL,
        ),
        transition(
            depth,
            depth_aspect,
            resolved,
            depth_write,
            Layout::UNDEFINED,
            Layout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        ),
    ];
    let to_read = [
        transition(
            color,
            color_aspect,
            color_write,
            sampled,
            Layout::COLOR_ATTACHMENT_OPTIMAL,
            Layout::SHADER_READ_ONLY_OPTIMAL,
        ),
        transition(
            depth,
            depth_aspect,
            depth_write,
            sampled,
            Layout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            Layout::SHADER_READ_ONLY_OPTIMAL,
        ),
    ];
    let to_render = vk::DependencyInfo::default().image_memory_barriers(&to_render);
    let to_read = vk::DependencyInfo::default().image_memory_barriers(&to_read);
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
        .render_area(pass.area)
        .layer_count(1)
        .color_attachments(&color_attachment)
        .depth_attachment(&depth_attachment);
    let bind = vk::PipelineBindPoint::GRAPHICS;
    let device = gpu.device();
    // SAFETY: every command needs a recording command buffer whose queue
    // family supports graphics, given by the precondition and `begin`, and
    // exclusive access to its pool, given by `&mut Gpu`. Borrowed data
    // outlives each call.
    // 1. The first barrier needs `synchronization2` (enabled by
    //    `Gpu::device`). Its `UNDEFINED` old layout is valid whatever the
    //    current layout. The clear initializes the render area. On reuse,
    //    attachment writes were made available by the earlier pass's final
    //    barrier, and writes from that layout transition are automatically
    //    available. The shared compute scope chains both transitions and
    //    waits for any intervening resolve reads before discarding the image.
    // 2. Rendering needs `dynamicRendering`, attachments matching their
    //    layout, usage and formats, and an area inside them: `targets` made
    //    the images for this, the first barrier transitioned them, and the
    //    precondition places `area` inside their extent.
    // 3. The draw needs a pipeline made for these formats with all its
    //    state set: `draw_pipeline` made it for `COLOR` and `DEPTH`, the
    //    sets match its layouts (precondition), and the viewport and
    //    scissor, its only dynamic state, are set here within limits. An
    //    indexed draw reads `vertices` indices inside its buffer, with
    //    the full index range enabled for a UINT32 binding (precondition).
    //    Mesh draws use the enabled extension's entry point and the bound
    //    mesh pipeline, with one Y and Z group and X within both limits.
    // 4. The second barrier, outside rendering, makes the attachment writes
    //    visible to compute sampled reads and moves both images to
    //    `SHADER_READ_ONLY_OPTIMAL`, valid for their `SAMPLED` usage.
    unsafe {
        device.cmd_pipeline_barrier2(commands, &to_render);
        device.cmd_begin_rendering(commands, &rendering);
        device.cmd_bind_pipeline(commands, bind, pass.pipeline.pipeline);
        // A mesh pass binds set 0 per chunk below.
        let first = usize::from(!pass.mesh.is_empty());
        device.cmd_bind_descriptor_sets(
            commands,
            bind,
            pass.pipeline.layout,
            first as u32,
            &pass.sets[first..],
            &[],
        );
        device.cmd_set_viewport(commands, 0, &[pass.viewport]);
        device.cmd_set_scissor(commands, 0, &[pass.scissor]);
        match (mesh, pass.indices) {
            // 5. Each mesh draw rebinds set 0 to its chunk's records, with
            //    set 1 still bound (compatible layout), within the counts.
            (Some(mesh), _) if !pass.mesh.is_empty() => {
                for &(set, workgroups) in &pass.mesh {
                    device.cmd_bind_descriptor_sets(
                        commands,
                        bind,
                        pass.pipeline.layout,
                        0,
                        &[set],
                        &[],
                    );
                    mesh.cmd_draw_mesh_tasks(commands, workgroups, 1, 1);
                }
            }
            (_, Some((buffer, offset, kind))) => {
                device.cmd_bind_index_buffer(commands, buffer.handle, offset, kind);
                device.cmd_draw_indexed(commands, pass.vertices, pass.instances, 0, 0, 0);
            }
            (_, None) => device.cmd_draw(commands, pass.vertices, pass.instances, 0, 0),
        }
        device.cmd_end_rendering(commands);
        device.cmd_pipeline_barrier2(commands, &to_read);
    }
    Ok(())
}

/// The descriptor types of `resolve.comp`'s bindings 0, 1 and 2 at set 0.
const RESOLVE_BINDINGS: [vk::DescriptorType; 3] = [
    vk::DescriptorType::SAMPLED_IMAGE,
    vk::DescriptorType::SAMPLED_IMAGE,
    vk::DescriptorType::STORAGE_BUFFER,
];
/// `resolve.comp`'s seven `uint` push constants.
const RESOLVE_PUSH: u32 = 28;
/// The widest and highest rectangle one resolve dispatch covers: 65535
/// groups of 8 pixels, the minimum `maxComputeWorkGroupCount`.
pub(crate) const MAX_RESOLVE: u32 = 65_535 * 8;

/// `resolve.comp`'s pipeline: [`RESOLVE_BINDINGS`] and [`RESOLVE_PUSH`]
/// bytes of push constants. Its objects are owned by the `Gpu` that
/// created it.
#[derive(Clone, Copy)]
pub(crate) struct Resolve {
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

/// The target a [`Resolve`] writes: `pitch` pixels a row from word `first`
/// of `buffer`, in BGRA byte order if `bgra`.
pub(crate) struct Resolved {
    pub buffer: Buffer,
    pub first: u32,
    pub pitch: u32,
    pub bgra: bool,
}

impl Resolve {
    /// Creates the resolve pipeline. The Vulkan driver creates it before
    /// recording any batches, so its objects live until device teardown.
    pub fn new(gpu: &mut Gpu) -> Result<Self, Error> {
        let bindings: Vec<_> = (0u32..)
            .zip(RESOLVE_BINDINGS)
            .map(|(binding, kind)| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(kind)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: `vkCreateDescriptorSetLayout` needs a live device and
        // distinct bindings within the per-stage limits: two sampled images
        // and one storage buffer are within every device's minimums (16 and
        // 4).
        let set_layout = unsafe { gpu.device().create_descriptor_set_layout(&info, None) }?;
        // SAFETY: `Gpu::own` needs a new, unowned child, which `set_layout` is.
        unsafe { gpu.own(Object::SetLayout(set_layout)) };
        let push = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .size(RESOLVE_PUSH)];
        let sets = [set_layout];
        let info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&sets)
            .push_constant_ranges(&push);
        // SAFETY: the one live layout belongs to this device. Its two sampled
        // images and one storage buffer fit both stage and descriptor-set
        // limits and the combined stage resource limit. One set fits the
        // mandatory set count. The compute push range starts at zero, is
        // nonempty and 4-byte aligned, and fits the 128-byte minimum. The
        // arrays remain live through the call.
        let layout = unsafe { gpu.device().create_pipeline_layout(&info, None) }?;
        // SAFETY: `layout` is new and unowned; `gpu` owns its set layout.
        unsafe { gpu.own(Object::PipelineLayout(layout)) };
        // SAFETY: `resolve.comp` was compiled for Vulkan 1.3 with `glslc` and
        // passed `spirv-val`; it uses only the `Shader` capability.
        let module = unsafe { shader(gpu, include_bytes!("../shaders/resolve.comp.spv")) }?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let infos = [vk::ComputePipelineCreateInfo::default()
            .layout(layout)
            .stage(stage)];
        // SAFETY: `vkCreateComputePipelines` needs live objects, an existing
        // compute entry point, a layout matching the shader and a workgroup
        // within limits. `resolve.comp` declares `main` with an 8x8x1
        // workgroup (64 invocations, within every device's minimums), a
        // sampled `utexture2D` at binding 0, a sampled `texture2D` at binding
        // 1 and a storage buffer at binding 2 of set 0, and 28 bytes of push
        // constants: exactly `layout`.
        let pipeline = single(unsafe {
            gpu.device()
                .create_compute_pipelines(vk::PipelineCache::null(), &infos, None)
        })?;
        // SAFETY: `Gpu::own` needs a new, unowned child whose parents are
        // owned. `pipeline` is new, and `gpu` owns its layout and module.
        unsafe { gpu.own(Object::Pipeline(pipeline)) };
        Ok(Self {
            set_layout,
            layout,
            pipeline,
        })
    }

    /// Records the resolve of the `scissor` rectangle of `targets` into
    /// `into`, with a new descriptor set. Does nothing for an empty scissor.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `commands` came from [`Gpu::begin`] on `gpu` and is recording outside
    ///   rendering, and `self` came from [`Resolve::new`] on `gpu`;
    /// - `targets` came from [`targets`] on `gpu`, both images are in
    ///   `SHADER_READ_ONLY_OPTIMAL` with their earlier writes visible to
    ///   compute sampled reads. A nonempty `scissor` lies inside their
    ///   extent and is at most [`MAX_RESOLVE`] pixels wide and high;
    /// - `into.buffer` came from [`Gpu::buffer`] on `gpu` with storage usage
    ///   and at most `2^27` bytes, its earlier accesses synchronized with
    ///   compute storage writes, and word `first + y * pitch + x` of every
    ///   pixel `(x, y)` of `scissor` is inside it.
    pub unsafe fn record(
        self,
        gpu: &mut Gpu,
        commands: vk::CommandBuffer,
        targets: &Targets,
        scissor: vk::Rect2D,
        into: &Resolved,
    ) -> Result<(), Error> {
        let vk::Extent2D { width, height } = scissor.extent;
        if width == 0 || height == 0 {
            return Ok(());
        }
        let sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLED_IMAGE,
                descriptor_count: 2,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 1,
            },
        ];
        let info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(&sizes);
        // SAFETY: `vkCreateDescriptorPool` needs a live device and nonzero
        // counts.
        let pool = unsafe { gpu.device().create_descriptor_pool(&info, None) }?;
        // SAFETY: `Gpu::own` needs a new, unowned child, which `pool` is.
        unsafe { gpu.own(Object::DescriptorPool(pool)) };
        crate::gpu::injected(crate::gpu::Call::Descriptor)?;
        let set_layouts = [self.set_layout];
        let info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(pool)
            .set_layouts(&set_layouts);
        // SAFETY: `vkAllocateDescriptorSets` needs a live pool with room,
        // exclusive access to it and live layouts. The pool is new, local and
        // holds exactly this set's descriptors; `gpu` keeps the layout live.
        // The pool frees the set.
        let set = unsafe { gpu.device().allocate_descriptor_sets(&info) }?[0];
        let image = |view| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(Layout::SHADER_READ_ONLY_OPTIMAL)]
        };
        let (colors, depth) = (image(targets.color.1), image(targets.depth.1));
        let storage = [vk::DescriptorBufferInfo::default()
            .buffer(into.buffer.handle)
            .range(vk::WHOLE_SIZE)];
        let write = |binding: u32| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(RESOLVE_BINDINGS[binding as usize])
        };
        let writes = [
            write(0).image_info(&colors),
            write(1).image_info(&depth),
            write(2).buffer_info(&storage),
        ];
        // SAFETY: `vkUpdateDescriptorSets` needs a live set not in use and
        // descriptors matching its bindings: live views of images with
        // `SAMPLED` usage, whose formats support sampling (`targets`), in the
        // layout they are in when the dispatch runs (precondition), and a
        // live storage buffer whose whole range is within the `2^27`-byte
        // minimum `maxStorageBufferRange` (precondition).
        unsafe { gpu.device().update_descriptor_sets(&writes, &[]) };
        crate::gpu::injected(crate::gpu::Call::Descriptor)?;
        let words = [
            scissor.offset.x as u32,
            scissor.offset.y as u32,
            width,
            height,
            into.pitch,
            into.first,
            u32::from(into.bgra),
        ];
        let mut push = [0u8; RESOLVE_PUSH as usize];
        for (bytes, word) in push.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *bytes = word.to_ne_bytes();
        }
        let bind = vk::PipelineBindPoint::COMPUTE;
        let device = gpu.device();
        // SAFETY: every command needs a recording command buffer with compute
        // support outside rendering and exclusive access to its pool, given
        // by the preconditions, `begin` and `&mut Gpu`. Borrowed data
        // outlives each call. The set and pipeline share `self.layout`, and
        // the 28 push bytes fill its push range. The dispatch needs everything
        // bound and group counts within the minimum `maxComputeWorkGroupCount`
        // of 65535: both sides are at most `MAX_RESOLVE` (precondition), so
        // `ceil(n / 8)` is at most 65535. The shader reads pixel `origin + g`
        // of each image for `g < size`, inside them, and writes word
        // `first + y * pitch + x` of each such pixel, inside `into.buffer`
        // (precondition); a buffer of at most 2^27 bytes keeps that index
        // below 2^25, so the `uint` arithmetic does not wrap. Earlier accesses
        // are synchronized (precondition).
        unsafe {
            device.cmd_bind_pipeline(commands, bind, self.pipeline);
            device.cmd_bind_descriptor_sets(commands, bind, self.layout, 0, &[set], &[]);
            device.cmd_push_constants(
                commands,
                self.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &push,
            );
            device.cmd_dispatch(commands, width.div_ceil(8), height.div_ceil(8), 1);
        }
        Ok(())
    }
}
