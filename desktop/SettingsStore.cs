using System.Text.Json;

namespace NoDrive.Desktop;

internal static class SettingsStore
{
    private const long MaximumLogBytes = 2 * 1024 * 1024;
    private static readonly SemaphoreSlim LogLock = new(1, 1);
    private static readonly string AppDirectory = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "NoDrive");
    private static readonly string SettingsPath = Path.Combine(AppDirectory, "settings.json");

    public static string LogPath => Path.Combine(AppDirectory, "nodrive.log");

    public static async Task<ClientSettings> LoadAsync()
    {
        try
        {
            if (!File.Exists(SettingsPath))
            {
                return new ClientSettings();
            }

            await using FileStream stream = File.OpenRead(SettingsPath);
            return await JsonSerializer.DeserializeAsync<ClientSettings>(stream)
                ?? new ClientSettings();
        }
        catch
        {
            return new ClientSettings();
        }
    }

    public static async Task SaveAsync(ClientSettings settings)
    {
        Directory.CreateDirectory(AppDirectory);
        await using FileStream stream = File.Create(SettingsPath);
        await JsonSerializer.SerializeAsync(stream, settings, new JsonSerializerOptions
        {
            WriteIndented = true
        });
    }

    public static async Task AppendLogAsync(string message)
    {
        await LogLock.WaitAsync();
        try
        {
            Directory.CreateDirectory(AppDirectory);
            if (File.Exists(LogPath) && new FileInfo(LogPath).Length >= MaximumLogBytes)
            {
                File.Move(LogPath, LogPath + ".previous", true);
            }
            await File.AppendAllTextAsync(LogPath, message + Environment.NewLine);
        }
        finally
        {
            LogLock.Release();
        }
    }
}
