//! Validated offscreen checks with host-authored work and exact expected bytes.
//! They do not test guest shader translation.

use std::io::Cursor;
use std::path::Path;
use std::time::Instant;

use ash::vk;

use crate::gpu::{Buffer, Features, Gpu, Object};
use crate::pipeline_cache::{CacheMeasurement, Load, PipelineStats};
use crate::{Context, Error, Profile, mesh, profiles};

const WORDS: u32 = 16 << 10;
/// Must match `local_size_x` in `sentinel.comp`.
const GROUP_WORDS: u32 = 64;
/// Width and height of the triangle's target, as `triangle.vert` expects.
pub(crate) const EXTENT: u32 = 64;
const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

const COPY_READ: Access = (Stage::COPY, AccessFlags::TRANSFER_READ);
pub(crate) const COPY_WRITE: Access = (Stage::COPY, AccessFlags::TRANSFER_WRITE);
pub(crate) const HOST_READ: Access = (Stage::HOST, AccessFlags::HOST_READ);
const COLOR_WRITE: Access = (
    Stage::COLOR_ATTACHMENT_OUTPUT,
    AccessFlags::COLOR_ATTACHMENT_WRITE,
);
pub(crate) const SHADER_WRITE: Access = (Stage::COMPUTE_SHADER, AccessFlags::SHADER_STORAGE_WRITE);

use vk::AccessFlags2 as AccessFlags;
use vk::BufferUsageFlags as Usage;
use vk::MemoryPropertyFlags as Memory;
use vk::PipelineStageFlags2 as Stage;
pub(crate) type Access = (Stage, AccessFlags);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Check {
    Copy,
    Compute,
    Triangle,
    Mesh,
}

impl Check {
    const ALL: [Self; 4] = [Self::Copy, Self::Compute, Self::Triangle, Self::Mesh];

    fn name(self) -> &'static str {
        match self {
            Self::Copy => "buffer-round-trip",
            Self::Compute => "compute-sentinel",
            Self::Triangle => "offscreen-triangle",
            Self::Mesh => "offscreen-mesh",
        }
    }

    /// Exact output, worked out on the CPU. It is never empty.
    fn expected(self) -> Vec<u8> {
        match self {
            Self::Copy => input_words().flat_map(u32::to_le_bytes).collect(),
            Self::Compute => (0..)
                .zip(input_words())
                .map(|(i, word)| word.wrapping_mul(3).wrapping_add(i) ^ 0xa5a5_a5a5)
                .flat_map(u32::to_le_bytes)
                .collect(),
            // The mesh check's culled triangle must leave no pixel, so its
            // image is the triangle check's.
            Self::Triangle | Self::Mesh => (0..EXTENT)
                .flat_map(|y| (0..EXTENT).map(move |x| x + 2 * y <= 62))
                .flat_map(|covered| match covered {
                    true => [0xff, 0x00, 0x33, 0x99],
                    false => [0x00, 0x00, 0x00, 0xff],
                })
                .collect(),
        }
    }
}

/// A recording with one known hazard, used to prove that validation works. It
/// is never submitted. Every other dependency is kept, so that only the named
/// hazard can be reported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    CopyToCopy,
    CopyToShader,
    ShaderToCopy,
}

impl Probe {
    const ALL: [Self; 3] = [Self::CopyToCopy, Self::CopyToShader, Self::ShaderToCopy];

    fn name(self) -> &'static str {
        match self {
            Self::CopyToCopy => "probe-copy-to-copy",
            Self::CopyToShader => "probe-copy-to-shader",
            Self::ShaderToCopy => "probe-shader-to-copy",
        }
    }

    fn check(self) -> Check {
        match self {
            Self::CopyToCopy => Check::Copy,
            Self::CopyToShader | Self::ShaderToCopy => Check::Compute,
        }
    }

    fn hazard(self) -> &'static str {
        match self {
            Self::CopyToShader => "SYNC-HAZARD-WRITE-AFTER-WRITE",
            Self::CopyToCopy | Self::ShaderToCopy => "SYNC-HAZARD-READ-AFTER-WRITE",
        }
    }

    /// Fails unless validation reported this hazard. Other messages can come
    /// from a real bug in the shared recording code. They don't mean that
    /// validation is broken, so the real check must run and report that bug.
    fn verify(self, result: &CheckResult) -> Result<(), Error> {
        let detected = result.messages.iter().any(|id| id == self.hazard());
        match result.result {
            Err(Error::Validation) if detected => Ok(()),
            Err(Error::Validation) | Ok(_) => Err(Error::ValidationUnavailable),
            Err(error) => Err(error),
        }
    }

    /// Verifies every supported device and returns the first error. Device
    /// errors are added to `failures`, so they aren't reported as untested.
    /// So are core validation errors, as they can stop the layer from tracking
    /// the faulty command and reporting the hazard.
    fn verify_all(
        self,
        probes: Vec<CheckResult>,
        failures: &mut Vec<CheckResult>,
    ) -> Result<(), Error> {
        let mut proof = Ok(());
        for result in probes {
            if result.profile.is_supported()
                && let Err(error) = self.verify(&result)
            {
                proof = proof.and(Err(error));
                let invalid = result.messages.iter().any(|id| id.starts_with("VUID-"));
                if invalid || error != Error::ValidationUnavailable {
                    failures.push(result);
                }
            }
        }
        proof
    }
}

/// A non-repeating pattern, so that shifted or partial copies fail.
fn input_words() -> impl Iterator<Item = u32> {
    (0..WORDS).map(|word| word.wrapping_mul(0x9e37_79b1))
}

/// Result of one check on one device.
#[derive(Debug)]
pub struct CheckResult {
    pub name: &'static str,
    pub profile: Profile,
    /// Whether the bytes matched, or why the check did not complete.
    pub result: Result<bool, Error>,
    /// IDs of validation warnings and errors, including any from teardown.
    pub messages: Vec<String>,
}

impl CheckResult {
    /// Whether this result counts as a device test; see [`Self::tested`].
    pub fn is_supported(&self) -> bool {
        self.tested()
    }
    pub fn passed(&self) -> bool {
        self.result == Ok(true) && self.messages.is_empty()
    }

    /// Whether this result counts as a test of the device. A device outside the
    /// base profile is untested. So is one that cleanly lacks the explicit
    /// presentation-fence capability or a mesh requirement, which are checked
    /// before any object is created. Validation messages make it a failure
    /// again.
    pub fn tested(&self) -> bool {
        let skipped = matches!(
            self.result,
            Err(Error::UnsupportedPresentation | Error::UnsupportedMesh(_))
        );
        self.profile.is_supported() && !(skipped && self.messages.is_empty())
    }
}

/// Returns the only pipeline from a creation call that requested one.
pub(crate) fn single(
    result: Result<Vec<vk::Pipeline>, (Vec<vk::Pipeline>, vk::Result)>,
) -> Result<vk::Pipeline, Error> {
    // With one pipeline requested, a failure creates none, so nothing leaks.
    Ok(result.map_err(|(_, error)| error)?[0])
}

/// # Safety
///
/// The caller must ensure that `code` is valid SPIR-V for Vulkan 1.3 and only
/// uses capabilities that `gpu`'s device supports with the features enabled on it.
///
/// If this succeeds, the module is live until its batch retires or `gpu` finishes/drops.
pub(crate) unsafe fn shader(gpu: &mut Gpu, code: &[u8]) -> Result<vk::ShaderModule, Error> {
    let code = ash::util::read_spv(&mut Cursor::new(code)).map_err(|_| Error::InvalidShader)?;
    let info = vk::ShaderModuleCreateInfo::default().code(&code);
    // SAFETY: `vkCreateShaderModule` needs a live device and valid, supported,
    // aligned SPIR-V. `Gpu::device` and the precondition give the first two,
    // and `read_spv` returns aligned words.
    let module = unsafe { gpu.device().create_shader_module(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child, which `module` is.
    unsafe { gpu.own(Object::Shader(module)) };
    Ok(module)
}

/// # Safety
///
/// The caller must provide at most two live set layouts owned by this device
/// (within the mandatory `maxBoundDescriptorSets` of 4), containing only
/// storage-buffer bindings, whose descriptor counts per stage fit
/// `maxPerStageDescriptorStorageBuffers` and `maxPerStageResources`, and whose
/// total fits `maxDescriptorSetStorageBuffers`. Push ranges must be empty or
/// one zero-offset COMPUTE range whose nonzero size is a multiple of four and
/// at most 128 bytes, within the mandatory push-constant limit.
///
/// If this succeeds, the layout is live until its batch retires or `gpu` finishes/drops.
pub(crate) unsafe fn pipeline_layout(
    gpu: &mut Gpu,
    sets: &[vk::DescriptorSetLayout],
    push: &[vk::PushConstantRange],
) -> Result<vk::PipelineLayout, Error> {
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(sets)
        .push_constant_ranges(push);
    // SAFETY: `vkCreatePipelineLayout` needs a live device, live set layouts
    // and push ranges within `maxPushConstantsSize`, which is at least 128.
    // `Gpu::device` and the preconditions give these. The precondition bounds
    // the set count and the descriptor counts against per-stage and aggregate
    // set limits.
    let layout = unsafe { gpu.device().create_pipeline_layout(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child whose parents are owned.
    // `layout` is new, and the precondition covers the set layouts.
    unsafe { gpu.own(Object::PipelineLayout(layout)) };
    Ok(layout)
}

/// A set layout of `bindings` storage buffers, at bindings `0..bindings`,
/// that `stages` use.
///
/// # Safety
///
/// The caller must ensure that `bindings` is at least 1 and at most the
/// device's `maxPerStageDescriptorStorageBuffers`.
///
/// If this succeeds, the layout is live until `gpu` is dropped.
pub(crate) unsafe fn storage_set_layout(
    gpu: &mut Gpu,
    bindings: u32,
    stages: vk::ShaderStageFlags,
) -> Result<vk::DescriptorSetLayout, Error> {
    // SAFETY: the same precondition; no flags.
    unsafe {
        storage_set_layout_with(
            gpu,
            bindings,
            stages,
            vk::DescriptorSetLayoutCreateFlags::empty(),
        )
    }
}

/// [`storage_set_layout`] with creation `flags`.
///
/// # Safety
///
/// As for [`storage_set_layout`]. `DESCRIPTOR_BUFFER_EXT` also needs
/// `descriptorBuffer` enabled.
pub(crate) unsafe fn storage_set_layout_with(
    gpu: &mut Gpu,
    bindings: u32,
    stages: vk::ShaderStageFlags,
    flags: vk::DescriptorSetLayoutCreateFlags,
) -> Result<vk::DescriptorSetLayout, Error> {
    let kind = vk::DescriptorType::STORAGE_BUFFER;
    let list: Vec<_> = (0..bindings)
        .map(|binding| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(kind)
                .descriptor_count(1)
                .stage_flags(stages)
        })
        .collect();
    let info = vk::DescriptorSetLayoutCreateInfo::default()
        .flags(flags)
        .bindings(&list);
    // SAFETY: `vkCreateDescriptorSetLayout` needs a live device and valid
    // bindings: distinct numbers, within `maxPerStageDescriptorStorageBuffers`
    // by the precondition, and flags whose features are enabled.
    let set_layout = unsafe { gpu.device().create_descriptor_set_layout(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child, which `set_layout` is.
    unsafe { gpu.own(Object::SetLayout(set_layout)) };
    Ok(set_layout)
}

/// A buffer range bound as one storage descriptor.
#[derive(Clone, Copy)]
pub(crate) struct Bound {
    pub buffer: Buffer,
    pub offset: u64,
    pub range: u64,
}

impl Bound {
    pub fn whole(buffer: Buffer) -> Self {
        Self {
            buffer,
            offset: 0,
            range: buffer.size as u64,
        }
    }
}

/// A descriptor set of `set_layout` holding `buffers`, from a new pool.
///
/// # Safety
///
/// The caller must ensure that `set_layout` came from [`storage_set_layout`]
/// on `gpu` with `buffers.len()` bindings, and that each buffer came from
/// [`Gpu::buffer`] on `gpu` with storage usage and at most `2^27` bytes, the
/// minimum `maxStorageBufferRange`.
///
/// If this succeeds, the pool is live until `gpu` is dropped.
pub(crate) unsafe fn storage_set(
    gpu: &mut Gpu,
    set_layout: vk::DescriptorSetLayout,
    buffers: &[Buffer],
) -> Result<vk::DescriptorSet, Error> {
    let bound: Vec<Bound> = buffers.iter().copied().map(Bound::whole).collect();
    // SAFETY: each whole buffer is a range from offset 0, which is aligned,
    // of at most `2^27` bytes, by this function's precondition.
    unsafe { storage_set_ranges(gpu, set_layout, &bound) }
}

/// [`storage_set`] binding a range of each buffer.
///
/// # Safety
///
/// As [`storage_set`], for each range's buffer; and each range must be
/// nonempty, lie inside its buffer, start at a multiple of
/// `minStorageBufferOffsetAlignment` and hold at most `2^27` bytes.
pub(crate) unsafe fn storage_set_ranges(
    gpu: &mut Gpu,
    set_layout: vk::DescriptorSetLayout,
    buffers: &[Bound],
) -> Result<vk::DescriptorSet, Error> {
    let kind = vk::DescriptorType::STORAGE_BUFFER;
    let sizes = [vk::DescriptorPoolSize {
        ty: kind,
        descriptor_count: buffers.len() as u32,
    }];
    let info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(1)
        .pool_sizes(&sizes);
    // SAFETY: `vkCreateDescriptorPool` needs a live device and non-zero counts.
    // `storage_set_layout` requires at least one binding.
    let pool = unsafe { gpu.device().create_descriptor_pool(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child, which `pool` is.
    unsafe { gpu.own(Object::DescriptorPool(pool)) };
    crate::gpu::injected(crate::gpu::Call::Descriptor)?;
    let set_layouts = [set_layout];
    let info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&set_layouts);
    // SAFETY: `vkAllocateDescriptorSets` needs a live pool with enough space,
    // exclusive access to it, and live layouts. The pool is new, local and big
    // enough for this one set, and `gpu` keeps the layout live. The pool frees
    // the set.
    let sets = unsafe { gpu.device().allocate_descriptor_sets(&info) }?;
    let infos: Vec<_> = buffers
        .iter()
        .map(|b| {
            vk::DescriptorBufferInfo::default()
                .buffer(b.buffer.handle)
                .offset(b.offset)
                .range(b.range)
        })
        .collect();
    let writes: Vec<_> = (0u32..)
        .zip(&infos)
        .map(|(binding, info)| {
            vk::WriteDescriptorSet::default()
                .dst_set(sets[0])
                .dst_binding(binding)
                .descriptor_type(kind)
                .buffer_info(std::slice::from_ref(info))
        })
        .collect();
    // SAFETY: `vkUpdateDescriptorSets` needs a live set that is not in use,
    // matching bindings, and live, bound buffers with storage usage and valid
    // ranges. The set is new, the precondition gives one binding per buffer,
    // and each range is aligned, inside its buffer and within the range limit.
    unsafe { gpu.device().update_descriptor_sets(&writes, &[]) };
    crate::gpu::injected(crate::gpu::Call::Descriptor)?;
    Ok(sets[0])
}

/// A compute pipeline whose set 0 holds `bindings` storage buffers. Its
/// objects are owned by the `Gpu` that created it, so it can be reused.
#[derive(Clone, Copy)]
pub(crate) struct ComputePipeline {
    pub(crate) set_layout: vk::DescriptorSetLayout,
    pub(crate) layout: vk::PipelineLayout,
    pub(crate) pipeline: vk::Pipeline,
    bindings: u32,
    push: u32,
}

/// Creates a compute pipeline from `code`.
///
/// # Safety
///
/// The caller must ensure that `code` is valid SPIR-V for Vulkan 1.3 that only
/// uses capabilities that `gpu`'s device supports with the features enabled on
/// it, with a compute entry point `main` whose workgroup is within the device's
/// limits. Its resources must be exactly `bindings` storage buffers at set 0,
/// bindings `0..bindings`, at least 1 and at most the device's
/// `maxPerStageDescriptorStorageBuffers`, `maxDescriptorSetStorageBuffers` and
/// `maxPerStageResources` (each always at least 4), and push
/// constants of at most `push` bytes, a multiple of 4 no larger than 128, or
/// none if `push` is 0. If `subgroup` is set, `gpu` enabled
/// `subgroupSizeControl` and `computeFullSubgroups`, the device's
/// `requiredSubgroupSizeStages` include compute, and the size is a power of
/// two between its minimum and maximum subgroup sizes, with a workgroup of at
/// most `maxComputeWorkgroupSubgroups` subgroups of that size whose X
/// dimension is a multiple of it: the pipeline requires full subgroups of
/// that size.
///
/// If this succeeds, every object is live until its batch retires or `gpu` finishes/drops.
pub(crate) unsafe fn compute_pipeline(
    gpu: &mut Gpu,
    code: &[u8],
    bindings: u32,
    push: u32,
    subgroup: Option<u32>,
) -> Result<ComputePipeline, Error> {
    // SAFETY: the same precondition, without descriptor buffers.
    unsafe { compute_pipeline_with(gpu, code, bindings, push, subgroup, false) }
}

/// [`compute_pipeline`], whose set layout and pipeline bind through a
/// descriptor buffer when `descriptor_buffer` is set.
///
/// # Safety
///
/// As for [`compute_pipeline`]. `descriptor_buffer` also needs
/// `descriptorBuffer` enabled on `gpu`'s device.
pub(crate) unsafe fn compute_pipeline_with(
    gpu: &mut Gpu,
    code: &[u8],
    bindings: u32,
    push: u32,
    subgroup: Option<u32>,
    descriptor_buffer: bool,
) -> Result<ComputePipeline, Error> {
    let (set_flags, pipeline_flags) = if descriptor_buffer {
        (
            vk::DescriptorSetLayoutCreateFlags::DESCRIPTOR_BUFFER_EXT,
            vk::PipelineCreateFlags::DESCRIPTOR_BUFFER_EXT,
        )
    } else {
        Default::default()
    };
    let stages = vk::ShaderStageFlags::COMPUTE;
    // SAFETY: the precondition bounds `bindings` and enables the feature the
    // flags need.
    let set_layout = unsafe { storage_set_layout_with(gpu, bindings, stages, set_flags) }?;
    let ranges = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::COMPUTE)
        .size(push)];
    let ranges = if push == 0 { &[][..] } else { &ranges[..] };
    // SAFETY: `gpu` owns the live `set_layout` containing only COMPUTE storage
    // buffers. The precondition bounds its count against both per-stage and
    // aggregate set limits, and bounds the only push range, non-empty if present.
    let layout = unsafe { pipeline_layout(gpu, &[set_layout], ranges) }?;
    // SAFETY: this function's precondition on `code` includes that of `shader`.
    let module = unsafe { shader(gpu, code) }?;
    let mut required = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default()
        .required_subgroup_size(subgroup.unwrap_or(0));
    let mut stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    if subgroup.is_some() {
        stage = stage
            .flags(vk::PipelineShaderStageCreateFlags::REQUIRE_FULL_SUBGROUPS)
            .push_next(&mut required);
    }
    let mut feedback = vk::PipelineCreationFeedback::default();
    let mut feedback_info =
        vk::PipelineCreationFeedbackCreateInfo::default().pipeline_creation_feedback(&mut feedback);
    let infos = [vk::ComputePipelineCreateInfo::default()
        .flags(pipeline_flags)
        .layout(layout)
        .stage(stage)
        .push_next(&mut feedback_info)];
    let cache = gpu.pipeline_cache()?;
    let start = Instant::now();
    // SAFETY: `vkCreateComputePipelines` needs live objects, an existing compute
    // entry point, a layout that matches the shader, and a workgroup within
    // limits. The precondition gives the entry point, workgroup and resources,
    // including the total resource count within `maxPerStageResources`,
    // which match the set and push layouts created above. A required subgroup
    // size needs the feature, stage support and range the precondition gives;
    // full subgroups need `computeFullSubgroups` and an X dimension that is a
    // multiple of that size, also given; `required` outlives the call.
    // When requested, the descriptor-buffer feature and its matching layout
    // flag are present. The live cache is externally synchronized by
    // `gpu: &mut Gpu`. Creation feedback without stage entries is valid on Vulkan 1.3
    // (`VUID-VkComputePipelineCreateInfo-pipelineStageCreationFeedbackCount-06566`).
    let pipeline = single(unsafe { gpu.device().create_compute_pipelines(cache, &infos, None) })?;
    gpu.created_pipeline(feedback, start.elapsed());
    // SAFETY: `Gpu::own` needs a new, unowned child whose parents are owned.
    // `pipeline` is new, and `gpu` owns its layout and module.
    unsafe { gpu.own(Object::Pipeline(pipeline)) };
    Ok(ComputePipeline {
        set_layout,
        layout,
        pipeline,
        bindings,
        push,
    })
}

/// Records one dispatch of `pipeline`, with a new descriptor set for `buffers`.
/// The set's descriptor pool is the only new object.
///
/// # Safety
///
/// The caller must ensure that:
/// - `commands` came from [`Gpu::begin`] on `gpu` and is recording outside
///   rendering;
/// - `pipeline` was returned by [`compute_pipeline`] on `gpu`, is still live
///   and unmodified, with
///   `pipeline.bindings == buffers.len()` and `pipeline.push == push.len() * 4`;
/// - each buffer came from [`Gpu::buffer`] on `gpu`, is still live and
///   unmodified, with storage usage and at
///   most `2^27` bytes, the minimum `maxStorageBufferRange`;
/// - `indirect`, if present, came from [`Gpu::buffer`] on `gpu` with indirect
///   usage and holds one dispatch command within the minimum group limits when
///   it executes; otherwise `groups` is between 1 and 65535;
/// - with these buffers, push constants and groups, the shader only accesses
///   bytes inside the buffers;
/// - every referenced pipeline, buffer and allocation is retained until all
///   submitted commands that reference it have completed;
/// - earlier commands that access the buffers are synchronized with compute
///   shader storage reads and writes, and writes to `indirect` with indirect
///   command reads, unless the commands are never submitted.
///
/// If this succeeds, the pool is live until its batch retires or `gpu` finishes/drops.
pub(crate) unsafe fn record_dispatch(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    pipeline: ComputePipeline,
    buffers: &[Buffer],
    push: &[u32],
    indirect: Option<Buffer>,
    groups: u32,
) -> Result<(), Error> {
    let bound: Vec<Bound> = buffers.iter().copied().map(Bound::whole).collect();
    // SAFETY: this function's preconditions, with whole buffers as ranges
    // and the indirect command at offset 0.
    unsafe {
        record_dispatch_ranges(
            gpu,
            commands,
            pipeline,
            &bound,
            push,
            indirect.map(|b| (b, 0)),
            [groups, 1, 1],
        )
    }
}

/// [`record_dispatch`] with buffer ranges, three group counts and an
/// indirect command at an offset.
///
/// # Safety
///
/// As [`record_dispatch`], with [`storage_set_ranges`]'s conditions on each
/// range; `indirect`'s offset must be a multiple of 4 with 12 bytes after it
/// in the buffer, and without it each of `groups` must be at most 65535.
pub(crate) unsafe fn record_dispatch_ranges(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    pipeline: ComputePipeline,
    buffers: &[Bound],
    push: &[u32],
    indirect: Option<(Buffer, u64)>,
    groups: [u32; 3],
) -> Result<(), Error> {
    debug_assert_eq!(pipeline.bindings as usize, buffers.len());
    debug_assert_eq!(pipeline.push as usize, push.len() * 4);
    // SAFETY: `compute_pipeline` made the layout with `storage_set_layout` and
    // one binding per range, and the precondition bounds the ranges.
    let sets = [unsafe { storage_set_ranges(gpu, pipeline.set_layout, buffers) }?];
    let bytes: Vec<_> = push.iter().flat_map(|w| w.to_ne_bytes()).collect();
    let bind_point = vk::PipelineBindPoint::COMPUTE;
    let device = gpu.device();
    // SAFETY: every command needs a recording command buffer with compute
    // support and exclusive access to its pool, given by the preconditions,
    // `begin` and `&mut Gpu`. Borrowed data outlives each call.
    // 1. `vkCmdBindPipeline` and 2. `vkCmdBindDescriptorSets` need live,
    //    compatible objects. The set and pipeline share `pipeline.layout`.
    // 3. `vkCmdPushConstants` needs a range inside the layout's push range,
    //    which `pipeline.push == bytes.len()` gives. It is skipped when empty.
    // 4. `vkCmdDispatch` and `vkCmdDispatchIndirect` need everything bound,
    //    group counts within limits and in-bounds shader accesses, all given by
    //    the preconditions. The precondition on earlier commands prevents a
    //    data hazard, and `gpu` owns every object while it may be used.
    unsafe {
        device.cmd_bind_pipeline(commands, bind_point, pipeline.pipeline);
        device.cmd_bind_descriptor_sets(commands, bind_point, pipeline.layout, 0, &sets, &[]);
        if !bytes.is_empty() {
            device.cmd_push_constants(
                commands,
                pipeline.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &bytes,
            );
        }
        if let Some((arguments, offset)) = indirect {
            device.cmd_dispatch_indirect(commands, arguments.handle, offset);
        } else {
            device.cmd_dispatch(commands, groups[0], groups[1], groups[2]);
        }
    }
    Ok(())
}

/// Records a dispatch that transforms each word of `words` in place.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on `gpu` and
/// is recording outside rendering. `words` must be a buffer of `gpu` with
/// storage usage and exactly `WORDS * 4` bytes. Earlier commands must have
/// initialized it, and must be synchronized with both compute shader storage
/// reads and writes, unless the commands are never submitted.
unsafe fn record_compute(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    words: Buffer,
) -> Result<(), Error> {
    // SAFETY: `sentinel.comp` was compiled for Vulkan 1.3, passed `spirv-val`,
    // only uses the basic `Shader` capability, and declares `main` with 64
    // invocations, one storage buffer at set 0, binding 0, and no push constants.
    let pipeline = unsafe {
        compute_pipeline(
            gpu,
            include_bytes!("../shaders/sentinel.comp.spv"),
            1,
            0,
            None,
        )
    }?;
    // SAFETY: the preconditions give `commands`, `words` and the earlier
    // commands. `pipeline` came from `gpu`, with one binding and no push
    // constants. `WORDS * 4` bytes is within the range limit, and 256 groups of
    // 64 invocations each use one of the `WORDS` words.
    unsafe {
        record_dispatch(
            gpu,
            commands,
            pipeline,
            &[words],
            &[],
            None,
            WORDS / GROUP_WORDS,
        )
    }
}

/// Creates the pipeline that draws the triangle. If `fetched` is set, its
/// vertices are fetched from binding 0 as pairs of `f32` with a stride of 8.
///
/// # Safety
///
/// The caller must only use the pipeline with dynamic rendering to one
/// single-sampled `FORMAT` color attachment of `EXTENT` by `EXTENT` pixels.
///
/// If this succeeds, the pipeline is live until its batch retires or `gpu` finishes/drops.
pub(crate) unsafe fn triangle_pipeline(
    gpu: &mut Gpu,
    fetched: bool,
) -> Result<vk::Pipeline, Error> {
    // SAFETY: no set layouts or push ranges are passed.
    let layout = unsafe { pipeline_layout(gpu, &[], &[]) }?;
    // SAFETY: both shaders were compiled for Vulkan 1.3, passed `spirv-val` and
    // only use the basic `Shader` capability.
    let (vertex, fragment) = unsafe {
        (
            shader(
                gpu,
                if fetched {
                    include_bytes!("../shaders/schedule.vert.spv")
                } else {
                    include_bytes!("../shaders/triangle.vert.spv")
                },
            )?,
            shader(gpu, include_bytes!("../shaders/triangle.frag.spv"))?,
        )
    };
    let bindings = [vk::VertexInputBindingDescription::default().stride(8)];
    let attributes =
        [vk::VertexInputAttributeDescription::default().format(vk::Format::R32G32_SFLOAT)];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let vertex_input = if fetched {
        vertex_input
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attributes)
    } else {
        vertex_input
    };
    // SAFETY: both shaders were compiled for Vulkan 1.3 and passed
    // `spirv-val`: they define `main`, have no resources, and the vertex
    // shader's inputs are those of `vertex_input`. The only fragment output
    // is a float color at location 0, which matches the `FORMAT` attachment.
    unsafe {
        graphics_pipeline(
            gpu,
            layout,
            Geometry::Vertex(vertex, &vertex_input),
            fragment,
            &[FORMAT],
        )
    }
}

/// The stage before rasterization of a [`graphics_pipeline`].
#[derive(Clone, Copy)]
pub(crate) enum Geometry<'a> {
    /// A vertex shader fed by this vertex input, drawing triangle lists.
    Vertex(
        vk::ShaderModule,
        &'a vk::PipelineVertexInputStateCreateInfo<'a>,
    ),
    /// A mesh shader, with no vertex input or input assembly, requiring
    /// `subgroup_size` and full subgroups when set.
    Mesh {
        module: vk::ShaderModule,
        subgroup_size: Option<u32>,
        full_subgroups: bool,
    },
}

/// A graphics pipeline drawing with `geometry`, then `fragment`, to
/// single-sampled color attachments of `formats`, `EXTENT` by `EXTENT` pixels,
/// without blending, culling or depth.
///
/// # Safety
///
/// The caller must ensure that both modules are live children of `gpu`,
/// valid for the device's enabled features, with entry points `main` of their
/// stage whose interfaces match each other, the vertex input if any and, at
/// location k, an output of the class of `formats[k]` (an integer format
/// needs an integer output); that their resources are exactly those of
/// `layout`, a live layout `gpu` owns; that each format supports color
/// attachments; that there are at most `maxColorAttachments` formats and the
/// interface between the stages fits the device's component limits; and that
/// the pipeline is only used with dynamic rendering to such attachments.
///
/// For [`Geometry::Mesh`], `gpu` must also have enabled `meshShader`, and the
/// mesh module must be within the device's mesh limits. A required subgroup
/// size needs `subgroupSizeControl` enabled, `MESH` in
/// `requiredSubgroupSizeStages`, a power of two in the device's subgroup size
/// range and a workgroup of at most `maxComputeWorkgroupSubgroups` subgroups
/// of it. Full subgroups need `computeFullSubgroups` enabled and a workgroup
/// X size that is a multiple of the required, or else maximum, subgroup size.
/// [`crate::mesh::check`] checks all of these against the profile.
///
/// If this succeeds, the pipeline is live until `gpu` is dropped.
pub(crate) unsafe fn graphics_pipeline(
    gpu: &mut Gpu,
    layout: vk::PipelineLayout,
    geometry: Geometry,
    fragment: vk::ShaderModule,
    formats: &[vk::Format],
) -> Result<vk::Pipeline, Error> {
    let stage = |stage, module| {
        vk::PipelineShaderStageCreateInfo::default()
            .stage(stage)
            .module(module)
            .name(c"main")
    };
    let mut required = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default();
    let first = match geometry {
        Geometry::Vertex(vertex, _) => stage(vk::ShaderStageFlags::VERTEX, vertex),
        Geometry::Mesh {
            module,
            subgroup_size,
            full_subgroups,
        } => {
            let mut first = stage(vk::ShaderStageFlags::MESH_EXT, module);
            if full_subgroups {
                first = first.flags(vk::PipelineShaderStageCreateFlags::REQUIRE_FULL_SUBGROUPS);
            }
            if let Some(size) = subgroup_size {
                required.required_subgroup_size = size;
                first = first.push_next(&mut required);
            }
            first
        }
    };
    let stages = [first, stage(vk::ShaderStageFlags::FRAGMENT, fragment)];
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewports = [vk::Viewport {
        width: EXTENT as f32,
        height: EXTENT as f32,
        max_depth: 1.0,
        ..Default::default()
    }];
    let scissors = [area()];
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewports(&viewports)
        .scissors(&scissors);
    let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let attachments = vec![
        vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        formats.len()
    ];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
    let mut rendering =
        vk::PipelineRenderingCreateInfo::default().color_attachment_formats(formats);
    let mut feedback = vk::PipelineCreationFeedback::default();
    let mut feedback_info =
        vk::PipelineCreationFeedbackCreateInfo::default().pipeline_creation_feedback(&mut feedback);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .viewport_state(&viewport)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .color_blend_state(&blend)
        .layout(layout)
        .push_next(&mut rendering)
        .push_next(&mut feedback_info);
    // Mesh pipelines have no vertex input or input assembly state.
    let infos = [match geometry {
        Geometry::Vertex(_, vertex_input) => info
            .vertex_input_state(vertex_input)
            .input_assembly_state(&assembly),
        Geometry::Mesh { .. } => info,
    }];
    let cache = gpu.pipeline_cache()?;
    let start = Instant::now();
    // SAFETY: `vkCreateGraphicsPipelines` needs live objects, existing entry
    // points with matching interfaces, complete state within limits, and
    // `dynamicRendering`, as there is no render pass. The precondition gives
    // the modules, entry points, interfaces, layout, formats and their limits. The state
    // needs no optional feature, and `Gpu::device` enables dynamic rendering.
    // A mesh stage's feature, subgroup size and full-subgroup requirements are
    // the precondition's. All borrowed state, including `required`, outlives
    // the call. The cache and feedback are as for
    // `compute_pipeline`: this function holds `gpu: &mut Gpu` across the call.
    let pipeline = single(unsafe { gpu.device().create_graphics_pipelines(cache, &infos, None) })?;
    gpu.created_pipeline(feedback, start.elapsed());
    // SAFETY: `Gpu::own` needs a new, unowned child whose parents are owned.
    // `pipeline` is new, and `gpu` owns its layout and modules.
    unsafe { gpu.own(Object::Pipeline(pipeline)) };
    Ok(pipeline)
}

fn area() -> vk::Rect2D {
    vk::Rect2D::default().extent(vk::Extent2D {
        width: EXTENT,
        height: EXTENT,
    })
}

/// Creates a render target of `format`, which must be `FORMAT` or
/// `R32G32B32A32_UINT`, and a view of it.
///
/// # Safety-usable invariant
///
/// The image is a new single-sampled `format` image of `EXTENT` by `EXTENT`
/// pixels, with color-attachment and transfer-source usage, bound memory and
/// the `UNDEFINED` layout. Both handles are live until its batch retires or `gpu` finishes/drops.
pub(crate) fn target(
    gpu: &mut Gpu,
    format: vk::Format,
) -> Result<(vk::Image, vk::ImageView), Error> {
    debug_assert!(matches!(format, FORMAT | vk::Format::R32G32B32A32_UINT));
    let extent = vk::Extent2D {
        width: EXTENT,
        height: EXTENT,
    };
    // SAFETY: Vulkan requires both formats to support color attachments and
    // transfer sources with optimal tiling, and 64x64 is within every
    // device's image and framebuffer limits.
    unsafe {
        image(
            gpu,
            format,
            extent,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
            vk::ImageAspectFlags::COLOR,
        )
    }
}

/// Creates a 2D image of `format`, `extent` and `usage`, and a view of its
/// `aspect`.
///
/// # Safety
///
/// The caller must ensure that `format` supports `usage` with optimal tiling
/// on `gpu`'s device, that `aspect` is the format's whole aspect, and that
/// `extent` is nonzero and within `maxImageDimension2D`.
///
/// # Safety-usable invariant
///
/// The image is a new single-sampled image with one mip level and layer,
/// bound memory and the `UNDEFINED` layout. Both handles remain live until
/// their owner retires the recording batch or destroys the device.
pub(crate) unsafe fn image(
    gpu: &mut Gpu,
    format: vk::Format,
    extent: vk::Extent2D,
    usage: vk::ImageUsageFlags,
    aspect: vk::ImageAspectFlags,
) -> Result<(vk::Image, vk::ImageView), Error> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent.into())
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage);
    // SAFETY: `vkCreateImage` needs a live device and a supported format, usage
    // and size, which the precondition gives. The defaults are exclusive
    // sharing and the `UNDEFINED` layout.
    let image = unsafe { gpu.device().create_image(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child, which `image` is.
    unsafe { gpu.own(Object::Image(image)) };
    // SAFETY: `vkGetImageMemoryRequirements` needs a live image of this device.
    let needs = unsafe { gpu.device().get_image_memory_requirements(image) };
    // SAFETY: `needs` came from an image of this device.
    let memory = unsafe { gpu.allocate(needs, Memory::DEVICE_LOCAL) }?;
    // SAFETY: `vkBindImageMemory` needs an unbound image and memory of an
    // allowed type, with enough space at an aligned offset. Both handles are
    // new, `allocate` guarantees the type and size, and 0 is aligned.
    unsafe { gpu.device().bind_image_memory(image, memory, 0) }?;

    let info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(range(aspect));
    // SAFETY: `vkCreateImageView` needs a live, bound image with a compatible
    // usage, type, format and range. All of them match the image created
    // above, and the precondition makes `aspect` the format's aspect.
    let view = unsafe { gpu.device().create_image_view(&info, None) }?;
    // SAFETY: `Gpu::own` needs a new, unowned child whose parents are owned.
    // `view` is new, and `gpu` owns its image.
    unsafe { gpu.own(Object::View(view)) };
    Ok((image, view))
}

/// A layout transition of `image`'s only color subresource, with no queue
/// family transfer.
pub(crate) fn image_barrier(
    image: vk::Image,
    (src_stage, src_access): Access,
    (dst_stage, dst_access): Access,
    (old, new): (vk::ImageLayout, vk::ImageLayout),
) -> vk::ImageMemoryBarrier2<'static> {
    vk::ImageMemoryBarrier2::default()
        .src_stage_mask(src_stage)
        .src_access_mask(src_access)
        .dst_stage_mask(dst_stage)
        .dst_access_mask(dst_access)
        .old_layout(old)
        .new_layout(new)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(color_range())
}

/// A tightly packed copy of every pixel of a color image of `extent`.
pub(crate) fn copy_region(extent: vk::Extent2D) -> vk::BufferImageCopy {
    vk::BufferImageCopy::default()
        .image_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .layer_count(1),
        )
        .image_extent(extent.into())
}

pub(crate) fn color_range() -> vk::ImageSubresourceRange {
    range(vk::ImageAspectFlags::COLOR)
}

/// The only mip level and layer of an image's `aspect`.
pub(crate) fn range(aspect: vk::ImageAspectFlags) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(aspect)
        .level_count(1)
        .layer_count(1)
}

/// Records the triangle and a copy of its pixels to `readback`.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on `gpu` and
/// is recording outside rendering. `readback` must be a live, unmodified buffer
/// of `gpu` with `TRANSFER_DST` usage and at least `EXTENT * EXTENT * 4` bytes.
/// Earlier accesses to its output range must be ordered before this transfer
/// write; concurrent access to that range is forbidden. All referenced handles
/// and allocations remain live through completion of their submitted commands.
unsafe fn record_triangle(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    readback: Buffer,
) -> Result<(), Error> {
    // SAFETY: the pipeline is only used by `record_draw`, which renders to the
    // attachment it requires.
    let pipeline = unsafe { triangle_pipeline(gpu, false) }?;
    // SAFETY: exactly the same preconditions with no fetched vertices or args,
    // and a pipeline from `triangle_pipeline` on `gpu` without fetched vertices.
    unsafe { record_draw(gpu, commands, pipeline, readback, 0, None, None) }
}

/// What the mesh check's pipeline needs. Every output is counted as a whole
/// location, 4 components of 4 bytes, which is the most it can occupy.
///
/// Decision: require a subgroup size of 32, or the device's maximum if lower,
/// with full subgroups, because 32 invocations then form whole subgroups and
/// the guest path will require a fixed host subgroup size the same way.
fn mesh_requirements(profile: &Profile) -> mesh::Requirements {
    let max = profile.details.as_ref().map_or(0, |d| d.max_subgroup_size);
    mesh::Requirements {
        // These match `mesh.mesh`, as a unit test checks.
        local_size: [MESH_INVOCATIONS, 1, 1],
        output_vertices: 6,
        output_primitives: 2,
        // `Position`, then `CullPrimitiveEXT`.
        output_components: 8,
        vertex_output_bytes: 16,
        primitive_output_bytes: 16,
        // `vec2 positions[6]` and `uvec2 counts`.
        shared_memory_bytes: 56,
        // `mesh.mesh` declares no initializers.
        zero_initialize_workgroup_memory: false,
        subgroup_size: Some(MESH_INVOCATIONS.min(max)),
        full_subgroups: true,
        subgroup_operations: (vk::SubgroupFeatureFlags::BASIC | vk::SubgroupFeatureFlags::BALLOT)
            .as_raw(),
        maximal_reconvergence: true,
    }
}

/// Must match `local_size_x` in `mesh.mesh`.
const MESH_INVOCATIONS: u32 = 32;

/// Records one mesh workgroup drawing to a new target, and a copy of its
/// pixels to `readback`.
///
/// # Safety
///
/// As for [`record_triangle`]. `gpu` must also have enabled `meshShader`,
/// `subgroupSizeControl`, `computeFullSubgroups` and maximal reconvergence,
/// and [`mesh::check`] must have accepted `required`, from
/// [`mesh_requirements`], for its device.
unsafe fn record_mesh(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    readback: Buffer,
    required: mesh::Requirements,
) -> Result<(), Error> {
    // SAFETY: no set layouts or push ranges are passed.
    let layout = unsafe { pipeline_layout(gpu, &[], &[]) }?;
    // SAFETY: both shaders were compiled for Vulkan 1.3 and passed `spirv-val`.
    // The mesh shader needs `MeshShadingEXT`, `GroupNonUniformBallot` in the
    // mesh stage and maximal reconvergence, which the precondition enables
    // and the accepted requirements show the device supports.
    let (module, fragment) = unsafe {
        (
            shader(gpu, include_bytes!("../shaders/mesh.mesh.spv"))?,
            shader(gpu, include_bytes!("../shaders/triangle.frag.spv"))?,
        )
    };
    let geometry = Geometry::Mesh {
        module,
        subgroup_size: required.subgroup_size,
        full_subgroups: required.full_subgroups,
    };
    // SAFETY: both modules define `main` and have no resources. The mesh
    // shader writes only `Position` and the fragment shader reads nothing.
    // Its only output is a float color at location 0, matching the `FORMAT`
    // attachment. `mesh::check` accepted `required`, which states the mesh
    // shader's workgroup, outputs, shared memory, subgroup size and full
    // subgroups, and the precondition enables the features they need.
    let pipeline = unsafe { graphics_pipeline(gpu, layout, geometry, fragment, &[FORMAT]) }?;
    let functions = ash::ext::mesh_shader::Device::new(&gpu.context().instance, gpu.device());
    let (image, view) = target(gpu, FORMAT)?;
    let clear = vk::ClearValue {
        color: vk::ClearColorValue {
            float32: [0.0, 0.0, 0.0, 1.0],
        },
    };
    // SAFETY: the preconditions give `commands` and `readback`. The pipeline
    // was made with `Geometry::Mesh` for one `FORMAT` attachment and no
    // descriptors, the target is new, and `functions` belong to `gpu`'s
    // device, which enabled `VK_EXT_mesh_shader`.
    unsafe {
        record_rendering(
            gpu,
            commands,
            Rendering {
                pipeline,
                sets: None,
                targets: &[(image, view, FORMAT)],
                clear,
                mesh: Some(&functions),
            },
            (readback, 0),
            None,
            None,
        )
    }
}

/// # Safety
/// As for record_triangle; output_offset addresses 64*64*4 valid output bytes.
/// `pipeline` came from [`triangle_pipeline`] on `gpu`, with `fetched` set
/// exactly when `vertices` is present.
/// Optional vertices are a bound VERTEX_BUFFER with six initialized f32 values
/// at offset; optional arguments are a validated INDIRECT_BUFFER containing one
/// draw with at most three vertices, one instance, and in-range first vertex.
/// All producer writes must be made visible to their consuming stages. These
/// handles and their metadata are unmodified and live through completion.
/// Sharing a buffer with earlier operations is allowed only with ordered,
/// nonconflicting accesses, including the output copy range.
pub(crate) unsafe fn record_draw(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    pipeline: vk::Pipeline,
    readback: Buffer,
    output_offset: u64,
    vertices: Option<(Buffer, u64)>,
    arguments: Option<Buffer>,
) -> Result<(), Error> {
    let (image, view) = target(gpu, FORMAT)?;
    let clear = vk::ClearValue {
        color: vk::ClearColorValue {
            float32: [0.0, 0.0, 0.0, 1.0],
        },
    };
    // SAFETY: the preconditions are this function's, with a pipeline from
    // `triangle_pipeline`, which made it with `graphics_pipeline` for one
    // `FORMAT` attachment and no descriptors, and a new `FORMAT` target of 4
    // bytes a pixel.
    unsafe {
        record_rendering(
            gpu,
            commands,
            Rendering {
                pipeline,
                sets: None,
                targets: &[(image, view, FORMAT)],
                clear,
                mesh: None,
            },
            (readback, output_offset),
            vertices,
            arguments,
        )
    }
}

/// What [`record_rendering`] draws: `pipeline`, with `sets` bound when
/// present, to `targets`, cleared to `clear`.
pub(crate) struct Rendering<'a> {
    pub pipeline: vk::Pipeline,
    pub sets: Option<(vk::PipelineLayout, &'a [vk::DescriptorSet])>,
    pub targets: &'a [(vk::Image, vk::ImageView, vk::Format)],
    pub clear: vk::ClearValue,
    /// Present for a mesh pipeline, which is drawn with one workgroup.
    pub mesh: Option<&'a ash::ext::mesh_shader::Device>,
}

/// Records a draw of three vertices, or with `mesh` one mesh workgroup, with
/// `rendering`, and copies of its
/// targets' pixels to `readback` from its offset: target k's tightly packed
/// after the k targets before it.
///
/// # Safety
///
/// The caller must ensure that:
/// - `commands` came from [`Gpu::begin`] on `gpu` and is recording outside
///   rendering;
/// - each target came from [`target`] on `gpu` and is unused, and
///   `pipeline` from [`graphics_pipeline`] on `gpu` with one format per
///   target, each target's own;
/// - `sets`, if present, is `pipeline`'s layout and live sets for each of
///   its set layouts, whose buffers the draw only accesses inside, with
///   earlier writes to them made visible to vertex and fragment shaders;
///   without `sets` the pipeline has no descriptors;
/// - `readback` is an unused buffer of `gpu` with `TRANSFER_DST` usage and
///   room from its offset for every target's pixels;
/// - `vertices`, present exactly when the pipeline fetches vertices, is a
///   bound `VERTEX_BUFFER` with six initialized f32 values at its offset, and
///   `arguments`, if present, a validated `INDIRECT_BUFFER` with one draw of
///   at most three vertices, one instance, and an in-range first vertex,
///   their producers' writes made visible to their consuming stages;
/// - `mesh`, if present, holds the functions of `gpu`'s device, `pipeline`
///   was made with [`Geometry::Mesh`], and `vertices` and `arguments` are
///   absent.
pub(crate) unsafe fn record_rendering(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    rendering: Rendering,
    (readback, output_offset): (Buffer, u64),
    vertices: Option<(Buffer, u64)>,
    arguments: Option<Buffer>,
) -> Result<(), Error> {
    use vk::ImageLayout as Layout;

    let Rendering {
        pipeline,
        sets,
        targets,
        clear,
        mesh,
    } = rendering;
    let to_color: Vec<_> = targets
        .iter()
        .map(|&(image, ..)| {
            image_barrier(
                image,
                (Stage::NONE, AccessFlags::NONE),
                COLOR_WRITE,
                (Layout::UNDEFINED, Layout::COLOR_ATTACHMENT_OPTIMAL),
            )
        })
        .collect();
    let to_copy: Vec<_> = targets
        .iter()
        .map(|&(image, ..)| {
            image_barrier(
                image,
                COLOR_WRITE,
                COPY_READ,
                (
                    Layout::COLOR_ATTACHMENT_OPTIMAL,
                    Layout::TRANSFER_SRC_OPTIMAL,
                ),
            )
        })
        .collect();
    let to_color = vk::DependencyInfo::default().image_memory_barriers(&to_color);
    let to_copy = vk::DependencyInfo::default().image_memory_barriers(&to_copy);
    let attachments: Vec<_> = targets
        .iter()
        .map(|&(_, view, _)| {
            vk::RenderingAttachmentInfo::default()
                .image_view(view)
                .image_layout(Layout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(clear)
        })
        .collect();
    let rendering = vk::RenderingInfo::default()
        .render_area(area())
        .layer_count(1)
        .color_attachments(&attachments);
    let extent = vk::Extent2D {
        width: EXTENT,
        height: EXTENT,
    };
    let mut offset = output_offset;
    let regions: Vec<_> = targets
        .iter()
        .map(|&(.., format)| {
            let region = [copy_region(extent).buffer_offset(offset)];
            let bytes = if format == FORMAT { 4 } else { 16 };
            offset += u64::from(EXTENT * EXTENT) * bytes;
            region
        })
        .collect();

    let device = gpu.device();
    // SAFETY: every command needs a recording command buffer whose queue family
    // supports it, given by the preconditions and `begin`, and exclusive access
    // to the command pool, given by `&mut Gpu`. Borrowed data outlives its call.
    // 1. The first barrier needs `synchronization2` and the images' current
    //    layout. `Gpu::device` gives the feature, and `target` says the layout
    //    is `UNDEFINED`.
    // 2. Rendering needs `dynamicRendering` and attachments that match their
    //    layout, usage and area. These come from `Gpu::device`, the first
    //    barrier and `target`.
    // 3. The draw needs a matching pipeline with all its state set. By the
    //    precondition, `pipeline` came from `graphics_pipeline` with these
    //    targets' formats and one sample: all its state is static, its sets
    //    are bound when it has any, and it fetches vertices exactly when a
    //    vertex buffer is bound above. Rendering then ends in the same buffer.
    // 4. The second barrier is recorded outside rendering, starts from the
    //    layout set by the first, and makes the color writes visible to copies.
    // 5. The copies need matching layouts, usage and ranges. The second barrier
    //    and `target` cover the images. `readback` has room for the tightly
    //    packed pixels of every target, at distinct offsets, and nothing else
    //    uses it.
    unsafe {
        device.cmd_pipeline_barrier2(commands, &to_color);
        device.cmd_begin_rendering(commands, &rendering);
        device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
        if let Some((layout, sets)) = sets {
            device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                layout,
                0,
                sets,
                &[],
            );
        }
        if let Some((buffer, offset)) = vertices {
            device.cmd_bind_vertex_buffers(commands, 0, &[buffer.handle], &[offset]);
        }
        if let Some(mesh) = mesh {
            // One workgroup is within every group-count limit.
            mesh.cmd_draw_mesh_tasks(commands, 1, 1, 1);
        } else if let Some(buffer) = arguments {
            device.cmd_draw_indirect(commands, buffer.handle, 0, 1, 16);
        } else {
            device.cmd_draw(commands, 3, 1, 0, 0);
        }
        device.cmd_end_rendering(commands);
        device.cmd_pipeline_barrier2(commands, &to_copy);
        for (&(image, ..), region) in targets.iter().zip(&regions) {
            device.cmd_copy_image_to_buffer(
                commands,
                image,
                Layout::TRANSFER_SRC_OPTIMAL,
                readback.handle,
                region,
            );
        }
    }
    Ok(())
}

/// Records upload -> local -> readback, with a dispatch on the local buffer if
/// `compute` is set. `probe` leaves its one hazard unprotected.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on `gpu` and
/// is recording outside rendering. `readback` must be an unused buffer of `gpu`
/// with `TRANSFER_DST` usage and exactly `WORDS * 4` bytes. Nothing may have
/// been submitted on `gpu`, and the commands must never be submitted if
/// `probe` is set.
unsafe fn record_words(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    readback: Buffer,
    compute: bool,
    probe: Option<Probe>,
) -> Result<(), Error> {
    let input: Vec<u8> = input_words().flat_map(u32::to_le_bytes).collect();
    // SAFETY: `input` has `WORDS * 4` bytes, which is not zero, and both usages
    // are non-empty sets of transfer and storage flags.
    let (upload, local) = unsafe {
        (
            gpu.buffer(input.len(), Usage::TRANSFER_SRC, Memory::HOST_VISIBLE)?,
            gpu.buffer(
                input.len(),
                Usage::TRANSFER_SRC | Usage::TRANSFER_DST | Usage::STORAGE_BUFFER,
                Memory::DEVICE_LOCAL,
            )?,
        )
    };
    // SAFETY: `upload` is a new, unmapped, host-visible buffer of `gpu` with
    // `input.len()` bytes, and nothing has been submitted.
    unsafe { gpu.upload(upload, &input) }?;

    let region = [vk::BufferCopy::default().size(input.len() as u64)];
    // SAFETY: `vkCmdCopyBuffer` needs a recording command buffer that supports
    // transfers, exclusive access to its pool, live and bound buffers with
    // matching usage, and non-empty ranges inside both. The preconditions,
    // `begin` and `&mut Gpu` give the first two. `buffer` gives the rest, as
    // these are two separate buffers of `input.len()` bytes.
    unsafe {
        gpu.device()
            .cmd_copy_buffer(commands, upload.handle, local.handle, &region)
    };
    // The shader updates each word in place, so it reads and writes storage.
    let shader = (
        Stage::COMPUTE_SHADER,
        AccessFlags::SHADER_STORAGE_READ | AccessFlags::SHADER_STORAGE_WRITE,
    );
    let next = match probe {
        None if compute => Some(shader),
        None | Some(Probe::CopyToShader) => Some(COPY_READ),
        Some(Probe::CopyToCopy) => None,
        // Also cover the final copy, so only its hazard with the shader is left.
        Some(Probe::ShaderToCopy) => Some((shader.0 | COPY_READ.0, shader.1 | COPY_READ.1)),
    };
    if let Some(next) = next {
        // SAFETY: `Gpu::barrier` needs a recording command buffer and valid
        // stage and access pairs. The preconditions give the first, and copy
        // and compute stages with these accesses are always available.
        unsafe { gpu.barrier(commands, COPY_WRITE, next) };
    }
    if compute {
        // SAFETY: `local` is a storage buffer of `gpu` with `WORDS * 4` bytes.
        // The copy initialized it. Without a probe, the barrier synchronizes
        // that copy with the shader's storage reads and writes. With one, the
        // commands are never submitted, by the precondition.
        unsafe { record_compute(gpu, commands, local) }?;
        if probe != Some(Probe::ShaderToCopy) {
            // SAFETY: as for the first barrier.
            unsafe { gpu.barrier(commands, SHADER_WRITE, COPY_READ) };
        }
    }
    // SAFETY: as for the first copy. `readback` is a separate buffer with the
    // right usage and size, by the preconditions. The last barrier made `local`
    // visible to this copy, except in a recording that is never submitted.
    unsafe {
        gpu.device()
            .cmd_copy_buffer(commands, local.handle, readback.handle, &region)
    };
    Ok(())
}

/// Runs `check` and returns the `size` bytes it read back.
///
/// # Safety
///
/// The caller must ensure that the arguments meet the requirements of
/// [`Gpu::new`] and that `size` is the length of `check.expected()`. `mesh`
/// must be present exactly for [`Check::Mesh`], and [`mesh::check`] must have
/// accepted it for this device.
unsafe fn run(
    context: Context,
    physical: vk::PhysicalDevice,
    family: u32,
    check: Check,
    size: usize,
    probe: Option<Probe>,
    mesh: Option<mesh::Requirements>,
) -> Result<Vec<u8>, Error> {
    debug_assert_eq!(mesh.is_some(), check == Check::Mesh);
    let messages = context.messages();
    // Mesh features are enabled only for the mesh check, whose gate found
    // them supported, so other checks run on devices without them.
    let (extensions, features): (&[&std::ffi::CStr], _) = match mesh {
        Some(required) => (
            &[
                ash::ext::mesh_shader::NAME,
                ash::khr::shader_maximal_reconvergence::NAME,
            ],
            Features {
                mesh_shader: true,
                subgroup_size_control: required.subgroup_size.is_some(),
                compute_full_subgroups: required.full_subgroups,
                maximal_reconvergence: required.maximal_reconvergence,
                zero_initialize_workgroup_memory: required.zero_initialize_workgroup_memory,
                ..Features::default()
            },
        ),
        None => (&[], Features::default()),
    };
    // SAFETY: this function's preconditions include those of `Gpu::new`. With
    // `mesh`, the accepted requirements show that the device has
    // `VK_EXT_mesh_shader` and every feature requested, and maximal
    // reconvergence, whose extension is listed. Neither extension needs an
    // instance extension beyond Vulkan 1.3.
    let mut gpu = unsafe { Gpu::new(context, physical, family, extensions, features) }?;
    // SAFETY: expected output is never empty, so `size` is not zero, and the
    // usage is one transfer flag.
    let readback = unsafe { gpu.buffer(size, Usage::TRANSFER_DST, Memory::HOST_VISIBLE) }?;
    let commands = gpu.begin()?;
    let compute = check == Check::Compute;
    // SAFETY: `commands` is recording outside rendering, by `begin`. `readback`
    // is new, with the required usage. By the precondition, its size is
    // `EXTENT * EXTENT * 4` for the triangle and mesh and `WORDS * 4`
    // otherwise. Nothing has been submitted, and nothing will be if `probe` is
    // set. `mesh` was accepted, and `gpu` enabled what it needs above.
    unsafe {
        match (check, mesh) {
            (_, Some(required)) => record_mesh(&mut gpu, commands, readback, required)?,
            (Check::Triangle, None) => record_triangle(&mut gpu, commands, readback)?,
            _ => record_words(&mut gpu, commands, readback, compute, probe)?,
        }
    }
    // SAFETY: `commands` is still recording, outside rendering. Copy and host
    // stages with these accesses are always available.
    unsafe { gpu.barrier(commands, COPY_WRITE, HOST_READ) };
    // SAFETY: `vkEndCommandBuffer` needs a recording command buffer outside
    // rendering and queries, and exclusive access to its pool. The first is as
    // above, no queries are used, and `gpu` is a local that is not shared.
    unsafe { gpu.device().end_command_buffer(commands) }?;
    // Never submit a recording with a known hazard or a validation message.
    if probe.is_some() || !messages.is_empty() {
        return Err(Error::Validation);
    }
    // SAFETY: recording ended without errors, so `commands` is executable. It
    // came from `gpu` and has not been submitted. The recording functions add
    // every barrier when `probe` is `None`, as it is here, and submission makes the
    // earlier host write visible. `gpu` owns every object used, and this is its
    // first submission.
    unsafe { gpu.submit(commands, &[], &[]) }?;
    // SAFETY: `readback` is an unmapped, host-visible buffer of `gpu`. The
    // completed copy wrote all `size` bytes, the last barrier made them
    // available to the host, and nothing is pending.
    unsafe { gpu.download(readback) }
}

/// Fails unless the device at `index` and the device count match `expected`.
/// Checking each index once compares the whole list in linear time.
pub(crate) fn same_device(
    expected: &[Profile],
    index: usize,
    count: usize,
    profile: &Profile,
) -> Result<(), Error> {
    if count == expected.len() && expected.get(index) == Some(profile) {
        Ok(())
    } else {
        Err(Error::DevicesChanged)
    }
}

fn check_device(
    expected: &[Profile],
    index: usize,
    check: Check,
    probe: Option<Probe>,
) -> Result<CheckResult, Error> {
    let context = Context::new(true, false)?;
    let devices = context.devices()?;
    let &physical = devices.get(index).ok_or(Error::DevicesChanged)?;
    let messages = context.messages();
    // SAFETY: `physical` was enumerated from `context`, by the safety-usable
    // invariant of `devices`.
    let profile = unsafe { context.profile(physical) };
    same_device(expected, index, devices.len(), &profile)?;
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) };
    let result = match family {
        Some(family) if profile.is_supported() => {
            let expected = check.expected();
            // The mesh gate runs before any object is created.
            let mesh = match check {
                Check::Mesh => {
                    let required = mesh_requirements(&profile);
                    mesh::check(&profile, &required)
                        .map(|()| Some(required))
                        .map_err(Error::UnsupportedMesh)
                }
                _ => Ok(None),
            };
            mesh.and_then(|mesh| {
                // SAFETY: `physical` was enumerated from `context`. A supported
                // profile means Vulkan 1.3 with `synchronization2` and
                // `dynamicRendering`, and `family` came from this device's
                // graphics and compute families. The size is
                // `expected.len()`, and `mesh` is present, and accepted, only
                // for the mesh check.
                unsafe {
                    run(
                        context,
                        physical,
                        family,
                        check,
                        expected.len(),
                        probe,
                        mesh,
                    )
                }
            })
            .map(|output| output == expected)
        }
        _ => Err(Error::UnsupportedDevice),
    };
    Ok(CheckResult {
        name: probe.map_or(check.name(), Probe::name),
        profile,
        result,
        // Read last, so that messages from teardown are included.
        messages: messages.take(),
    })
}

/// Runs `check` on every expected device, each with its own instance. Results
/// completed before an error stay in `results`.
fn check_all(
    expected: &[Profile],
    check: Check,
    probe: Option<Probe>,
    results: &mut Vec<CheckResult>,
) -> Result<(), Error> {
    for index in 0..expected.len() {
        results.push(check_device(expected, index, check, probe)?);
    }
    Ok(())
}

/// Proves on every supported device that validation reports each known hazard.
/// External settings can turn validation off, which would look like a clean run.
pub(crate) fn prove_validation(
    expected: &[Profile],
    results: &mut Vec<CheckResult>,
) -> Result<(), Error> {
    for probe in Probe::ALL {
        let mut probes = Vec::new();
        let setup = check_all(expected, probe.check(), Some(probe), &mut probes);
        // Verify completed probes first, so a setup error can't hide a failure.
        probe.verify_all(probes, results).and(setup)?;
    }
    Ok(())
}

fn run_checks(results: &mut Vec<CheckResult>) -> Result<(), Error> {
    let expected = profiles(true)?;
    prove_validation(&expected, results)?;
    Check::ALL
        .into_iter()
        .try_for_each(|check| check_all(&expected, check, None, results))
}

/// Every completed result, plus the error that stopped the run early, if any.
#[derive(Debug)]
pub struct CheckRun {
    pub results: Vec<CheckResult>,
    pub error: Option<Error>,
}

impl CheckRun {
    /// `Some(false)` if any tested device failed, even if the run stopped
    /// early. `None` if it is untested: it stopped early without a failure, or
    /// no device was tested (see [`CheckResult::tested`]). `Some(true)` only if
    /// every tested check passed.
    pub fn passed(&self) -> Option<bool> {
        let mut supported = self
            .results
            .iter()
            .filter(|result| result.tested())
            .peekable();
        let untested = self.error.is_some() || supported.peek().is_none();
        if supported.any(|result| !result.passed()) {
            Some(false)
        } else if untested {
            None
        } else {
            Some(true)
        }
    }
}

/// Proves that validation works, then runs every check on every device. Each
/// run gets its own instance, so its messages are separate and include teardown.
pub fn check_devices() -> CheckRun {
    let mut results = Vec::new();
    let error = run_checks(&mut results).err();
    CheckRun { results, error }
}

/// Creates every authored pipeline on the device at `index` through a cache
/// loaded from `path`, then saves the cache back to `path`. Validation messages,
/// including teardown's, are added to `messages`.
///
/// # Safety
///
/// `path` must satisfy [`Gpu::load_pipeline_cache`]'s provenance and local
/// file trust requirements.
unsafe fn cache_pass(
    expected: &[Profile],
    index: usize,
    path: &Path,
    messages: &mut Vec<String>,
) -> Result<(Load, PipelineStats, usize), Error> {
    let context = Context::new(true, false)?;
    let devices = context.devices()?;
    let &physical = devices.get(index).ok_or(Error::DevicesChanged)?;
    let log = context.messages();
    // SAFETY: `physical` was enumerated from `context`, by the safety-usable
    // invariant of `devices`.
    let profile = unsafe { context.profile(physical) };
    same_device(expected, index, devices.len(), &profile)?;
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) }
        .filter(|_| profile.is_supported())
        .ok_or(Error::UnsupportedDevice)?;
    let result = (|| {
        // SAFETY: `physical` came from `context`, and a supported profile means
        // Vulkan 1.3 with every feature `Gpu::new` always enables; `family` is
        // one of its graphics and compute families.
        let mut gpu = unsafe { Gpu::new(context, physical, family, &[], Features::default()) }?;
        // SAFETY: the caller guarantees the cache file's provenance and
        // protection from untrusted writers.
        let load = unsafe { gpu.load_pipeline_cache(path) }?;
        let compute: [(&[u8], u32, u32); 4] = [
            (include_bytes!("../shaders/sentinel.comp.spv"), 1, 0),
            (include_bytes!("../shaders/schedule.comp.spv"), 1, 16),
            (include_bytes!("../shaders/guard.comp.spv"), 2, 12),
            (include_bytes!("../shaders/residency.comp.spv"), 4, 24),
        ];
        for (code, bindings, push) in compute {
            // SAFETY: the authored compute shaders were built for Vulkan 1.3,
            // passed `spirv-val`, use only the `Shader` capability and declare
            // `main` with 64 or 1 invocations. Their storage buffers and push
            // bytes are those listed, as `record_compute` and the scheduler's
            // driver also rely on.
            unsafe { compute_pipeline(&mut gpu, code, bindings, push, None) }?;
        }
        for fetched in [false, true] {
            // SAFETY: the pipelines are never used.
            unsafe { triangle_pipeline(&mut gpu, fetched) }?;
        }
        let saved = gpu.save_pipeline_cache(path)?;
        Ok((load, gpu.pipeline_stats(), saved))
    })();
    // Read last, so that messages from teardown are included.
    messages.extend(log.take());
    result
}

/// Measures pipeline creation on the device at `index`, first through a cache
/// loaded from `path` (normally missing, so cold), which is then saved, then
/// on a new device through the saved cache (warm). Both passes create the same
/// six authored pipelines with validation on, so the times include the layer.
///
/// # Safety
///
/// Any file loaded from `path` whose checks pass must contain the exact
/// opaque payload produced by an earlier call to `vkGetPipelineCacheData`.
/// Use a local cache path protected from untrusted writers throughout both
/// passes. File compatibility checks do not prove driver provenance.
///
/// ```compile_fail
/// nw_vulkan::measure_pipeline_cache(0, std::path::Path::new("cache.bin"));
/// ```
pub unsafe fn measure_pipeline_cache(index: usize, path: &Path) -> Result<CacheMeasurement, Error> {
    let expected = profiles(true)?;
    prove_validation(&expected, &mut Vec::new())?;
    let mut messages = Vec::new();
    // SAFETY: the caller guarantees the existing file's provenance and
    // protection from untrusted writers.
    let (cold_load, cold, saved_bytes) =
        unsafe { cache_pass(&expected, index, path, &mut messages) }?;
    // SAFETY: the first pass saved this cache directly from Vulkan. The
    // caller guarantees the file remains protected for the second pass.
    let (warm_load, warm, _) = unsafe { cache_pass(&expected, index, path, &mut messages) }?;
    Ok(CacheMeasurement {
        cold_load,
        cold,
        saved_bytes,
        warm_load,
        warm,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{Call, FAULT, Fault, LEAKED};

    #[test]
    fn expected_outputs_match_hand_calculated_values() {
        let compute = Check::Compute.expected();
        assert_eq!(compute.len(), WORDS as usize * 4);
        // Word 0: 0 ^ 0xa5a5a5a5. Word 1: (0x9e3779b1 * 3 + 1) ^ 0xa5a5a5a5,
        // where the sum wraps to 0xdaa66d14.
        assert_eq!(compute[..4], 0xa5a5_a5a5_u32.to_le_bytes());
        assert_eq!(compute[4..8], 0x7f03_c8b1_u32.to_le_bytes());

        let triangle = Check::Triangle.expected();
        assert_eq!(triangle.len(), (EXTENT * EXTENT * 4) as usize);
        let covered = triangle.chunks(4).filter(|pixel| pixel[0] == 0xff);
        // Rows 0 to 31 cover 63, 61, ..., 1 pixels, which is 32 squared.
        assert_eq!(covered.count(), 1024);
    }

    /// The committed mesh module has the shape the check and issue #88 need:
    /// workgroup memory, one barrier before the one `OpSetMeshOutputsEXT`,
    /// culling, maximal reconvergence, and the output counts of
    /// [`mesh_requirements`].
    #[test]
    fn mesh_module_matches_its_requirements() {
        const EXECUTION_MODE: u32 = 16;
        const VARIABLE: u32 = 59;
        const MEMBER_DECORATE: u32 = 72;
        const CONTROL_BARRIER: u32 = 224;
        const SET_MESH_OUTPUTS: u32 = 5295;
        const OUTPUT_VERTICES: u32 = 26;
        const OUTPUT_PRIMITIVES: u32 = 5270;
        const MAXIMALLY_RECONVERGES: u32 = 6023;
        const WORKGROUP: u32 = 4;
        const BUILT_IN: u32 = 11;
        const CULL_PRIMITIVE: u32 = 5299;

        let words =
            ash::util::read_spv(&mut Cursor::new(include_bytes!("../shaders/mesh.mesh.spv")))
                .unwrap();
        let mut instructions = Vec::new();
        let mut at = 5;
        while at < words.len() {
            let count = (words[at] >> 16) as usize;
            assert!(count > 0);
            instructions.push((words[at] & 0xffff, &words[at + 1..at + count]));
            at += count;
        }
        let position = |opcode| instructions.iter().position(|&(op, _)| op == opcode);
        let count = |opcode| instructions.iter().filter(|&&(op, _)| op == opcode).count();
        let mode = |mode| {
            instructions
                .iter()
                .find(|&&(op, operands)| op == EXECUTION_MODE && operands[1] == mode)
                .map(|&(_, operands)| operands[2..].to_vec())
        };
        let required = mesh_requirements(&crate::tests::profile(None));
        assert_eq!(count(SET_MESH_OUTPUTS), 1);
        assert_eq!(count(CONTROL_BARRIER), 1);
        assert!(position(CONTROL_BARRIER) < position(SET_MESH_OUTPUTS));
        let shared = instructions
            .iter()
            .filter(|&&(op, operands)| op == VARIABLE && operands[2] == WORKGROUP);
        assert_eq!(shared.count(), 2);
        assert!(instructions.iter().any(|&(op, operands)| {
            op == MEMBER_DECORATE && operands[2..] == [BUILT_IN, CULL_PRIMITIVE]
        }));
        assert_eq!(mode(OUTPUT_VERTICES), Some(vec![required.output_vertices]));
        assert_eq!(
            mode(OUTPUT_PRIMITIVES),
            Some(vec![required.output_primitives])
        );
        assert_eq!(mode(MAXIMALLY_RECONVERGES), Some(Vec::new()));
        assert_eq!(required.local_size, [32, 1, 1]);
        // No device: the size is 0 and the gate rejects it.
        assert_eq!(required.subgroup_size, Some(0));

        let module = MeshModule::parse(&instructions);
        assert_eq!(required.shared_memory_bytes, module.shared_bytes);
        // Each output counts as a whole location: 4 components, 16 bytes.
        let [vertex, primitive] = module.outputs;
        assert_eq!((vertex, primitive), (1, 1));
        assert_eq!(required.output_components, 4 * (vertex + primitive));
        assert_eq!(required.vertex_output_bytes, 16 * vertex);
        assert_eq!(required.primitive_output_bytes, 16 * primitive);
        assert_eq!(required.subgroup_operations, module.subgroup_operations);
        assert_eq!(
            required.zero_initialize_workgroup_memory,
            module.zero_initialized
        );
    }

    /// What [`mesh_requirements`] must state about a mesh module.
    struct MeshModule {
        /// Bytes of all `Workgroup` variables.
        shared_bytes: u32,
        /// Whether a `Workgroup` variable has an initializer.
        zero_initialized: bool,
        /// Per-vertex and per-primitive outputs, without primitive indices.
        outputs: [u32; 2],
        /// `VkSubgroupFeatureFlags` bits of the declared subgroup capabilities.
        subgroup_operations: u32,
    }

    impl MeshModule {
        /// Types are declared before use, so one pass sizes them. Only the
        /// scalar, vector, array and unpadded struct types the module uses
        /// are handled; anything else panics, so the test must be extended.
        fn parse(instructions: &[(u32, &[u32])]) -> Self {
            use std::collections::HashMap;
            const CAPABILITY: u32 = 17;
            const TYPE_BOOL: u32 = 20;
            const TYPE_INT: u32 = 21;
            const TYPE_FLOAT: u32 = 22;
            const TYPE_VECTOR: u32 = 23;
            const TYPE_ARRAY: u32 = 28;
            const TYPE_STRUCT: u32 = 30;
            const TYPE_POINTER: u32 = 32;
            const CONSTANT: u32 = 43;
            const VARIABLE: u32 = 59;
            const DECORATE: u32 = 71;
            const MEMBER_DECORATE: u32 = 72;
            const OUTPUT: u32 = 3;
            const WORKGROUP: u32 = 4;
            const BUILT_IN: u32 = 11;
            const PRIMITIVE_INDICES: u32 = 5296;
            const PER_PRIMITIVE: u32 = 5271;
            // `GroupNonUniform` to `GroupNonUniformQuad` are consecutive, in
            // the order of the `VkSubgroupFeatureFlags` bits.
            const GROUP_NON_UNIFORM: u32 = 61;
            const GROUP_NON_UNIFORM_QUAD: u32 = 68;

            let mut sizes = HashMap::new();
            let mut constants = HashMap::new();
            let mut members: HashMap<u32, usize> = HashMap::new();
            let mut elements = HashMap::new();
            let mut pointers = HashMap::new();
            let mut module = Self {
                shared_bytes: 0,
                zero_initialized: false,
                outputs: [0; 2],
                subgroup_operations: 0,
            };
            let decorated = |target: u32, decoration: &[u32]| {
                instructions
                    .iter()
                    .any(|&(op, o)| op == DECORATE && o[0] == target && o[1..] == *decoration)
            };
            let member_per_primitive = |target: u32, member: u32| {
                instructions.iter().any(|&(op, o)| {
                    op == MEMBER_DECORATE && o[..3] == [target, member, PER_PRIMITIVE]
                })
            };
            for &(op, o) in instructions {
                match op {
                    CAPABILITY if (GROUP_NON_UNIFORM..=GROUP_NON_UNIFORM_QUAD).contains(&o[0]) => {
                        module.subgroup_operations |= 1 << (o[0] - GROUP_NON_UNIFORM);
                    }
                    TYPE_BOOL => {
                        sizes.insert(o[0], 4);
                    }
                    TYPE_INT | TYPE_FLOAT => {
                        sizes.insert(o[0], o[1] / 8);
                    }
                    TYPE_VECTOR => {
                        sizes.insert(o[0], sizes[&o[1]] * o[2]);
                    }
                    CONSTANT => {
                        constants.insert(o[1], o[2]);
                    }
                    TYPE_ARRAY => {
                        sizes.insert(o[0], sizes[&o[1]] * constants[&o[2]]);
                        elements.insert(o[0], o[1]);
                    }
                    TYPE_STRUCT => {
                        sizes.insert(o[0], o[1..].iter().map(|t| sizes[t]).sum());
                        members.insert(o[0], o.len() - 1);
                    }
                    TYPE_POINTER => {
                        pointers.insert(o[0], o[2]);
                    }
                    VARIABLE if o[2] == WORKGROUP => {
                        module.shared_bytes += sizes[&pointers[&o[0]]];
                        // The optional fourth operand is the initializer.
                        module.zero_initialized |= o.len() > 3;
                    }
                    VARIABLE
                        if o[2] == OUTPUT && !decorated(o[1], &[BUILT_IN, PRIMITIVE_INDICES]) =>
                    {
                        // Mesh outputs are arrays of one element per vertex
                        // or primitive.
                        let element = elements[&pointers[&o[0]]];
                        match members.get(&element) {
                            Some(&count) => {
                                for member in 0..count as u32 {
                                    let primitive = member_per_primitive(element, member);
                                    module.outputs[usize::from(primitive)] += 1;
                                }
                            }
                            None => {
                                let primitive = decorated(o[1], &[PER_PRIMITIVE]);
                                module.outputs[usize::from(primitive)] += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
            module
        }
    }

    #[test]
    fn mesh_rejection_is_untested_not_failed() {
        let rejection = Error::UnsupportedMesh(mesh::Rejection::Feature("meshShader"));
        assert!(!result(Err(rejection), &[]).tested());
        assert!(result(Err(rejection), &["VUID-x"]).tested());
        assert_eq!(Check::Mesh.expected(), Check::Triangle.expected());
    }

    fn result(result: Result<bool, Error>, messages: &[&str]) -> CheckResult {
        CheckResult {
            name: "test",
            profile: crate::tests::profile(Some(Vec::new())),
            result,
            messages: messages.iter().map(|id| id.to_string()).collect(),
        }
    }

    #[test]
    fn probes_need_their_own_hazard_but_tolerate_others() {
        let wrong = "SYNC-HAZARD-WRITE-AFTER-READ";
        for probe in Probe::ALL {
            let verify = |outcome, messages: &[&str]| probe.verify(&result(outcome, messages));
            let rejected = Err(Error::Validation);
            let unavailable = Err(Error::ValidationUnavailable);
            assert_eq!(verify(rejected, &[probe.hazard()]), Ok(()));
            assert_eq!(verify(rejected, &[]), unavailable);
            assert_eq!(verify(rejected, &[wrong]), unavailable);
            assert_eq!(verify(rejected, &[wrong, probe.hazard()]), Ok(()));
            assert_eq!(verify(Ok(true), &[probe.hazard()]), unavailable);
            let other = Error::NoMemoryType;
            assert_eq!(verify(Err(other), &[]), Err(other));
        }
    }

    #[test]
    fn probe_device_errors_are_failures_even_after_missing_proof() {
        let probe = Probe::CopyToShader;
        let lost = Error::Vulkan(vk::Result::ERROR_DEVICE_LOST);
        let undetected = || result(Err(Error::Validation), &[]);
        let mut unsupported = result(Err(lost), &[]);
        unsupported.profile = crate::tests::profile(None);

        let mut results = Vec::new();
        let probes = vec![unsupported, undetected(), result(Err(lost), &[])];
        let error = probe.verify_all(probes, &mut results).err();
        assert_eq!(error, Some(Error::ValidationUnavailable));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].result, Err(lost));
        assert_eq!(CheckRun { results, error }.passed(), Some(false));

        let mut results = Vec::new();
        let error = probe.verify_all(vec![undetected()], &mut results).err();
        assert_eq!(error, Some(Error::ValidationUnavailable));
        assert_eq!(CheckRun { results, error }.passed(), None);
    }

    #[test]
    fn missing_presentation_capability_is_untested_not_failed() {
        let unsupported = || result(Err(Error::UnsupportedPresentation), &[]);
        assert!(!unsupported().tested());
        let noisy = result(Err(Error::UnsupportedPresentation), &["VUID-x"]);
        assert!(noisy.tested(), "validation messages still fail the device");
        assert!(result(Err(Error::UnsupportedSurface), &[]).tested());

        let run = |results| {
            CheckRun {
                results,
                error: None,
            }
            .passed()
        };
        assert_eq!(run(vec![unsupported()]), None);
        assert_eq!(run(vec![result(Ok(true), &[]), unsupported()]), Some(true));
        assert_eq!(
            run(vec![result(Ok(false), &[]), unsupported()]),
            Some(false)
        );
        assert_eq!(run(vec![result(Ok(true), &[]), noisy]), Some(false));
    }

    #[test]
    fn core_errors_that_hide_a_probe_hazard_are_failures() {
        let vuid = "VUID-vkCmdDispatch-None-08600";
        let mut results = Vec::new();
        let probes = vec![result(Err(Error::Validation), &[vuid])];

        let error = Probe::CopyToShader.verify_all(probes, &mut results).err();

        assert_eq!(error, Some(Error::ValidationUnavailable));
        assert_eq!(results[0].messages, [vuid]);
        assert_eq!(CheckRun { results, error }.passed(), Some(false));
    }

    #[test]
    fn device_list_changes_are_detected() {
        let device = |id| {
            let mut profile = crate::tests::profile(Some(Vec::new()));
            profile.details.as_mut().unwrap().uuid.0[0] = id;
            profile
        };
        // Identical apart from the UUID, like two cards of the same model.
        let expected = [device(1), device(2)];
        let same = |index, count, id| same_device(&expected, index, count, &device(id));
        let changed = Err(Error::DevicesChanged);
        assert_eq!(same(0, 2, 1), Ok(()));
        assert_eq!(same(1, 2, 2), Ok(()));
        assert_eq!(same(0, 1, 1), changed, "removed");
        assert_eq!(same(0, 3, 1), changed, "added");
        assert_eq!(same(0, 2, 2), changed, "reordered");
        assert_eq!(same(2, 2, 2), changed, "out of range");
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn missing_device_stops_the_run_without_a_pass() {
        let mut expected = profiles(true).unwrap();
        let mut results = Vec::new();
        check_all(&expected, Check::Copy, None, &mut results).unwrap();
        assert_eq!(results.len(), expected.len());

        // The next check expects one more device than the system now has.
        expected.push(crate::tests::profile(Some(Vec::new())));
        let error = check_all(&expected, Check::Compute, None, &mut results).err();

        assert_eq!(error, Some(Error::DevicesChanged));
        assert_eq!(results.len(), expected.len() - 1, "results are kept");
        assert_eq!(CheckRun { results, error }.passed(), None);
    }

    #[test]
    fn early_errors_never_hide_failures_or_pass() {
        let lost = Error::Vulkan(vk::Result::ERROR_DEVICE_LOST);
        let setup = Some(Error::ValidationUnavailable);
        let passed = |results, error| CheckRun { results, error }.passed();
        let pass = || result(Ok(true), &[]);

        assert_eq!(passed(vec![pass()], None), Some(true));
        assert_eq!(passed(vec![pass()], setup), None);
        assert_eq!(passed(vec![], None), None);
        assert_eq!(passed(vec![], setup), None);
        for failure in [
            result(Err(lost), &[]),
            result(Ok(false), &[]),
            result(Ok(true), &["message"]),
        ] {
            assert_eq!(passed(vec![pass(), failure], setup), Some(false));
        }
        assert_eq!(
            passed(vec![result(Err(Error::UnsupportedPresentation), &[])], None),
            None
        );
        assert_eq!(
            passed(
                vec![result(Err(Error::UnsupportedPresentation), &["VUID-bad"])],
                None
            ),
            Some(false)
        );
        let mut unsupported = result(Err(Error::UnsupportedDevice), &[]);
        unsupported.profile = crate::tests::profile(None);
        assert_eq!(passed(vec![unsupported], None), None);
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn checks_are_exact_and_validation_is_proven_and_clean() {
        let run = check_devices();
        assert_eq!(run.passed(), Some(true), "{run:#?}");
    }

    /// Proves that validation is on, then runs the copy check on every
    /// supported device with the first `call` failing with `result`. Checks
    /// that the error is reported, whether the objects were leaked, and that
    /// validation reported nothing. Without a leak, that includes teardown.
    fn assert_fault_is_reported(call: Call, result: vk::Result, leaked: bool) {
        let expected = profiles(true).unwrap();
        prove_validation(&expected, &mut Vec::new()).unwrap();
        let mut tested = 0;
        for (index, profile) in expected.iter().enumerate() {
            if !profile.is_supported() {
                continue;
            }
            FAULT.set(Some(Fault::Call(call, result)));
            LEAKED.set(false);
            let run = check_device(&expected, index, Check::Copy, None).unwrap();
            assert_eq!(FAULT.get(), None, "{call:?} was never reached");
            assert_eq!(run.result, Err(Error::Vulkan(result)), "{call:?}");
            assert_eq!(LEAKED.get(), leaked, "{call:?}");
            assert!(run.messages.is_empty(), "{call:?}: {:?}", run.messages);
            tested += 1;
        }
        assert!(tested > 0);
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn allocation_failure_is_reported_and_teardown_is_clean() {
        for result in [
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
            vk::Result::ERROR_OUT_OF_HOST_MEMORY,
        ] {
            assert_fault_is_reported(Call::Allocate, result, false);
        }
    }

    /// After a failed submission or wait, completion is unknown, so everything
    /// is leaked. Nothing is destroyed, so validation has no teardown to check.
    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn lost_or_timed_out_work_is_reported_and_never_destroyed() {
        for (call, result) in [
            (Call::Submit, vk::Result::ERROR_DEVICE_LOST),
            (Call::Wait, vk::Result::ERROR_DEVICE_LOST),
            (Call::Wait, vk::Result::TIMEOUT),
        ] {
            assert_fault_is_reported(call, result, true);
        }
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn every_probe_reports_only_its_hazard_before_submission() {
        let expected = profiles(true).unwrap();
        for probe in Probe::ALL {
            let mut results = Vec::new();
            check_all(&expected, probe.check(), Some(probe), &mut results).unwrap();
            results.retain(|result| result.profile.is_supported());
            assert!(!results.is_empty());
            for result in &results {
                assert_eq!(probe.verify(result), Ok(()), "{probe:?}: {result:#?}");
                // Correct recordings have no other hazard that could hide a
                // missed one.
                assert_eq!(result.messages, [probe.hazard()], "{probe:?}");
            }
        }
    }

    /// Cold and warm pipeline creation through the host cache, on every
    /// supported device. Requires active validation and at least one device.
    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn warm_pipeline_cache_round_trips_with_clean_validation() {
        let expected = profiles(true).unwrap();
        let supported: Vec<_> = (0..expected.len())
            .filter(|&index| expected[index].is_supported())
            .collect();
        assert!(!supported.is_empty(), "no supported device");
        for index in supported {
            let dir = crate::pipeline_cache::scratch("gpu");
            let path = dir.join("cache.bin");
            // SAFETY: the test reserves a fresh directory in the operator's
            // trusted local temp directory. The cache file is absent, then
            // written only by this measurement with exact Vulkan bytes.
            let run = unsafe { measure_pipeline_cache(index, &path) }.unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            println!("device {index}: {run:?}");
            assert_eq!(run.messages, Vec::<String>::new(), "validation messages");
            assert_eq!(run.cold_load, Load::Missing);
            assert!(run.saved_bytes > 0);
            assert_eq!(
                run.warm_load,
                Load::Warm {
                    bytes: run.saved_bytes
                }
            );
            for stats in [run.cold, run.warm] {
                assert_eq!(stats.created, 6);
                assert!(stats.cache_hits <= stats.with_feedback);
                assert!(stats.with_feedback <= stats.created);
            }
        }
    }

    /// A blob saved on this device, rewritten so that it is intact but names
    /// another driver version, is refused, never reaches the driver, and is
    /// replaced by the next save.
    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn stale_blob_is_refused_and_replaced_on_the_device() {
        use crate::pipeline_cache::{
            DEVICE_AT, DRIVER_AT, HEADER, Identity, Rejected, UUID_AT, VENDOR_AT, encode,
        };

        let expected = profiles(true).unwrap();
        let index = (0..expected.len())
            .find(|&i| expected[i].is_supported())
            .expect("no supported device");
        prove_validation(&expected, &mut Vec::new()).unwrap();
        let dir = crate::pipeline_cache::scratch("stale");
        let path = dir.join("cache.bin");
        let mut messages = Vec::new();
        // SAFETY: this test owns a fresh directory under the operator's
        // trusted local temp directory. Only the test writes the cache.
        unsafe { cache_pass(&expected, index, &path, &mut messages) }.unwrap();
        let blob = std::fs::read(&path).unwrap();
        let word = |at: usize| u32::from_le_bytes(blob[at..at + 4].try_into().unwrap());
        let stale = Identity {
            vendor: word(VENDOR_AT),
            device: word(DEVICE_AT),
            driver: word(DRIVER_AT) ^ 1,
            uuid: blob[UUID_AT..UUID_AT + vk::UUID_SIZE].try_into().unwrap(),
        };
        std::fs::write(&path, encode(&stale, &blob[HEADER..])).unwrap();

        // SAFETY: this test's file contains the exact prior Vulkan payload.
        // Only the application header was changed.
        let (load, stats, _) =
            unsafe { cache_pass(&expected, index, &path, &mut messages) }.unwrap();
        assert_eq!(load, Load::Refused(Rejected::DriverVersion));
        assert_eq!(stats.created, 6);
        println!("device {index}: refused cache {stats:?}");
        // SAFETY: this test still owns the file and the preceding pass
        // replaced it with a fresh Vulkan cache.
        let (load, stats, _) =
            unsafe { cache_pass(&expected, index, &path, &mut messages) }.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(matches!(load, Load::Warm { .. }), "replaced: {load:?}");
        assert_eq!(stats.created, 6);
        println!("device {index}: replacement cache {stats:?}");
        assert_eq!(messages, Vec::<String>::new());
    }
}
