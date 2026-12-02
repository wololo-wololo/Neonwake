//! Runs lowered guest compute modules on one device, under validation.
//!
//! This is a check harness for NW-20, not the runtime executor: buffers are
//! uploaded from and read back to host vectors rather than bound from canonical
//! guest memory through the scheduler.

use ash::vk;
use nw_shader::resources::ResourceSnapshot;
use nw_shader::spirv::{FIRST_BUFFER_BINDING, Interface, Module};

use crate::check::{HOST_READ, SHADER_WRITE, compute_pipeline, record_dispatch, same_device};
use crate::gpu::{Buffer, Features, Gpu};
use crate::{Context, Error, Profile, profiles};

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
const MAX_BUFFER_BYTES: usize = 1 << 27;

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
    let control = control_words(interface, user_data, table.words(), buffers)?;
    let shared = shared_bindings(buffers)?;
    if !(1..=65535).contains(&groups) {
        return Err(Error::GuestInterface);
    }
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
    check_support(&profile, &limits, interface)?;
    let features = Features {
        subgroup_size_control: true,
        shader_int64: interface.int64,
        maximal_reconvergence: true,
        zero_initialize_workgroup_memory: interface.lds_bytes > 0,
    };
    let extensions = [ash::khr::shader_maximal_reconvergence::NAME];
    // SAFETY: `physical` came from `context`, and a supported profile means
    // Vulkan 1.3 with the features `Gpu::new` always enables. `family` is a
    // graphics and compute family of it. `check_support` found the optional
    // features supported, the reconvergence one only when the device has its
    // extension, which needs no instance extension.
    let mut gpu = unsafe { Gpu::new(context, physical, family, &extensions, features) }?;
    // SAFETY: `run` needs a module this device supports, with every feature it
    // uses enabled, which `check_support` established, and control and buffer
    // words that match its interface, which `control_words` checked.
    let words = unsafe { run(&mut gpu, module, &control, buffers, &shared, groups) }?;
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
    })
}

/// The control binding's words: status, user data, each bound base, then the
/// flattened table.
fn control_words(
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
    let mut words = vec![0];
    words.extend_from_slice(&user_data[..user]);
    for buffer in buffers {
        words.extend([buffer.base as u32, (buffer.base >> 32) as u32]);
    }
    words.extend_from_slice(&table[..slots]);
    debug_assert_eq!(words.len(), interface.control_words() as usize);
    Ok(words)
}

/// For each binding, the index of the first binding naming the same guest
/// range, which it shares a host buffer with. O(b log b + w) time and O(b)
/// memory for b bindings and w words. Callers reject empty bindings first.
fn shared_bindings(buffers: &[GuestBuffer]) -> Result<Vec<usize>, Error> {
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

/// Fails with [`Error::UnsupportedWave`] unless the device can require the
/// module's wave size for compute, reconverge maximally, and has every
/// subgroup operation and feature it uses, and with [`Error::UnsupportedDevice`] unless its limits fit
/// the workgroup and bindings.
fn check_support(
    profile: &Profile,
    limits: &vk::PhysicalDeviceLimits,
    interface: &Interface,
) -> Result<(), Error> {
    let details = profile.details.as_ref().ok_or(Error::UnsupportedDevice)?;
    let feature = |name| details.features.iter().any(|&(n, on)| n == name && on);
    let compute = vk::ShaderStageFlags::COMPUTE.as_raw();
    let mut operations = vk::SubgroupFeatureFlags::BASIC | vk::SubgroupFeatureFlags::BALLOT;
    if interface.shuffle {
        operations |= vk::SubgroupFeatureFlags::SHUFFLE;
    }
    let wave = interface.wave_size;
    let wave_ok = feature("subgroupSizeControl")
        && (details.min_subgroup_size..=details.max_subgroup_size).contains(&wave)
        && details.required_subgroup_stages & compute != 0
        && details.subgroup_stages & compute != 0
        && details.subgroup_operations & operations.as_raw() == operations.as_raw()
        && feature("shaderMaximalReconvergence")
        && (!interface.int64 || feature("shaderInt64"));
    if !wave_ok {
        return Err(Error::UnsupportedWave);
    }
    let [x, y, z] = interface.local_size;
    // Each factor is a u32, so the product fits in a u64.
    let invocations = u64::from(x) * u64::from(y) * u64::from(z);
    let subgroups = invocations.div_ceil(u64::from(wave));
    let descriptors = FIRST_BUFFER_BINDING
        .checked_add(interface.buffers)
        .ok_or(Error::UnsupportedDevice)?;
    let fits = invocations <= u64::from(limits.max_compute_work_group_invocations)
        && subgroups <= u64::from(details.max_workgroup_subgroups)
        && interface.lds_bytes <= limits.max_compute_shared_memory_size
        && (interface.lds_bytes == 0 || feature("shaderZeroInitializeWorkgroupMemory"))
        && (!interface.float32
            || feature("shaderRoundingModeRTEFloat32")
                && feature("shaderSignedZeroInfNanPreserveFloat32"))
        && (!interface.denorm_preserve32 || feature("shaderDenormPreserveFloat32"))
        && [x, y, z]
            .iter()
            .zip(limits.max_compute_work_group_size)
            .all(|(&d, max)| d <= max)
        && descriptors <= limits.max_per_stage_descriptor_storage_buffers
        && descriptors <= limits.max_descriptor_set_storage_buffers
        && descriptors <= limits.max_per_stage_resources;
    if !fits {
        return Err(Error::UnsupportedDevice);
    }
    Ok(())
}

/// Uploads the bindings, dispatches and reads every binding back.
///
/// # Safety
///
/// The caller must ensure that `gpu`'s device supports `module`, with the
/// features its interface needs enabled and its workgroup and bindings within
/// limits, that `control` has the interface's control words, that `buffers`
/// has one entry of at most `2^27` bytes per buffer binding, that `shared`
/// came from [`shared_bindings`] for `buffers`, that `groups` is between 1 and
/// 65535, and that nothing has been submitted on `gpu`.
unsafe fn run(
    gpu: &mut Gpu,
    module: &Module,
    control: &[u32],
    buffers: &[GuestBuffer],
    shared: &[usize],
    groups: u32,
) -> Result<Vec<Vec<u32>>, Error> {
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
    // SAFETY: the precondition gives a module the device supports, with its
    // bindings and workgroup within limits. A `Module` only comes from
    // `emit_compute`, which rejects a function that fails SSA verification
    // or whose operand types it cannot lower, and otherwise emits SPIR-V for
    // Vulkan 1.3 (checked by `spirv-val` over `nw-shader`'s fixtures, and by
    // the validation layer here, whose messages fail the run) declaring exactly `1 + buffers` storage buffers at set 0, no push
    // constants, and the workgroup size its interface states. The workgroup
    // has at most `maxComputeWorkgroupSubgroups` subgroups of the required
    // size, which `check_support` found allowed for compute.
    let pipeline = unsafe {
        compute_pipeline(
            gpu,
            &module.bytes(),
            FIRST_BUFFER_BINDING + interface.buffers,
            0,
            Some(interface.wave_size),
        )
    }?;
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
    Ok(std::iter::once(words[0].clone())
        .chain(slots.iter().map(|&k| words[k].clone()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn descriptor_admission_checks_every_limit_including_control() {
        let mut profile = crate::tests::profile(Some(Vec::new()));
        let details = profile.details.as_mut().unwrap();
        let compute = vk::ShaderStageFlags::COMPUTE.as_raw();
        details.features = vec![
            ("subgroupSizeControl", true),
            ("shaderMaximalReconvergence", true),
        ];
        details.min_subgroup_size = 32;
        details.max_subgroup_size = 32;
        details.required_subgroup_stages = compute;
        details.subgroup_stages = compute;
        details.subgroup_operations =
            (vk::SubgroupFeatureFlags::BASIC | vk::SubgroupFeatureFlags::BALLOT).as_raw();
        details.max_workgroup_subgroups = 4;
        let mut interface = Interface {
            wave_size: 32,
            local_size: [32, 1, 1],
            user_data_words: 0,
            buffers: 0,
            int64: false,
            shuffle: false,
            float32: false,
            denorm_preserve32: false,
            table_words: 0,
            lds_bytes: 0,
        };
        for count in [4, 25, 129] {
            interface.buffers = count - FIRST_BUFFER_BINDING;
            let limits = vk::PhysicalDeviceLimits {
                max_compute_work_group_invocations: 128,
                max_compute_work_group_size: [128, 128, 64],
                max_per_stage_descriptor_storage_buffers: count,
                max_descriptor_set_storage_buffers: count,
                max_per_stage_resources: count,
                ..Default::default()
            };
            assert_eq!(check_support(&profile, &limits, &interface), Ok(()));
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
