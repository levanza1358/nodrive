# NoDrive Desktop

Minimal Windows two-way mirror client for the NoDrive server. It targets .NET 8 WPF and uses
only framework APIs (`HttpClient` and `System.Text.Json`); no NuGet packages are required.

## Run

1. Install the .NET 8 SDK on Windows 10 or 11.
2. Start the NoDrive server (by default it listens at `http://localhost:1325`).
3. From this directory run:

   ```powershell
   dotnet run
   ```

4. Enter the server URL, choose a sync folder, enter the server password, and select **Save &
   start sync**. Server URL and folder are saved under
   `%LOCALAPPDATA%\NoDrive\settings.json`. Password persistence is optional and protected for
   the current Windows user with DPAPI; it is never written to settings or logs.

Logs are shown in the window and appended to `%LOCALAPPDATA%\NoDrive\nodrive.log`.

## Windows behavior

- Closing or minimizing settings keeps NoDrive in the notification area. The tray menu shows
  status and can open settings/the sync folder, pause or resume sync, and explicitly exit.
- The optional Windows sign-in toggle uses the per-user `HKCU` Run key without elevation.
- Automatic sync starts from saved settings when a protected password is available.
- Logs redact common credential fields, force single-line entries, and rotate at 2 MiB.

## Sync behavior (server protocol v1)

- The client uses `/api/v1/manifest`, ordered numeric change IDs from
  `/api/v1/changes?after=<change_id>`, and `/api/v1/files/<escaped-path>`.
- Each server/folder pairing has durable JSON state at
  `%LOCALAPPDATA%\NoDrive\profiles\<profile-hash>\sync-state.json`. It records the last
  acknowledged cursor, the SHA256/version baseline for each file, and deletion tombstones.
  The file is replaced atomically. Do not delete it unless you intentionally want the next run
  to be treated as a first synchronization.
- Reconciliation compares SHA256 content, not timestamps. A local file missing from a known
  baseline is an offline local deletion; a remote file missing from that baseline is a remote
  deletion. Upload and delete requests carry `If-Match`, while creation carries
  `If-None-Match: *`, so a race cannot silently overwrite another client.
- If both sides changed, NoDrive keeps the server version at the original path and renames the
  local version to `name (conflict MACHINE timestamp).ext`. A locally modified file whose remote
  peer was deleted is also retained under a conflict name. If local deletion races a remote
  modification, the remote modification is retained because the deleted side has no content to
  preserve.
- Downloads stream to a unique private temporary file below the profile directory, verify the
  manifest SHA256, then replace the destination. Temporary transport files never appear inside
  the synchronized tree.
- The recursive watcher starts before initial reconciliation. Watcher overflow/error triggers a
  full rescan, and a full SHA256 rescan also runs at least every five minutes. Network or
  precondition failures retain the durable baseline and are retried by a subsequent reconcile.
- Server URLs must use HTTPS. Plain HTTP is accepted only for loopback localhost addresses so
  the password and bearer token are not sent over an unencrypted remote connection.

Current limitations: empty directories and filesystem metadata are not synchronized; conflict
copies are indicated by filename/log rather than a dedicated conflict UI; there is no remote
version-history restore; bearer-token renewal currently occurs on restart rather than silently
re-authenticating a running client after the server's 24-hour token expires. Retry intent is
implicit in the durable baseline/tombstone state rather than a separate operation journal.

## Build and publish

```powershell
dotnet build -c Release
dotnet publish -c Release -r win-x64 --self-contained false `
  -p:PublishSingleFile=true -o publish
```

After publishing, compile `installer\NoDrive.iss` with Inno Setup 6. The installer expects the
published executable at `desktop\publish\NoDrive.exe`.
