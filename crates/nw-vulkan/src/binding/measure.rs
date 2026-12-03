//! Measures the host cost per dispatch of the binding models issue #111
//! compares, without validation, on each device:
//!
//! - `pool`: today's path, a new descriptor pool and set per dispatch;
//! - `bindless` (a): one update-after-bind, partially bound array of every
//!   buffer, two `vkUpdateDescriptorSets` writes and a push-constant base;
//! - `descriptor-buffer` (b): two `vkGetDescriptorEXT` writes into a mapped
//!   descriptor buffer and one `vkCmdSetDescriptorBufferOffsetsEXT`;
//! - `+push` (c): (a) or (b) with the 16 user-data words pushed rather than
//!   copied into the control record.
//!
//! Every dispatch binds a new control record and the next of 64 data
//! buffers, so bindings change each time. Only recording is timed: the
//! descriptor work, binds and the dispatch command. Each run is submitted and
//! waited for afterwards, untimed. Results are printed, not asserted: timing
//! is host-dependent, so no threshold is claimed.

use std::time::Instant;

use ash::vk;

use super::{Mapped, Requirements, align, check, mapped_size};
use crate::check::{
    HOST_READ, SHADER_WRITE, compute_pipeline_with, pipeline_layout, shader, single,
};
use crate::gpu::{Buffer, Features, Gpu, Object};
use crate::{Context, Error};

const DISPATCHES: usize = 4096;
const BUFFERS: usize = 64;
const WORDS: usize = 64;
const USER_WORDS: usize = 16;
const REPEATS: usize = 9;
const BINDING: &[u8] = include_bytes!("../../shaders/binding.comp.spv");
const BINDING_PUSH: &[u8] = include_bytes!("../../shaders/binding-push.comp.spv");
const BINDLESS: &[u8] = include_bytes!("../../shaders/bindless.comp.spv");
const BINDLESS_PUSH: &[u8] = include_bytes!("../../shaders/bindless-push.comp.spv");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Model {
    Pool,
    Bindless,
    BindlessPush,
    DescriptorBuffer,
    DescriptorBufferPush,
}

impl Model {
    const ALL: [Self; 5] = [
        Self::Pool,
        Self::Bindless,
        Self::BindlessPush,
        Self::DescriptorBuffer,
        Self::DescriptorBufferPush,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Pool => "pool per dispatch (today)",
            Self::Bindless => "(a) bindless array",
            Self::BindlessPush => "(a)+(c) bindless, user data pushed",
            Self::DescriptorBuffer => "(b) descriptor buffer",
            Self::DescriptorBufferPush => "(b)+(c) descriptor buffer, user data pushed",
        }
    }

    fn pushes_user_data(self) -> bool {
        matches!(self, Self::BindlessPush | Self::DescriptorBufferPush)
    }
}

struct Bench {
    gpu: Gpu,
    /// Runs so far; each run's objects are a batch with its number.
    runs: u64,
    messages: crate::messages::Messages,
    control: Buffer,
    control_map: Mapped,
    control_stride: u64,
    control_address: u64,
    data: Vec<(Buffer, u64)>,
    data_stride: usize,
    descriptor_map: Mapped,
    descriptor_address: u64,
    descriptor_stride: u64,
    descriptor_size: usize,
    offsets: [[u64; 2]; 2],
    pool_pipeline: crate::check::ComputePipeline,
    buffer_pipelines: [crate::check::ComputePipeline; 2],
    bindless: (
        vk::DescriptorSet,
        [vk::PipelineLayout; 2],
        [vk::Pipeline; 2],
    ),
}

/// Opens device `index`, with validation if `validate`, and the
/// descriptor-buffer and bindless features. `Ok(None)` when the gate rejects
/// it.
fn open(index: usize, validate: bool) -> Result<Option<Bench>, Error> {
    let context = Context::new(validate, false)?;
    let messages = context.messages();
    let &physical = context.devices()?.get(index).ok_or(Error::DevicesChanged)?;
    // SAFETY: `physical` was enumerated from `context`.
    let profile = unsafe { context.profile(physical) };
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) };
    let (Some(family), true) = (family, profile.is_supported()) else {
        return Ok(None);
    };
    let need = Requirements {
        descriptor_bytes: 1 << 20,
    };
    let supported = match check(&profile, &need) {
        Ok(supported) => supported,
        Err(rejection) => {
            if !validate {
                eprintln!("device {index}: skipped, {rejection}");
            }
            return Ok(None);
        }
    };
    let db = profile
        .details
        .as_ref()
        .and_then(|d| d.descriptor_buffer)
        .ok_or(Error::UnsupportedDevice)?;
    // SAFETY: as above.
    let limits = unsafe { context.instance.get_physical_device_properties(physical) }.limits;
    // SAFETY: as above.
    if let Err(reason) = unsafe { bindless_support(&context, physical) } {
        if !validate {
            eprintln!("device {index}: skipped, {reason}");
        }
        return Ok(None);
    }
    let features = Features {
        descriptor_buffer: Some(supported),
        bindless: true,
        ..Features::default()
    };
    // SAFETY: `physical` is a supported device of `context` with a graphics
    // and compute family; `check` found the descriptor-buffer features and
    // `bindless_support` the descriptor-indexing ones.
    let mut gpu = unsafe {
        Gpu::new(
            context,
            physical,
            family,
            &[ash::ext::descriptor_buffer::NAME],
            features,
        )
    }?;
    let storage = vk::BufferUsageFlags::STORAGE_BUFFER;
    let address = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS;
    let coherent = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let control_stride = align(
        (1 + USER_WORDS as u64) * 4,
        limits.min_storage_buffer_offset_alignment,
    );
    // SAFETY: non-zero sizes; storage, device-address and descriptor-buffer
    // usages with `descriptor_buffer` enabled.
    let control = unsafe {
        gpu.buffer(
            (control_stride * DISPATCHES as u64) as usize,
            storage | address,
            coherent,
        )
    }?;
    // Each binding changes each dispatch, including on wrap through the 64
    // buffers: one aligned, disjoint range per dispatch avoids shader hazards.
    let data_stride = align(WORDS as u64 * 4, limits.min_storage_buffer_offset_alignment) as usize;
    let mut data = Vec::with_capacity(BUFFERS);
    let data_bytes = vec![0; data_stride * DISPATCHES.div_ceil(BUFFERS)];
    for _ in 0..BUFFERS {
        // SAFETY: as above.
        let buffer = unsafe { gpu.buffer(data_bytes.len(), storage | address, coherent) }?;
        // SAFETY: a new unmapped host-visible buffer of the same size, with
        // no pending access. This initializes the alignment gaps for readback.
        unsafe { gpu.upload(buffer, &data_bytes) }?;
        // SAFETY: device-address usage with the feature enabled.
        data.push((buffer, unsafe { gpu.address(buffer) }?));
    }
    // SAFETY: the binding shader declares two storage buffers at set 0 and no
    // push constants, with 64 invocations, on a device with the features.
    let pool_pipeline = unsafe { compute_pipeline_with(&mut gpu, BINDING, 2, 0, None, false) }?;
    // SAFETY: as above, with descriptor buffers enabled and the 16-word push
    // range used by the push variant.
    let buffer_pipelines = unsafe {
        [
            compute_pipeline_with(&mut gpu, BINDING, 2, 0, None, true)?,
            compute_pipeline_with(&mut gpu, BINDING_PUSH, 2, 4 * USER_WORDS as u32, None, true)?,
        ]
    };
    let functions = gpu.descriptor_buffer()?;
    let layouts = buffer_pipelines.each_ref().map(|pipeline| {
        let set_layout = pipeline.set_layout;
        // SAFETY: a live descriptor-buffer set layout with bindings 0 and 1.
        unsafe {
            (
                functions.get_descriptor_set_layout_size(set_layout),
                [
                    functions.get_descriptor_set_layout_binding_offset(set_layout, 0),
                    functions.get_descriptor_set_layout_binding_offset(set_layout, 1),
                ],
            )
        }
    });
    let size = layouts[0].0.max(layouts[1].0);
    let offsets = layouts.map(|(_, offsets)| offsets);
    let descriptor_stride = align(size, db.descriptor_buffer_offset_alignment);
    let descriptor_bytes = descriptor_stride.saturating_mul(DISPATCHES as u64);
    check(&profile, &Requirements { descriptor_bytes }).map_err(Error::UnsupportedBinding)?;
    let descriptor_bytes = mapped_size(descriptor_bytes)?;
    // SAFETY: as for `control`.
    let descriptors = unsafe {
        gpu.buffer(
            descriptor_bytes,
            vk::BufferUsageFlags::RESOURCE_DESCRIPTOR_BUFFER_EXT | address,
            coherent,
        )
    }?;
    // SAFETY: device-address usages with the feature enabled.
    let (control_address, descriptor_address) =
        unsafe { (gpu.address(control)?, gpu.address(descriptors)?) };
    if descriptor_address % db.descriptor_buffer_offset_alignment.max(1) != 0 {
        return Err(Error::InvalidMemoryRange);
    }
    // SAFETY: both new, unmapped and host-visible; mapped through their last
    // access before owner finalization. Each run waits for the device before
    // the host writes again.
    let (control_map, descriptor_map) = unsafe {
        (
            Mapped::new(gpu.map_persistent(control)?, control.size),
            Mapped::new(gpu.map_persistent(descriptors)?, descriptors.size),
        )
    };
    // SAFETY: the device has the bindless features enabled.
    let bindless = unsafe { bindless(&mut gpu) }?;
    Ok(Some(Bench {
        gpu,
        runs: 0,
        messages,
        control,
        control_map,
        control_stride,
        control_address,
        data,
        data_stride,
        descriptor_map,
        descriptor_address,
        descriptor_stride,
        descriptor_size: db.storage_buffer_descriptor_size as usize,
        offsets,
        pool_pipeline,
        buffer_pipelines,
        bindless,
    }))
}

/// Whether the device has the bindless model's features, and update-after-bind
/// limits for its array of `2 * DISPATCHES` storage buffers.
///
/// # Safety
///
/// `physical` must have been enumerated from `context` and support Vulkan 1.3.
unsafe fn bindless_support(
    context: &Context,
    physical: vk::PhysicalDevice,
) -> Result<(), &'static str> {
    let mut features12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut features12);
    let mut properties12 = vk::PhysicalDeviceVulkan12Properties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut properties12);
    // SAFETY: a device of this live 1.3 instance, with correctly typed chains
    // exclusively borrowed for each call.
    unsafe {
        context
            .instance
            .get_physical_device_features2(physical, &mut features);
        context
            .instance
            .get_physical_device_properties2(physical, &mut properties);
    }
    let dynamic = features
        .features
        .shader_storage_buffer_array_dynamic_indexing;
    let count = 2 * DISPATCHES as u32;
    let on = |b| b == vk::TRUE;
    if !(on(features12.runtime_descriptor_array)
        && on(features12.descriptor_binding_storage_buffer_update_after_bind)
        && on(features12.descriptor_binding_partially_bound)
        && on(dynamic))
    {
        return Err("bindless descriptor-indexing features are not supported");
    }
    if properties12.max_per_stage_descriptor_update_after_bind_storage_buffers < count
        || properties12.max_descriptor_set_update_after_bind_storage_buffers < count
        || properties12.max_per_stage_update_after_bind_resources < count
        || properties12.max_update_after_bind_descriptors_in_all_pools < count
    {
        return Err("update-after-bind storage-buffer limits are below the array");
    }
    Ok(())
}

/// The bindless set, its layout and pipelines without and with pushed user
/// data.
///
/// # Safety
///
/// `gpu` must have enabled the bindless features, on a device that
/// `bindless_support` accepted.
unsafe fn bindless(
    gpu: &mut Gpu,
) -> Result<
    (
        vk::DescriptorSet,
        [vk::PipelineLayout; 2],
        [vk::Pipeline; 2],
    ),
    Error,
> {
    let count = 2 * DISPATCHES as u32;
    let kind = vk::DescriptorType::STORAGE_BUFFER;
    // Each run waits for the device, so no element is updated while pending.
    let flags =
        [vk::DescriptorBindingFlags::UPDATE_AFTER_BIND
            | vk::DescriptorBindingFlags::PARTIALLY_BOUND];
    let mut binding_flags =
        vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags);
    let bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(kind)
        .descriptor_count(count)
        .stage_flags(vk::ShaderStageFlags::COMPUTE)];
    let info = vk::DescriptorSetLayoutCreateInfo::default()
        .flags(vk::DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL)
        .bindings(&bindings)
        .push_next(&mut binding_flags);
    let device = gpu.device().clone();
    // SAFETY: the features the flags need are enabled, and the count is
    // within the update-after-bind storage-buffer limits, by the precondition.
    let set_layout = unsafe { device.create_descriptor_set_layout(&info, None) }?;
    // SAFETY: new, unowned child.
    unsafe { gpu.own(Object::SetLayout(set_layout)) };
    let sizes = [vk::DescriptorPoolSize {
        ty: kind,
        descriptor_count: count,
    }];
    let info = vk::DescriptorPoolCreateInfo::default()
        .flags(vk::DescriptorPoolCreateFlags::UPDATE_AFTER_BIND)
        .max_sets(1)
        .pool_sizes(&sizes);
    // SAFETY: a live device and non-zero counts.
    let pool = unsafe { device.create_descriptor_pool(&info, None) }?;
    // SAFETY: new, unowned child.
    unsafe { gpu.own(Object::DescriptorPool(pool)) };
    let layouts = [set_layout];
    let info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&layouts);
    // SAFETY: the pool has room for this one set of a live layout.
    let set = unsafe { device.allocate_descriptor_sets(&info) }?[0];
    let mut pipelines = [vk::Pipeline::null(); 2];
    let mut layouts_out = [vk::PipelineLayout::null(); 2];
    for (k, (code, push)) in [(BINDLESS, 4), (BINDLESS_PUSH, 4 + 4 * USER_WORDS as u32)]
        .into_iter()
        .enumerate()
    {
        // SAFETY: both variants are valid SPIR-V for Vulkan 1.3 (`spirv-val`)
        // using runtime descriptor arrays, which are enabled.
        let module = unsafe { shader(gpu, code) }?;
        let ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .size(push)];
        // SAFETY: an owned set layout and one push range of at most 128 bytes.
        let this = unsafe { pipeline_layout(gpu, &layouts, &ranges) }?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let infos = [vk::ComputePipelineCreateInfo::default()
            .layout(this)
            .stage(stage)];
        // SAFETY: `bindless.comp` matches the layout: a storage-buffer array
        // at set 0, binding 0, and push constants within the range.
        let pipeline = single(unsafe {
            device.create_compute_pipelines(vk::PipelineCache::null(), &infos, None)
        })?;
        // SAFETY: new child whose layout and module `gpu` owns.
        unsafe { gpu.own(Object::Pipeline(pipeline)) };
        pipelines[k] = pipeline;
        layouts_out[k] = this;
    }
    Ok((set, layouts_out, pipelines))
}

impl Bench {
    /// Records `DISPATCHES` dispatches with `model`, returning the recording
    /// time in nanoseconds per dispatch, then runs them.
    fn run(&mut self, model: Model, verify: bool) -> Result<f64, Error> {
        let checkpoint = self.gpu.checkpoint();
        let commands = self.gpu.begin()?;
        let device = self.gpu.device().clone();
        let functions = self.gpu.descriptor_buffer()?;
        let point = vk::PipelineBindPoint::COMPUTE;
        let kind = vk::DescriptorType::STORAGE_BUFFER;
        // Use a different payload per run and dispatch, so a descriptor
        // pointing at the wrong record or stale data cannot pass readback.
        let first = (self.runs as u32 + 1) * DISPATCHES as u32;
        let start = Instant::now();
        // SAFETY: every command records into a recording command buffer with
        // exclusive access through `&mut self.gpu`; the objects are live and
        // compatible as each arm states.
        unsafe {
            let (layout, pipeline) = match model {
                Model::Pool => (self.pool_pipeline.layout, self.pool_pipeline.pipeline),
                Model::Bindless => (self.bindless.1[0], self.bindless.2[0]),
                Model::BindlessPush => (self.bindless.1[1], self.bindless.2[1]),
                Model::DescriptorBuffer => {
                    let p = self.buffer_pipelines[0];
                    (p.layout, p.pipeline)
                }
                Model::DescriptorBufferPush => {
                    let p = self.buffer_pipelines[1];
                    (p.layout, p.pipeline)
                }
            };
            device.cmd_bind_pipeline(commands, point, pipeline);
            match model {
                Model::Bindless | Model::BindlessPush => {
                    // Bound once; its descriptors are updated after binding,
                    // which update-after-bind allows.
                    device.cmd_bind_descriptor_sets(
                        commands,
                        point,
                        layout,
                        0,
                        &[self.bindless.0],
                        &[],
                    );
                }
                Model::DescriptorBuffer | Model::DescriptorBufferPush => {
                    functions.cmd_bind_descriptor_buffers(
                        commands,
                        &[vk::DescriptorBufferBindingInfoEXT::default()
                            .address(self.descriptor_address)
                            .usage(
                                vk::BufferUsageFlags::RESOURCE_DESCRIPTOR_BUFFER_EXT
                                    | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
                            )],
                    );
                }
                Model::Pool => {}
            }
            for k in 0..DISPATCHES {
                let user: [u32; USER_WORDS] = std::array::from_fn(|i| first + k as u32 + i as u32);
                let control_offset = k as u64 * self.control_stride;
                let control_len = (1 + USER_WORDS as u64) * 4;
                if model.pushes_user_data() {
                    self.control_map.write(control_offset as usize, &[0]);
                } else {
                    self.control_map.write(control_offset as usize, &[0]);
                    self.control_map.write(control_offset as usize + 4, &user);
                }
                let (data, data_address) = self.data[k % BUFFERS];
                let data_offset = (k / BUFFERS * self.data_stride) as u64;
                let data_range = (WORDS * 4) as u64;
                let infos = [
                    vk::DescriptorBufferInfo::default()
                        .buffer(self.control.handle)
                        .offset(control_offset)
                        .range(control_len),
                    vk::DescriptorBufferInfo::default()
                        .buffer(data.handle)
                        .offset(data_offset)
                        .range(data_range),
                ];
                match model {
                    Model::Pool => {
                        let sizes = [vk::DescriptorPoolSize {
                            ty: kind,
                            descriptor_count: 2,
                        }];
                        let info = vk::DescriptorPoolCreateInfo::default()
                            .max_sets(1)
                            .pool_sizes(&sizes);
                        let pool = device.create_descriptor_pool(&info, None)?;
                        self.gpu.own(Object::DescriptorPool(pool));
                        let layouts = [self.pool_pipeline.set_layout];
                        let info = vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(pool)
                            .set_layouts(&layouts);
                        let set = device.allocate_descriptor_sets(&info)?[0];
                        let writes: Vec<_> = (0u32..)
                            .zip(&infos)
                            .map(|(binding, info)| {
                                vk::WriteDescriptorSet::default()
                                    .dst_set(set)
                                    .dst_binding(binding)
                                    .descriptor_type(kind)
                                    .buffer_info(std::slice::from_ref(info))
                            })
                            .collect();
                        device.update_descriptor_sets(&writes, &[]);
                        device.cmd_bind_descriptor_sets(commands, point, layout, 0, &[set], &[]);
                    }
                    Model::Bindless | Model::BindlessPush => {
                        let base = 2 * k as u32;
                        let writes = [vk::WriteDescriptorSet::default()
                            .dst_set(self.bindless.0)
                            .dst_array_element(base)
                            .descriptor_type(kind)
                            .buffer_info(&infos)];
                        device.update_descriptor_sets(&writes, &[]);
                        // The base, then the user data when it is pushed:
                        // built on the stack, as the descriptor-buffer arm's.
                        let mut push = [0u8; 4 + 4 * USER_WORDS];
                        push[..4].copy_from_slice(&base.to_ne_bytes());
                        let len = if model == Model::BindlessPush {
                            super::write_words(&mut push[4..], &user);
                            push.len()
                        } else {
                            4
                        };
                        device.cmd_push_constants(
                            commands,
                            layout,
                            vk::ShaderStageFlags::COMPUTE,
                            0,
                            &push[..len],
                        );
                    }
                    Model::DescriptorBuffer | Model::DescriptorBufferPush => {
                        let base = k as u64 * self.descriptor_stride;
                        let ranges = [
                            (self.control_address + control_offset, control_len),
                            (data_address + data_offset, data_range),
                        ];
                        let offsets = self.offsets[usize::from(model.pushes_user_data())];
                        for ((address, range), offset) in ranges.into_iter().zip(offsets) {
                            let info = vk::DescriptorAddressInfoEXT::default()
                                .address(address)
                                .range(range);
                            let get = vk::DescriptorGetInfoEXT::default().ty(kind).data(
                                vk::DescriptorDataEXT {
                                    p_storage_buffer: &info,
                                },
                            );
                            let target = self
                                .descriptor_map
                                .range((base + offset) as usize, self.descriptor_size);
                            functions.get_descriptor(&get, target);
                        }
                        functions.cmd_set_descriptor_buffer_offsets(
                            commands,
                            point,
                            layout,
                            0,
                            &[0],
                            &[base],
                        );
                        if model == Model::DescriptorBufferPush {
                            let mut user_bytes = [0u8; 4 * USER_WORDS];
                            super::write_words(&mut user_bytes, &user);
                            device.cmd_push_constants(
                                commands,
                                layout,
                                vk::ShaderStageFlags::COMPUTE,
                                0,
                                &user_bytes,
                            );
                        }
                    }
                }
                device.cmd_dispatch(commands, 1, 1, 1);
            }
        }
        let nanos = start.elapsed().as_nanos() as f64 / DISPATCHES as f64;
        if verify {
            // SAFETY: recording outside rendering with supported scopes.
            unsafe { self.gpu.barrier(commands, SHADER_WRITE, HOST_READ) };
        }
        // SAFETY: a recording command buffer outside rendering.
        unsafe { device.end_command_buffer(commands) }?;
        // SAFETY: executable, from `gpu`, never submitted, owning objects of
        // `gpu`; nothing else is pending. Each dispatch accesses disjoint
        // ranges, and the optional barrier precedes validated host readback.
        unsafe { self.gpu.submit(commands, &[], &[]) }?;
        if verify {
            for (buffer_index, &(buffer, _)) in self.data.iter().enumerate() {
                // SAFETY: host-visible, unmapped, and all writes were made
                // available to the host before the successful wait above.
                let bytes = unsafe { self.gpu.download(buffer) }?;
                for (record, k) in (buffer_index..DISPATCHES).step_by(BUFFERS).enumerate() {
                    let offset = record * self.data_stride;
                    let output = &bytes[offset..][..WORDS * 4];
                    for (word, &raw) in output.as_chunks::<4>().0.iter().enumerate() {
                        assert_eq!(
                            u32::from_le_bytes(raw),
                            first + k as u32 + word as u32,
                            "{} dispatch {k}, word {word}",
                            model.name(),
                        );
                    }
                    assert_eq!(
                        self.control_map.read_u32(k * self.control_stride as usize),
                        WORDS as u32,
                        "{} dispatch {k} status",
                        model.name(),
                    );
                }
            }
        }
        // Free this run's command buffer and pools, so that later runs don't
        // record against a growing object count.
        self.runs += 1;
        // SAFETY: the checkpoint preceded only this run's command buffer and
        // descriptor pools. The parent layouts and command pool are
        // persistent, and submit waited for this run to complete.
        unsafe { self.gpu.seal(checkpoint, self.runs) }?;
        // SAFETY: `submit` waited for the run, so nothing pending uses it.
        unsafe { self.gpu.retire(self.runs) };
        Ok(nanos)
    }
}

#[test]
#[ignore = "requires Vulkan; run with --release for meaningful numbers"]
fn binding_models_host_cost_per_dispatch() {
    let devices = crate::discover().unwrap().len();
    let mut measured = 0;
    for index in 0..devices {
        // Verify all outputs and validation messages before taking timings.
        let validated = if let Some(mut bench) = open(index, true).unwrap() {
            for model in Model::ALL {
                bench.run(model, true).unwrap();
                let messages = bench.messages.take();
                assert!(messages.is_empty(), "{}: {messages:?}", model.name());
            }
            bench.gpu.finish().unwrap();
            assert!(bench.messages.is_empty());
            true
        } else {
            false
        };
        let Some(mut bench) = open(index, false).unwrap() else {
            continue;
        };
        assert!(validated, "device {index}: validation unavailable");
        eprintln!(
            "device {index}: {DISPATCHES} dispatches, bindings change each dispatch, \
             median of {REPEATS} (min), ns per dispatch"
        );
        for model in Model::ALL {
            let mut times: Vec<f64> = (0..REPEATS)
                .map(|_| bench.run(model, false).unwrap())
                .collect();
            times.sort_by(f64::total_cmp);
            eprintln!(
                "  {:<45} {:>8.1} ({:.1})",
                model.name(),
                times[REPEATS / 2],
                times[0]
            );
        }
        measured += 1;
    }
    assert!(measured > 0, "no device could be measured");
}
