using System.Text.Json.Serialization;

namespace NoDrive.Desktop;

internal sealed class ClientSettings
{
    public string ServerUrl { get; set; } = "http://localhost:1325";
    public string SyncFolder { get; set; } = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "NoDrive");
    public bool StartSyncAutomatically { get; set; } = true;
    public bool StartWithWindows { get; set; } = true;
}

internal sealed class LoginResponse
{
    public string Token { get; set; } = "";
}

internal sealed class FileListResponse
{
    public List<RemoteFile> Files { get; set; } = [];
}

internal sealed class RemoteFile
{
    public string Name { get; set; } = "";
    public string Path { get; set; } = "";
    public long Size { get; set; }

    [JsonPropertyName("modified_at")]
    public DateTimeOffset ModifiedAt { get; set; }

    [JsonPropertyName("is_directory")]
    public bool IsDirectory { get; set; }
}

internal sealed class ChangesResponse
{
    public List<RemoteChange> Changes { get; set; } = [];

    [JsonPropertyName("change_id")]
    public string ChangeId { get; set; } = "0";
}

internal sealed class RemoteChange
{
    [JsonPropertyName("change_id")]
    public string ChangeId { get; set; } = "";
    public string Path { get; set; } = "";
    public string Action { get; set; } = "";
    public string Version { get; set; } = "";
    public string Hash { get; set; } = "";
    public DateTimeOffset Timestamp { get; set; }
}

internal sealed class ManifestResponse
{
    [JsonPropertyName("change_id")]
    public string ChangeId { get; set; } = "0";
    public Dictionary<string, RemoteFileState> Files { get; set; } = [];
}

internal sealed class RemoteFileState
{
    public string Version { get; set; } = "";
    public string Hash { get; set; } = "";
    public long Size { get; set; }
    public bool Deleted { get; set; }
    public DateTimeOffset ModifiedAt { get; set; }
}

internal sealed class UploadResponse
{
    public string Path { get; set; } = "";
    public string Version { get; set; } = "";
    public string Hash { get; set; } = "";
    public long Size { get; set; }
}
