using Microsoft.Win32;
using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Diagnostics;
using System.Net.Http;
using System.Runtime.CompilerServices;
using System.Windows.Input;
using System.Windows.Threading;

namespace NoDrive.Desktop;

internal sealed class MainViewModel : INotifyPropertyChanged, IAsyncDisposable
{
    private readonly Dispatcher dispatcher;
    private readonly AsyncRelayCommand toggleSyncCommand;
    private SyncService? syncService;
    private string serverUrl = "http://localhost:1325";
    private string syncFolder = "";
    private string status = "Loading settings...";
    private bool isRunning;
    private bool startSyncAutomatically;
    private bool startWithWindows;
    private bool rememberPassword;
    private bool initialized;
    private int selectedPage;
    private DateTimeOffset? lastSync;

    public MainViewModel(Dispatcher dispatcher)
    {
        this.dispatcher = dispatcher;
        toggleSyncCommand = new AsyncRelayCommand(ToggleSyncAsync, () => initialized, LogException);
        BrowseCommand = new RelayCommand(Browse, () => !isRunning);
        TestConnectionCommand = new AsyncRelayCommand(TestConnectionAsync, () => initialized, LogException);
        RetryCommand = new AsyncRelayCommand(RetryAsync, () => initialized, LogException);
        OpenSyncFolderCommand = new RelayCommand(OpenSyncFolder);
        OpenLogCommand = new RelayCommand(OpenLog);
        Initialization = LoadAsync();
    }

    public event PropertyChangedEventHandler? PropertyChanged;
    public ObservableCollection<ActivityEntry> ActivityEntries { get; } = [];
    public ObservableCollection<ActivityEntry> FailedEntries { get; } = [];
    public ObservableCollection<ActivityEntry> ConflictEntries { get; } = [];
    public ICommand ToggleSyncCommand => toggleSyncCommand;
    public ICommand BrowseCommand { get; }
    public ICommand TestConnectionCommand { get; }
    public ICommand RetryCommand { get; }
    public ICommand OpenSyncFolderCommand { get; }
    public ICommand OpenLogCommand { get; }
    public Task Initialization { get; }
    public string Password { get; set; } = "";
    public bool IsRunning
    {
        get => isRunning;
        private set
        {
            if (!SetField(ref isRunning, value)) return;
            OnPropertyChanged(nameof(ToggleSyncLabel));
        }
    }
    public string ToggleSyncLabel => IsRunning ? "Pause sync" : "Resume sync";
    public bool CanStartFromTray => initialized && !isRunning && !string.IsNullOrWhiteSpace(Password);
    public int SelectedPage { get => selectedPage; set => SetField(ref selectedPage, value); }
    public string LastSyncText => lastSync is null ? "Not synced yet" : lastSync.Value.ToLocalTime().ToString("dd MMM yyyy, HH:mm:ss");
    public int ActivityCount => ActivityEntries.Count;
    public int FailedCount => FailedEntries.Count;
    public int ConflictCount => ConflictEntries.Count;

    public string ServerUrl { get => serverUrl; set => SetField(ref serverUrl, value); }
    public string SyncFolder { get => syncFolder; set => SetField(ref syncFolder, value); }
    public string Status { get => status; private set => SetField(ref status, value); }
    public bool StartSyncAutomatically { get => startSyncAutomatically; set => SetField(ref startSyncAutomatically, value); }
    public bool RememberPassword
    {
        get => rememberPassword;
        set
        {
            SetField(ref rememberPassword, value);
            if (!value) CredentialStore.Delete();
        }
    }

    public bool StartWithWindows
    {
        get => startWithWindows;
        set
        {
            if (startWithWindows == value) return;
            try
            {
                WindowsStartup.SetEnabled(value);
                SetField(ref startWithWindows, value);
                _ = SaveCurrentSettingsAsync();
                _ = LogAsync(value ? "Windows sign-in startup enabled." : "Windows sign-in startup disabled.");
            }
            catch (Exception exception)
            {
                ReportError("Could not update Windows startup", exception);
                OnPropertyChanged();
            }
        }
    }

    private async Task LoadAsync()
    {
        ClientSettings settings = await SettingsStore.LoadAsync();
        ServerUrl = settings.ServerUrl;
        SyncFolder = settings.SyncFolder;
        StartSyncAutomatically = true;
        startWithWindows = true;
        WindowsStartup.SetEnabled(true);
        OnPropertyChanged(nameof(StartWithWindows));
        Password = CredentialStore.Load() ?? "";
        rememberPassword = Password.Length > 0;
        OnPropertyChanged(nameof(RememberPassword));
        initialized = true;
        Status = "Paused";
        RaiseCommandStates();
        await LogAsync("Ready. Log file: " + SettingsStore.LogPath);
        await SaveCurrentSettingsAsync();

        if (Password.Length > 0) await StartFromTrayAsync();
        else await LogAsync("Enter the password once, then NoDrive will sync automatically.");
    }

    private void Browse()
    {
        Microsoft.Win32.OpenFolderDialog dialog = new()
        {
            Title = "Choose a NoDrive sync folder",
            Multiselect = false,
            InitialDirectory = Directory.Exists(SyncFolder) ? SyncFolder : null
        };
        if (dialog.ShowDialog() == true) SyncFolder = dialog.FolderName;
    }

    private void OpenSyncFolder()
    {
        string folder = Path.GetFullPath(SyncFolder);
        Directory.CreateDirectory(folder);
        Process.Start(new ProcessStartInfo("explorer.exe", $"\"{folder}\"") { UseShellExecute = true });
    }

    private static void OpenLog()
    {
        if (!File.Exists(SettingsStore.LogPath)) File.WriteAllText(SettingsStore.LogPath, "");
        Process.Start(new ProcessStartInfo(SettingsStore.LogPath) { UseShellExecute = true });
    }

    private async Task TestConnectionAsync()
    {
        if (!Uri.TryCreate(ServerUrl.TrimEnd('/'), UriKind.Absolute, out Uri? server))
            throw new InvalidOperationException("Server URL is invalid.");
        using HttpClient client = new() { Timeout = TimeSpan.FromSeconds(10) };
        using HttpResponseMessage response = await client.GetAsync(new Uri(server, "/api/health"));
        response.EnsureSuccessStatusCode();
        await LogAsync("Connection test succeeded.");
    }

    private async Task RetryAsync()
    {
        if (IsRunning) Pause();
        await StartCoreAsync(true);
    }

    private async Task ToggleSyncAsync()
    {
        if (IsRunning) Pause();
        else await StartCoreAsync(true);
    }

    internal async Task StartFromTrayAsync()
    {
        try { await StartCoreAsync(false); }
        catch (Exception exception) { LogException(exception); }
    }

    private async Task StartCoreAsync(bool persist)
    {
        if (IsRunning) return;
        if (string.IsNullOrWhiteSpace(Password)) throw new InvalidOperationException("Enter the server password.");
        if (!Uri.TryCreate(ServerUrl.TrimEnd('/'), UriKind.Absolute, out Uri? server) ||
            (server.Scheme != Uri.UriSchemeHttp && server.Scheme != Uri.UriSchemeHttps))
            throw new InvalidOperationException("Server URL must be an absolute HTTP or HTTPS URL.");

        string folder = Path.GetFullPath(SyncFolder);
        Directory.CreateDirectory(folder);
        ServerUrl = server.ToString().TrimEnd('/');
        SyncFolder = folder;
        if (persist)
        {
            RememberPassword = true;
            StartSyncAutomatically = true;
            CredentialStore.Save(Password);
            await SaveCurrentSettingsAsync();
        }

        IsRunning = true;
        RaiseCommandStates();
        Status = "Connecting...";
        syncService = new SyncService(server, folder, Password, LogAsync);
        try
        {
            await syncService.StartAsync();
            Status = "Syncing";
            lastSync = DateTimeOffset.Now;
            OnPropertyChanged(nameof(LastSyncText));
        }
        catch
        {
            await syncService.DisposeAsync();
            syncService = null;
            IsRunning = false;
            Status = "Error";
            RaiseCommandStates();
            throw;
        }
    }

    private Task SaveCurrentSettingsAsync() => SettingsStore.SaveAsync(new ClientSettings
    {
        ServerUrl = ServerUrl,
        SyncFolder = SyncFolder,
        StartSyncAutomatically = StartSyncAutomatically,
        StartWithWindows = StartWithWindows
    });

    internal void Pause()
    {
        SyncService? service = syncService;
        syncService = null;
        service?.Stop();
        if (service is not null) _ = service.DisposeAsync().AsTask();
        IsRunning = false;
        Status = "Paused";
        RaiseCommandStates();
        _ = LogAsync("Sync paused.");
    }

    private void RaiseCommandStates()
    {
        toggleSyncCommand.RaiseCanExecuteChanged();
        OnPropertyChanged(nameof(CanStartFromTray));
    }

    private void LogException(Exception exception) => ReportError("Sync error", exception);
    internal void ReportError(string context, Exception exception)
    {
        Status = "Error";
        _ = LogAsync($"ERROR: {context}: {exception.Message}");
    }

    private async Task LogAsync(string text)
    {
        string message = SafeLog.Sanitize(text);
        string level = message.StartsWith("ERROR:", StringComparison.OrdinalIgnoreCase) || message.StartsWith("Sync failed", StringComparison.OrdinalIgnoreCase) ? "Error" : "Info";
        string category = message.Contains("Conflict", StringComparison.OrdinalIgnoreCase) ? "Conflict" :
            message.StartsWith("Uploaded", StringComparison.OrdinalIgnoreCase) ? "Upload" :
            message.StartsWith("Downloaded", StringComparison.OrdinalIgnoreCase) ? "Download" :
            message.StartsWith("Deleted", StringComparison.OrdinalIgnoreCase) ? "Delete" : "System";
        ActivityEntry item = new() { Level = level, Category = category, Message = message };
        await dispatcher.InvokeAsync(() =>
        {
            ActivityEntries.Insert(0, item);
            if (level == "Error") FailedEntries.Insert(0, item);
            if (category == "Conflict") ConflictEntries.Insert(0, item);
            while (ActivityEntries.Count > 500) ActivityEntries.RemoveAt(ActivityEntries.Count - 1);
            while (FailedEntries.Count > 100) FailedEntries.RemoveAt(FailedEntries.Count - 1);
            while (ConflictEntries.Count > 100) ConflictEntries.RemoveAt(ConflictEntries.Count - 1);
            OnPropertyChanged(nameof(ActivityCount));
            OnPropertyChanged(nameof(FailedCount));
            OnPropertyChanged(nameof(ConflictCount));
        });
        try { await SettingsStore.AppendLogAsync($"{item.Time:yyyy-MM-dd HH:mm:ss} [{level}] [{category}] {message}"); }
        catch { /* File logging must not stop synchronization. */ }
    }

    private bool SetField<T>(ref T field, T value, [CallerMemberName] string? name = null)
    {
        if (EqualityComparer<T>.Default.Equals(field, value)) return false;
        field = value;
        OnPropertyChanged(name);
        return true;
    }

    private void OnPropertyChanged([CallerMemberName] string? name = null) =>
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));

    public async ValueTask DisposeAsync()
    {
        if (syncService is not null) await syncService.DisposeAsync();
    }
}
