//! Owns the Vulkan objects of one check and destroys them safely.

use std::ffi::CStr;
use std::mem::ManuallyDrop;
use std::ptr;

use ash::{Device, vk};

use crate::{Context, Error};

pub(crate) const TIMEOUT_NS: u64 = 10_000_000_000;

/// A Vulkan call that tests can make fail. Real allocation failure, timeout
/// and device loss can't be caused safely on demand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Call {
    Allocate,
    Submit,
    Wait,
    #[cfg(windows)]
    PresentWait,
    #[cfg(windows)]
    Finish,
}

#[cfg(test)]
thread_local! {
    /// The next matching call on this thread returns this result instead of
    /// running, as if Vulkan had returned it.
    pub static FAULT: std::cell::Cell<Option<(Call, vk::Result)>> =
        const { std::cell::Cell::new(None) };
    /// Set when a `Gpu` on this thread is dropped with completion unknown, so
    /// its objects are leaked rather than destroyed.
    pub static LEAKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns the injected result for `call`, once. Always `Ok` outside tests.
#[cfg_attr(not(test), expect(unused_variables, reason = "used only by tests"))]
pub(crate) fn injected(call: Call) -> Result<(), Error> {
    #[cfg(test)]
    if let Some((target, result)) = FAULT.get()
        && target == call
    {
        FAULT.set(None);
        return Err(result.into());
    }
    Ok(())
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
pub struct Buffer {
    pub handle: vk::Buffer,
    memory: vk::DeviceMemory,
    pub size: usize,
}

/// A child of a device, to be destroyed by its [`Gpu`].
pub enum Object {
    Buffer(vk::Buffer),
    CommandPool(vk::CommandPool),
    DescriptorPool(vk::DescriptorPool),
    Fence(vk::Fence),
    Image(vk::Image),
    Memory(vk::DeviceMemory),
    Pipeline(vk::Pipeline),
    PipelineLayout(vk::PipelineLayout),
    SetLayout(vk::DescriptorSetLayout),
    Shader(vk::ShaderModule),
    #[cfg_attr(not(windows), expect(dead_code, reason = "used only by presentation"))]
    Semaphore(vk::Semaphore),
    View(vk::ImageView),
}

impl Object {
    /// # Safety
    ///
    /// The caller must ensure that the handle is a live child of `device`,
    /// created without a custom allocator, that no pending work or concurrent
    /// call uses it, and that it is not used again. Objects created from it must
    /// already be destroyed, except that a resource bound to memory may still
    /// exist if it is then only destroyed.
    unsafe fn destroy(self, device: &Device) {
        // SAFETY: each `vkDestroy*` call and `vkFreeMemory` needs exactly what
        // this function's preconditions state, and only one arm runs. Destroying
        // a pool also frees its sets or command buffers, which are not pending.
        // Freeing memory also unmaps it.
        unsafe {
            match self {
                Self::Buffer(handle) => device.destroy_buffer(handle, None),
                Self::CommandPool(handle) => device.destroy_command_pool(handle, None),
                Self::DescriptorPool(handle) => device.destroy_descriptor_pool(handle, None),
                Self::Fence(handle) => device.destroy_fence(handle, None),
                Self::Image(handle) => device.destroy_image(handle, None),
                Self::Memory(handle) => device.free_memory(handle, None),
                Self::Pipeline(handle) => device.destroy_pipeline(handle, None),
                Self::PipelineLayout(handle) => device.destroy_pipeline_layout(handle, None),
                Self::SetLayout(handle) => device.destroy_descriptor_set_layout(handle, None),
                Self::Shader(handle) => device.destroy_shader_module(handle, None),
                Self::Semaphore(handle) => device.destroy_semaphore(handle, None),
                Self::View(handle) => device.destroy_image_view(handle, None),
            }
        }
    }
}

/// Owns every object used by one check, on one thread.
pub struct Gpu {
    // Safety invariant: every handle is a live child of `device`, created
    // without a custom allocator, owned only by this list and listed after
    // every object it was created from.
    objects: Vec<Object>,
    // Safety invariant: live, and owned by `objects`.
    pool: vk::CommandPool,
    // Safety invariant: live, and owned by `objects`.
    fence: vk::Fence,
    // Safety invariant: live child of the instance in `context`, with
    // `synchronization2` and `dynamicRendering` enabled.
    device: Device,
    // Safety invariant: queue 0 of the graphics and compute family of `pool`.
    queue: vk::Queue,
    // Safety invariant: the memory properties of the device's physical device.
    memory: vk::PhysicalDeviceMemoryProperties,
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
            self.objects.clear();
            #[cfg(test)]
            LEAKED.set(true);
            return;
        }
        for object in self.objects.drain(..).rev() {
            // SAFETY: `Object::destroy` needs a live, unused, unshared child
            // whose dependents are gone. The list invariant, reverse order,
            // `!in_flight` and `&mut self` prove that, and draining prevents
            // reuse. Memory is listed after the resource bound to it, so that
            // resource still exists but is only destroyed, as allowed.
            unsafe { object.destroy(&self.device) };
        }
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
    /// in `context` and supports Vulkan 1.3, `synchronization2` and
    /// `dynamicRendering`, that `family` is one of its graphics and compute
    /// queue families, and that the instance enabled every extension that the
    /// device `extensions` depend on. Unsupported extensions are an error.
    pub unsafe fn new(
        context: Context,
        physical: vk::PhysicalDevice,
        family: u32,
        extensions: &[&CStr],
    ) -> Result<Self, Error> {
        let presentation = extensions.contains(&ash::ext::swapchain_maintenance1::NAME);
        let mut maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default();
        if presentation {
            // SAFETY: physical belongs to the live instance.
            let available = unsafe {
                context
                    .instance
                    .enumerate_device_extension_properties(physical)
            }?;
            if !extensions.iter().all(|wanted| {
                available
                    .iter()
                    .any(|e| e.extension_name_as_c_str() == Ok(*wanted))
            }) {
                return Err(Error::UnsupportedPresentation);
            }
            let mut query = vk::PhysicalDeviceFeatures2::default().push_next(&mut maintenance);
            // SAFETY: physical belongs to context; the output chain is live and correctly typed.
            unsafe {
                context
                    .instance
                    .get_physical_device_features2(physical, &mut query)
            };
            if maintenance.swapchain_maintenance1 == vk::FALSE {
                return Err(Error::UnsupportedPresentation);
            }
        }
        let extensions: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let mut features = vk::PhysicalDeviceVulkan13Features::default()
            .synchronization2(true)
            .dynamic_rendering(true);
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions)
            .push_next(&mut features);
        let mut info = info;
        if presentation {
            info = info.push_next(&mut maintenance);
        }
        // SAFETY: `physical` belongs to the live instance in `context`, by the
        // preconditions. This query has no other requirements.
        let memory = unsafe {
            context
                .instance
                .get_physical_device_memory_properties(physical)
        };
        // SAFETY: `vkCreateDevice` needs a live physical device, an existing
        // queue family with enough queues, and supported features. The
        // preconditions give these, as every family has at least one queue and
        // only one queue and the two listed features are requested. Requested
        // extensions are valid C strings whose instance dependencies are enabled,
        // by the preconditions. `info` borrows locals that outlive the call.
        let device = unsafe { context.instance.create_device(physical, &info, None) }?;
        // SAFETY: `vkGetDeviceQueue` needs a queue created with the device.
        // Queue 0 of `family` was requested above, without creation flags.
        let queue = unsafe { device.get_device_queue(family, 0) };
        // From here, `Drop` destroys the device if a later step fails. It never
        // reads the null pool and fence, which are replaced before returning.
        let mut gpu = Self {
            objects: Vec::new(),
            pool: vk::CommandPool::null(),
            fence: vk::Fence::null(),
            device,
            queue,
            memory,
            in_flight: false,
            context: ManuallyDrop::new(context),
        };
        let info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
        // SAFETY: `vkCreateCommandPool` needs a live device and one of its
        // requested queue families, both established above.
        gpu.pool = unsafe { gpu.device.create_command_pool(&info, None) }?;
        // SAFETY: `own` needs a new, unowned child. The pool was just created.
        unsafe { gpu.own(Object::CommandPool(gpu.pool)) };
        let info = vk::FenceCreateInfo::default();
        // SAFETY: `vkCreateFence` needs a live device and valid info; the
        // default is an unsignaled fence.
        gpu.fence = unsafe { gpu.device.create_fence(&info, None) }?;
        // SAFETY: as for the pool.
        unsafe { gpu.own(Object::Fence(gpu.fence)) };
        Ok(gpu)
    }

    /// # Safety-usable invariant
    ///
    /// The returned device is live while `self` is borrowed, and has
    /// `synchronization2` and `dynamicRendering` enabled.
    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Takes ownership of `object`, which stays live until `self` is dropped.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `object` is a live child of this device,
    /// created without a custom allocator, that nothing else owns or destroys
    /// it, and that `self` already owns every object it was created from.
    pub unsafe fn own(&mut self, object: Object) {
        // The preconditions are exactly the list's invariant for a new entry.
        self.objects.push(object);
    }

    /// Allocates memory with all the `required` flags, owned by `self`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `needs` came from a resource of this device.
    ///
    /// If this succeeds, the memory has `needs.size` bytes, its type is allowed
    /// by `needs`, and it stays live until `self` is dropped.
    pub unsafe fn allocate(
        &mut self,
        needs: vk::MemoryRequirements,
        required: vk::MemoryPropertyFlags,
    ) -> Result<vk::DeviceMemory, Error> {
        let kind = memory_type(&self.memory, needs.memory_type_bits, required)
            .ok_or(Error::NoMemoryType)?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(kind);
        injected(Call::Allocate)?;
        // SAFETY: `vkAllocateMemory` needs a live device, a non-zero size and a
        // memory type that exists and needs no extra feature. Vulkan never
        // reports a required size of zero. `kind` indexes this device's list,
        // by the field invariant, and `memory_type` only accepts basic flags.
        let memory = unsafe { self.device.allocate_memory(&info, None) }?;
        // SAFETY: `own` needs a new, unowned child, which `memory` is.
        unsafe { self.own(Object::Memory(memory)) };
        Ok(memory)
    }

    /// Creates a buffer bound at offset 0 of its own allocation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `size` is not zero, and that `usage` is a
    /// non-empty combination of transfer and storage-buffer flags.
    ///
    /// If this succeeds, the buffer is live until `self` is dropped, and its
    /// memory has every `required` flag and at least `size` bytes.
    pub unsafe fn buffer(
        &mut self,
        size: usize,
        usage: vk::BufferUsageFlags,
        required: vk::MemoryPropertyFlags,
    ) -> Result<Buffer, Error> {
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `vkCreateBuffer` needs a live device, a non-zero size and
        // valid usage, given by the invariant and preconditions.
        let handle = unsafe { self.device.create_buffer(&info, None) }?;
        // SAFETY: `own` needs a new, unowned child, which `handle` is.
        unsafe { self.own(Object::Buffer(handle)) };
        // SAFETY: `vkGetBufferMemoryRequirements` needs a live buffer of this
        // device, which was just created.
        let needs = unsafe { self.device.get_buffer_memory_requirements(handle) };
        // SAFETY: `needs` came from a buffer of this device.
        let memory = unsafe { self.allocate(needs, required) }?;
        // SAFETY: `vkBindBufferMemory` needs an unbound buffer and memory of an
        // allowed type, with enough space at an aligned offset. Both handles
        // are new, `allocate` guarantees the type and size, and 0 is aligned.
        unsafe { self.device.bind_buffer_memory(handle, memory, 0) }?;
        Ok(Buffer {
            handle,
            memory,
            size,
        })
    }

    /// Returns a new primary command buffer that is recording for one use.
    ///
    /// # Safety-usable invariant
    ///
    /// The result came from `self`, is recording, and stays allocated until
    /// `self` is dropped. Its queue family supports graphics, compute and
    /// transfer commands.
    pub fn begin(&mut self) -> Result<vk::CommandBuffer, Error> {
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: `vkAllocateCommandBuffers` needs a live pool, exclusive access
        // to it and a non-zero count. The field invariant gives the first, and
        // the count is 1. The pool is private to `self`, so `&mut self` gives
        // exclusive access.
        let commands = unsafe { self.device.allocate_command_buffers(&info) }?[0];
        let info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: `vkBeginCommandBuffer` needs a command buffer in the initial
        // state, which a newly allocated one is, and the same exclusive access.
        unsafe { self.device.begin_command_buffer(commands, &info) }?;
        Ok(commands)
    }

    /// Records a memory barrier from `source` to `target`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `commands` came from [`Self::begin`] on
    /// `self` and is recording outside rendering, and that each stage supports
    /// its access and is available on a graphics and compute queue without
    /// enabling an optional feature.
    pub unsafe fn barrier(
        &mut self,
        commands: vk::CommandBuffer,
        source: (vk::PipelineStageFlags2, vk::AccessFlags2),
        target: (vk::PipelineStageFlags2, vk::AccessFlags2),
    ) {
        let barriers = [vk::MemoryBarrier2::default()
            .src_stage_mask(source.0)
            .src_access_mask(source.1)
            .dst_stage_mask(target.0)
            .dst_access_mask(target.1)];
        let dependency = vk::DependencyInfo::default().memory_barriers(&barriers);
        // SAFETY: `vkCmdPipelineBarrier2` needs `synchronization2`, a recording
        // command buffer, valid stages and accesses, and exclusive access to the
        // pool. The device invariant gives the first, `&mut self` the last,
        // and the preconditions the rest. `barriers` outlives the call.
        unsafe { self.device.cmd_pipeline_barrier2(commands, &dependency) };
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
    unsafe fn map(&mut self, buffer: Buffer) -> Result<*mut u8, Error> {
        // SAFETY: `vkMapMemory` needs live, host-visible, unmapped memory,
        // exclusive access to it, and a range inside it. The preconditions
        // give the first three and `&mut self` the fourth. Offset 0 with
        // `WHOLE_SIZE` is the whole non-empty allocation.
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
    pub unsafe fn upload(&mut self, buffer: Buffer, input: &[u8]) -> Result<(), Error> {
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
    pub unsafe fn download(&mut self, buffer: Buffer) -> Result<Vec<u8>, Error> {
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

    /// Submits, waiting for and signaling the given semaphores, then waits for
    /// the work to complete. On any error, completion is treated as unknown,
    /// and everything `self` owns is leaked when it is dropped.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `commands` is executable, came from `self`,
    /// has never been submitted and has correct synchronization, and that all
    /// its resources and the semaphores are owned by `self`. Each semaphore to
    /// wait for must have a pending signal, and each one to signal must be
    /// unsignaled with no pending wait. Every earlier call on `self` must have
    /// succeeded, so no work is pending.
    ///
    /// If this succeeds, the submitted work has completed.
    pub unsafe fn submit(
        &mut self,
        commands: vk::CommandBuffer,
        waits: &[vk::SemaphoreSubmitInfo],
        signals: &[vk::SemaphoreSubmitInfo],
    ) -> Result<(), Error> {
        let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(commands)];
        let submit = [vk::SubmitInfo2::default()
            .command_buffer_infos(&commands)
            .wait_semaphore_infos(waits)
            .signal_semaphore_infos(signals)];
        // SAFETY: `vkResetFences` needs live fences that no pending submission
        // uses. The field invariant gives the first. Every earlier submission
        // succeeded, so the fence was waited on and nothing is pending.
        unsafe { self.device.reset_fences(&[self.fence]) }?;
        self.in_flight = true;
        injected(Call::Submit)?;
        // SAFETY: `vkQueueSubmit2` needs `synchronization2`, an executable
        // command buffer for this queue's family, valid semaphore operations, an
        // unsignaled and unused fence, and exclusive access to the queue and
        // fence. `new` enabled the feature and set up the pool, queue and fence,
        // the fence was just reset, and the preconditions cover the rest.
        // `&mut self` gives exclusive access. The resources stay alive because
        // `Drop` destroys nothing while `in_flight` is set.
        unsafe { self.device.queue_submit2(self.queue, &submit, self.fence) }?;
        injected(Call::Wait)?;
        // SAFETY: `vkWaitForFences` needs a non-empty list of live fences of
        // this device, which the field invariant and `new` establish.
        unsafe { self.device.wait_for_fences(&[self.fence], true, TIMEOUT_NS) }?;
        // The fence was signaled, so the submission has completed and the field
        // invariant holds. A timeout is an error and does not reach here.
        self.in_flight = false;
        Ok(())
    }
}

/// Used only by the Windows presentation check.
#[cfg_attr(not(windows), expect(dead_code, reason = "used only by presentation"))]
impl Gpu {
    /// Waits for the owned queue and propagates finalization errors.
    /// Presentation retirement must be established separately by its fence.
    ///
    /// # Safety-usable invariant
    /// On success all queue work is complete. On error the unknown-completion
    /// flag remains set, so Drop retains the device and all owned children.
    #[cfg(windows)]
    pub fn wait_idle(&mut self) -> Result<(), Error> {
        let result = injected(Call::Finish).and_then(|()| {
            // SAFETY: this object owns the device's sole queue and &mut self
            // excludes concurrent calls. Callers use the queue only while
            // borrowing this Gpu; the presentation owner is on this thread.
            unsafe { self.device.device_wait_idle() }.map_err(Error::from)
        });
        self.in_flight = result.is_err();
        result
    }

    /// Creates a binary semaphore owned by `self`.
    pub fn semaphore(&mut self) -> Result<vk::Semaphore, Error> {
        // SAFETY: `vkCreateSemaphore` needs a live device and valid info; the
        // default is a binary semaphore.
        let semaphore = unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        }?;
        // SAFETY: `own` needs a new, unowned child, which `semaphore` is.
        unsafe { self.own(Object::Semaphore(semaphore)) };
        Ok(semaphore)
    }

    /// The instance and loader this device was created from.
    pub fn context(&self) -> &Context {
        &self.context
    }

    /// The device's only queue. Using it needs `&mut self` for exclusive access.
    pub fn queue(&mut self) -> vk::Queue {
        self.queue
    }

    /// Whether no submitted work may still be pending.
    pub fn is_idle(&self) -> bool {
        !self.in_flight
    }

    /// Treats completion as unknown, so everything is leaked when `self` is
    /// dropped. Use it when work outside [`Self::submit`], such as presentation,
    /// fails in a way that leaves its state unknown.
    pub fn mark_unknown(&mut self) {
        self.in_flight = true;
    }
}

fn whole_range(buffer: Buffer) -> vk::MappedMemoryRange<'static> {
    vk::MappedMemoryRange::default()
        .memory(buffer.memory)
        .offset(0)
        .size(vk::WHOLE_SIZE)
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
}
