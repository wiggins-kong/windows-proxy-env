//! Headless Win32 tests for `tray.rs` (plus subclass chaining with `native.rs`).
//! Uses hidden off-screen windows, never opens a real TrackPopupMenu, never uses UIA.
//! Icons added by `TrayIcon::new` are always removed via NIM_DELETE on Drop/WM_NCDESTROY and verified gone.

use std::sync::mpsc::{channel, Sender};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use proxyenv_app::native::{
    attach_window_hooks, is_window_visible, set_close_to_tray, NativeEvent, COMMAND_EXIT,
    COMMAND_OPEN, COMMAND_TOGGLE,
};
use proxyenv_app::tray::{TrayIcon, CALLBACK_MESSAGE_NAME, ICON_UID};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, IsWindow, PeekMessageW,
    PostMessageW, RegisterClassW, RegisterWindowMessageW, SendMessageW, ShowWindow, TranslateMessage, MSG, PM_REMOVE,
    SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WNDCLASSW, WS_OVERLAPPED,
    WM_LBUTTONUP, WM_RBUTTONUP,
};

unsafe extern "system" fn test_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_class() -> PCWSTR {
    static INIT: Once = Once::new();
    static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();
    let name = CLASS_NAME.get_or_init(|| {
        "ProxyEnv.T4.TrayTestWnd"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    });
    INIT.call_once(|| unsafe {
        let hinst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_wndproc),
            hInstance: hinst,
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };
        let atom = RegisterClassW(&wc);
        assert!(atom != 0, "RegisterClassW failed");
    });
    PCWSTR(name.as_ptr())
}

fn create_offscreen_window() -> HWND {
    let class = ensure_class();
    let hinst = HINSTANCE(unsafe { GetModuleHandleW(None).unwrap().0 });
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("t"),
            WS_OVERLAPPED,
            -32000,
            -32000,
            1,
            1,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("CreateWindowExW offscreen")
    }
}

struct WindowGuard(HWND);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.0)).as_bool() {
                let _ = DestroyWindow(self.0);
            }
        }
        pump_for(10);
    }
}

fn pump_for(ms: u64) {
    let start = Instant::now();
    unsafe {
        loop {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if start.elapsed() >= Duration::from_millis(ms) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn is_alive(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

fn shell_has_icon(hwnd: HWND) -> bool {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: ICON_UID,
        guidItem: Default::default(),
    };
    unsafe { Shell_NotifyIconGetRect(&id).is_ok() }
}

fn callback_message() -> u32 {
    assert_eq!(CALLBACK_MESSAGE_NAME, "ProxyEnv.TrayIcon.Callback");
    let wide: Vec<u16> = CALLBACK_MESSAGE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let id = unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) };
    assert_ne!(id, 0, "callback RegisterWindowMessageW must succeed");
    id
}

fn post_command(hwnd: HWND, cmd: u16) {
    unsafe {
        PostMessageW(
            Some(hwnd),
            WM_COMMAND,
            WPARAM(cmd as usize),
            LPARAM(0),
        )
        .unwrap();
    }
    pump_for(40);
}

#[test]
fn tray_routes_commands_and_gates_toggle() {
    let hwnd = create_offscreen_window();
    let _guard = WindowGuard(hwnd);
    let (tx, rx): (Sender<NativeEvent>, _) = channel();
    assert!(!shell_has_icon(hwnd), "no tray icon before new");

    let mut tray = TrayIcon::new(hwnd, tx).expect("TrayIcon::new");
    assert!(tray.is_available(), "tray registered and available");
    assert!(shell_has_icon(hwnd), "shell has icon at (HWND, uID=1, GUID_NULL)");

    // Synchronous WM_COMMAND with can_toggle=false: 1002 ignored, others dispatched, all return 0.
    tray.set_state(true, false);
    let r_open = unsafe {
        SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(COMMAND_OPEN as usize)), Some(LPARAM(0)))
    };
    assert_eq!(r_open.0, 0);
    assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_OPEN)));

    let r_tog = unsafe {
        SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(COMMAND_TOGGLE as usize)), Some(LPARAM(0)))
    };
    assert_eq!(r_tog.0, 0);
    pump_for(50);
    assert!(rx.try_recv().is_err(), "1002 must be ignored when can_toggle=false");

    // Script-style PostMessage(WM_COMMAND) works identically.
    post_command(hwnd, COMMAND_TOGGLE);
    assert!(rx.try_recv().is_err(), "posted 1002 still gated by can_toggle");

    tray.set_state(false, true);
    post_command(hwnd, COMMAND_TOGGLE);
    assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_TOGGLE)));

    let r_exit = unsafe {
        SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(COMMAND_EXIT as usize)), Some(LPARAM(0)))
    };
    assert_eq!(r_exit.0, 0);
    assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_EXIT)));

    // HIWORD of wParam (notification code) ignored: low word 1001 used, like C# `wParam & 0xFFFF`.
    unsafe {
        SendMessageW(
            hwnd,
            WM_COMMAND,
            Some(WPARAM((5usize << 16) | COMMAND_OPEN as usize)),
            Some(LPARAM(0)),
        );
    }
    assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_OPEN)));

    // Unrelated WM_COMMAND (e.g. menu item from another control) is not consumed by tray handler.
    unsafe { SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(4321)), Some(LPARAM(0))) };
    pump_for(30);
    assert!(rx.try_recv().is_err(), "unrelated WM_COMMAND ignored by tray");

    drop(tray);
    assert!(!shell_has_icon(hwnd), "drop removes icon from shell");
}

#[test]
fn tray_callback_left_click_variants_and_taskbar_created() {
    let hwnd = create_offscreen_window();
    let _guard = WindowGuard(hwnd);
    let (tx, rx) = channel();
    let mut tray = TrayIcon::new(hwnd, tx).expect("TrayIcon::new");
    assert!(tray.is_available());
    let cb = callback_message();

    // Match TrayIcon.Check.cs & Verify-UiTray.ps1 callback formats.
    for lp in [
        WM_LBUTTONUP as isize,                    // 0x0202 WM_LBUTTONUP
        (ICON_UID as isize) << 16 | 0x0400,       // NIN_SELECT with HIWORD uid
        0x0401,                                   // NIN_KEYSELECT
    ] {
        let r = unsafe {
            SendMessageW(hwnd, cb, Some(WPARAM(0)), Some(LPARAM(lp)))
        };
        assert_eq!(r.0, 0);
    }
    for _ in 0..3 {
        assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayLeftClick));
    }

    // Healthy SetState + TaskbarCreated must not flicker TrayAvailabilityChanged.
    tray.set_state(false, false);
    assert!(tray.is_available());
    tray.set_state(true, true);
    assert!(tray.is_available());

    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    assert_ne!(taskbar_created, 0);
    unsafe {
        PostMessageW(Some(hwnd), taskbar_created, WPARAM(0), LPARAM(0)).unwrap();
    }
    pump_for(150);
    assert!(tray.is_available(), "IsAvailable after TaskbarCreated");
    assert!(shell_has_icon(hwnd), "icon re-registered after TaskbarCreated");
    assert!(rx.try_recv().is_err(), "no TrayAvailabilityChanged flicker on healthy TaskbarCreated");

    // Simulate shell loss via NIM_DELETE from shell: next TaskbarCreated re-adds cleanly.
    drop(tray);
    assert!(!shell_has_icon(hwnd), "Drop NIM_DELETE leaves zero tray icon residue");
}

#[test]
fn tray_drop_before_destroy_window_and_no_callbacks_after_drop() {
    let hwnd = create_offscreen_window();
    let mut guard = WindowGuard(hwnd);
    let (tx, rx) = channel();

    let tray = TrayIcon::new(hwnd, tx).expect("TrayIcon::new");
    assert!(tray.is_available());
    assert!(shell_has_icon(hwnd));

    drop(tray);
    assert!(is_alive(hwnd), "window still alive after tray drop");
    assert!(!shell_has_icon(hwnd), "icon removed on drop");

    post_command(hwnd, COMMAND_OPEN);
    unsafe {
        SendMessageW(hwnd, callback_message(), Some(WPARAM(0)), Some(LPARAM(WM_LBUTTONUP as isize)));
        SendMessageW(hwnd, callback_message(), Some(WPARAM(0)), Some(LPARAM(WM_RBUTTONUP as isize)));
    }
    pump_for(50);
    assert!(rx.try_recv().is_err(), "no callbacks after Drop (right click must NOT open menu either)");

    unsafe { DestroyWindow(hwnd).unwrap(); };
    assert!(!is_alive(hwnd));
    guard.0 = HWND(std::ptr::null_mut());
}

#[test]
fn tray_destroy_window_before_drop_cleans_via_wm_ncdestroy() {
    let hwnd = create_offscreen_window();
    let mut guard = WindowGuard(hwnd);
    let (tx, _rx) = channel();

    let tray = TrayIcon::new(hwnd, tx).expect("TrayIcon::new");
    assert!(tray.is_available());
    assert!(shell_has_icon(hwnd));

    // Destroy HWND first WITHOUT dropping TrayIcon: WM_NCDESTROY must dispose icon and subclass.
    unsafe { DestroyWindow(hwnd).unwrap(); };
    assert!(!is_alive(hwnd));
    guard.0 = HWND(std::ptr::null_mut());
    assert!(!tray.is_available(), "WM_NCDESTROY auto-dispose sets is_available=false");
    assert!(!shell_has_icon(hwnd), "WM_NCDESTROY removed tray icon before Drop");

    // Subsequent Drop must be an idempotent no-op (no double NIM_DELETE / double free / crash).
    drop(tray);
}

#[test]
fn tray_duplicate_on_same_hwnd_or_invalid_hwnd_returns_err() {
    let hwnd = create_offscreen_window();
    let _guard = WindowGuard(hwnd);
    let (tx1, rx1) = channel();
    let (tx2, _rx2) = channel();

    assert!(TrayIcon::new(HWND(std::ptr::null_mut()), tx1.clone()).is_err());
    let tray1 = TrayIcon::new(hwnd, tx1).expect("first tray");
    let second = TrayIcon::new(hwnd, tx2);
    assert!(second.is_err(), "second TrayIcon on same HWND returns Err instead of panicking");
    drop(second);

    assert!(tray1.is_available(), "first tray untouched by rejected second new");
    post_command(hwnd, COMMAND_OPEN);
    assert_eq!(rx1.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_OPEN)));

    drop(tray1);
    assert!(!shell_has_icon(hwnd));
}

#[test]
fn two_coexisting_trays_on_distinct_hwnds_do_not_interfere() {
    let hwnd_a = create_offscreen_window();
    let mut guard_a = WindowGuard(hwnd_a);
    let hwnd_b = create_offscreen_window();
    let mut guard_b = WindowGuard(hwnd_b);
    let (tx_a, rx_a) = channel();
    let (tx_b, rx_b) = channel();

    let tray_a = TrayIcon::new(hwnd_a, tx_a).expect("tray A");
    let mut tray_b = TrayIcon::new(hwnd_b, tx_b).expect("tray B");
    assert!(tray_a.is_available() && tray_b.is_available());
    assert!(shell_has_icon(hwnd_a) && shell_has_icon(hwnd_b));

    // Left click on A only fires A; 1002 on B with can_toggle=false neither toggles A nor B.
    tray_b.set_state(false, false);
    unsafe {
        SendMessageW(hwnd_a, callback_message(), Some(WPARAM(0)), Some(LPARAM(WM_LBUTTONUP as isize)));
    }
    assert_eq!(rx_a.try_recv(), Ok(NativeEvent::TrayLeftClick));
    assert!(rx_b.try_recv().is_err());
    post_command(hwnd_b, COMMAND_TOGGLE);
    assert!(rx_a.try_recv().is_err() && rx_b.try_recv().is_err());

    // When B allows toggle, B's 1002 fires only B and never A.
    tray_b.set_state(false, true);
    post_command(hwnd_b, COMMAND_TOGGLE);
    assert_eq!(rx_b.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_TOGGLE)));
    assert!(rx_a.try_recv().is_err());

    // Destroy B's window without dropping tray_b: only B is cleaned up (WM_NCDESTROY).
    unsafe { DestroyWindow(hwnd_b).unwrap(); };
    guard_b.0 = HWND(std::ptr::null_mut());
    assert!(!tray_b.is_available());
    assert!(!shell_has_icon(hwnd_b));
    assert!(tray_a.is_available() && shell_has_icon(hwnd_a));
    post_command(hwnd_a, COMMAND_OPEN);
    assert_eq!(rx_a.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_OPEN)));

    drop(tray_b);
    drop(tray_a);
    assert!(!shell_has_icon(hwnd_a) && !shell_has_icon(hwnd_b));

    unsafe { DestroyWindow(hwnd_a).unwrap(); };
    guard_a.0 = HWND(std::ptr::null_mut());
}

#[test]
fn tray_and_window_hooks_chain_on_same_hwnd() {
    let hwnd = create_offscreen_window();
    let guard = WindowGuard(hwnd);
    let (tx, rx) = channel();

    assert!(attach_window_hooks(hwnd, 380.0, 640.0, tx.clone()));
    let mut tray = TrayIcon::new(hwnd, tx.clone()).expect("tray on hooked hwnd");
    tray.set_state(true, false);

    // Tray subclass is outermost; 1001 handled by tray without reaching window wndproc.
    post_command(hwnd, COMMAND_OPEN);
    assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayCommand(COMMAND_OPEN)));

    // Left click via tray callback.
    unsafe {
        SendMessageW(hwnd, callback_message(), Some(WPARAM(0)), Some(LPARAM(WM_LBUTTONUP as isize)));
    }
    assert_eq!(rx.try_recv(), Ok(NativeEvent::TrayLeftClick));

    // WM_CLOSE passes through tray's DefSubclassProc into native hooks close-to-tray.
    unsafe { let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); };
    assert!(is_window_visible(hwnd));
    set_close_to_tray(hwnd, true);
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
    pump_for(120);
    assert!(is_alive(hwnd));
    assert!(!is_window_visible(hwnd), "window hidden to tray with tray icon present");
    assert_eq!(rx.try_recv(), Ok(NativeEvent::HiddenToTray));
    assert!(tray.is_available());

    set_close_to_tray(hwnd, false);
    drop(tray);
    assert!(!shell_has_icon(hwnd));
    unsafe { DestroyWindow(hwnd).unwrap(); };
    assert!(!is_alive(hwnd));
    drop(guard);
}
