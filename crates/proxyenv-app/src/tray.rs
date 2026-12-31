//! Win32 Shell_NotifyIcon tray icon (Rust port of `src/ProxyEnv.App/TrayIcon.cs` using embedded icon resources).
//! Owner: Task T4 (native window/tray/single-instance). Public signatures are FROZEN.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc::Sender, Mutex, MutexGuard, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconGetRect,
    Shell_NotifyIconW, NOTIFYICONDATAW, NOTIFYICONDATAW_0, NOTIFYICONIDENTIFIER, NIF_ICON,
    NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
    NOTIFY_ICON_DATA_FLAGS, NOTIFYICON_VERSION_4, NINF_KEY, NIN_SELECT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, IsWindow, LoadIconW, LoadImageW,
    PostMessageW, RegisterWindowMessageW, SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenu,
    HMENU, HICON, IDI_APPLICATION, IMAGE_ICON, LR_SHARED, MF_GRAYED, MF_STRING,
    MENU_ITEM_FLAGS, SM_CXSMICON, SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WM_COMMAND, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP,
};

use crate::native::{
    window_dpi, NativeEvent, COMMAND_EXIT, COMMAND_OPEN, COMMAND_TOGGLE, ICON_RESOURCE_TRAY_OFF,
    ICON_RESOURCE_TRAY_ON,
};

/// Per-window icon ID combined with HWND (no NIF_GUID), matches C# `TrayIcon.IconUid`.
pub const ICON_UID: u32 = 1;
pub const CALLBACK_MESSAGE_NAME: &str = "ProxyEnv.TrayIcon.Callback";

const TRAY_SUBCLASS_ID: usize = 0x5058_4402;
const NIN_KEYSELECT_MSG: u32 = NIN_SELECT | NINF_KEY;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

struct TrayEntry {
    instance_id: u64,
    sender: Sender<NativeEvent>,
    enabled: bool,
    can_toggle: bool,
    icon_added: bool,
    notify_availability: bool,
    icon_on: isize,
    icon_off: isize,
    callback_msg: u32,
    taskbar_created_msg: u32,
}

impl TrayEntry {
    fn snapshot(&self) -> TraySnapshot {
        TraySnapshot {
            enabled: self.enabled,
            icon_added: self.icon_added,
            icon_on: self.icon_on,
            icon_off: self.icon_off,
            callback_msg: self.callback_msg,
        }
    }
}

#[derive(Clone, Copy)]
struct TraySnapshot {
    enabled: bool,
    icon_added: bool,
    icon_on: isize,
    icon_off: isize,
    callback_msg: u32,
}

// Keyed by HWND value (isize) and guarded by instance_id. Handles are stored as isize so the map is
// Send; neither Box raw pointers nor dwRefData are used. Entries are removed from the map BEFORE any
// Shell_NotifyIconW / RemoveWindowSubclass call so re-entrant callbacks never deadlock on this mutex.
static TRAY_INSTANCES: OnceLock<Mutex<HashMap<isize, TrayEntry>>> = OnceLock::new();

fn lock_trays() -> MutexGuard<'static, HashMap<isize, TrayEntry>> {
    TRAY_INSTANCES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub struct TrayIcon {
    pub(crate) hwnd: HWND,
    instance_id: u64,
}

impl TrayIcon {
    /// Creates tray icon on HWND (must be called on window's UI thread). Uses embedded resources
    /// `ICON_RESOURCE_TRAY_ON` (2) and `ICON_RESOURCE_TRAY_OFF` (3) loaded via `LoadImageW(GetModuleHandleW(NULL), MAKEINTRESOURCE(id), IMAGE_ICON, cx, cy, LR_SHARED)`
    /// (with system fallback if resource missing). Installs its own `SetWindowSubclass` (distinct uSubclassID).
    ///
    /// Behavior (1:1 `TrayIcon.cs`):
    /// - NIM_ADD (fallback NIM_MODIFY) with NIF_MESSAGE|NIF_ICON|NIF_TIP|NIF_SHOWTIP, then NIM_SETVERSION (NOTIFYICON_VERSION_4)
    /// - Tooltip: `enabled` => "ProxyEnv · 代理已启用" else "ProxyEnv · 代理已停用"; icon `enabled` => TrayOn else TrayOff
    /// - Menu on right click (`WM_RBUTTONUP` / `WM_CONTEXTMENU` / NIN_SELECT? no: NIN_KEYSELECT/context): native `CreatePopupMenu` (`#32768` class):
    ///     1) 1001 `MF_STRING` "打开设置"
    ///     2) 1002 `MF_STRING | (can_toggle ? 0 : MF_GRAYED)` `if enabled { "停用代理" } else { "启用代理" }`
    ///     3) 1003 `MF_STRING` "退出"
    ///     `SetMenuDefaultItem(menu, COMMAND_OPEN, 0)`; `SetForegroundWindow(hwnd)`; `TrackPopupMenu(... TPM_RETURNCMD ...)`;
    ///     `PostMessageW(hwnd, WM_NULL, ...)`; `DestroyMenu(menu)`; if command==0 `NIM_SETFOCUS` else execute command AFTER menu destroyed.
    /// - Left click (`WM_LBUTTONUP` / `NIN_SELECT` / `NIN_KEYSELECT` per C# callback message handling) -> send `NativeEvent::TrayLeftClick`
    /// - `ExecuteCommand`: 1001 -> `NativeEvent::TrayCommand(1001)`; 1002 -> ONLY if `can_toggle` send `NativeEvent::TrayCommand(1002)` (else ignore); 1003 -> `NativeEvent::TrayCommand(1003)`
    /// - `WM_COMMAND` wParam low word 1001/1002/1003 handled identically and returns `LRESULT(0)` (external PostMessage works).
    /// - `taskbarCreatedMessage` (`RegisterWindowMessageW("TaskbarCreated")`): re-`TryAddIcon`, notify availability change.
    /// - `is_available()` reflects `iconAdded` (`Shell_NotifyIconW` NIM_ADD/MODIFY success); on change send `NativeEvent::TrayAvailabilityChanged(new)`.
    /// - `Drop` (and `WM_NCDESTROY`): NIM_DELETE (only if `iconAdded`), `RemoveWindowSubclass`, `DestroyIcon` only owned handles, free state safely (no double-free if WM_NCDESTROY already ran).
    ///
    /// At most one live `TrayIcon` per HWND in this process: a second `new` on the same HWND returns `Err`
    /// (non-panicking, existing instance untouched).
    pub fn new(hwnd: HWND, sender: Sender<NativeEvent>) -> Result<Self, String> {
        unsafe {
            if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() {
                return Err("A valid window HWND is required.".to_string());
            }
        }
        let key = hwnd.0 as isize;
        if lock_trays().contains_key(&key) {
            return Err("同一窗口已存在 TrayIcon 实例（每个 HWND 仅允许一个托盘图标）。".to_string());
        }

        let callback_name = wide_null(CALLBACK_MESSAGE_NAME);
        let taskbar_name = wide_null("TaskbarCreated");
        let (callback_msg, taskbar_created_msg) = unsafe {
            (
                RegisterWindowMessageW(PCWSTR(callback_name.as_ptr())),
                RegisterWindowMessageW(PCWSTR(taskbar_name.as_ptr())),
            )
        };
        if callback_msg == 0 || taskbar_created_msg == 0 {
            return Err("RegisterWindowMessageW 失败，无法创建托盘回调消息。".to_string());
        }

        let dpi = unsafe {
            let d = GetDpiForWindow(hwnd);
            if d == 0 { window_dpi(hwnd) } else { d }
        };
        let (cx, cy) = crate::native::system_metrics_for_dpi(SM_CXSMICON, SM_CYSMICON, dpi);
        let icon_on = load_tray_icon(ICON_RESOURCE_TRAY_ON, cx, cy);
        let icon_off = load_tray_icon(ICON_RESOURCE_TRAY_OFF, cx, cy);
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);

        {
            let mut map = lock_trays();
            if map.contains_key(&key) {
                return Err("同一窗口已存在 TrayIcon 实例（每个 HWND 仅允许一个托盘图标）。".to_string());
            }
            map.insert(
                key,
                TrayEntry {
                    instance_id,
                    sender,
                    enabled: true,
                    can_toggle: true,
                    icon_added: false,
                    notify_availability: false,
                    icon_on,
                    icon_off,
                    callback_msg,
                    taskbar_created_msg,
                },
            );
        }

        let attached = unsafe {
            SetWindowSubclass(hwnd, Some(tray_subclass_proc), TRAY_SUBCLASS_ID, 0).as_bool()
        };
        if !attached {
            lock_trays().remove(&key);
            return Err("Failed to subclass window for tray icon.".to_string());
        }

        // Like C#: notifyAvailability stays false during the initial TryAddIcon, then turns on.
        try_add_icon(hwnd);
        if let Some(entry) = lock_trays().get_mut(&key).filter(|e| e.instance_id == instance_id) {
            entry.notify_availability = true;
        }

        Ok(Self { hwnd, instance_id })
    }

    pub fn set_state(&mut self, enabled: bool, can_toggle: bool) {
        let key = self.hwnd.0 as isize;
        let snap = {
            let mut map = lock_trays();
            match map.get_mut(&key).filter(|e| e.instance_id == self.instance_id) {
                Some(e) => {
                    e.enabled = enabled;
                    e.can_toggle = can_toggle;
                    e.snapshot()
                }
                None => return,
            }
        };

        if !snap.icon_added {
            // Matches C# SetState: retry TryAddIcon if icon was previously lost.
            try_add_icon(self.hwnd);
            return;
        }

        let data = create_notify_data(self.hwnd, &snap, NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() };
        if !ok {
            set_icon_added(self.hwnd, false);
        }
    }

    pub fn is_available(&self) -> bool {
        lock_trays()
            .get(&(self.hwnd.0 as isize))
            .map(|e| e.instance_id == self.instance_id && e.icon_added)
            .unwrap_or(false)
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        cleanup_tray(self.hwnd, Some(self.instance_id));
    }
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn load_tray_icon(resource_id: u16, cx: i32, cy: i32) -> isize {
    unsafe {
        if let Ok(hmod) = GetModuleHandleW(None) {
            let hinst = HINSTANCE(hmod.0);
            if let Ok(h) = LoadImageW(
                Some(hinst),
                PCWSTR(resource_id as usize as *const u16),
                IMAGE_ICON,
                cx,
                cy,
                LR_SHARED,
            ) {
                if !h.0.is_null() {
                    return h.0 as isize;
                }
            }
        }
        // Both LR_SHARED and LoadIconW(IDI_APPLICATION) return shared icons: never DestroyIcon them.
        LoadIconW(None, IDI_APPLICATION).map(|h| h.0 as isize).unwrap_or(0)
    }
}

fn create_notify_data(hwnd: HWND, snap: &TraySnapshot, flags: NOTIFY_ICON_DATA_FLAGS) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_UID,
        uFlags: flags,
        uCallbackMessage: snap.callback_msg,
        hIcon: HICON((if snap.enabled { snap.icon_on } else { snap.icon_off }) as *mut c_void),
        Anonymous: NOTIFYICONDATAW_0 { uVersion: NOTIFYICON_VERSION_4 },
        ..Default::default()
    };
    let tip = if snap.enabled { "ProxyEnv · 代理已启用" } else { "ProxyEnv · 代理已停用" };
    for (idx, unit) in tip.encode_utf16().take(127).enumerate() {
        data.szTip[idx] = unit;
    }
    data
}

fn try_add_icon(hwnd: HWND) {
    let key = hwnd.0 as isize;
    let (snap, was_available) = {
        let map = lock_trays();
        match map.get(&key) {
            Some(e) => (e.snapshot(), e.icon_added),
            None => return,
        }
    };

    // Identify strictly by this HWND + IconUid (never NIF_GUID); NIM_MODIFY fallback handles stale shell entry.
    let data = create_notify_data(hwnd, &snap, NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP);
    let added = unsafe {
        Shell_NotifyIconW(NIM_ADD, &data).as_bool() || Shell_NotifyIconW(NIM_MODIFY, &data).as_bool()
    };
    if added {
        let version_data = create_notify_data(hwnd, &snap, NOTIFY_ICON_DATA_FLAGS(0));
        unsafe {
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &version_data);
        }
    }

    let notify = {
        let mut map = lock_trays();
        match map.get_mut(&key) {
            Some(e) => {
                e.icon_added = added;
                if was_available != added && e.notify_availability {
                    Some((e.sender.clone(), added))
                } else {
                    None
                }
            }
            None => None,
        }
    };
    if let Some((sender, value)) = notify {
        let _ = sender.send(NativeEvent::TrayAvailabilityChanged(value));
    }
}

fn set_icon_added(hwnd: HWND, value: bool) {
    let notify = {
        let mut map = lock_trays();
        match map.get_mut(&(hwnd.0 as isize)) {
            Some(e) if e.icon_added != value => {
                e.icon_added = value;
                if e.notify_availability { Some((e.sender.clone(), value)) } else { None }
            }
            _ => None,
        }
    };
    if let Some((sender, v)) = notify {
        let _ = sender.send(NativeEvent::TrayAvailabilityChanged(v));
    }
}

/// Removes map entry atomically first, then performs NIM_DELETE and RemoveWindowSubclass outside the lock.
/// Idempotent: `only_instance = None` for WM_NCDESTROY, `Some(id)` for Drop.
fn cleanup_tray(hwnd: HWND, only_instance: Option<u64>) {
    if hwnd.0.is_null() {
        return;
    }
    let key = hwnd.0 as isize;
    let removed = {
        let mut map = lock_trays();
        let matched = match (map.get(&key), only_instance) {
            (Some(e), Some(id)) => e.instance_id == id,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if matched { map.remove(&key) } else { None }
    };
    let Some(entry) = removed else { return };

    let snap = entry.snapshot();
    unsafe {
        if snap.icon_added {
            let data = create_notify_data(hwnd, &snap, NOTIFY_ICON_DATA_FLAGS(0));
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = RemoveWindowSubclass(hwnd, Some(tray_subclass_proc), TRAY_SUBCLASS_ID);
        }
    }
}

fn execute_command(hwnd: HWND, command: u16) {
    let pending = {
        let map = lock_trays();
        match map.get(&(hwnd.0 as isize)) {
            Some(e) => {
                let event = match command {
                    COMMAND_OPEN | COMMAND_EXIT => Some(NativeEvent::TrayCommand(command)),
                    COMMAND_TOGGLE if e.can_toggle => Some(NativeEvent::TrayCommand(command)),
                    _ => None,
                };
                event.map(|ev| (e.sender.clone(), ev))
            }
            None => None,
        }
    };
    if let Some((sender, event)) = pending {
        let _ = sender.send(event);
    }
}

fn build_context_menu(enabled: bool, can_toggle: bool) -> Option<HMENU> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        if menu.0.is_null() {
            return None;
        }
        let open_text = wide_null("打开设置");
        let toggle_text = wide_null(if enabled { "停用代理" } else { "启用代理" });
        let exit_text = wide_null("退出");
        let toggle_flags: MENU_ITEM_FLAGS = if can_toggle { MF_STRING } else { MF_STRING | MF_GRAYED };

        let ok = AppendMenuW(menu, MF_STRING, COMMAND_OPEN as usize, PCWSTR(open_text.as_ptr())).is_ok()
            && AppendMenuW(
                menu,
                toggle_flags,
                COMMAND_TOGGLE as usize,
                PCWSTR(toggle_text.as_ptr()),
            )
            .is_ok()
            && AppendMenuW(menu, MF_STRING, COMMAND_EXIT as usize, PCWSTR(exit_text.as_ptr())).is_ok()
            && SetMenuDefaultItem(menu, COMMAND_OPEN as u32, 0).is_ok();
        if !ok {
            let _ = DestroyMenu(menu);
            return None;
        }
        Some(menu)
    }
}

unsafe fn get_menu_position(hwnd: HWND, from_keyboard: bool, wparam: WPARAM) -> POINT {
    if from_keyboard {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: ICON_UID,
            guidItem: Default::default(),
        };
        if let Ok(rect) = Shell_NotifyIconGetRect(&id) {
            return POINT { x: rect.left, y: rect.bottom };
        }

        // Version-4 wParam carries signed X (low word) and Y (high word) anchor coords.
        let wp = wparam.0;
        let x = (wp & 0xFFFF) as u16 as i16 as i32;
        let y = ((wp >> 16) & 0xFFFF) as u16 as i16 as i32;
        if wp != 0 && (x != -1 || y != -1) {
            return POINT { x, y };
        }
    }

    let mut pt = POINT { x: 0, y: 0 };
    if GetCursorPos(&mut pt).is_ok() {
        pt
    } else {
        POINT { x: 0, y: 0 }
    }
}

unsafe fn show_context_menu(hwnd: HWND, from_keyboard: bool, wparam: WPARAM) {
    let state = {
        let map = lock_trays();
        map.get(&(hwnd.0 as isize)).map(|e| (e.enabled, e.can_toggle))
    };
    let Some((enabled, can_toggle)) = state else { return };
    let Some(menu) = build_context_menu(enabled, can_toggle) else { return };

    let pt = get_menu_position(hwnd, from_keyboard, wparam);
    let _ = SetForegroundWindow(hwnd);
    let command = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        Some(0),
        hwnd,
        None,
    )
    .0 as u32;
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);

    if command == 0 {
        return_focus_to_notification_area(hwnd);
    } else {
        execute_command(hwnd, command as u16);
    }
}

fn return_focus_to_notification_area(hwnd: HWND) {
    let snap = lock_trays()
        .get(&(hwnd.0 as isize))
        .filter(|e| e.icon_added)
        .map(|e| e.snapshot());
    if let Some(snap) = snap {
        let data = create_notify_data(hwnd, &snap, NOTIFY_ICON_DATA_FLAGS(0));
        unsafe {
            let _ = Shell_NotifyIconW(NIM_SETFOCUS, &data);
        }
    }
}

unsafe extern "system" fn tray_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id_subclass: usize,
    _ref_data: usize,
) -> LRESULT {
    let key = hwnd.0 as isize;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let messages = lock_trays()
            .get(&key)
            .map(|e| (e.taskbar_created_msg, e.callback_msg, e.sender.clone()));
        let Some((taskbar_created_msg, callback_msg, sender)) = messages else {
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        };

        if msg == taskbar_created_msg {
            try_add_icon(hwnd);
            return LRESULT(0);
        }

        if msg == WM_NCDESTROY {
            cleanup_tray(hwnd, None);
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }

        if msg == WM_COMMAND {
            let command = (wparam.0 & 0xFFFF) as u16;
            if command == COMMAND_OPEN || command == COMMAND_TOGGLE || command == COMMAND_EXIT {
                execute_command(hwnd, command);
                return LRESULT(0);
            }
        } else if msg == callback_msg {
            let notify = (lparam.0 & 0xFFFF) as u32;
            if notify == WM_LBUTTONUP || notify == NIN_SELECT || notify == NIN_KEYSELECT_MSG {
                let _ = sender.send(NativeEvent::TrayLeftClick);
                return LRESULT(0);
            }
            if notify == WM_RBUTTONUP {
                show_context_menu(hwnd, false, wparam);
                return LRESULT(0);
            }
            if notify == WM_CONTEXTMENU {
                show_context_menu(hwnd, true, wparam);
                return LRESULT(0);
            }
        }

        DefSubclassProc(hwnd, msg, wparam, lparam)
    }));
    result.unwrap_or_else(|_| unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::NIF_GUID;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuDefaultItem, GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW,
        GET_MENU_DEFAULT_ITEM_FLAGS, MF_BYPOSITION,
    };

    fn menu_text(menu: HMENU, pos: u32) -> String {
        let mut buf = [0u16; 128];
        let len = unsafe { GetMenuStringW(menu, pos, Some(&mut buf), MF_BYPOSITION) };
        assert!(len >= 0);
        String::from_utf16_lossy(&buf[..len as usize])
    }

    #[test]
    fn menu_items_match_v2_contract_without_popping_menu() {
        for (enabled, can_toggle, expected_toggle, expected_grayed) in [
            (true, true, "停用代理", false),
            (true, false, "停用代理", true),
            (false, true, "启用代理", false),
            (false, false, "启用代理", true),
        ] {
            let menu = build_context_menu(enabled, can_toggle).expect("CreatePopupMenu");
            unsafe {
                assert_eq!(GetMenuItemCount(Some(menu)), 3);
                assert_eq!(GetMenuItemID(menu, 0), COMMAND_OPEN as u32);
                assert_eq!(GetMenuItemID(menu, 1), COMMAND_TOGGLE as u32);
                assert_eq!(GetMenuItemID(menu, 2), COMMAND_EXIT as u32);
                assert_eq!(menu_text(menu, 0), "打开设置");
                assert_eq!(menu_text(menu, 1), expected_toggle);
                assert_eq!(menu_text(menu, 2), "退出");

                let toggle_state = GetMenuState(menu, COMMAND_TOGGLE as u32, MENU_ITEM_FLAGS(0));
                assert_eq!((toggle_state & 0x3) != 0, expected_grayed, "toggle grayed state");
                assert_eq!(
                    GetMenuState(menu, COMMAND_OPEN as u32, MENU_ITEM_FLAGS(0)) & 0x3,
                    0
                );
                assert_eq!(
                    GetMenuState(menu, COMMAND_EXIT as u32, MENU_ITEM_FLAGS(0)) & 0x3,
                    0
                );
                assert_eq!(
                    GetMenuDefaultItem(menu, 0, GET_MENU_DEFAULT_ITEM_FLAGS(0)),
                    COMMAND_OPEN as u32
                );
                let _ = DestroyMenu(menu);
            }
        }
    }

    #[test]
    fn notify_data_layout_matches_v2_contract() {
        for (enabled, tip) in [
            (true, "ProxyEnv · 代理已启用"),
            (false, "ProxyEnv · 代理已停用"),
        ] {
            let snap = TraySnapshot {
                enabled,
                icon_added: true,
                icon_on: 0x1111,
                icon_off: 0x2222,
                callback_msg: 0xC123,
            };
            let flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            let data = create_notify_data(HWND(std::ptr::null_mut()), &snap, flags);
            assert_eq!(data.uID, 1);
            assert!(data.uFlags.contains(NIF_SHOWTIP));
            assert!(!data.uFlags.contains(NIF_GUID));
            assert_eq!(unsafe { data.Anonymous.uVersion }, 4);
            assert_eq!(data.uCallbackMessage, 0xC123);
            assert_eq!(data.guidItem, Default::default());
            assert_eq!(data.hIcon.0 as isize, if enabled { 0x1111 } else { 0x2222 });
            let end = data.szTip.iter().position(|&c| c == 0).unwrap_or(data.szTip.len());
            assert_eq!(String::from_utf16_lossy(&data.szTip[..end]), tip);
            assert!(end + 1 < 128, "tooltip fits with NUL terminator inside 128 code units");
        }
    }
}
