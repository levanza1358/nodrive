namespace NoDrive.Desktop;

internal sealed class ActivityEntry
{
    public DateTimeOffset Time { get; init; } = DateTimeOffset.Now;
    public string Level { get; init; } = "Info";
    public string Category { get; init; } = "System";
    public string Message { get; init; } = "";
    public string TimeText => Time.ToString("HH:mm:ss");
}
