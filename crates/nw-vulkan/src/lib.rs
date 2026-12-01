//! Vulkan capability discovery. It creates no logical device and runs no GPU work.

use ash::{Entry, Instance, vk};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// No usable Vulkan loader was found.
    LoaderUnavailable,
    /// The loader does not support Vulkan 1.3 instances.
    InstanceVersion,
    Vulkan(vk::Result),
}

impl From<vk::Result> for Error {
    fn from(result: vk::Result) -> Self {
        Self::Vulkan(result)
    }
}

/// Properties that are only queried on Vulkan 1.3 devices.
#[derive(Debug)]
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
    pub max_storage_buffer_range: u32,
    pub max_compute_shared_memory: u32,
    pub min_storage_buffer_alignment: u64,
    pub non_coherent_atom_size: u64,
    /// Format name and raw optimal-tiling `VkFormatFeatureFlags` bits.
    pub formats: Vec<(&'static str, u32)>,
}

#[derive(Debug)]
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
    // Safety invariant: live, created by `_entry`, with no live child objects.
    instance: Instance,
    _entry: Entry,
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: `vkDestroyInstance` needs a live instance, no remaining child
        // objects and no concurrent use. The field invariant gives the first
        // two, and `&mut self` the third. No custom allocator was used to create
        // it. `_entry` is dropped after this body, so the loader is still loaded.
        unsafe { self.instance.destroy_instance(None) };
    }
}

impl Context {
    fn new() -> Result<Self, Error> {
        // SAFETY: `Entry::load` needs the system Vulkan library to be a
        // conforming loader whose initialization is sound. That is a trust
        // assumption about the host that cannot be checked here.
        let entry = unsafe { Entry::load() }.map_err(|_| Error::LoaderUnavailable)?;
        // SAFETY: the loader is loaded, and this call has no other preconditions.
        let version = unsafe { entry.try_enumerate_instance_version() }?;
        if version.unwrap_or(vk::API_VERSION_1_0) < vk::API_VERSION_1_3 {
            return Err(Error::InstanceVersion);
        }
        let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let info = vk::InstanceCreateInfo::default().application_info(&application);
        // SAFETY: `info` and the `application` it borrows are valid and outlive
        // the call. No layers, extensions, `pNext` chain or allocator are used.
        // `Context` takes ownership, so the instance is destroyed exactly once.
        let instance = unsafe { entry.create_instance(&info, None) }?;
        Ok(Self {
            instance,
            _entry: entry,
        })
    }

    fn profile(&self, device: vk::PhysicalDevice) -> Profile {
        // SAFETY: `device` was enumerated from this live instance, and this is a
        // core Vulkan 1.0 query with no other preconditions.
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
            details: (api >= vk::API_VERSION_1_3).then(|| self.details(device, &base.limits)),
        }
    }

    /// Must only be called for a Vulkan 1.3 device. The structures chained below
    /// would be ignored by an older one, which would report nothing as supported.
    fn details(&self, device: vk::PhysicalDevice, limits: &vk::PhysicalDeviceLimits) -> Details {
        let mut features12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut features13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut features12)
            .push_next(&mut features13);
        // SAFETY: `device` belongs to this live 1.3 instance, so the function is
        // available. The chain holds two distinct, correctly typed structures
        // that are exclusively borrowed for the call.
        unsafe {
            self.instance
                .get_physical_device_features2(device, &mut features)
        };
        let int64 = features.features.shader_int64;

        let mut properties11 = vk::PhysicalDeviceVulkan11Properties::default();
        let mut properties13 = vk::PhysicalDeviceVulkan13Properties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default()
            .push_next(&mut properties11)
            .push_next(&mut properties13);
        // SAFETY: as above, with two distinct property structures.
        unsafe {
            self.instance
                .get_physical_device_properties2(device, &mut properties)
        };

        // SAFETY: `device` belongs to this live instance, and this is a core
        // Vulkan 1.0 query with no other preconditions.
        let families = unsafe {
            self.instance
                .get_physical_device_queue_family_properties(device)
        };
        let graphics_compute = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
        let has_queue = families
            .iter()
            .any(|family| family.queue_flags.contains(graphics_compute));

        let required = [
            ("graphics-compute-queue", has_queue),
            ("synchronization2", features13.synchronization2 == vk::TRUE),
            ("dynamicRendering", features13.dynamic_rendering == vk::TRUE),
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
                "subgroupSizeControl",
                features13.subgroup_size_control == vk::TRUE,
            ),
            (
                "runtimeDescriptorArray",
                features12.runtime_descriptor_array == vk::TRUE,
            ),
            (
                "shaderSampledImageArrayNonUniformIndexing",
                features12.shader_sampled_image_array_non_uniform_indexing == vk::TRUE,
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
            subgroup_size: properties11.subgroup_size,
            min_subgroup_size: properties13.min_subgroup_size,
            max_subgroup_size: properties13.max_subgroup_size,
            subgroup_stages: properties11.subgroup_supported_stages.as_raw(),
            subgroup_operations: properties11.subgroup_supported_operations.as_raw(),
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
    let context = Context::new()?;
    // SAFETY: the instance stays alive until `context` is dropped, after every
    // use of these handles. None of them leaves this function.
    let devices = unsafe { context.instance.enumerate_physical_devices() }?;
    Ok(devices
        .into_iter()
        .map(|device| context.profile(device))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(missing: Option<Vec<&'static str>>) -> Profile {
        Profile {
            vendor: 0,
            device: 0,
            driver: 0,
            api: [1, 3, 0],
            details: missing.map(|missing| Details {
                features: Vec::new(),
                missing,
                subgroup_size: 0,
                min_subgroup_size: 0,
                max_subgroup_size: 0,
                subgroup_stages: 0,
                subgroup_operations: 0,
                max_storage_buffer_range: 0,
                max_compute_shared_memory: 0,
                min_storage_buffer_alignment: 0,
                non_coherent_atom_size: 0,
                formats: Vec::new(),
            }),
        }
    }

    #[test]
    fn support_needs_vulkan_1_3_and_every_required_feature() {
        assert!(profile(Some(Vec::new())).is_supported());
        assert!(!profile(Some(vec!["synchronization2"])).is_supported());
        assert!(!profile(None).is_supported());
    }
}
