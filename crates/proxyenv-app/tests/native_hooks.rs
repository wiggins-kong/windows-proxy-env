//! Headless Win32 tests for `native.rs`. All test windows sit at (-32000, -32000) and are never
//! shown on the user's visible desktop; no foreground activation or UIA is used.

use std::sync::mpsc::{channel, Sender};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use proxyenv_app::native::{
    attach_window_hooks, hide_window, is_window_visible, set_close_to_tray,
    set_window_icon_from_resources, window_dpi, NativeEvent, ICON_RESOURCE_APP,
    ICON_RESOURCE_TRAY_OFF, ICON_RESOURCE_TRAY_ON,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, IsWindow, LoadImageW,
    PeekMessageW, PostMessageW, RegisterClassW, SendMessageW, ShowWindow, TranslateMessage, ICON_BIG,
    ICON_SMALL, IMAGE_ICON, LR_SHARED, MINMAXINFO, MSG, PM_REMOVE, SW_SHOWNOACTIVATE,
    WINDOW_EX_STYLE, WM_CLOSE, WM_GETICON, WM_GETMINMAXINFO, WNDCLASSW, WS_OVERLAPPED,
};

unsafe extern "system" fn test_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_class() -> PCWSTR {
    static INIT: Once = Once::new();
    static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();
    let name = CLASS_NAME.get_or_init(|| {
        "ProxyEnv.T4.HooksTestWnd"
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

fn is_alive(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)).as_bool() }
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

fn expected_min_track(hwnd: HWND, min_w_dip: f32, min_h_dip: f32) -> (i32, i32) {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let dpi = if dpi == 0 { 96 } else { dpi };
        let scale = dpi as f64 / 96.0;
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert!(GetMonitorInfoW(monitor, &mut info).as_bool());
        let work_h = info.rcWork.bottom - info.rcWork.top;
        (
            (min_w_dip as f64 * scale) as i32,
            ((min_h_dip as f64 * scale).ceil() as i32).min(work_h),
        )
    }
}

#[test]
fn close_to_tray_hides_and_real_close_destroys() {
    let hwnd = create_offscreen_window();
    let guard = WindowGuard(hwnd);
    let (tx, rx): (Sender<NativeEvent>, _) = channel();

    // Unattached / null HWND set_close_to_tray must be a safe no-op.
    set_close_to_tray(hwnd, true);
    set_close_to_tray(HWND(std::ptr::null_mut()), true);
    assert!(!attach_window_hooks(
        HWND(std::ptr::null_mut()),
        380.0,
        640.0,
        tx.clone()
    ));

    assert!(attach_window_hooks(hwnd, 380.0, 640.0, tx.clone()));
    // Idempotent re-attach on the same HWND must not duplicate the subclass hook.
    assert!(attach_window_hooks(hwnd, 380.0, 640.0, tx.clone()));

    // Make visible ONLY off-screen at (-32000,-32000) without activating or stealing focus.
    unsafe { let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); };
    assert!(is_window_visible(hwnd), "window visible off-screen before WM_CLOSE");
    assert_eq!(window_dpi(hwnd), unsafe {
        let d = GetDpiForWindow(hwnd);
        if d == 0 { 96 } else { d }
    });

    set_close_to_tray(hwnd, true);
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
    pump_for(120);

    assert!(is_alive(hwnd), "HWND must survive close-to-tray");
    assert!(!is_window_visible(hwnd), "window hidden to tray, not destroyed");
    let events: Vec<_> = rx.try_iter().collect();
    assert_eq!(events, vec![NativeEvent::HiddenToTray], "exactly one HiddenToTray event");

    // hide_window keeps hidden window hidden without sending anything.
    hide_window(hwnd);
    assert!(!is_window_visible(hwnd));

    // Exit path: close_to_tray=false lets WM_CLOSE reach DefSubclassProc -> DestroyWindow.
    set_close_to_tray(hwnd, false);
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap() };
    pump_for(150);
    assert!(!is_alive(hwnd), "HWND must be destroyed when close_to_tray=false");
    assert!(rx.try_iter().next().is_none(), "no HiddenToTray emitted on real close");

    // After WM_NCDESTROY cleanup, set_close_to_tray on stale HWND is a no-op and must not panic.
    set_close_to_tray(hwnd, true);
    drop(guard);
}

#[test]
fn default_close_to_tray_false_closes_on_sendmessage() {
    let hwnd = create_offscreen_window();
    let guard = WindowGuard(hwnd);
    let (tx, rx) = channel();
    assert!(attach_window_hooks(hwnd, 380.0, 640.0, tx));

    unsafe {
        SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
    }
    assert!(!is_alive(hwnd), "default WM_CLOSE destroys window synchronously");
    assert!(rx.try_recv().is_err());
    drop(guard);
}

#[test]
fn wm_getminmaxinfo_matches_dpi_and_workarea_formula() {
    for (min_w, min_h) in [(380.0f32, 640.0f32), (420.0f32, 700.0f32)] {
        let hwnd = create_offscreen_window();
        let guard = WindowGuard(hwnd);
        let (tx, _rx) = channel();
        assert!(attach_window_hooks(hwnd, min_w, min_h, tx));

        let mut mmi: MINMAXINFO = unsafe { std::mem::zeroed() };
        unsafe {
            SendMessageW(
                hwnd,
                WM_GETMINMAXINFO,
                Some(WPARAM(0)),
                Some(LPARAM(&mut mmi as *mut MINMAXINFO as isize)),
            );
        }
        let (ex, ey) = expected_min_track(hwnd, min_w, min_h);
        assert_eq!(mmi.ptMinTrackSize.x, ex, "min width px at current DPI");
        assert_eq!(mmi.ptMinTrackSize.y, ey, "min height px clamped to work area at current DPI");
        assert!(mmi.ptMinTrackSize.x > 0 && mmi.ptMinTrackSize.y > 0);

        unsafe { let _ = DestroyWindow(hwnd); };
        drop(guard);
    }
}

#[test]
fn embedded_icons_load_and_set_on_window() {
    let hinst = HINSTANCE(unsafe { GetModuleHandleW(None).unwrap().0 });
    for id in [ICON_RESOURCE_APP, ICON_RESOURCE_TRAY_ON, ICON_RESOURCE_TRAY_OFF] {
        let h = unsafe {
            LoadImageW(
                Some(hinst),
                PCWSTR(id as usize as *const u16),
                IMAGE_ICON,
                16,
                16,
                LR_SHARED,
            )
        }
        .unwrap_or_else(|e| panic!("LoadImageW resource {id} failed: {e}"));
        assert!(!h.0.is_null(), "icon resource {id} must be non-null");
    }

    let hwnd = create_offscreen_window();
    let _guard = WindowGuard(hwnd);
    assert!(!is_window_visible(hwnd), "test window starts hidden");

    set_window_icon_from_resources(hwnd);
    let small = unsafe {
        SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_SMALL as usize)), None).0
    };
    let big = unsafe {
        SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None).0
    };
    assert_ne!(small, 0, "WM_GETICON ICON_SMALL set from resource 1");
    assert_ne!(big, 0, "WM_GETICON ICON_BIG set from resource 1");
}
