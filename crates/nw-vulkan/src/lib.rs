//! Vulkan capability discovery and validated backend checks.
//!
//! [`discover`] creates no logical device and runs no GPU work.

pub mod binding;
mod check;
pub mod display;
mod draw;
mod gpu;
pub mod guest;
mod host_import;
pub mod mesh;
mod messages;
pub mod pipeline_cache;
#[cfg(windows)]
mod present;
pub mod provider;
pub mod residency;
pub mod schedule;
mod schedule_driver;
#[cfg(windows)]
pub mod screen;
pub mod submission;

use std::ffi::CStr;
use std::fmt;

use ash::ext::{debug_utils, layer_settings};
use ash::{Entry, Instance, vk};

pub use check::{CheckResult, CheckRun, check_devices, measure_pipeline_cache};
use messages::Messages;
#[cfg(windows)]
pub use present::check_presentation;

const VALIDATION_LAYER: &CStr = c"VK_LAYER_KHRONOS_validation";
/// The last one makes synchronization validation track shader accesses.
const VALIDATION_SETTINGS: [&CStr; 3] = [
    c"validate_core",
    c"validate_sync",
    c"syncval_shader_accesses_heuristic",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// No usable Vulkan loader was found.
    LoaderUnavailable,
    /// The loader does not support Vulkan 1.3 instances.
    InstanceVersion,
    /// The Khronos validation layer is missing, or missed a known hazard.
    ValidationUnavailable,
    /// Validation rejected the work, so it was not submitted.
    Validation,
    /// The device list changed during the run.
    DevicesChanged,
    /// The device does not meet the proposed base profile.
    UnsupportedDevice,
    /// The embedded SPIR-V could not be read.
    InvalidShader,
    /// No usable memory type has the required properties.
    NoMemoryType,
    InvalidMemoryRange,
    /// A closed owner or invalid resource lifecycle was used.
    InvalidState,
    /// Completion is unproven; resources remain quarantined.
    CompletionUnknown,
    /// The presentation check's window could not be created or resized.
    Window,
    /// The presentation check's window had no size when it should be visible.
    NotVisible,
    /// The device cannot present to the window with the formats and usage the
    /// presentation check needs.
    UnsupportedSurface,
    /// Explicit presentation-fence capability is absent.
    UnsupportedPresentation,
    /// A batch with this id is already retained; nothing was moved into it.
    DuplicateBatch,
    /// The device cannot run the guest wave: its compute subgroups cannot be
    /// required to have the wave's size, or lack an operation or feature the
    /// module uses.
    UnsupportedWave,
    /// A pipeline cache file could not be read or written.
    CacheFile(std::io::ErrorKind),
    /// The cache replacement was published, but directory sync failed.
    CacheFileDirectorySync(std::io::ErrorKind),
    /// Guest inputs do not match the module's interface.
    GuestInterface,
    /// The device fails a requirement of the mesh path, named by the rejection.
    UnsupportedMesh(mesh::Rejection),
    /// The device lacks what [`binding`]'s descriptor ring needs; the
    /// rejection names the first missing feature or limit.
    UnsupportedBinding(binding::Rejection),
    /// A caller broke a documented precondition that is checked at run time,
    /// such as an empty submission or a frame of the wrong size. Nothing ran.
    InvalidRequest,
    Vulkan(vk::Result),
}

impl From<vk::Result> for Error {
    fn from(result: vk::Result) -> Self {
        Self::Vulkan(result)
    }
}

/// Tells identical devices apart. It can identify a machine, so it must never
/// be reported, and its `Debug` output hides it.
#[derive(PartialEq)]
struct DeviceUuid([u8; vk::UUID_SIZE]);

impl fmt::Debug for DeviceUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Properties that are only queried on Vulkan 1.3 devices.
#[derive(Debug, PartialEq)]
pub struct Details {
    /// Every checked feature and whether the device supports it.
    pub features: Vec<(&'static str, bool)>,
    /// Required features that are missing.
    pub missing: Vec<&'static str>,
    pub subgroup_size: u32,
    pub min_subgroup_size: u32,
    pub max_subgroup_size: u32,
    /// Raw `VkShaderStageFlags` and `VkSubgroupFeatureFlags` bits.
    pub subgroup_stages: u32,
    pub subgroup_operations: u32,
    /// Raw `VkShaderStageFlags` bits of the stages that can require a subgroup
    /// size.
    pub required_subgroup_stages: u32,
    /// Most subgroups one compute workgroup can have.
    pub max_workgroup_subgroups: u32,
    /// `maxComputeWorkGroupSize` and `maxComputeWorkGroupInvocations`.
    pub max_workgroup_size: [u32; 3],
    pub max_workgroup_invocations: u32,
    /// `subgroupQuadOperationsInAllStages`. Recorded only: quad operations
    /// are always available in the fragment stage, which is all Quad-wave
    /// needs.
    pub quad_operations_in_all_stages: bool,
    /// `VK_EXT_mesh_shader` features and limits, when the device has the extension.
    pub mesh: Option<mesh::MeshProfile>,
    pub max_storage_buffer_range: u32,
    pub max_compute_shared_memory: u32,
    pub min_storage_buffer_alignment: u64,
    pub non_coherent_atom_size: u64,
    /// Format name and raw optimal-tiling `VkFormatFeatureFlags` bits.
    pub formats: Vec<(&'static str, u32)>,
    /// `None` if the device lacks `VK_EXT_descriptor_buffer`.
    pub descriptor_buffer: Option<binding::DescriptorBufferProfile>,
    uuid: DeviceUuid,
}

impl Details {
    /// Whether the device has the named feature from [`Details::features`].
    /// O(f) for the constant number f of recorded features.
    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|&(n, on)| n == name && on)
    }

    /// The facts [`nw_shader::wave::select`] reads. Stage and operation bits
    /// are Vulkan's, which `nw_shader::wave` uses as well.
    pub fn waves(&self) -> nw_shader::wave::DeviceWaves {
        let feature = |name| self.has_feature(name);
        nw_shader::wave::DeviceWaves {
            min_subgroup_size: self.min_subgroup_size,
            max_subgroup_size: self.max_subgroup_size,
            subgroup_stages: self.subgroup_stages,
            subgroup_operations: self.subgroup_operations,
            required_subgroup_stages: self.required_subgroup_stages,
            subgroup_size_control: feature("subgroupSizeControl"),
            compute_full_subgroups: feature("computeFullSubgroups"),
            maximal_reconvergence: feature("shaderMaximalReconvergence"),
            quad_control: feature("shaderQuadControl"),
            demote_to_helper: feature("shaderDemoteToHelperInvocation"),
            fragment_stores_and_atomics: feature("fragmentStoresAndAtomics"),
            max_workgroup_size: self.max_workgroup_size,
            max_workgroup_invocations: self.max_workgroup_invocations,
            max_workgroup_subgroups: self.max_workgroup_subgroups,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Profile {
    pub vendor: u32,
    pub device: u32,
    pub driver: u32,
    /// Major, minor and patch version.
    pub api: [u32; 3],
    /// `None` if the device does not support Vulkan 1.3.
    pub details: Option<Details>,
}

impl Profile {
    /// Whether the device meets the proposed base profile. This is not a claim
    /// about guest or title compatibility.
    pub fn is_supported(&self) -> bool {
        self.details
            .as_ref()
            .is_some_and(|details| details.missing.is_empty())
    }
}

/// Destroys the instance before the loader that provides its functions.
struct Context {
    // Safety invariant: live child of `instance`, if present.
    messenger: Option<(debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
    // Safety invariant: live, created by `_entry`, with no live child objects
    // when this value is dropped, other than `messenger`.
    instance: Instance,
    // Safety invariant: every messenger of `instance` reports to this list.
    messages: Messages,
    _entry: Entry,
}

#[cfg(windows)]
impl Context {
    /// The surface functions of this instance, for presentation.
    fn surface_fns(
        &self,
    ) -> (
        ash::khr::surface::Instance,
        ash::khr::win32_surface::Instance,
    ) {
        (
            ash::khr::surface::Instance::new(&self._entry, &self.instance),
            ash::khr::win32_surface::Instance::new(&self._entry, &self.instance),
        )
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if let Some((functions, messenger)) = self.messenger.take() {
            // SAFETY: `vkDestroyDebugUtilsMessengerEXT` needs a live messenger,
            // no concurrent use and no callback in progress. The field invariant
            // and `&mut self` cover the first two. Callbacks only run during
            // Vulkan calls, and no other call can be using this instance.
            unsafe { functions.destroy_debug_utils_messenger(messenger, None) };
        }
        // SAFETY: `vkDestroyInstance` needs a live instance, no remaining child
        // objects and no concurrent use. The field invariant and the messenger's
        // destruction above give the first two, and `&mut self` the third. No
        // custom allocator was used to create it. This call may still report
        // messages. `messages` and `_entry` are dropped after this body, so both
        // the list and the loader are still alive.
        unsafe { self.instance.destroy_instance(None) };
    }
}

impl Context {
    /// With `validate`, requests core and synchronization validation, and fails
    /// if the layer is missing. External layer settings can override this
    /// request, so `check_devices` also proves that hazards are detected. With
    /// `surface`, also enables the extensions for Win32 window surfaces.
    fn new(validate: bool, surface: bool) -> Result<Self, Error> {
        // SAFETY: `Entry::load` needs the system Vulkan library to be a
        // conforming loader whose initialization is sound. That is a trust
        // assumption about the host that cannot be checked here.
        let entry = unsafe { Entry::load() }.map_err(|_| Error::LoaderUnavailable)?;
        // SAFETY: the loader is loaded, and this call has no other preconditions.
        let version = unsafe { entry.try_enumerate_instance_version() }?;
        if version.unwrap_or(vk::API_VERSION_1_0) < vk::API_VERSION_1_3 {
            return Err(Error::InstanceVersion);
        }
        if validate {
            // SAFETY: as for the version query above.
            let layers = unsafe { entry.enumerate_instance_layer_properties() }?;
            let is_validation =
                |l: &vk::LayerProperties| l.layer_name_as_c_str() == Ok(VALIDATION_LAYER);
            if !layers.iter().any(is_validation) {
                return Err(Error::ValidationUnavailable);
            }
        }

        let messages = Messages::default();
        let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let layers = [VALIDATION_LAYER.as_ptr()];
        let mut extensions = Vec::new();
        if validate {
            extensions.extend([debug_utils::NAME.as_ptr(), layer_settings::NAME.as_ptr()]);
        }
        if surface {
            extensions.extend([
                ash::khr::surface::NAME.as_ptr(),
                ash::khr::get_surface_capabilities2::NAME.as_ptr(),
                ash::ext::surface_maintenance1::NAME.as_ptr(),
            ]);
            #[cfg(windows)]
            extensions.push(ash::khr::win32_surface::NAME.as_ptr());
        }
        let enabled = vk::TRUE;
        // ash's `values` helper counts bytes, but Vulkan counts `VkBool32`s. Using
        // it would let the layer read past `enabled`, so set the fields directly.
        let settings = VALIDATION_SETTINGS.map(|name| vk::LayerSettingEXT {
            p_layer_name: VALIDATION_LAYER.as_ptr(),
            p_setting_name: name.as_ptr(),
            ty: vk::LayerSettingTypeEXT::BOOL32,
            value_count: 1,
            p_values: (&raw const enabled).cast(),
            ..Default::default()
        });
        let mut settings = vk::LayerSettingsCreateInfoEXT::default().settings(&settings);
        // SAFETY: `messenger_info` needs a clone of `messages` to outlive the
        // instance. If creation fails, there is no instance, and this local
        // outlives the call. If it succeeds, `Context` owns both and drops the
        // list after destroying the instance. Leaking one leaks the other.
        let mut instance_messenger = unsafe { messages.messenger_info() };
        let mut info = vk::InstanceCreateInfo::default()
            .application_info(&application)
            .enabled_extension_names(&extensions);
        if validate {
            info = info
                .enabled_layer_names(&layers)
                .push_next(&mut settings)
                .push_next(&mut instance_messenger);
        }
        // SAFETY: `vkCreateInstance` needs valid info whose pointers outlive the
        // call. Everything `info` refers to is a local or a static C string. Each
        // setting has one `VkBool32`, and `p_values` points to exactly one. If
        // chained, the two structures are distinct and correctly typed, and the
        // extensions they need are requested. Missing layers or extensions cause
        // an error. `Context` takes ownership, so the instance is destroyed once.
        let instance = unsafe { entry.create_instance(&info, None) }?;
        let mut context = Self {
            messenger: None,
            instance,
            messages,
            _entry: entry,
        };
        if validate {
            let functions = debug_utils::Instance::new(&context._entry, &context.instance);
            // SAFETY: as for `instance_messenger`. `context` owns the list and
            // destroys this messenger before dropping it.
            let info = unsafe { context.messages.messenger_info() };
            // SAFETY: `vkCreateDebugUtilsMessengerEXT` needs a live instance with
            // `VK_EXT_debug_utils` enabled and valid info, all set up above. The
            // handle is stored in its owning field, which keeps its invariant.
            let messenger = unsafe { functions.create_debug_utils_messenger(&info, None) }?;
            context.messenger = Some((functions, messenger));
        }
        Ok(context)
    }

    /// Whether this instance was created with the validation layer and its
    /// messenger.
    #[cfg(windows)]
    fn validating(&self) -> bool {
        self.messenger.is_some()
    }

    /// Returns a handle to the message list that can outlive this context.
    fn messages(&self) -> Messages {
        self.messages.clone()
    }

    /// # Safety-usable invariant
    ///
    /// Every returned handle was enumerated from `self.instance`.
    fn devices(&self) -> Result<Vec<vk::PhysicalDevice>, Error> {
        // SAFETY: `vkEnumeratePhysicalDevices` needs a live instance, which the
        // field invariant gives.
        Ok(unsafe { self.instance.enumerate_physical_devices() }?)
    }

    /// Returns a queue family that supports both graphics and compute.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `device` was enumerated from `self.instance`.
    ///
    /// Any returned index is a queue family of `device` with both flags.
    unsafe fn graphics_compute_family(&self, device: vk::PhysicalDevice) -> Option<u32> {
        let required = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
        // SAFETY: this core Vulkan 1.0 query needs a physical device of a live
        // instance, given by the precondition and the field invariant.
        let families = unsafe {
            self.instance
                .get_physical_device_queue_family_properties(device)
        };
        (0..)
            .zip(families)
            .find(|(_, family)| family.queue_flags.contains(required))
            .map(|(index, _)| index)
    }

    /// # Safety
    ///
    /// The caller must ensure that `device` was enumerated from `self.instance`.
    unsafe fn profile(&self, device: vk::PhysicalDevice) -> Profile {
        // SAFETY: this core Vulkan 1.0 query needs a physical device of a live
        // instance, given by the precondition and the field invariant.
        let base = unsafe { self.instance.get_physical_device_properties(device) };
        let api = base.api_version;
        Profile {
            vendor: base.vendor_id,
            device: base.device_id,
            driver: base.driver_version,
            api: [
                vk::api_version_major(api),
                vk::api_version_minor(api),
                vk::api_version_patch(api),
            ],
            details: (api >= vk::API_VERSION_1_3).then(|| {
                // SAFETY: `device` is from this instance, by this function's
                // precondition, and its Vulkan version was just checked.
                unsafe { self.details(device, &base.limits) }
            }),
        }
    }

    /// # Safety
    ///
    /// The caller must ensure that `device` was enumerated from `self.instance`
    /// and supports Vulkan 1.3.
    unsafe fn details(
        &self,
        device: vk::PhysicalDevice,
        limits: &vk::PhysicalDeviceLimits,
    ) -> Details {
        // SAFETY: `device` belongs to this live instance.
        let extensions = unsafe { self.instance.enumerate_device_extension_properties(device) };
        let has = |name| {
            extensions
                .as_ref()
                .is_ok_and(|list| list.iter().any(|e| e.extension_name_as_c_str() == Ok(name)))
        };
        let has_reconvergence = has(ash::khr::shader_maximal_reconvergence::NAME);
        let has_barycentric = has(ash::khr::fragment_shader_barycentric::NAME);
        let has_quad_control = has(ash::khr::shader_quad_control::NAME);
        let has_mesh = has(ash::ext::mesh_shader::NAME);
        let has_descriptor_buffer = has(ash::ext::descriptor_buffer::NAME);
        let mut descriptor_buffer = vk::PhysicalDeviceDescriptorBufferFeaturesEXT::default();
        let mut descriptor_buffer_properties =
            vk::PhysicalDeviceDescriptorBufferPropertiesEXT::default();
        let mut barycentric = vk::PhysicalDeviceFragmentShaderBarycentricFeaturesKHR::default();
        let mut reconvergence = vk::PhysicalDeviceShaderMaximalReconvergenceFeaturesKHR::default();
        let mut quad_control = vk::PhysicalDeviceShaderQuadControlFeaturesKHR::default();
        let mut mesh = vk::PhysicalDeviceMeshShaderFeaturesEXT::default();
        let mut features12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut features13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut features12)
            .push_next(&mut features13);
        if has_reconvergence {
            features = features.push_next(&mut reconvergence);
        }
        if has_barycentric {
            features = features.push_next(&mut barycentric);
        }
        if has_quad_control {
            features = features.push_next(&mut quad_control);
        }
        if has_mesh {
            features = features.push_next(&mut mesh);
        }
        if has_descriptor_buffer {
            features = features.push_next(&mut descriptor_buffer);
        }
        // SAFETY: `device` belongs to this live 1.3 instance, so the function is
        // available. The chain holds distinct, correctly typed structures that
        // are exclusively borrowed for the call. The reconvergence,
        // barycentric, quad-control, mesh and descriptor-buffer structures
        // are chained only when the device has their extensions.
        unsafe {
            self.instance
                .get_physical_device_features2(device, &mut features)
        };
        let int64 = features.features.shader_int64;
        let core = features.features;
        let reconverges =
            has_reconvergence && reconvergence.shader_maximal_reconvergence == vk::TRUE;

        let mut properties11 = vk::PhysicalDeviceVulkan11Properties::default();
        let mut properties12 = vk::PhysicalDeviceVulkan12Properties::default();
        let mut properties13 = vk::PhysicalDeviceVulkan13Properties::default();
        let mut mesh_properties = vk::PhysicalDeviceMeshShaderPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default()
            .push_next(&mut properties11)
            .push_next(&mut properties12)
            .push_next(&mut properties13);
        if has_mesh {
            properties = properties.push_next(&mut mesh_properties);
        }
        if has_descriptor_buffer {
            properties = properties.push_next(&mut descriptor_buffer_properties);
        }
        // SAFETY: as above, with distinct property structures. The mesh and
        // descriptor-buffer ones are included only with their extensions.
        unsafe {
            self.instance
                .get_physical_device_properties2(device, &mut properties)
        };

        // SAFETY: `device` is from this instance, by this function's precondition.
        let has_queue = unsafe { self.graphics_compute_family(device) }.is_some();

        let required = [
            ("graphics-compute-queue", has_queue),
            ("synchronization2", features13.synchronization2 == vk::TRUE),
            ("dynamicRendering", features13.dynamic_rendering == vk::TRUE),
            (
                "pipelineCreationCacheControl",
                features13.pipeline_creation_cache_control == vk::TRUE,
            ),
            (
                "timelineSemaphore",
                features12.timeline_semaphore == vk::TRUE,
            ),
            (
                "bufferDeviceAddress",
                features12.buffer_device_address == vk::TRUE,
            ),
        ];
        let optional = [
            ("shaderInt64", int64 == vk::TRUE),
            (
                "fullDrawIndexUint32",
                core.full_draw_index_uint32 == vk::TRUE,
            ),
            (
                "shaderDenormPreserveFloat32",
                properties12.shader_denorm_preserve_float32 == vk::TRUE,
            ),
            (
                "shaderRoundingModeRTEFloat32",
                properties12.shader_rounding_mode_rte_float32 == vk::TRUE,
            ),
            (
                "shaderSignedZeroInfNanPreserveFloat32",
                properties12.shader_signed_zero_inf_nan_preserve_float32 == vk::TRUE,
            ),
            (
                "subgroupSizeControl",
                features13.subgroup_size_control == vk::TRUE,
            ),
            (
                "computeFullSubgroups",
                features13.compute_full_subgroups == vk::TRUE,
            ),
            (
                "subgroupBroadcastDynamicId",
                features12.subgroup_broadcast_dynamic_id == vk::TRUE,
            ),
            ("shaderMaximalReconvergence", reconverges),
            (
                "shaderQuadControl",
                has_quad_control && quad_control.shader_quad_control == vk::TRUE,
            ),
            ("meshShader", has_mesh && mesh.mesh_shader == vk::TRUE),
            ("taskShader", has_mesh && mesh.task_shader == vk::TRUE),
            (
                "vertexPipelineStoresAndAtomics",
                core.vertex_pipeline_stores_and_atomics == vk::TRUE,
            ),
            (
                "fragmentStoresAndAtomics",
                core.fragment_stores_and_atomics == vk::TRUE,
            ),
            (
                "shaderDemoteToHelperInvocation",
                features13.shader_demote_to_helper_invocation == vk::TRUE,
            ),
            (
                "fragmentShaderBarycentric",
                has_barycentric && barycentric.fragment_shader_barycentric == vk::TRUE,
            ),
            (
                "shaderZeroInitializeWorkgroupMemory",
                features13.shader_zero_initialize_workgroup_memory == vk::TRUE,
            ),
            (
                "runtimeDescriptorArray",
                features12.runtime_descriptor_array == vk::TRUE,
            ),
            (
                "shaderSampledImageArrayNonUniformIndexing",
                features12.shader_sampled_image_array_non_uniform_indexing == vk::TRUE,
            ),
            (
                "descriptorBuffer",
                has_descriptor_buffer && descriptor_buffer.descriptor_buffer == vk::TRUE,
            ),
        ];
        let formats = [
            ("R8G8B8A8_UNORM", vk::Format::R8G8B8A8_UNORM),
            ("R32_UINT", vk::Format::R32_UINT),
            ("D32_SFLOAT", vk::Format::D32_SFLOAT),
        ];
        Details {
            features: required.into_iter().chain(optional).collect(),
            missing: required
                .into_iter()
                .filter_map(|(name, supported)| (!supported).then_some(name))
                .collect(),
            descriptor_buffer: has_descriptor_buffer.then(|| {
                binding::DescriptorBufferProfile::new(
                    &descriptor_buffer,
                    &descriptor_buffer_properties,
                )
            }),
            uuid: DeviceUuid(properties11.device_uuid),
            subgroup_size: properties11.subgroup_size,
            min_subgroup_size: properties13.min_subgroup_size,
            max_subgroup_size: properties13.max_subgroup_size,
            subgroup_stages: properties11.subgroup_supported_stages.as_raw(),
            subgroup_operations: properties11.subgroup_supported_operations.as_raw(),
            required_subgroup_stages: properties13.required_subgroup_size_stages.as_raw(),
            max_workgroup_subgroups: properties13.max_compute_workgroup_subgroups,
            max_workgroup_size: limits.max_compute_work_group_size,
            max_workgroup_invocations: limits.max_compute_work_group_invocations,
            quad_operations_in_all_stages: properties11.subgroup_quad_operations_in_all_stages
                == vk::TRUE,
            mesh: has_mesh.then(|| mesh::MeshProfile::new(&mesh, &mesh_properties)),
            max_storage_buffer_range: limits.max_storage_buffer_range,
            max_compute_shared_memory: limits.max_compute_shared_memory_size,
            min_storage_buffer_alignment: limits.min_storage_buffer_offset_alignment,
            non_coherent_atom_size: limits.non_coherent_atom_size,
            formats: formats
                .into_iter()
                .map(|(name, format)| {
                    // SAFETY: `device` belongs to this live instance, and
                    // `format` is a core Vulkan 1.0 format.
                    let support = unsafe {
                        self.instance
                            .get_physical_device_format_properties(device, format)
                    };
                    (name, support.optimal_tiling_features.as_raw())
                })
                .collect(),
        }
    }
}

/// Reports every Vulkan device in loader order, including unsupported ones.
pub fn discover() -> Result<Vec<Profile>, Error> {
    profiles(false)
}

fn profiles(validate: bool) -> Result<Vec<Profile>, Error> {
    let context = Context::new(validate, false)?;
    Ok(context
        .devices()?
        .into_iter()
        .map(|device| {
            // SAFETY: by the safety-usable invariant of `devices`, `device` was
            // enumerated from `context`, which is still alive.
            unsafe { context.profile(device) }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn profile(missing: Option<Vec<&'static str>>) -> Profile {
        Profile {
            vendor: 0,
            device: 0,
            driver: 0,
            api: [1, 3, 0],
            details: missing.map(|missing| Details {
                features: Vec::new(),
                missing,
                uuid: DeviceUuid([0; vk::UUID_SIZE]),
                subgroup_size: 0,
                min_subgroup_size: 0,
                max_subgroup_size: 0,
                subgroup_stages: 0,
                subgroup_operations: 0,
                required_subgroup_stages: 0,
                max_workgroup_subgroups: 0,
                max_workgroup_size: [0; 3],
                max_workgroup_invocations: 0,
                quad_operations_in_all_stages: false,
                mesh: None,
                max_storage_buffer_range: 0,
                max_compute_shared_memory: 0,
                min_storage_buffer_alignment: 0,
                non_coherent_atom_size: 0,
                formats: Vec::new(),
                descriptor_buffer: None,
            }),
        }
    }

    #[test]
    fn debug_output_hides_the_device_uuid() {
        let debug = |byte| {
            let mut profile = profile(Some(Vec::new()));
            profile.details.as_mut().unwrap().uuid = DeviceUuid([byte; vk::UUID_SIZE]);
            format!("{profile:?} {profile:#?}")
        };
        // Output that doesn't depend on the UUID can't reveal any of it.
        assert_eq!(debug(1), debug(2));
        assert!(debug(1).contains("<redacted>"));
    }

    #[test]
    fn support_needs_vulkan_1_3_and_every_required_feature() {
        assert!(profile(Some(Vec::new())).is_supported());
        assert!(!profile(Some(vec!["synchronization2"])).is_supported());
        assert!(!profile(None).is_supported());
    }
}
