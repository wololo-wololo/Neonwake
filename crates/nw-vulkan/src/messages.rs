//! Collects validation warnings and errors.

use std::ffi::{CStr, c_void};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ash::vk;

/// Enough to diagnose a failure. One message already fails a check, so later
/// ones can be dropped without changing the result.
const MAX_MESSAGES: usize = 16;

#[derive(Clone, Default)]
pub struct Messages(Arc<Mutex<Vec<String>>>);

impl Messages {
    fn lock(&self) -> MutexGuard<'_, Vec<String>> {
        lock(&self.0)
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
    pub fn snapshot(&self) -> Vec<String> {
        self.lock().clone()
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.lock())
    }

    /// Creates messenger settings that report to this list.
    ///
    /// # Safety
    ///
    /// The caller must ensure that a clone of `self` stays alive until every
    /// instance and messenger created with these settings has been destroyed,
    /// or forever if any of them is leaked.
    pub unsafe fn messenger_info(&self) -> vk::DebugUtilsMessengerCreateInfoEXT<'static> {
        use vk::DebugUtilsMessageSeverityFlagsEXT as Severity;
        vk::DebugUtilsMessengerCreateInfoEXT::default()
            .message_severity(Severity::WARNING | Severity::ERROR)
            // Other message types include unrelated loader and overlay problems.
            .message_type(vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION)
            .pfn_user_callback(Some(on_message))
            .user_data(Arc::as_ptr(&self.0).cast_mut().cast())
    }
}

/// The list stays usable after a panic, as each change is a single `push` or
/// `take`.
fn lock(list: &Mutex<Vec<String>>) -> MutexGuard<'_, Vec<String>> {
    list.lock().unwrap_or_else(PoisonError::into_inner)
}

/// # Safety
///
/// The Vulkan implementation must ensure that `data` points to valid callback
/// data for the whole call. The creator of the messenger must ensure that
/// `user_data` points to a `Mutex<Vec<String>>` that stays alive for the whole
/// call and is only accessed through shared references.
unsafe extern "system" fn on_message(
    _severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    _types: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    user_data: *mut c_void,
) -> vk::Bool32 {
    // SAFETY: reading this field needs `data` to be non-null, aligned, readable
    // and initialized, which the implementation guarantees by this function's
    // preconditions.
    let id = unsafe { (*data).p_message_id_name };
    let id = if id.is_null() {
        "unnamed".to_owned()
    } else {
        // SAFETY: `CStr::from_ptr` needs a non-null, NUL-terminated string that
        // does not change while borrowed. `id` is not null, and Vulkan requires
        // this field to be null or such a string in valid callback data, which
        // lasts for the whole call. The borrow ends on this line.
        unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned()
    };
    // SAFETY: creating `&Mutex<_>` needs a non-null, aligned pointer to a live,
    // initialized value with no exclusive references. This function's
    // preconditions give all of that. The mutex handles concurrent callbacks.
    let list = unsafe { &*user_data.cast::<Mutex<Vec<String>>>() };
    let mut list = lock(list);
    if list.len() < MAX_MESSAGES {
        list.push(id);
    }
    // Applications must always return false here.
    vk::FALSE
}
