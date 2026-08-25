using System.Collections.Concurrent;
using System.Globalization;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

namespace NoDrive.Desktop;

// The public surface of this class is intentionally kept stable for MainViewModel.
internal sealed class SyncService : IAsyncDisposable
{
    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        PropertyNameCaseInsensitive = true,
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        WriteIndented = true
    };
    private static readonly TimeSpan PollInterval = TimeSpan.FromSeconds(5);
    private static readonly TimeSpan FullScanInterval = TimeSpan.FromMinutes(5);

    private readonly Uri server;
    private readonly string root;
    private readonly string password;
    private readonly Func<string, Task> log;
    private readonly HttpClient client = new() { Timeout = TimeSpan.FromMinutes(10) };
    private readonly SemaphoreSlim reconcileLock = new(1, 1);
    private readonly SemaphoreSlim wake = new(0, 1);
    private readonly CancellationTokenSource lifetime = new();
    private readonly ConcurrentDictionary<string, DateTimeOffset> suppressed =
        new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, string> renameHints = new(StringComparer.OrdinalIgnoreCase);
    private readonly string profileDirectory;
    private readonly string statePath;
    private readonly string tempDirectory;
    private FileSystemWatcher? watcher;
    private Task? worker;
    private string? token;
    private SyncState state = new();
    private volatile bool fullScanRequested = true;
    private int localEventGeneration;

    public SyncService(Uri server, string root, string password, Func<string, Task> log)
    {
        ValidateServer(server);
        this.server = EnsureTrailingSlash(server);
        this.root = Path.GetFullPath(root).TrimEnd(Path.DirectorySeparatorChar);
        this.password = password;
        this.log = log;

        string local = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        string identity = this.server.AbsoluteUri.ToLowerInvariant() + "\n" +
            this.root.ToUpperInvariant();
        string profile = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(identity)))
            .ToLowerInvariant()[..24];
        profileDirectory = Path.Combine(local, "NoDrive", "profiles", profile);
        statePath = Path.Combine(profileDirectory, "sync-state.json");
        tempDirectory = Path.Combine(profileDirectory, "temp");
    }

    public async Task StartAsync()
    {
        Directory.CreateDirectory(root);
        Directory.CreateDirectory(profileDirectory);
        Directory.CreateDirectory(tempDirectory);
        state = await LoadStateAsync(lifetime.Token);
        await LoginAsync(lifetime.Token);

        // Start observing first so edits made during the initial network scan are not lost.
        StartWatcher();
        await ReconcileAsync(true, lifetime.Token);
        worker = RunAsync(lifetime.Token);
        await log("Initial v1 reconciliation complete; watching for changes.");
    }

    public void Stop()
    {
        if (!lifetime.IsCancellationRequested) lifetime.Cancel();
        if (watcher is not null) watcher.EnableRaisingEvents = false;
        Signal();
    }

    private static void ValidateServer(Uri value)
    {
        if (!value.IsAbsoluteUri || value.UserInfo.Length != 0)
            throw new ArgumentException("Server URL must be absolute and must not contain credentials.");
        if (value.Scheme.Equals(Uri.UriSchemeHttps, StringComparison.OrdinalIgnoreCase)) return;
        bool loopback = value.Scheme.Equals(Uri.UriSchemeHttp, StringComparison.OrdinalIgnoreCase) &&
            (value.IsLoopback || value.Host.Equals("localhost", StringComparison.OrdinalIgnoreCase));
        if (!loopback)
            throw new ArgumentException("HTTPS is required except for a loopback localhost server.");
    }

    private static Uri EnsureTrailingSlash(Uri value) =>
        value.AbsolutePath.EndsWith('/') ? value : new Uri(value.AbsoluteUri + "/");

    private async Task LoginAsync(CancellationToken cancellationToken)
    {
        using HttpResponseMessage response = await client.PostAsJsonAsync(
            Endpoint("api/login"), new { password }, cancellationToken);
        await EnsureSuccessAsync(response, "Login", cancellationToken);
        LoginResponse result = await response.Content.ReadFromJsonAsync<LoginResponse>(
            JsonOptions, cancellationToken) ?? throw new InvalidOperationException("Empty login response.");
        token = string.IsNullOrWhiteSpace(result.Token)
            ? throw new InvalidOperationException("Login response did not contain a token.") : result.Token;
        await log("Authenticated with server protocol v1.");
    }

    private void StartWatcher()
    {
        watcher = new FileSystemWatcher(root)
        {
            IncludeSubdirectories = true,
            NotifyFilter = NotifyFilters.FileName | NotifyFilters.LastWrite |
                           NotifyFilters.CreationTime | NotifyFilters.Size,
            InternalBufferSize = 64 * 1024
        };
        watcher.Created += OnLocalEvent;
        watcher.Changed += OnLocalEvent;
        watcher.Deleted += OnLocalEvent;
        watcher.Renamed += OnLocalRenamed;
        watcher.Error += (_, args) =>
        {
            fullScanRequested = true;
            Interlocked.Increment(ref localEventGeneration);
            Signal();
            _ = log("Watcher error; a full rescan was requested: " + args.GetException().Message);
        };
        watcher.EnableRaisingEvents = true;
    }

    private void OnLocalRenamed(object sender, RenamedEventArgs args)
    {
        if (Directory.Exists(args.FullPath) || IsInternalPath(args.FullPath) || IsInternalPath(args.OldFullPath)) return;
        try
        {
            string oldPath = ToRelativePath(args.OldFullPath);
            string newPath = ToRelativePath(args.FullPath);
            renameHints[oldPath] = newPath;
            Suppress(oldPath); Suppress(newPath);
            fullScanRequested = true;
            Signal();
        }
        catch { fullScanRequested = true; Signal(); }
    }

    private void OnLocalEvent(object sender, FileSystemEventArgs args)
    {
        if (IsInternalPath(args.FullPath)) return;
        try
        {
            string relative = ToRelativePath(args.FullPath);
            if (IsSuppressed(relative)) return;
        }
        catch { return; }
        fullScanRequested = true;
        Interlocked.Increment(ref localEventGeneration);
        Signal();
    }

    private void Signal()
    {
        try { if (wake.CurrentCount == 0) wake.Release(); }
        catch (ObjectDisposedException) { }
        catch (SemaphoreFullException) { }
    }

    private async Task RunAsync(CancellationToken cancellationToken)
    {
        DateTimeOffset nextFullScan = DateTimeOffset.UtcNow + FullScanInterval;
        while (!cancellationToken.IsCancellationRequested)
        {
            try
            {
                Task signal = wake.WaitAsync(cancellationToken);
                Task timer = Task.Delay(PollInterval, cancellationToken);
                await Task.WhenAny(signal, timer);
                await Task.Delay(TimeSpan.FromMilliseconds(500), cancellationToken); // debounce bursts
                bool force = fullScanRequested || DateTimeOffset.UtcNow >= nextFullScan;
                await ReconcileAsync(force, cancellationToken);
                if (force) nextFullScan = DateTimeOffset.UtcNow + FullScanInterval;
            }
            catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested) { return; }
            catch (Exception exception)
            {
                fullScanRequested = true;
                await log("Sync failed (durable state retained; will retry): " + exception.Message);
            }
        }
    }

    private async Task ReconcileAsync(bool forceFull, CancellationToken cancellationToken)
    {
        await reconcileLock.WaitAsync(cancellationToken);
        try
        {
            int generationAtStart = Volatile.Read(ref localEventGeneration);
            fullScanRequested = false;
            // A first binding must establish a complete remote snapshot before it starts consuming
            // the incremental feed. This guarantees an empty local folder pulls every remote item.
            ManifestResponse manifest = await GetManifestAsync(cancellationToken);
            Dictionary<string, RemoteFileState> remote = new(StringComparer.OrdinalIgnoreCase);
            foreach ((string unsafePath, RemoteFileState item) in manifest.Files)
            {
                string normalized = NormalizeRemotePath(unsafePath);
                if (!remote.TryAdd(normalized, item))
                    throw new InvalidDataException("Server manifest has a Windows case collision: " + normalized);
            }
            Dictionary<string, LocalFileState> local = await ScanLocalAsync(cancellationToken);
            await ReconcileSnapshotAsync(local, remote, cancellationToken);

            ChangesResponse changes = await GetChangesAsync(state.Cursor, cancellationToken);
            List<RemoteChange> ordered = changes.Changes
                .OrderBy(change => ParseChangeId(change.ChangeId)).ToList();
            for (int i = 1; i < ordered.Count; i++)
                if (ParseChangeId(ordered[i].ChangeId) <= ParseChangeId(ordered[i - 1].ChangeId))
                    throw new InvalidDataException("Server returned changes out of order or duplicated.");

            state.Cursor = manifest.ChangeId;
            await SaveStateAsync(cancellationToken);
            fullScanRequested |= Volatile.Read(ref localEventGeneration) != generationAtStart;
        }
        finally { reconcileLock.Release(); }
    }

    private async Task ReconcileSnapshotAsync(
        Dictionary<string, LocalFileState> local,
        Dictionary<string, RemoteFileState> remote,
        CancellationToken cancellationToken)
    {
        foreach ((string oldPath, string newPath) in renameHints.ToArray())
        {
            if (local.TryGetValue(newPath, out LocalFileState? renamedLocal) &&
                state.Baseline.TryGetValue(oldPath, out BaselineEntry? oldBaseline) &&
                remote.TryGetValue(oldPath, out RemoteFileState? oldRemote) && !oldRemote.Deleted &&
                !remote.ContainsKey(newPath) && HashEquals(renamedLocal.Hash, oldBaseline.Hash))
            {
                await RenameRemoteAsync(oldPath, newPath, oldRemote.Version, cancellationToken);
                state.Baseline.Remove(oldPath);
                state.Baseline[newPath] = new BaselineEntry { Hash = renamedLocal.Hash, Version = oldRemote.Version };
                renameHints.TryRemove(oldPath, out _);
                remote.Remove(oldPath);
                remote[newPath] = new RemoteFileState { Version = oldRemote.Version, Hash = renamedLocal.Hash };
            }
        }
        HashSet<string> paths = new(local.Keys, StringComparer.OrdinalIgnoreCase);
        paths.UnionWith(remote.Keys);
        paths.UnionWith(state.Baseline.Keys);

        foreach (string path in paths.OrderBy(value => value, StringComparer.OrdinalIgnoreCase))
        {
            cancellationToken.ThrowIfCancellationRequested();
            local.TryGetValue(path, out LocalFileState? l);
            remote.TryGetValue(path, out RemoteFileState? r);
            state.Baseline.TryGetValue(path, out BaselineEntry? b);
            bool localChanged = b is not null && (l is null || !HashEquals(l.Hash, b.Hash));
            bool remoteChanged = b is not null && (r is null || !HashEquals(r.Hash, b.Hash) || r.Version != b.Version);

            if (b is null)
            {
                if (l is not null && r is null) await UploadAsync(path, l.Hash, null, cancellationToken);
                else if (l is not null && r is not null && r.Deleted)
                    await UploadAsync(path, l.Hash, r.Version, cancellationToken);
                else if (l is null && r is not null && !r.Deleted) await DownloadAsync(path, r, cancellationToken);
                else if (l is null && r is not null && r.Deleted) SetTombstoneBaseline(path, r);
                else if (l is not null && r is not null)
                {
                    if (HashEquals(l.Hash, r.Hash)) SetBaseline(path, r);
                    else
                    {
                        await PreserveLocalConflictAsync(path, cancellationToken);
                        await DownloadAsync(path, r, cancellationToken);
                    }
                }
            }
            else if (!localChanged && !remoteChanged)
            {
                // Already synchronized.
            }
            else if (localChanged && !remoteChanged)
            {
                // A remote tombstone is already authoritative. The local absence is the
                // expected result of applying that tombstone; never send DELETE again or
                // the client will generate a delete feedback loop on every poll.
                if (l is null && r is not null && r.Deleted) SetTombstoneBaseline(path, r);
                else if (l is null && r is not null) await DeleteRemoteAsync(path, r.Version, cancellationToken);
                else if (l is not null && r is not null) await UploadAsync(path, l.Hash, r.Version, cancellationToken);
            }
            else if (!localChanged && remoteChanged)
            {
                if (r is null || r.Deleted) DeleteLocalAndTombstone(path);
                else await DownloadAsync(path, r, cancellationToken);
            }
            else // both sides changed relative to the durable baseline
            {
                if (l is null && r is null) Tombstone(path);
                else if (l is not null && r is not null && HashEquals(l.Hash, r.Hash)) SetBaseline(path, r);
                else if (l is not null && r is null)
                {
                    // Required local-modify/remote-delete behavior: retain the local bytes as a
                    // separately named file, while honoring the remote deletion of the original.
                    await PreserveLocalConflictAsync(path, cancellationToken);
                    DeleteLocalAndTombstone(path);
                }
                else if (l is null && r is not null)
                {
                    // A delete contains no bytes to preserve. When it races a remote edit, retain
                    // the edited remote content rather than destroying the only remaining copy.
                    if (r.Deleted) SetTombstoneBaseline(path, r);
                    else await DownloadAsync(path, r, cancellationToken);
                }
                else if (l is not null && r is not null)
                {
                    await PreserveLocalConflictAsync(path, cancellationToken);
                    await DownloadAsync(path, r, cancellationToken);
                }
            }
            await SaveStateAsync(cancellationToken);
        }
    }

    private async Task RenameRemoteAsync(string from, string to, string version, CancellationToken token)
    {
        using HttpRequestMessage request = Authorized(HttpMethod.Post, "api/v1/rename");
        request.Content = JsonContent.Create(new { from, to, version }, options: JsonOptions);
        using HttpResponseMessage response = await client.SendAsync(request, token);
        if (response.StatusCode == HttpStatusCode.PreconditionFailed) throw new SyncRaceException(from);
        await EnsureSuccessAsync(response, "Rename " + from, token);
        await log($"Renamed remotely: {from} -> {to}");
    }

    private async Task<Dictionary<string, LocalFileState>> ScanLocalAsync(CancellationToken token)
    {
        Dictionary<string, LocalFileState> result = new(StringComparer.OrdinalIgnoreCase);
        foreach (string file in Directory.EnumerateFiles(root, "*", SearchOption.AllDirectories))
        {
            token.ThrowIfCancellationRequested();
            if (IsInternalPath(file)) continue;
            string path = ToRelativePath(file);
            if (!result.TryAdd(path, new LocalFileState { Hash = await HashFileAsync(file, token) }))
                throw new InvalidDataException("Local folder has a Windows case collision: " + path);
        }
        return result;
    }

    private async Task UploadAsync(string path, string expectedHash, string? version, CancellationToken token)
    {
        string source = LocalPath(path);
        await using FileStream stream = new(source, FileMode.Open, FileAccess.Read,
            FileShare.Read, 128 * 1024, FileOptions.Asynchronous | FileOptions.SequentialScan);
        using HttpRequestMessage request = Authorized(HttpMethod.Put, FileEndpoint(path));
        request.Content = new StreamContent(stream);
        request.Content.Headers.ContentType = new MediaTypeHeaderValue("application/octet-stream");
        if (version is null) request.Headers.TryAddWithoutValidation("If-None-Match", "*");
        else request.Headers.IfMatch.Add(new EntityTagHeaderValue(Quote(version)));
        using HttpResponseMessage response = await client.SendAsync(request, token);
        if (response.StatusCode == HttpStatusCode.PreconditionFailed)
            throw new SyncRaceException(path);
        await EnsureSuccessAsync(response, "Upload " + path, token);
        UploadResponse uploaded = await response.Content.ReadFromJsonAsync<UploadResponse>(JsonOptions, token)
            ?? throw new InvalidDataException("Empty upload response.");
        if (!HashEquals(uploaded.Hash, expectedHash))
            throw new InvalidDataException("Server hash differs after upload: " + path);
        state.Baseline[path] = new BaselineEntry { Hash = uploaded.Hash, Version = uploaded.Version };
        state.Tombstones.Remove(path);
        await log("Uploaded: " + path);
    }

    private async Task DownloadAsync(string path, RemoteFileState remote, CancellationToken token,
        string? remoteSourcePath = null)
    {
        string target = LocalPath(path);
        string? hashBeforeDownload = File.Exists(target)
            ? await HashFileAsync(target, token) : null;
        string privateTemp = Path.Combine(tempDirectory, Guid.NewGuid().ToString("N") + ".download");
        using HttpRequestMessage request = Authorized(HttpMethod.Get,
            FileEndpoint(remoteSourcePath ?? path));
        request.Headers.IfMatch.Add(new EntityTagHeaderValue(Quote(remote.Version)));
        using HttpResponseMessage response = await client.SendAsync(request,
            HttpCompletionOption.ResponseHeadersRead, token);
        if (response.StatusCode == HttpStatusCode.PreconditionFailed || response.StatusCode == HttpStatusCode.NotFound)
            throw new SyncRaceException(path);
        await EnsureSuccessAsync(response, "Download " + path, token);
        if (response.Headers.ETag?.Tag is not string responseTag ||
            !responseTag.Equals(Quote(remote.Version), StringComparison.Ordinal))
            throw new InvalidDataException("Downloaded ETag differs from manifest: " + path);
        try
        {
            await using (Stream input = await response.Content.ReadAsStreamAsync(token))
            await using (FileStream output = new(privateTemp, FileMode.CreateNew, FileAccess.Write,
                FileShare.None, 128 * 1024, FileOptions.Asynchronous | FileOptions.SequentialScan))
                await input.CopyToAsync(output, token);
            string actualHash = await HashFileAsync(privateTemp, token);
            if (!HashEquals(actualHash, remote.Hash))
                throw new InvalidDataException("Downloaded SHA256 mismatch: " + path);
            if (remote.Size >= 0 && new FileInfo(privateTemp).Length != remote.Size)
                throw new InvalidDataException("Downloaded size differs from manifest: " + path);
            string? hashAfterDownload = File.Exists(target)
                ? await HashFileAsync(target, token) : null;
            if (!StringComparer.OrdinalIgnoreCase.Equals(hashBeforeDownload, hashAfterDownload))
            {
                // A real user write happened while bytes were in flight. Preserve it before the
                // verified server snapshot replaces the canonical path.
                await PreserveLocalConflictAsync(path, token);
            }
            Directory.CreateDirectory(Path.GetDirectoryName(target)!);
            Suppress(path);
            File.Move(privateTemp, target, true);
            state.Baseline[path] = new BaselineEntry { Hash = actualHash, Version = remote.Version };
            state.Tombstones.Remove(path);
        }
        finally { TryDelete(privateTemp); }
        await log("Downloaded and verified: " + path);
    }

    private async Task DeleteRemoteAsync(string path, string version, CancellationToken token)
    {
        using HttpRequestMessage request = Authorized(HttpMethod.Delete, FileEndpoint(path));
        request.Headers.IfMatch.Add(new EntityTagHeaderValue(Quote(version)));
        using HttpResponseMessage response = await client.SendAsync(request, token);
        if (response.StatusCode == HttpStatusCode.PreconditionFailed) throw new SyncRaceException(path);
        if (response.StatusCode != HttpStatusCode.NotFound)
            await EnsureSuccessAsync(response, "Delete " + path, token);
        Tombstone(path);
        await log("Deleted remotely: " + path);
    }

    private async Task PreserveLocalConflictAsync(string path, CancellationToken token)
    {
        string source = LocalPath(path);
        if (!File.Exists(source)) return;
        string conflict = UniqueConflictPath(path);
        string target = LocalPath(conflict);
        Directory.CreateDirectory(Path.GetDirectoryName(target)!);
        Suppress(path);
        Suppress(conflict);
        File.Move(source, target);
        // It has no baseline and will be uploaded on the next rescan.
        fullScanRequested = true;
        await log($"Conflict preserved locally: {path} -> {conflict}");
        await Task.CompletedTask;
    }

    private void DeleteLocalAndTombstone(string path)
    {
        string target = LocalPath(path);
        Suppress(path);
        TryDelete(target);
        Tombstone(path);
        RemoveEmptyParents(Path.GetDirectoryName(target));
    }

    private void Tombstone(string path)
    {
        state.Baseline.Remove(path);
        state.Tombstones[path] = DateTimeOffset.UtcNow;
    }

    private void SetBaseline(string path, RemoteFileState remote)
    {
        state.Baseline[path] = new BaselineEntry { Hash = remote.Hash, Version = remote.Version };
        state.Tombstones.Remove(path);
    }

    private void SetTombstoneBaseline(string path, RemoteFileState remote)
    {
        state.Baseline[path] = new BaselineEntry { Hash = "", Version = remote.Version };
        state.Tombstones[path] = DateTimeOffset.UtcNow;
    }

    private async Task<ChangesResponse> GetChangesAsync(string cursor, CancellationToken token)
    {
        using HttpRequestMessage request = Authorized(HttpMethod.Get,
            "api/v1/changes?after=" + Uri.EscapeDataString(string.IsNullOrEmpty(cursor) ? "0" : cursor));
        using HttpResponseMessage response = await client.SendAsync(request, token);
        await EnsureSuccessAsync(response, "Get changes", token);
        return await response.Content.ReadFromJsonAsync<ChangesResponse>(JsonOptions, token) ?? new();
    }

    private async Task<ManifestResponse> GetManifestAsync(CancellationToken token)
    {
        using HttpRequestMessage request = Authorized(HttpMethod.Get, "api/v1/manifest");
        using HttpResponseMessage response = await client.SendAsync(request, token);
        await EnsureSuccessAsync(response, "Get manifest", token);
        return await response.Content.ReadFromJsonAsync<ManifestResponse>(JsonOptions, token)
            ?? throw new InvalidDataException("Empty manifest response.");
    }

    private HttpRequestMessage Authorized(HttpMethod method, string endpoint)
    {
        HttpRequestMessage request = new(method, Endpoint(endpoint));
        request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", token);
        return request;
    }

    private string FileEndpoint(string path)
    {
        return "api/v1/files/" + string.Join('/', path.Split('/').Select(Uri.EscapeDataString));
    }

    private async Task<SyncState> LoadStateAsync(CancellationToken token)
    {
        if (!File.Exists(statePath)) return new SyncState();
        try
        {
            await using FileStream input = new(statePath, FileMode.Open, FileAccess.Read, FileShare.Read);
            SyncState loaded = await JsonSerializer.DeserializeAsync<SyncState>(input, JsonOptions, token) ?? new();
            loaded.Baseline = new Dictionary<string, BaselineEntry>(loaded.Baseline,
                StringComparer.OrdinalIgnoreCase);
            loaded.Tombstones = new Dictionary<string, DateTimeOffset>(loaded.Tombstones,
                StringComparer.OrdinalIgnoreCase);
            return loaded;
        }
        catch (JsonException exception)
        {
            throw new InvalidDataException("The durable sync state is invalid; refusing a destructive reset.", exception);
        }
    }

    private async Task SaveStateAsync(CancellationToken token)
    {
        string temp = statePath + ".tmp-" + Guid.NewGuid().ToString("N");
        try
        {
            await using (FileStream output = new(temp, FileMode.CreateNew, FileAccess.Write,
                FileShare.None, 64 * 1024, FileOptions.Asynchronous | FileOptions.WriteThrough))
            {
                await JsonSerializer.SerializeAsync(output, state, JsonOptions, token);
                await output.FlushAsync(token);
            }
            File.Move(temp, statePath, true);
        }
        finally { TryDelete(temp); }
    }

    private static async Task<string> HashFileAsync(string path, CancellationToken token)
    {
        await using FileStream input = new(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite,
            128 * 1024, FileOptions.Asynchronous | FileOptions.SequentialScan);
        byte[] hash = await SHA256.HashDataAsync(input, token);
        return Convert.ToHexString(hash).ToLowerInvariant();
    }

    private static bool HashEquals(string left, string right) =>
        left.Equals(right, StringComparison.OrdinalIgnoreCase);
    private static long ParseChangeId(string value) =>
        long.TryParse(value, NumberStyles.None, CultureInfo.InvariantCulture, out long id)
            ? id : throw new InvalidDataException("Invalid change_id: " + value);
    private static string Quote(string version) => "\"" + version + "\"";
    private Uri Endpoint(string relative) => new(server, relative);

    private string NormalizeRemotePath(string path)
    {
        string normalized = path.Replace('\\', '/').TrimStart('/');
        if (string.IsNullOrWhiteSpace(normalized) || normalized.Split('/').Any(
                part => part is "" or "." or ".."))
            throw new InvalidDataException("Server returned an unsafe path: " + path);
        _ = LocalPath(normalized);
        return normalized;
    }

    private string LocalPath(string relativePath)
    {
        string full = Path.GetFullPath(Path.Combine(root,
            relativePath.Replace('/', Path.DirectorySeparatorChar)));
        if (!full.StartsWith(root + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase))
            throw new InvalidDataException("Path is outside the sync folder.");
        return full;
    }

    private string ToRelativePath(string fullPath)
    {
        string relative = Path.GetRelativePath(root, Path.GetFullPath(fullPath));
        if (relative == ".." || relative.StartsWith(".." + Path.DirectorySeparatorChar))
            throw new InvalidDataException("Path is outside the sync folder.");
        return NormalizeRemotePath(relative.Replace('\\', '/'));
    }

    private string UniqueConflictPath(string path)
    {
        string directory = Path.GetDirectoryName(path)?.Replace('\\', '/') ?? "";
        string name = Path.GetFileNameWithoutExtension(path);
        string extension = Path.GetExtension(path);
        string machine = string.Concat(Environment.MachineName.Select(ch =>
            Path.GetInvalidFileNameChars().Contains(ch) ? '_' : ch));
        string stamp = DateTimeOffset.UtcNow.ToString("yyyyMMdd-HHmmss", CultureInfo.InvariantCulture);
        for (int i = 0; ; i++)
        {
            string suffix = i == 0 ? "" : "-" + i;
            string candidate = $"{name} (conflict {machine} {stamp}{suffix}){extension}";
            string relative = string.IsNullOrEmpty(directory) ? candidate : directory + "/" + candidate;
            if (!File.Exists(LocalPath(relative))) return relative;
        }
    }

    private static bool IsInternalPath(string path) =>
        Path.GetFileName(path).StartsWith(".nodrive-", StringComparison.OrdinalIgnoreCase);
    private void Suppress(string path) => suppressed[path] = DateTimeOffset.UtcNow.AddSeconds(3);
    private bool IsSuppressed(string path)
    {
        if (!suppressed.TryGetValue(path, out DateTimeOffset until)) return false;
        if (until > DateTimeOffset.UtcNow) return true;
        suppressed.TryRemove(path, out _);
        return false;
    }
    private static void TryDelete(string path) { try { File.Delete(path); } catch { } }
    private void RemoveEmptyParents(string? directory)
    {
        while (directory is not null && !directory.Equals(root, StringComparison.OrdinalIgnoreCase))
        {
            try { if (Directory.EnumerateFileSystemEntries(directory).Any()) return; Directory.Delete(directory); }
            catch { return; }
            directory = Path.GetDirectoryName(directory);
        }
    }

    private static async Task EnsureSuccessAsync(HttpResponseMessage response, string operation,
        CancellationToken token)
    {
        if (response.IsSuccessStatusCode) return;
        string detail = await response.Content.ReadAsStringAsync(token);
        if (detail.Length > 300) detail = detail[..300];
        throw new HttpRequestException($"{operation} failed ({(int)response.StatusCode}): {detail}",
            null, response.StatusCode);
    }

    public async ValueTask DisposeAsync()
    {
        Stop();
        watcher?.Dispose();
        if (worker is not null) try { await worker; } catch (OperationCanceledException) { }
        client.Dispose();
        reconcileLock.Dispose();
        wake.Dispose();
        lifetime.Dispose();
    }

    private sealed class SyncState
    {
        public int FormatVersion { get; set; } = 1;
        public string Cursor { get; set; } = "0";
        public Dictionary<string, BaselineEntry> Baseline { get; set; } =
            new(StringComparer.OrdinalIgnoreCase);
        public Dictionary<string, DateTimeOffset> Tombstones { get; set; } =
            new(StringComparer.OrdinalIgnoreCase);
    }
    private sealed class BaselineEntry { public string Hash { get; set; } = ""; public string Version { get; set; } = ""; }
    private sealed class LocalFileState { public string Hash { get; set; } = ""; }
    private sealed class SyncRaceException(string path) : IOException("Remote changed during sync: " + path);
}
