//! Standalone capabilities. None change the size of a create-time config or callback table.

use super::*;
use std::ffi::CStr;
use std::ptr;

/// Win32 route callbacks borrow a HANDLE and receive NULL to revoke.
pub const RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE: u64 = 1 << 0;
/// The device-local memory budget probe is available.
pub const RVG_ABI_CAP_VRAM_BUDGET: u64 = 1 << 1;
/// The persistent suspend probe is available.
pub const RVG_ABI_CAP_PERSISTENT_SUSPEND_CAPS: u64 = 1 << 2;
/// The SDL window hooks and controls are available.
pub const RVG_ABI_CAP_NATIVE_WINDOW_HOOKS: u64 = 1 << 3;

/// Initialize struct_size to sizeof(RvgPersistentSuspendCaps).
#[repr(C)]
#[derive(Default)]
pub struct RvgPersistentSuspendCaps {
    /// Size of this structure in bytes.
    pub struct_size: u32,
    /// One when the runtime can restore the GPU memory of a suspended VM.
    pub persistent_suspend_supported: u8,
    /// Reserved, zero.
    pub _pad: [u8; 3],
    /// NULL if supported, otherwise a UTF-8 diagnostic borrowed until device release.
    pub persistent_suspend_reason: *const c_char,
}

/// Initialize struct_size to sizeof(RvgVramBudget). Both counts are zero if unsupported.
#[repr(C)]
#[derive(Default)]
pub struct RvgVramBudget {
    /// Size of this structure in bytes.
    pub struct_size: u32,
    /// One when VK_EXT_memory_budget is available.
    pub supported: u8,
    /// Reserved, zero.
    pub _pad: [u8; 3],
    /// Sum of device-local budgets, each limited to its heap size.
    pub device_local_budget_bytes: u64,
    /// Current process usage on these heaps, which may exceed budget.
    pub device_local_usage_bytes: u64,
}

/// All functions are optional. Calls can overlap across displays. They run on the SDL
/// thread, render thread or registering thread and must return promptly without reentering
/// the device. Keep ctx and functions live until replacement, removal or device release.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RvgNativeWindowHooks {
    /// Size of this structure in bytes.
    pub struct_size: u32,
    /// Passed to every callback.
    pub ctx: *mut c_void,
    /// The native window is ready. The handle is borrowed until unplug or close.
    pub window_created: Option<
        unsafe extern "C-unwind" fn(ctx: *mut c_void, display: u32, kind: u32, handle: *mut c_void),
    >,
    /// SDL confirmed a fullscreen transition.
    pub fullscreen_changed:
        Option<unsafe extern "C-unwind" fn(ctx: *mut c_void, display: u32, enabled: u8)>,
    /// First successful presentation per display since reset, in drawable pixels.
    pub first_frame: Option<
        unsafe extern "C-unwind" fn(ctx: *mut c_void, display: u32, width: u32, height: u32),
    >,
    /// The configured exit shortcut was consumed on this display.
    pub exit_hotkey: Option<unsafe extern "C-unwind" fn(ctx: *mut c_void, display: u32)>,
}

// SAFETY: repr(C), u32 first, a context pointer and nullable function pointers.
unsafe impl HostStruct for RvgNativeWindowHooks {}

const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<RvgGraphicsDeviceConfig>() == 96);
    assert!(size_of::<RvgGraphicsCallbacks>() == 80);
    assert!(offset_of!(RvgGraphicsCallbacks, route_doorbell) == 48);
    assert!(size_of::<RvgWindowConfig>() == 24);
    assert!(size_of::<crate::window::RvgWindowCallbacks>() == 56);
    assert!(size_of::<RvgPersistentSuspendCaps>() == 16);
    assert!(offset_of!(RvgPersistentSuspendCaps, persistent_suspend_reason) == 8);
    assert!(size_of::<RvgVramBudget>() == 24);
    assert!(offset_of!(RvgVramBudget, device_local_budget_bytes) == 8);
    assert!(offset_of!(RvgVramBudget, device_local_usage_bytes) == 16);
    assert!(size_of::<RvgNativeWindowHooks>() == 48);
    assert!(offset_of!(RvgNativeWindowHooks, ctx) == 8);
    assert!(offset_of!(RvgNativeWindowHooks, window_created) == 16);
    assert!(offset_of!(RvgNativeWindowHooks, fullscreen_changed) == 24);
    assert!(offset_of!(RvgNativeWindowHooks, first_frame) == 32);
    assert!(offset_of!(RvgNativeWindowHooks, exit_hotkey) == 40);
};

/// ABI features, independent of a particular GPU's support.
#[unsafe(no_mangle)]
pub extern "C" fn rvg_graphics_abi_caps() -> u64 {
    ffi::export(|| {
        let mut caps = RVG_ABI_CAP_VRAM_BUDGET | RVG_ABI_CAP_PERSISTENT_SUSPEND_CAPS;
        if cfg!(windows) {
            caps |= RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE;
        }
        if cfg!(any(windows, target_os = "linux")) {
            caps |= RVG_ABI_CAP_NATIVE_WINDOW_HOOKS;
        }
        caps
    })
}

/// Persistent GPU replay support. A positive probe does not replace snapshot_check.
///
/// # Safety
/// device is NULL or live. out is NULL or writable with its leading size initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rvg_graphics_device_persistent_suspend_caps(
    device: *const RvgGraphicsDevice,
    out: *mut RvgPersistentSuspendCaps,
) -> RvgStatus {
    ffi::export(|| {
        // SAFETY: the caller lends the handle for this call.
        let Some(d) = (unsafe { handle::get(device) }) else {
            return RVG_ERR_INVALID_ARGUMENT;
        };
        let struct_size = sized::size_u32::<RvgPersistentSuspendCaps>();
        // SAFETY: only the initialized prefix is read before the size check.
        if out.is_null() || unsafe { out.cast::<u32>().read() } != struct_size {
            return RVG_ERR_INVALID_ARGUMENT;
        }
        let caps = RvgPersistentSuspendCaps {
            struct_size,
            persistent_suspend_supported: u8::from(d.suspend_reason.is_none()),
            persistent_suspend_reason: d
                .suspend_reason
                .as_ref()
                .map_or(ptr::null(), |s| s.as_ptr()),
            _pad: [0; 3],
        };
        // SAFETY: exact-size output, and the device owns the optional string.
        unsafe { out.write(caps) };
        RVG_OK
    })
}

/// Current device-local Vulkan budget and process usage.
///
/// # Safety
/// device is NULL or live. out is NULL or writable with its leading size initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rvg_graphics_device_vram_budget(
    device: *const RvgGraphicsDevice,
    out: *mut RvgVramBudget,
) -> RvgStatus {
    ffi::export(|| {
        // SAFETY: the caller lends the handle for this call.
        let Some(d) = (unsafe { handle::get(device) }) else {
            return RVG_ERR_INVALID_ARGUMENT;
        };
        let struct_size = sized::size_u32::<RvgVramBudget>();
        // SAFETY: only the initialized prefix is read before the size check.
        if out.is_null() || unsafe { out.cast::<u32>().read() } != struct_size {
            return RVG_ERR_INVALID_ARGUMENT;
        }
        let mut budget = RvgVramBudget {
            struct_size,
            ..Default::default()
        };
        if let Some((limit, used)) = d.device.vram_budget() {
            budget.supported = 1;
            budget.device_local_budget_bytes = limit;
            budget.device_local_usage_bytes = used;
        }
        // SAFETY: the caller lends an exact-size writable output.
        unsafe { out.write(budget) };
        RVG_OK
    })
}

#[cfg(any(windows, target_os = "linux"))]
fn observer(table: RvgNativeWindowHooks) -> reims_vgpu::NativeHook {
    use reims_vgpu::NativeEvent::*;
    let ctx = Ctx::new(table.ctx);
    Arc::new(move |display, event| {
        // SAFETY: the host keeps the copied callbacks and context live through removal.
        ffi::host_call("native window hook", || unsafe {
            match event {
                Created(kind, handle) => {
                    if let Some(f) = table.window_created {
                        f(
                            ctx.get(),
                            display,
                            kind,
                            ptr::with_exposed_provenance_mut(handle),
                        );
                    }
                }
                Fullscreen(on) => {
                    if let Some(f) = table.fullscreen_changed {
                        f(ctx.get(), display, u8::from(on));
                    }
                }
                FirstFrame(w, h) => {
                    if let Some(f) = table.first_frame {
                        f(ctx.get(), display, w, h);
                    }
                }
                ExitHotkey => {
                    if let Some(f) = table.exit_hotkey {
                        f(ctx.get(), display);
                    }
                }
            }
        });
    })
}

/// Replace hooks, or remove with NULL. Serialize changes. Reports existing windows and
/// any first frame pending since reset during registration.
///
/// # Safety
/// device is NULL or live. hooks is NULL or a readable table with its size initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rvg_graphics_device_set_native_hooks(
    device: *mut RvgGraphicsDevice,
    hooks: *const RvgNativeWindowHooks,
) -> RvgStatus {
    ffi::export(|| {
        // SAFETY: the caller lends a handle and a sized table for this call.
        let (Some(d), Ok(table)) = (unsafe { (handle::get(device), sized::read(hooks)) }) else {
            return RVG_ERR_INVALID_ARGUMENT;
        };
        #[cfg(any(windows, target_os = "linux"))]
        {
            d.device.set_native_hooks(table.map(observer));
            RVG_OK
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (d, table);
            RVG_ERR_INVALID_ARGUMENT
        }
    })
}

/// Queue borderless desktop fullscreen on SDL's thread. Zero means queued, -1 invalid
/// argument and -2 unavailable. fullscreen_changed reports the actual transition.
///
/// # Safety
/// device is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rvg_graphics_device_set_fullscreen(
    device: *mut RvgGraphicsDevice,
    display: u32,
    fullscreen: u8,
) -> i32 {
    ffi::export(|| {
        // SAFETY: the caller lends the handle for this call.
        let Some(d) = (unsafe { handle::get(device) }) else {
            return -1;
        };
        if fullscreen > 1 {
            return -1;
        }
        #[cfg(any(windows, target_os = "linux"))]
        if d.device.set_fullscreen(display, fullscreen != 0) {
            return 0;
        }
        #[cfg(target_os = "macos")]
        let _ = (d, display);
        -2
    })
}

/// Configure the host exit chord on all displays. Zero on success, negative on refusal.
///
/// # Safety
/// device is NULL or live. chord_utf8 is NULL or a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rvg_graphics_device_set_exit_hotkey(
    device: *mut RvgGraphicsDevice,
    chord_utf8: *const c_char,
) -> i32 {
    ffi::export(|| {
        // SAFETY: the caller lends the handle for this call.
        let Some(d) = (unsafe { handle::get(device) }) else {
            return -1;
        };
        if chord_utf8.is_null() {
            return -1;
        }
        // SAFETY: non-null string borrowed for this call.
        let Ok(text) = unsafe { CStr::from_ptr(chord_utf8) }.to_str() else {
            return -1;
        };
        #[cfg(any(windows, target_os = "linux"))]
        if d.device.set_exit_hotkey(text) {
            return 0;
        }
        #[cfg(target_os = "macos")]
        let _ = (d, text);
        -2
    })
}

/// Borrow a native window until unplug or close. Kind 1 HWND, 2 Wayland surface,
/// 3 X11 window. NULL and kind 0 when unavailable.
///
/// # Safety
/// device is NULL or live. out_kind is NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rvg_graphics_device_window_handle(
    device: *const RvgGraphicsDevice,
    display: u32,
    out_kind: *mut u32,
) -> *mut c_void {
    ffi::export(|| {
        #[cfg(any(windows, target_os = "linux"))]
        // SAFETY: the caller lends the handle for this call.
        let window = unsafe { handle::get(device) }.and_then(|d| d.device.window_handle(display));
        #[cfg(target_os = "macos")]
        let window = {
            let _ = (device, display);
            None
        };
        let (kind, handle) = window.unwrap_or_default();
        // SAFETY: optional writable output.
        unsafe { handle::write_out(out_kind, kind) };
        ptr::with_exposed_provenance_mut(handle)
    })
}
