//! Vulkan-only boundary for the safe scheduler. All child resources are retained
//! by Gpu, including during partial construction and unknown completion.
mod draws;

use crate::schedule::{
    Access, Driver, Error, GuestGroups, Operation, Plan, Slice, SubmitError, WordOp,
};
use crate::{
    Context, Profile,
    check::{
        Bound, ComputePipeline, compute_pipeline, record_dispatch, record_dispatch_ranges,
        triangle_pipeline,
    },
    gpu::{Buffer, Features, Gpu},
    messages::Messages,
    provider::PixelFormat,
};
use ash::vk;
use nw_shader::module_cache::Lowered;
use nw_shader::spirv::{FIRST_BUFFER_BINDING, Interface};
use std::collections::HashMap;
use std::sync::Arc;
use vk::{
    AccessFlags2 as Flags, BufferUsageFlags as Usage, MemoryPropertyFlags as Memory,
    PipelineStageFlags2 as Stage,
};

/// Authored pipelines are persistent. Batches own their translated pipelines,
/// descriptor pools and scratch images until retirement.
pub(crate) struct Vulkan {
    gpu: Gpu,
    owner: Arc<()>,
    closed: bool,
    last_submitted: u64,
    observed_complete: u64,
    // `schedule.comp`: one storage buffer and 16 bytes of push constants.
    schedule: ComputePipeline,
    // `guard.comp`: two storage buffers and 12 bytes of push constants.
    guard: ComputePipeline,
    // `residency.comp`: four storage buffers and 24 bytes of push constants.
    residency: ComputePipeline,
    // `resolve.comp`, which writes guest draws into their targets.
    resolve: crate::draw::Resolve,
    // The triangle pipeline with fetched vertices.
    draw: vk::Pipeline,
    next_batch: u64,
    messages: Messages,
    max_difference: u64,
    profile: Profile,
    limits: vk::PhysicalDeviceLimits,
    // The optional guest compute and draw features enabled on the device.
    features: Features,
    // `VK_EXT_mesh_shader`'s commands, loaded when `features.mesh_shader`.
    mesh: Option<ash::ext::mesh_shader::Device>,
    // Whether the device can present a display buffer of each provider pixel
    // format, indexed by `format as usize`.
    display_formats: [bool; PixelFormat::ALL.len()],
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Prepared,
    Submitted(u64),
    Unknown,
}
pub(crate) struct Batch {
    owner: Arc<()>,
    phase: Phase,
    id: u64,
    commands: Vec<vk::CommandBuffer>,
    // One per group; `None` for a group without output.
    readbacks: Vec<Option<Buffer>>,
    // Each guard's result readback, and whose guard it is.
    guards: Vec<(Buffer, Guard)>,
    // Host-visible control buffers holding each guest shader's status.
    statuses: Vec<Buffer>,
    // Guest modules, retained until the batch retires.
    _modules: Vec<Arc<Lowered>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guard {
    /// Invalid arguments are a failed run.
    Plain,
    Residency,
    /// Invalid arguments are the guest's request: a rejected outcome.
    Guest,
}

impl Vulkan {
    pub fn allocation_usage(&self) -> crate::residency::AllocationUsage {
        self.gpu.allocation_usage()
    }
    pub fn retained_objects(&self) -> usize {
        self.gpu.retained_objects()
    }
    pub fn noncoherent_available(&self) -> bool {
        self.gpu.noncoherent_available()
    }
    pub fn messages(&self) -> Vec<String> {
        self.messages.snapshot()
    }
    pub fn device_waves(&self) -> nw_shader::wave::DeviceWaves {
        self.profile
            .details
            .as_ref()
            .map(|d| d.waves())
            .unwrap_or_default()
    }
    pub fn display_formats(&self) -> [bool; PixelFormat::ALL.len()] {
        self.display_formats
    }
    /// [`crate::mesh::check`] on this device's queried profile, and
    /// `meshShader` enabled here.
    pub fn mesh_check(
        &self,
        requirements: &crate::mesh::Requirements,
    ) -> Result<(), crate::mesh::Rejection> {
        crate::mesh::check(&self.profile, requirements)?;
        self.mesh_shaders()
    }
    /// Whether this device draws mesh shaders: it has `VK_EXT_mesh_shader`
    /// and `meshShader` is enabled here.
    pub fn mesh_shaders(&self) -> Result<(), crate::mesh::Rejection> {
        use crate::mesh::Rejection;
        if self.features.mesh_shader {
            Ok(())
        } else if self
            .profile
            .details
            .as_ref()
            .is_some_and(|d| d.mesh.is_some())
        {
            Err(Rejection::Feature("meshShader"))
        } else {
            Err(Rejection::Extension("VK_EXT_mesh_shader"))
        }
    }
    pub fn new(index: usize) -> Result<Self, Error> {
        let context = Context::new(true, false)?;
        let devices = context.devices()?;
        let &physical = devices.get(index).ok_or(Error::Invalid)?;
        // SAFETY: physical was enumerated from this live instance.
        let profile = unsafe { context.profile(physical) };
        if !profile.is_supported() {
            return Err(Error::Unsupported);
        }
        // SAFETY: same enumerated device; query structures remain live.
        let family =
            unsafe { context.graphics_compute_family(physical) }.ok_or(Error::Unsupported)?;
        let mut timeline = vk::PhysicalDeviceTimelineSemaphoreProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut timeline);
        // SAFETY: device supports Vulkan 1.3, which includes this property query.
        unsafe {
            context
                .instance
                .get_physical_device_properties2(physical, &mut properties)
        };
        let messages = context.messages();
        // SAFETY: same enumerated device.
        let limits = unsafe { context.instance.get_physical_device_properties(physical) }.limits;
        let display_formats = PixelFormat::ALL.map(|format| {
            // SAFETY: `vkGetPhysicalDeviceFormatProperties` needs a physical
            // device of this live instance, which `physical` is, and a valid
            // format, which every `vk_format` is (a Vulkan 1.0 core format).
            let properties = unsafe {
                context
                    .instance
                    .get_physical_device_format_properties(physical, format.vk_format())
            };
            PixelFormat::displayable(properties.optimal_tiling_features)
        });
        // Guest programs need these where the device has them; a module that
        // needs a missing one is refused when it is recorded.
        let feature = |name| {
            profile
                .details
                .as_ref()
                .is_some_and(|d| d.has_feature(name))
        };
        let maximal_reconvergence = feature("shaderMaximalReconvergence");
        let features = Features {
            subgroup_size_control: feature("subgroupSizeControl"),
            compute_full_subgroups: feature("computeFullSubgroups"),
            shader_int64: feature("shaderInt64"),
            full_draw_index_uint32: feature("fullDrawIndexUint32"),
            zero_initialize_workgroup_memory: feature("shaderZeroInitializeWorkgroupMemory"),
            maximal_reconvergence,
            // Guest draws (`guest::graphics_support`).
            graphics_stores: feature("vertexPipelineStoresAndAtomics")
                && feature("fragmentStoresAndAtomics"),
            demote_to_helper: feature("shaderDemoteToHelperInvocation"),
            fragment_barycentric: feature("fragmentShaderBarycentric"),
            // VK_KHR_shader_quad_control requires the reconvergence extension.
            quad_control: maximal_reconvergence && feature("shaderQuadControl"),
            // Guest NGG programs drawn as mesh shaders (#88).
            mesh_shader: profile
                .details
                .as_ref()
                .and_then(|d| d.mesh.as_ref())
                .is_some_and(|m| m.mesh_shader),
            ..Features::default()
        };
        let mut extensions = Vec::new();
        if features.mesh_shader {
            extensions.push(ash::ext::mesh_shader::NAME);
        }
        if features.maximal_reconvergence {
            extensions.push(ash::khr::shader_maximal_reconvergence::NAME);
        }
        if features.quad_control {
            extensions.push(ash::khr::shader_quad_control::NAME);
        }
        if features.fragment_barycentric {
            extensions.push(ash::khr::fragment_shader_barycentric::NAME);
        }
        // SAFETY: profile checks every enabled feature, and each optional
        // feature above is one the profile reports supported, which for an
        // extension's feature includes the device having the extension (the
        // profile has mesh details only for a device with
        // `VK_EXT_mesh_shader`). Each extension is passed exactly when its
        // feature is requested (quad control only with the maximal
        // reconvergence it requires), and none needs an instance extension.
        // Family supports graphics and compute and belongs to the physical
        // device from this context.
        let mut gpu = unsafe { Gpu::new(context, physical, family, &extensions, features) }?;
        // SAFETY: the three authored compute shaders were built for Vulkan 1.3
        // and validated with `spirv-val`, use only the `Shader` capability, and
        // declare `main` with a literal workgroup of 64 or 1 invocations. The
        // binding and push sizes match their sources: `schedule.comp` has one
        // storage buffer and four `uint` push constants, `guard.comp` two
        // storage buffers and three, `residency.comp` four and six.
        let (schedule, guard, residency) = unsafe {
            (
                compute_pipeline(
                    &mut gpu,
                    include_bytes!("../shaders/schedule.comp.spv"),
                    1,
                    16,
                    None,
                )?,
                compute_pipeline(
                    &mut gpu,
                    include_bytes!("../shaders/guard.comp.spv"),
                    2,
                    12,
                    None,
                )?,
                compute_pipeline(
                    &mut gpu,
                    include_bytes!("../shaders/residency.comp.spv"),
                    4,
                    24,
                    None,
                )?,
            )
        };
        let resolve = crate::draw::Resolve::new(&mut gpu)?;
        // SAFETY: `record_draw` is its only user, and renders to the single
        // attachment it requires.
        let draw = unsafe { triangle_pipeline(&mut gpu, true) }?;
        // Loading needs only the live instance and the device made with the
        // extension enabled; calling the commands is checked where recorded.
        let mesh = features
            .mesh_shader
            .then(|| ash::ext::mesh_shader::Device::new(&gpu.context().instance, gpu.device()));
        Ok(Self {
            mesh,
            gpu,
            owner: Arc::new(()),
            closed: false,
            last_submitted: 0,
            observed_complete: 0,
            schedule,
            guard,
            residency,
            resolve,
            draw,
            next_batch: 1,
            messages,
            max_difference: timeline.max_timeline_semaphore_value_difference,
            profile,
            limits,
            features,
            display_formats,
        })
    }
    fn check(&self) -> Result<(), Error> {
        if self.messages.is_empty() {
            Ok(())
        } else {
            Err(crate::Error::Validation.into())
        }
    }
    fn check_batch(&self, batch: &Batch) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Shutdown);
        }
        if !Arc::ptr_eq(&self.owner, &batch.owner) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    fn complete_batch(&self, batch: &Batch, allow_prepared: bool) -> Result<(), Error> {
        self.check_batch(batch)?;
        match batch.phase {
            Phase::Prepared if allow_prepared => Ok(()),
            Phase::Submitted(value) if self.observed_complete >= value => Ok(()),
            _ => Err(Error::CompletionUnknown),
        }
    }
    fn record(&mut self, plan: &Plan, id: u64) -> Result<Batch, Error> {
        let mut buffers = Vec::new();
        let mut uploads = Vec::new();
        let mut readbacks = Vec::new();
        let mut commands = Vec::new();
        let upload = self.gpu.begin()?;
        for (bytes, &output) in plan.inputs().iter().zip(plan.outputs()) {
            let usage = Usage::TRANSFER_DST
                | Usage::TRANSFER_SRC
                | Usage::STORAGE_BUFFER
                | Usage::VERTEX_BUFFER
                | Usage::INDIRECT_BUFFER
                | Usage::INDEX_BUFFER;
            // SAFETY: bounded nonempty word-aligned sizes, mandatory usages.
            let (source, local) = unsafe {
                (
                    self.gpu
                        .buffer(bytes.len(), Usage::TRANSFER_SRC, Memory::HOST_VISIBLE)?,
                    self.gpu.buffer(bytes.len(), usage, Memory::DEVICE_LOCAL)?,
                )
            };
            let readback = if output {
                // SAFETY: as above.
                Some(unsafe {
                    self.gpu
                        .buffer(bytes.len(), Usage::TRANSFER_DST, Memory::HOST_VISIBLE)
                }?)
            } else {
                None
            };
            // SAFETY: new unmapped host-visible source; exact input length and no
            // pending use. Flush occurs before queue submission.
            unsafe { self.gpu.upload(source, bytes) }?;
            // SAFETY: `upload` came from `begin` and records outside rendering.
            // `source` (TRANSFER_SRC) and `local` (TRANSFER_DST) are new buffers
            // of `self.gpu` with `bytes.len()` bytes, which is not zero, so the
            // whole-buffer regions are in bounds and distinct. Neither has been
            // used by earlier commands, and the host write is made visible by
            // queue submission.
            unsafe { copy(&mut self.gpu, upload, source, 0, local, 0, bytes.len()) };
            uploads.push(source);
            buffers.push(local);
            readbacks.push(readback);
        }
        // SAFETY: `upload` came from `begin`, records outside rendering and uses
        // no queries.
        unsafe { end(&mut self.gpu, upload) }?;
        commands.push(upload);
        let mut guards = Vec::new();
        let mut statuses = Vec::new();
        let mut modules: Vec<Arc<Lowered>> = Vec::new();
        // One pipeline per distinct module of this batch, retired with it.
        let mut pipelines: HashMap<*const Lowered, (ComputePipeline, u32)> = HashMap::new();
        // One per distinct module pair and cull state.
        let mut draws: draws::DrawPipelines = HashMap::new();
        // The batch's draw targets, made at its first draw.
        let mut targets = None;
        for (i, &op) in plan.operations().iter().enumerate() {
            let cmd = self.gpu.begin()?;
            for d in &plan.barriers()[i] {
                // SAFETY: recording outside rendering; fixed supported scopes.
                unsafe { self.gpu.barrier(cmd, scope(d.before), scope(d.after)) };
            }
            match op {
                Operation::Walk {
                    root,
                    selector,
                    max_steps,
                    output,
                } => {
                    let table = plan.table().ok_or(Error::Invalid)?;
                    let encoded = table.encoded();
                    // SAFETY: admission bounds nonempty aligned atlas/table sizes;
                    // all four storage bindings fit mandatory Vulkan 1.3 limits.
                    let (arena, addresses, checked, error_readback) = unsafe {
                        (
                            self.gpu.buffer(
                                table.arena_bytes,
                                Usage::STORAGE_BUFFER | Usage::TRANSFER_DST,
                                Memory::DEVICE_LOCAL,
                            )?,
                            self.gpu.buffer(
                                encoded.len(),
                                Usage::STORAGE_BUFFER,
                                Memory::HOST_VISIBLE,
                            )?,
                            self.gpu.buffer(
                                20,
                                Usage::STORAGE_BUFFER | Usage::TRANSFER_SRC,
                                Memory::DEVICE_LOCAL,
                            )?,
                            self.gpu
                                .buffer(20, Usage::TRANSFER_DST, Memory::HOST_VISIBLE)?,
                        )
                    };
                    // SAFETY: new host-visible table with exact initialized bytes.
                    unsafe { self.gpu.upload(addresses, &encoded) }?;
                    // SAFETY: upload writes precede atlas copy reads on this queue.
                    unsafe {
                        self.gpu.barrier(
                            cmd,
                            (Stage::COPY, Flags::TRANSFER_WRITE),
                            (Stage::COPY, Flags::TRANSFER_READ),
                        )
                    };
                    let mut offset = 0;
                    for (&buffer, bytes) in buffers.iter().zip(plan.inputs()) {
                        // SAFETY: `cmd` came from `begin` and records outside
                        // rendering. Each local buffer (TRANSFER_SRC) holds
                        // `bytes.len()` nonzero bytes, and the groups are laid
                        // out back to back in the new arena (TRANSFER_DST) of
                        // `table.arena_bytes`, their sum, so every region is in
                        // bounds and the buffers are distinct. The barrier above
                        // orders the upload copies before these reads.
                        unsafe { copy(&mut self.gpu, cmd, buffer, 0, arena, offset, bytes.len()) };
                        offset += bytes.len();
                    }
                    // SAFETY: complete atlas and output uploads precede shader reads/writes.
                    unsafe {
                        self.gpu.barrier(
                            cmd,
                            (Stage::COPY, Flags::TRANSFER_WRITE),
                            (
                                Stage::COMPUTE_SHADER,
                                Flags::SHADER_STORAGE_READ | Flags::SHADER_STORAGE_WRITE,
                            ),
                        )
                    };
                    let out = plan.slices()[output];
                    // SAFETY: `record_dispatch` needs:
                    // - `cmd` recording outside rendering: it came from `begin`.
                    // - a pipeline from `self.gpu` matching the buffers and push
                    //   words: `self.residency` has four bindings and 24 bytes.
                    // - storage buffers of at most 2^27 bytes: the arena, table
                    //   and output group are bounded by the 8 MiB walk
                    //   admission limit, and `checked` has 20 bytes; all have
                    //   STORAGE_BUFFER usage.
                    // - one group, and in-bounds accesses: the shader checks every
                    //   arena index against the arena length, reads only `rows`
                    //   six-word table rows, writes the five `checked` words,
                    //   and writes the two output words admission placed inside
                    //   the eight-byte output slice of that group.
                    // - synchronized earlier commands: the barrier above orders
                    //   the arena copies and the output upload before the shader.
                    unsafe {
                        record_dispatch(
                            &mut self.gpu,
                            cmd,
                            self.residency,
                            &[arena, addresses, buffers[out.group], checked],
                            &[
                                root as u32,
                                (root >> 32) as u32,
                                selector,
                                max_steps,
                                (out.offset / 4) as u32,
                                (table.words.len() / crate::residency::ROW_WORDS) as u32,
                            ],
                            None,
                            1,
                        )
                    }?;
                    // SAFETY: the single invocation initializes all guard words before readback.
                    unsafe {
                        self.gpu.barrier(
                            cmd,
                            (Stage::COMPUTE_SHADER, Flags::SHADER_STORAGE_WRITE),
                            (Stage::COPY, Flags::TRANSFER_READ),
                        )
                    };
                    // SAFETY: `cmd` records outside rendering. `checked`
                    // (TRANSFER_SRC) and `error_readback` (TRANSFER_DST) are
                    // distinct new 20-byte buffers, and the barrier above orders
                    // the shader's writes before this transfer read.
                    unsafe { copy(&mut self.gpu, cmd, checked, 0, error_readback, 0, 20) };
                    guards.push((error_readback, Guard::Residency));
                }
                Operation::Fill { target, value } => {
                    let t = plan.slices()[target];
                    // SAFETY: checked nonempty four-byte aligned range in an
                    // owned TRANSFER_DST buffer; hazard scopes precede this.
                    unsafe {
                        self.gpu.device().cmd_fill_buffer(
                            cmd,
                            buffers[t.group].handle,
                            t.offset as u64,
                            t.len as u64,
                            value,
                        )
                    };
                }
                Operation::Word { words, op } => {
                    let (kind, operand) = match op {
                        WordOp::Add(v) => (1, v),
                        WordOp::Xor(v) => (2, v),
                        WordOp::Mul(v) => (3, v),
                    };
                    let s = plan.slices()[words];
                    // SAFETY: `cmd` came from `begin` and records outside
                    // rendering; `buffers` holds this plan's local buffers.
                    // Barriers above order earlier accesses to this backing.
                    unsafe { self.words(cmd, buffers[s.group], s, (kind, operand), None) }?;
                }
                Operation::Transform { words } => {
                    let s = plan.slices()[words];
                    // SAFETY: as for `Word`.
                    unsafe { self.words(cmd, buffers[s.group], s, (0, 0), None) }?;
                }
                Operation::Copy { source, target } => {
                    let (s, t) = (plan.slices()[source], plan.slices()[target]);
                    // SAFETY: `cmd` came from `begin` and records outside
                    // rendering. Local buffers have both transfer usages.
                    // Admission placed each slice inside its group's buffer and
                    // checked equal, nonzero lengths and no overlap within one
                    // group. The barriers above order earlier accesses to both
                    // backings before this copy.
                    unsafe {
                        copy(
                            &mut self.gpu,
                            cmd,
                            buffers[s.group],
                            s.offset,
                            buffers[t.group],
                            t.offset,
                            s.len,
                        )
                    };
                }
                Operation::Draw {
                    vertices,
                    target,
                    arguments,
                } => {
                    let (v, t) = (plan.slices()[vertices], plan.slices()[target]);
                    let args = if let Some(a) = arguments {
                        // SAFETY: `cmd` came from `begin` and records outside
                        // rendering; `buffers` holds this plan's local buffers,
                        // and the barriers above order writes to the arguments.
                        Some(unsafe {
                            self.guard(plan, &buffers, a, cmd, (1, 3, Guard::Plain), &mut guards)
                        }?)
                    } else {
                        None
                    };
                    // SAFETY: checked slices contain six f32 vertices and one
                    // 64x64 image. The GPU guard bounds indirect vertex fetches;
                    // dependencies make vertex data and arguments visible.
                    // `self.draw` fetches vertices, which are always bound here.
                    unsafe {
                        crate::check::record_draw(
                            &mut self.gpu,
                            cmd,
                            self.draw,
                            buffers[t.group],
                            t.offset as u64,
                            Some((buffers[v.group], v.offset as u64)),
                            args,
                        )
                    }?;
                }
                Operation::DispatchIndirect { words, arguments } => {
                    let s = plan.slices()[words];
                    // SAFETY: as for the guard of an indirect draw.
                    let args = unsafe {
                        self.guard(
                            plan,
                            &buffers,
                            arguments,
                            cmd,
                            (0, s.len.div_ceil(256) as u32, Guard::Plain),
                            &mut guards,
                        )
                    }?;
                    // SAFETY: as for `Word`. `guard` returned the INDIRECT_BUFFER
                    // checked for this slice, and made it visible to indirect reads.
                    unsafe { self.words(cmd, buffers[s.group], s, (0, 0), Some(args)) }?;
                }
                Operation::Guest { launch } => {
                    let l = plan.guest().launches.get(launch).ok_or(Error::Invalid)?;
                    let interface = l.module.module.interface();
                    let key = Arc::as_ptr(&l.module);
                    let (pipeline, _) = match pipelines.get(&key) {
                        Some(&p) => p,
                        None => {
                            let subgroup = self.guest_subgroup(interface)?;
                            // SAFETY: as `guest::run`'s pipeline: `guest_subgroup`
                            // found the device supports the module at
                            // `subgroup` (the lowering's required size) with
                            // every feature it uses enabled on this device. A
                            // compute `Module` declares exactly `1 + buffers`
                            // storage buffers at set 0, no push constants, and
                            // the host workgroup `[subgroup, waves, 1]` that
                            // `check_support` found within the compute limits.
                            let p = unsafe {
                                compute_pipeline(
                                    &mut self.gpu,
                                    &l.module.module.bytes(),
                                    FIRST_BUFFER_BINDING + interface.buffers,
                                    0,
                                    Some(subgroup),
                                )
                            }?;
                            pipelines.insert(key, (p, subgroup));
                            modules.push(l.module.clone());
                            (p, subgroup)
                        }
                    };
                    let bytes: Vec<u8> = l.control.iter().flat_map(|w| w.to_le_bytes()).collect();
                    // SAFETY: nonempty (the status word), one storage usage.
                    let control = unsafe {
                        self.gpu
                            .buffer(bytes.len(), Usage::STORAGE_BUFFER, Memory::HOST_VISIBLE)
                    }?;
                    // SAFETY: new unmapped host-visible buffer of exactly this
                    // length; submission makes the host write visible.
                    unsafe { self.gpu.upload(control, &bytes) }?;
                    let align = self.limits.min_storage_buffer_offset_alignment.max(4);
                    let mut bound = Vec::with_capacity(1 + l.buffers.len());
                    bound.push(Bound::whole(control));
                    for &b in &l.buffers {
                        let s = plan.slices()[b];
                        // A V# base is element 0 of its binding, so the
                        // binding can't start below it: refuse what the
                        // device can't bind exactly.
                        if !(s.offset as u64).is_multiple_of(align) || s.len > 1 << 27 {
                            return Err(Error::Unsupported);
                        }
                        bound.push(Bound {
                            buffer: buffers[s.group],
                            offset: s.offset as u64,
                            range: s.len as u64,
                        });
                    }
                    let (indirect, groups) = match l.groups {
                        GuestGroups::Direct(g) => (None, g),
                        GuestGroups::Indirect(a) => {
                            // SAFETY: `guard` requires (1) `cmd` from
                            // `self.gpu.begin()`, recording outside rendering:
                            // it came from `begin` for this operation and
                            // only barriers were recorded since; (2) `buffers`
                            // holding this plan's local buffers: it is the
                            // list `record` made for `plan`; (3) earlier writes
                            // to slice `a`
                            // synchronized with compute storage reads:
                            // `accesses` gives this launch an `IndirectRead`
                            // of `a`, whose scope includes COMPUTE_SHADER /
                            // SHADER_STORAGE_READ, and `plan.barriers[i]`,
                            // recorded above, orders every earlier write of
                            // `a` before it. `validate_operations` made `a` a
                            // 12-byte slice, the three words mode 2 reads.
                            let checked = unsafe {
                                self.guard(
                                    plan,
                                    &buffers,
                                    a,
                                    cmd,
                                    (2, 65_535, Guard::Guest),
                                    &mut guards,
                                )
                            }?;
                            (Some((checked, 0)), [0; 3])
                        }
                    };
                    // SAFETY: `cmd` records outside rendering. The pipeline has
                    // `1 + buffers` bindings and no push constants, matching
                    // `bound`. Each range is a STORAGE_BUFFER range inside its
                    // local buffer (admission bounds slices), aligned to the
                    // device's minimum and at most 2^27 bytes, checked above.
                    // The module checks every buffer index against
                    // `OpArrayLength` and reads control words below
                    // `control_words()`, which validation checked against the
                    // control length. Direct groups were checked to be at most
                    // 65535; an indirect command comes from `guard`, which
                    // bounds each axis to 65535 or zero work, at offset 0 of a
                    // 20-byte INDIRECT_BUFFER, made visible by its barrier.
                    // The plan's barriers above order earlier accesses to
                    // these bindings with compute reads and writes.
                    unsafe {
                        record_dispatch_ranges(
                            &mut self.gpu,
                            cmd,
                            pipeline,
                            &bound,
                            &[],
                            indirect,
                            groups,
                        )
                    }?;
                    // SAFETY: recording outside rendering; fixed stages.
                    unsafe {
                        self.gpu.barrier(
                            cmd,
                            (Stage::COMPUTE_SHADER, Flags::SHADER_STORAGE_WRITE),
                            (Stage::HOST, Flags::HOST_READ),
                        )
                    };
                    statuses.push(control);
                }
                Operation::Write { target, data } => {
                    let s = plan.slices()[target];
                    let words = plan.guest().writes.get(data).ok_or(Error::Invalid)?;
                    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                    for (k, chunk) in bytes.chunks(65_536).enumerate() {
                        // SAFETY: `vkCmdUpdateBuffer` needs a recording command
                        // buffer outside rendering, exclusive pool access
                        // (`&mut Gpu`), a live TRANSFER_DST buffer, and a
                        // 4-aligned offset and nonzero size of at most 65536,
                        // a multiple of 4, inside the buffer. Admission gives a
                        // word-aligned slice of exactly these bytes inside its
                        // local buffer, which has TRANSFER_DST usage; chunks
                        // are nonempty multiples of 4. The plan's barriers
                        // order earlier accesses with transfer writes.
                        unsafe {
                            self.gpu.device().cmd_update_buffer(
                                cmd,
                                buffers[s.group].handle,
                                (s.offset + k * 65_536) as u64,
                                chunk,
                            )
                        };
                    }
                }
                Operation::GuestDraw { draw } => {
                    let d = plan.guest().draws.get(draw).ok_or(Error::Invalid)?;
                    let pipeline = self.draw_pipeline(d, &mut draws, &mut modules)?;
                    // SAFETY: `cmd` came from `begin` for this operation and
                    // only the plan's barriers were recorded since, which
                    // order every earlier access to the draw's bindings
                    // before its graphics storage, index and compute
                    // accesses (`accesses`). `d` is the plan's draw for this
                    // operation, `buffers` are its local buffers, and
                    // `pipeline` was made for `d`.
                    // `targets` is this batch's, made by `guest_draw` for
                    // `plan`, and the batch's command buffers are submitted
                    // in recording order.
                    let controls = unsafe {
                        self.guest_draw(plan, &buffers, cmd, (d, pipeline), &mut targets)
                    }?;
                    statuses.extend(controls);
                }
            }
            // SAFETY: `cmd` came from `begin`. Every helper above that renders
            // also ends rendering, and no queries are used.
            unsafe { end(&mut self.gpu, cmd) }?;
            commands.push(cmd);
        }
        let cmd = self.gpu.begin()?;
        // SAFETY: conservative scopes include every supported prior producer,
        // across the preceding submission batches on this same ordered queue.
        unsafe {
            self.gpu.barrier(
                cmd,
                (
                    Stage::ALL_COMMANDS,
                    Flags::MEMORY_WRITE | Flags::MEMORY_READ,
                ),
                (Stage::COPY, Flags::TRANSFER_READ),
            )
        };
        for (&source, &target) in buffers.iter().zip(&readbacks) {
            let Some(target) = target else { continue };
            // SAFETY: `cmd` came from `begin` and records outside rendering. The
            // local buffer (TRANSFER_SRC) and its new readback (TRANSFER_DST)
            // are distinct buffers of `source.size` nonzero bytes. The barrier
            // above orders every earlier access before these transfer reads.
            unsafe { copy(&mut self.gpu, cmd, source, 0, target, 0, source.size) };
        }
        // SAFETY: every readback was written by a transfer or the guard's copy.
        unsafe {
            self.gpu.barrier(
                cmd,
                (Stage::COPY, Flags::TRANSFER_WRITE),
                (Stage::HOST, Flags::HOST_READ),
            )
        };
        // SAFETY: as for the other commands; nothing here renders.
        unsafe { end(&mut self.gpu, cmd) }?;
        commands.push(cmd);
        self.check()?;
        Ok(Batch {
            owner: self.owner.clone(),
            phase: Phase::Prepared,
            id,
            commands,
            readbacks,
            guards,
            statuses,
            _modules: modules,
        })
    }
    /// The subgroup size a guest module's pipeline requires, after checking
    /// that the device runs it with the features enabled here.
    fn guest_subgroup(&self, interface: &Interface) -> Result<u32, Error> {
        let f = self.features;
        if !f.subgroup_size_control
            || !f.compute_full_subgroups
            || !f.maximal_reconvergence
            || (interface.int64 && !f.shader_int64)
            || (interface.lds_bytes > 0 && !f.zero_initialize_workgroup_memory)
        {
            return Err(Error::Unsupported);
        }
        crate::guest::check_support(&self.profile, &self.limits, interface)
            .map_err(|_| Error::Unsupported)
    }
    /// Records `guard.comp`, which checks the indirect arguments in slice
    /// `binding` and writes them, or zero work, to a new buffer that it returns.
    /// `mode` is (kind, limit, guard): kind 1 is a draw, checked against the
    /// three fetched vertices; kind 0 a one-axis dispatch of at most `limit`
    /// groups; kind 2 a guest dispatch with at most `limit` groups per axis.
    /// The five result words are also copied to a readback added to `guards`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `cmd` came from `self.gpu.begin()` and is
    /// recording outside rendering, that `buffers` holds this plan's local
    /// buffers, and that earlier writes to the argument slice are synchronized
    /// with compute storage reads. `binding` is an admitted slice of at least
    /// 16 bytes for draw or 12 bytes for dispatch. Draw limit is exactly three
    /// vertices; dispatch limit matches the admitted consuming slice's bounded
    /// workgroup count. Handles and metadata are unmodified and remain live
    /// until all submitted commands using them complete.
    unsafe fn guard(
        &mut self,
        plan: &Plan,
        buffers: &[Buffer],
        binding: usize,
        cmd: vk::CommandBuffer,
        mode: (u32, u32, Guard),
        guards: &mut Vec<(Buffer, Guard)>,
    ) -> Result<Buffer, Error> {
        let (kind, limit, guard) = mode;
        let s = plan.slices()[binding];
        // SAFETY: new bounded mandatory-usage buffers, five u32 words each.
        let (checked, readback) = unsafe {
            (
                self.gpu.buffer(
                    20,
                    Usage::STORAGE_BUFFER | Usage::INDIRECT_BUFFER | Usage::TRANSFER_SRC,
                    Memory::DEVICE_LOCAL,
                )?,
                self.gpu
                    .buffer(20, Usage::TRANSFER_DST, Memory::HOST_VISIBLE)?,
            )
        };
        // SAFETY: `cmd` records outside rendering, by the precondition.
        // `self.guard` has two bindings and 12 push bytes, matching two buffers
        // and three words. Both are STORAGE_BUFFERs of `self.gpu`, of at most
        // `MAX_BYTES` (64 MiB). Admission checked that the argument slice
        // holds 12 or 16 bytes from `offset`, and the shader reads only those
        // words and writes the five words of `checked`, with one group.
        // The precondition orders earlier writes to the arguments.
        // `checked` is new.
        unsafe {
            record_dispatch(
                &mut self.gpu,
                cmd,
                self.guard,
                &[buffers[s.group], checked],
                &[s.offset as u32 / 4, limit, kind],
                None,
                1,
            )
        }?;
        // SAFETY: guard initialized all five words; consumers are indirect
        // fetch and the error readback. Invalid arguments produce zero work.
        unsafe {
            self.gpu.barrier(
                cmd,
                (Stage::COMPUTE_SHADER, Flags::SHADER_STORAGE_WRITE),
                (
                    Stage::DRAW_INDIRECT | Stage::COPY,
                    Flags::INDIRECT_COMMAND_READ | Flags::TRANSFER_READ,
                ),
            )
        };
        // SAFETY: `cmd` is recording outside rendering, by the precondition.
        // `checked` (TRANSFER_SRC) and `readback` (TRANSFER_DST) are distinct
        // new 20-byte buffers. The barrier above orders the guard's writes
        // before this transfer read.
        unsafe { copy(&mut self.gpu, cmd, checked, 0, readback, 0, 20) };
        guards.push((readback, guard));
        Ok(checked)
    }
    /// Records `schedule.comp` on the words of slice `s` of `buffer`, with the
    /// operation `kind` and `operand` that its push constants select.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `cmd` came from `self.gpu.begin()` and is
    /// recording outside rendering, that `buffer` is the local buffer of the
    /// slice's group in this plan, and that earlier commands accessing it are
    /// synchronized with compute storage reads and writes. If `indirect` is
    /// present, it must be the buffer [`Self::guard`] returned for this slice
    /// in the same commands.
    unsafe fn words(
        &mut self,
        cmd: vk::CommandBuffer,
        buffer: Buffer,
        s: Slice,
        (kind, operand): (u32, u32),
        indirect: Option<Buffer>,
    ) -> Result<(), Error> {
        let groups = s.len.div_ceil(256) as u32;
        // SAFETY: `record_dispatch` needs:
        // - `cmd` recording outside rendering, and synchronized earlier
        //   commands: this function's preconditions.
        // - a pipeline from `self.gpu` matching the buffers and push words:
        //   `self.schedule` has one binding and 16 push bytes.
        // - storage buffers of at most 2^27 bytes: local buffers are
        //   STORAGE_BUFFERs of at most `MAX_BYTES` (64 MiB), the admission
        //   limit.
        // - group limits and in-bounds accesses: admission checked a nonempty
        //   word-aligned slice of at most `MAX_WORD_BYTES` (65535 * 256)
        //   inside the buffer, so `groups` is 1-65535. The shader skips words
        //   past `count`, so `groups` groups of 64 words cover the slice and
        //   stay inside it. An indirect buffer from `guard` holds at most
        //   `groups` groups or zero work, has
        //   INDIRECT_BUFFER usage, and its barrier makes it visible.
        unsafe {
            record_dispatch(
                &mut self.gpu,
                cmd,
                self.schedule,
                &[buffer],
                &[s.offset as u32 / 4, s.len as u32 / 4, kind, operand],
                indirect,
                groups,
            )
        }?;
        Ok(())
    }
}

impl Driver for Vulkan {
    type Batch = Batch;
    fn prepare(&mut self, plan: &Plan) -> Result<Batch, Error> {
        self.gpu.ensure_open()?;
        let id = self.next_batch;
        self.next_batch = id.checked_add(1).ok_or(Error::Capacity)?;
        let start = self.gpu.checkpoint();
        let result = self.record(plan, id);
        // SAFETY: start was captured from this owner immediately before isolated
        // record; new objects depend only on the persistent pool or earlier
        // objects in this batch. No submit has occurred and id is fresh.
        unsafe { self.gpu.seal(start, id) }?;
        if result.is_err() {
            // SAFETY: recording failure happened before any submission.
            unsafe { self.gpu.retire(id) };
        }
        result
    }
    fn submit(&mut self, batch: &mut Batch, value: u64) -> Result<(), SubmitError> {
        self.check_batch(batch).map_err(SubmitError::Rejected)?;
        self.gpu
            .ensure_open()
            .map_err(|e| SubmitError::Rejected(e.into()))?;
        if batch.phase != Phase::Prepared || value <= self.last_submitted {
            return Err(SubmitError::Rejected(Error::Invalid));
        }
        // A cached observed signal is a monotonic completion proof. This check
        // never queries the driver or misclassifies unsubmitted work as accepted.
        if value.saturating_sub(self.observed_complete) > self.max_difference {
            return Err(SubmitError::Rejected(Error::Capacity));
        }
        // SAFETY: record validated the bounded operations and complete barriers;
        // all commands are executable and uniquely owned by the sealed batch.
        // Core assigns strictly increasing values within max_difference.
        match unsafe { self.gpu.enqueue(&batch.commands, value) } {
            Ok(()) => {
                batch.phase = Phase::Submitted(value);
                self.last_submitted = value;
                Ok(())
            }
            Err(
                e @ crate::Error::Vulkan(
                    vk::Result::ERROR_OUT_OF_DEVICE_MEMORY | vk::Result::ERROR_OUT_OF_HOST_MEMORY,
                ),
            ) => Err(SubmitError::Rejected(e.into())),
            Err(crate::Error::Vulkan(vk::Result::ERROR_DEVICE_LOST)) => {
                batch.phase = Phase::Unknown;
                Err(SubmitError::Unknown(Error::DeviceLost))
            }
            Err(e) => {
                batch.phase = Phase::Unknown;
                Err(SubmitError::Unknown(e.into()))
            }
        }
    }
    fn completed(&mut self) -> Result<u64, Error> {
        self.check()?;
        let completed = self.gpu.completed()?;
        self.observed_complete = completed;
        Ok(self.observed_complete)
    }
    fn readback(&mut self, batch: &mut Batch) -> Result<Vec<Vec<u8>>, Error> {
        self.complete_batch(batch, false)?;
        self.check()?;
        for &(guard, kind) in &batch.guards {
            // SAFETY: Core observed the batch's final ALL_COMMANDS signal; all
            // 20 bytes were initialized, copied and made available to HOST.
            let bytes = unsafe { self.gpu.download(guard) }?;
            if kind == Guard::Residency {
                match u32::from_le_bytes(bytes[16..20].try_into().map_err(|_| Error::Invalid)?) {
                    0 => {}
                    1 => return Err(Error::InvalidGuestAddress),
                    2 => return Err(Error::GuestPermission),
                    3 => return Err(Error::GuestAlignment),
                    4 => return Err(Error::TraversalLimit),
                    6 => return Err(Error::NoHit),
                    7 => return Err(Error::TraversalDepth),
                    _ => return Err(Error::Invalid),
                }
            }
            if bytes[16..20] != [0; 4] {
                return Err(if kind == Guard::Guest {
                    Error::GuestGroups
                } else {
                    Error::Invalid
                });
            }
        }
        for &control in &batch.statuses {
            // SAFETY: the same completion proof; the upload initialized the
            // buffer, and the launch's barrier made its writes available to
            // HOST before the batch's final signal.
            let bytes = unsafe { self.gpu.download(control) }?;
            let word = Interface::STATUS_WORD as usize * 4;
            let status = bytes
                .get(word..word + 4)
                .and_then(|w| w.first_chunk::<4>())
                .map(|w| u32::from_le_bytes(*w))
                .ok_or(Error::Invalid)?;
            if status != 0 {
                return Err(Error::GuestStatus(status));
            }
        }
        batch
            .readbacks
            .iter()
            .map(|&buffer| match buffer {
                // SAFETY: same completion proof; full initialized buffer copy and
                // host barrier precede that signal. No later batch uses this buffer.
                Some(buffer) => unsafe { self.gpu.download(buffer) }.map_err(Error::from),
                // Nothing is published from a group without output.
                None => Ok(Vec::new()),
            })
            .collect()
    }
    fn retire(&mut self, batch: Batch) -> Result<(), Error> {
        self.complete_batch(&batch, true)?;
        // SAFETY: Core calls only before submission or after proven completion.
        unsafe { self.gpu.retire(batch.id) };
        self.check()
    }
    fn finish(&mut self) -> Result<(), Error> {
        self.gpu.finish()?;
        self.closed = true;
        self.check()
    }
    fn max_difference(&self) -> u64 {
        self.max_difference
    }
}

fn scope(access: Access) -> (Stage, Flags) {
    match access {
        Access::FillWrite => (Stage::CLEAR, Flags::TRANSFER_WRITE),
        Access::CopyRead => (Stage::COPY, Flags::TRANSFER_READ),
        Access::CopyWrite | Access::ImageCopyWrite => (Stage::COPY, Flags::TRANSFER_WRITE),
        Access::ComputeReadWrite => (
            Stage::COMPUTE_SHADER,
            Flags::SHADER_STORAGE_READ | Flags::SHADER_STORAGE_WRITE,
        ),
        Access::VertexRead => (Stage::VERTEX_ATTRIBUTE_INPUT, Flags::VERTEX_ATTRIBUTE_READ),
        Access::UpdateWrite => (Stage::ALL_TRANSFER, Flags::TRANSFER_WRITE),
        Access::GraphicsReadWrite => (
            Stage::VERTEX_SHADER | Stage::FRAGMENT_SHADER,
            Flags::SHADER_STORAGE_READ | Flags::SHADER_STORAGE_WRITE,
        ),
        Access::IndexRead => (Stage::INDEX_INPUT, Flags::INDEX_READ),
        // Only a mesh draw has it, and `Scheduler::submit_guest` admits
        // one only with `meshShader` enabled.
        Access::MeshReadWrite => (
            Stage::MESH_SHADER_EXT | Stage::FRAGMENT_SHADER,
            Flags::SHADER_STORAGE_READ | Flags::SHADER_STORAGE_WRITE,
        ),
        Access::IndirectRead => (
            Stage::COMPUTE_SHADER | Stage::DRAW_INDIRECT,
            Flags::SHADER_STORAGE_READ | Flags::INDIRECT_COMMAND_READ,
        ),
    }
}
/// Ends recording of `commands`.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on `gpu` and
/// is recording outside rendering, with no active query.
pub(crate) unsafe fn end(gpu: &mut Gpu, commands: vk::CommandBuffer) -> Result<(), Error> {
    // SAFETY: `vkEndCommandBuffer` needs a command buffer in the recording state,
    // outside rendering and queries, and exclusive access to its pool. The
    // preconditions give the first two, and `&mut Gpu` the last, as `begin`
    // allocates from a pool private to `gpu`.
    unsafe { gpu.device().end_command_buffer(commands) }.map_err(crate::Error::from)?;
    Ok(())
}
/// Records a copy of `len` bytes from `source` to `target`.
///
/// # Safety
///
/// The caller must ensure that:
/// - `cmd` came from [`Gpu::begin`] on `gpu` and is recording outside
///   rendering;
/// - `source` and `target` came from [`Gpu::buffer`] on `gpu`, with
///   `TRANSFER_SRC` and `TRANSFER_DST` usage respectively;
/// - `len` is not zero, and `source_offset..source_offset + len` and
///   `target_offset..target_offset + len` lie inside the respective buffer
///   and do not overlap if both are the same buffer;
/// - earlier commands that access these ranges are synchronized with transfer
///   reads of the source and transfer writes of the target, unless the
///   commands are never submitted.
pub(crate) unsafe fn copy(
    gpu: &mut Gpu,
    cmd: vk::CommandBuffer,
    source: Buffer,
    source_offset: usize,
    target: Buffer,
    target_offset: usize,
    len: usize,
) {
    let regions = [vk::BufferCopy::default()
        .src_offset(source_offset as u64)
        .dst_offset(target_offset as u64)
        .size(len as u64)];
    // SAFETY: `vkCmdCopyBuffer` needs a recording command buffer outside
    // rendering whose family supports transfers, exclusive access to its pool,
    // live bound buffers with transfer source and destination usage, and
    // non-empty, in-bounds, non-overlapping regions. The preconditions give all
    // of these except exclusive access, which `&mut Gpu` gives; `begin` says
    // the family supports transfers. The synchronization precondition prevents
    // a data hazard. `regions` outlives the call.
    unsafe {
        gpu.device()
            .cmd_copy_buffer(cmd, source.handle, target.handle, &regions)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{FAULT, Fault, fault_count};
    #[test]
    #[ignore = "requires Vulkan and synchronization validation; quarantine until exit"]
    fn invalid_timeline_samples_never_authorize_retirement() {
        // Also reject a plausible injected value: it cannot prove native completion.
        for sample in [0, 2, 1] {
            let mut d = Vulkan::new(0).unwrap();
            let mut batch = d.prepare(&Plan::test_transform()).unwrap();
            assert!(d.submit(&mut batch, 1).is_ok());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while d.completed().unwrap() < 1 {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            FAULT.set(Some(Fault::Counter(sample)));
            assert_eq!(d.completed(), Err(Error::CompletionUnknown));
            assert_eq!(d.finish(), Err(Error::CompletionUnknown));
            assert!(!d.gpu.is_idle());
            assert!(d.messages().is_empty());
            crate::gpu::LEAKED.set(false);
            drop(d);
            assert!(crate::gpu::LEAKED.get());
        }
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn mapping_failure_unmaps_before_upload_and_readback_retry() {
        let mut d = Vulkan::new(0).unwrap();
        // SAFETY: bounded nonzero buffer size and supported transfer usage.
        let buffer =
            unsafe { d.gpu.buffer(64, Usage::TRANSFER_SRC, Memory::HOST_VISIBLE) }.unwrap();
        FAULT.set(Some(Fault::Nth { at: 1, count: 0 }));
        // SAFETY: same still-live buffer, unchanged metadata, unmapped, no work;
        // this exact 64-byte Rust input does not alias its host mapping.
        assert!(unsafe { d.gpu.upload(buffer, &[3; 64]) }.is_err());
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        // SAFETY: failed upload's mapping guard unmapped before returning.
        unsafe { d.gpu.upload(buffer, &[3; 64]) }.unwrap();
        let mut batch = d.prepare(&Plan::test_transform()).unwrap();
        assert!(d.submit(&mut batch, 1).is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while d.completed().unwrap() < 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        FAULT.set(Some(Fault::Nth { at: 1, count: 0 }));
        assert!(d.readback(&mut batch).is_err());
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        let data = d.readback(&mut batch).unwrap();
        let expected: Vec<_> = (0..16u32)
            .flat_map(|i| (i ^ 0xa5a5a5a5).to_le_bytes())
            .collect();
        assert_eq!(data, vec![expected]);
        d.retire(batch).unwrap();
        d.finish().unwrap();
        assert!(d.messages().is_empty());
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn submission_uses_cached_completion_until_explicit_poll() {
        let mut d = Vulkan::new(0).unwrap();
        d.max_difference = 1;
        let mut first = d.prepare(&Plan::test_transform()).unwrap();
        assert!(d.submit(&mut first, 1).is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Bypass only the driver cache to prove the GPU really is complete.
        while d.gpu.completed().unwrap() < 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut second = d.prepare(&Plan::test_transform()).unwrap();
        assert!(matches!(
            d.submit(&mut second, 2),
            Err(SubmitError::Rejected(Error::Capacity))
        ));
        assert_eq!(d.completed().unwrap(), 1);
        assert!(d.submit(&mut second, 2).is_ok());
        while d.completed().unwrap() < 2 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        d.retire(first).unwrap();
        d.retire(second).unwrap();
        d.finish().unwrap();
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn closed_driver_and_gpu_reject_safe_use_without_native_access() {
        let mut d = Vulkan::new(0).unwrap();
        d.finish().unwrap();
        d.finish().unwrap();
        assert!(matches!(
            d.prepare(&Plan::test_transform()),
            Err(Error::Vulkan(crate::Error::InvalidState))
        ));
        assert_eq!(d.gpu.begin(), Err(crate::Error::InvalidState));
        assert_eq!(d.gpu.semaphore(), Err(crate::Error::InvalidState));
        use std::panic::{AssertUnwindSafe, catch_unwind};
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = d.gpu.context();
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = d.gpu.device();
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = d.gpu.queue();
            }))
            .is_err()
        );
        assert!(d.messages().is_empty());
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn unknown_work_cannot_be_cleared_by_an_unrelated_timeline() {
        let mut d = Vulkan::new(0).unwrap();
        crate::gpu::LEAKED.set(false);
        d.gpu.mark_unknown();
        assert_eq!(d.gpu.completed(), Err(crate::Error::CompletionUnknown));
        assert_eq!(d.gpu.finish(), Err(crate::Error::CompletionUnknown));
        assert_eq!(d.gpu.begin(), Err(crate::Error::CompletionUnknown));
        assert!(!d.gpu.is_idle());
        let messages = d.messages.clone();
        drop(d);
        assert!(crate::gpu::LEAKED.get());
        assert!(messages.is_empty());
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn batches_require_their_owner_and_observed_completion() {
        let mut a = Vulkan::new(0).unwrap();
        let mut b = Vulkan::new(0).unwrap();
        let mut batch = a.prepare(&Plan::test_transform()).unwrap();
        assert!(matches!(
            b.submit(&mut batch, 1),
            Err(SubmitError::Rejected(Error::Invalid))
        ));
        assert_eq!(b.readback(&mut batch), Err(Error::Invalid));
        assert_eq!(a.readback(&mut batch), Err(Error::CompletionUnknown));
        let before = a.retained_objects();
        assert_eq!(b.retire(batch), Err(Error::Invalid));
        assert_eq!(a.retained_objects(), before);
        // A future completion proof must be observed, not inferred from a batch
        // merely carrying Submitted. No work exists at this future timeline value.
        let mut future = a.prepare(&Plan::test_transform()).unwrap();
        future.phase = Phase::Submitted(1);
        assert_eq!(a.readback(&mut future), Err(Error::CompletionUnknown));
        let retained = a.retained_objects();
        assert_eq!(a.retire(future), Err(Error::CompletionUnknown));
        assert_eq!(a.retained_objects(), retained);
        let mut valid = b.prepare(&Plan::test_transform()).unwrap();
        assert!(matches!(
            b.submit(&mut valid, 0),
            Err(SubmitError::Rejected(Error::Invalid))
        ));
        assert!(b.submit(&mut valid, 1).is_ok());
        assert!(matches!(
            b.submit(&mut valid, 2),
            Err(SubmitError::Rejected(Error::Invalid))
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while b.completed().unwrap() < 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let data = b.readback(&mut valid).unwrap();
        let expected: Vec<_> = (0..16u32)
            .flat_map(|i| (i ^ 0xa5a5a5a5).to_le_bytes())
            .collect();
        assert_eq!(data, vec![expected]);
        b.retire(valid).unwrap();
        assert_eq!(b.retained_objects(), 0);
        a.finish().unwrap();
        b.finish().unwrap();
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn invalidate_failure_after_gpu_completion_closes_memory_and_retires() {
        use crate::schedule::{Binding, Core};
        use nw_memory::{ByteRange, GuestVa, Memory, Protection};
        let m = Memory::new(64);
        let b = m.allocate(64).unwrap();
        let r = ByteRange::new(GuestVa(0), 64).unwrap();
        let mapping = m.map(r, b, 0, Protection::ReadWrite).unwrap();
        let mut core = Core::new(Vulkan::new(0).unwrap(), m.clone(), 2, 4096).unwrap();
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        core.submit(
            &[Binding {
                mapping,
                range: r,
                write: true,
            }],
            &[Operation::Transform { words: 0 }],
        )
        .unwrap();
        FAULT.set(Some(Fault::Nth { at: 1, count: 0 }));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Err(e) = core.poll() {
                assert_eq!(
                    e,
                    Error::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into())
                );
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        assert_eq!(m.pending_operations(), Ok(0));
        assert!(matches!(
            m.try_lease_read(mapping),
            Err(nw_memory::Error::Shutdown)
        ));
    }
    fn slice(group: usize, len: usize) -> Slice {
        Slice {
            group,
            offset: 0,
            len,
            write: true,
        }
    }
    /// One in-place transform of a 64-byte output group.
    fn transform_plan() -> Plan {
        Plan::test_operations(
            &[64],
            vec![slice(0, 64)],
            vec![Operation::Transform { words: 0 }],
        )
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn pipelines_are_created_once_per_device_not_per_operation() {
        let mut driver = Vulkan::new(0).unwrap();
        let retained = |driver: &mut Vulkan, count| {
            let mut operations = vec![Operation::Transform { words: 0 }; count];
            operations.extend(vec![
                Operation::Draw {
                    vertices: 1,
                    target: 2,
                    arguments: None,
                };
                count
            ]);
            let p = Plan::test_operations(
                &[64, 16384],
                vec![slice(0, 64), slice(0, 24), slice(1, 16384)],
                operations,
            );
            let batch = driver.prepare(&p).unwrap();
            let objects = driver.retained_objects();
            driver.retire(batch).unwrap();
            objects
        };
        let one = retained(&mut driver, 1);
        // Each transform adds a command buffer and descriptor pool; each draw
        // adds a command buffer, image, memory and view. Pipelines stay fixed.
        for count in [8, 64] {
            assert_eq!(retained(&mut driver, count) - one, (count - 1) * 6);
        }
        driver.finish().unwrap();
        assert!(driver.messages().is_empty(), "{:?}", driver.messages());
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn only_output_groups_get_a_readback() {
        let mut driver = Vulkan::new(0).unwrap();
        let prepare = |driver: &mut Vulkan, input_writes| {
            let input = Slice {
                write: input_writes,
                ..slice(1, 64)
            };
            let operations = vec![Operation::Copy {
                source: 1,
                target: 0,
            }];
            let batch = driver
                .prepare(&Plan::test_operations(
                    &[64, 64],
                    vec![slice(0, 64), input],
                    operations,
                ))
                .unwrap();
            let objects = driver.retained_objects();
            (batch, objects)
        };
        let (batch, both) = prepare(&mut driver, true);
        driver.retire(batch).unwrap();
        let (mut batch, one) = prepare(&mut driver, false);
        // The read-only input has no readback buffer or memory.
        assert_eq!(both - one, 2);
        assert_eq!(batch.readbacks.iter().flatten().count(), 1);
        // Value 1 is the first on this timeline.
        assert!(driver.submit(&mut batch, 1).is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while driver.completed().unwrap() < 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let bytes = driver.readback(&mut batch).unwrap();
        assert_eq!(bytes, [vec![0; 64], Vec::new()]);
        driver.retire(batch).unwrap();
        driver.finish().unwrap();
        assert!(driver.messages().is_empty(), "{:?}", driver.messages());
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn an_unknown_submission_outcome_is_never_declared_idle() {
        let mut driver = Vulkan::new(0).unwrap();
        let mut batch = driver.prepare(&transform_plan()).unwrap();
        // The work is submitted, but its outcome is reported as unknown.
        FAULT.set(Some(Fault::Nth { at: 1, count: 0 }));
        let result = driver.submit(&mut batch, 1);
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        assert!(matches!(result, Err(SubmitError::Unknown(_))));
        // A real submission occurred, but no counter sample may clear quarantine.
        assert_eq!(driver.completed(), Err(Error::CompletionUnknown));
        assert_eq!(driver.finish(), Err(Error::CompletionUnknown));
        assert!(driver.retained_objects() > 0);
        assert!(driver.messages().is_empty(), "{:?}", driver.messages());
        // Dropping leaks the quarantined device instead of destroying it.
        drop(driver);
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn a_reused_batch_id_is_an_error_that_keeps_both_owners() {
        let mut driver = Vulkan::new(0).unwrap();
        let batch = driver.prepare(&transform_plan()).unwrap();
        let retained = driver.retained_objects();
        let start = driver.gpu.checkpoint();
        driver.gpu.begin().unwrap();
        assert_eq!(
            // SAFETY: exact checkpoint before isolated recording, no submission;
            // duplicate id is explicitly supported and leaves ownership unchanged.
            unsafe { driver.gpu.seal(start, batch.id) },
            Err(crate::Error::DuplicateBatch)
        );
        // The new command buffer stays with the device; the batch is unchanged.
        assert_eq!(driver.gpu.checkpoint(), start + 1);
        assert_eq!(driver.retained_objects(), retained);
        driver.next_batch = batch.id;
        assert!(driver.prepare(&transform_plan()).is_err());
        assert_eq!(driver.retained_objects(), retained);
        driver.retire(batch).unwrap();
        assert_eq!(driver.retained_objects(), 0);
        driver.finish().unwrap();
        assert!(driver.messages().is_empty(), "{:?}", driver.messages());
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn every_prepare_failure_destroys_partial_resources_before_success() {
        let plan = Plan::test_transform();
        let mut driver = Vulkan::new(0).unwrap();
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        let batch = driver.prepare(&plan).unwrap();
        let count = fault_count();
        driver.retire(batch).unwrap();
        assert!(count >= 6);
        for at in 1..=count {
            FAULT.set(Some(Fault::Nth { at, count: 0 }));
            assert!(driver.prepare(&plan).is_err(), "checkpoint {at}");
            FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
            assert_eq!(driver.retained_objects(), 0, "checkpoint {at}");
            assert!(driver.messages().is_empty(), "{:?}", driver.messages());
        }
        driver.finish().unwrap();
        eprintln!("actual Vulkan preparation failure checkpoints={count}");
    }

    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn first_access_prepare_failures_retire_atlas_table_and_allocations() {
        let plan = Plan::test_walk();
        let mut driver = Vulkan::new(0).unwrap();
        FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
        let batch = driver.prepare(&plan).unwrap();
        let count = fault_count();
        driver.retire(batch).unwrap();
        assert_eq!(count, 11);
        for at in 1..=count {
            FAULT.set(Some(Fault::Nth { at, count: 0 }));
            assert!(driver.prepare(&plan).is_err(), "checkpoint {at}");
            FAULT.set(Some(Fault::Nth { at: 0, count: 0 }));
            assert_eq!(driver.retained_objects(), 0);
            assert_eq!(driver.allocation_usage().allocated_bytes, 0);
            assert_eq!(driver.allocation_usage().allocations, 0);
            assert!(driver.messages().is_empty(), "{:?}", driver.messages());
        }
        driver.finish().unwrap();
        eprintln!("first-access actual preparation failure checkpoints={count}");
    }
}
