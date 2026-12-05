//! Windowed presentation check, Windows only. It clears and presents swapchain
//! images in a real window while the window is resized, minimized and
//! restored, and reads back every presented image. Host-authored clears are not
//! evidence of guest rendering.

use std::mem::ManuallyDrop;
use std::ptr;

use ash::khr::{surface, swapchain};
use ash::vk;
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetWindowLongPtrW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW,
    SHOW_WINDOW_CMD, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_CLOSE, WM_QUIT, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};

use crate::check::{
    COPY_WRITE, CheckResult, CheckRun, HOST_READ, color_range, copy_region, image_barrier,
    prove_validation, same_device,
};
use crate::gpu::{Buffer, Call, Gpu, Object, TIMEOUT_NS, injected};
use crate::messages::Messages;
use crate::{Context, Error, Profile, profiles};

#[cfg(test)]
thread_local! { static FORCE_OUT_OF_DATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

/// Frames presented while the window is visible, before and after each change.
const FRAMES: u32 = 3;
/// Attempts per frame while the swapchain is out of date.
const ATTEMPTS: u32 = 4;
/// Outer window sizes before and after the resize.
const SIZES: [(i32, i32); 2] = [(320, 240), (480, 300)];

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Forwards every message except `WM_CLOSE`, so that the window is destroyed
/// only by `Window::drop`, after its surface.
///
/// # Safety
/// Called only by Win32 for the class registered in `Window::with_names`, on
/// its owning thread, with the original message arguments. This class reserves
/// GWLP_USERDATA for an integer close flag; it is never interpreted as a pointer.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_CLOSE {
        // SAFETY: Win32 supplies this class's live window on its owning thread.
        // GWLP_USERDATA accepts a LONG_PTR value and initially contains zero;
        // the application owns this slot, and 1 is only an integer flag.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1) };
        return 0;
    }
    // SAFETY: the arguments are those this procedure was called with.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// A top-level window of this thread and its module, destroyed when dropped.
pub(crate) struct Window {
    pub(crate) hwnd: HWND,
    pub(crate) module: HINSTANCE,
}

impl Window {
    pub(crate) fn close_requested(&self) -> bool {
        self.pump();
        // SAFETY: Window owns this live HWND, stays on its creation thread,
        // and destroys it only in Drop. This reads the integer slot reserved
        // by window_proc; no returned value is dereferenced.
        unsafe { GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) != 0 }
    }
    /// Creates and shows a presentation check window of outer size
    /// `(width, height)`.
    pub(crate) fn new(size: (i32, i32)) -> Result<Self, Error> {
        Self::with_names(
            size,
            "NeonwakePresentationCheck",
            "Neonwake presentation check",
        )
    }

    /// As [`Self::new`], with its own window class and title.
    pub(crate) fn with_names(
        (width, height): (i32, i32),
        class: &str,
        title: &str,
    ) -> Result<Self, Error> {
        let class = wide(class);
        let title = wide(title);
        // SAFETY: `GetModuleHandleW` with a null name returns this program's
        // module, and has no other requirements.
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        let info = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        // SAFETY: `RegisterClassW` needs valid info whose strings outlive the
        // call, which `class` does. A class registered earlier in this process
        // is reused, as its settings are the same.
        let registered = unsafe { RegisterClassW(&info) } != 0
            // SAFETY: `GetLastError` has no requirements.
            || unsafe { GetLastError() } == ERROR_CLASS_ALREADY_EXISTS;
        if !registered {
            return Err(Error::Window);
        }
        // SAFETY: `CreateWindowExW` needs a registered class and valid strings,
        // both live for the call. No parent, menu or creation data is used.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width,
                height,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(Error::Window);
        }
        let window = Self {
            hwnd,
            module: instance,
        };
        // The first call may use the launcher's show state, such as minimized,
        // instead of its argument. The second always shows the window.
        window.show(SW_SHOWNORMAL);
        window.show(SW_SHOWNORMAL);
        Ok(window)
    }

    /// Handles messages for this check's window; preserves thread quit messages.
    pub(crate) fn pump(&self) {
        // SAFETY: `MSG` is plain data, for which all-zero bytes are valid.
        let mut message: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: MSG is writable and hwnd is this thread's live window.
        while unsafe { PeekMessageW(&mut message, self.hwnd, 0, 0, PM_REMOVE) } != 0 {
            if message.message == WM_QUIT {
                // SAFETY: PostQuitMessage has no pointer or handle arguments.
                // Restore the thread's quit request for its owning event loop.
                unsafe { PostQuitMessage(message.wParam as i32) };
                break;
            }
            // SAFETY: `DispatchMessageW` accepts any message that
            // `PeekMessageW` returned.
            unsafe { DispatchMessageW(&message) };
        }
    }

    pub(crate) fn resize(&self, (width, height): (i32, i32)) -> Result<(), Error> {
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        // SAFETY: `SetWindowPos` needs a window handle; it fails safely if the
        // window was closed. The flags keep its position and order.
        let resized =
            unsafe { SetWindowPos(self.hwnd, ptr::null_mut(), 0, 0, width, height, flags) };
        self.pump();
        if resized != 0 {
            Ok(())
        } else {
            Err(Error::Window)
        }
    }

    pub(crate) fn show(&self, command: SHOW_WINDOW_CMD) {
        // SAFETY: as for `resize`. The result is the previous visibility, not
        // an error.
        unsafe { ShowWindow(self.hwnd, command) };
        self.pump();
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: `DestroyWindow` needs a window of this thread, which `Window`
        // is, as it is not `Send`. `window_proc` ignores `WM_CLOSE`, so nothing
        // else destroys it.
        unsafe { DestroyWindow(self.hwnd) };
    }
}

/// RGBA bytes of frame `index`. The channels differ for every index used, so
/// swapped channels fail, and each frame differs from the last.
fn color(index: u32) -> [u8; 4] {
    let step = (index % 12) as u8;
    [16 + 8 * step, 240 - 8 * step, 128 + step, 255]
}

#[derive(Default)]
struct Stats {
    /// Frames presented with every pixel read back and compared.
    presented: u32,
    matched: u32,
    /// Frames skipped because the window was minimized.
    skipped: u32,
    /// Swapchains successfully replaced after the first.
    recreated: u32,
    /// Whether the frames after the resize used a new swapchain of a new size.
    resized: bool,
}

impl Stats {
    /// Every visible frame was presented and matched, the resize replaced the
    /// swapchain, and nothing was presented while minimized.
    fn passed(&self) -> bool {
        self.presented == 3 * FRAMES
            && self.matched == self.presented
            && self.resized
            && self.skipped == FRAMES
    }
}

struct Swapchain {
    handle: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    /// One per image, signaled by the frame's submission and waited on by its
    /// presentation.
    rendered: Vec<vk::Semaphore>,
    extent: vk::Extent2D,
    readback: Buffer,
}

/// Presents to one window.
///
/// `Drop::drop` destroys the swapchain, surface and window if nothing may be
/// pending. Afterwards, `gpu` destroys its objects, the device and instance.
struct Presenter {
    // Safety invariant: created with the swapchain extension, from an instance
    // with the surface extensions.
    gpu: Gpu,
    // Safety invariant: initialized exactly while surface is non-null; that
    // surface was created for this window. Closed paths never dereference it.
    window: ManuallyDrop<Window>,
    surface_fns: surface::Instance,
    // Safety invariant: null after finalization, otherwise a live instance child.
    surface: vk::SurfaceKHR,
    swapchain_fns: swapchain::Device,
    // Safety invariant: if present, a live swapchain of `surface` and `gpu`.
    swapchain: Option<Swapchain>,
    /// Whether the swapchain must be replaced before the next frame.
    stale: bool,
    // Safety invariant: owned by `gpu`, and unsignaled between frames. If an
    // acquire signals it and no submission waits on it, `gpu` is marked unknown.
    acquired: vk::Semaphore,
    // Safety invariant: null only during construction, then owned by gpu.
    // When present_pending is true it belongs to the most recent enqueued
    // presentation, or that operation is undecidable and all owners quarantine.
    // When false, every prior request has signaled its fence. Reset occurs only
    // in this state, before assigning the fence to the next request.
    present_fence: vk::Fence,
    present_pending: bool,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    stats: Stats,
    /// Validation messages so far. Work is never submitted after one.
    messages: Messages,
}

impl Drop for Presenter {
    fn drop(&mut self) {
        if self.surface == vk::SurfaceKHR::null() {
            return;
        }
        if self.gpu.is_idle() && !self.present_pending {
            self.destroy_surface();
        } else {
            // Unknown queue or presentation completion retains all dependent objects.
            self.gpu.mark_unknown();
        }
    }
}

impl Presenter {
    /// # Safety
    ///
    /// The caller must enable KHR_surface, KHR_win32_surface,
    /// KHR_get_surface_capabilities2 and EXT_surface_maintenance1 in `context`,
    /// and ensure `physical` and `family` meet [`Gpu::new`]'s requirements.
    unsafe fn new(
        context: Context,
        physical: vk::PhysicalDevice,
        family: u32,
        window: Window,
    ) -> Result<Self, Error> {
        // SAFETY: the preconditions cover Gpu::new and the instance dependencies
        // of KHR_swapchain and EXT_swapchain_maintenance1. Gpu::new checks the
        // device extensions and queries the maintenance1 feature before enabling it.
        let gpu = unsafe {
            Gpu::new(
                context,
                physical,
                family,
                &[swapchain::NAME, ash::ext::swapchain_maintenance1::NAME],
                crate::gpu::Features::default(),
            )
        }?;
        let context = gpu.context();
        let (surface_fns, win32) = context.surface_fns();
        let info = vk::Win32SurfaceCreateInfoKHR::default()
            .hinstance(window.module as vk::HINSTANCE)
            .hwnd(window.hwnd as vk::HWND);
        // SAFETY: `vkCreateWin32SurfaceKHR` needs a live instance with the Win32
        // surface extension and a live window of this program, which only
        // `Window::drop` destroys. If this fails, `gpu` and `window` are dropped
        // normally, as no surface exists.
        let surface = unsafe { win32.create_win32_surface(&info, None) }?;
        let swapchain_fns = swapchain::Device::new(&context.instance, gpu.device());
        let messages = context.messages();
        let mut presenter = Self {
            gpu,
            window: ManuallyDrop::new(window),
            surface_fns,
            surface,
            swapchain_fns,
            swapchain: None,
            stale: true,
            acquired: vk::Semaphore::null(),
            present_fence: vk::Fence::null(),
            present_pending: false,
            physical,
            format: vk::Format::UNDEFINED,
            stats: Stats::default(),
            messages,
        };
        presenter.acquired = presenter.gpu.semaphore()?;
        // SAFETY: live device and default unsignaled fence create info.
        presenter.present_fence = unsafe {
            presenter
                .gpu
                .device()
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }?;
        // SAFETY: new, uniquely owned device child; retained through every presentation.
        unsafe { presenter.gpu.own(Object::Fence(presenter.present_fence)) };
        // SAFETY: `physical` and `family` belong to this instance, and the
        // surface is live.
        let supported = unsafe {
            presenter
                .surface_fns
                .get_physical_device_surface_support(physical, family, surface)
        }?;
        if !supported {
            return Err(Error::UnsupportedSurface);
        }
        // SAFETY: physical and surface belong to this instance, and the
        // selected family was just proven to support this surface.
        let formats = unsafe {
            presenter
                .surface_fns
                .get_physical_device_surface_formats(physical, surface)
        }?;
        let unorm = [vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM];
        presenter.format = formats
            .iter()
            .find(|f| {
                unorm.contains(&f.format) && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .ok_or(Error::UnsupportedSurface)?
            .format;
        Ok(presenter)
    }

    fn wait_present(&mut self) -> Result<(), Error> {
        if !self.present_pending {
            return Ok(());
        }
        // SAFETY: live fence attached to the only pending presentation. Exclusive access.
        let result = injected(Call::PresentWait).and_then(|()| {
            // SAFETY: live owned fence; the only outstanding presentation signals it.
            unsafe {
                self.gpu
                    .device()
                    .wait_for_fences(&[self.present_fence], true, TIMEOUT_NS)
            }
            .map_err(Error::from)
        });
        if let Err(error) = result {
            self.gpu.mark_unknown();
            return Err(error);
        }
        self.present_pending = false;
        Ok(())
    }

    fn destroy_surface(&mut self) {
        if self.surface == vk::SurfaceKHR::null() {
            return;
        }
        assert!(!self.present_pending && self.gpu.is_idle());
        if let Some(swapchain) = self.swapchain.take() {
            // SAFETY: all presentations have signaled their retirement fences and rendering completed.
            unsafe { self.swapchain_fns.destroy_swapchain(swapchain.handle, None) };
        }
        // SAFETY: live surface, no swapchain remains. Window outlives surface destruction.
        unsafe {
            self.surface_fns.destroy_surface(self.surface, None);
            ManuallyDrop::drop(&mut self.window);
        }
        self.surface = vk::SurfaceKHR::null();
    }

    fn finalize(&mut self) -> Result<(), Error> {
        if self.surface != vk::SurfaceKHR::null() {
            self.gpu.ensure_open()?;
        }
        self.wait_present()?;
        self.destroy_surface();
        self.gpu.finish()?;
        self.check_messages()
    }

    /// The bytes every pixel of frame `index` must have in memory.
    fn expected(&self, index: u32) -> [u8; 4] {
        let [r, g, b, a] = color(index);
        if self.format == vk::Format::B8G8R8A8_UNORM {
            [b, g, r, a]
        } else {
            [r, g, b, a]
        }
    }

    /// Replaces the swapchain with one of `caps.current_extent`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `caps` is the surface's current capabilities
    /// and that the extent is not zero.
    unsafe fn recreate(&mut self, caps: &vk::SurfaceCapabilitiesKHR) -> Result<(), Error> {
        let usage = vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC;
        let alpha = [
            vk::CompositeAlphaFlagsKHR::OPAQUE,
            vk::CompositeAlphaFlagsKHR::INHERIT,
        ]
        .into_iter()
        .find(|&alpha| caps.supported_composite_alpha.contains(alpha));
        let (true, Some(alpha)) = (caps.supported_usage_flags.contains(usage), alpha) else {
            return Err(Error::UnsupportedSurface);
        };
        let count = match caps.max_image_count {
            0 => caps.min_image_count + 1,
            max => (caps.min_image_count + 1).min(max),
        };
        let extent = caps.current_extent;
        let size = extent.width as usize * extent.height as usize * 4;
        // Each replacement adds a buffer and semaphores that `gpu` frees at the
        // end. The check replaces the swapchain only a few times.
        // SAFETY: the size is not zero, and the usage is one transfer flag.
        let readback = unsafe {
            self.gpu.buffer(
                size,
                vk::BufferUsageFlags::TRANSFER_DST,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            )
        }?;
        self.wait_present()?;
        let old = self.swapchain.take();
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(count)
            .image_format(self.format)
            .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(alpha)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(false)
            .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |s| s.handle));
        // SAFETY: `vkCreateSwapchainKHR` needs a live surface supported by this
        // device and its queue family, and settings within its capabilities.
        // `new` checked the support and format, and the rest come from `caps`.
        // FIFO is always supported. The old swapchain, if any, belongs to the
        // same surface.
        let created = unsafe { self.swapchain_fns.create_swapchain(&info, None) };
        let replaced = old.is_some();
        if let Some(old) = old {
            // SAFETY: as in `Drop::drop`. Creation retired the old swapchain,
            // even if it failed. Submission and presentation fences have completed.
            unsafe { self.swapchain_fns.destroy_swapchain(old.handle, None) };
        }
        let handle = created?;
        self.stats.recreated += u32::from(replaced);
        // Stored at once, so `Drop` destroys it if a later step fails. A
        // failed presenter is never used again.
        self.swapchain = Some(Swapchain {
            handle,
            images: Vec::new(),
            rendered: Vec::new(),
            extent,
            readback,
        });
        // SAFETY: `handle` is a live swapchain of this device.
        let images = unsafe { self.swapchain_fns.get_swapchain_images(handle) }?;
        let rendered = (0..images.len())
            .map(|_| self.gpu.semaphore())
            .collect::<Result<_, _>>()?;
        if let Some(swapchain) = &mut self.swapchain {
            swapchain.images = images;
            swapchain.rendered = rendered;
        }
        self.stale = false;
        Ok(())
    }

    /// Presents frame `index` and returns whether every pixel matched, or
    /// `None` if the window is minimized and nothing was presented.
    fn frame(&mut self, index: u32) -> Result<Option<bool>, Error> {
        if self.surface == vk::SurfaceKHR::null() {
            return Err(Error::InvalidState);
        }
        self.gpu.ensure_open()?;
        for _ in 0..ATTEMPTS {
            self.window.pump();
            // SAFETY: `physical` belongs to this instance, and the surface is
            // live.
            let caps = unsafe {
                self.surface_fns
                    .get_physical_device_surface_capabilities(self.physical, self.surface)
            }?;
            let extent = caps.current_extent;
            if extent.width == u32::MAX {
                // Win32 surfaces always report their window's size.
                return Err(Error::UnsupportedSurface);
            }
            if extent.width == 0 || extent.height == 0 {
                return Ok(None);
            }
            if self.stale || self.swapchain.as_ref().is_none_or(|s| s.extent != extent) {
                // SAFETY: `caps` was just queried, and its extent is not zero.
                unsafe { self.recreate(&caps) }?;
            }
            self.wait_present()?;
            // SAFETY: previous use completed; fence is owned by this device.
            unsafe { self.gpu.device().reset_fences(&[self.present_fence]) }?;
            let Some(swapchain) = &self.swapchain else {
                unreachable!("`recreate` succeeded");
            };
            let (handle, readback) = (swapchain.handle, swapchain.readback);
            // SAFETY: `vkAcquireNextImageKHR` needs a live swapchain and an
            // unsignaled semaphore with no pending operation. The last
            // submission that waited on `acquired` has completed.
            let acquired = unsafe {
                self.swapchain_fns.acquire_next_image(
                    handle,
                    TIMEOUT_NS,
                    self.acquired,
                    vk::Fence::null(),
                )
            };
            let image = match acquired {
                Ok((image, suboptimal)) => {
                    self.stale |= suboptimal;
                    image as usize
                }
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    self.stale = true;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let (target, rendered) = (swapchain.images[image], swapchain.rendered[image]);
            // From here, an image is acquired and `acquired` will be signaled.
            // If the frame stops before it is presented, neither can be proven
            // finished, so everything is leaked.
            // SAFETY: `target` was just acquired with a pending signal of
            // `acquired`, and `rendered` is its semaphore, as `render` needs.
            let rendered_frame = unsafe { self.render(target, rendered, extent, readback, index) };
            // Presentation is work too: never present after a validation
            // message, which the submission itself may have reported.
            if let Err(error) = rendered_frame.and_then(|()| self.check_messages()) {
                self.gpu.mark_unknown();
                return Err(error);
            }
            let (semaphores, swapchains, images) = ([rendered], [handle], [image as u32]);
            let fences = [self.present_fence];
            let mut retirement = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
            let present = vk::PresentInfoKHR::default()
                .push_next(&mut retirement)
                .wait_semaphores(&semaphores)
                .swapchains(&swapchains)
                .image_indices(&images);
            let queue = self.gpu.queue();
            self.present_pending = true;
            // SAFETY: `vkQueuePresentKHR` needs a queue that supports
            // presentation, an acquired image in the `PRESENT_SRC_KHR` layout and
            // a semaphore with a pending signal, with exclusive access to the
            // queue. `new` checked support, the submission moved the image to
            // that layout and signals `rendered`, and `&mut self` gives access.
            // Maintenance1 is enabled; the owned fence was reset after waiting
            // its prior request, is unsignaled and not pending elsewhere. The
            // fence/swapchain/image arrays all have exactly one element.
            let result = unsafe { self.swapchain_fns.queue_present(queue, &present) };
            #[cfg(test)]
            let result = if FORCE_OUT_OF_DATE.get() && result.is_ok() {
                // The real request was enqueued, so its real fence must retire.
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR)
            } else {
                result
            };
            match result {
                Ok(suboptimal) => self.stale |= suboptimal,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    // QueuePresent still enqueues the semaphore wait and fence.
                    // Recreation waits for that fence before retiring the chain.
                    self.stale = true;
                    self.wait_present()?;
                    continue;
                }
                Err(error) => {
                    self.gpu.mark_unknown();
                    return Err(error.into());
                }
            }
            self.wait_present()?;
            // SAFETY: `readback` is an unmapped, host-visible buffer of `gpu`.
            // The completed copy wrote every byte, and the last barrier made
            // them available to the host.
            let pixels = unsafe { self.gpu.download(readback) }?;
            let expected = self.expected(index);
            return Ok(Some(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|&pixel| pixel == expected),
            ));
        }
        Err(Error::Vulkan(vk::Result::ERROR_OUT_OF_DATE_KHR))
    }

    fn check_messages(&self) -> Result<(), Error> {
        if self.messages.is_empty() {
            Ok(())
        } else {
            Err(Error::Validation)
        }
    }

    /// Records and submits frame `index` to the acquired `target`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `target` is an image of the current
    /// swapchain, of `extent`, that was just acquired, that the acquire left a
    /// pending signal of `self.acquired`, and that `rendered` is that image's
    /// semaphore, with no pending wait.
    unsafe fn render(
        &mut self,
        target: vk::Image,
        rendered: vk::Semaphore,
        extent: vk::Extent2D,
        readback: Buffer,
        index: u32,
    ) -> Result<(), Error> {
        let commands = self.gpu.begin()?;
        // SAFETY: `commands` is recording, `target` was just acquired and has
        // `extent`, and `readback` has room for every pixel.
        unsafe { record(&mut self.gpu, commands, target, extent, readback, index) };
        // SAFETY: as for `vkEndCommandBuffer` in `check::run`.
        unsafe { self.gpu.device().end_command_buffer(commands) }?;
        // As in `check::run`, never submit after a validation message: the
        // recording may be invalid, for example out of bounds.
        self.check_messages()?;
        let waits = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.acquired)
            .stage_mask(vk::PipelineStageFlags2::CLEAR)];
        let signals = [vk::SemaphoreSubmitInfo::default()
            .semaphore(rendered)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        // SAFETY: commands is executable and came from gpu, which owns buffers
        // and semaphores. Presenter retains the externally owned swapchain image
        // through the render fence and the subsequent present fence; on error
        // Drop quarantines the image, surface, window and gpu together.
        // Acquired has the pending acquire signal. Rendered is unused on first
        // use, or its previous present fence has signaled before reuse. The
        // barriers recorded above establish transfer and host visibility.
        unsafe { self.gpu.submit(commands, &waits, &signals) }
    }

    /// Presents `FRAMES` frames, counting them in `self.stats`. If `visible`,
    /// a skipped frame is an error: the window must have a size.
    fn frames(&mut self, first: u32, visible: bool) -> Result<(), Error> {
        for index in first..first + FRAMES {
            match self.frame(index)? {
                Some(matched) => {
                    self.stats.presented += 1;
                    self.stats.matched += u32::from(matched);
                }
                None if visible => return Err(Error::NotVisible),
                None => self.stats.skipped += 1,
            }
        }
        Ok(())
    }

    fn extent(&self) -> Option<vk::Extent2D> {
        self.swapchain.as_ref().map(|swapchain| swapchain.extent)
    }

    /// Presents, resizes, minimizes and restores, then finalizes explicitly.
    fn run(mut self) -> Result<Stats, Error> {
        self.frames(0, true)?;
        let (extent, recreated) = (self.extent(), self.stats.recreated);
        self.window.resize(SIZES[1])?;
        self.frames(FRAMES, true)?;
        self.stats.resized = self.stats.recreated > recreated && self.extent() != extent;
        self.window.show(SW_MINIMIZE);
        // Nothing should be presented while minimized, so the same indices are
        // used again after restoring.
        self.frames(2 * FRAMES, false)?;
        self.window.show(SW_RESTORE);
        self.frames(2 * FRAMES, true)?;
        self.finalize()?;
        Ok(std::mem::take(&mut self.stats))
    }
}

/// Clears `target`, copies it to `readback` and prepares it for presentation.
///
/// # Safety
///
/// The caller must ensure that `commands` came from [`Gpu::begin`] on `gpu` and
/// is recording outside rendering, that `target` is a swapchain image of
/// `extent` with transfer usage, acquired for this frame, and that `readback`
/// is an unused buffer of `gpu` with `TRANSFER_DST` usage and room for every
/// pixel.
unsafe fn record(
    gpu: &mut Gpu,
    commands: vk::CommandBuffer,
    target: vk::Image,
    extent: vk::Extent2D,
    readback: Buffer,
    index: u32,
) {
    use vk::AccessFlags2 as Access;
    use vk::ImageLayout as Layout;
    use vk::PipelineStageFlags2 as Stage;
    let clear_write = (Stage::CLEAR, Access::TRANSFER_WRITE);
    let barriers = [
        // Waits for the acquire semaphore, whose wait stage is `CLEAR`.
        image_barrier(
            target,
            (Stage::CLEAR, Access::NONE),
            clear_write,
            (Layout::UNDEFINED, Layout::TRANSFER_DST_OPTIMAL),
        ),
        image_barrier(
            target,
            clear_write,
            (Stage::COPY, Access::TRANSFER_READ),
            (Layout::TRANSFER_DST_OPTIMAL, Layout::TRANSFER_SRC_OPTIMAL),
        ),
        // The signal operation after the commands covers presentation.
        image_barrier(
            target,
            (Stage::COPY, Access::NONE),
            (Stage::NONE, Access::NONE),
            (Layout::TRANSFER_SRC_OPTIMAL, Layout::PRESENT_SRC_KHR),
        ),
    ];
    let [r, g, b, a] = color(index).map(|channel| f32::from(channel) / 255.0);
    let clear = vk::ClearColorValue {
        float32: [r, g, b, a],
    };
    fn dependency<'a>(barriers: &'a [vk::ImageMemoryBarrier2<'a>]) -> vk::DependencyInfo<'a> {
        vk::DependencyInfo::default().image_memory_barriers(barriers)
    }
    let device = gpu.device();
    // SAFETY: each command needs a recording command buffer outside rendering
    // and exclusive access to its pool, which the preconditions and the
    // borrow of `gpu` give. The barriers name a live image and its only
    // subresource, with stages that a graphics queue supports. The clear and
    // copy use the layouts the barriers set, and the copy fits `readback`.
    unsafe {
        device.cmd_pipeline_barrier2(commands, &dependency(&barriers[..1]));
        device.cmd_clear_color_image(
            commands,
            target,
            Layout::TRANSFER_DST_OPTIMAL,
            &clear,
            &[color_range()],
        );
        device.cmd_pipeline_barrier2(commands, &dependency(&barriers[1..2]));
        device.cmd_copy_image_to_buffer(
            commands,
            target,
            Layout::TRANSFER_SRC_OPTIMAL,
            readback.handle,
            &[copy_region(extent)],
        );
        device.cmd_pipeline_barrier2(commands, &dependency(&barriers[2..]));
        gpu.barrier(commands, COPY_WRITE, HOST_READ);
    }
}

/// Runs the presentation scenario on the device at `index`.
fn present_device(expected: &[Profile], index: usize) -> Result<CheckResult, Error> {
    let context = Context::new(true, true)?;
    let devices = context.devices()?;
    let &physical = devices.get(index).ok_or(Error::DevicesChanged)?;
    let messages = context.messages();
    // SAFETY: `physical` was enumerated from `context`.
    let profile = unsafe { context.profile(physical) };
    same_device(expected, index, devices.len(), &profile)?;
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) };
    let result = match family {
        Some(family) if profile.is_supported() => Window::new(SIZES[0]).and_then(|window| {
            // SAFETY: `context` enabled the surface extensions. A supported
            // profile means Vulkan 1.3 with `synchronization2` and
            // `dynamicRendering`, and `family` is a graphics and compute family
            // of this device.
            let presenter = unsafe { Presenter::new(context, physical, family, window) }?;
            presenter.run().map(|stats| stats.passed())
        }),
        _ => Err(Error::UnsupportedDevice),
    };
    Ok(CheckResult {
        name: "presentation",
        profile,
        result,
        // Read last, so that messages from teardown are included.
        messages: messages.take(),
    })
}

fn run_checks(results: &mut Vec<CheckResult>) -> Result<(), Error> {
    let expected = profiles(true)?;
    prove_validation(&expected, results)?;
    for index in 0..expected.len() {
        results.push(present_device(&expected, index)?);
    }
    Ok(())
}

/// Proves that validation works, then runs the presentation scenario on every
/// device, each in its own window and instance.
pub fn check_presentation() -> CheckRun {
    let mut results = Vec::new();
    let error = run_checks(&mut results).err();
    CheckRun { results, error }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_presenter() -> Presenter {
        let context = Context::new(true, true).unwrap();
        let physical = context.devices().unwrap()[0];
        // SAFETY: physical was enumerated from this live context.
        let profile = unsafe { context.profile(physical) };
        assert!(profile.is_supported());
        // SAFETY: same enumerated device; profile checks required features.
        let family = unsafe { context.graphics_compute_family(physical) }.unwrap();
        // SAFETY: context enabled all surface/maintenance dependencies; supported
        // profile and queried family meet Gpu::new, window is live and uniquely owned.
        unsafe { Presenter::new(context, physical, family, Window::new(SIZES[0]).unwrap()) }
            .unwrap()
    }
    #[test]
    #[ignore = "needs Vulkan validation and a desktop; process exit releases quarantine"]
    fn unknown_acquire_or_render_state_blocks_retry_and_finalization() {
        let mut p = test_presenter();
        crate::gpu::LEAKED.set(false);
        crate::gpu::FAULT.set(Some(crate::gpu::Fault::Call(
            Call::Submit,
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
        )));
        assert_eq!(
            p.frame(0),
            Err(Error::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY))
        );
        assert_eq!(p.frame(1), Err(Error::CompletionUnknown));
        assert_eq!(p.finalize(), Err(Error::CompletionUnknown));
        p.check_messages().unwrap();
        drop(p);
        assert!(crate::gpu::LEAKED.get());
    }
    #[test]
    #[ignore = "needs Vulkan validation and a desktop"]
    fn exhausted_out_of_date_retries_wait_and_release_resources() {
        FORCE_OUT_OF_DATE.set(true);
        crate::gpu::LEAKED.set(false);
        let expected = profiles(true).unwrap();
        let result = present_device(&expected, 0).unwrap();
        FORCE_OUT_OF_DATE.set(false);
        assert_eq!(
            result.result,
            Err(Error::Vulkan(vk::Result::ERROR_OUT_OF_DATE_KHR))
        );
        assert!(!crate::gpu::LEAKED.get());
        assert!(result.messages.is_empty(), "{result:?}");
    }
    #[test]
    #[ignore = "needs Vulkan validation and a desktop"]
    fn presentation_finalization_is_idempotent_and_rejects_later_frames() {
        let mut p = test_presenter();
        assert_eq!(p.frame(0).unwrap(), Some(true));
        p.finalize().unwrap();
        p.finalize().unwrap();
        assert_eq!(p.frame(1), Err(Error::InvalidState));
        p.check_messages().unwrap();
    }

    #[test]
    fn frame_colors_differ_in_every_channel() {
        for index in 0..3 * FRAMES {
            let [r, g, b, _] = color(index);
            assert!(r != g && g != b && r != b, "{index}");
            assert_ne!(color(index), color(index + 1));
        }
    }

    #[test]
    fn stats_pass_only_with_every_phase() {
        let passing = || Stats {
            presented: 3 * FRAMES,
            matched: 3 * FRAMES,
            skipped: FRAMES,
            recreated: 1,
            resized: true,
        };
        assert!(passing().passed());
        let failing = [
            Stats {
                matched: 3 * FRAMES - 1,
                ..passing()
            },
            Stats {
                presented: 4 * FRAMES,
                matched: 4 * FRAMES,
                skipped: 0,
                ..passing()
            },
            Stats {
                resized: false,
                ..passing()
            },
            Stats {
                presented: 2 * FRAMES,
                matched: 2 * FRAMES,
                ..passing()
            },
        ];
        for stats in failing {
            assert!(!stats.passed());
        }
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop; process exit releases quarantined window"]
    fn presentation_wait_failure_retains_resources_and_fails() {
        crate::gpu::FAULT.set(Some(crate::gpu::Fault::Call(
            Call::PresentWait,
            vk::Result::TIMEOUT,
        )));
        crate::gpu::LEAKED.set(false);
        let expected = profiles(true).unwrap();
        let result = present_device(&expected, 0).unwrap();
        assert_eq!(result.result, Err(Error::Vulkan(vk::Result::TIMEOUT)));
        assert!(!result.passed());
        assert_eq!(crate::gpu::FAULT.get(), None);
        assert!(crate::gpu::LEAKED.get());
        assert!(result.messages.is_empty(), "{result:?}");
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU, the Khronos validation layer and a desktop"]
    fn finalization_failure_cannot_pass() {
        crate::gpu::FAULT.set(Some(crate::gpu::Fault::Call(
            Call::Finish,
            vk::Result::ERROR_DEVICE_LOST,
        )));
        let expected = profiles(true).unwrap();
        let result = present_device(&expected, 0).unwrap();
        assert_eq!(
            result.result,
            Err(Error::Vulkan(vk::Result::ERROR_DEVICE_LOST))
        );
        assert!(!result.passed());
        assert_eq!(crate::gpu::FAULT.get(), None, "finalization was reached");
        assert!(result.messages.is_empty(), "{result:?}");
    }

    #[test]
    #[ignore = "needs a Vulkan 1.3 GPU, the Khronos validation layer and a desktop"]
    fn presentation_survives_resize_minimize_and_restore() {
        let run = check_presentation();
        assert_eq!(run.passed(), Some(true), "{run:#?}");
    }
}
