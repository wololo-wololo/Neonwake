//! Owns the Vulkan objects of one check and destroys them safely.

use std::collections::{BTreeMap, btree_map::Entry};
use std::ffi::CStr;
use std::mem::ManuallyDrop;
use std::ptr;

use ash::{Device, vk};

use crate::{Context, Error};

pub(crate) const TIMEOUT_NS: u64 = 10_000_000_000;

/// Memory an import must use: the host writes guest bytes through another
/// mapping and never flushes the imported one, so it must be coherent.
const IMPORT_MEMORY: vk::MemoryPropertyFlags = vk::MemoryPropertyFlags::from_raw(
    vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
        | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw(),
);

/// A Vulkan call that tests can make fail. Real allocation failure, timeout
/// and device loss can't be caused safely on demand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Call {
    Allocate,
    /// The flush in `upload`.
    Flush,
    /// The invalidate in `download`.
    Invalidate,
    /// The descriptor pool and update in `check::record_dispatch`.
    Descriptor,
    /// Fails before `submit` submits.
    Submit,
    /// After `enqueue` submitted: the work may run, and its outcome is
    /// reported as unknown.
    Submitted,
    Wait,
    #[cfg(windows)]
    PresentWait,
    #[cfg(windows)]
    Finish,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    /// The next call of this kind returns this result instead of running, as
    /// if Vulkan had returned it.
    Call(Call, vk::Result),
    /// Counts every call. Call number `at`, from 1, fails with
    /// `ERROR_OUT_OF_DEVICE_MEMORY`; `at == 0` only counts.
    Nth { at: usize, count: usize },
}

#[cfg(test)]
thread_local! {
    /// The fault injected on this thread, if any.
    pub static FAULT: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) };
    /// Set when a `Gpu` on this thread is dropped with completion unknown, so
    /// its objects are leaked rather than destroyed.
    pub static LEAKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns the injected result for `call`. Always `Ok` outside tests.
#[cfg_attr(not(test), expect(unused_variables, reason = "used only by tests"))]
pub(crate) fn injected(call: Call) -> Result<(), Error> {
    #[cfg(test)]
    match FAULT.get() {
        Some(Fault::Call(target, result)) if target == call => {
            FAULT.set(None);
            return Err(result.into());
        }
        Some(Fault::Nth { at, count }) => {
            FAULT.set(Some(Fault::Nth {
                at,
                count: count + 1,
            }));
            if at == count + 1 {
                return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into());
            }
        }
        _ => {}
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
    allocation_size: u64,
}

/// Device features that only some checks enable, and only where supported.
#[derive(Clone, Copy, Debug, Default)]
pub struct Features {
    /// Lets a pipeline require a subgroup size (guest waves).
    pub subgroup_size_control: bool,
    pub shader_int64: bool,
    /// Lets a module zero-initialize workgroup memory (guest LDS).
    pub zero_initialize_workgroup_memory: bool,
    /// Lets a module declare `MaximallyReconvergesKHR`. The caller must also
    /// pass `VK_KHR_shader_maximal_reconvergence` in the extensions.
    pub maximal_reconvergence: bool,
    /// Lets vertex and fragment shaders store to and atomically update
    /// storage buffers (guest status words).
    pub graphics_stores: bool,
    /// Lets a fragment shader demote itself to a helper invocation (guest
    /// pixel kills).
    pub demote_to_helper: bool,
    /// Lets a fragment shader read per-vertex inputs and barycentrics (guest
    /// interpolation). The caller must also pass
    /// `VK_KHR_fragment_shader_barycentric` in the extensions.
    pub fragment_barycentric: bool,
}

/// A child of a device, to be destroyed by its [`Gpu`].
pub enum Object {
    Buffer(vk::Buffer),
    CommandPool(vk::CommandPool),
    DescriptorPool(vk::DescriptorPool),
    Fence(vk::Fence),
    Image(vk::Image),
    Memory {
        handle: vk::DeviceMemory,
        // The allocation size, as accounted in `AllocationUsage`.
        bytes: u64,
        device_local: bool,
    },
    Pipeline(vk::Pipeline),
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the #111 host-import measurement times")
    )]
    QueryPool(vk::QueryPool),
    PipelineLayout(vk::PipelineLayout),
    SetLayout(vk::DescriptorSetLayout),
    Shader(vk::ShaderModule),
    View(vk::ImageView),
    Semaphore(vk::Semaphore),
    CommandBuffer(vk::CommandPool, vk::CommandBuffer),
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
                Self::Memory { handle, .. } => device.free_memory(handle, None),
                Self::Pipeline(handle) => device.destroy_pipeline(handle, None),
                Self::QueryPool(handle) => device.destroy_query_pool(handle, None),
                Self::PipelineLayout(handle) => device.destroy_pipeline_layout(handle, None),
                Self::SetLayout(handle) => device.destroy_descriptor_set_layout(handle, None),
                Self::Shader(handle) => device.destroy_shader_module(handle, None),
                Self::View(handle) => device.destroy_image_view(handle, None),
                Self::Semaphore(handle) => device.destroy_semaphore(handle, None),
                Self::CommandBuffer(pool, handle) => device.free_command_buffers(pool, &[handle]),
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
    batches: BTreeMap<u64, Vec<Object>>,
    timeline: vk::Semaphore,
    latest: u64,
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
    atom_size: u64,
    // Set when `VK_EXT_external_memory_host` is enabled: its function and
    // `minImportedHostPointerAlignment`.
    host: Option<(vk::PFN_vkGetMemoryHostPointerPropertiesEXT, u64)>,
    usage: crate::residency::AllocationUsage,
    // `maxMemoryAllocationCount`, checked against this `Gpu`'s own count. The
    // limit belongs to the physical device, and a driver may count every
    // logical device in the process against it, so other `Gpu`s' allocations
    // are not seen here: passing this check does not guarantee that
    // `vkAllocateMemory` succeeds, and its failure is returned as an error.
    max_allocations: u32,
    // Safety invariant: if false, no submitted work is pending on `device`.
    in_flight: bool,
    // Safety invariant: if true, `in_flight` is true. Set when a submission's
    // outcome is unknown, so its work may still run with no timeline value
    // that proves it finished. Never cleared.
    uncertain: bool,
    closed: bool,
    // Safety invariant: initialized until `Drop::drop` runs.
    context: ManuallyDrop<Context>,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if self.in_flight {
            // Completion is unknown, so destroying anything could free memory
            // still in use. Leak it all, including the instance and loader.
            self.objects.clear();
            #[cfg(test)]
            LEAKED.set(true);
            return;
        }
        self.destroy_idle();
    }
}
impl Gpu {
    fn destroy_idle(&mut self) {
        debug_assert!(!self.in_flight && !self.uncertain && !self.closed);
        for (_, objects) in std::mem::take(&mut self.batches) {
            for object in objects.into_iter().rev() {
                // SAFETY: no work is pending and these uniquely owned children
                // are destroyed in reverse construction order before parents.
                unsafe { self.destroy_object(object) };
            }
        }
        while let Some(object) = self.objects.pop() {
            // SAFETY: `Object::destroy` needs a live, unused, unshared child
            // whose dependents are gone. The list invariant, reverse order,
            // `!in_flight` and `&mut self` prove that, and draining prevents
            // reuse. Memory is listed after the resource bound to it, so that
            // resource still exists but is only destroyed, as allowed.
            unsafe { self.destroy_object(object) };
        }
        // SAFETY: `vkDestroyDevice` needs a live device with no children or
        // pending work. All children were just destroyed, `!in_flight` covers
        // the work, and `&mut self` gives exclusive access.
        unsafe { self.device.destroy_device(None) };
        // SAFETY: `ManuallyDrop::drop` needs an initialized value that is not
        // used again. The field invariant proves the first; this is its last
        // use. Its only child, the device, was just destroyed.
        unsafe { ManuallyDrop::drop(&mut self.context) };
        self.closed = true;
    }
}

impl Gpu {
    /// # Safety
    ///
    /// The caller must ensure that `physical` was enumerated from the instance
    /// in `context` and supports Vulkan 1.3, `synchronization2` and
    /// `dynamicRendering`, `timelineSemaphore`, that `family` is one of its
    /// graphics and compute queue families, and that the instance enabled every
    /// extension that the device `extensions` depend on, that it supports every
    /// feature `optional` requests, and that `extensions` holds
    /// `VK_KHR_shader_maximal_reconvergence` if `optional` requests maximal
    /// reconvergence and `VK_KHR_fragment_shader_barycentric` if it requests
    /// fragment barycentrics, and that `physical` supports every entry of
    /// `extensions` other than the presentation ones. Unsupported presentation
    /// extensions are an error.
    pub unsafe fn new(
        context: Context,
        physical: vk::PhysicalDevice,
        family: u32,
        extensions: &[&CStr],
        optional: Features,
    ) -> Result<Self, Error> {
        let presentation = extensions.contains(&ash::ext::swapchain_maintenance1::NAME);
        let host_import = extensions.contains(&ash::ext::external_memory_host::NAME);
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
            .dynamic_rendering(true)
            .subgroup_size_control(optional.subgroup_size_control)
            .shader_zero_initialize_workgroup_memory(optional.zero_initialize_workgroup_memory)
            .shader_demote_to_helper_invocation(optional.demote_to_helper);
        let core = vk::PhysicalDeviceFeatures::default()
            .shader_int64(optional.shader_int64)
            .vertex_pipeline_stores_and_atomics(optional.graphics_stores)
            .fragment_stores_and_atomics(optional.graphics_stores);
        let mut timeline_features =
            vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
        let mut reconvergence = vk::PhysicalDeviceShaderMaximalReconvergenceFeaturesKHR::default()
            .shader_maximal_reconvergence(true);
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions)
            .enabled_features(&core)
            .push_next(&mut features);
        let mut info = info.push_next(&mut timeline_features);
        if presentation {
            info = info.push_next(&mut maintenance);
        }
        if optional.maximal_reconvergence {
            info = info.push_next(&mut reconvergence);
        }
        let mut barycentric = vk::PhysicalDeviceFragmentShaderBarycentricFeaturesKHR::default()
            .fragment_shader_barycentric(true);
        if optional.fragment_barycentric {
            info = info.push_next(&mut barycentric);
        }
        // SAFETY: `physical` belongs to the live instance in `context`, by the
        // preconditions. This query has no other requirements.
        let memory = unsafe {
            context
                .instance
                .get_physical_device_memory_properties(physical)
        };
        // SAFETY: physical belongs to this live context.
        let limits = unsafe { context.instance.get_physical_device_properties(physical) }.limits;
        let atom_size = limits.non_coherent_atom_size;
        let mut host_properties = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
        if host_import {
            let mut query =
                vk::PhysicalDeviceProperties2::default().push_next(&mut host_properties);
            // SAFETY: physical belongs to this live Vulkan 1.3 context, and
            // supports the extension whose property structure is chained, by
            // the precondition on `extensions`.
            unsafe {
                context
                    .instance
                    .get_physical_device_properties2(physical, &mut query)
            };
        }
        // SAFETY: `vkCreateDevice` needs a live physical device, an existing
        // queue family with enough queues, and supported features. The
        // preconditions give these, as every family has at least one queue and
        // only one queue and the listed features are requested: the optional ones
        // only when the caller found them supported. Requested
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
            batches: BTreeMap::new(),
            timeline: vk::Semaphore::null(),
            latest: 0,
            pool: vk::CommandPool::null(),
            fence: vk::Fence::null(),
            device,
            queue,
            memory,
            atom_size,
            host: None,
            usage: crate::residency::AllocationUsage::default(),
            max_allocations: limits.max_memory_allocation_count,
            in_flight: false,
            uncertain: false,
            closed: false,
            context: ManuallyDrop::new(context),
        };
        if host_import {
            let functions =
                ash::ext::external_memory_host::Device::new(&gpu.context.instance, &gpu.device);
            gpu.host = Some((
                functions.fp().get_memory_host_pointer_properties_ext,
                host_properties.min_imported_host_pointer_alignment,
            ));
        }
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
        let mut timeline_info =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline_info);
        // SAFETY: timeline support was enabled, initial value is zero and the
        // device is live. This semaphore is owned until all submissions retire.
        gpu.timeline = unsafe { gpu.device.create_semaphore(&info, None) }?;
        // SAFETY: new, uniquely owned child of this device.
        unsafe { gpu.own(Object::Semaphore(gpu.timeline)) };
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
        if let Object::Memory {
            bytes,
            device_local,
            ..
        } = object
        {
            self.usage.allocated_bytes += bytes;
            self.usage.device_local_bytes += if device_local { bytes } else { 0 };
            self.usage.allocations += 1;
            self.usage.peak_allocated_bytes = self
                .usage
                .peak_allocated_bytes
                .max(self.usage.allocated_bytes);
        }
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
        if self.usage.allocations >= self.max_allocations {
            return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into());
        }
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
        let device_local = self.memory.memory_types[kind as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL);
        // SAFETY: new uniquely owned allocation with its exact size/type metadata.
        unsafe {
            self.own(Object::Memory {
                handle: memory,
                bytes: needs.size,
                device_local,
            })
        };
        Ok(memory)
    }

    /// Creates a buffer bound at offset 0 of its own allocation.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `size` is not zero, and that `usage` is a
    /// non-empty combination of transfer, vertex, indirect and storage-buffer flags.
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
            allocation_size: needs.size,
        })
    }

    /// Imports `len` bytes of host memory at `address` as a transfer-source
    /// buffer bound at offset 0 of its own allocation.
    ///
    /// # Errors
    ///
    /// - `NoMemoryType`: the extension is not enabled; `address` or `len` is
    ///   not a nonzero multiple of `minImportedHostPointerAlignment`; the
    ///   buffer needs more than `len` bytes; or no memory type that the driver
    ///   reports for the address is both allowed by the buffer and
    ///   `HOST_VISIBLE | HOST_COHERENT`. Coherence is needed because the host
    ///   writes through another mapping and never flushes this one.
    /// - A Vulkan error when the driver rejects the import, for example
    ///   `ERROR_OUT_OF_DEVICE_MEMORY` (measured for read-only pages) or
    ///   `ERROR_INVALID_EXTERNAL_HANDLE`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that host-allocation handles are importable for
    /// a transfer-source buffer on this device, and that `address` is a
    /// mapping of ordinary host memory readable for `len` bytes. It must stay
    /// mapped, and unwritten, until this buffer's memory is freed: when its
    /// batch is retired after completion, or when `self` is destroyed. If
    /// completion is unknown, `self` leaks the memory, so the mapping must be
    /// leaked too.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the #111 host-import measurement imports")
    )]
    pub unsafe fn import(
        &mut self,
        address: std::ptr::NonNull<u8>,
        len: usize,
    ) -> Result<Buffer, Error> {
        let (properties, alignment) = self.host.ok_or(Error::NoMemoryType)?;
        if len == 0
            || !(address.as_ptr().addr() as u64).is_multiple_of(alignment)
            || !(len as u64).is_multiple_of(alignment)
        {
            return Err(Error::NoMemoryType);
        }
        if self.usage.allocations >= self.max_allocations {
            return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into());
        }
        let kind = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
        let mut host = vk::MemoryHostPointerPropertiesEXT::default();
        // SAFETY: `vkGetMemoryHostPointerPropertiesEXT` needs a live device
        // with the extension enabled (`self.host` is set only then), a
        // host-allocation handle type and a pointer aligned to
        // `minImportedHostPointerAlignment`, checked above. `host` is a live,
        // correctly typed output structure.
        unsafe {
            properties(
                self.device.handle(),
                kind,
                address.as_ptr().cast(),
                &mut host,
            )
        }
        .result()?;
        let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(kind);
        let info = vk::BufferCreateInfo::default()
            .size(len as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external);
        // SAFETY: as in `buffer`; the chained structure names the handle type
        // its memory is imported with, as binding it requires, and the
        // precondition makes that type importable for this usage.
        let handle = unsafe { self.device.create_buffer(&info, None) }?;
        // SAFETY: `own` needs a new, unowned child, which `handle` is.
        unsafe { self.own(Object::Buffer(handle)) };
        // SAFETY: a live buffer of this device, just created.
        let needs = unsafe { self.device.get_buffer_memory_requirements(handle) };
        if needs.size > len as u64 {
            return Err(Error::NoMemoryType);
        }
        let index = memory_type(
            &self.memory,
            needs.memory_type_bits & host.memory_type_bits,
            IMPORT_MEMORY,
        )
        .ok_or(Error::NoMemoryType)?;
        let mut import = vk::ImportMemoryHostPointerInfoEXT::default()
            .handle_type(kind)
            .host_pointer(address.as_ptr().cast());
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(len as u64)
            .memory_type_index(index)
            .push_next(&mut import);
        injected(Call::Allocate)?;
        // SAFETY: `vkAllocateMemory` with an imported host pointer needs an
        // aligned pointer and size (checked above), a memory type the driver
        // reported for this pointer and the buffer allows (checked above),
        // and a pointer that stays valid for the memory's lifetime (the
        // caller's obligation).
        let memory = unsafe { self.device.allocate_memory(&info, None) }?;
        let device_local = self.memory.memory_types[index as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL);
        // SAFETY: new uniquely owned allocation with its exact size/type metadata.
        unsafe {
            self.own(Object::Memory {
                handle: memory,
                bytes: len as u64,
                device_local,
            })
        };
        // SAFETY: `vkBindBufferMemory` needs an unbound buffer and memory of
        // an allowed type with enough space at an aligned offset: the type is
        // allowed, `needs.size <= len`, and 0 is aligned.
        unsafe { self.device.bind_buffer_memory(handle, memory, 0) }?;
        self.usage.imported_bytes = self.usage.imported_bytes.saturating_add(len as u64);
        Ok(Buffer {
            handle,
            memory,
            size: len,
            allocation_size: len as u64,
        })
    }

    /// The property flags of the memory type an import at `address` would
    /// use, for reports. `None` without the extension or a usable type.
    /// Unlike `import`, this ignores the buffer's own memory-type bits.
    ///
    /// # Safety
    ///
    /// As for [`Self::import`], for `address`.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the #111 host-import measurement imports")
    )]
    pub unsafe fn host_memory_flags(
        &self,
        address: std::ptr::NonNull<u8>,
    ) -> Option<vk::MemoryPropertyFlags> {
        let (properties, _) = self.host?;
        let mut host = vk::MemoryHostPointerPropertiesEXT::default();
        // SAFETY: as in `import`.
        unsafe {
            properties(
                self.device.handle(),
                vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT,
                address.as_ptr().cast(),
                &mut host,
            )
        }
        .result()
        .ok()?;
        let index = memory_type(&self.memory, host.memory_type_bits, IMPORT_MEMORY)?;
        Some(self.memory.memory_types[index as usize].property_flags)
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
        // SAFETY: the command buffer is a new child of the owned pool.
        unsafe { self.own(Object::CommandBuffer(self.pool, commands)) };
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
        injected(Call::Flush)?;
        // SAFETY: `vkFlushMappedMemoryRanges` needs mapped memory and an aligned
        // range inside the mapping. The whole allocation is mapped; mapped_range
        // checks atom alignment and the allocation-tail exception against its size.
        // Flushing coherent memory is allowed.
        unsafe {
            self.device
                .flush_mapped_memory_ranges(&[mapped_range(buffer, self.atom_size)?])
        }?;
        // SAFETY: `vkUnmapMemory` needs mapped memory. It was mapped above, and
        // `target` is not used again.
        unsafe { self.device.unmap_memory(buffer.memory) };
        self.usage.uploaded_bytes = self.usage.uploaded_bytes.saturating_add(input.len() as u64);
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
        injected(Call::Invalidate)?;
        // SAFETY: as for the flush in `upload`, for
        // `vkInvalidateMappedMemoryRanges`. Device writes that were made
        // available to the host are visible to it afterwards.
        unsafe {
            self.device
                .invalidate_mapped_memory_ranges(&[mapped_range(buffer, self.atom_size)?])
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
        // An uncertain submission keeps `in_flight` set, as its invariant
        // requires, even though the device is now idle.
        self.in_flight = result.is_err() || self.uncertain;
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
        // `uncertain` stops a later `completed` from declaring the device idle.
        self.in_flight = true;
        self.uncertain = true;
    }
}

impl Gpu {
    pub fn allocation_usage(&self) -> crate::residency::AllocationUsage {
        self.usage
    }
    /// Destroys an object that `self` owns and removes it from the allocation
    /// accounting. Every path that destroys an owned object, including
    /// `Drop`, must come through here rather than call [`Object::destroy`]
    /// directly, or `AllocationUsage` keeps counting freed memory.
    ///
    /// # Safety
    /// Same requirements as Object::destroy; object must be owned/accounted here.
    unsafe fn destroy_object(&mut self, object: Object) {
        if let Object::Memory {
            bytes,
            device_local,
            ..
        } = object
        {
            self.usage.allocated_bytes -= bytes;
            self.usage.device_local_bytes -= if device_local { bytes } else { 0 };
            self.usage.allocations -= 1;
        }
        // SAFETY: caller provides the destruction proof for this owned object.
        unsafe { object.destroy(&self.device) };
    }
    pub fn retained_objects(&self) -> usize {
        self.batches.values().map(Vec::len).sum()
    }
    pub fn noncoherent_available(&self) -> bool {
        self.memory.memory_types_as_slice().iter().any(|m| {
            m.property_flags
                .contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
                && !m
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_COHERENT)
        })
    }
    pub fn checkpoint(&self) -> usize {
        self.objects.len()
    }
    /// Move the newly recorded resources into a retained batch. Objects before
    /// the checkpoint are persistent parents. If `id` is already retained, this
    /// fails and the new objects stay owned by `self` until it is destroyed.
    pub fn seal(&mut self, checkpoint: usize, id: u64) -> Result<(), Error> {
        match self.batches.entry(id) {
            Entry::Occupied(_) => Err(Error::DuplicateBatch),
            Entry::Vacant(batch) => {
                batch.insert(self.objects.split_off(checkpoint));
                Ok(())
            }
        }
    }
    /// # Safety
    /// No pending work may use this batch, or any of its children.
    pub unsafe fn retire(&mut self, id: u64) {
        if let Some(objects) = self.batches.remove(&id) {
            for object in objects.into_iter().rev() {
                // SAFETY: caller proved completion; batch owns each object and
                // reverse order destroys dependent children first.
                unsafe { self.destroy_object(object) };
            }
        }
    }
    /// # Safety
    /// Commands must be executable, correctly synchronized, owned by a sealed
    /// batch on this device and never previously submitted. value is the next
    /// strictly increasing timeline value within the queried device limit.
    pub unsafe fn enqueue(
        &mut self,
        commands: &[vk::CommandBuffer],
        value: u64,
    ) -> Result<(), Error> {
        let commands: Vec<_> = commands
            .iter()
            .map(|&c| vk::CommandBufferSubmitInfo::default().command_buffer(c))
            .collect();
        let signals = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.timeline)
            .value(value)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let waits = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.timeline)
            .value(self.latest)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let last = commands.len() - 1;
        let infos: Vec<_> = commands
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let info = vk::SubmitInfo2::default().command_buffer_infos(std::slice::from_ref(c));
                let info = if i == 0 && self.latest != 0 {
                    info.wait_semaphore_infos(&waits)
                } else {
                    info
                };
                if i == last {
                    info.signal_semaphore_infos(&signals)
                } else {
                    info
                }
            })
            .collect();
        let was_pending = self.in_flight;
        self.in_flight = true;
        // SAFETY: caller supplies valid recorded work, queue and semaphore are
        // live and exclusively accessed; only earlier accepted work is waited
        // on. ALL_COMMANDS signals cover the entire batch's resource uses.
        let result = unsafe {
            self.device
                .queue_submit2(self.queue, &infos, vk::Fence::null())
        };
        // Tests can report an unknown outcome for work that was submitted.
        let result =
            result.and_then(|()| injected(Call::Submitted).map_err(|_| vk::Result::ERROR_UNKNOWN));
        match result {
            Ok(()) => {
                self.latest = value;
                Ok(())
            }
            Err(
                e @ (vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
            ) => {
                // Vulkan guarantees this rejected submission changed no state.
                self.in_flight = was_pending;
                Err(e.into())
            }
            Err(e) => {
                // The work may run, but `latest` can't say when it finishes.
                // `in_flight` is set above, and `uncertain` keeps it set.
                self.uncertain = true;
                Err(e.into())
            }
        }
    }
    pub fn completed(&mut self) -> Result<u64, Error> {
        if self.closed {
            return Ok(self.latest);
        }
        // SAFETY: a live timeline semaphore owned by this device. No other
        // thread can destroy it while this exclusive borrow exists.
        let value = unsafe { self.device.get_semaphore_counter_value(self.timeline) }?;
        // After an unknown outcome, reaching `latest` doesn't prove that the
        // uncertain submission finished.
        if value >= self.latest && !self.uncertain {
            self.in_flight = false;
        }
        Ok(value)
    }
    pub fn finish(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if self.uncertain {
            // Quarantined until process exit: `Drop` leaks everything.
            return Err(Error::CompletionUnknown);
        }
        // SAFETY: exclusive access to this device and its only queue. Errors
        // are propagated before claiming success; unknown work stays retained.
        unsafe { self.device.device_wait_idle() }?;
        self.in_flight = false;
        self.destroy_idle();
        Ok(())
    }
}

fn mapped_range(buffer: Buffer, atom: u64) -> Result<vk::MappedMemoryRange<'static>, Error> {
    let (offset, size) =
        crate::schedule::atom_range(0, buffer.size as u64, buffer.allocation_size, atom)
            .map_err(|_| Error::InvalidMemoryRange)?;
    Ok(vk::MappedMemoryRange::default()
        .memory(buffer.memory)
        .offset(offset)
        .size(size))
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
