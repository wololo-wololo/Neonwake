//! Runs lowered guest compute modules, and guest vertex and pixel module
//! pairs, on one device, under validation.
//!
//! This is a check harness for NW-20, not the runtime executor: buffers are
//! uploaded from and read back to host vectors rather than bound from canonical
//! guest memory through the scheduler.

use ash::vk;
use nw_shader::resources::ResourceSnapshot;
use nw_shader::spirv::{FIRST_BUFFER_BINDING, Interface, Module};
use nw_shader::ssa::Stage;
use std::time::{Duration, Instant};

use crate::check::{
    COPY_WRITE, EXTENT, Geometry, HOST_READ, Rendering, SHADER_WRITE, compute_pipeline,
    graphics_pipeline, pipeline_layout, record_dispatch, record_rendering, same_device, shader,
    storage_set, storage_set_layout, target,
};
use crate::gpu::{Buffer, Features, Gpu};
use crate::messages::Messages;
use crate::{Context, Details, Error, Profile, profiles};

/// One guest buffer binding: the V# base the host bound it at, and its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestBuffer {
    pub base: u64,
    pub words: Vec<u32>,
}

#[derive(Debug)]
pub struct GuestRun {
    pub profile: Profile,
    /// [`nw_shader::spirv::status`] bits. The buffers are guest results only
    /// when this is zero.
    pub status: u32,
    /// Each binding's words after the dispatch.
    pub buffers: Vec<Vec<u32>>,
    /// Validation messages. A run with any is not a pass.
    pub messages: Vec<String>,
    /// Driver time to create the pipeline: its layouts, shader module and
    /// `vkCreateComputePipelines` with the device's initially empty Vulkan
    /// pipeline cache. Driver-managed reuse may also apply.
    pub pipeline: Duration,
}

impl GuestRun {
    pub fn passed(&self) -> bool {
        self.status == 0 && self.messages.is_empty()
    }
}

/// The flattened resource-table words a module reads, each slot holding its
/// guest word. A [`ResourceSnapshot`] leaves a slot zero while earlier GPU work
/// still produces its word (`deferred_table_reads`), so a table is only built
/// from a snapshot with none, or with the words the host read for them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedTable(Vec<u32>);

impl ResolvedTable {
    /// The snapshot's table. Fails with [`Error::GuestInterface`] while any
    /// of its reads is deferred.
    pub fn new(snapshot: &ResourceSnapshot) -> Result<Self, Error> {
        Self::with_deferred(snapshot, &[])
    }

    /// The snapshot's table with `deferred[i]` in the slot of its `i`th
    /// deferred read: the word the host read at that guest address after the
    /// work producing it completed. Fails with [`Error::GuestInterface`]
    /// unless there is one word per deferred read, each slot in the table.
    pub fn with_deferred(snapshot: &ResourceSnapshot, deferred: &[u32]) -> Result<Self, Error> {
        if deferred.len() != snapshot.deferred_table_reads.len() {
            return Err(Error::GuestInterface);
        }
        let mut words = snapshot.flattened_resource_table.clone();
        for (&(slot, _), &word) in snapshot.deferred_table_reads.iter().zip(deferred) {
            *words.get_mut(slot as usize).ok_or(Error::GuestInterface)? = word;
        }
        Ok(Self(words))
    }

    /// A table without slots, for a module whose scalar loads read none.
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn words(&self) -> &[u32] {
        &self.0
    }
}

/// Largest storage buffer every device can bind (`maxStorageBufferRange`).
pub(crate) const MAX_BUFFER_BYTES: usize = 1 << 27;

/// Runs `module` as `groups` workgroups on the device at `index` in
/// [`crate::discover`] order. `user_data` must hold the module's user-data
/// words, `table` its flattened resource table, and `buffers` one entry per
/// buffer binding. A [`ResolvedTable`] has every slot's guest word, so a slot
/// whose word earlier GPU work still produces can't be read as zero.
///
/// Bindings are guest memory, so two that name the same guest range must be
/// one host buffer: bindings with the same base, length and words share one
/// `VkBuffer`, and any other overlap fails with [`Error::GuestInterface`]
/// rather than running on two diverging copies of the same bytes.
///
/// Returns [`Error::UnsupportedWave`] when the device cannot run the guest wave
/// as the module requires. That is an explicit skip, never a pass.
///
/// O(b log b + w) time and O(b + w) memory for b bindings and w buffer
/// words, plus one dispatch.
pub fn run_compute(
    index: usize,
    module: &Module,
    user_data: &[u32],
    table: &ResolvedTable,
    buffers: &[GuestBuffer],
    groups: u32,
) -> Result<GuestRun, Error> {
    let interface = module.interface();
    if interface.stage != Stage::Compute {
        return Err(Error::GuestInterface);
    }
    let control = control_words(interface, user_data, table.words(), buffers)?;
    let shared = shared_bindings(buffers)?;
    if !(1..=65535).contains(&groups) {
        return Err(Error::GuestInterface);
    }
    let Opened {
        context,
        physical,
        profile,
        family,
        limits,
        messages,
    } = open(index)?;
    let subgroup = check_support(&profile, &limits, interface)?;
    let features = compute_features(interface);
    let extensions = [ash::khr::shader_maximal_reconvergence::NAME];
    // SAFETY: `open` gives a `physical` from `context` with a supported
    // profile, which means Vulkan 1.3 with the features `Gpu::new` always
    // enables, and a graphics and compute family of it. `check_support` found
    // the optional features supported, the reconvergence one only when the
    // device has its extension, which needs no instance extension.
    let mut gpu = unsafe { Gpu::new(context, physical, family, &extensions, features) }?;
    // SAFETY: `run` needs a module this device supports at the required
    // `subgroup` size, with every feature it uses enabled, which
    // `check_support` established, and control and buffer
    // words that match its interface, which `control_words` checked.
    let (words, pipeline) = unsafe {
        run(
            &mut gpu, module, subgroup, &control, buffers, &shared, groups,
        )
    }?;
    let mut words = words.into_iter();
    // `run` returns the control binding first, and it holds the status word.
    let status = words
        .next()
        .and_then(|control| control.get(Interface::STATUS_WORD as usize).copied())
        .ok_or(Error::GuestInterface)?;
    drop(gpu);
    Ok(GuestRun {
        profile,
        status,
        buffers: words.collect(),
        messages: messages.take(),
        pipeline,
    })
}

/// The device features a compute module with `interface` needs, once
/// [`check_support`] found them supported.
pub(crate) fn compute_features(interface: &Interface) -> Features {
    Features {
        subgroup_size_control: true,
        compute_full_subgroups: true,
        shader_int64: interface.int64,
        maximal_reconvergence: true,
        zero_initialize_workgroup_memory: interface.lds_bytes > 0,
        ..Features::default()
    }
}

/// A device [`open`] found: the one profiled at its index, with Vulkan 1.3
/// and a graphics and compute queue family.
pub(crate) struct Opened {
    pub(crate) context: Context,
    pub(crate) physical: vk::PhysicalDevice,
    pub(crate) profile: Profile,
    pub(crate) family: u32,
    pub(crate) limits: vk::PhysicalDeviceLimits,
    pub(crate) messages: Messages,
}

/// Opens the device at `index` in [`crate::discover`] order, under
/// validation. Fails with [`Error::UnsupportedDevice`] unless its profile is
/// supported and it has a graphics and compute queue family.
pub(crate) fn open(index: usize) -> Result<Opened, Error> {
    let expected = profiles(true)?;
    let context = Context::new(true, false)?;
    let devices = context.devices()?;
    let &physical = devices.get(index).ok_or(Error::DevicesChanged)?;
    let messages = context.messages();
    // SAFETY: `physical` was enumerated from `context`, by the safety-usable
    // invariant of `devices`.
    let profile = unsafe { context.profile(physical) };
    same_device(&expected, index, devices.len(), &profile)?;
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) };
    let family = match family {
        Some(family) if profile.is_supported() => family,
        _ => return Err(Error::UnsupportedDevice),
    };
    // SAFETY: as above.
    let limits = unsafe { context.instance.get_physical_device_properties(physical) }.limits;
    Ok(Opened {
        context,
        physical,
        profile,
        family,
        limits,
        messages,
    })
}

/// The control binding's words: status, user data, each bound base, then the
/// flattened table.
pub(crate) fn control_words(
    interface: &Interface,
    user_data: &[u32],
    table: &[u32],
    buffers: &[GuestBuffer],
) -> Result<Vec<u32>, Error> {
    let user = interface.user_data_words as usize;
    let sizes_ok = buffers
        .iter()
        .all(|b| !b.words.is_empty() && b.words.len() * 4 <= MAX_BUFFER_BYTES);
    let slots = interface.table_words as usize;
    if user_data.len() < user
        || table.len() < slots
        || (1 + user + 2 * buffers.len() + slots) * 4 > MAX_BUFFER_BYTES
        || buffers.len() != interface.buffers as usize
        || !sizes_ok
    {
        return Err(Error::GuestInterface);
    }
    let bases: Vec<u64> = buffers.iter().map(|b| b.base).collect();
    control(interface, user_data, table, &bases)
}

/// The control binding's words for a module bound at `bases`: status (zero),
/// the module's user-data words, each base, then its table words. Fails with
/// [`Error::GuestInterface`] unless there is one base per binding and enough
/// user-data and table words. O(u + b + t) time and memory.
pub(crate) fn control(
    interface: &Interface,
    user_data: &[u32],
    table: &[u32],
    bases: &[u64],
) -> Result<Vec<u32>, Error> {
    let user = interface.user_data_words as usize;
    let slots = interface.table_words as usize;
    if user_data.len() < user
        || table.len() < slots
        || bases.len() != interface.buffers as usize
        || (1 + user + 2 * bases.len() + slots) * 4 > MAX_BUFFER_BYTES
    {
        return Err(Error::GuestInterface);
    }
    let mut words = Vec::with_capacity(interface.control_words() as usize);
    words.push(0);
    words.extend_from_slice(&user_data[..user]);
    for &base in bases {
        words.extend([base as u32, (base >> 32) as u32]);
    }
    words.extend_from_slice(&table[..slots]);
    debug_assert_eq!(words.len(), interface.control_words() as usize);
    Ok(words)
}

/// For each binding, the index of the first binding naming the same guest
/// range, which it shares a host buffer with. O(b log b + w) time and O(b)
/// memory for b bindings and w words. Callers reject empty bindings first.
pub(crate) fn shared_bindings(buffers: &[GuestBuffer]) -> Result<Vec<usize>, Error> {
    // A binding holds at most 2^27 bytes, so its end fits in a u128.
    let range = |b: &GuestBuffer| {
        let start = u128::from(b.base);
        (start, start + 4 * b.words.len() as u128)
    };
    let mut ordered: Vec<_> = buffers
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let (start, end) = range(b);
            (start, end, i)
        })
        .collect();
    // The index breaks ties, so the first exact alias is the representative.
    ordered.sort_unstable();
    let mut shared: Vec<_> = (0..buffers.len()).collect();
    for pair in ordered.windows(2) {
        let [(previous_start, previous_end, previous), (start, end, i)] = pair else {
            unreachable!("windows(2) has two elements");
        };
        if start < previous_end {
            if start != previous_start || end != previous_end {
                return Err(Error::GuestInterface);
            }
            let representative = shared[*previous];
            #[cfg(test)]
            tests::record_comparison(buffers[*i].words.len());
            if buffers[*i].words != buffers[representative].words {
                return Err(Error::GuestInterface);
            }
            shared[*i] = representative;
        }
    }
    Ok(shared)
}

/// Fails with [`Error::UnsupportedWave`] unless the module's wave lowering is
/// the one [`nw_shader::wave::select`] picks for the device and its guest
/// workgroup (which includes the host workgroup's limits) and is
/// implemented, and the device has every subgroup operation and feature the
/// module uses; with [`Error::GuestInterface`] for a non-compute module, one
/// without a compute wave lowering or with an invalid host workgroup; and with
/// [`Error::UnsupportedDevice`] unless its LDS, float controls and bindings
/// fit. Returns the subgroup size the pipeline must require.
pub(crate) fn check_support(
    profile: &Profile,
    limits: &vk::PhysicalDeviceLimits,
    interface: &Interface,
) -> Result<u32, Error> {
    if interface.stage != Stage::Compute {
        return Err(Error::GuestInterface);
    }
    let details = profile.details.as_ref().ok_or(Error::UnsupportedDevice)?;
    let feature = |name| has_feature(details, name);
    let compute = vk::ShaderStageFlags::COMPUTE;
    let lowering = interface.wave_lowering.ok_or(Error::GuestInterface)?;
    let [x, y, z] = interface.local_size;
    let threads = x
        .checked_mul(y)
        .and_then(|xy| xy.checked_mul(z))
        .ok_or(Error::GuestInterface)?;
    if nw_shader::wave::host_local_size(lowering, interface.wave_size, threads)
        != Some(interface.host_local_size)
    {
        return Err(Error::GuestInterface);
    }
    let selected = nw_shader::wave::select(
        Stage::Compute,
        interface.wave_size,
        threads,
        &details.waves(),
    );
    let subgroup = match (selected, lowering.required_subgroup()) {
        (Ok(selected), Some(subgroup))
            if selected == lowering
                && lowering.implemented()
                && runs_waves(details, interface, compute) =>
        {
            subgroup
        }
        _ => return Err(Error::UnsupportedWave),
    };
    // Selection checked the host workgroup against the compute limits.
    let descriptors = FIRST_BUFFER_BINDING
        .checked_add(interface.buffers)
        .ok_or(Error::UnsupportedDevice)?;
    let fits = interface.lds_bytes <= limits.max_compute_shared_memory_size
        && (interface.lds_bytes == 0 || feature("shaderZeroInitializeWorkgroupMemory"))
        && has_float_controls(details, interface)
        && descriptors <= limits.max_per_stage_descriptor_storage_buffers
        && descriptors <= limits.max_descriptor_set_storage_buffers
        && descriptors <= limits.max_per_stage_resources;
    if !fits {
        return Err(Error::UnsupportedDevice);
    }
    Ok(subgroup)
}

fn has_feature(details: &Details, name: &str) -> bool {
    details.has_feature(name)
}

/// Whether `stages` run `interface`'s subgroup operations with maximal
/// reconvergence, and its 64-bit integers.
fn runs_waves(details: &Details, interface: &Interface, stages: vk::ShaderStageFlags) -> bool {
    use nw_shader::wave::{self, WaveLowering};
    let int64 = !interface.int64 || has_feature(details, "shaderInt64");
    match interface.wave_lowering {
        // A vertex module runs each vertex as a one-lane wave: no subgroup
        // operation, no reconvergence requirement.
        Some(WaveLowering::LaneWave) => return int64,
        // A pixel module runs each quad as a wave: selection checks the
        // fragment stage's quad operations, quad control, reconvergence,
        // demotion and stores.
        Some(WaveLowering::QuadWave) => {
            let selected = wave::select(
                nw_shader::ssa::Stage::Pixel,
                interface.wave_size,
                0,
                &details.waves(),
            );
            return stages == vk::ShaderStageFlags::FRAGMENT
                && selected == Ok(WaveLowering::QuadWave)
                && WaveLowering::QuadWave.implemented()
                && int64;
        }
        _ => {}
    }
    let mut operations = vk::SubgroupFeatureFlags::BASIC | vk::SubgroupFeatureFlags::BALLOT;
    if interface.shuffle {
        operations |= vk::SubgroupFeatureFlags::SHUFFLE;
    }
    details.subgroup_stages & stages.as_raw() == stages.as_raw()
        && details.subgroup_operations & operations.as_raw() == operations.as_raw()
        && has_feature(details, "shaderMaximalReconvergence")
        && (!interface.int64 || has_feature(details, "shaderInt64"))
}

/// Whether the device has the float controls `interface` declares.
fn has_float_controls(details: &Details, interface: &Interface) -> bool {
    let feature = |name| has_feature(details, name);
    (!interface.float32
        || feature("shaderRoundingModeRTEFloat32")
            && feature("shaderSignedZeroInfNanPreserveFloat32"))
        && (!interface.denorm_preserve32 || feature("shaderDenormPreserveFloat32"))
}

/// Uploads the bindings, dispatches and reads every binding back. Returns
/// each binding's words and the pipeline's creation time.
///
/// # Safety
///
/// The caller must ensure that `gpu`'s device supports `module` in compute
/// subgroups of `subgroup` lanes (the one its wave lowering requires), with
/// the features its interface needs enabled and its workgroup and bindings
/// within limits, that `control` has the interface's control words, that `buffers`
/// has one entry of at most `2^27` bytes per buffer binding, that `shared`
/// came from [`shared_bindings`] for `buffers`, that `groups` is between 1 and
/// 65535, and that nothing has been submitted on `gpu`.
unsafe fn run(
    gpu: &mut Gpu,
    module: &Module,
    subgroup: u32,
    control: &[u32],
    buffers: &[GuestBuffer],
    shared: &[usize],
    groups: u32,
) -> Result<(Vec<Vec<u32>>, Duration), Error> {
    // The control binding, then each binding that owns its host buffer.
    let owners: Vec<usize> = (0..buffers.len()).filter(|&i| shared[i] == i).collect();
    let contents: Vec<&[u32]> = std::iter::once(control)
        .chain(owners.iter().map(|&i| buffers[i].words.as_slice()))
        .collect();
    let mut created: Vec<Buffer> = Vec::with_capacity(contents.len());
    for words in &contents {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        // SAFETY: `bytes` is not empty, because the control binding has the
        // status word and `control_words` rejects empty buffers. The usage is
        // one storage flag.
        let buffer = unsafe {
            gpu.buffer(
                bytes.len(),
                vk::BufferUsageFlags::STORAGE_BUFFER,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            )
        }?;
        // SAFETY: `buffer` is new, unmapped and host-visible, with
        // `bytes.len()` bytes, and nothing has been submitted.
        unsafe { gpu.upload(buffer, &bytes) }?;
        created.push(buffer);
    }
    // Binding k + 1 uses its owner's buffer; aliases of one guest range bind it
    // more than once.
    let mut owner_slots = vec![0; buffers.len()];
    for (k, &owner) in owners.iter().enumerate() {
        owner_slots[owner] = 1 + k;
    }
    let slots: Vec<_> = shared.iter().map(|&owner| owner_slots[owner]).collect();
    let bound: Vec<Buffer> = std::iter::once(created[0])
        .chain(slots.iter().map(|&k| created[k]))
        .collect();
    let interface = module.interface();
    let code = module.bytes();
    let begin = Instant::now();
    // SAFETY: the precondition gives a module the device supports, with its
    // bindings and workgroup within limits. A compute `Module` only comes
    // from `emit_compute` or `emit_compute_lowered`. They reject a function that
    // fails SSA verification or whose operand types they cannot lower, and
    // otherwise emit SPIR-V for Vulkan 1.3 (checked by `spirv-val` over `nw-shader`'s fixtures, and by
    // the validation layer here, whose messages fail the run) declaring exactly `1 + buffers` storage buffers at set 0, no push
    // constants, and the host workgroup its interface states. `check_support`
    // found that workgroup to be the lowering's `[subgroup, waves, 1]`, whose
    // X is the required size, within the compute limits and
    // `maxComputeWorkgroupSubgroups`, and full subgroups of that size allowed
    // for compute; `run_compute` enabled `computeFullSubgroups`.
    let pipeline = unsafe {
        compute_pipeline(
            gpu,
            &code,
            FIRST_BUFFER_BINDING + interface.buffers,
            0,
            Some(subgroup),
        )
    }?;
    let created_in = begin.elapsed();
    drop(code);
    let commands = gpu.begin()?;
    // SAFETY: `commands` is recording outside rendering, by `begin`. The
    // pipeline came from `gpu` with one binding per buffer and no push
    // constants. Each buffer is a storage buffer of `gpu` within the range
    // limit. The module only accesses words below each binding's length: it
    // checks every buffer index against `OpArrayLength`, and reads control
    // words below `control_words()`. Submission makes the host writes visible,
    // so no earlier command needs synchronizing.
    unsafe { record_dispatch(gpu, commands, pipeline, &bound, &[], None, groups) }?;
    // SAFETY: `commands` is recording outside rendering. Compute and host stages
    // with these accesses need no optional feature.
    unsafe { gpu.barrier(commands, SHADER_WRITE, HOST_READ) };
    // SAFETY: `vkEndCommandBuffer` needs a recording command buffer outside
    // rendering and queries, and exclusive access to its pool, which `begin`
    // and `&mut Gpu` give.
    unsafe { gpu.device().end_command_buffer(commands) }?;
    if !gpu.context().messages().is_empty() {
        return Err(Error::Validation);
    }
    // SAFETY: `commands` is executable, came from `gpu` and was not submitted.
    // The barrier above orders the shader's writes before host reads, and
    // nothing else is pending. `gpu` owns every object used.
    unsafe { gpu.submit(commands, &[], &[]) }?;
    let words: Vec<Vec<u32>> = created
        .into_iter()
        .map(|buffer| {
            // SAFETY: each buffer is unmapped and host-visible. The completed
            // upload initialized it, the dispatch's writes were made available
            // to the host by the barrier, and nothing is pending.
            let bytes = unsafe { gpu.download(buffer) }?;
            Ok(bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_le_bytes(*b))
                .collect())
        })
        .collect::<Result<_, Error>>()?;
    let words = std::iter::once(words[0].clone())
        .chain(slots.iter().map(|&k| words[k].clone()))
        .collect();
    Ok((words, created_in))
}

/// What a guest draw produced.
#[derive(Debug)]
pub struct GraphicsRun {
    pub profile: Profile,
    /// The vertex and pixel modules' [`nw_shader::spirv::status`] bits. The
    /// targets are guest results only when both are zero.
    pub status: [u32; 2],
    /// Each color target's pixels, row by row, [`TARGET_EXTENT`] by
    /// [`TARGET_EXTENT`].
    pub targets: Vec<Vec<[u32; 4]>>,
    /// Validation messages. A run with any is not a pass.
    pub messages: Vec<String>,
    /// Driver time to create the pipeline: its set and pipeline layouts, both
    /// shader modules and `vkCreateGraphicsPipelines` with the device's
    /// initially empty Vulkan pipeline cache. Driver-managed reuse may apply.
    pub pipeline: Duration,
}

/// Width and height of a guest draw's targets.
pub const TARGET_EXTENT: u32 = EXTENT;

/// Draws one triangle, vertices 0, 1 and 2, with the guest `vertex` and `pixel`
/// modules onto `R32G32B32A32_UINT` targets of [`TARGET_EXTENT`] pixels a
/// side, one per color target up to the pixel module's highest, cleared to
/// `clear`, and reads them back, on the device at `index` in
/// [`crate::discover`] order. The viewport covers the targets with depths 0
/// to 1; nothing is culled, blended or depth-tested.
///
/// This binds no guest memory: modules that read user data, the flattened
/// table or buffers fail with [`Error::GuestInterface`], as do a vertex
/// module not lowered as `LaneWave`, a pixel module not lowered as
/// `QuadWave`, a pixel
/// module whose attributes the vertex module doesn't export, or one without a
/// color target. A device without stores and atomics in vertex and fragment
/// shaders, demotion to helper invocations, (for a pixel module that
/// interpolates) fragment barycentrics, or the color attachments and interface
/// components the modules use fails with
/// [`Error::UnsupportedDevice`], and one whose fragment stage lacks the
/// quad operations, quad control or reconvergence the pixel module's
/// Quad-wave lowering needs with [`Error::UnsupportedWave`]: explicit skips,
/// never a pass. The vertex module runs each vertex as a one-lane wave and
/// needs no subgroup support; the pixel module runs each 2x2 quad as a
/// guest wave, whatever the host subgroup size.
///
/// O(t) time and memory for t target pixels, plus one draw.
pub fn run_graphics(
    index: usize,
    vertex: &Module,
    pixel: &Module,
    clear: [u32; 4],
) -> Result<GraphicsRun, Error> {
    use nw_shader::ssa::Stage;

    let (v, p) = (vertex.interface(), pixel.interface());
    let controls = [
        control_words(v, &[], &[], &[])?,
        control_words(p, &[], &[], &[])?,
    ];
    if v.stage != Stage::Vertex
        || p.stage != Stage::Pixel
        || v.wave_lowering != Some(nw_shader::wave::WaveLowering::LaneWave)
        || p.wave_lowering != Some(nw_shader::wave::WaveLowering::QuadWave)
        || p.params & !v.params != 0
        || p.targets == 0
    {
        return Err(Error::GuestInterface);
    }
    let targets = 32 - p.targets.leading_zeros();
    let Opened {
        context,
        physical,
        profile,
        family,
        limits,
        messages,
    } = open(index)?;
    graphics_support(&profile, &limits, v, p, targets)?;
    let features = Features {
        shader_int64: v.int64 || p.int64,
        maximal_reconvergence: true,
        graphics_stores: true,
        demote_to_helper: true,
        fragment_barycentric: p.barycentric,
        quad_control: true,
        ..Features::default()
    };
    let mut extensions = vec![
        ash::khr::shader_maximal_reconvergence::NAME,
        ash::khr::shader_quad_control::NAME,
    ];
    if p.barycentric {
        extensions.push(ash::khr::fragment_shader_barycentric::NAME);
    }
    // SAFETY: `open` gives a `physical` from `context` with a supported
    // profile, which means Vulkan 1.3 with the features `Gpu::new` always
    // enables, and a graphics and compute family of it. The checks above
    // found the requested features supported (quad control through the
    // pixel module's Quad-wave selection), the reconvergence, quad control
    // and barycentric ones only when the device has their extensions, which
    // need no instance extension.
    let mut gpu = unsafe { Gpu::new(context, physical, family, &extensions, features) }?;
    // SAFETY: `draw` needs a device that supports both modules with the
    // features they use enabled, which the checks above established, control
    // words that match each interface, which `control_words` checked, a
    // matching pair, and between 1 and 8 targets (a color target is at most
    // mrt7) within the device's attachment limits, and params within its
    // interface component limits, as checked above.
    let words = unsafe { draw(&mut gpu, [vertex, pixel], &controls, targets, clear) }?;
    drop(gpu);
    let (status, targets, pipeline) = words;
    Ok(GraphicsRun {
        profile,
        status,
        targets,
        messages: messages.take(),
        pipeline,
    })
}

/// Fails with [`Error::UnsupportedWave`] unless the device runs the vertex
/// module as `LaneWave` vertices and the pixel module as `QuadWave` quads,
/// and with [`Error::UnsupportedDevice`] unless it has `targets` color
/// attachments, the interface components, stores in both stages, demotion,
/// (for a pixel module that interpolates) fragment barycentrics and the
/// float controls the modules declare. The quad control and reconvergence
/// the pixel module needs come with its Quad-wave selection. O(1).
pub(crate) fn graphics_support(
    profile: &Profile,
    limits: &vk::PhysicalDeviceLimits,
    v: &Interface,
    p: &Interface,
    targets: u32,
) -> Result<(), Error> {
    let details = profile.details.as_ref().ok_or(Error::UnsupportedDevice)?;
    let feature = |name| has_feature(details, name);
    if !(runs_waves(details, v, vk::ShaderStageFlags::VERTEX)
        && runs_waves(details, p, vk::ShaderStageFlags::FRAGMENT))
    {
        return Err(Error::UnsupportedWave);
    }
    let supported = graphics_limits(limits, v, p, targets)
        && feature("vertexPipelineStoresAndAtomics")
        && feature("fragmentStoresAndAtomics")
        && feature("shaderDemoteToHelperInvocation")
        && (!p.barycentric || feature("fragmentShaderBarycentric"))
        && has_float_controls(details, v)
        && has_float_controls(details, p);
    if !supported {
        return Err(Error::UnsupportedDevice);
    }
    Ok(())
}

/// [`graphics_support`] for a mesh module `m` (#88) and pixel module `p`
/// with one target: the pixel module's waves, features and limits, and
/// the float controls and 64-bit integers of both. The mesh stage's own
/// workgroup, output, subgroup and reconvergence needs are
/// [`crate::mesh::check`]'s.
pub(crate) fn mesh_pixel_support(
    profile: &Profile,
    limits: &vk::PhysicalDeviceLimits,
    m: &Interface,
    p: &Interface,
) -> Result<(), Error> {
    let details = profile.details.as_ref().ok_or(Error::UnsupportedDevice)?;
    let feature = |name| has_feature(details, name);
    if !runs_waves(details, p, vk::ShaderStageFlags::FRAGMENT) {
        return Err(Error::UnsupportedWave);
    }
    let pixel_components = 4 * (32 - p.params.leading_zeros()) + p.pixel_builtin_components;
    let pixel_outputs = u64::from(p.targets.count_ones()) + 1 + u64::from(p.buffers);
    let supported = 1 <= limits.max_color_attachments
        && 1 <= limits.max_fragment_output_attachments
        && pixel_components <= limits.max_fragment_input_components
        && pixel_outputs <= u64::from(limits.max_fragment_combined_output_resources)
        && feature("fragmentStoresAndAtomics")
        && feature("shaderDemoteToHelperInvocation")
        && (!p.barycentric || feature("fragmentShaderBarycentric"))
        && (!m.int64 || feature("shaderInt64"))
        && has_float_controls(details, m)
        && has_float_controls(details, p);
    if !supported {
        return Err(Error::UnsupportedDevice);
    }
    Ok(())
}

fn graphics_limits(
    limits: &vk::PhysicalDeviceLimits,
    vertex: &Interface,
    pixel: &Interface,
    targets: u32,
) -> bool {
    // User-defined locations consume slots through the highest location, and
    // built-in inputs and outputs also count (VUID-RuntimeSpirv-Location-06272).
    let param_components = |params: u32| 4 * (32 - params.leading_zeros());
    let vertex_components = param_components(vertex.params) + 4; // Position
    let pixel_components = param_components(pixel.params) + pixel.pixel_builtin_components;
    // The combined output limit includes the color outputs, the status
    // storage buffer and any guest storage the fragment shader could write
    // (VUID-RuntimeSpirv-Location-06428).
    let pixel_outputs = u64::from(pixel.targets.count_ones()) + 1 + u64::from(pixel.buffers);
    targets <= limits.max_color_attachments
        && targets <= limits.max_fragment_output_attachments
        && vertex_components <= limits.max_vertex_output_components
        && pixel_components <= limits.max_fragment_input_components
        && pixel_outputs <= u64::from(limits.max_fragment_combined_output_resources)
}

/// A draw's status words, target pixels and pipeline creation time.
type Drawn = ([u32; 2], Vec<Vec<[u32; 4]>>, Duration);

/// Records and runs [`run_graphics`]'s draw: its status words, targets and
/// pipeline creation time.
///
/// # Safety
///
/// The caller must ensure that `gpu`'s device supports both modules, with
/// the features their interfaces need enabled, that each `controls` entry
/// holds its module's control words, that the pixel module's attributes are
/// params of the vertex module, that `targets` is between 1 and 8 and covers
/// the pixel module's color targets, and that nothing has been submitted on
/// `gpu`.
unsafe fn draw(
    gpu: &mut Gpu,
    modules: [&Module; 2],
    controls: &[Vec<u32>; 2],
    targets: u32,
    clear: [u32; 4],
) -> Result<Drawn, Error> {
    let format = vk::Format::R32G32B32A32_UINT;
    let pixel_bytes = 16;
    let mut buffers = Vec::with_capacity(2);
    for words in controls {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        // SAFETY: `bytes` holds at least the status word. The usage is one
        // storage flag.
        let buffer = unsafe {
            gpu.buffer(
                bytes.len(),
                vk::BufferUsageFlags::STORAGE_BUFFER,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            )
        }?;
        // SAFETY: `buffer` is new, unmapped and host-visible, with
        // `bytes.len()` bytes, and nothing has been submitted.
        unsafe { gpu.upload(buffer, &bytes) }?;
        buffers.push(buffer);
    }
    let size = (targets * TARGET_EXTENT * TARGET_EXTENT) as usize * pixel_bytes;
    // SAFETY: `size` is non-zero, as `targets` is at least 1. The usage is one
    // transfer flag.
    let readback = unsafe {
        gpu.buffer(
            size,
            vk::BufferUsageFlags::TRANSFER_DST,
            vk::MemoryPropertyFlags::HOST_VISIBLE,
        )
    }?;
    // A module with no guest buffers declares only its control binding, at
    // its interface's descriptor set: 0 for the vertex module, 1 for the
    // pixel module.
    let stages = [vk::ShaderStageFlags::VERTEX, vk::ShaderStageFlags::FRAGMENT];
    let code = modules.map(Module::bytes);
    let begin = Instant::now();
    let mut set_layouts = Vec::with_capacity(2);
    for stage in stages {
        // SAFETY: one binding is within every device's limit.
        set_layouts.push(unsafe { storage_set_layout(gpu, 1, stage) }?);
    }
    // SAFETY: `gpu` owns both set layouts; no push ranges are passed.
    let layout = unsafe { pipeline_layout(gpu, &set_layouts, &[]) }?;
    let mut shaders = Vec::with_capacity(2);
    for code in &code {
        // SAFETY: the precondition gives modules the device supports with
        // their features enabled. A `Module` only comes from the `nw_shader`
        // emitter, whose output is SPIR-V for Vulkan 1.3 (checked by
        // `spirv-val` over its fixtures, and here by the validation layer,
        // whose messages fail the run).
        shaders.push(unsafe { shader(gpu, code) }?);
    }
    let formats = vec![format; targets as usize];
    // SAFETY: the emitter gives the vertex module a `main` vertex entry point
    // with no vertex inputs, writing the position and a `u32x4` output per
    // param, and the pixel module a `main` fragment entry point reading
    // per-vertex `u32x4` inputs at its attributes' locations, which are
    // params of the vertex module by the precondition, and writing `u32x4`
    // outputs at locations below `targets`, matching the integer formats.
    // Their resources are their control bindings at sets 0 and 1, which
    // `layout` holds, and `R32G32B32A32_UINT` supports color attachments.
    let pipeline = unsafe {
        graphics_pipeline(
            gpu,
            layout,
            Geometry::Vertex(
                shaders[0],
                &vk::PipelineVertexInputStateCreateInfo::default(),
            ),
            shaders[1],
            &formats,
        )
    }?;
    let created_in = begin.elapsed();
    drop(code);
    let mut sets = Vec::with_capacity(2);
    for (&set_layout, &buffer) in set_layouts.iter().zip(&buffers) {
        // SAFETY: each layout has one binding, from `storage_set_layout`, and
        // each control buffer is a storage buffer of `gpu` within the range
        // limit, since `control_words` bounds its words.
        sets.push(unsafe { storage_set(gpu, set_layout, &[buffer]) }?);
    }
    let images = (0..targets)
        .map(|_| target(gpu, format).map(|(image, view)| (image, view, format)))
        .collect::<Result<Vec<_>, _>>()?;
    let commands = gpu.begin()?;
    let clear = vk::ClearValue {
        color: vk::ClearColorValue { uint32: clear },
    };
    // SAFETY: `commands` is recording outside rendering, by `begin`. The
    // targets are new and unused, from `target`, and the pipeline came from
    // `graphics_pipeline` with their format, one per target. `sets` are
    // `layout`'s, holding the control buffers, whose words the modules only
    // read below `control_words()` and whose uploads submission makes
    // visible. The draw fetches no vertices, and `readback` has room for
    // every target.
    unsafe {
        record_rendering(
            gpu,
            commands,
            Rendering {
                pipeline,
                sets: Some((layout, &sets)),
                targets: &images,
                clear,
                mesh: None,
            },
            (readback, 0),
            None,
            None,
        )
    }?;
    let shaders_write = (
        vk::PipelineStageFlags2::VERTEX_SHADER | vk::PipelineStageFlags2::FRAGMENT_SHADER,
        SHADER_WRITE.1,
    );
    // SAFETY: `commands` is recording outside rendering. These stages and
    // accesses need no optional feature beyond those enabled.
    unsafe {
        gpu.barrier(commands, shaders_write, HOST_READ);
        gpu.barrier(commands, COPY_WRITE, HOST_READ);
    }
    // SAFETY: `vkEndCommandBuffer` needs a recording command buffer outside
    // rendering and queries, and exclusive access to its pool, which `begin`
    // and `&mut Gpu` give.
    unsafe { gpu.device().end_command_buffer(commands) }?;
    if !gpu.context().messages().is_empty() {
        return Err(Error::Validation);
    }
    // SAFETY: `commands` is executable, came from `gpu` and was not submitted.
    // The barriers above order the shaders' and copies' writes before host
    // reads, and nothing else is pending. `gpu` owns every object used.
    unsafe { gpu.submit(commands, &[], &[]) }?;
    let mut status = [0; 2];
    for (k, buffer) in buffers.into_iter().enumerate() {
        // SAFETY: each buffer is unmapped and host-visible. The completed
        // upload initialized it, the draw's writes were made available to the
        // host by the barrier, and nothing is pending.
        let bytes = unsafe { gpu.download(buffer) }?;
        let word = Interface::STATUS_WORD as usize * 4;
        status[k] = u32::from_le_bytes(bytes[word..word + 4].try_into().expect("four bytes"));
    }
    // SAFETY: as above, for the copies' writes.
    let bytes = unsafe { gpu.download(readback) }?;
    let pixels: Vec<[u32; 4]> = bytes
        .as_chunks::<16>()
        .0
        .iter()
        .map(|p| {
            let (words, _) = p.as_chunks::<4>();
            std::array::from_fn(|c| u32::from_le_bytes(words[c]))
        })
        .collect();
    let per_target = (TARGET_EXTENT * TARGET_EXTENT) as usize;
    Ok((
        status,
        pixels.chunks(per_target).map(<[_]>::to_vec).collect(),
        created_in,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn descriptor_admission_checks_every_limit_including_control() {
        let profile = wave_device(32, 32, "");
        let mut interface = compute_module(32).interface().clone();
        for count in [4, 25, 129] {
            interface.buffers = count - FIRST_BUFFER_BINDING;
            let limits = vk::PhysicalDeviceLimits {
                max_per_stage_descriptor_storage_buffers: count,
                max_descriptor_set_storage_buffers: count,
                max_per_stage_resources: count,
                ..Default::default()
            };
            assert_eq!(check_support(&profile, &limits, &interface), Ok(32));
            for dimension in 0..3 {
                let mut restricted = limits;
                match dimension {
                    0 => restricted.max_per_stage_descriptor_storage_buffers -= 1,
                    1 => restricted.max_descriptor_set_storage_buffers -= 1,
                    _ => restricted.max_per_stage_resources -= 1,
                }
                assert_eq!(
                    check_support(&profile, &restricted, &interface),
                    Err(Error::UnsupportedDevice),
                    "descriptor count {count}, limited dimension {dimension}"
                );
            }
        }
        interface.buffers = u32::MAX;
        assert_eq!(
            check_support(&profile, &vk::PhysicalDeviceLimits::default(), &interface),
            Err(Error::UnsupportedDevice)
        );
    }

    #[test]
    fn compute_admission_rejects_an_overflowing_guest_workgroup() {
        let profile = wave_device(32, 32, "");
        let mut interface = compute_module(32).interface().clone();
        // The unchecked product could overflow even a u64 when computing
        // the guest thread count before validating the selected host shape.
        interface.local_size = [u32::MAX; 3];
        assert_eq!(
            check_support(&profile, &vk::PhysicalDeviceLimits::default(), &interface),
            Err(Error::GuestInterface),
        );
    }

    #[test]
    fn compute_admission_rejects_mesh_stage_with_compute_shaped_workgroup() {
        let profile = wave_device(32, 64, "");
        let mut interface = compute_module(64).interface().clone();
        let limits = vk::PhysicalDeviceLimits {
            max_compute_shared_memory_size: 49152,
            max_per_stage_descriptor_storage_buffers: 16,
            max_descriptor_set_storage_buffers: 16,
            max_per_stage_resources: 16,
            ..Default::default()
        };
        assert_eq!(check_support(&profile, &limits, &interface), Ok(64));
        // Native mesh lowering uses the same subgroup and workgroup shape,
        // but a mesh entry point must not reach a compute pipeline.
        interface.stage = Stage::Geometry;
        assert_eq!(
            check_support(&profile, &limits, &interface),
            Err(Error::GuestInterface)
        );
    }

    #[test]
    fn graphics_limits_count_stage_locations_builtins_and_storage() {
        use nw_shader::{ssa::Stage, testing::graphics_programs};

        let vertex = graphics_programs::module(32, Stage::Vertex).unwrap();
        let pixel = graphics_programs::module(32, Stage::Pixel).unwrap();
        let mut v = vertex.interface().clone();
        let mut p = pixel.interface().clone();
        let mut limits = vk::PhysicalDeviceLimits {
            max_color_attachments: 8,
            max_fragment_output_attachments: 8,
            max_vertex_output_components: 128,
            max_fragment_input_components: 16,
            max_fragment_combined_output_resources: 4,
            ..Default::default()
        };
        // A sparse vertex location neither disappears from the vertex check
        // nor consumes fragment input slots if the pixel shader does not use it.
        v.params |= 1 << 30;
        assert!(graphics_limits(&limits, &v, &p, 3));
        v.params |= 1 << 31;
        assert!(!graphics_limits(&limits, &v, &p, 3));
        v.params &= !(1 << 31);

        limits.max_fragment_input_components -= 1;
        assert!(!graphics_limits(&limits, &v, &p, 3));
        limits.max_fragment_input_components += 1;

        p.targets |= 1 << 3;
        assert!(!graphics_limits(&limits, &v, &p, 4));
        p.targets = 0b1000_0011;
        assert!(graphics_limits(&limits, &v, &p, 8));
        p.buffers = 1;
        assert!(!graphics_limits(&limits, &v, &p, 8));
        limits.max_fragment_combined_output_resources += 1;
        assert!(graphics_limits(&limits, &v, &p, 8));
        limits.max_fragment_output_attachments -= 1;
        assert!(!graphics_limits(&limits, &v, &p, 8));
    }

    /// A device whose subgroups have `min..=max` lanes, with every feature
    /// the compute wave lowerings need unless `without` names it.
    fn wave_device(min: u32, max: u32, without: &str) -> Profile {
        use nw_shader::wave::{operations, stages};
        let mut profile = crate::tests::profile(Some(Vec::new()));
        let details = profile.details.as_mut().unwrap();
        details.min_subgroup_size = min;
        details.max_subgroup_size = max;
        details.subgroup_stages = stages::COMPUTE | stages::FRAGMENT | stages::VERTEX;
        details.subgroup_operations =
            operations::BASIC | operations::BALLOT | operations::SHUFFLE | operations::QUAD;
        details.required_subgroup_stages = stages::COMPUTE;
        details.max_workgroup_subgroups = 32;
        details.max_workgroup_size = [1024, 1024, 64];
        details.max_workgroup_invocations = 1024;
        details.features = [
            "subgroupSizeControl",
            "computeFullSubgroups",
            "shaderMaximalReconvergence",
            "shaderInt64",
            "shaderRoundingModeRTEFloat32",
            "shaderSignedZeroInfNanPreserveFloat32",
        ]
        .into_iter()
        .map(|name| (name, name != without))
        .collect();
        profile
    }

    fn compute_module(wave: u32) -> Module {
        let native = nw_shader::wave::WaveLowering::Native { subgroup: wave };
        lowered_module(wave, native)
    }

    fn lowered_module(wave: u32, lowering: nw_shader::wave::WaveLowering) -> Module {
        use nw_shader::{testing, translate::TranslateOptions};
        let mut options = TranslateOptions::compute(wave, 0);
        options.strict_mode_writes = true;
        let (function, plan) =
            testing::compile_planned(&[testing::asm::S_ENDPGM], 0x1000, &options).unwrap();
        nw_shader::spirv::emit_compute_lowered(&function, &plan, [64, 1, 1], 0, lowering).unwrap()
    }

    #[test]
    fn compute_runs_only_the_selected_and_implemented_wave_lowering() {
        let limits = vk::PhysicalDeviceLimits {
            max_compute_work_group_invocations: 1024,
            max_compute_work_group_size: [1024, 1024, 64],
            max_compute_shared_memory_size: 49152,
            max_per_stage_descriptor_storage_buffers: 16,
            max_descriptor_set_storage_buffers: 16,
            max_per_stage_resources: 16,
            ..Default::default()
        };
        let check = |profile: &Profile, wave| {
            check_support(profile, &limits, compute_module(wave).interface())
        };
        // A 32-lane-only host selects Paired for wave64: it runs the Paired
        // module with 32-lane subgroups, and refuses the Native wave64 one.
        use nw_shader::wave::WaveLowering::{Native, Paired};
        let paired = lowered_module(64, Paired);
        let nvidia = wave_device(32, 32, "");
        assert_eq!(check(&nvidia, 32), Ok(32));
        assert_eq!(check(&nvidia, 64), Err(Error::UnsupportedWave));
        assert_eq!(check_support(&nvidia, &limits, paired.interface()), Ok(32));
        // A host with 64-lane subgroups runs wave64 natively, never paired.
        let amd = wave_device(32, 64, "");
        assert_eq!(check(&amd, 32), Ok(32));
        assert_eq!(check(&amd, 64), Ok(64));
        assert_eq!(
            check_support(&amd, &limits, paired.interface()),
            Err(Error::UnsupportedWave)
        );
        let only64 = wave_device(64, 64, "");
        assert_eq!(check(&only64, 32), Err(Error::UnsupportedWave));
        for missing in [
            "subgroupSizeControl",
            "computeFullSubgroups",
            "shaderMaximalReconvergence",
        ] {
            for wave in [32, 64] {
                assert_eq!(
                    check(&wave_device(32, 64, missing), wave),
                    Err(Error::UnsupportedWave),
                    "{missing}"
                );
            }
            assert_eq!(
                check_support(&wave_device(32, 32, missing), &limits, paired.interface()),
                Err(Error::UnsupportedWave),
                "{missing}"
            );
        }
        // A graphics module has no compute wave lowering.
        let vertex =
            nw_shader::testing::graphics_programs::module(32, nw_shader::ssa::Stage::Vertex)
                .unwrap();
        assert_eq!(
            check_support(&amd, &limits, vertex.interface()),
            Err(Error::GuestInterface)
        );
        // A module whose recorded lowering differs from the selection is
        // refused even where both would fit the device. Its host workgroup is
        // kept consistent with the lowering it claims, so the selection is
        // what refuses it.
        let mut interface = compute_module(64).interface().clone();
        assert_eq!(interface.host_local_size, [64, 1, 1]);
        interface.wave_lowering = Some(Paired);
        interface.host_local_size = [32, 1, 1];
        assert_eq!(
            check_support(&amd, &limits, &interface),
            Err(Error::UnsupportedWave)
        );
        assert_eq!(
            nw_shader::wave::select(
                nw_shader::ssa::Stage::Compute,
                64,
                64,
                &nvidia.details.as_ref().unwrap().waves()
            ),
            Ok(Paired)
        );
        // A host workgroup that is not the lowering's for the guest
        // workgroup, or a lowering that cannot carry the guest wave, is an
        // interface error.
        let mut interface = compute_module(32).interface().clone();
        assert_eq!(interface.host_local_size, [32, 2, 1]);
        for host in [[64, 1, 1], [32, 1, 1], [32, 2, 2]] {
            interface.host_local_size = host;
            assert_eq!(
                check_support(&amd, &limits, &interface),
                Err(Error::GuestInterface)
            );
        }
        let mut interface = compute_module(64).interface().clone();
        interface.wave_lowering = Some(Native { subgroup: 32 });
        assert_eq!(
            check_support(&amd, &limits, &interface),
            Err(Error::GuestInterface)
        );
        // The host workgroup's limits are the selection's: one subgroup per
        // guest wave.
        let mut one_subgroup = wave_device(32, 64, "");
        one_subgroup
            .details
            .as_mut()
            .unwrap()
            .max_workgroup_subgroups = 1;
        assert_eq!(check(&one_subgroup, 32), Err(Error::UnsupportedWave));
        assert_eq!(check(&one_subgroup, 64), Ok(64));
    }

    thread_local! {
        static CONTENT_WORK: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    pub(super) fn record_comparison(words: usize) {
        CONTENT_WORK.with(|work| {
            let (comparisons, compared_words) = work.get();
            work.set((comparisons + 1, compared_words + words));
        });
    }

    fn buffer(base: u64, words: usize, value: u32) -> GuestBuffer {
        GuestBuffer {
            base,
            words: vec![value; words],
        }
    }

    #[test]
    fn sharing_keeps_first_aliases_and_rejects_other_overlaps() {
        let a = buffer(32, 4, 7);
        let b = buffer(16, 4, 9); // touches a, without overlapping it
        let c = buffer(u64::MAX - 3, 2, 11); // endpoint must not wrap
        let bindings = [a.clone(), b.clone(), a.clone(), c.clone(), b, c];
        assert_eq!(shared_bindings(&bindings).unwrap(), [0, 1, 0, 3, 1, 3]);
        assert_eq!(shared_bindings(&[]).unwrap(), Vec::<usize>::new());
        for other in [
            buffer(36, 4, 7), // partial overlap
            buffer(32, 2, 7), // contained, same start
            buffer(36, 2, 7), // contained, different start
            buffer(32, 4, 8), // same range, divergent words
        ] {
            for pair in [[a.clone(), other.clone()], [other.clone(), a.clone()]] {
                assert_eq!(shared_bindings(&pair), Err(Error::GuestInterface));
            }
        }
    }

    // Independent small-input oracle: the old all-pairs contract.
    fn pairwise(bindings: &[GuestBuffer]) -> Result<Vec<usize>, Error> {
        let mut representatives: Vec<_> = (0..bindings.len()).collect();
        for (i, a) in bindings.iter().enumerate() {
            for (j, b) in bindings[..i].iter().enumerate() {
                let a_end = u128::from(a.base) + 4 * a.words.len() as u128;
                let b_end = u128::from(b.base) + 4 * b.words.len() as u128;
                if u128::from(a.base) < b_end && u128::from(b.base) < a_end {
                    if a != b {
                        return Err(Error::GuestInterface);
                    }
                    representatives[i] = representatives[i].min(j);
                }
            }
        }
        Ok(representatives)
    }

    #[test]
    fn sorted_sharing_matches_pairwise_ranges() {
        let mut seed = 0x1234_5678u32;
        for _ in 0..1024 {
            let mut bindings = Vec::new();
            for _ in 0..8 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                bindings.push(buffer(
                    u64::from(seed % 16) * 4,
                    ((seed >> 8) % 4 + 1) as usize,
                    (seed >> 16) % 3,
                ));
            }
            assert_eq!(shared_bindings(&bindings), pairwise(&bindings));
        }
    }

    #[test]
    fn sharing_compares_each_alias_contents_once() {
        for count in [256, 512, 1024] {
            let bindings = vec![buffer(4096, 64, 17); count];
            CONTENT_WORK.with(|work| work.set((0, 0)));
            assert_eq!(shared_bindings(&bindings).unwrap(), vec![0; count]);
            let cost = CONTENT_WORK.with(Cell::get);
            assert_eq!(cost, (count - 1, (count - 1) * 64));
            eprintln!("{count} aliases: {} comparisons, {} words", cost.0, cost.1);
        }
    }
}
