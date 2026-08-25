using System.Diagnostics;
using System.Drawing;
using System.Windows;
using Forms = System.Windows.Forms;

namespace NoDrive.Desktop;

public partial class App : System.Windows.Application
{
    private Forms.NotifyIcon? trayIcon;
    private Forms.ToolStripMenuItem? statusItem;
    private Forms.ToolStripMenuItem? pauseItem;
    private MainWindow? window;
    private bool explicitExit;

    internal bool IsExplicitExit => explicitExit;

    private void Application_Startup(object sender, StartupEventArgs e)
    {
        window = new MainWindow();
        CreateTrayIcon();
        window.ViewModel.PropertyChanged += (_, args) =>
        {
            if (args.PropertyName is nameof(MainViewModel.Status) or nameof(MainViewModel.IsRunning))
            {
                UpdateTray();
            }
        };

        if (!e.Args.Contains("--background", StringComparer.OrdinalIgnoreCase))
        {
            ShowSettings();
        }
    }

    private void CreateTrayIcon()
    {
        Forms.ContextMenuStrip menu = new();
        statusItem = new Forms.ToolStripMenuItem("Status: Starting") { Enabled = false };
        pauseItem = new Forms.ToolStripMenuItem("Pause sync");
        pauseItem.Click += async (_, _) => await ToggleSyncAsync();
        menu.Items.Add(statusItem);
        menu.Items.Add(new Forms.ToolStripSeparator());
        menu.Items.Add("Open settings", null, (_, _) => Dispatcher.Invoke(ShowSettings));
        menu.Items.Add("Open sync folder", null, (_, _) => Dispatcher.Invoke(OpenSyncFolder));
        menu.Items.Add(pauseItem);
        menu.Items.Add(new Forms.ToolStripSeparator());
        menu.Items.Add("Exit NoDrive", null, (_, _) => Dispatcher.Invoke(ExitApplication));
        menu.Opening += (_, _) => UpdateTray();

        trayIcon = new Forms.NotifyIcon
        {
            Icon = SystemIcons.Application,
            Text = "NoDrive - Starting",
            ContextMenuStrip = menu,
            Visible = true
        };
        trayIcon.DoubleClick += (_, _) => Dispatcher.Invoke(ShowSettings);
    }

    private async Task ToggleSyncAsync()
    {
        if (window is null) return;
        await Dispatcher.InvokeAsync(async () =>
        {
            if (window.ViewModel.IsRunning) window.ViewModel.Pause();
            else await window.ViewModel.StartFromTrayAsync();
        }).Task.Unwrap();
    }

    internal void ShowSettings()
    {
        if (window is null) return;
        window.Show();
        if (window.WindowState == WindowState.Minimized) window.WindowState = WindowState.Normal;
        window.Activate();
        window.Topmost = true;
        window.Topmost = false;
        window.Focus();
    }

    private void OpenSyncFolder()
    {
        if (window is null) return;
        try
        {
            string folder = Path.GetFullPath(window.ViewModel.SyncFolder);
            Directory.CreateDirectory(folder);
            Process.Start(new ProcessStartInfo("explorer.exe", $"\"{folder}\"")
            {
                UseShellExecute = true
            });
        }
        catch (Exception exception)
        {
            window.ViewModel.ReportError("Could not open the sync folder", exception);
        }
    }

    private void UpdateTray()
    {
        if (window is null || trayIcon is null || statusItem is null || pauseItem is null) return;
        string status = window.ViewModel.Status;
        statusItem.Text = "Status: " + status;
        trayIcon.Text = ("NoDrive - " + status)[..Math.Min(63, ("NoDrive - " + status).Length)];
        pauseItem.Text = window.ViewModel.IsRunning ? "Pause sync" : "Resume sync";
        pauseItem.Enabled = window.ViewModel.CanStartFromTray || window.ViewModel.IsRunning;
    }

    private async void ExitApplication()
    {
        if (explicitExit) return;
        explicitExit = true;
        trayIcon!.Visible = false;
        if (window is not null) await window.ViewModel.DisposeAsync();
        window?.Close();
        Shutdown();
    }

    private void Application_Exit(object sender, ExitEventArgs e)
    {
        trayIcon?.Dispose();
    }
}
