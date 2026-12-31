using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;

namespace ProxyEnv;

/// <summary>
/// Win32 Shell_NotifyIcon tray icon attached to a WinUI HWND via window subclassing.
/// Must be created, updated and disposed on the thread that owns the HWND (UI thread).
/// Callbacks are invoked synchronously on that same UI thread (menu callbacks run after
/// TrackPopupMenu and DestroyMenu have returned, outside the native menu modal loop).
/// </summary>
public sealed class TrayIcon : IDisposable
{
    public const string CallbackMessageName = "ProxyEnv.TrayIcon.Callback";
    public const int CommandOpen = 1001;
    public const int CommandToggle = 1002;
    public const int CommandExit = 1003;
    /// <summary>Per-window icon ID combined with the HWND (no NIF_GUID), also fits HIWORD(lParam) in version-4 callbacks.</summary>
    public const int IconUid = 1;
    private const string OpenMenuText = "打开设置";
    private const string ExitMenuText = "退出";

    private const int NIM_ADD = 0x0000;
    private const int NIM_MODIFY = 0x0001;
    private const int NIM_DELETE = 0x0002;
    private const int NIM_SETFOCUS = 0x0003;
    private const int NIM_SETVERSION = 0x0004;

    private const uint NIF_MESSAGE = 0x0001;
    private const uint NIF_ICON = 0x0002;
    private const uint NIF_TIP = 0x0004;
    private const uint NIF_SHOWTIP = 0x0080;

    private const uint NOTIFYICON_VERSION_4 = 4;
    private const uint IMAGE_ICON = 1;
    private const uint LR_LOADFROMFILE = 0x0010;
    private static readonly nint IDI_APPLICATION = new(32512);
    private const int SM_CXSMICON = 49;
    private const int SM_CYSMICON = 50;

    private const uint MF_STRING = 0x0000;
    private const uint MF_GRAYED = 0x0001;
    private const uint TPM_RIGHTBUTTON = 0x0002;
    private const uint TPM_NONOTIFY = 0x0080;
    private const uint TPM_RETURNCMD = 0x0100;

    private const uint WM_NULL = 0x0000;
    private const uint WM_CONTEXTMENU = 0x007B;
    private const uint WM_NCDESTROY = 0x0082;
    private const uint WM_COMMAND = 0x0111;
    private const uint WM_LBUTTONUP = 0x0202;
    private const uint WM_RBUTTONUP = 0x0205;
    private const uint NIN_SELECT = 0x0400;
    private const uint NIN_KEYSELECT = 0x0401;

    private static readonly Dictionary<nuint, TrayIcon> LiveInstances = new();
    private static uint nextSubclassToken;

    private readonly nint hwnd;
    private readonly Action open;
    private readonly Action toggle;
    private readonly Action exit;
    private readonly uint callbackMessage;
    private readonly uint taskbarCreatedMessage;
    private readonly nuint subclassToken;
    private readonly nint iconOn;
    private readonly nint iconOff;
    private readonly bool ownsIconOn;
    private readonly bool ownsIconOff;

    private bool iconAdded;
    private bool subclassAttached;
    private bool disposed;
    private bool notifyAvailability;
    private bool enabled = true;
    private bool canToggle = true;

    public TrayIcon(nint hwnd, Action open, Action toggle, Action exit)
    {
        if (hwnd == IntPtr.Zero || !IsWindow(hwnd))
            throw new ArgumentException("A valid window HWND is required.", nameof(hwnd));

        this.hwnd = hwnd;
        this.open = open ?? throw new ArgumentNullException(nameof(open));
        this.toggle = toggle ?? throw new ArgumentNullException(nameof(toggle));
        this.exit = exit ?? throw new ArgumentNullException(nameof(exit));

        callbackMessage = RegisterWindowMessageW(CallbackMessageName);
        taskbarCreatedMessage = RegisterWindowMessageW("TaskbarCreated");
        uint dpi = GetDpiForWindow(hwnd);
        int cx = dpi != 0 ? GetSystemMetricsForDpi(SM_CXSMICON, dpi) : 0;
        int cy = dpi != 0 ? GetSystemMetricsForDpi(SM_CYSMICON, dpi) : 0;
        if (cx <= 0) cx = GetSystemMetrics(SM_CXSMICON);
        if (cy <= 0) cy = GetSystemMetrics(SM_CYSMICON);
        (iconOn, ownsIconOn) = LoadTrayIcon("ProxyEnv.TrayOn.ico", cx, cy);
        (iconOff, ownsIconOff) = LoadTrayIcon("ProxyEnv.TrayOff.ico", cx, cy);

        subclassToken = (nuint)Interlocked.Increment(ref nextSubclassToken);
        lock (LiveInstances)
        {
            LiveInstances[subclassToken] = this;
        }

        subclassAttached = SetWindowSubclass(hwnd, SubclassThunk, subclassToken, IntPtr.Zero);
        if (!subclassAttached)
        {
            lock (LiveInstances) LiveInstances.Remove(subclassToken);
            DestroyOwnedIcons();
            throw new InvalidOperationException("Failed to subclass window for tray icon.");
        }

        TryAddIcon();
        notifyAvailability = true;
    }

    /// <summary>
    /// True while the tray icon is currently registered in the shell notification area.
    /// False if Shell_NotifyIcon failed or the shell is restarting; window close logic may use this to decide whether hiding to tray is possible.
    /// </summary>
    public bool IsAvailable => iconAdded;

    /// <summary>Raised on the UI thread whenever IsAvailable changes (after construction), including recovery after Explorer restart.</summary>
    public event Action<bool>? AvailabilityChanged;

    public void SetState(bool enabled, bool canToggle)
    {
        if (disposed) return;
        this.enabled = enabled;
        this.canToggle = canToggle;

        if (!iconAdded)
        {
            TryAddIcon();
            return;
        }

        NOTIFYICONDATA data = CreateNotifyData(NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        if (!Shell_NotifyIconW(NIM_MODIFY, ref data))
        {
            SetIconAdded(false);
        }
    }

    public void Dispose()
    {
        if (disposed) return;
        disposed = true;
        notifyAvailability = false;

        lock (LiveInstances) LiveInstances.Remove(subclassToken);

        if (iconAdded)
        {
            NOTIFYICONDATA data = CreateNotifyData(0);
            Shell_NotifyIconW(NIM_DELETE, ref data);
            iconAdded = false;
        }

        if (subclassAttached)
        {
            RemoveWindowSubclass(hwnd, SubclassThunk, subclassToken);
            subclassAttached = false;
        }

        DestroyOwnedIcons();
    }

    private void DestroyOwnedIcons()
    {
        if (ownsIconOn && iconOn != IntPtr.Zero) DestroyIcon(iconOn);
        if (ownsIconOff && iconOff != IntPtr.Zero) DestroyIcon(iconOff);
    }

    private static (nint Handle, bool Owned) LoadTrayIcon(string fileName, int cx, int cy)
    {
        string path = Path.Combine(AppContext.BaseDirectory, "Assets", fileName);
        if (File.Exists(path))
        {
            nint handle = LoadImageW(IntPtr.Zero, path, IMAGE_ICON, cx, cy, LR_LOADFROMFILE);
            if (handle != IntPtr.Zero) return (handle, true);
        }

        // Fallback shared system icon: must not be destroyed via DestroyIcon.
        return (LoadIconW(IntPtr.Zero, IDI_APPLICATION), false);
    }

    private NOTIFYICONDATA CreateNotifyData(uint flags) => new()
    {
        cbSize = (uint)Marshal.SizeOf<NOTIFYICONDATA>(),
        hWnd = hwnd,
        uID = IconUid,
        uFlags = flags,
        uCallbackMessage = callbackMessage,
        hIcon = enabled ? iconOn : iconOff,
        szTip = enabled ? "ProxyEnv · 代理已启用" : "ProxyEnv · 代理已停用",
        dwState = 0,
        dwStateMask = 0,
        szInfo = "",
        uTimeoutOrVersion = NOTIFYICON_VERSION_4,
        szInfoTitle = "",
        dwInfoFlags = 0,
        guidItem = Guid.Empty,
        hBalloonIcon = IntPtr.Zero,
    };

    private void TryAddIcon()
    {
        if (disposed) return;
        bool wasAvailable = iconAdded;
        iconAdded = false;

        // Identify strictly by this HWND + IconUid; never NIM_DELETE an icon this instance does not own.
        // NIM_MODIFY fallback handles re-adding when the shell still has our entry for this window.
        NOTIFYICONDATA data = CreateNotifyData(NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        if (Shell_NotifyIconW(NIM_ADD, ref data) || Shell_NotifyIconW(NIM_MODIFY, ref data))
        {
            NOTIFYICONDATA versionData = CreateNotifyData(0);
            Shell_NotifyIconW(NIM_SETVERSION, ref versionData);
            iconAdded = true;
        }

        if (wasAvailable != iconAdded) NotifyAvailabilityChanged();
    }

    private void SetIconAdded(bool value)
    {
        if (iconAdded == value) return;
        iconAdded = value;
        NotifyAvailabilityChanged();
    }

    private void NotifyAvailabilityChanged()
    {
        if (notifyAvailability && !disposed) AvailabilityChanged?.Invoke(iconAdded);
    }

    private void ExecuteCommand(int commandId)
    {
        if (disposed) return;
        switch (commandId)
        {
            case CommandOpen:
                open();
                break;
            case CommandToggle:
                if (canToggle) toggle();
                break;
            case CommandExit:
                exit();
                break;
        }
    }

    private nint BuildContextMenu()
    {
        nint menu = CreatePopupMenu();
        if (menu == IntPtr.Zero) return IntPtr.Zero;

        AppendMenuW(menu, MF_STRING, (nuint)CommandOpen, OpenMenuText);
        AppendMenuW(menu, MF_STRING | (canToggle ? 0 : MF_GRAYED), (nuint)CommandToggle, enabled ? "停用代理" : "启用代理");
        AppendMenuW(menu, MF_STRING, (nuint)CommandExit, ExitMenuText);
        SetMenuDefaultItem(menu, CommandOpen, 0);
        return menu;
    }

    private POINT GetMenuPosition(bool fromKeyboard, nint wParam)
    {
        if (fromKeyboard)
        {
            // Keyboard context request: anchor to the icon itself, never the stale mouse cursor.
            var id = new NOTIFYICONIDENTIFIER
            {
                cbSize = (uint)Marshal.SizeOf<NOTIFYICONIDENTIFIER>(),
                hWnd = hwnd,
                uID = IconUid,
                guidItem = Guid.Empty,
            };
            if (Shell_NotifyIconGetRect(ref id, out RECT r) == 0)
                return new POINT { X = r.Left, Y = r.Bottom };

            // Version-4 wParam carries signed X (low word) and Y (high word) anchor coords.
            long wp = wParam.ToInt64();
            int x = (short)(wp & 0xFFFF);
            int y = (short)((wp >> 16) & 0xFFFF);
            if (wParam != IntPtr.Zero && (x != -1 || y != -1)) return new POINT { X = x, Y = y };
        }

        if (GetCursorPos(out POINT pt)) return pt;
        return new POINT { X = 0, Y = 0 };
    }

    private void ReturnFocusToNotificationArea()
    {
        if (disposed || !iconAdded) return;
        NOTIFYICONDATA data = CreateNotifyData(0);
        Shell_NotifyIconW(NIM_SETFOCUS, ref data);
    }

    private void ShowContextMenu(bool fromKeyboard, nint wParam)
    {
        if (disposed) return;
        nint menu = BuildContextMenu();
        if (menu == IntPtr.Zero) return;

        int command = 0;
        try
        {
            POINT pt = GetMenuPosition(fromKeyboard, wParam);
            SetForegroundWindow(hwnd);
            command = (int)TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY, pt.X, pt.Y, 0, hwnd, IntPtr.Zero);
            PostMessageW(hwnd, WM_NULL, IntPtr.Zero, IntPtr.Zero);
        }
        finally
        {
            DestroyMenu(menu);
        }

        if (command == 0)
        {
            // Menu cancelled (ESC / click-away): hand keyboard focus back to the shell notification area.
            ReturnFocusToNotificationArea();
            return;
        }

        // Menu window is already closed and destroyed here, so callbacks never re-enter TrackPopupMenu.
        ExecuteCommand(command);
    }

    private nint OnSubclassMessage(nint hWnd, uint msg, nint wParam, nint lParam, nuint id, nuint refData)
    {
        if (disposed) return DefSubclassProc(hWnd, msg, wParam, lParam);

        if (msg == taskbarCreatedMessage)
        {
            // Explorer rebuilt the taskbar: previous icon slot is gone regardless of iconAdded.
            TryAddIcon();
            return IntPtr.Zero;
        }

        if (msg == WM_NCDESTROY)
        {
            Dispose();
            return DefSubclassProc(hWnd, msg, wParam, lParam);
        }

        if (msg == WM_COMMAND)
        {
            int command = (int)(wParam.ToInt64() & 0xFFFF);
            if (command is CommandOpen or CommandToggle or CommandExit)
            {
                ExecuteCommand(command);
                return IntPtr.Zero;
            }
        }
        else if (msg == callbackMessage)
        {
            uint notify = (uint)(lParam.ToInt64() & 0xFFFF);
            if (notify is WM_LBUTTONUP or NIN_SELECT or NIN_KEYSELECT)
            {
                open();
                return IntPtr.Zero;
            }
            if (notify == WM_RBUTTONUP)
            {
                ShowContextMenu(false, wParam);
                return IntPtr.Zero;
            }
            if (notify == WM_CONTEXTMENU)
            {
                ShowContextMenu(true, wParam);
                return IntPtr.Zero;
            }
        }

        return DefSubclassProc(hWnd, msg, wParam, lParam);
    }

    private static nint SubclassProcThunk(nint hWnd, uint msg, nint wParam, nint lParam, nuint id, nuint refData)
    {
        TrayIcon? self;
        lock (LiveInstances) LiveInstances.TryGetValue(id, out self);
        return self != null ? self.OnSubclassMessage(hWnd, msg, wParam, lParam, id, refData) : DefSubclassProc(hWnd, msg, wParam, lParam);
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct POINT
    {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct RECT
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct NOTIFYICONIDENTIFIER
    {
        public uint cbSize;
        public nint hWnd;
        public uint uID;
        public Guid guidItem;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct NOTIFYICONDATA
    {
        public uint cbSize;
        public nint hWnd;
        public uint uID;
        public uint uFlags;
        public uint uCallbackMessage;
        public nint hIcon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
        public string szTip;
        public uint dwState;
        public uint dwStateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)]
        public string szInfo;
        public uint uTimeoutOrVersion;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)]
        public string szInfoTitle;
        public uint dwInfoFlags;
        public Guid guidItem;
        public nint hBalloonIcon;
    }

    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    private delegate nint SubclassProc(nint hWnd, uint uMsg, nint wParam, nint lParam, nuint uIdSubclass, nuint dwRefData);

    private static readonly SubclassProc SubclassThunk = SubclassProcThunk;

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool Shell_NotifyIconW(int dwMessage, ref NOTIFYICONDATA lpData);

    [DllImport("shell32.dll", ExactSpelling = true)]
    private static extern int Shell_NotifyIconGetRect(ref NOTIFYICONIDENTIFIER identifier, out RECT iconLocation);

    [DllImport("comctl32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetWindowSubclass(nint hWnd, SubclassProc pfnSubclass, nuint uIdSubclass, IntPtr dwRefData);

    [DllImport("comctl32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool RemoveWindowSubclass(nint hWnd, SubclassProc pfnSubclass, nuint uIdSubclass);

    [DllImport("comctl32.dll", ExactSpelling = true)]
    private static extern nint DefSubclassProc(nint hWnd, uint uMsg, nint wParam, nint lParam);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern uint RegisterWindowMessageW(string lpString);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool IsWindow(nint hWnd);

    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern uint GetDpiForWindow(nint hwnd);

    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern int GetSystemMetricsForDpi(int nIndex, uint dpi);

    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern int GetSystemMetrics(int nIndex);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern nint LoadImageW(nint hInst, string lpszName, uint uType, int cx, int cy, uint fuLoad);

    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern nint LoadIconW(nint hInstance, nint lpIconName);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool DestroyIcon(nint hIcon);

    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern nint CreatePopupMenu();

    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool AppendMenuW(nint hMenu, uint uFlags, nuint uIDNewItem, string lpNewItem);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetMenuDefaultItem(nint hMenu, uint uItem, uint fByPos);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool DestroyMenu(nint hMenu);

    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern uint TrackPopupMenu(nint hMenu, uint uFlags, int x, int y, int nReserved, nint hWnd, IntPtr prcRect);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetCursorPos(out POINT lpPoint);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetForegroundWindow(nint hWnd);

    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool PostMessageW(nint hWnd, uint msg, nint wParam, nint lParam);
}
