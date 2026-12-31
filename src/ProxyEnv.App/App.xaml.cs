using Microsoft.UI.Xaml;
using System;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;
using System.Threading;

namespace ProxyEnv;

public partial class App : Application
{
    private MainWindow? window;
    private SingleInstanceScope? singleInstance;

    public App() => InitializeComponent();

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        AppRuntimeOptions runtime = AppRuntimeOptions.FromEnvironment();
        bool startupLaunch = Environment.GetCommandLineArgs()
            .Skip(1)
            .Any(a => string.Equals(a, "--startup", StringComparison.OrdinalIgnoreCase) ||
                      string.Equals(a, "--silent", StringComparison.OrdinalIgnoreCase));
        bool trayEnabled = MainWindow.IsTrayFeatureEnabled(runtime);

        if (trayEnabled)
        {
            try
            {
                singleInstance = new SingleInstanceScope(SingleInstanceScope.EventNameFor(runtime));
                if (!singleInstance.IsPrimary)
                {
                    // Event already exists: a primary holds it until its window truly closes (kernel reclaims on crash/exit).
                    bool signaled = !startupLaunch && singleInstance.SignalExisting();
                    singleInstance.Dispose();
                    singleInstance = null;
                    // Manual second open signals existing window to show; repeated --startup just exits without hiding anything.
                    // If manual Set failed, fall through and open our own window rather than failing to open.
                    if (startupLaunch || signaled)
                    {
                        Environment.Exit(0);
                        return;
                    }
                }
            }
            catch
            {
                try { singleInstance?.Dispose(); } catch { }
                singleInstance = null;
            }
        }

        window = new MainWindow(runtime);
        window.Closed += (_, _) =>
        {
            singleInstance?.Dispose();
            singleInstance = null;
        };

        if (singleInstance?.IsPrimary == true)
        {
            var dispatcherQueue = Microsoft.UI.Dispatching.DispatcherQueue.GetForCurrentThread();
            singleInstance.StartListening(() => dispatcherQueue?.TryEnqueue(() => window?.ShowAndActivateWindow()));
        }

        bool hidden = startupLaunch && window.HideToTrayOnStartupIfAvailable();
        if (!hidden) window.Activate();
    }
}

// Minimal per-session single-instance guard using one named AutoReset event. Thread-pool wait handles signals
// that arrived before window activation completed (AutoReset event stays signaled until consumed).
internal sealed class SingleInstanceScope : IDisposable
{
    private readonly EventWaitHandle handle;
    private RegisteredWaitHandle? waitHandle;
    private bool disposed;

    public bool IsPrimary { get; }

    public SingleInstanceScope(string eventName)
    {
        handle = new EventWaitHandle(false, EventResetMode.AutoReset, eventName, out bool createdNew);
        IsPrimary = createdNew;
    }

    public static string EventNameFor(AppRuntimeOptions runtime)
    {
        string scope = runtime.IsIsolated
            ? "isolated|" + Path.GetFullPath(runtime.DataDir).TrimEnd('\\').ToUpperInvariant() + "|" + runtime.EnvSubKey.ToUpperInvariant()
            : "production";
        string hash = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(scope)))[..32];
        return @"Local\ProxyEnv2.UI.Activate." + hash;
    }

    public bool SignalExisting()
    {
        try { handle.Set(); return true; }
        catch { return false; }
    }

    public void StartListening(Action onShow)
    {
        if (!IsPrimary || disposed || waitHandle != null) return;
        waitHandle = ThreadPool.RegisterWaitForSingleObject(handle,
            (_, _) => { try { onShow(); } catch { } }, null, Timeout.Infinite, false);
    }

    public void Dispose()
    {
        if (disposed) return;
        disposed = true;
        try { waitHandle?.Unregister(null); } catch { }
        try { handle.Dispose(); } catch { }
    }
}
