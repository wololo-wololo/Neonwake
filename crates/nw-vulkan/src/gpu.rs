//! Owns the Vulkan objects of one check and destroys them safely.

use std::collections::{BTreeMap, btree_map::Entry};
use std::ffi::CStr;
use std::path::Path;
use std::ptr;
use std::time::Duration;

use ash::{Device, vk};

use crate::pipeline_cache::{self, Identity, Load, PipelineStats};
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
    /// Binding a buffer to successfully imported host memory.
    BindHost,
    Submit,
    Wait,
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "Windows presentation check only")
    )]
    PresentWait,
    /// The image query of a new swapchain.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "Windows presentation check only")
    )]
    SwapchainImages,
    Finish,
    Flush,
    Invalidate,
    Descriptor,
    Submitted,
    /// The rename that publishes a saved pipeline cache file.
    CacheRename,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fault {
    Call(Call, vk::Result),
    Nth { at: usize, count: usize },
    Counter(u64),
}
#[cfg(test)]
pub(crate) fn fault_count() -> usize {
    match FAULT.get() {
        Some(Fault::Nth { count, .. }) => count,
        _ => 0,
    }
}

#[cfg(test)]
thread_local! {
    /// The next matching call on this thread returns this result instead of
    /// running, as if Vulkan had returned it.
    pub static FAULT: std::cell::Cell<Option<Fault>> =
        const { std::cell::Cell::new(None) };
    /// Set when a `Gpu` on this thread is dropped with completion unknown, so
    /// its objects are leaked rather than destroyed.
    pub static LEAKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns the injected result for `call`, once. Always `Ok` outside tests.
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
            if at != 0 && at == count + 1 {
                return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into());
            }
        }
        _ => {}
    }
    Ok(())
}

/// A successful map, uniquely retained until unmap on every return path.
struct MappedMemory<'a> {
    device: &'a Device,
    memory: vk::DeviceMemory,
    pointer: *mut u8,
}
impl Drop for MappedMemory<'_> {
    fn drop(&mut self) {
        // SAFETY: map constructs this only after a successful map of the owned
        // allocation. Its borrow prevents Gpu finalization/retirement while it
        // exists. No other path unmaps, and the pointer is not used after drop.
        unsafe { self.device.unmap_memory(self.memory) };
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
    /// Lets a compute, mesh or task stage require full subgroups.
    pub compute_full_subgroups: bool,
    pub shader_int64: bool,
    /// Lets indexed draws consume the full UINT32 index range.
    pub full_draw_index_uint32: bool,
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
    /// Lets a fragment shader declare `QuadDerivativesKHR` and
    /// `RequireFullQuadsKHR` (guest pixel quads as waves). The caller must
    /// also pass `VK_KHR_shader_quad_control` in the extensions.
    pub quad_control: bool,
    /// Lets a pipeline have mesh stages. The caller must also pass
    /// `VK_EXT_mesh_shader` in the extensions.
    pub mesh_shader: bool,
    /// Enables `bufferDeviceAddress` and `descriptorBuffer`, so resources
    /// bind through [`crate::binding`]'s descriptor ring. Only
    /// [`crate::binding::check`] makes the proof, from a profile that has
    /// them. The caller must also pass `VK_EXT_descriptor_buffer` in the
    /// extensions.
    pub descriptor_buffer: Option<crate::binding::Supported>,
    /// Enables the descriptor-indexing features of the binding-model
    /// measurement's bindless option.
    #[cfg(test)]
    pub bindless: bool,
}

/// Whether `optional` asks for the measurement's bindless features.
fn bindless(optional: &Features) -> bool {
    #[cfg(test)]
    return optional.bindless;
    #[cfg(not(test))]
    {
        let _ = optional;
        false
    }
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
    PipelineCache(vk::PipelineCache),
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the #111 host-import measurement times")
    )]
    QueryPool(vk::QueryPool),
    PipelineLayout(vk::PipelineLayout),
    SetLayout(vk::DescriptorSetLayout),
    Shader(vk::ShaderModule),
    Semaphore(vk::Semaphore),
    View(vk::ImageView),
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
                Self::PipelineCache(handle) => device.destroy_pipeline_cache(handle, None),
                Self::QueryPool(handle) => device.destroy_query_pool(handle, None),
                Self::PipelineLayout(handle) => device.destroy_pipeline_layout(handle, None),
                Self::SetLayout(handle) => device.destroy_descriptor_set_layout(handle, None),
                Self::Shader(handle) => device.destroy_shader_module(handle, None),
                Self::Semaphore(handle) => device.destroy_semaphore(handle, None),
                Self::View(handle) => device.destroy_image_view(handle, None),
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
    observed: u64,
    // Safety invariant: live, and owned by `objects`.
    pool: vk::CommandPool,
    // Safety invariant: live, and owned by `objects`.
    fence: vk::Fence,
    // Safety invariant: live, owned by `objects` and listed before every
    // pipeline, created with `EXTERNALLY_SYNCHRONIZED`. Only used while `self`
    // is mutably borrowed, which provides that synchronization.
    cache: vk::PipelineCache,
    identity: Identity,
    pipelines: PipelineStats,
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
    closed: bool,
    // Safety invariant: if true, `in_flight` is true. Set when a submission's
    // outcome is unknown, so its work may still run with no timeline value
    // that proves it finished. Cleared only by successful synchronous fence wait.
    unknown: bool,
    // Some while live; taken after device destruction or deliberately forgotten
    // when native work remains unproven. No dropped Rust value stays accessible.
    context: Option<Context>,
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
            if let Some(context) = self.context.take() {
                std::mem::forget(context);
            }
            #[cfg(test)]
            LEAKED.set(true);
            return;
        }
        self.destroy_idle();
    }
}
impl Gpu {
    fn destroy_idle(&mut self) {
        assert!(!self.in_flight && !self.unknown && !self.closed);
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
        self.closed = true;
        // Taking before drop makes repeated finalization and unwinding unable
        // to expose or drop a consumed Context. Its device child is already gone.
        drop(self.context.take());
    }
}

impl Gpu {
    /// # Safety
    ///
    /// The caller must ensure that `physical` was enumerated from the instance
    /// in `context` and supports Vulkan 1.3, `synchronization2` and
    /// `dynamicRendering`, `timelineSemaphore` and `pipelineCreationCacheControl`
    /// (all part of the base profile), that `family` is one of its
    /// graphics and compute queue families, and that the instance enabled every
    /// extension that the device `extensions` depend on, that it supports every
    /// feature `optional` requests, and that `extensions` holds
    /// `VK_KHR_shader_maximal_reconvergence` if `optional` requests maximal
    /// reconvergence, `VK_KHR_fragment_shader_barycentric` if it requests
    /// fragment barycentrics, `VK_KHR_shader_quad_control` if it requests
    /// quad control, `VK_EXT_mesh_shader` if it requests mesh shaders, and
    /// `VK_EXT_descriptor_buffer` if it requests descriptor buffers. The
    /// physical device must support every requested non-presentation
    /// extension. Unsupported presentation extensions are an error.
    pub unsafe fn new(
        context: Context,
        physical: vk::PhysicalDevice,
        family: u32,
        extensions: &[&CStr],
        optional: Features,
    ) -> Result<Self, Error> {
        let presentation = extensions.contains(&ash::ext::swapchain_maintenance1::NAME);
        let host_alignment = if extensions.contains(&ash::ext::external_memory_host::NAME) {
            // SAFETY: physical belongs to context and supports Vulkan 1.3,
            // as required above. The query checks the extension and buffer.
            Some(
                unsafe { crate::host_import::support(&context, physical) }
                    .map_err(|_| Error::NoMemoryType)?,
            )
        } else {
            None
        };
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
            .compute_full_subgroups(optional.compute_full_subgroups)
            .shader_zero_initialize_workgroup_memory(optional.zero_initialize_workgroup_memory)
            .shader_demote_to_helper_invocation(optional.demote_to_helper)
            // Required by Vulkan 1.3, and needed for an externally
            // synchronized pipeline cache.
            .pipeline_creation_cache_control(true);
        let core = vk::PhysicalDeviceFeatures::default()
            .shader_int64(optional.shader_int64)
            .shader_storage_buffer_array_dynamic_indexing(bindless(&optional))
            .full_draw_index_uint32(optional.full_draw_index_uint32)
            .vertex_pipeline_stores_and_atomics(optional.graphics_stores)
            .fragment_stores_and_atomics(optional.graphics_stores);
        let mut timeline_features = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(true)
            .buffer_device_address(optional.descriptor_buffer.is_some());
        #[cfg(test)]
        if optional.bindless {
            timeline_features = timeline_features
                .runtime_descriptor_array(true)
                .descriptor_binding_storage_buffer_update_after_bind(true)
                .descriptor_binding_partially_bound(true);
        }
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
        let mut quad_control =
            vk::PhysicalDeviceShaderQuadControlFeaturesKHR::default().shader_quad_control(true);
        if optional.quad_control {
            info = info.push_next(&mut quad_control);
        }
        // Task shaders are not used, so only `meshShader` is enabled.
        let mut mesh = vk::PhysicalDeviceMeshShaderFeaturesEXT::default().mesh_shader(true);
        if optional.mesh_shader {
            info = info.push_next(&mut mesh);
        }
        let mut descriptor_buffer =
            vk::PhysicalDeviceDescriptorBufferFeaturesEXT::default().descriptor_buffer(true);
        if optional.descriptor_buffer.is_some() {
            info = info.push_next(&mut descriptor_buffer);
        }
        // SAFETY: `physical` belongs to the live instance in `context`, by the
        // preconditions. This query has no other requirements.
        let memory = unsafe {
            context
                .instance
                .get_physical_device_memory_properties(physical)
        };
        // SAFETY: physical belongs to this live context.
        let properties = unsafe { context.instance.get_physical_device_properties(physical) };
        let identity = Identity::of(&properties);
        let limits = properties.limits;
        let atom_size = limits.non_coherent_atom_size;
        // SAFETY: `vkCreateDevice` needs a live physical device, an existing
        // queue family with enough queues, and supported features. The
        // preconditions give these, as every family has at least one queue and
        // only one queue and the listed features are requested: the optional ones
        // only when the caller found them supported. The presentation maintenance1
        // feature was queried above. Requested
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
            observed: 0,
            pool: vk::CommandPool::null(),
            fence: vk::Fence::null(),
            cache: vk::PipelineCache::null(),
            identity,
            pipelines: PipelineStats::default(),
            device,
            queue,
            memory,
            atom_size,
            host: None,
            usage: crate::residency::AllocationUsage::default(),
            max_allocations: limits.max_memory_allocation_count,
            in_flight: false,
            closed: false,
            unknown: false,
            context: Some(context),
        };
        if let Some(alignment) = host_alignment {
            let functions =
                ash::ext::external_memory_host::Device::new(&gpu.context().instance, &gpu.device);
            gpu.host = Some((
                functions.fp().get_memory_host_pointer_properties_ext,
                alignment,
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
        // SAFETY: `create_cache` needs a live device with
        // `pipelineCreationCacheControl`, enabled above, and no data.
        gpu.cache = unsafe { gpu.create_cache(&[]) }?;
        // SAFETY: as for the pool. No pipeline exists yet, so the cache is
        // listed before every pipeline and destroyed after them.
        unsafe { gpu.own(Object::PipelineCache(gpu.cache)) };
        Ok(gpu)
    }

    /// Creates an externally synchronized pipeline cache with `data`.
    ///
    /// # Safety
    ///
    /// Nonempty `data` must be the exact bytes returned by
    /// `vkGetPipelineCacheData` for a compatible device. The caller owns the
    /// returned handle.
    unsafe fn create_cache(&self, data: &[u8]) -> Result<vk::PipelineCache, Error> {
        self.ensure_open()?;
        let info = cache_info(data);
        // SAFETY: `vkCreatePipelineCache` needs a live device, the
        // `pipelineCreationCacheControl` feature for this flag, which `new`
        // enables, and initial data that is empty or came from
        // `vkGetPipelineCacheData` with a matching header, which the
        // precondition gives. `data` outlives the call.
        Ok(unsafe { self.device.create_pipeline_cache(&info, None) }?)
    }

    /// The live owner's pipeline cache to pass to `vkCreate*Pipelines`.
    ///
    /// # Safety-usable invariant
    ///
    /// The cache is live while this owner is open. It was created externally
    /// synchronized, so the caller must hold `&mut Gpu` for as long as it uses
    /// the handle, not only for this call. `check::compute_pipeline` and
    /// `check::graphics_pipeline`, the only users, take `&mut Gpu` for their
    /// whole body. Each creation should be reported with
    /// [`Self::created_pipeline`].
    pub fn pipeline_cache(&mut self) -> Result<vk::PipelineCache, Error> {
        self.ensure_open()?;
        Ok(self.cache)
    }

    /// Records one pipeline creation through [`Self::pipeline_cache`].
    pub fn created_pipeline(&mut self, feedback: vk::PipelineCreationFeedback, host: Duration) {
        let valid = vk::PipelineCreationFeedbackFlags::VALID;
        let hit = valid | vk::PipelineCreationFeedbackFlags::APPLICATION_PIPELINE_CACHE_HIT;
        self.pipelines.created += 1;
        self.pipelines.with_feedback += u32::from(feedback.flags.contains(valid));
        self.pipelines.cache_hits += u32::from(feedback.flags.contains(hit));
        self.pipelines.host += host;
    }

    pub fn pipeline_stats(&self) -> PipelineStats {
        self.pipelines
    }

    /// Merges a trusted local pipeline cache file after checking its
    /// compatibility and checksum. O(n) in the file's size.
    ///
    /// # Safety
    ///
    /// Any payload that passes the file checks must be the exact bytes
    /// returned by an earlier `vkGetPipelineCacheData` call. Supply a
    /// driver-produced cache path protected from untrusted writers. The
    /// format checks alone cannot establish opaque payload provenance.
    pub unsafe fn load_pipeline_cache(&mut self, path: &Path) -> Result<Load, Error> {
        self.ensure_open()?;
        let payload = match pipeline_cache::read(&self.identity, path)? {
            None => return Ok(Load::Missing),
            Some(Err(reason)) => return Ok(Load::Refused(reason)),
            Some(Ok(payload)) => payload,
        };
        // SAFETY: the caller guarantees the opaque payload's provenance.
        // `read` verified its length and matched its device and driver.
        let loaded = unsafe { self.create_cache(&payload) }?;
        // SAFETY: `vkMergePipelineCaches` needs live caches of this device, a
        // destination not among the sources, and, as both are externally
        // synchronized, no concurrent use of either. `loaded` is new and
        // local, the field invariant gives `cache`, and `&mut self` excludes
        // other users.
        let merged = unsafe { self.device.merge_pipeline_caches(self.cache, &[loaded]) };
        // SAFETY: `vkDestroyPipelineCache` needs a live cache that is not in
        // use. `loaded` was only used by the merge above, which returned.
        unsafe { self.device.destroy_pipeline_cache(loaded, None) };
        merged?;
        Ok(Load::Warm {
            bytes: payload.len(),
        })
    }

    /// Saves the pipeline cache to `path` atomically, replacing any earlier or
    /// refused blob, and returns the driver blob's size. O(n) in that size.
    pub fn save_pipeline_cache(&mut self, path: &Path) -> Result<usize, Error> {
        self.ensure_open()?;
        let query = self.device.fp_v1_0().get_pipeline_cache_data;
        let device = self.device.handle();
        let mut size = 0;
        // SAFETY: this live cache belongs to `device`; `&mut self` excludes
        // other users. A null data pointer requests only the size.
        unsafe { query(device, self.cache, &mut size, ptr::null_mut()) }.result()?;
        let total = pipeline_cache::checked_save_size(size)?;
        let mut blob = Vec::new();
        blob.try_reserve_exact(total)
            .map_err(|_| vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;
        blob.resize(total, 0);
        let payload = &mut blob[pipeline_cache::HEADER..];
        // SAFETY: same cache and exclusive access as above. The initialized
        // buffer has `size` writable bytes and lives through the call.
        unsafe { query(device, self.cache, &mut size, payload.as_mut_ptr().cast()) }.result()?;
        blob.truncate(pipeline_cache::HEADER + size);
        pipeline_cache::check_vulkan_header(&self.identity, &blob[pipeline_cache::HEADER..])
            .map_err(|_| Error::CacheFile(std::io::ErrorKind::InvalidData))?;
        pipeline_cache::write_header(&self.identity, &mut blob);
        pipeline_cache::write_atomically(path, &blob)?;
        Ok(size)
    }

    /// # Safety-usable invariant
    ///
    /// The returned device is live while `self` is borrowed, and has
    /// `synchronization2` and `dynamicRendering` enabled.
    pub fn device(&self) -> &Device {
        assert!(!self.closed, "device owner is closed");
        &self.device
    }

    /// Takes ownership of `object`, which stays live until its batch retires or this owner finishes/drops.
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
    /// by `needs`, and it stays live until its batch retires or this owner finishes/drops.
    pub unsafe fn allocate(
        &mut self,
        needs: vk::MemoryRequirements,
        required: vk::MemoryPropertyFlags,
    ) -> Result<vk::DeviceMemory, Error> {
        // SAFETY: the same precondition.
        unsafe { self.allocate_with(needs, required, vk::MemoryAllocateFlags::empty()) }
    }

    /// [`Self::allocate`] with allocation `flags`.
    ///
    /// # Safety
    ///
    /// As for [`Self::allocate`]. `DEVICE_ADDRESS` also needs
    /// `bufferDeviceAddress` enabled.
    unsafe fn allocate_with(
        &mut self,
        needs: vk::MemoryRequirements,
        required: vk::MemoryPropertyFlags,
        flags: vk::MemoryAllocateFlags,
    ) -> Result<vk::DeviceMemory, Error> {
        self.ensure_open()?;
        if self.usage.allocations >= self.max_allocations
            || self.usage.allocated_bytes.checked_add(needs.size).is_none()
        {
            return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.into());
        }
        let kind = memory_type(&self.memory, needs.memory_type_bits, required)
            .ok_or(Error::NoMemoryType)?;
        let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(flags);
        let mut info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(kind);
        if !flags.flags.is_empty() {
            info = info.push_next(&mut flags);
        }
        injected(Call::Allocate)?;
        // SAFETY: `vkAllocateMemory` needs a live device, a non-zero size and a
        // memory type that exists and needs no extra feature. Vulkan never
        // reports a required size of zero. `kind` indexes this device's list,
        // by the field invariant, and `memory_type` only accepts basic flags.
        // A `DEVICE_ADDRESS` flag has its feature enabled, by the precondition.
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
    /// non-empty combination of transfer, vertex, indirect and storage-buffer flags,
    /// and, only on a device with `descriptor_buffer` enabled, shader device
    /// address and resource descriptor buffer flags. Memory of a buffer with a
    /// shader device address is allocated with `DEVICE_ADDRESS`.
    ///
    /// If this succeeds, the buffer is live until batch retirement or owner finalization, and its
    /// memory has every `required` flag and at least `size` bytes.
    pub unsafe fn buffer(
        &mut self,
        size: usize,
        usage: vk::BufferUsageFlags,
        required: vk::MemoryPropertyFlags,
    ) -> Result<Buffer, Error> {
        self.ensure_open()?;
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
        let flags = if usage.contains(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS) {
            vk::MemoryAllocateFlags::DEVICE_ADDRESS
        } else {
            vk::MemoryAllocateFlags::empty()
        };
        // SAFETY: `needs` came from a buffer of this device, and a device
        // address flag only comes with `bufferDeviceAddress`, by the
        // precondition.
        let memory = unsafe { self.allocate_with(needs, required, flags) }?;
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
    /// buffer bound at offset 0 of its own allocation. Returns the flags of
    /// the allocated memory type. On failure it releases every new object
    /// before returning, so no reference to the mapping remains.
    ///
    /// # Errors
    ///
    /// - `NoMemoryType`: the extension is not enabled; `address` or `len` is
    ///   not a nonzero multiple of `minImportedHostPointerAlignment`; the
    ///   buffer needs more than `len` bytes or a dedicated allocation; or no memory type that the driver
    ///   reports for the address is both allowed by the buffer and
    ///   `HOST_VISIBLE | HOST_COHERENT`. Coherence is needed because the host
    ///   writes through another mapping and never flushes this one.
    /// - A Vulkan error when the driver rejects the import, for example
    ///   `ERROR_OUT_OF_DEVICE_MEMORY` (measured for read-only pages) or
    ///   `ERROR_INVALID_EXTERNAL_HANDLE`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `address` is a mapping of ordinary host
    /// memory readable for `len` bytes. It must stay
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
    ) -> Result<(Buffer, vk::MemoryPropertyFlags), Error> {
        self.ensure_open()?;
        let (properties, alignment) = self.host.ok_or(Error::NoMemoryType)?;
        if len == 0
            || !(address.as_ptr().addr() as u64).is_multiple_of(alignment)
            || !(len as u64).is_multiple_of(alignment)
        {
            return Err(Error::NoMemoryType);
        }
        if self.usage.allocations >= self.max_allocations
            || self.usage.allocated_bytes.checked_add(len as u64).is_none()
        {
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
        // support check in `new` makes that type importable for this usage.
        let handle = unsafe { self.device.create_buffer(&info, None) }?;
        let checkpoint = self.checkpoint();
        // SAFETY: `own` needs a new, unowned child, which `handle` is.
        unsafe { self.own(Object::Buffer(handle)) };
        let result = (|| {
            let mut dedicated = vk::MemoryDedicatedRequirements::default();
            let mut requirements = vk::MemoryRequirements2::default().push_next(&mut dedicated);
            let query = vk::BufferMemoryRequirementsInfo2::default().buffer(handle);
            // SAFETY: a live buffer of this device, just created, and a
            // correctly typed, exclusively borrowed output chain.
            unsafe {
                self.device
                    .get_buffer_memory_requirements2(&query, &mut requirements)
            };
            let needs = requirements.memory_requirements;
            if needs.size > len as u64 || dedicated.requires_dedicated_allocation == vk::TRUE {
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
            // SAFETY: the pointer and size meet import alignment, the type
            // is allowed for both buffer and pointer, and the caller keeps
            // the mapping valid for the lifetime of the imported allocation.
            let memory = unsafe { self.device.allocate_memory(&info, None) }?;
            let flags = self.memory.memory_types[index as usize].property_flags;
            // SAFETY: new uniquely owned allocation with exact size and type.
            unsafe {
                self.own(Object::Memory {
                    handle: memory,
                    bytes: len as u64,
                    device_local: flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL),
                })
            };
            injected(Call::BindHost)?;
            // SAFETY: an unbound buffer and memory of an allowed type with
            // enough space at offset zero, using its advertised handle type.
            unsafe { self.device.bind_buffer_memory(handle, memory, 0) }?;
            self.usage.imported_bytes = self.usage.imported_bytes.saturating_add(len as u64);
            Ok((
                Buffer {
                    handle,
                    memory,
                    size: len,
                    allocation_size: len as u64,
                },
                flags,
            ))
        })();
        if result.is_err() {
            while self.objects.len() > checkpoint {
                let object = self.objects.pop().expect("new import object");
                // SAFETY: only the new buffer and its allocation, which
                // were never used in a command, were added after checkpoint.
                unsafe { self.destroy_object(object) };
            }
        }
        result
    }

    /// Returns a new primary command buffer that is recording for one use.
    ///
    /// # Safety-usable invariant
    ///
    /// The result came from `self`, is recording, and stays allocated until
    /// its batch retires or this owner finishes/drops. Its queue family supports graphics, compute and
    /// transfer commands.
    pub fn begin(&mut self) -> Result<vk::CommandBuffer, Error> {
        self.ensure_open()?;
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
    /// The caller must provide the same unmodified Buffer returned by
    /// Self::buffer on this still-live owner with HOST_VISIBLE memory. Its
    /// allocation must remain live and unmapped; no device work may access it
    /// during the guard's lifetime. Size and allocation metadata must be intact.
    ///
    /// If this succeeds, the pointer is non-null and valid for reads and writes
    /// of `buffer.size` bytes until the memory is unmapped or freed. The caller
    /// must not access those bytes while the device may be using them.
    unsafe fn map(&mut self, buffer: Buffer) -> Result<MappedMemory<'_>, Error> {
        // SAFETY: the guard's preconditions satisfy the persistent map
        // requirements. The guard unmaps before its borrow of self ends.
        let pointer = unsafe { self.map_persistent(buffer) }?;
        Ok(MappedMemory {
            device: &self.device,
            memory: buffer.memory,
            pointer,
        })
    }

    /// Maps the whole allocation without a scoped unmap guard. Freeing the
    /// allocation unmaps it, including on owner finalization.
    ///
    /// # Safety
    ///
    /// The caller must pass the unmodified buffer of this owner, with live,
    /// host-visible and currently unmapped memory. The returned pointer
    /// covers `buffer.size` bytes until unmap, retirement or finalization.
    /// Use the pointer only while the allocation lives, and only on ranges
    /// with no overlapping device access. Initialize bytes before reading.
    pub(crate) unsafe fn map_persistent(&mut self, buffer: Buffer) -> Result<*mut u8, Error> {
        self.ensure_open()?;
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
        let atom = self.atom_size;
        // SAFETY: this function's preconditions include those of `map`.
        let target = unsafe { self.map(buffer) }?;
        // SAFETY: `copy_nonoverlapping::<u8>` needs a source valid for reads and
        // a target valid for writes of `input.len()` bytes, with no overlap. `u8`
        // needs no alignment. `input` is a live slice, and the target is valid
        // for `buffer.size == input.len()` bytes by `map`'s postcondition. The
        // new mapping is separate from Rust memory, and no pending work uses it.
        // Afterwards, those bytes are initialized.
        unsafe { ptr::copy_nonoverlapping(input.as_ptr(), target.pointer, input.len()) };
        injected(Call::Flush)?;
        // SAFETY: `vkFlushMappedMemoryRanges` needs mapped memory and an aligned
        // range inside the mapping. The whole allocation is mapped; mapped_range
        // checks atom alignment and the allocation-tail exception against its size.
        // Flushing coherent memory is allowed.
        unsafe {
            target
                .device
                .flush_mapped_memory_ranges(&[mapped_range(buffer, atom)?])
        }?;
        drop(target);
        self.usage.uploaded_bytes = self.usage.uploaded_bytes.saturating_add(input.len() as u64);
        Ok(())
    }

    /// # Safety
    ///
    /// As for [`Self::map`]. The caller must also ensure that completed device
    /// work initialized all `buffer.size` bytes and made them available to the
    /// host, and that no pending work uses `buffer`.
    pub unsafe fn download(&mut self, buffer: Buffer) -> Result<Vec<u8>, Error> {
        let atom = self.atom_size;
        let mut output = vec![0; buffer.size];
        // SAFETY: this function's preconditions include those of `map`.
        let source = unsafe { self.map(buffer) }?;
        injected(Call::Invalidate)?;
        // SAFETY: as for the flush in `upload`, for
        // `vkInvalidateMappedMemoryRanges`. Device writes that were made
        // available to the host are visible to it afterwards.
        unsafe {
            source
                .device
                .invalidate_mapped_memory_ranges(&[mapped_range(buffer, atom)?])
        }?;
        // SAFETY: `copy_nonoverlapping::<u8>` needs a source valid for reads and
        // a target valid for writes of `buffer.size` bytes, with no overlap. `u8`
        // needs no alignment. `map`'s postcondition covers the source, whose
        // bytes are initialized and visible, with no pending work using them.
        // `output` is a separate live allocation of that length.
        unsafe { ptr::copy_nonoverlapping(source.pointer, output.as_mut_ptr(), buffer.size) };
        drop(source);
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
    /// its resources and the semaphores are owned by `self`, or an external
    /// owner retains them through the successful fence wait and all dependent
    /// operations. On error the external owner must quarantine them until it
    /// independently proves completion. Each semaphore to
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
        self.mark_unknown();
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
        self.unknown = false;
        Ok(())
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
    /// Move newly recorded resources into a retained batch.
    /// # Safety
    /// The caller must pass the exact checkpoint taken from this live owner
    /// immediately before isolated recording, and a batch id. Duplicate ids are rejected. No object
    /// after the checkpoint may parent an object outside this batch. Dependencies
    /// must remain among earlier objects in the batch or persistent objects
    /// before the checkpoint, and no work using this batch may be pending.
    pub unsafe fn seal(&mut self, checkpoint: usize, id: u64) -> Result<(), Error> {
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
        // SAFETY: the same preconditions, with no extra semaphores.
        unsafe { self.enqueue_with(commands, value, &[], &[]) }
    }
    /// As [`Self::enqueue`], and the first batch also waits for `waits` and
    /// the last also signals `signals`, such as a swapchain acquire and the
    /// semaphore a presentation waits for.
    ///
    /// # Safety
    /// As for [`Self::enqueue`]. Each binary semaphore to wait for must have a
    /// pending signal and no other pending wait, and each to signal must be
    /// unsignaled with no pending signal or wait. All are owned by `self`.
    pub unsafe fn enqueue_with(
        &mut self,
        commands: &[vk::CommandBuffer],
        value: u64,
        waits: &[vk::SemaphoreSubmitInfo],
        signals: &[vk::SemaphoreSubmitInfo],
    ) -> Result<(), Error> {
        if commands.is_empty() {
            return Err(Error::InvalidRequest);
        }
        let commands: Vec<_> = commands
            .iter()
            .map(|&c| vk::CommandBufferSubmitInfo::default().command_buffer(c))
            .collect();
        let signals: Vec<_> = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.timeline)
            .value(value)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)]
        .into_iter()
        .chain(signals.iter().copied())
        .collect();
        let previous = (self.latest != 0).then(|| {
            vk::SemaphoreSubmitInfo::default()
                .semaphore(self.timeline)
                .value(self.latest)
                .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        });
        let waits: Vec<_> = previous.into_iter().chain(waits.iter().copied()).collect();
        let last = commands.len() - 1;
        let infos: Vec<_> = commands
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let info = vk::SubmitInfo2::default().command_buffer_infos(std::slice::from_ref(c));
                let info = if i == 0 {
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
                self.mark_unknown();
                Err(e.into())
            }
        }
    }
    pub fn ensure_open(&self) -> Result<(), Error> {
        if self.closed {
            Err(Error::InvalidState)
        } else if self.unknown {
            Err(Error::CompletionUnknown)
        } else {
            Ok(())
        }
    }

    /// The device address of `buffer`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `buffer` is live on `self` and came from
    /// [`Self::buffer`] with `SHADER_DEVICE_ADDRESS` usage, which needs
    /// `bufferDeviceAddress` enabled.
    pub unsafe fn address(&self, buffer: Buffer) -> Result<u64, Error> {
        self.ensure_open()?;
        let info = vk::BufferDeviceAddressInfo::default().buffer(buffer.handle);
        // SAFETY: `vkGetBufferDeviceAddress` needs the feature and a live
        // buffer of this device with device-address usage, bound to memory
        // allocated with `DEVICE_ADDRESS`, which `Self::buffer` does for it.
        Ok(unsafe { self.device.get_buffer_device_address(&info) })
    }

    /// The `VK_EXT_descriptor_buffer` functions of this device. They exist
    /// only if `new` enabled the extension.
    pub fn descriptor_buffer(&self) -> Result<ash::ext::descriptor_buffer::Device, Error> {
        self.ensure_open()?;
        Ok(ash::ext::descriptor_buffer::Device::new(
            &self.context().instance,
            &self.device,
        ))
    }

    /// Waits for `value` with a host wait. After [`TIMEOUT_NS`] it fails
    /// with `Vulkan(TIMEOUT)`, and the work stays pending.
    pub fn wait(&mut self, value: u64) -> Result<u64, Error> {
        self.ensure_open()?;
        if value > self.latest {
            return Err(Error::CompletionUnknown);
        }
        injected(Call::Wait)?;
        let semaphores = [self.timeline];
        let values = [value];
        let info = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        // SAFETY: `vkWaitSemaphores` needs live timeline semaphores of this
        // device, which the field invariant gives. Waiting at most for
        // `latest` waits only for a signal that was submitted.
        unsafe { self.device.wait_semaphores(&info, TIMEOUT_NS) }?;
        self.observed = self.observed.max(value);
        if value == self.latest {
            self.in_flight = false;
        }
        // A later value observed by a counter query may have signaled after
        // the host wait. Return only the prefix covered by that wait.
        Ok(value)
    }

    pub fn completed(&mut self) -> Result<u64, Error> {
        if self.unknown {
            return Err(Error::CompletionUnknown);
        }
        if self.closed {
            return Ok(self.latest);
        }
        // SAFETY: a live timeline semaphore owned by this device. No other
        // thread can destroy it while this exclusive borrow exists.
        let value = unsafe { self.device.get_semaphore_counter_value(self.timeline) }?;
        #[cfg(test)]
        let value = if let Some(Fault::Counter(value)) = FAULT.get() {
            FAULT.set(None);
            // Injection may only supply an impossible sample. Never let a test
            // counter authorize completion that the native counter did not prove.
            if value >= self.observed && value <= self.latest {
                self.mark_unknown();
                return Err(Error::CompletionUnknown);
            }
            value
        } else {
            value
        };
        if value < self.observed || value > self.latest {
            self.mark_unknown();
            return Err(Error::CompletionUnknown);
        }
        self.observed = value;
        if value == self.latest {
            self.in_flight = false;
        }
        Ok(value)
    }
    pub fn finish(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if self.unknown {
            return Err(Error::CompletionUnknown);
        }
        injected(Call::Finish)?;
        // SAFETY: exclusive access to this device and its only queue. Errors
        // are propagated before claiming success; unknown work stays retained.
        unsafe { self.device.device_wait_idle() }?;
        self.in_flight = false;
        self.destroy_idle();
        Ok(())
    }
}

/// Used only by the Windows presentation check.
#[cfg_attr(
    not(any(windows, test)),
    expect(dead_code, reason = "used only by presentation")
)]
impl Gpu {
    /// Creates a binary semaphore owned by `self`.
    pub fn semaphore(&mut self) -> Result<vk::Semaphore, Error> {
        self.ensure_open()?;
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
        assert!(!self.closed, "context owner is closed");
        self.context.as_ref().expect("live context owner")
    }

    /// The device's only queue. Using it needs `&mut self` for exclusive access.
    pub fn queue(&mut self) -> vk::Queue {
        assert!(!self.closed, "queue owner is closed");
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
        self.unknown = true;
        self.in_flight = true;
    }
}

/// The pipeline cache is externally synchronized: every use is through
/// `&mut Gpu`, so the driver's internal locking would only add cost.
fn cache_info(data: &[u8]) -> vk::PipelineCacheCreateInfo<'_> {
    vk::PipelineCacheCreateInfo::default()
        .flags(vk::PipelineCacheCreateFlags::EXTERNALLY_SYNCHRONIZED)
        .initial_data(data)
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
    #[ignore = "needs a Vulkan 1.3 GPU and the Khronos validation layer"]
    fn closed_owner_refuses_pipeline_cache_access() {
        let context = Context::new(true, false).unwrap();
        let (physical, family) = context
            .devices()
            .unwrap()
            .into_iter()
            .find_map(|physical| {
                // SAFETY: this physical device was enumerated from context.
                let profile = unsafe { context.profile(physical) };
                if !profile.is_supported() {
                    return None;
                }
                // SAFETY: same live physical device and context.
                unsafe { context.graphics_compute_family(physical) }
                    .map(|family| (physical, family))
            })
            .expect("supported Vulkan device");
        let messages = context.messages();
        // SAFETY: the supported profile and queue query establish the base
        // Vulkan features and queue family. This requests no optional features.
        let mut gpu =
            unsafe { Gpu::new(context, physical, family, &[], Features::default()) }.unwrap();
        gpu.finish().unwrap();

        let directory = pipeline_cache::scratch("closed-owner");
        let path = directory.join("cache.bin");
        assert_eq!(gpu.pipeline_cache(), Err(Error::InvalidState));
        // SAFETY: the path is initially absent in a new private test directory.
        let load = unsafe { gpu.load_pipeline_cache(&path) };
        assert_eq!(load, Err(Error::InvalidState));
        assert_eq!(gpu.save_pipeline_cache(&path), Err(Error::InvalidState));
        assert!(!path.exists());
        std::fs::remove_dir(directory).unwrap();
        assert!(messages.is_empty());
    }

    #[test]
    fn pipeline_cache_is_externally_synchronized() {
        let data = [1, 2, 3];
        let info = cache_info(&data);
        assert!(info.flags == vk::PipelineCacheCreateFlags::EXTERNALLY_SYNCHRONIZED);
        assert_eq!(info.initial_data_size, 3);
    }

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
