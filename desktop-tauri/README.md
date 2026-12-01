# NoDrive Desktop — Tauri

Desktop client for Windows and Linux, built with Tauri 2, Rust, and vanilla TypeScript.

## Features

- Two-way mirror sync over NoDrive protocol v1.
- Persistent baseline and change cursor per server/folder profile.
- SHA-256, ETag, and conditional mutation verification.
- Conflict copies when local and server content change concurrently.
- Selective sync using relative include roots.
- Exclusions using `*` and `?` wildcard patterns.
- Shared aggregate upload/download bandwidth limit in KiB/s.
- Resumable chunked uploads and HTTP Range partial downloads.
- Durable empty-directory synchronization.
- Folder deletions mirror only empty directories locally, matching the server's Google Drive style trash: a folder trashed on the server never removes local files that still exist.
- Continuous or minute-based sync schedule, pause/resume, tray, and autostart on sign-in.
- Password storage in Windows Credential Manager, or a `0600` file in the app data folder on Linux.
- Connection test performs a full authentication check: server reachability (`/api/health`), whether authentication is required (`/api/config`), password match (`POST /api/login`), and real sync access with the returned token (`/api/v1/manifest`).
- Sync login failures show a clear message (incorrect password / temporary lockout) instead of a bare HTTP status.
- HTTPS required for remote servers; HTTP accepted only on loopback.

## Development

Prerequisites: Node.js, Rust, and Tauri 2 Windows prerequisites.

```powershell
cd desktop-tauri
npm install
npm run tauri dev
```

The local server default is `http://localhost:1325`.

## Linux

The same client builds and runs on Linux; only the platform integration differs.

```sh
# Fedora
sudo dnf install cargo gcc gcc-c++ nodejs npm gtk3-devel webkit2gtk4.1-devel \
    libsoup3-devel libayatana-appindicator-gtk3-devel librsvg2-devel openssl-devel
# Debian/Ubuntu equivalent
sudo apt install cargo build-essential nodejs npm libgtk-3-dev libwebkit2gtk-4.1-dev \
    libayatana-appindicator3-dev librsvg2-dev

cd desktop-tauri
npm install
npm run tauri dev
```

Build artifacts for the current platform:

```sh
./scripts/build-client-linux.sh
```

It writes `dist/nodrive` plus the `.deb` and `.rpm` packages for the current version.
AppImage is skipped because it needs FUSE and downloads `linuxdeploy` helpers at
build time; install the deb or rpm instead.

| Platform | Saved password | Autostart | Open folder |
|---|---|---|---|
| Windows | Credential Manager | `HKCU\...\Run` | `explorer` |
| Linux | `~/.local/share/NoDrive/password` (mode `0600`) | `~/.config/autostart/nodrive.desktop` | `xdg-open` |

Linux skips the system keyring on purpose: a Secret Service daemon is not
guaranteed to run on every desktop, and a missing one would fail silently and
lose the saved password. The file is readable only by the owning user.

## Release build

Run from the repository root:

```powershell
.\scripts\build-client.ps1
```

All shipped artifacts land in one fixed location, `dist/` at the repository root:

| Artifact | File |
|---|---|
| Portable executable | `dist\NoDrive.exe` |
| NSIS installer | `dist\NoDrive_<version>_x64-setup.exe` |
| MSI installer | `dist\NoDrive_<version>_x64_en-US.msi` |

The script stops running clients first, bumps the patch version (see
`scripts/bump-version.mjs`, which keeps `tauri.conf.json`, `package.json`, and
`Cargo.toml` in step), rebuilds, and clears `dist/` so it only ever contains the
current build. `dist/` is Git-ignored.

Without a Windows machine, run the **Windows client** workflow
(`.github/workflows/windows-client.yml`) from the Actions tab or push a `v*` tag.
It builds on `windows-latest` and publishes the same three files as the
`NoDrive-windows` artifact (a tag run also attaches them to a draft release).
The workflow does not sign; run `npm run sign:windows` afterwards if you have a
code-signing certificate.

## Settings behavior

- Empty include roots synchronize every path.
- Include roots are relative folders and cannot contain wildcards.
- Exclusions accept relative path patterns such as `*.tmp` and `cache/*`.
- Excluded content is neither transferred nor deleted.
- Bandwidth `0` means unlimited; a positive value limits aggregate transfer traffic within the sync cycle.
- Schedule interval `0` uses continuous polling; a positive value runs a cycle at that minute interval while resumed.
- A folder watcher wakes the worker about 1.5 s after local edits settle, so saving a file does not
  wait for the interval. Excluded paths and the client's own `.nodrive-*`/`*.nodrive-part` files are ignored.

## Activity list

The activity list follows the Google Drive desktop model: **one row per path**, showing only the
latest state of that file.

- `push` upserts by lowercase path, so a file that is uploaded, renamed, then deleted occupies a
  single row with the newest action. Entries with an empty path (such as `Sync` errors) are never
  deduplicated, so unrelated failures never overwrite one another.
- The in-memory list is capped at `ACTIVITY_CAP` (200) entries; `nodrive.log` stays append-only and
  keeps every event, so a full history is still available for diagnostics.
- Live transfers appear as an `active` row with a circular progress ring. Progress is reported from
  `offset + bytes read`, so a resumed download continues from its real position instead of
  restarting at 0%.
- `total` is optional. Incremental changes report `size: -1`, in which case the ring spins as an
  indeterminate indicator and only the transferred byte count is shown.
- Progress events are emitted at most every 200 ms or on each whole-percent change, which keeps the
  UI responsive while a large file transfers.
- Leftover `active` rows are cleared when a cycle finishes or fails, so an interrupted transfer never
  leaves a stuck ring.
- **Clear activity** (Activity page header) empties the list and the failed tab. Transfers still in
  flight are kept, so clearing mid-sync does not erase rows that are still updating. `nodrive.log` is
  untouched, so clearing the view never destroys diagnostic history.

## Icons and motion

All UI glyphs come from `src/assets/icons.ts`, a single module of inline SVG strings that mirror the
web UI's icon set (16×16 viewBox, `currentColor`, 1.6 stroke width). Unicode glyphs are no longer
used, because the desktop WebView renders several of them as tofu boxes depending on the installed
fonts. Icons are injected as HTML through the `icon("name")` helper and sized by the `.ico` rules in
`styles.css`.

Motion is CSS-only and shares the web UI's `--ease` / `--speed` tokens: page fade plus staggered
section rise on navigation, hover lift on stat cards, a chevron nudge on quick actions, drop-in for
the global alert, scale-in for the confirm modal, and a slide-up toast. Icon and surface colors
transition on theme change. Everything collapses under `prefers-reduced-motion: reduce`.

## Build stamp


The sidebar footer shows `v<version> · build <YYYYMMDD.HHMM>`, where the build value is derived from
the executable's own modification time via the `build_info` command. It therefore always reflects the
binary that is actually running, which makes it easy to confirm whether a rebuild took effect.

## Reset client data

**Settings → Reset client data** returns the app to its factory state. Because it is irreversible,
the confirmation modal requires typing `RESET` exactly; the destructive button stays disabled until
the word matches, and pressing Enter in the field confirms only when it does. It removes
`settings.json`, the saved password (Windows Credential Manager, or the `password` file on Linux),
every profile baseline under `profiles\`, and the log files, then turns off autostart and pauses sync.

Synchronized content is never touched: files stay on this computer and on the server. After a reset
you link a new empty folder, and the first cycle downloads the server contents into it.

## First bind requires an empty folder

The first time a server/folder pair is linked, the folder must be empty. A pair counts as new until
its profile has written `sync-state.json`, so saving settings again for an established pair does not
re-check emptiness. A folder that does not exist yet is accepted and created on the first cycle, and
leftover `*.nodrive-part` files are ignored.

This prevents a populated local folder from being interpreted as content to upload, and prevents
server files from colliding with unrelated local files of the same name.

## Stale baseline recovery

The local `sync-state.json` baseline can hold a version the server has moved past, for example when
a folder was trashed server-side while some of its files were already missing locally. Deleting with
that version always returns `412 Precondition Failed`, so retrying can never succeed.

- A `delete` change from the server drops the baseline entry even when the local file was already
  absent, which is what previously left the stale entry behind.
- Before sending a delete, the client checks whether the same path already has a server-side `delete`
  change and skips the request if so.
- A `412` response is treated as recoverable: the baseline entry is dropped, a `Skipped stale delete`
  warning is recorded, and the cycle continues instead of failing permanently.
- Full reconcile also forgets baseline entries whose path is gone locally and deleted (or absent) on
  the server.

## Case-sensitive delete paths

Baseline keys are lowercased so local and server spellings match case-insensitively, but the server
resolves paths case-sensitively. Deleting through the key therefore addressed a path the server does
not have: `Other.zip` stayed on the server while the client reported `Deleted remotely`.

- Each baseline entry now records the server's own spelling in `path`, and deletes use it via
  `baseline_path` (falling back to the key for state written before the field existed).
- A `404` from a delete is reported as `Skipped missing delete`, not as a successful removal, so the
  activity list never claims a server copy is gone when it is not.

## Troubleshooting

- **Sync shows "401 Unauthorized" / "login failed: password is incorrect"**: the saved password (Windows Credential Manager, or the `password` file on Linux) no longer matches the server password (usually because the server password was changed via the web UI). Fix: open **Settings**, re-enter the current server password, and click **Save settings**. **Test connection** verifies the password too, so a green result means reachability, password match, and sync access are all confirmed.
- **"login temporarily blocked"**: the server rate-limits login after 5 wrong attempts for one minute. Wait, then save the correct password.
- On an authentication failure the worker **pauses sync automatically** (status `Paused — fix password`) instead of retrying every few seconds, so the activity list is no longer flooded with 401/429 entries. Saving a correct password resumes sync.

Existing settings files remain compatible; newly added values default to synchronize all paths, no exclusions, unlimited bandwidth, and continuous polling.

## Validation and release

```powershell
npm run build
cargo test --manifest-path src-tauri\Cargo.toml
npm run tauri -- build --no-bundle
npm run tauri -- build
$env:NODRIVE_SIGN_CERT_SHA1 = 'CERTIFICATE_THUMBPRINT'
npm run sign:windows
```

Signing also accepts `NODRIVE_TIMESTAMP_URL` and requires `signtool.exe` plus a valid code-signing certificate. Release artifacts are written under `src-tauri\target\release` and its `bundle\nsis` and `bundle\msi` directories.

## Uninstall removes everything

The NSIS uninstaller (`NoDrive_<version>_x64-setup.exe`) deletes the install folder and
`%LOCALAPPDATA%\NoDrive`, which holds `settings.json`, the saved password, `profiles\`, and the logs.
Its final state is the same as a machine that never had the client, so a reinstall starts at
first-run setup. The purge runs through `src-tauri/installer-hooks.nsh`
(`bundle.windows.nsis.installerHooks`), because Tauri's stock template only clears
`%LOCALAPPDATA%\com.nodrive.desktop`, a path this app never uses.

Two things are deliberately kept:

- an in-place upgrade (`/UPDATE`) skips the purge, so updating never loses the configuration;
- your synchronized folder is untouched; files stay on this computer and on the server.

The MSI does not run these hooks; use the NSIS installer if you want the uninstall to clear config.

## Local data

- Settings: `%LOCALAPPDATA%\NoDrive\settings.json`
- Log: `%LOCALAPPDATA%\NoDrive\nodrive.log`
- Sync state: `%LOCALAPPDATA%\NoDrive\profiles\<profile>\sync-state.json`
  (baseline per path, cursor, and the `checkpoint` shown as `Synced to change N · <time>`)
- Activity history: `%LOCALAPPDATA%\NoDrive\profiles\<profile>\history.json`
  (activity, failed, and conflict rows plus the last sync time; rewritten atomically)
- Password: Windows Credential Manager, service `NoDrive`, account `sync-password`

On Linux replace `%LOCALAPPDATA%` with `~/.local/share`; the saved password is
the `password` file in that directory instead of a keyring entry.

## Limits

- Portable directory presence is synchronized; ACL, owner, alternate streams, and platform-specific attributes are not.
- Upload/download can resume, but there is no content-level delta sync.
- Conflicts are resolved from the Conflicts page: **Keep mine** makes the preserved local copy the
  current file and uploads it, **Discard my copy** removes only the preserved copy after a second
  confirming click. Unresolved conflicts remain on disk as separate copies.
- Server version restore and trash restore are performed through the web UI; the client has no trash browser.
