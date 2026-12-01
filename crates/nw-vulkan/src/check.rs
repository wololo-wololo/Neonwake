//! Validated buffer round trip: host -> device-local -> host.

use std::mem::ManuallyDrop;
use std::ptr;

use ash::{Device, vk};

use crate::{Context, Error, Profile};

const TIMEOUT_NS: u64 = 10_000_000_000;
const CHECK_BYTES: usize = 64 << 10;

/// Result of the round trip on one device.
#[derive(Debug)]
pub struct CopyCheck {
    pub profile: Profile,
    /// Whether the bytes matched, or why the copy did not complete.
    pub result: Result<bool, Error>,
    /// IDs of validation warnings and errors, including any from teardown.
    pub messages: Vec<String>,
}

impl CopyCheck {
    pub fn passed(&self) -> bool {
        self.result == Ok(true) && self.messages.is_empty()
    }
}

/// Finds a memory type with every `required` flag. Types with any flag outside
/// the basic set are skipped, because some need a feature that is not enabled.
fn memory_type(
    properties: &vk::PhysicalDeviceMemoryProperties,
    allowed_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    let basic = vk::MemoryPropertyFlags::DEVICE_LOCAL
        | vk::MemoryPropertyFlags::HOST_VISIBLE
        | vk::MemoryPropertyFlags::HOST_COHERENT
        | vk::MemoryPropertyFlags::HOST_CACHED;
    (0u32..)
        .zip(properties.memory_types_as_slice())
        .find(|(index, kind)| {
            allowed_bits & (1 << index) != 0
                && kind.property_flags.contains(required)
                && basic.contains(kind.property_flags)
        })
        .map(|(index, _)| index)
}

#[derive(Clone, Copy)]
struct Buffer {
    handle: vk::Buffer,
    memory: vk::DeviceMemory,
    size: usize,
}

/// Owns every object used by one round trip, on one thread.
struct Gpu {
    // Safety invariant: each handle below is null or a live child of `device`,
    // created without a custom allocator and owned only by this value.
    buffers: Vec<Buffer>,
    pool: vk::CommandPool,
    fence: vk::Fence,
    // Safety invariant: live child of the instance in `context`.
    device: Device,
    // Safety invariant: queue 0 of the family that `pool` uses, if not null.
    queue: vk::Queue,
    // Safety invariant: if false, no submitted work is pending on `device`.
    in_flight: bool,
    // Safety invariant: initialized until `Drop::drop` runs.
    context: ManuallyDrop<Context>,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.in_flight {
            // Completion is unknown, so destroying anything could free memory
            // still in use. Leak it all, including the instance and loader.
            return;
        }
        for buffer in &self.buffers {
            // SAFETY: `vkDestroyBuffer` needs a null or live handle that pending
            // work does not use. The handle invariant and `!in_flight` prove
            // that, and `&mut self` gives exclusive access.
            unsafe { self.device.destroy_buffer(buffer.handle, None) };
            // SAFETY: as above for `vkFreeMemory`, which also unmaps the memory.
            // Its only buffer was just destroyed, and no mapped pointer is kept.
            unsafe { self.device.free_memory(buffer.memory, None) };
        }
        // SAFETY: as above for `vkDestroyFence`.
        unsafe { self.device.destroy_fence(self.fence, None) };
        // SAFETY: as above for `vkDestroyCommandPool`, which also frees its
        // command buffers. None of them is pending, as `!in_flight`.
        unsafe { self.device.destroy_command_pool(self.pool, None) };
        // SAFETY: `vkDestroyDevice` needs a live device with no children or
        // pending work. All children were just destroyed, `!in_flight` covers
        // the work, and `&mut self` gives exclusive access.
        unsafe { self.device.destroy_device(None) };
        // SAFETY: `ManuallyDrop::drop` needs an initialized value that is not
        // used again. The field invariant proves the first; this is its last
        // use. Its only child, the device, was just destroyed.
        unsafe { ManuallyDrop::drop(&mut self.context) };
    }
}

impl Gpu {
    /// # Safety
    ///
    /// The caller must ensure that `physical` was enumerated from the instance
    /// in `context`, supports Vulkan 1.3 and `synchronization2`, and that
    /// `family` is one of its queue families, with at least one queue.
    unsafe fn new(
        context: Context,
        physical: vk::PhysicalDevice,
        family: u32,
    ) -> Result<Self, Error> {
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let mut features = vk::PhysicalDeviceVulkan13Features::default().synchronization2(true);
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .push_next(&mut features);
        // SAFETY: `vkCreateDevice` needs a live physical device, an existing
        // queue family with enough queues, and supported features. This
        // function's preconditions give all three, as only one queue and
        // `synchronization2` are requested. `info` borrows locals that outlive
        // the call. The new device is owned by the returned `Gpu`.
        let device = unsafe { context.instance.create_device(physical, &info, None) }?;
        // SAFETY: `vkGetDeviceQueue` needs a queue created with the device.
        // Queue 0 of `family` was requested above, without creation flags.
        let queue = unsafe { device.get_device_queue(family, 0) };
        let mut gpu = Self {
            buffers: Vec::new(),
            pool: vk::CommandPool::null(),
            fence: vk::Fence::null(),
            device,
            queue,
            in_flight: false,
            context: ManuallyDrop::new(context),
        };
        let info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
        // SAFETY: `vkCreateCommandPool` needs a live device and one of its
        // requested queue families, both established above. The handle is
        // stored in its owning field, which keeps that field's invariant.
        gpu.pool = unsafe { gpu.device.create_command_pool(&info, None) }?;
        // SAFETY: `vkCreateFence` needs a live device and valid info; the
        // default is an unsignaled fence. Its owning field stores the handle.
        gpu.fence = unsafe {
            gpu.device
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }?;
        Ok(gpu)
    }

    /// Creates a buffer bound at offset 0 of its own allocation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `size` is not zero, `usage` is a non-empty
    /// combination of transfer flags, and `properties` came from the physical
    /// device of `self.device`.
    ///
    /// If this succeeds, the returned handles are live until `self` is dropped,
    /// and the memory has every `required` flag and at least `size` bytes.
    unsafe fn buffer(
        &mut self,
        size: usize,
        usage: vk::BufferUsageFlags,
        required: vk::MemoryPropertyFlags,
        properties: &vk::PhysicalDeviceMemoryProperties,
    ) -> Result<Buffer, Error> {
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `vkCreateBuffer` needs a live device, a non-zero size and
        // valid usage, given by the invariant and preconditions. If `size` is
        // too large for the device, it fails with an error.
        let handle = unsafe { self.device.create_buffer(&info, None) }?;
        // Record ownership before anything else can fail.
        let index = self.buffers.len();
        self.buffers.push(Buffer {
            handle,
            memory: vk::DeviceMemory::null(),
            size,
        });

        // SAFETY: `vkGetBufferMemoryRequirements` needs a live buffer of this
        // device, which was just created.
        let needs = unsafe { self.device.get_buffer_memory_requirements(handle) };
        let kind =
            memory_type(properties, needs.memory_type_bits, required).ok_or(Error::NoMemoryType)?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(kind);
        // SAFETY: `vkAllocateMemory` needs a live device, a non-zero size and a
        // memory type index that exists and needs no extra feature. The size is
        // at least `size`, and `memory_type` only returns an index from this
        // device's list whose flags are all in the basic set. The handle is
        // stored in its owning entry, which keeps that field's invariant.
        self.buffers[index].memory = unsafe { self.device.allocate_memory(&info, None) }?;
        let buffer = self.buffers[index];
        // SAFETY: `vkBindBufferMemory` needs an unbound buffer and memory of an
        // allowed type, with enough space at an aligned offset. Both handles
        // are new, `kind` is in `memory_type_bits`, the allocation has the
        // required size and 0 is always aligned.
        unsafe {
            self.device
                .bind_buffer_memory(buffer.handle, buffer.memory, 0)
        }?;
        Ok(buffer)
    }

    /// Maps the buffer's whole allocation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `buffer` was returned by [`Self::buffer`] on
    /// `self` with `HOST_VISIBLE` memory, and that it is not already mapped.
    ///
    /// If this succeeds, the pointer is non-null and valid for reads and writes
    /// of `buffer.size` bytes until the memory is unmapped or freed. The caller
    /// must not access those bytes while the device may be using them.
    unsafe fn map(&self, buffer: Buffer) -> Result<*mut u8, Error> {
        // SAFETY: `vkMapMemory` needs live, host-visible, unmapped memory and a
        // range inside it. The preconditions give the first three, and offset 0
        // with `WHOLE_SIZE` is the whole non-empty allocation.
        let pointer = unsafe {
            self.device.map_memory(
                buffer.memory,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )
        }?;
        Ok(pointer.cast())
    }

    /// # Safety
    ///
    /// As for [`Self::map`]. The caller must also ensure that `input` is exactly
    /// `buffer.size` bytes long, and that no pending work uses `buffer`.
    unsafe fn upload(&self, buffer: Buffer, input: &[u8]) -> Result<(), Error> {
        // SAFETY: this function's preconditions include those of `map`.
        let target = unsafe { self.map(buffer) }?;
        // SAFETY: `copy_nonoverlapping::<u8>` needs a source valid for reads and
        // a target valid for writes of `input.len()` bytes, with no overlap. `u8`
        // needs no alignment. `input` is a live slice, and the target is valid
        // for `buffer.size == input.len()` bytes by `map`'s postcondition. The
        // new mapping is separate from Rust memory, and no pending work uses it.
        // Afterwards, those bytes are initialized.
        unsafe { ptr::copy_nonoverlapping(input.as_ptr(), target, input.len()) };
        // SAFETY: `vkFlushMappedMemoryRanges` needs mapped memory and an aligned
        // range inside the mapping. The whole allocation is mapped, and offset 0
        // with `WHOLE_SIZE` always meets the alignment rules. Flushing coherent
        // memory is allowed.
        unsafe {
            self.device
                .flush_mapped_memory_ranges(&[whole_range(buffer)])
        }?;
        // SAFETY: `vkUnmapMemory` needs mapped memory. It was mapped above, and
        // `target` is not used again.
        unsafe { self.device.unmap_memory(buffer.memory) };
        Ok(())
    }

    /// # Safety
    ///
    /// As for [`Self::map`]. The caller must also ensure that completed device
    /// work initialized all `buffer.size` bytes and made them available to the
    /// host, and that no pending work uses `buffer`.
    unsafe fn download(&self, buffer: Buffer) -> Result<Vec<u8>, Error> {
        let mut output = vec![0; buffer.size];
        // SAFETY: this function's preconditions include those of `map`.
        let source = unsafe { self.map(buffer) }?;
        // SAFETY: as for the flush in `upload`, for
        // `vkInvalidateMappedMemoryRanges`. Device writes that were made
        // available to the host are visible to it afterwards.
        unsafe {
            self.device
                .invalidate_mapped_memory_ranges(&[whole_range(buffer)])
        }?;
        // SAFETY: `copy_nonoverlapping::<u8>` needs a source valid for reads and
        // a target valid for writes of `buffer.size` bytes, with no overlap. `u8`
        // needs no alignment. `map`'s postcondition covers the source, whose
        // bytes are initialized and visible, with no pending work using them.
        // `output` is a separate live allocation of that length.
        unsafe { ptr::copy_nonoverlapping(source, output.as_mut_ptr(), buffer.size) };
        // SAFETY: the memory was mapped above, and `source` is not used again.
        unsafe { self.device.unmap_memory(buffer.memory) };
        Ok(output)
    }

    /// Records upload -> local -> readback. `omit_barrier` removes the barrier
    /// between the copies, to prove that validation detects the hazard.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the buffers are distinct, were returned by
    /// [`Self::buffer`] on `self` and have the same size, and that their usage
    /// includes `TRANSFER_SRC` for `upload`, both transfer flags for `local` and
    /// `TRANSFER_DST` for `readback`.
    ///
    /// If this succeeds, the command buffer is executable and stays allocated
    /// until `self` is dropped. It may be submitted once, and only if
    /// `omit_barrier` is false.
    unsafe fn record(
        &self,
        [upload, local, readback]: [Buffer; 3],
        omit_barrier: bool,
    ) -> Result<vk::CommandBuffer, Error> {
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: `vkAllocateCommandBuffers` needs a live pool, exclusive access
        // to it and a non-zero count. `new` only returns a `Gpu` with a pool,
        // which is private to this single-threaded owner, and the count is 1.
        let commands = unsafe { self.device.allocate_command_buffers(&info) }?[0];
        let info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: `vkBeginCommandBuffer` needs a command buffer in the initial
        // state, which a newly allocated one is.
        unsafe { self.device.begin_command_buffer(commands, &info) }?;

        let region = [vk::BufferCopy::default().size(upload.size as u64)];
        let barrier = |stage, access| {
            [vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(stage)
                .dst_access_mask(access)]
        };
        let between = barrier(
            vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::TRANSFER_READ,
        );
        let to_host = barrier(vk::PipelineStageFlags2::HOST, vk::AccessFlags2::HOST_READ);

        // SAFETY: `vkCmdCopyBuffer` needs a recording command buffer, a queue
        // family that supports transfers, matching usage flags, bound memory,
        // and non-empty ranges inside both buffers. Recording began above, and
        // graphics and compute families always support transfers. The
        // preconditions and `buffer`'s postconditions give the rest.
        unsafe {
            self.device
                .cmd_copy_buffer(commands, upload.handle, local.handle, &region)
        };
        if !omit_barrier {
            let dependency = vk::DependencyInfo::default().memory_barriers(&between);
            // SAFETY: `vkCmdPipelineBarrier2` needs a recording command buffer,
            // `synchronization2`, and stages and accesses that match each other
            // and the queue family. `new` enabled the feature, and copy stages
            // with transfer accesses are valid here. `between` outlives the call.
            unsafe { self.device.cmd_pipeline_barrier2(commands, &dependency) };
        }
        // SAFETY: as for the first copy. Without the barrier, this is a hazard
        // if executed; the postcondition forbids submitting that recording.
        unsafe {
            self.device
                .cmd_copy_buffer(commands, local.handle, readback.handle, &region)
        };
        let dependency = vk::DependencyInfo::default().memory_barriers(&to_host);
        // SAFETY: as for the first barrier; host stage with host-read access is
        // also valid. `to_host` outlives the call.
        unsafe { self.device.cmd_pipeline_barrier2(commands, &dependency) };
        // SAFETY: `vkEndCommandBuffer` needs a recording command buffer outside
        // a render pass or query. Recording began above, and neither is used.
        unsafe { self.device.end_command_buffer(commands) }?;
        Ok(commands)
    }

    /// Submits once and waits. On any error, completion is treated as unknown,
    /// and everything `self` owns is leaked when it is dropped.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `commands` is executable, came from `self`,
    /// has never been submitted and has correct synchronization, that all its
    /// resources are owned by `self`, and that this is the first call on `self`.
    ///
    /// If this succeeds, the submitted work has completed.
    unsafe fn submit(&mut self, commands: vk::CommandBuffer) -> Result<(), Error> {
        let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(commands)];
        let submit = [vk::SubmitInfo2::default().command_buffer_infos(&commands)];
        self.in_flight = true;
        // SAFETY: `vkQueueSubmit2` needs `synchronization2`, an executable
        // command buffer for this queue's family, an unsignaled and unused
        // fence, and exclusive access to the queue and fence. `new` enabled the
        // feature and set up the pool, queue and fence, and this is the first
        // submission. `&mut self` gives exclusive access. The resources stay
        // alive because `Drop` destroys nothing while `in_flight` is set.
        unsafe { self.device.queue_submit2(self.queue, &submit, self.fence) }?;
        // SAFETY: `vkWaitForFences` needs a non-empty list of live fences of
        // this device, which the field invariant and `new` establish.
        unsafe { self.device.wait_for_fences(&[self.fence], true, TIMEOUT_NS) }?;
        // The fence was signaled, so the only submission has completed and the
        // field invariant holds. A timeout is an error and does not reach here.
        self.in_flight = false;
        Ok(())
    }
}

fn whole_range(buffer: Buffer) -> vk::MappedMemoryRange<'static> {
    vk::MappedMemoryRange::default()
        .memory(buffer.memory)
        .offset(0)
        .size(vk::WHOLE_SIZE)
}

/// Copies `input` through device-local memory and returns what was read back.
///
/// # Safety
///
/// The caller must ensure that `physical` was enumerated from the instance in
/// `context`, supports Vulkan 1.3 and `synchronization2`, and that `family` is
/// one of its graphics and compute queue families.
unsafe fn round_trip(
    context: Context,
    physical: vk::PhysicalDevice,
    family: u32,
    input: &[u8],
    omit_barrier: bool,
) -> Result<Vec<u8>, Error> {
    use vk::BufferUsageFlags as Usage;
    use vk::MemoryPropertyFlags as Memory;

    if input.is_empty() {
        return Err(Error::EmptyInput);
    }
    let messages = context.messages();
    // SAFETY: `physical` belongs to the live instance in `context`, by this
    // function's preconditions. The query has no other preconditions.
    let properties = unsafe {
        context
            .instance
            .get_physical_device_memory_properties(physical)
    };
    // SAFETY: this function's preconditions include those of `Gpu::new`, as
    // every reported queue family has at least one queue.
    let mut gpu = unsafe { Gpu::new(context, physical, family) }?;
    let mut buffer = |usage, required| {
        // SAFETY: `input` is not empty, every `usage` passed below is a
        // non-empty set of transfer flags, and `properties` is from `physical`,
        // which `gpu.device` was created from.
        unsafe { gpu.buffer(input.len(), usage, required, &properties) }
    };
    let upload = buffer(Usage::TRANSFER_SRC, Memory::HOST_VISIBLE)?;
    let local = buffer(
        Usage::TRANSFER_SRC | Usage::TRANSFER_DST,
        Memory::DEVICE_LOCAL,
    )?;
    let readback = buffer(Usage::TRANSFER_DST, Memory::HOST_VISIBLE)?;

    // SAFETY: `upload` is an unmapped, host-visible buffer of `gpu` with
    // `input.len()` bytes, and nothing has been submitted.
    unsafe { gpu.upload(upload, input) }?;
    // SAFETY: these are three separate buffers of `gpu`, with the same size and
    // the required usage flags.
    let commands = unsafe { gpu.record([upload, local, readback], omit_barrier) }?;
    // Never submit a recording with a known hazard or a validation message.
    if omit_barrier || !messages.is_empty() {
        return Err(Error::Validation);
    }
    // SAFETY: `record` succeeded with its barrier, as `omit_barrier` is false
    // here. So `commands` is executable, came from `gpu`, has not been submitted
    // and orders both copies and the host read. The host write to `upload` came
    // before this submission, which makes it visible to the device. `gpu` owns
    // all three buffers, and this is its first submission.
    unsafe { gpu.submit(commands) }?;
    // SAFETY: `readback` is an unmapped, host-visible buffer of `gpu`. The
    // completed work wrote all of it, the last barrier made those writes
    // available to the host, and nothing is pending.
    unsafe { gpu.download(readback) }
}

fn check_device(index: usize, omit_barrier: bool) -> Result<Option<CopyCheck>, Error> {
    let context = Context::new(true)?;
    let Some(&physical) = context.devices()?.get(index) else {
        return Ok(None);
    };
    let messages = context.messages();
    // SAFETY: `physical` was enumerated from `context`, by the safety-usable
    // invariant of `devices`.
    let profile = unsafe { context.profile(physical) };
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) };
    let result = match family {
        Some(family) if profile.is_supported() => {
            // A non-repeating pattern, so that shifted or partial copies fail.
            let input: Vec<u8> = (0..CHECK_BYTES as u32 / 4)
                .flat_map(|word| word.wrapping_mul(0x9e37_79b1).to_le_bytes())
                .collect();
            // SAFETY: `physical` was enumerated from `context`. A supported
            // profile means Vulkan 1.3 with `synchronization2`, and `family`
            // came from this device's graphics and compute families.
            unsafe { round_trip(context, physical, family, &input, omit_barrier) }
                .map(|output| output == input)
        }
        _ => Err(Error::UnsupportedDevice),
    };
    // Read last, so that messages from teardown are included.
    let messages = messages.take();
    Ok(Some(CopyCheck {
        profile,
        result,
        messages,
    }))
}

/// Runs the round trip on every device. Each one gets its own instance, so its
/// validation messages are separate and include teardown.
pub fn check_copies() -> Result<Vec<CopyCheck>, Error> {
    (0..)
        .map_while(|index| check_device(index, false).transpose())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vk::MemoryPropertyFlags as Memory;

    #[test]
    fn memory_type_honors_bits_flags_and_unsupported_types() {
        let mut properties = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 3,
            ..Default::default()
        };
        let host = Memory::HOST_VISIBLE | Memory::HOST_COHERENT;
        properties.memory_types[0].property_flags = host | Memory::DEVICE_COHERENT_AMD;
        properties.memory_types[1].property_flags = Memory::DEVICE_LOCAL;
        properties.memory_types[2].property_flags = host;
        // Past `memory_type_count`, so this must never be selected.
        properties.memory_types[3].property_flags = Memory::HOST_CACHED;

        let find = |bits, required| memory_type(&properties, bits, required);
        assert_eq!(find(0b111, Memory::HOST_VISIBLE), Some(2));
        assert_eq!(find(0b111, Memory::DEVICE_LOCAL), Some(1));
        assert_eq!(find(0b011, Memory::HOST_VISIBLE), None);
        assert_eq!(find(u32::MAX, Memory::HOST_CACHED), None);
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn round_trip_is_exact_and_validation_is_clean() {
        let checks = check_copies().unwrap();
        let mut supported = checks.iter().filter(|c| c.profile.is_supported());
        assert!(supported.clone().next().is_some());
        assert!(supported.all(CopyCheck::passed), "{checks:#?}");
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn missing_barrier_is_detected_before_submission() {
        let mut tested = false;
        for index in 0.. {
            let Some(check) = check_device(index, true).unwrap() else {
                break;
            };
            if check.profile.is_supported() {
                tested = true;
                assert_eq!(check.result, Err(Error::Validation));
                let is_hazard = |id: &String| id.contains("SYNC-HAZARD-READ-AFTER-WRITE");
                assert!(check.messages.iter().any(is_hazard), "{check:#?}");
            }
        }
        assert!(tested);
    }
}
