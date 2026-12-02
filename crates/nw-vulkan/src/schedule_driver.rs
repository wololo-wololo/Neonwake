//! Vulkan-only boundary for the safe scheduler. All child resources are retained
//! by Gpu, including during partial construction and unknown completion.
use crate::schedule::{Access, Driver, Error, Operation, Plan, SubmitError, WordOp};
use crate::{
    Context,
    gpu::{Buffer, Gpu, Object},
    messages::Messages,
};
use ash::vk;
use std::sync::Arc;
use vk::{
    AccessFlags2 as Flags, BufferUsageFlags as Usage, MemoryPropertyFlags as Memory,
    PipelineStageFlags2 as Stage,
};

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0,0)) };
}
/// Deterministic test-only resource failure; no environment-controlled behavior.
pub(crate) fn checkpoint() -> Result<(), crate::Error> {
    #[cfg(test)]
    {
        FAULT.with(|f| {
            let (at, count) = f.get();
            f.set((at, count + 1));
            if at != 0 && at == count + 1 {
                Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into())
            } else {
                Ok(())
            }
        })
    }
    #[cfg(not(test))]
    Ok(())
}

pub(crate) struct Vulkan {
    gpu: Gpu,
    owner: Arc<()>,
    closed: bool,
    last_submitted: u64,
    observed_complete: u64,
    next_batch: u64,
    messages: Messages,
    max_difference: u64,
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
    readbacks: Vec<Buffer>,
    guards: Vec<(Buffer, bool)>,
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
        // SAFETY: profile checks every enabled feature; family supports graphics
        // and compute and belongs to the physical device from this context.
        let gpu = unsafe { Gpu::new(context, physical, family, &[]) }?;
        Ok(Self {
            gpu,
            owner: Arc::new(()),
            closed: false,
            last_submitted: 0,
            observed_complete: 0,
            next_batch: 1,
            messages,
            max_difference: timeline.max_timeline_semaphore_value_difference,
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
        for bytes in plan.inputs() {
            let usage = Usage::TRANSFER_DST
                | Usage::TRANSFER_SRC
                | Usage::STORAGE_BUFFER
                | Usage::VERTEX_BUFFER
                | Usage::INDIRECT_BUFFER;
            // SAFETY: bounded nonempty word-aligned sizes, mandatory usages.
            let (source, local, readback) = unsafe {
                (
                    self.gpu
                        .buffer(bytes.len(), Usage::TRANSFER_SRC, Memory::HOST_VISIBLE)?,
                    self.gpu.buffer(bytes.len(), usage, Memory::DEVICE_LOCAL)?,
                    self.gpu
                        .buffer(bytes.len(), Usage::TRANSFER_DST, Memory::HOST_VISIBLE)?,
                )
            };
            // SAFETY: new unmapped host-visible source; exact input length and no
            // pending use. Flush occurs before queue submission.
            unsafe { self.gpu.upload(source, bytes) }?;
            copy(&mut self.gpu, upload, source, 0, local, 0, bytes.len());
            uploads.push(source);
            buffers.push(local);
            readbacks.push(readback);
        }
        end(&mut self.gpu, upload)?;
        commands.push(upload);
        let mut guards = Vec::new();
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
                        copy(&mut self.gpu, cmd, buffer, 0, arena, offset, bytes.len());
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
                    compute_shader(
                        &mut self.gpu,
                        cmd,
                        &[arena, addresses, buffers[out.group], checked],
                        &[
                            root as u32,
                            (root >> 32) as u32,
                            selector,
                            max_steps,
                            (out.offset / 4) as u32,
                            (table.words.len() / 8) as u32,
                        ],
                        None,
                        1,
                        include_bytes!("../shaders/residency.comp.spv"),
                    )?;
                    // SAFETY: the single invocation initializes all guard words before readback.
                    unsafe {
                        self.gpu.barrier(
                            cmd,
                            (Stage::COMPUTE_SHADER, Flags::SHADER_STORAGE_WRITE),
                            (Stage::COPY, Flags::TRANSFER_READ),
                        )
                    };
                    copy(&mut self.gpu, cmd, checked, 0, error_readback, 0, 20);
                    guards.push((error_readback, true));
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
                    let s = plan.slices()[words];
                    let (kind, operand) = match op {
                        WordOp::Add(v) => (1, v),
                        WordOp::Xor(v) => (2, v),
                        WordOp::Mul(v) => (3, v),
                    };
                    compute(
                        &mut self.gpu,
                        cmd,
                        &[buffers[s.group]],
                        &[s.offset as u32 / 4, s.len as u32 / 4, kind, operand],
                        None,
                        s.len.div_ceil(256) as u32,
                        false,
                    )?;
                }
                Operation::Transform { words } => {
                    let s = plan.slices()[words];
                    compute(
                        &mut self.gpu,
                        cmd,
                        &[buffers[s.group]],
                        &[s.offset as u32 / 4, s.len as u32 / 4, 0, 0],
                        None,
                        s.len.div_ceil(256) as u32,
                        false,
                    )?;
                }
                Operation::Copy { source, target } => {
                    let (s, t) = (plan.slices()[source], plan.slices()[target]);
                    copy(
                        &mut self.gpu,
                        cmd,
                        buffers[s.group],
                        s.offset,
                        buffers[t.group],
                        t.offset,
                        s.len,
                    );
                }
                Operation::Draw {
                    vertices,
                    target,
                    arguments,
                } => {
                    let (v, t) = (plan.slices()[vertices], plan.slices()[target]);
                    let args = if let Some(a) = arguments {
                        Some(self.guard(plan, &buffers, a, cmd, (true, 3), &mut guards)?)
                    } else {
                        None
                    };
                    // SAFETY: checked slices contain six f32 vertices and one
                    // 64x64 image. The GPU guard bounds indirect vertex fetches;
                    // dependencies make vertex data and arguments visible.
                    unsafe {
                        crate::check::record_draw(
                            &mut self.gpu,
                            cmd,
                            buffers[t.group],
                            t.offset as u64,
                            Some((buffers[v.group], v.offset as u64)),
                            args,
                        )
                    }?;
                }
                Operation::DispatchIndirect { words, arguments } => {
                    let s = plan.slices()[words];
                    let args = self.guard(
                        plan,
                        &buffers,
                        arguments,
                        cmd,
                        (false, s.len.div_ceil(256) as u32),
                        &mut guards,
                    )?;
                    compute(
                        &mut self.gpu,
                        cmd,
                        &[buffers[s.group]],
                        &[s.offset as u32 / 4, s.len as u32 / 4, 0, 0],
                        Some(args),
                        0,
                        false,
                    )?;
                }
            }
            end(&mut self.gpu, cmd)?;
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
            copy(&mut self.gpu, cmd, source, 0, target, 0, source.size);
        }
        // SAFETY: every readback was written by a transfer or the guard's copy.
        unsafe {
            self.gpu.barrier(
                cmd,
                (Stage::COPY, Flags::TRANSFER_WRITE),
                (Stage::HOST, Flags::HOST_READ),
            )
        };
        end(&mut self.gpu, cmd)?;
        commands.push(cmd);
        self.check()?;
        Ok(Batch {
            owner: self.owner.clone(),
            phase: Phase::Prepared,
            id,
            commands,
            readbacks,
            guards,
        })
    }
    fn guard(
        &mut self,
        plan: &Plan,
        buffers: &[Buffer],
        binding: usize,
        cmd: vk::CommandBuffer,
        mode: (bool, u32),
        guards: &mut Vec<(Buffer, bool)>,
    ) -> Result<Buffer, Error> {
        let (draw, limit) = mode;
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
        compute(
            &mut self.gpu,
            cmd,
            &[buffers[s.group], checked],
            &[s.offset as u32 / 4, limit, u32::from(draw)],
            None,
            1,
            true,
        )?;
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
        copy(&mut self.gpu, cmd, checked, 0, readback, 0, 20);
        guards.push((readback, false));
        Ok(checked)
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
        unsafe { self.gpu.seal(start, id) };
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
        self.observed_complete = self.observed_complete.max(completed);
        Ok(self.observed_complete)
    }
    fn readback(&mut self, batch: &mut Batch) -> Result<Vec<Vec<u8>>, Error> {
        self.complete_batch(batch, false)?;
        self.check()?;
        for &(guard, residency) in &batch.guards {
            // SAFETY: Core observed the batch's final ALL_COMMANDS signal; all
            // 20 bytes were initialized, copied and made available to HOST.
            let bytes = unsafe { self.gpu.download(guard) }?;
            if residency {
                match u32::from_le_bytes(bytes[16..20].try_into().map_err(|_| Error::Invalid)?) {
                    0 => {}
                    1 => return Err(Error::InvalidGuestAddress),
                    2 => return Err(Error::GuestPermission),
                    3 => return Err(Error::GuestAlignment),
                    4 => return Err(Error::TraversalLimit),
                    6 => return Err(Error::NoHit),
                    _ => return Err(Error::Invalid),
                }
            }
            if bytes[16..20] != [0; 4] {
                return Err(Error::Invalid);
            }
        }
        batch
            .readbacks
            .iter()
            .map(|&buffer| {
                // SAFETY: same completion proof; full initialized buffer copy and
                // host barrier precede that signal. No later batch uses this buffer.
                unsafe { self.gpu.download(buffer) }.map_err(Error::from)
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
        Access::IndirectRead => (
            Stage::COMPUTE_SHADER | Stage::DRAW_INDIRECT,
            Flags::SHADER_STORAGE_READ | Flags::INDIRECT_COMMAND_READ,
        ),
    }
}
fn end(gpu: &mut Gpu, commands: vk::CommandBuffer) -> Result<(), Error> {
    // SAFETY: this module only calls end on its own recording commands outside
    // rendering, with exclusive access to their owned pool.
    unsafe { gpu.device().end_command_buffer(commands) }.map_err(crate::Error::from)?;
    Ok(())
}
fn copy(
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
    // SAFETY: callers provide owned buffers with transfer usages and validated
    // aligned, non-overlapping extents; command is recording outside rendering.
    // Admission/recording supplies producer and consumer dependencies.
    unsafe {
        gpu.device()
            .cmd_copy_buffer(cmd, source.handle, target.handle, &regions)
    };
}

fn compute(
    gpu: &mut Gpu,
    cmd: vk::CommandBuffer,
    buffers: &[Buffer],
    push: &[u32],
    indirect: Option<Buffer>,
    groups: u32,
    guard: bool,
) -> Result<(), Error> {
    compute_shader(
        gpu,
        cmd,
        buffers,
        push,
        indirect,
        groups,
        if guard {
            include_bytes!("../shaders/guard.comp.spv")
        } else {
            include_bytes!("../shaders/schedule.comp.spv")
        },
    )
}
fn compute_shader(
    gpu: &mut Gpu,
    cmd: vk::CommandBuffer,
    buffers: &[Buffer],
    push: &[u32],
    indirect: Option<Buffer>,
    groups: u32,
    shader_bytes: &[u8],
) -> Result<(), Error> {
    let bindings: Vec<_> = buffers
        .iter()
        .enumerate()
        .map(|(i, _)| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i as u32)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        })
        .collect();
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: at most four mandatory storage-buffer bindings, live device.
    let set_layout = unsafe { gpu.device().create_descriptor_set_layout(&info, None) }
        .map_err(crate::Error::from)?;
    // SAFETY: new uniquely owned child.
    unsafe { gpu.own(Object::SetLayout(set_layout)) };
    checkpoint()?;
    let layouts = [set_layout];
    let ranges = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::COMPUTE)
        .size((push.len() * 4) as u32)];
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&layouts)
        .push_constant_ranges(&ranges);
    // SAFETY: owned live layout, nonempty <=24-byte aligned push range.
    let layout =
        unsafe { gpu.device().create_pipeline_layout(&info, None) }.map_err(crate::Error::from)?;
    // SAFETY: new child, all parents are owned.
    unsafe { gpu.own(Object::PipelineLayout(layout)) };
    checkpoint()?;
    let sizes = [vk::DescriptorPoolSize::default()
        .ty(vk::DescriptorType::STORAGE_BUFFER)
        .descriptor_count(buffers.len() as u32)];
    let info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(1)
        .pool_sizes(&sizes);
    // SAFETY: nonzero counts, live device and unique pool.
    let pool =
        unsafe { gpu.device().create_descriptor_pool(&info, None) }.map_err(crate::Error::from)?;
    // SAFETY: new uniquely owned child.
    unsafe { gpu.own(Object::DescriptorPool(pool)) };
    checkpoint()?;
    let info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&layouts);
    // SAFETY: new pool has capacity for exactly this compatible set.
    let set =
        unsafe { gpu.device().allocate_descriptor_sets(&info) }.map_err(crate::Error::from)?[0];
    let infos: Vec<_> = buffers
        .iter()
        .map(|b| {
            vk::DescriptorBufferInfo::default()
                .buffer(b.handle)
                .range(b.size as u64)
        })
        .collect();
    let writes: Vec<_> = infos
        .iter()
        .enumerate()
        .map(|(i, b)| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(i as u32)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(std::slice::from_ref(b))
        })
        .collect();
    // SAFETY: new unused descriptors, valid owned bound storage buffers, offset
    // zero and <=8MiB ranges within mandatory storage-buffer limits.
    unsafe { gpu.device().update_descriptor_sets(&writes, &[]) };
    checkpoint()?;
    // SAFETY: authored SPIR-V built for Vulkan 1.3 with basic Shader capability;
    // the known layouts and push ranges above match the chosen shader.
    let shader = unsafe { crate::check::shader(gpu, shader_bytes) }?;
    let infos = [vk::ComputePipelineCreateInfo::default()
        .layout(layout)
        .stage(
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(shader)
                .name(c"main"),
        )];
    // SAFETY: matching owned shader/layout and supported workgroup size.
    let pipeline = crate::check::single(unsafe {
        gpu.device()
            .create_compute_pipelines(vk::PipelineCache::null(), &infos, None)
    })?;
    // SAFETY: new pipeline with owned parents.
    unsafe { gpu.own(Object::Pipeline(pipeline)) };
    checkpoint()?;
    let bytes: Vec<_> = push.iter().flat_map(|w| w.to_ne_bytes()).collect();
    // SAFETY: command is recording outside rendering; all bound objects match.
    // Authored shader checks the element count. Direct counts <=32768; indirect
    // counts passed through the guard, which writes zero work on invalid input.
    // Push ranges match exact aligned byte lengths, and dependencies are emitted
    // before callers enter this helper. All objects stay owned until retirement.
    unsafe {
        gpu.device()
            .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
        gpu.device().cmd_bind_descriptor_sets(
            cmd,
            vk::PipelineBindPoint::COMPUTE,
            layout,
            0,
            &[set],
            &[],
        );
        gpu.device()
            .cmd_push_constants(cmd, layout, vk::ShaderStageFlags::COMPUTE, 0, &bytes);
        if let Some(args) = indirect {
            gpu.device().cmd_dispatch_indirect(cmd, args.handle, 0);
        } else {
            gpu.device().cmd_dispatch(cmd, groups, 1, 1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn mapping_failure_unmaps_before_upload_and_readback_retry() {
        let mut d = Vulkan::new(0).unwrap();
        // SAFETY: bounded nonzero buffer size and supported transfer usage.
        let buffer =
            unsafe { d.gpu.buffer(64, Usage::TRANSFER_SRC, Memory::HOST_VISIBLE) }.unwrap();
        FAULT.set((1, 0));
        // SAFETY: same still-live buffer, unchanged metadata, unmapped, no work;
        // this exact 64-byte Rust input does not alias its host mapping.
        assert!(unsafe { d.gpu.upload(buffer, &[3; 64]) }.is_err());
        FAULT.set((0, 0));
        // SAFETY: failed upload's mapping guard unmapped before returning.
        unsafe { d.gpu.upload(buffer, &[3; 64]) }.unwrap();
        let mut batch = d.prepare(&Plan::test_transform()).unwrap();
        assert!(d.submit(&mut batch, 1).is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while d.completed().unwrap() < 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        FAULT.set((1, 0));
        assert!(d.readback(&mut batch).is_err());
        FAULT.set((0, 0));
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
        FAULT.set((0, 0));
        core.submit(
            &[Binding {
                mapping,
                range: r,
                write: true,
            }],
            &[Operation::Transform { words: 0 }],
        )
        .unwrap();
        FAULT.set((1, 0));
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
        FAULT.set((0, 0));
        assert_eq!(m.pending_operations(), Ok(0));
        assert!(matches!(
            m.try_lease_read(mapping),
            Err(nw_memory::Error::Shutdown)
        ));
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn every_prepare_failure_destroys_partial_resources_before_success() {
        let plan = Plan::test_transform();
        let mut driver = Vulkan::new(0).unwrap();
        FAULT.set((0, 0));
        let batch = driver.prepare(&plan).unwrap();
        let count = FAULT.get().1;
        driver.retire(batch).unwrap();
        assert!(count >= 9);
        for at in 1..=count {
            FAULT.set((at, 0));
            assert!(driver.prepare(&plan).is_err(), "checkpoint {at}");
            FAULT.set((0, 0));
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
        FAULT.set((0, 0));
        let batch = driver.prepare(&plan).unwrap();
        let count = FAULT.get().1;
        driver.retire(batch).unwrap();
        assert!(count >= 14);
        for at in 1..=count {
            FAULT.set((at, 0));
            assert!(driver.prepare(&plan).is_err(), "checkpoint {at}");
            FAULT.set((0, 0));
            assert_eq!(driver.retained_objects(), 0);
            assert_eq!(driver.allocation_usage().allocated_bytes, 0);
            assert_eq!(driver.allocation_usage().allocations, 0);
            assert!(driver.messages().is_empty(), "{:?}", driver.messages());
        }
        driver.finish().unwrap();
        eprintln!("first-access actual preparation failure checkpoints={count}");
    }
}
