# NoDrive API

Base URL: `/api`. Unless marked public, endpoints require `Authorization: Bearer TOKEN`.

## Authentication and configuration

- `POST /login` — body `{"password":"..."}`; returns `{"token":"...","expires_in":86400}`.
- `POST /password` — authenticated; body `{"current_password":"...","new_password":"..."}`; persists the new login password.
- `GET /health` — public health check: `{"status":"ok","version":"X.Y.Z"}`, the release the binary was built from (`server/VERSION`).
- `GET /config` — public client configuration and capability flags, including `version`; the web sidebar shows it. `capabilities.spreadsheet_editor` is true only when a GridCraft copy is installed (`WEB_DIR/office/gridcraft/index.html` or `STATE_DIR/office/gridcraft/index.html`); the web client offers "Edit in GridCraft" for `.xlsx` files only then. `word_processor_editor` and `presentation_editor` work the same way for WordCraft and DeckCraft.
- `GET /security` — authenticated; returns `{"login_rate_limit":5,"default_login_rate_limit":5}`.
- `POST /security` — authenticated; body `{"login_rate_limit":0}`; `0` disables the login block. The value persists in `state.json` and clears current counters.

Login tokens are signed, expire after 24 hours, and are not JWTs. By default five failed logins from one **remote** address cause a one-minute block. Loopback clients (`127.0.0.1`, `::1`, `localhost`) are always exempt. The threshold can be changed at runtime through `POST /security` or at startup with `LOGIN_RATE_LIMIT`; `0` disables it.

## Bundled editors (Craft)

- `GET /craft/editors` — authenticated; `{"editors":[{"app","name","available_version","installed","location","version","installed_at","vendored"}],"state_dir":"..."}`. The location fields are present only when installed.
- `POST /craft/install` — authenticated; body `{"app":"gridcraft"}`. Downloads the pinned upstream release, verifies its SHA256, extracts into `STATE_DIR/office/<app>`. Returns `{"status":"installed","location":"...","editors":[...]}`, or `already_installed`. `409 busy` while another install or uninstall runs, `502 install_failed` with the reason.
- `POST /craft/uninstall` — authenticated; body `{"app":"gridcraft"}`. Deletes **both** copies (`WEB_DIR/office/<app>` and `STATE_DIR/office/<app>`), so nothing is left behind and a later install starts clean. Returns `{"status":"uninstalled","removed":["..."],"editors":[...]}`, or `not_installed` when there was nothing to remove. `409 busy` while another install or uninstall runs, `502 uninstall_failed` when a directory cannot be removed (e.g. the service user lacks write permission on a vendored `WEB_DIR` copy) — the error names the directory, and nothing is reported as removed for it.

## Office editor (optional)

When `COLLABORA_URL` and `NODRIVE_PUBLIC_URL` are configured, authenticated
`POST /office/open` with `{"path":"docs/file.docx"}` returns a short-lived
Collabora editor URL and WOPI access token. The token is limited to the selected
file and expires after 24 hours. NoDrive's WOPI endpoints are internal to the
editor flow; they do not accept the normal bearer token. Configure Collabora's
WOPI host allowlist to the exact NoDrive HTTPS hostname.

## Sync protocol v1

- `GET /v1/meta` — protocol metadata, current `change_id`, upload limit (`max_upload_bytes`, `0` means unlimited).
- `GET /v1/manifest` — file and directory states, including delete tombstones, keyed by path.
- `GET /v1/changes?after=ID` — ordered changes after a decimal change ID. Directory changes include `is_directory: true`. A case-only rename appears as a single `rename` change carrying `from` (the previous spelling) and `path` (the new one). The response reports `change_id` (the cursor to store), `oldest_change_id` (the oldest change still retained), and `truncated`. `truncated: true` means `after` predates the retained log, or is ahead of `change_id` (a server restored from an older backup) — in both cases the change list cannot bring the client up to date, so it must rebuild from `/v1/manifest` rather than advancing its cursor.
- `GET /v1/files/{path}` — download current content and `ETag`.
- `PUT /v1/files/{path}` — upload raw content. Requires `If-None-Match: *` for a new path or `If-Match: "VERSION"` for known state. Parent folders are registered with their own version, so they can later be deleted conditionally. A path that matches stored state except for letter case is funnelled to the stored spelling, which the response echoes in `path`; the server never holds two names that differ only by case.
- `DELETE /v1/files/{path}` — requires `If-Match: "VERSION"`; creates a tombstone and recycle entry. Any letter case of a stored path resolves to that entry.
- `POST /v1/rename` — body `{"from":"old","to":"new","version":"VERSION"}`. A destination that differs from the source only by letter case is renamed in place: state key, version history, child entries, and the file on disk move together. A destination already held by another object under a different case returns `412`.
- `POST /v1/folders` — body `{"path":"folder"}`; persists a directory state.
- `DELETE /v1/folders?path=folder` — requires `If-Match`; deletes the directory recursively. Every file below it is archived to version history and marked recycled first, so the contents stay restorable from Trash, and each nested directory gets a tombstone. The folder itself is flagged as explicitly trashed while its contents are implicit, so the recycle bin lists the folder rather than each file. If archiving fails nothing is deleted and the tree is left untouched.

### Resumable upload

1. `POST /v1/uploads` with `{"path":"file","size":123}` creates a session and returns its `id` and `offset`.
2. `GET /v1/uploads/{id}` returns the durable offset after reconnecting.
3. `PUT /v1/uploads/{id}` sends the next raw chunk with `Content-Range: bytes START-END/TOTAL`.
4. The final chunk must also provide the same `If-Match` or `If-None-Match: *` precondition used by raw v1 PUT. The final response is the normal upload result.
5. `DELETE /v1/uploads/{id}` cancels a session. Inactive session files expire after 24 hours.

Stale preconditions return `412`; missing mutation preconditions return `428`.

## Web file API

- `GET /files/list?path=folder` — immediate directory contents.
- `POST /files/upload` — multipart fields `file` and destination folder `path`.
- `GET /files/download?path=file` — file content.
- `POST /files/download-zip` — body `{"paths":["a.txt","folder"]}`; streams a ZIP of files and whole folders.
- `DELETE /files/delete?path=file` — move a file to trash.
- `POST /files/batch-delete` — body `{"paths":["a.txt","b.txt"]}`. The complete batch is validated and committed atomically; files and metadata are restored if staging or persistence fails.
- `GET /files/search?q=text` — case-insensitive path search across files and folders; returns `{"files":[ENTRY]}` where each entry is `{name, path, is_directory, version, hash?, size?, modified_at}`, sorted by path. Directories are included so a result can be opened like a normal folder.

## Recycle bin

NoDrive follows the Google Drive trash model: an item enters the bin when it is deleted
directly, and children of a deleted folder are recycled implicitly instead of being listed
on their own.

- `GET /recycle` — returns `{"files":[ENTRY]}` where each entry is `{path, version, size, is_directory, modified_at}`. Only explicitly trashed items are listed, folders first, so deleting one folder yields one entry rather than one per file inside it. Files deleted by a syncing client (implicit, with retained versions and no recycled ancestor) are listed as well, so desktop deletes stay restorable from the web Trash.
- `POST /recycle` — restore with body `{"path":"file or folder"}`. Restoring a folder recreates the whole subtree: nested directories are made again and every recycled file below is restored from its newest version. Parent folder tombstones are cleared so restored items are listed again. Responds with `{path, version, is_directory}`.
- `DELETE /recycle?path=file or folder` — permanently remove recycle state and retained versions. For a folder this purges the archives of every recycled file below it.

A normal delete archives current content, removes the live file, writes a sync tombstone, and marks it recycled. Restoring creates a new live version. Permanent deletion cannot be undone by NoDrive.

State written before the Drive trash model is migrated on server start: recycled entries with
no recycled ancestor become explicitly trashed, so previously deleted folders reappear in the
bin, while their children stay implicit. Startup also registers a directory entry for any folder
that holds a live file but has none, which is required for `DELETE /v1/folders` to receive a
matching `If-Match` version.

## Version history

- `GET /versions?path=file` — returns `{"versions":[...]}`.
- `POST /versions` — restore with body `{"path":"file","version":"VERSION"}`.

Current content is archived before overwrite, delete, and rename. Restoring a retained version creates a new current version rather than rewriting history.

Version history is capped at 100 entries per path (`MAX_VERSIONS_PER_FILE`; `0` keeps unlimited history). The oldest entries and their blobs are dropped first, so a frequently edited file cannot fill the server disk.

## Storage statistics

`GET /storage/stats` returns:

```json
{
  "live_files": 4,
  "live_bytes": 1024,
  "recycled_files": 1,
  "versions": 3,
  "version_bytes": 512,
  "total_bytes": 1536
}
```

`total_bytes` includes live file bytes and retained version bytes.

## Activity

`GET /activity?limit=8` returns the most recent changes newest-first (`{"changes":[...]}`), capped at 50.

## Share links

- `GET /shares` — list shares without password hashes or salts.
- `POST /shares` — create a share:

```json
{
  "path": "docs/file.pdf",
  "expires_hours": 24,
  "password": "optional",
  "max_downloads": 3
}
```

`expires_in` in seconds is also accepted. Expiration must be positive. `max_downloads: 0` means unlimited.

- `DELETE /shares?token=TOKEN` — revoke a share.
- `GET /public/share/{token}` — public download. Supply an optional password through `X-Share-Password` or the `password` query parameter.

Tokens contain 32 random bytes encoded URL-safe. Invalid, expired, exhausted, password-mismatched, deleted-file, and unknown shares all return `404`. Prefer the header for passwords because query parameters may appear in logs and browser history.

Password-protected shares are rate limited: after ten wrong passwords a token is blocked for one minute (`429 rate_limited`). Successful downloads reset the counter.

## Legacy change feed

`GET /sync/changes?since=RFC3339` remains available for older clients.

## Security headers

Every response carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and a restrictive `Content-Security-Policy` (`default-src 'self'`, inline styles allowed, no framing).

## Error shape

```json
{"error":"machine_code","message":"human-readable message","code":400}
```
