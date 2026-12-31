//! Win32 window subclass hooks & native window helpers (HWND, WM_CLOSE, WM_GETMINMAXINFO, icons).
//! Owner: Task T4 (native window/tray/single-instance). Public signatures are FROZEN (`ui.rs` calls them).

use std::collections::HashMap;
use std::sync::{mpsc::Sender, Mutex, MutexGuard, OnceLock};

use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, LoadImageW, SendMessageW, SetForegroundWindow, ShowWindow,
    ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED, MINMAXINFO, SM_CXICON, SM_CXSMICON, SM_CYICON,
    SM_CYSMICON, SW_HIDE, SW_RESTORE, SW_SHOW, SYSTEM_METRICS_INDEX, WM_CLOSE, WM_GETMINMAXINFO,
    WM_NCDESTROY, WM_SETICON,
};

pub const COMMAND_OPEN: u16 = 1001;
pub const COMMAND_TOGGLE: u16 = 1002;
pub const COMMAND_EXIT: u16 = 1003;

/// Embedded icon resource IDs in `resources/proxyenv.rc` (never read from external files).
pub const ICON_RESOURCE_APP: u16 = 1;
pub const ICON_RESOURCE_TRAY_ON: u16 = 2;
pub const ICON_RESOURCE_TRAY_OFF: u16 = 3;

/// Subclass ID for window lifecycle hooks (distinct from tray.rs's subclass ID).
const SUBCLASS_ID_WINDOW_HOOKS: usize = 0x5058_4401;

struct WindowHookState {
    min_width_dip: f32,
    min_height_dip: f32,
    close_to_tray: bool,
    sender: Sender<NativeEvent>,
}

// State lives in one global table keyed by HWND value; dwRefData stays 0 so no Box/raw pointer
// ever outlives the map entry or gets freed twice. Locks are never held across DefSubclassProc or
// window-destruction calls.
static WINDOW_HOOKS: OnceLock<Mutex<HashMap<isize, WindowHookState>>> = OnceLock::new();

fn lock_hooks() -> MutexGuard<'static, HashMap<isize, WindowHookState>> {
    WINDOW_HOOKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeEvent {
    /// Tray menu selection or WM_COMMAND 1001/1002/1003 (tray.rs already gates canToggle for 1002).
    TrayCommand(u16),
    /// Left click on tray icon.
    TrayLeftClick,
    /// Shell_NotifyIcon availability changed (e.g. Explorer restart removed icon and re-add failed).
    TrayAvailabilityChanged(bool),
    /// `WM_CLOSE` was intercepted while close-to-tray enabled: window is ALREADY hidden via ShowWindow(SW_HIDE).
    HiddenToTray,
    /// Another process signaled the single-instance activation event (`--startup` never signals).
    ActivateExisting,
}

/// Installs `SetWindowSubclass` (runs BEFORE GPUI's wndproc because last-installed runs first) enforcing:
/// - `WM_GETMINMAXINFO` minimum track size: min_width_dip × min(min_height_dip, workAreaHeightDip) scaled by window DPI
///   (v2.0: min width 380 DIP, min height min(workArea.Height, ceil(640*scale)))
/// - `WM_CLOSE` when close-to-tray flag is true: `ShowWindow(SW_HIDE)` + `sender.send(HiddenToTray)` + return 0
///   (never passed to GPUI so GPUI cannot destroy HWND); when false: `DefSubclassProc` so app exits normally.
/// - DPI change updates min sizes.
/// Cleans state on `WM_NCDESTROY`. Returns false if attach failed.
pub fn attach_window_hooks(hwnd: HWND, min_width_dip: f32, min_height_dip: f32, sender: Sender<NativeEvent>) -> bool {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
    }
    let key = hwnd.0 as isize;
    let already_attached = {
        let mut map = lock_hooks();
        match map.get_mut(&key) {
            Some(state) => {
                state.min_width_dip = min_width_dip;
                state.min_height_dip = min_height_dip;
                state.sender = sender;
                true
            }
            None => {
                map.insert(
                    key,
                    WindowHookState { min_width_dip, min_height_dip, close_to_tray: false, sender },
                );
                false
            }
        }
    };
    // Same (proc, uIdSubclass) makes SetWindowSubclass idempotently update without duplicating the hook.
    let ok = unsafe {
        SetWindowSubclass(hwnd, Some(window_subclass_proc), SUBCLASS_ID_WINDOW_HOOKS, 0).as_bool()
    };
    if !ok && !already_attached {
        lock_hooks().remove(&key);
    }
    ok
}

/// Enable/disable close-to-tray interception for this HWND (must be false before ExitApp / real quit).
pub fn set_close_to_tray(hwnd: HWND, enabled: bool) {
    if hwnd.0.is_null() {
        return;
    }
    if let Some(state) = lock_hooks().get_mut(&(hwnd.0 as isize)) {
        state.close_to_tray = enabled;
    }
}

/// Load embedded icon `ICON_RESOURCE_APP` from current module via `LoadImageW(..., LR_SHARED)` and set
/// `WM_SETICON` for `ICON_BIG` and `ICON_SMALL` (titlebar / taskbar icon from single EXE).
pub fn set_window_icon_from_resources(hwnd: HWND) {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let Ok(hmod) = GetModuleHandleW(None) else { return };
        let hinst = HINSTANCE(hmod.0);
        let dpi = window_dpi(hwnd);
        let (sx, sy) = system_metrics_for_dpi(SM_CXSMICON, SM_CYSMICON, dpi);
        let (bx, by) = system_metrics_for_dpi(SM_CXICON, SM_CYICON, dpi);
        // LR_SHARED handles are owned by the system cache; never call DestroyIcon on them.
        if let Ok(h) = LoadImageW(
            Some(hinst),
            PCWSTR(ICON_RESOURCE_APP as usize as *const u16),
            IMAGE_ICON,
            sx,
            sy,
            LR_SHARED,
        ) {
            if !h.0.is_null() {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(h.0 as isize)),
                );
            }
        }
        if let Ok(h) = LoadImageW(
            Some(hinst),
            PCWSTR(ICON_RESOURCE_APP as usize as *const u16),
            IMAGE_ICON,
            bx,
            by,
            LR_SHARED,
        ) {
            if !h.0.is_null() {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(h.0 as isize)),
                );
            }
        }
    }
}

/// Show (restore if minimized) + bring to foreground + activate window reliably.
pub fn show_and_activate(hwnd: HWND) {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }

        let cur_tid = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        let fg_tid = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let target_tid = GetWindowThreadProcessId(hwnd, None);
        let attach_fg = fg_tid != 0 && fg_tid != cur_tid;
        let attach_target = target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid;

        if attach_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, true);
        }
        if attach_target {
            let _ = AttachThreadInput(cur_tid, target_tid, true);
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetActiveWindow(hwnd);
        if attach_target {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if attach_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }

        if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// `ShowWindow(hwnd, SW_HIDE)` (hidden to tray, NOT minimized to taskbar).
pub fn hide_window(hwnd: HWND) {
    unsafe {
        if !hwnd.0.is_null() && IsWindow(Some(hwnd)).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn is_window_visible(hwnd: HWND) -> bool {
    unsafe { !hwnd.0.is_null() && IsWindowVisible(hwnd).as_bool() }
}

pub fn window_dpi(hwnd: HWND) -> u32 {
    unsafe {
        if hwnd.0.is_null() {
            return 96;
        }
        let dpi = GetDpiForWindow(hwnd);
        if dpi == 0 { 96 } else { dpi }
    }
}

/// Extract Win32 HWND from a GPUI `Window` via `HasWindowHandle` (implemented by GPUI 0.3.0).
pub fn hwnd_from_window(window: &Window) -> Option<HWND> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut std::ffi::c_void)),
        _ => None,
    }
}

pub(crate) fn system_metrics_for_dpi(
    cx_index: SYSTEM_METRICS_INDEX,
    cy_index: SYSTEM_METRICS_INDEX,
    dpi: u32,
) -> (i32, i32) {
    unsafe {
        let mut cx = if dpi != 0 { GetSystemMetricsForDpi(cx_index, dpi) } else { 0 };
        let mut cy = if dpi != 0 { GetSystemMetricsForDpi(cy_index, dpi) } else { 0 };
        if cx <= 0 {
            cx = GetSystemMetrics(cx_index);
        }
        if cy <= 0 {
            cy = GetSystemMetrics(cy_index);
        }
        (cx, cy)
    }
}

fn work_area_height_px(hwnd: HWND) -> i32 {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            (info.rcWork.bottom - info.rcWork.top).max(0)
        } else {
            0
        }
    }
}

unsafe extern "system" fn window_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id_subclass: usize,
    _ref_data: usize,
) -> LRESULT {
    let key = hwnd.0 as isize;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        if msg == WM_NCDESTROY {
            lock_hooks().remove(&key);
            let _ = RemoveWindowSubclass(hwnd, Some(window_subclass_proc), SUBCLASS_ID_WINDOW_HOOKS);
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }

        if msg == WM_GETMINMAXINFO {
            let dims = lock_hooks().get(&key).map(|s| (s.min_width_dip, s.min_height_dip));
            if let Some((min_width_dip, min_height_dip)) = dims {
                // Fill system defaults first, then override ptMinTrackSize like C# SetMinimumSize.
                DefSubclassProc(hwnd, msg, wparam, lparam);
                if lparam.0 != 0 {
                    let scale = window_dpi(hwnd) as f64 / 96.0;
                    let min_x = (min_width_dip as f64 * scale) as i32;
                    let min_y_scaled = (min_height_dip as f64 * scale).ceil() as i32;
                    let work_h = work_area_height_px(hwnd);
                    let min_y = if work_h > 0 { min_y_scaled.min(work_h) } else { min_y_scaled };
                    let mmi = lparam.0 as *mut MINMAXINFO;
                    (*mmi).ptMinTrackSize.x = min_x;
                    (*mmi).ptMinTrackSize.y = min_y;
                }
                return LRESULT(0);
            }
        }

        if msg == WM_CLOSE {
            let close_to_tray = lock_hooks().get(&key).map(|s| (s.close_to_tray, s.sender.clone()));
            if let Some((true, sender)) = close_to_tray {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = sender.send(NativeEvent::HiddenToTray);
                return LRESULT(0);
            }
        }

        DefSubclassProc(hwnd, msg, wparam, lparam)
    }));
    result.unwrap_or_else(|_| unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) })
}
