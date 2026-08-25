using Microsoft.Win32;

namespace NoDrive.Desktop;

internal static class WindowsStartup
{
    private const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string ValueName = "NoDrive";

    public static string BuildCommand(string executablePath) => $"\"{executablePath}\" --background";

    public static bool IsEnabled()
    {
        using RegistryKey? key = Registry.CurrentUser.OpenSubKey(RunKey, false);
        return key?.GetValue(ValueName) is string value && !string.IsNullOrWhiteSpace(value);
    }

    public static void SetEnabled(bool enabled)
    {
        using RegistryKey key = Registry.CurrentUser.CreateSubKey(RunKey, true);
        if (enabled)
        {
            key.SetValue(ValueName, BuildCommand(Environment.ProcessPath
                ?? throw new InvalidOperationException("The application path is unavailable.")));
        }
        else
        {
            key.DeleteValue(ValueName, false);
        }
    }
}
