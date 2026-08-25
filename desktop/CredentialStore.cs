using System.Runtime.InteropServices;
using System.Text;

namespace NoDrive.Desktop;

internal static class CredentialStore
{
    private static readonly string CredentialPath = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "NoDrive", "credential.bin");

    public static void Save(string password)
    {
        if (string.IsNullOrEmpty(password))
        {
            Delete();
            return;
        }

        byte[] plain = Encoding.UTF8.GetBytes(password);
        byte[] encrypted = Protect(plain);
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(CredentialPath)!);
            File.WriteAllBytes(CredentialPath, encrypted);
        }
        finally
        {
            Array.Clear(plain);
            Array.Clear(encrypted);
        }
    }

    public static string? Load()
    {
        try
        {
            if (!File.Exists(CredentialPath)) return null;
            byte[] encrypted = File.ReadAllBytes(CredentialPath);
            byte[] plain = Unprotect(encrypted);
            try { return Encoding.UTF8.GetString(plain); }
            finally
            {
                Array.Clear(encrypted);
                Array.Clear(plain);
            }
        }
        catch
        {
            return null;
        }
    }

    public static void Delete()
    {
        try { File.Delete(CredentialPath); }
        catch { /* A credential cleanup failure must not crash the app. */ }
    }

    private static byte[] Protect(byte[] input) => Transform(input, true);
    private static byte[] Unprotect(byte[] input) => Transform(input, false);

    private static byte[] Transform(byte[] input, bool protect)
    {
        DATA_BLOB source = CreateBlob(input);
        DATA_BLOB result = default;
        try
        {
            bool success = protect
                ? CryptProtectData(ref source, "NoDrive credential", IntPtr.Zero, IntPtr.Zero,
                    IntPtr.Zero, 0, out result)
                : CryptUnprotectData(ref source, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero,
                    IntPtr.Zero, 0, out result);
            if (!success) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            byte[] output = new byte[result.cbData];
            Marshal.Copy(result.pbData, output, 0, result.cbData);
            return output;
        }
        finally
        {
            if (source.pbData != IntPtr.Zero) Marshal.FreeHGlobal(source.pbData);
            if (result.pbData != IntPtr.Zero) LocalFree(result.pbData);
        }
    }

    private static DATA_BLOB CreateBlob(byte[] data)
    {
        IntPtr pointer = Marshal.AllocHGlobal(data.Length);
        Marshal.Copy(data, 0, pointer, data.Length);
        return new DATA_BLOB { cbData = data.Length, pbData = pointer };
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct DATA_BLOB { public int cbData; public IntPtr pbData; }

    [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CryptProtectData(ref DATA_BLOB dataIn, string description,
        IntPtr optionalEntropy, IntPtr reserved, IntPtr prompt, int flags, out DATA_BLOB dataOut);

    [DllImport("crypt32.dll", SetLastError = true)]
    private static extern bool CryptUnprotectData(ref DATA_BLOB dataIn, IntPtr description,
        IntPtr optionalEntropy, IntPtr reserved, IntPtr prompt, int flags, out DATA_BLOB dataOut);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr memory);
}
