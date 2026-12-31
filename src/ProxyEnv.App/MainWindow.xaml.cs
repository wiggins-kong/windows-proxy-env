using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using System;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using System.Collections.Generic;
using Windows.Graphics;

namespace ProxyEnv;

public sealed record Variable(string Name, string Value, bool Changed, Style ValueStyle, string ChangedLabel = "· 变更");
public sealed record CurrentVariableRow(string Name, string Meta, string Value);

public sealed partial class MainWindow : Window
{
    private readonly AppRuntimeOptions runtime;
    private readonly ProxyEngine engine;
    private ProxyConfig saved = ProxyConfig.Initial;
    private EngineView? view;
    private bool loading = true;
    private bool busy;
    private bool lastFailed;
    private readonly string? runtimeConfigError;
    private readonly ProxyTester proxyTester = new();
    private readonly ProxyTestTarget? testTarget;
    private readonly string? testTargetError;
    private CancellationTokenSource? activeTestCts;
    private int testGeneration;
    private bool testRunning;
    private bool hasTestResults;
    private bool testJustCanceled;
    private bool windowClosed;

    private readonly bool trayFeatureEnabled;
    private readonly StartupRegistration startupRegistration;
    private TrayIcon? tray;
    private bool? lastTrayEnabled;
    private bool? lastTrayCanToggle;
    private bool exiting;
    private ContentDialog? activeDialog;
    private bool preferencesOpen;
    private bool DialogOpen => activeDialog != null || preferencesOpen;

    // Tray + close-to-tray + --startup hide + single-instance are on in production, and in isolated runs
    // only when explicitly opted in via PROXYENV2_VERIFY_TRAY=1 (with valid isolation options).
    internal static bool IsTrayFeatureEnabled(AppRuntimeOptions options) =>
        options.ConfigurationError == null &&
        (!options.IsIsolated || Environment.GetEnvironmentVariable("PROXYENV2_VERIFY_TRAY") == "1");

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr hwnd);

    public MainWindow() : this(AppRuntimeOptions.FromEnvironment()) { }

    internal MainWindow(AppRuntimeOptions options)
    {
        runtime = options;
        runtimeConfigError = options.ConfigurationError;
        // Fail closed: invalid isolation env config uses in-memory locked stores (zero disk/registry I/O).
        IEnvironmentStore envStore = runtimeConfigError != null ? new LockedEnvironmentStore() : new RegistryEnvironmentStore(options.EnvSubKey);
        IFileStore fileStore = runtimeConfigError != null ? new LockedFileStore() : new PhysicalFileStore();
        IEnvironmentBroadcaster bc = (runtimeConfigError != null || options.IsIsolated)
            ? new NullEnvironmentBroadcaster() : new WindowsEnvironmentBroadcaster();
        engine = new ProxyEngine(envStore, bc, new DpapiProtector(), fileStore, options.DataDir, options.EnvSubKey);
        (testTarget, testTargetError) = ProxyTestTargetResolver.Resolve(options,
            Environment.GetEnvironmentVariable(ProxyTestTargetResolver.LoopbackFileEnvVar));

        trayFeatureEnabled = IsTrayFeatureEnabled(options);
        startupRegistration = new StartupRegistration(options, Environment.ProcessPath);

        InitializeComponent();
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(Bar);
        var scale = GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(this)) / 96d;
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        int w = Math.Min(area.Width, (int)(960 * scale));
        int h = Math.Min(area.Height, (int)(660 * scale));
        AppWindow.MoveAndResize(new RectInt32(area.X + (area.Width - w) / 2, area.Y + (area.Height - h) / 2, w, h));
        SetMinimumSize(scale);
        InitializeIcons();
        AppWindow.Closing += OnAppWindowClosing;
        Root.Loaded += (_, _) => Root.XamlRoot.Changed += (root, _) => SetMinimumSize(root.RasterizationScale);
        Closed += (_, _) =>
        {
            windowClosed = true;
            exiting = true;
            testGeneration++;
            try { activeTestCts?.Cancel(); } catch { }
            activeTestCts = null;
            try { tray?.Dispose(); } catch { }
            tray = null;
            engine.Dispose();
        };

        ModeBadge.Text = runtimeConfigError != null ? "参数错误 · 已锁定"
            : runtime.IsIsolated ? "隔离验证 · 独立键与临时目录" : "HKCU 真实环境 · 点击应用生效";
        ModeBadge.Style = StyleFor(runtimeConfigError != null ? "Error" : runtime.IsIsolated ? "Accent" : "Note");
        if (runtimeConfigError != null) Bar.Title = "ProxyEnv · 参数已锁定";
        else if (runtime.IsIsolated) Bar.Title = "ProxyEnv · 隔离验证";
        DataPathNote.Text = runtimeConfigError ?? (runtime.IsIsolated
            ? "当前为隔离验证运行：数据目录 " + runtime.DataDir + "，环境键 HKCU\\" + runtime.EnvSubKey + "（不触碰真实用户环境，不广播）。"
            : "新版数据目录：" + runtime.DataDir + "（独立路径；不读取、不迁移、不覆盖旧版 %APPDATA%\\ProxyEnv 配置）。");
        ConnectionTestNote.Text = testTarget != null
            ? (testTarget.IsLoopbackFixture
                ? "当前为隔离回环验证：「测试连接」只向上述 127.0.0.1 本机夹具端点发请求，不访问公网。"
                : "「测试连接」仅在点击时读取当前草稿，分别测试已启用的 HTTP/HTTPS 与 SOCKS 通道：经对应代理访问固定目标 " +
                    ProxyTestTarget.FixedPublicTargetUrl + "（预期 HTTP 204），会把目标域名交给代理，不经 NO_PROXY 绕行、不跟随重定向、不回退直连、不跳过 TLS 证书校验、不写环境或保存配置。取消方式：运行中再点按钮、修改草稿、放弃更改或关闭窗口。")
            : (testTargetError ?? "") + "（正常生产模式不使用隔离回环配置。）";

        LoadDraft(runtimeConfigError != null ? ProxyConfig.Initial : engine.ReloadSaved().SavedConfig);

        // Initial autostart switch state is read-only from the Run key (never writes on startup).
        loading = true;
        AutoStart.IsEnabled = runtimeConfigError == null;
        AutoStart.IsOn = ReadAutoStartOrDefault(false);
        loading = false;
        ShowAutoStartError(null);

        InitializeTray();
        SyncTrayState(force: true);
    }

    private void InitializeIcons()
    {
        string assets = Path.Combine(AppContext.BaseDirectory, "Assets");
        string ico = Path.Combine(assets, "ProxyEnv.ico");
        string png = Path.Combine(assets, "ProxyEnv.png");
        try { if (File.Exists(ico)) AppWindow.SetIcon(ico); } catch { }
        try
        {
            if (File.Exists(png))
                Bar.IconSource = new ImageIconSource
                {
                    ImageSource = new Microsoft.UI.Xaml.Media.Imaging.BitmapImage(new Uri(png))
                };
        }
        catch { }
    }

    private void SetMinimumSize(double scale)
    {
        if (AppWindow.Presenter is OverlappedPresenter presenter)
        {
            var workArea = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
            presenter.PreferredMinimumWidth = (int)(380 * scale);
            presenter.PreferredMinimumHeight = Math.Min(workArea.Height, (int)Math.Ceiling(640 * scale));
        }
    }

    private void ResizeLayout(object sender, SizeChangedEventArgs args)
    {
        bool single = args.NewSize.Width < 760;
        Grid.SetColumnSpan(Editor, single ? 2 : 1);
        Grid.SetRow(RightColumn, single ? 1 : 0);
        Grid.SetColumn(RightColumn, single ? 0 : 1);
        Grid.SetColumnSpan(RightColumn, single ? 2 : 1);
        RightColumn.Margin = new Thickness(0, single ? 8 : 0, 0, 0);
        bool compact = args.NewSize.Width < 680;
        Grid.SetColumnSpan(TestArea, compact ? 2 : 1);
        Grid.SetRow(Actions, compact ? 1 : 0);
        Grid.SetColumn(Actions, compact ? 0 : 1);
        Grid.SetColumnSpan(Actions, compact ? 2 : 1);
        Status.TextAlignment = compact ? TextAlignment.Left : TextAlignment.Right;
        Footer.RowSpacing = compact ? 8 : 0;
        Workspace.Margin = compact ? new Thickness(12) : new Thickness(20, 14, 20, 18);
        Footer.Padding = compact ? new Thickness(12) : new Thickness(20, 16, 20, 16);
        Bar.Subtitle = args.NewSize.Width < 440 ? "" : "2.0";
        SettingsLabel.Visibility = compact ? Visibility.Collapsed : Visibility.Visible;
    }

    private string ThemeName => Theme.SelectedIndex == 1 ? "light" : Theme.SelectedIndex == 2 ? "dark" : "system";

    private void LoadDraft(ProxyConfig c)
    {
        CancelActiveTest(clearResults: true);
        loading = true;
        Power.IsOn = c.Enabled;
        Http.IsOn = c.Http;
        Host.Text = c.HttpAddress.Host;
        Port.Text = c.HttpAddress.Port;
        Socks.IsOn = c.Socks;
        Scheme.SelectedIndex = c.Scheme == "socks5" ? 0 : 1;
        Reuse.IsChecked = c.Reuse;
        SocksHost.Text = c.SocksAddress.Host;
        SocksPort.Text = c.SocksAddress.Port;
        Bypass.Text = c.Bypass;
        Auth.IsChecked = c.Auth;
        Username.Text = c.Username;
        Password.Password = c.Password;
        Theme.SelectedIndex = c.Theme == "light" ? 1 : c.Theme == "dark" ? 2 : 0;
        ApplyThemeSelection(Theme.SelectedIndex);
        AuthPanel.IsExpanded = c.Auth;
        loading = false;
        Refresh();
    }

    private void ApplyThemeSelection(int index)
    {
        Root.RequestedTheme = Preferences.RequestedTheme = index switch
        {
            1 => ElementTheme.Light,
            2 => ElementTheme.Dark,
            _ => ElementTheme.Default
        };
        AppWindow.TitleBar.PreferredTheme = index switch
        {
            1 => TitleBarTheme.Light,
            2 => TitleBarTheme.Dark,
            _ => TitleBarTheme.UseDefaultAppMode
        };
    }

    private ProxyConfig Draft() => new(Power.IsOn, Http.IsOn, new(Host.Text, Port.Text), Socks.IsOn,
        Scheme.SelectedIndex == 0 ? "socks5" : "socks5h", Reuse.IsChecked == true,
        new(SocksHost.Text, SocksPort.Text), Bypass.Text, Auth.IsChecked == true,
        Username.Text, Password.Password, ThemeName);

    private void Changed(object sender, object args)
    {
        if (!loading)
        {
            CancelActiveTest(clearResults: true);
            lastFailed = false;
            Refresh();
        }
    }

    private void AuthSizeChanged(object sender, SizeChangedEventArgs args)
    {
        if (AuthPanel.IsExpanded && args.NewSize.Height > args.PreviousSize.Height)
            AuthPanel.StartBringIntoView();
    }

    private void ShowError(TextBlock label, string message, TextBox field)
    {
        label.Text = message;
        label.Visibility = message == "" ? Visibility.Collapsed : Visibility.Visible;
        field.Style = StyleFor(message == "" ? "Field" : "InvalidField");
        AutomationProperties.SetHelpText(field, message);
        AutomationProperties.SetIsDataValidForForm(field, message == "");
    }

    private void ValidateAddress(Endpoint address, bool needed, TextBox host, TextBlock hostError, TextBox port, TextBlock portError)
    {
        ShowError(hostError, needed && !address.HostValid ? "请输入主机名或 IPv4 地址，不含协议。" : "", host);
        ShowError(portError, needed && !address.PortValid ? "请输入 1–65535" : "", port);
    }

    private Style StyleFor(string key) => (Style)Root.Resources[key];

    private void Refresh()
    {
        var draft = Draft();
        view = engine.Refresh(draft);
        saved = view.SavedConfig;

        bool dirty = !view.HasSavedConfig || draft != saved;
        int writeCount = view.Variables.Count(v => v.WouldWrite);
        bool hasActionableConflict = view.ActionableConflicts.Count > 0;
        bool hasUnsupportedBlock = view.UnsupportedTypeVars.Count > 0;
        bool valid = draft.Valid;
        bool stateBlocked = view.StateCorrupted || view.NeedsRecovery || busy || runtimeConfigError != null;

        Actual.Text = view.ProxyActiveInEnv ? "●  Windows 已设置代理" : "●  Windows 未启用代理";
        Actual.Style = StyleFor(view.ProxyActiveInEnv ? "Success" : "Note");
        Scope.Text = view.Owned ? "当前用户 · 本应用接管中" : "当前用户 · 未由本应用接管";

        SavedInfo.Text = view.ConfigCorrupted ? "已保存配置：文件损坏（保持原样，不静默覆盖）"
            : view.HasSavedConfig ? "已保存配置：" + (saved.Enabled ? "启用" : "停用") + " · HTTP " + saved.HttpAddress.Host + ":" + saved.HttpAddress.Port +
                (dirty ? " · 草稿与已保存配置不同" : " · 草稿与已保存配置一致")
            : "尚未保存新版配置（当前为默认草稿）";
        SavedInfo.Style = StyleFor(view.ConfigCorrupted ? "Warning" : "Note");

        Power.OnContent = "开启";
        Power.OffContent = "关闭";
        PowerHint.Text = view.NeedsRecovery ? "存在未完成的更改，请先点击「立即恢复」；启动本身不会自动修改环境。"
            : !draft.Enabled ? (view.Owned ? "应用停用后恢复仍由本应用控制的变量，保留外部修改与通道配置。" : "停用草稿：应用后保存配置；非本应用接管的变量不会被改动。")
            : dirty ? "总开关与表单只改草稿；点击「应用」后才保存配置并写入环境。"
            : "草稿与已保存配置一致；右侧上方为草稿目标，下方为 Windows 实时只读现值。";

        Http.OnContent = Socks.OnContent = draft.Enabled ? "" : "启用时使用";
        Host.Header = !draft.Http && draft.UsesHttpAddress ? "共享代理地址" : "代理地址";
        Host.IsEnabled = Port.IsEnabled = draft.UsesHttpAddress;
        Scheme.IsEnabled = Reuse.IsEnabled = draft.Socks;
        SocksFields.Visibility = draft.Reuse ? Visibility.Collapsed : Visibility.Visible;
        SocksHost.IsEnabled = SocksPort.IsEnabled = draft.Socks && !draft.Reuse;
        Username.IsEnabled = Password.IsEnabled = draft.Auth;
        AuthState.Text = draft.Auth ? "草稿已启用" : "未启用";

        ValidateAddress(draft.HttpAddress, draft.Enabled && draft.UsesHttpAddress, Host, HostError, Port, PortError);
        ValidateAddress(draft.SocksAddress, draft.Enabled && draft.Socks && !draft.Reuse, SocksHost, SocksHostError, SocksPort, SocksPortError);
        ShowError(BypassError, draft.Enabled && !draft.BypassValid ? "请检查直连地址，使用英文逗号分隔。" : "", Bypass);
        ShowError(AuthError, draft.Enabled && draft.Auth && draft.Username.Length == 0 ? "启用认证时请填写用户名。" : "", Username);
        valid = draft.Valid;

        Variables.ItemsSource = view.Variables
            .Select(v => new Variable(v.Name, v.TargetDisplay, v.WouldWrite, StyleFor(v.WouldWrite ? "ChangedValue" : "Value"), "· 将写入"))
            .ToArray();
        Summary.Visibility = dirty || writeCount > 0 || hasActionableConflict || view.ConfigCorrupted ? Visibility.Visible : Visibility.Collapsed;
        Changes.Style = StyleFor(!valid || view.StateCorrupted ? "Error" : "Accent");
        Changes.Text = !valid ? "配置有误" : view.StateCorrupted ? "状态受阻" : hasActionableConflict ? "外部冲突待处理" : writeCount > 0 ? $"{writeCount} 项将写入" : dirty ? "配置待保存" : "无变更";
        PreviewTitle.Text = draft.Enabled ? "草稿将写入（已脱敏）" : "停用后目标（恢复/保留）";
        PreviewHelp.Text = draft.Auth
            ? "认证信息点击应用才写入并 DPAPI 加密保存；认证 URL 写入环境后同用户进程仍可读。"
            : "上方为草稿目标（不改动项保持原状）；外部现值不会自动填入草稿。";

        CurrentVariables.ItemsSource = view.Variables.Select(v =>
        {
            string badge = v.ExternallyChanged ? "外部变更（已保留）" : v.ManagedByUs ? "本应用接管" : "未接管";
            return new CurrentVariableRow(v.Name, $"· {v.KindLabel} · {badge}", v.CurrentDisplay);
        }).ToArray();

        UpdateTestControls(draft);
        Discard.IsEnabled = runtimeConfigError == null && !busy && (draft != saved || !view.HasSavedConfig);
        Apply.IsEnabled = runtimeConfigError == null && !busy && valid && !stateBlocked && !hasUnsupportedBlock &&
            (dirty || writeCount > 0 || hasActionableConflict);
        Apply.Content = lastFailed ? "重试应用" : !draft.Enabled ? (view.Owned ? "应用停用" : "保存停用配置") : !view.Owned ? "应用启用" : "应用更改";
        Status.Style = StyleFor(!valid || stateBlocked ? "Error" : dirty || writeCount > 0 || hasActionableConflict ? "Warning" : "Note");
        Status.Text = runtimeConfigError != null ? "隔离参数无效，已锁定写入" : !valid ? "请修正草稿配置" : view.StateCorrupted ? "请先处理上方状态提示"
            : view.NeedsRecovery ? "请先完成恢复" : dirty ? "草稿尚未保存/应用" : writeCount > 0 ? "环境变量有差异待写入"
            : hasActionableConflict ? "有外部修改待处理（点应用选择方式）" : "";

        UpdateStateBanner();
        SyncTrayState();
    }

    private void UpdateStateBanner()
    {
        if (view == null) return;
        RecoverButton.Visibility = view.NeedsRecovery ? Visibility.Visible : Visibility.Collapsed;
        ResetStateButton.Visibility = view.StateCorrupted ? Visibility.Visible : Visibility.Collapsed;

        if (runtimeConfigError != null)
        {
            Banner.Severity = InfoBarSeverity.Error;
            Banner.Message = runtimeConfigError;
            Banner.IsOpen = true;
            BannerGroup.Visibility = Visibility.Visible;
            return;
        }
        if (view.StateCorrupted)
        {
            Banner.Severity = InfoBarSeverity.Error;
            Banner.Message = view.StateWarning ?? "环境状态异常。";
            Banner.IsOpen = true;
        }
        else if (view.NeedsRecovery)
        {
            Banner.Severity = InfoBarSeverity.Warning;
            Banner.Message = "存在未完成或未完整回滚的更改，恢复信息已保留。为保护现场，启动与预览均未改动环境；请点击「立即恢复」完成回滚。";
            Banner.IsOpen = true;
        }
        else if (view.ConfigCorrupted)
        {
            Banner.Severity = InfoBarSeverity.Warning;
            Banner.Message = view.ConfigWarning ?? "配置文件损坏。";
            Banner.IsOpen = true;
        }
        else if (view.HasExternalChanges || view.ActionableConflicts.Count > 0)
        {
            string names = view.ActionableConflicts.Count > 0
                ? string.Join("、", view.ActionableConflicts)
                : string.Join("、", view.Variables.Where(v => v.ExternallyChanged).Select(v => v.Name));
            Banner.Severity = InfoBarSeverity.Warning;
            Banner.Message = "以下接管变量被外部修改：" + names + "。可点击「应用」选择覆盖或保留；停用会保留外部修改并恢复其余仍由本应用控制的变量。";
            Banner.IsOpen = true;
        }
        else if (view.UnsupportedTypeVars.Count > 0)
        {
            Banner.Severity = InfoBarSeverity.Error;
            Banner.Message = "以下变量不是字符串类型（" + string.Join("、", view.UnsupportedTypeVars) + "），启用/更新已阻止。可将总开关关闭后点「应用停用」：外部非字符串值会被保留，其余仍由本应用控制的变量会恢复原值。";
            Banner.IsOpen = true;
        }
        else Banner.IsOpen = false;

        BannerGroup.Visibility = Banner.IsOpen || RecoverButton.Visibility == Visibility.Visible || ResetStateButton.Visibility == Visibility.Visible
            ? Visibility.Visible : Visibility.Collapsed;
    }

    private void ShowBanner(InfoBarSeverity severity, string message)
    {
        Banner.Severity = severity;
        Banner.Message = message;
        Banner.IsOpen = true;
        BannerGroup.Visibility = Visibility.Visible;
    }

    private void DiscardChanges(object sender, RoutedEventArgs args)
    {
        if (busy) return;
        lastFailed = false;
        // Explicit discard adopts the latest saved config AND write baseline from one stable mutex read.
        LoadDraft(engine.ReloadSaved().SavedConfig);
        Status.Text = view?.HasSavedConfig == true ? "已放弃草稿修改并重新加载已保存配置。" : "已恢复为默认草稿（尚未保存配置）。";
    }

    private void RefreshExternalClick(object sender, RoutedEventArgs args)
    {
        if (busy) return;
        Refresh();
        Status.Text = "已只读刷新 Windows 当前变量。";
    }

    private async void ApplyChanges(object sender, RoutedEventArgs args)
    {
        if (busy || DialogOpen || windowClosed || exiting) return;
        CancelActiveTest(clearResults: true);
        busy = true;
        lastFailed = false;
        Refresh();

        ApplyFlowOutcome outcome;
        try { outcome = await RunApplyFlowAsync(Draft(), isTrayToggle: false); }
        catch
        {
            outcome = new ApplyFlowOutcome(null, "应用未完成，请检查当前状态与恢复提示后重试。", "Error", true,
                "应用过程出现异常，已中止后续操作；请检查环境变量与恢复提示。", InfoBarSeverity.Error);
        }

        busy = false;
        if (windowClosed || exiting) return;
        lastFailed = outcome.LastFailed;
        Refresh();
        if (outcome.StatusStyleKey != null) Status.Style = StyleFor(outcome.StatusStyleKey);
        if (outcome.StatusText != null) Status.Text = outcome.StatusText;
        if (outcome.BannerText != null) ShowBanner(outcome.BannerSeverity, outcome.BannerText);
        SyncTrayState(force: true);
    }

    private sealed record ApplyFlowOutcome(
        ApplyResult? Result,
        string? StatusText,
        string? StatusStyleKey,
        bool LastFailed,
        string? BannerText = null,
        InfoBarSeverity BannerSeverity = InfoBarSeverity.Informational);

    // Shared Apply + conflict/concurrent confirmation flow for the main Apply button and tray toggle.
    // Caller owns busy=true; UI is never touched when windowClosed/exiting after an awaited dialog.
    private async Task<ApplyFlowOutcome> RunApplyFlowAsync(ProxyConfig applyDraft, bool isTrayToggle)
    {
        bool confirmConfigBackup = false;
        if (view?.ConfigCorrupted == true)
        {
            ShowAndActivateWindowIfHidden();
            var confirm = await ShowDialog("配置文件损坏",
                "config.json 无法解析或凭据无法解密。继续应用会先将原文件原样备份为 config.json.corrupt-时间.bak，再保存新配置。是否继续？",
                "备份并应用");
            if (windowClosed || exiting || confirm != ContentDialogResult.Primary)
                return new ApplyFlowOutcome(null, null, null, false);
            confirmConfigBackup = true;
        }

        ConflictMode mode = ConflictMode.Fail;
        ConflictToken? confirmedToken = null;
        while (true)
        {
            if (windowClosed || exiting) return new ApplyFlowOutcome(null, null, null, false);
            var result = engine.Apply(applyDraft, mode, confirmConfigBackup, confirmedConflict: confirmedToken);
            if (result.Status == ApplyStatus.Conflict)
            {
                if (result.Token == null || result.Token.Items.Count == 0)
                    return new ApplyFlowOutcome(null, "外部冲突已变化或消失，本次未写入。请查看最新现值。", "Note", false);
                // Bind confirmation to this exact conflict set and per-variable external values.
                confirmedToken = result.Token;
                string names = string.Join("、", confirmedToken.Items.Select(i => i.Name));
                ShowAndActivateWindowIfHidden();
                var choice = await ShowDialog("接管变量存在外部修改",
                    "本次确认仅对应变量：" + names + "。\n" + result.Message +
                    "\n\n「保留外部值」：跳过这些变量且不再接管（以后停用也不动它们）。\n「覆盖外部修改」：用草稿目标覆盖，首次接管的原快照不变。\n（若确认期间变量集合或数值再变，会要求重新确认，绝不覆盖未确认值。）",
                    "保留外部值", "覆盖外部修改");
                if (windowClosed || exiting) return new ApplyFlowOutcome(null, null, null, false);
                if (choice == ContentDialogResult.Primary) mode = ConflictMode.KeepExternal;
                else if (choice == ContentDialogResult.Secondary) mode = ConflictMode.Overwrite;
                else
                    return new ApplyFlowOutcome(null, "已取消应用，环境变量未改动。", "Note", false);
                continue;
            }
            if (result.Status == ApplyStatus.ConcurrentModified)
            {
                ShowAndActivateWindowIfHidden();
                var reload = await ShowDialog("其他实例已修改状态", result.Message + "\n是否重新加载最新保存配置与状态？", "重新加载");
                if (windowClosed || exiting) return new ApplyFlowOutcome(null, null, null, false);
                if (reload == ContentDialogResult.Primary)
                {
                    LoadDraft(engine.ReloadSaved().SavedConfig);
                    return new ApplyFlowOutcome(result, "已重新加载最新保存配置与修订基准；请确认草稿后再点击应用。", "Note", false);
                }
                return new ApplyFlowOutcome(result, "已取消覆盖，环境未改动。", "Warning", true,
                    result.Message, InfoBarSeverity.Warning);
            }

            bool isLastFailed = !result.IsSuccess;
            string styleKey = result.IsSuccess ? "Success" : result.RolledBack ? "Warning" : "Error";
            string text = result.IsSuccess
                ? isTrayToggle
                    ? (applyDraft.Enabled ? "已从托盘启用代理并保存" : "已从托盘停用代理并保存")
                    : (applyDraft.Enabled ? "已应用并保存" : "已处理停用配置")
                : (result.RolledBack ? "失败 · 已回滚" : "未生效") + (isTrayToggle ? "：" + result.Message : "");
            string? banner = null;
            InfoBarSeverity severity = InfoBarSeverity.Informational;
            if (!result.IsSuccess || result.EnvMutations > 0 || result.Message.Contains("保留") || result.Message.Contains("备份"))
            {
                banner = result.Message;
                severity = result.IsSuccess ? InfoBarSeverity.Success : result.RolledBack ? InfoBarSeverity.Warning : InfoBarSeverity.Error;
            }
            return new ApplyFlowOutcome(result, text, styleKey, isLastFailed, banner, severity);
        }
    }

    private void ShowAndActivateWindowIfHidden()
    {
        if (!AppWindow.IsVisible) ShowAndActivateWindow();
    }

    private void RecoverPendingClick(object sender, RoutedEventArgs args)
    {
        if (busy) return;
        busy = true;
        Refresh();
        var result = engine.RecoverPending();
        lastFailed = !result.IsSuccess;
        busy = false;
        if (result.IsSuccess) LoadDraft(engine.ReloadSaved().SavedConfig);
        else Refresh();
        Status.Style = StyleFor(result.IsSuccess ? "Success" : "Error");
        Status.Text = result.IsSuccess ? "恢复完成" : "恢复未完成";
        ShowBanner(result.IsSuccess ? InfoBarSeverity.Success : InfoBarSeverity.Error, result.Message);
    }

    private async void ResetStateClick(object sender, RoutedEventArgs args)
    {
        if (busy) return;
        var confirm = await ShowDialog("备份损坏的状态文件？",
            "损坏的 state.json 将被重命名为 state.json.corrupt-时间.bak 保留，不会删除。Windows 环境变量完全不会被修改；之后不再追踪旧接管关系，下次启用按当前环境重新快照。",
            "备份并重建");
        if (confirm != ContentDialogResult.Primary || windowClosed || exiting) return;

        busy = true;
        Refresh();
        var result = engine.BackupAndResetCorruptedState();
        lastFailed = !result.IsSuccess;
        busy = false;
        LoadDraft(engine.ReloadSaved().SavedConfig);
        Status.Style = StyleFor(result.IsSuccess ? "Success" : "Error");
        Status.Text = result.IsSuccess ? "状态文件已备份重建" : "备份失败";
        ShowBanner(result.IsSuccess ? InfoBarSeverity.Warning : InfoBarSeverity.Error, result.Message);
    }

    private async System.Threading.Tasks.Task<ContentDialogResult> ShowDialog(string title, string message, string primary, string? secondary = null)
    {
        if (windowClosed || exiting || activeDialog != null || preferencesOpen)
            return ContentDialogResult.None;
        var text = new TextBlock { Text = message, TextWrapping = TextWrapping.Wrap };
        var dialog = new ContentDialog
        {
            Title = title,
            Content = text,
            PrimaryButtonText = primary,
            CloseButtonText = "取消",
            DefaultButton = ContentDialogButton.Primary,
            XamlRoot = Root.XamlRoot
        };
        if (!string.IsNullOrEmpty(secondary)) dialog.SecondaryButtonText = secondary;
        activeDialog = dialog;
        SyncTrayState();
        try { return await dialog.ShowAsync(); }
        finally
        {
            if (ReferenceEquals(activeDialog, dialog)) activeDialog = null;
            if (!windowClosed && !exiting) SyncTrayState();
        }
    }

    private void UpdateTestControls(ProxyConfig draft)
    {
        bool canStart = runtimeConfigError == null && testTarget != null && !busy && ProxyTester.CanRunTest(draft);
        if (testRunning)
        {
            Test.IsEnabled = runtimeConfigError == null;
            TestLabel.Text = "取消测试";
            AutomationProperties.SetName(Test, "取消测试");
        }
        else
        {
            Test.IsEnabled = canStart;
            TestLabel.Text = "测试连接";
            AutomationProperties.SetName(Test, "测试连接");
        }

        TestTargetNote.Text = testTarget != null
            ? testTarget.DescribeForUi(runtime.IsIsolated) + " · 仅点击时经代理测试，不写环境"
            : "当前环境未启用测试连接";

        if (testTargetError != null && !testRunning)
        {
            TestResult.Text = testTargetError;
            TestResult.Style = StyleFor("Warning");
        }
        else if (!testRunning && !hasTestResults && !testJustCanceled)
        {
            TestResult.Text = testTarget == null ? "测试连接不可用" : "测试连接：按点击时草稿分别测试已启用通道";
            TestResult.Style = StyleFor("Note");
        }

        string help = testTargetError ?? (testRunning ? "点击取消正在进行的测试" : canStart
            ? "按当前草稿测试已启用通道；只发起网络连接，不写入环境变量、不保存配置、不回退直连"
            : !draft.Enabled ? "请先开启总开关草稿并启用至少一个要测试的通道（测试本身不写入环境）" : "请修正已启用通道的地址、端口或认证用户名后再测试");
        ToolTipService.SetToolTip(Test, help);
        AutomationProperties.SetHelpText(Test, help);
    }

    private void CancelActiveTest(bool clearResults)
    {
        testGeneration++; // invalidate any in-flight continuation so it cannot write back stale results
        try { activeTestCts?.Cancel(); } catch { }
        activeTestCts = null;
        bool wasRunning = testRunning;
        testRunning = false;
        testJustCanceled = false;
        if (clearResults)
        {
            hasTestResults = false;
            HttpTestResult.Visibility = Visibility.Collapsed;
            SocksTestResult.Visibility = Visibility.Collapsed;
            if (wasRunning)
            {
                testJustCanceled = true;
                TestResult.Text = "测试已取消（草稿或状态已变更）。";
                TestResult.Style = StyleFor("Note");
            }
        }
    }

    private async void TestButtonClick(object sender, RoutedEventArgs args)
    {
        if (testRunning)
        {
            CancelActiveTest(clearResults: false);
            testJustCanceled = true;
            TestResult.Text = "已取消本次测试。";
            TestResult.Style = StyleFor("Note");
            Refresh();
            return;
        }

        var draft = Draft(); // exact draft snapshot at click time; never reads saved config or system env
        if (runtimeConfigError != null || testTarget == null || !ProxyTester.CanRunTest(draft) || busy) return;

        CancelActiveTest(clearResults: true);
        int gen = testGeneration; // CancelActiveTest incremented it; use it as this run's generation
        var cts = new CancellationTokenSource();
        activeTestCts = cts;
        testRunning = true;

        var channels = ProxyTester.EnabledChannels(draft);
        bool hasHttp = channels.Contains(ProxyTestChannel.Http);
        bool hasSocks = channels.Contains(ProxyTestChannel.Socks);
        HttpTestResult.Visibility = hasHttp ? Visibility.Visible : Visibility.Collapsed;
        SocksTestResult.Visibility = hasSocks ? Visibility.Visible : Visibility.Collapsed;
        HttpTestResult.Style = StyleFor("Note");
        SocksTestResult.Style = StyleFor("Note");
        HttpTestResult.Text = "HTTP/HTTPS：正在通过草稿代理测试目标…";
        SocksTestResult.Text = "SOCKS：正在通过草稿代理测试目标…";
        TestResult.Text = "正在测试（目标见下方说明；不修改环境与配置）…";
        TestResult.Style = StyleFor("Note");
        Refresh();

        IReadOnlyList<ChannelTestResult> results;
        try { results = await proxyTester.RunAsync(draft, testTarget, cts.Token); }
        catch (OperationCanceledException) { results = Array.Empty<ChannelTestResult>(); }
        catch { results = Array.Empty<ChannelTestResult>(); }

        // Never write back results from superseded/canceled/closed runs.
        if (windowClosed || gen != testGeneration || !ReferenceEquals(activeTestCts, cts))
        {
            cts.Dispose();
            return;
        }

        activeTestCts = null;
        testRunning = false;
        cts.Dispose();

        if (results.Count == 0)
        {
            hasTestResults = false;
            HttpTestResult.Visibility = Visibility.Collapsed;
            SocksTestResult.Visibility = Visibility.Collapsed;
            TestResult.Text = "测试已取消，未返回结果。";
            TestResult.Style = StyleFor("Note");
            Refresh();
            return;
        }

        foreach (var r in results)
        {
            TextBlock targetBlock = r.Channel == ProxyTestChannel.Http ? HttpTestResult : SocksTestResult;
            targetBlock.Text = r.ChannelLabel + "：" + r.Summary;
            targetBlock.Style = StyleFor(r.Success ? "Success" : r.FailureKind == ProxyTestFailureKind.Cancelled ? "Note" : "Error");
            targetBlock.Visibility = Visibility.Visible;
        }

        int okCount = results.Count(r => r.Success);
        hasTestResults = true;
        TestResult.Text = okCount == results.Count
            ? $"测试完成：{okCount}/{results.Count} 个通道通过（按草稿测试，未写入环境）"
            : okCount > 0
                ? $"测试完成：{okCount}/{results.Count} 个通道通过，其余未通过（未回退直连）"
                : "测试完成：已测通道未通过（未回退直连，未写环境）";
        TestResult.Style = StyleFor(okCount == results.Count ? "Success" : "Warning");
        Refresh();
    }

    private async void ShowSettings(object sender, RoutedEventArgs args)
    {
        if (windowClosed || exiting || preferencesOpen || activeDialog != null) return;
        preferencesOpen = true;
        Preferences.XamlRoot = Root.XamlRoot;
        SyncTrayState(force: true);
        try { await Preferences.ShowAsync(); }
        finally { preferencesOpen = false; }
        if (!windowClosed && !exiting)
        {
            Refresh();
            SyncTrayState(force: true);
        }
    }

    private void ThemeChanged(object sender, SelectionChangedEventArgs args)
    {
        if (loading) return;
        ApplyThemeSelection(Theme.SelectedIndex);
        Refresh();
    }

    // --- Autostart (explicit opt-in/out via StartupRegistration; startup only reads) ---

    private bool ReadAutoStartOrDefault(bool fallback)
    {
        try { return startupRegistration.ReadEnabled(); }
        catch { return fallback; }
    }

    private static string SanitizeStartupError(Exception ex, string fallback) =>
        ex is InvalidOperationException && !string.IsNullOrWhiteSpace(ex.Message) ? ex.Message : fallback;

    private void ShowAutoStartError(string? message)
    {
        bool has = !string.IsNullOrWhiteSpace(message);
        AutoStartError.Text = has ? message! : "";
        AutoStartError.Visibility = has ? Visibility.Visible : Visibility.Collapsed;
    }

    private void AutoStartToggled(object sender, RoutedEventArgs args)
    {
        if (loading) return;
        if (runtimeConfigError != null || !AutoStart.IsEnabled)
        {
            loading = true;
            AutoStart.IsOn = ReadAutoStartOrDefault(AutoStart.IsOn);
            loading = false;
            return;
        }

        bool want = AutoStart.IsOn;
        try
        {
            startupRegistration.SetEnabled(want);
            bool actual = ReadAutoStartOrDefault(want);
            loading = true;
            AutoStart.IsOn = actual;
            loading = false;
            ShowAutoStartError(null);
            Status.Style = StyleFor("Success");
            Status.Text = actual
                ? "已开启开机自启（登录后以 --startup 静默启动到托盘，启动只读）。"
                : "已关闭开机自启。";
        }
        catch (Exception ex)
        {
            string message = SanitizeStartupError(ex, "保存开机自启设置失败，请稍后重试。");
            loading = true;
            AutoStart.IsOn = ReadAutoStartOrDefault(!want);
            loading = false;
            ShowAutoStartError(message);
            Status.Style = StyleFor("Error");
            Status.Text = message;
        }
    }

    // --- Tray, close-to-tray, window restore/exit lifecycle ---

    private void InitializeTray()
    {
        if (!trayFeatureEnabled) return;
        try
        {
            nint hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
            var t = new TrayIcon(hwnd, OpenFromTray, ToggleFromTray, ExitFromTray);
            t.AvailabilityChanged += OnTrayAvailabilityChanged;
            tray = t;
        }
        catch
        {
            tray = null;
        }
    }

    private void OnAppWindowClosing(AppWindow sender, AppWindowClosingEventArgs args)
    {
        if (exiting || windowClosed || !trayFeatureEnabled) return;
        // Only hide when the tray icon is actually registered in the shell; otherwise let window close normally.
        if (tray?.IsAvailable == true)
        {
            args.Cancel = true;
            HideWindowToTray();
        }
    }

    private void HideWindowToTray()
    {
        // Keep draft untouched; cancel in-flight network test and close any modal dialog as user-cancel so
        // a hidden window never hosts an invisible blocking dialog or keeps making background requests.
        CancelActiveTest(clearResults: true);
        CloseOpenDialogs();
        AppWindow.Hide();
        SyncTrayState(force: true);
    }

    private void CloseOpenDialogs()
    {
        try { activeDialog?.Hide(); } catch { }
        try { if (preferencesOpen) Preferences.Hide(); } catch { }
    }

    internal bool HideToTrayOnStartupIfAvailable()
    {
        if (!trayFeatureEnabled || windowClosed || exiting || tray?.IsAvailable != true) return false;
        AppWindow.Hide();
        SyncTrayState(force: true);
        return !AppWindow.IsVisible;
    }

    private void OpenFromTray() => ShowAndActivateWindow();

    internal void ShowAndActivateWindow()
    {
        if (windowClosed || exiting) return;
        try
        {
            if (AppWindow.Presenter is OverlappedPresenter presenter && presenter.State == OverlappedPresenterState.Minimized)
                presenter.Restore();
            AppWindow.Show(true);
            Activate();
            if (!AppWindow.IsVisible) AppWindow.Show();
        }
        catch
        {
            try { AppWindow.Show(); } catch { }
        }
        SyncTrayState(force: true);
    }

    private void OnTrayAvailabilityChanged(bool available)
    {
        DispatcherQueue.TryEnqueue(() =>
        {
            if (windowClosed || exiting) return;
            SyncTrayState(force: true);
            // Explorer restart or shell loss must never leave a hidden window unreachable.
            if (!available && trayFeatureEnabled && !AppWindow.IsVisible)
                ShowAndActivateWindow();
        });
    }

    private void ExitFromTray()
    {
        if (exiting || windowClosed) return;
        exiting = true;
        CancelActiveTest(clearResults: false);
        CloseOpenDialogs();
        try { tray?.Dispose(); } catch { }
        tray = null;
        try { Close(); } catch { }
        try { Application.Current.Exit(); } catch { }
    }

    private void SyncTrayState(bool force = false)
    {
        var t = tray;
        if (t == null || !trayFeatureEnabled || windowClosed || exiting) return;
        var v = view;
        // Reliable saved/taken-over state (never default Initial.Enabled before any save, never external *_PROXY vars).
        bool enabledState = v != null && v.HasSavedConfig && v.SavedConfig.Enabled;
        bool canToggle = v != null
            && !busy && !DialogOpen && !windowClosed && !exiting
            && runtimeConfigError == null
            && !v.StateCorrupted && !v.NeedsRecovery
            && (!v.HasSavedConfig || Draft() == v.SavedConfig);
        if (!force && lastTrayEnabled == enabledState && lastTrayCanToggle == canToggle) return;
        try
        {
            t.SetState(enabledState, canToggle);
            lastTrayEnabled = enabledState;
            lastTrayCanToggle = canToggle;
        }
        catch { }
    }

    private void SetLifecycleStatus(string styleKey, string text, bool withBanner = false)
    {
        if (windowClosed || exiting) return;
        Status.Style = StyleFor(styleKey);
        Status.Text = text;
        if (withBanner)
            ShowBanner(styleKey == "Error" ? InfoBarSeverity.Error : InfoBarSeverity.Warning, text);
        SyncTrayState(force: true);
    }

    private async void ToggleFromTray()
    {
        if (!trayFeatureEnabled || windowClosed || exiting || busy || DialogOpen) return;

        ProxyConfig target;
        try
        {
            if (runtimeConfigError != null)
            {
                Refresh();
                ShowAndActivateWindow();
                SetLifecycleStatus("Error", "隔离参数无效，托盘启停已锁定。");
                return;
            }

            // Authoritative disk read + baseline from one mutex read; never act on stale view.HasSavedConfig.
            var fresh = engine.ReloadSaved();
            if (fresh.ConfigCorrupted || !fresh.HasSavedConfig || fresh.StateCorrupted || fresh.NeedsRecovery)
            {
                Refresh(); // updates view/canToggle only; form draft is never reset here
                ShowAndActivateWindow();
                if (fresh.ConfigCorrupted)
                    SetLifecycleStatus("Error", "已保存配置文件损坏：请在主窗口查看提示并确认处理后再切换，托盘本次未做任何写入。", withBanner: true);
                else if (!fresh.HasSavedConfig)
                    SetLifecycleStatus("Warning", "尚未保存配置：请先确认配置并点击「应用更改」后，再从托盘切换启停。", withBanner: true);
                else if (fresh.StateCorrupted)
                    SetLifecycleStatus("Error", "环境状态异常：请先处理窗口上方提示后再切换。", withBanner: true);
                else
                    SetLifecycleStatus("Warning", "存在未完成的更改：请先点击「立即恢复」完成回滚后再切换。", withBanner: true);
                return;
            }

            if (Draft() != fresh.SavedConfig)
            {
                // Draft differs from fresh saved config (local edits and/or external config change): refuse & preserve draft.
                Refresh();
                ShowAndActivateWindow();
                SetLifecycleStatus("Warning", "草稿与已保存配置不同（含未保存修改或配置已外部变更），托盘切换已停用；请在主窗口应用或放弃更改。");
                return;
            }
            target = fresh.SavedConfig with { Enabled = !fresh.SavedConfig.Enabled };
        }
        catch
        {
            ShowAndActivateWindow();
            SetLifecycleStatus("Error", "读取已保存配置失败，本次未执行托盘切换。");
            return;
        }

        CancelActiveTest(clearResults: true);
        busy = true;
        lastFailed = false;
        Refresh();

        ApplyFlowOutcome? outcome = null;
        try { outcome = await RunApplyFlowAsync(target, isTrayToggle: true); }
        catch
        {
            outcome = new ApplyFlowOutcome(null, "托盘切换未完成，请打开窗口检查状态后重试。", "Error", true,
                "托盘切换出现异常，请检查当前状态与恢复提示。", InfoBarSeverity.Error);
        }

        busy = false;
        if (windowClosed || exiting) return;

        // Draft was clean against fresh saved config before tray apply; align form fields with new saved config on success.
        if (outcome.Result?.IsSuccess == true)
            LoadDraft(engine.ReloadSaved().SavedConfig);
        lastFailed = outcome.LastFailed;
        Refresh();
        if (outcome.StatusStyleKey != null) Status.Style = StyleFor(outcome.StatusStyleKey);
        if (outcome.StatusText != null) Status.Text = outcome.StatusText;
        if (outcome.BannerText != null) ShowBanner(outcome.BannerSeverity, outcome.BannerText);
        if (outcome.LastFailed || (outcome.Result != null && !outcome.Result.IsSuccess))
            ShowAndActivateWindowIfHidden(); // failure has status/banner prompt: surface main window so user can see it
        SyncTrayState(force: true);
    }
}
