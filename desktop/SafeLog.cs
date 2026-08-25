using System.Text.RegularExpressions;

namespace NoDrive.Desktop;

internal static partial class SafeLog
{
    public static string Sanitize(string value)
    {
        string singleLine = value.Replace('\r', ' ').Replace('\n', ' ');
        singleLine = SecretPattern().Replace(singleLine, "$1[REDACTED]");
        return singleLine.Length <= 1000 ? singleLine : singleLine[..1000] + "…";
    }

    [GeneratedRegex("(?i)(password|token|authorization|bearer)(\\s*[:=]?\\s*)[^\\s,;]+")]
    private static partial Regex SecretPattern();
}
