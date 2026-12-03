//! Measures importing canonical guest backings by host address with
//! `VK_EXT_external_memory_host` against the upload path (#111). The
//! decision in `docs/HOST_MEMORY_IMPORT.md` is not to import, so only this
//! harness does.

use ash::vk;

use crate::Context;

/// The only usage an imported window gets: it is a copy source.
pub(crate) const IMPORT_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::TRANSFER_SRC;

/// Why a device can't import host memory: the measurement is skipped, never
/// passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// The device lacks `VK_EXT_external_memory_host`.
    Extension,
    /// Host-allocation handles cannot back a transfer source without a
    /// dedicated allocation, which host imports prohibit.
    Buffer,
    /// `minImportedHostPointerAlignment` is not a power of two, or exceeds the
    /// 64 KiB that canonical backings' OS windows can be aligned to.
    Alignment,
}

/// Largest import alignment a canonical backing window can meet: the Windows
/// allocation granularity, and at least the Linux page size.
pub(crate) const MAX_ALIGNMENT: u64 = 64 * 1024;

fn importable(features: vk::ExternalMemoryFeatureFlags) -> bool {
    features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        && !features.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY)
}

/// `minImportedHostPointerAlignment` if the device can import host-allocation
/// memory as a transfer-source buffer.
///
/// # Safety
///
/// The caller must ensure that `physical` was enumerated from the instance in
/// `context` and supports Vulkan 1.3.
pub(crate) unsafe fn support(
    context: &Context,
    physical: vk::PhysicalDevice,
) -> Result<u64, Unsupported> {
    // SAFETY: `physical` belongs to this live instance.
    let extensions = unsafe {
        context
            .instance
            .enumerate_device_extension_properties(physical)
    }
    .map_err(|_| Unsupported::Extension)?;
    if !extensions
        .iter()
        .any(|e| e.extension_name_as_c_str() == Ok(ash::ext::external_memory_host::NAME))
    {
        return Err(Unsupported::Extension);
    }
    let info = vk::PhysicalDeviceExternalBufferInfo::default()
        .usage(IMPORT_USAGE)
        .handle_type(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT);
    let mut external = vk::ExternalBufferProperties::default();
    // SAFETY: a core Vulkan 1.1 query on a device of this live 1.3 instance,
    // with valid input and a live output structure.
    unsafe {
        context
            .instance
            .get_physical_device_external_buffer_properties(physical, &info, &mut external)
    };
    if !importable(external.external_memory_properties.external_memory_features) {
        return Err(Unsupported::Buffer);
    }
    let mut host = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut host);
    // SAFETY: as above; the device has the extension whose structure is chained.
    unsafe {
        context
            .instance
            .get_physical_device_properties2(physical, &mut properties)
    };
    let alignment = host.min_imported_host_pointer_alignment;
    if !alignment.is_power_of_two() || alignment > MAX_ALIGNMENT {
        return Err(Unsupported::Alignment);
    }
    Ok(alignment)
}

#[cfg(test)]
mod tests;
