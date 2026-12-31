#!/usr/bin/env dotnet
#:property TargetFramework=net10.0-windows10.0.19041.0
#:include ../src/ProxyEnv.App/TrayIcon.cs
using ProxyEnv;
using System;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

internal static class TrayIconChecks
{
    public static int Main()
    {
        int exitCode = 1;
        Thread thread = new(() => exitCode = RunOnUiThread()) { IsBackground = true };
        thread.SetApartmentState(ApartmentState.STA);
        thread.Start();
        thread.Join();
        return exitCode;
    }

    private static int RunOnUiThread()
    {
        // Ensure no leftover registration from earlier fixed-GUID builds is lingering in Explorer.
        var oldGuid = new Guid("4f7b2d90-8c6a-4e15-9d3b-2a81c6e50f74");
        Check(!GetShellRectByGuid(oldGuid, IntPtr.Zero), "no leftover old fixed-GUID icon in shell");

        string assetsDir = Path.Combine(AppContext.BaseDirectory, "Assets");
        string onPath = Path.Combine(assetsDir, "ProxyEnv.TrayOn.ico");
        string offPath = Path.Combine(assetsDir, "ProxyEnv.TrayOff.ico");
        bool hadOn = File.Exists(onPath), hadOff = File.Exists(offPath);
        byte[]? savedOn = hadOn ? File.ReadAllBytes(onPath) : null;
        byte[]? savedOff = hadOff ? File.ReadAllBytes(offPath) : null;

        nint hwnd = IntPtr.Zero, hwnd2 = IntPtr.Zero;
        TrayIcon? liveTrayB = null;
        try
        {
            hwnd = CreateTestWindow("TrayCheckWnd1");
            int uiThreadId = Environment.CurrentManagedThreadId;

            // 1. Missing .ico files falls back to shared system icon and still registers cleanly.
            if (!hadOn && File.Exists(onPath)) File.Delete(onPath);
            if (!hadOff && File.Exists(offPath)) File.Delete(offPath);
            int openCount = 0, toggleCount = 0, exitCount = 0, wrongThreadCallbacks = 0;
            void NoteThread() { if (Environment.CurrentManagedThreadId != uiThreadId) wrongThreadCallbacks++; }
            using (var fallback = new TrayIcon(hwnd, () => { openCount++; NoteThread(); }, () => { toggleCount++; NoteThread(); }, () => { exitCount++; NoteThread(); }))
            {
                Check(fallback.IsAvailable, "fallback tray IsAvailable");
                Check(GetShellRect(hwnd, out _), "fallback tray registered in shell by (HWND, uID=1, GUID_NULL)");
                fallback.Dispose();
            }
            Check(!GetShellRect(hwnd, out _), "fallback Dispose removed icon from shell");

            // 2. Real distinct .ico files -> stable cached HICONs and two state icons.
            Directory.CreateDirectory(assetsDir);
            File.WriteAllBytes(onPath, MakeSolidIcon(0xC86432, 0xFF));
            File.WriteAllBytes(offPath, MakeSolidIcon(0x808080, 0xFF));

            openCount = toggleCount = exitCount = wrongThreadCallbacks = 0;
            int availabilityChanges = 0;
            var tray = new TrayIcon(hwnd, () => { openCount++; NoteThread(); }, () => { toggleCount++; NoteThread(); }, () => { exitCount++; NoteThread(); });
            tray.AvailabilityChanged += _ => availabilityChanges++;

            Check(tray.IsAvailable, "initial tray IsAvailable");
            Check(GetShellRect(hwnd, out var rect) && rect.Right > rect.Left && rect.Bottom > rect.Top, "initial icon has shell rect via GUID_NULL GetRect");
            CheckNotifyData(tray, true, "ProxyEnv · 代理已启用");

            nint iconOn = GetPrivateNint(tray, "iconOn");
            nint iconOff = GetPrivateNint(tray, "iconOff");
            Check(iconOn != IntPtr.Zero && iconOff != IntPtr.Zero && iconOn != iconOff, "two distinct icon handles loaded from Assets .ico");

            tray.SetState(false, true);
            CheckNotifyData(tray, false, "ProxyEnv · 代理已停用");
            tray.SetState(true, false);
            tray.SetState(false, false);
            Check(GetPrivateNint(tray, "iconOn") == iconOn && GetPrivateNint(tray, "iconOff") == iconOff, "HICON handles stable across SetState");
            Check(tray.IsAvailable, "IsAvailable after SetState");

            CheckMenu(tray, expectedToggleText: "启用代理", expectedGrayed: true);

            // Menu-cancel focus return (NIM_SETFOCUS) path: accepted by shell while registered, no side effects on icon.
            typeof(TrayIcon).GetMethod("ReturnFocusToNotificationArea", BindingFlags.NonPublic | BindingFlags.Instance)!.Invoke(tray, null);
            Check(tray.IsAvailable && GetShellRect(hwnd, out _), "NIM_SETFOCUS helper keeps icon registered");
            Check(SendNotifyFocus(hwnd), "Shell_NotifyIconW(NIM_SETFOCUS) returns TRUE for our (HWND, uID)");

            PostCommand(hwnd, TrayIcon.CommandToggle);
            Pump();
            Check(toggleCount == 0, "toggle suppressed when canToggle=false");

            tray.SetState(false, true);
            CheckMenu(tray, expectedToggleText: "启用代理", expectedGrayed: false);
            PostCommand(hwnd, TrayIcon.CommandToggle);
            Pump();
            Check(toggleCount == 1, "toggle fires once when canToggle=true");

            tray.SetState(true, true);
            CheckMenu(tray, expectedToggleText: "停用代理", expectedGrayed: false);

            uint cbMsg = RegisterWindowMessageW(TrayIcon.CallbackMessageName);
            Check(cbMsg != 0, "callback registered message");
            PostMessageW(hwnd, cbMsg, IntPtr.Zero, (IntPtr)0x0202); // WM_LBUTTONUP
            PostMessageW(hwnd, cbMsg, IntPtr.Zero, (IntPtr)(0x00010000 | 0x0400)); // NIN_SELECT with HIWORD uid
            PostMessageW(hwnd, cbMsg, IntPtr.Zero, (IntPtr)0x0401); // NIN_KEYSELECT
            Pump();
            Check(openCount == 3, $"left click / select opens (got {openCount})");

            PostCommand(hwnd, TrayIcon.CommandOpen);
            Pump();
            Check(openCount == 4, "WM_COMMAND CommandOpen invokes open");
            PostCommand(hwnd, TrayIcon.CommandExit);
            Pump();
            Check(exitCount == 1, "WM_COMMAND CommandExit invokes exit callback without self-terminating");

            // Keyboard context menu position: icon rect anchor (not stale cursor), mouse uses cursor.
            POINT kbPos = GetMenuPosition(tray, true, (IntPtr)(-1));
            Check(kbPos.X == rect.Left && kbPos.Y == rect.Bottom, "keyboard context menu anchors to icon rect");
            Check(GetMenuPosition(tray, false, IntPtr.Zero).X >= 0, "mouse context position computed");

            // TaskbarCreated re-mount (direct to our own HWND only, never broadcast)
            uint taskbarCreated = RegisterWindowMessageW("TaskbarCreated");
            PostMessageW(hwnd, taskbarCreated, IntPtr.Zero, IntPtr.Zero);
            Pump();
            Check(tray.IsAvailable, "IsAvailable after TaskbarCreated");
            Check(GetShellRect(hwnd, out _), "icon re-registered after TaskbarCreated");
            Check(GetPrivateNint(tray, "iconOn") == iconOn && GetPrivateNint(tray, "iconOff") == iconOff, "HICON handles unchanged across TaskbarCreated");

            Check(wrongThreadCallbacks == 0, "all callbacks on UI thread");
            Check(availabilityChanges == 0, "no availability flicker on healthy SetState/TaskbarCreated");

            tray.Dispose();
            Check(!tray.IsAvailable, "Dispose sets IsAvailable false");
            Check(!GetShellRect(hwnd, out _), "Dispose removes tray icon from shell (NIM_DELETE)");
            tray.Dispose();
            openCount = 0;
            PostCommand(hwnd, TrayIcon.CommandOpen);
            Pump();
            Check(openCount == 0, "callbacks no longer fire after Dispose");

            DestroyWindow(hwnd);
            hwnd = IntPtr.Zero;

            // 3. Two coexisting TrayIcon instances on separate HWNDs never interfere, including WM_NCDESTROY auto-cleanup.
            hwnd = CreateTestWindow("TrayKeepWnd");
            hwnd2 = CreateTestWindow("TrayOrphanWnd");
            int openA = 0, toggleA = 0, openB = 0, toggleB = 0, exitB = 0;
            var keep = new TrayIcon(hwnd, () => openA++, () => toggleA++, () => { });
            liveTrayB = keep;
            var orphan = new TrayIcon(hwnd2, () => openB++, () => toggleB++, () => exitB++);
            keep.SetState(true, true);
            orphan.SetState(false, false);

            Check(keep.IsAvailable && orphan.IsAvailable, "both coexisting trays available");
            Check(GetShellRect(hwnd, out _) && GetShellRect(hwnd2, out _), "both coexisting HWND+uID entries exist simultaneously");
            CheckMenu(keep, "停用代理", expectedGrayed: false);
            CheckMenu(orphan, "启用代理", expectedGrayed: true);

            PostMessageW(hwnd, cbMsg, IntPtr.Zero, (IntPtr)0x0202);
            Pump();
            Check(openA == 1 && openB == 0, "left click on A only opens A");
            PostCommand(hwnd2, TrayIcon.CommandToggle);
            Pump();
            Check(toggleB == 0 && toggleA == 0, "canToggle=false on B does not toggle A either");
            orphan.SetState(false, true);
            PostCommand(hwnd2, TrayIcon.CommandToggle);
            PostCommand(hwnd2, TrayIcon.CommandExit);
            Pump();
            Check(toggleB == 1 && exitB == 1 && toggleA == 0, "commands on B only hit B callbacks");

            // TaskbarCreated sent only to orphan must not disturb keep.
            uint taskbarCreated2 = RegisterWindowMessageW("TaskbarCreated");
            PostMessageW(hwnd2, taskbarCreated2, IntPtr.Zero, IntPtr.Zero);
            Pump();
            Check(GetShellRect(hwnd, out _) && GetShellRect(hwnd2, out _), "both icons still present after B TaskbarCreated");

            // Destroying B's window without Dispose cleans only B (never A).
            DestroyWindow(hwnd2);
            hwnd2 = IntPtr.Zero;
            Pump();
            Check(!orphan.IsAvailable, "WM_NCDESTROY auto-disposes B");
            Check(!GetShellRect(hwnd2, out _), "WM_NCDESTROY removed B icon");
            Check(keep.IsAvailable && GetShellRect(hwnd, out _), "WM_NCDESTROY auto-Dispose of B did NOT delete A's icon");
            PostMessageW(hwnd, cbMsg, IntPtr.Zero, (IntPtr)0x0202);
            Pump();
            Check(openA == 2, "A still clickable after B window destroyed");
            orphan.Dispose();
            keep.Dispose();
            Check(!GetShellRect(hwnd, out _), "disposing A removes A icon");

            Console.WriteLine("PASS: TrayIcon all checks passed.");
            return 0;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine("FAIL: " + ex);
            return 1;
        }
        finally
        {
            liveTrayB?.Dispose();
            if (hwnd != IntPtr.Zero) DestroyWindow(hwnd);
            if (hwnd2 != IntPtr.Zero) DestroyWindow(hwnd2);
            if (hadOn && savedOn != null) File.WriteAllBytes(onPath, savedOn); else if (File.Exists(onPath)) File.Delete(onPath);
            if (hadOff && savedOff != null) File.WriteAllBytes(offPath, savedOff); else if (File.Exists(offPath)) File.Delete(offPath);
        }
    }

#pragma warning disable IL2075
    private static void CheckNotifyData(TrayIcon tray, bool expectedEnabled, string expectedTip)
    {
        var m = typeof(TrayIcon).GetMethod("CreateNotifyData", BindingFlags.NonPublic | BindingFlags.Instance)!;
        object boxed = m.Invoke(tray, new object[] { 0x0086u })!; // NIF_ICON | NIF_TIP | NIF_SHOWTIP
        Type t = boxed.GetType();
        uint flags = (uint)t.GetField("uFlags", BindingFlags.Public | BindingFlags.Instance)!.GetValue(boxed)!;
        uint ver = (uint)t.GetField("uTimeoutOrVersion", BindingFlags.Public | BindingFlags.Instance)!.GetValue(boxed)!;
        uint uId = (uint)t.GetField("uID", BindingFlags.Public | BindingFlags.Instance)!.GetValue(boxed)!;
        string tip = (string)t.GetField("szTip", BindingFlags.Public | BindingFlags.Instance)!.GetValue(boxed)!;
        Guid guid = (Guid)t.GetField("guidItem", BindingFlags.Public | BindingFlags.Instance)!.GetValue(boxed)!;
        Check(uId == 1, "uID == IconUid (1)");
        Check((flags & 0x20) == 0, "NIF_GUID not set");
        Check((flags & 0x80) != 0, "NIF_SHOWTIP set for standard tooltip with version 4");
        Check(ver == 4, "version == NOTIFYICON_VERSION_4");
        Check(guid == Guid.Empty, "guidItem is GUID_NULL");
        Check(tip == expectedTip, "tooltip matches enabled state");
    }

    private static void CheckMenu(TrayIcon tray, string expectedToggleText, bool expectedGrayed)
    {
        var m = typeof(TrayIcon).GetMethod("BuildContextMenu", BindingFlags.NonPublic | BindingFlags.Instance)!;
        nint hMenu = (nint)m.Invoke(tray, null)!;
        Check(hMenu != IntPtr.Zero, "BuildContextMenu returns HMENU");
        try
        {
            Check(GetMenuItemCount(hMenu) == 3, "menu has exactly 3 items");
            Check(GetMenuItemID(hMenu, 0) == TrayIcon.CommandOpen, "item 0 id");
            Check(GetMenuItemID(hMenu, 1) == TrayIcon.CommandToggle, "item 1 id");
            Check(GetMenuItemID(hMenu, 2) == TrayIcon.CommandExit, "item 2 id");
            Check(MenuText(hMenu, 0) == "打开设置", "item 0 text");
            Check(MenuText(hMenu, 1) == expectedToggleText, "item 1 text");
            Check(MenuText(hMenu, 2) == "退出", "item 2 text");
            bool grayed = (GetMenuState(hMenu, TrayIcon.CommandToggle, 0) & 0x0001) != 0; // MF_GRAYED
            Check(grayed == expectedGrayed, $"item 1 grayed == {expectedGrayed}");
            Check((GetMenuState(hMenu, TrayIcon.CommandOpen, 0) & 0x0003) == 0, "open not disabled");
            Check((GetMenuState(hMenu, TrayIcon.CommandExit, 0) & 0x0003) == 0, "exit not disabled");
        }
        finally
        {
            DestroyMenu(hMenu);
        }
    }

    private static POINT GetMenuPosition(TrayIcon tray, bool fromKeyboard, nint wParam)
    {
        var m = typeof(TrayIcon).GetMethod("GetMenuPosition", BindingFlags.NonPublic | BindingFlags.Instance)!;
        object pt = m.Invoke(tray, new object[] { fromKeyboard, wParam })!;
        return new POINT
        {
            X = (int)pt.GetType().GetField("X", BindingFlags.Public | BindingFlags.Instance)!.GetValue(pt)!,
            Y = (int)pt.GetType().GetField("Y", BindingFlags.Public | BindingFlags.Instance)!.GetValue(pt)!,
        };
    }
#pragma warning restore IL2075

    private static string MenuText(nint hMenu, int pos)
    {
        var sb = new StringBuilder(128);
        int len = GetMenuStringW(hMenu, (uint)pos, sb, sb.Capacity, 0x400); // MF_BYPOSITION
        Check(len >= 0, "GetMenuStringW");
        return sb.ToString(0, len);
    }

    private static nint GetPrivateNint(object instance, string field) =>
        (nint)typeof(TrayIcon).GetField(field, BindingFlags.NonPublic | BindingFlags.Instance)!.GetValue(instance)!;

    private static void PostCommand(nint hwnd, int id) => PostMessageW(hwnd, 0x0111, (IntPtr)(id & 0xFFFF), IntPtr.Zero);

    private static void Pump()
    {
        for (int i = 0; i < 15; i++)
        {
            while (PeekMessageW(out MSG m, IntPtr.Zero, 0, 0, 1))
            {
                TranslateMessage(ref m);
                DispatchMessageW(ref m);
            }
            Thread.Sleep(10);
        }
    }

    private static bool GetShellRect(nint hwnd, out RECT rect)
    {
        var id = new NOTIFYICONIDENTIFIER
        {
            cbSize = (uint)Marshal.SizeOf<NOTIFYICONIDENTIFIER>(),
            hWnd = hwnd,
            uID = (uint)TrayIcon.IconUid,
            guidItem = Guid.Empty,
        };
        return Shell_NotifyIconGetRect(ref id, out rect) == 0;
    }

    private static bool GetShellRectByGuid(Guid guid, nint hwnd)
    {
        var id = new NOTIFYICONIDENTIFIER
        {
            cbSize = (uint)Marshal.SizeOf<NOTIFYICONIDENTIFIER>(),
            hWnd = hwnd,
            uID = 1,
            guidItem = guid,
        };
        return Shell_NotifyIconGetRect(ref id, out _) == 0;
    }

    private static bool SendNotifyFocus(nint hwnd)
    {
        int size = IntPtr.Size == 8 ? 976 : 504;
        IntPtr buf = Marshal.AllocHGlobal(size);
        try
        {
            Marshal.Copy(new byte[size], 0, buf, size);
            Marshal.WriteInt32(buf, 0, size);
            Marshal.WriteIntPtr(buf, IntPtr.Size == 8 ? 8 : 4, hwnd);
            Marshal.WriteInt32(buf, IntPtr.Size == 8 ? 16 : 8, (int)TrayIcon.IconUid);
            return Shell_NotifyIconW(3, buf); // NIM_SETFOCUS
        }
        finally
        {
            Marshal.FreeHGlobal(buf);
        }
    }

    private static nint CreateTestWindow(string name)
    {
        string cls = name + Guid.NewGuid().ToString("N");
        WndProcDelegate proc = (h, m, w, l) => DefWindowProcW(h, m, w, l);
        var wc = new WNDCLASSW
        {
            lpfnWndProc = proc,
            lpszClassName = cls,
            lpszMenuName = null!,
            hInstance = GetModuleHandleW(null),
        };
        RegisterClassW(ref wc);
        nint hwnd = CreateWindowExW(0x80, cls, name, 0, -10000, -10000, 100, 100, IntPtr.Zero, IntPtr.Zero, wc.hInstance, IntPtr.Zero);
        if (hwnd == IntPtr.Zero) throw new Exception("CreateWindowExW failed: " + Marshal.GetLastWin32Error());
        GC.KeepAlive(proc);
        return hwnd;
    }

    private static void Check(bool condition, string message)
    {
        if (!condition) throw new Exception("Check failed: " + message);
    }

    private static byte[] MakeSolidIcon(uint bgr, byte alpha)
    {
        const int size = 16;
        int xorBytes = size * size * 4;
        int andBytes = size * (size / 8);
        int imageBytes = 40 + xorBytes + andBytes;
        var data = new byte[6 + 16 + imageBytes];
        using var ms = new MemoryStream(data);
        using (var bw = new BinaryWriter(ms))
        {
            bw.Write((ushort)0); bw.Write((ushort)1); bw.Write((ushort)1);
            bw.Write((byte)size); bw.Write((byte)size); bw.Write((byte)0); bw.Write((byte)0);
            bw.Write((ushort)1); bw.Write((ushort)32);
            bw.Write((uint)imageBytes); bw.Write((uint)22);
            bw.Write((uint)40); bw.Write(size); bw.Write(size * 2);
            bw.Write((ushort)1); bw.Write((ushort)32); bw.Write((uint)0);
            bw.Write((uint)xorBytes); bw.Write((uint)0); bw.Write((uint)0); bw.Write((uint)0); bw.Write((uint)0);
            uint pixel = (uint)(alpha << 24) | bgr;
            for (int i = 0; i < size * size; i++) bw.Write(pixel);
            for (int i = 0; i < andBytes; i++) bw.Write((byte)0);
        }
        return data;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct POINT { public int X; public int Y; }
    [StructLayout(LayoutKind.Sequential)]
    private struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    private struct MSG { public nint hwnd; public uint message; public nint wParam; public nint lParam; public uint time; public POINT pt; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct WNDCLASSW
    {
        public uint style;
        public WndProcDelegate lpfnWndProc;
        public int cbClsExtra;
        public int cbWndExtra;
        public nint hInstance;
        public nint hIcon;
        public nint hCursor;
        public nint hbrBackground;
        [MarshalAs(UnmanagedType.LPWStr)] public string lpszMenuName;
        [MarshalAs(UnmanagedType.LPWStr)] public string lpszClassName;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct NOTIFYICONIDENTIFIER
    {
        public uint cbSize;
        public nint hWnd;
        public uint uID;
        public Guid guidItem;
    }

    private delegate nint WndProcDelegate(nint hWnd, uint msg, nint wParam, nint lParam);

    [DllImport("shell32.dll", ExactSpelling = true)]
    private static extern int Shell_NotifyIconGetRect(ref NOTIFYICONIDENTIFIER identifier, out RECT iconLocation);
    [DllImport("shell32.dll", ExactSpelling = true)]
    private static extern bool Shell_NotifyIconW(int dwMessage, IntPtr lpData);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern ushort RegisterClassW(ref WNDCLASSW lpWndClass);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern nint CreateWindowExW(uint dwExStyle, string lpClassName, string lpWindowName, uint dwStyle, int X, int Y, int nWidth, int nHeight, nint hWndParent, nint hMenu, nint hInstance, IntPtr lpParam);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern bool DestroyWindow(nint hWnd);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern nint DefWindowProcW(nint hWnd, uint Msg, nint wParam, nint lParam);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern bool PostMessageW(nint hWnd, uint Msg, nint wParam, nint lParam);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern bool PeekMessageW(out MSG lpMsg, nint hWnd, uint wMsgFilterMin, uint wMsgFilterMax, uint wRemoveMsg);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern bool TranslateMessage(ref MSG lpMsg);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern nint DispatchMessageW(ref MSG lpMsg);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern uint RegisterWindowMessageW(string lpString);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern int GetMenuItemCount(nint hMenu);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern uint GetMenuItemID(nint hMenu, int nPos);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern uint GetMenuState(nint hMenu, uint uId, uint uFlags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern int GetMenuStringW(nint hMenu, uint uIDItem, StringBuilder lpString, int cchMax, uint flags);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern bool DestroyMenu(nint hMenu);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern nint GetModuleHandleW(string? lpModuleName);
}
