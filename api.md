# NoDrive API

Base URL: `/api`. Unless marked public, endpoints require `Authorization: Bearer TOKEN`.

## Authentication and configuration

- `POST /login` — body `{"password":"..."}`; returns `{"token":"...","expires_in":86400}`.
- `POST /password` — authenticated; body `{"current_password":"...","new_password":"..."}`; persists the new login password.
- `GET /health` — public health check: `{"status":"ok","version":"X.Y.Z"}`, the release the binary was built from (`VERSION` at the repository root).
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
- `GET /v1/files/{path}` — download current content and `ETag`. Answers `Cache-Control: no-cache` so a browser revalidates instead of serving bytes from before the last edit.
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

### Delta upload

For files at or above 8 MiB the client sends only the blocks the server lacks. Blocks are 4 MiB,
hashed with SHA-256, and the store is content-addressed: a block survives at a different path and in
a later version, which is what makes an edit cost one block instead of the whole file.

1. `POST /v1/blocks` with `{"path":"file","size":N,"hash":"<sha256 of whole file>","blocks":["<sha256>",…]}` returns `201 {id, size, block_size, missing:[index…]}`. The block list must have exactly `ceil(size / 4 MiB)` entries; a mismatched list is `400 invalid_blocks`.
2. `PUT /v1/blocks/{id}/{index}` sends one block's raw bytes. Its length must match the position (every block full except the last), and its bytes must hash to the digest claimed in step 1, otherwise `400 block_mismatch`.
3. `POST /v1/blocks/{id}/commit` with the usual `If-Match` / `If-None-Match: *` precondition assembles the file, proves the whole-file hash, and commits through the same path a raw PUT uses. A commit that still lacks blocks answers `409 blocks_missing` with the missing indexes; a file whose assembled hash disagrees with the declared one answers `400 hash_mismatch`.

`GET /v1/meta` reports `capabilities.delta_upload`. A server that predates this answers `404` on
step 1, and the client falls back to the resumable upload. Sessions expire after 24 hours; stored
blocks are pruned after 30 days. The store is a cache, never state: losing it costs bandwidth, not
data.

### Starred

- `GET /v1/starred` — `{"paths":[...]}`. Only live files and folders are listed; a star on a deleted path is kept so a restore brings it back for free.
- `POST /v1/starred` — body `{"path":"…"}`; idempotent. Past 500 entries answers `409 too_many_starred`.
- `DELETE /v1/starred` — body `{"path":"…"}`; idempotent, so a double click costs nothing.

Stars live in server state and are never synced: starring a file on one device must not create a
marker file on another.

### Recent

`GET /v1/recent?limit=20` — the change log newest-first, once per path, skipping deletions.
`limit` is clamped to 1..100. Each entry is `{path, name, is_directory, size, version, modified_at}`.

### Comments

- `GET /v1/comments?path=file` — `{"comments":[{id, path, body, created_at, resolved_at?}]}`, oldest first, capped at the newest 200.
- `POST /v1/comments` — body `{"path":"file","body":"text"}`. `400 invalid_body` for an empty note, `413 comment_too_long` past 4000 bytes, `404 not_found` for a path that does not exist, `409 too_many_comments` past 200 notes on one path.
- `POST /v1/comments/{id}/resolve` — stamps `resolved_at`. The note stays readable; resolving is a state change, not a deletion.
- `DELETE /v1/comments/{id}` — removes the note. A second delete is `404`.

Comments live in server state and never sync. Trashing a file keeps them, because the file can come
back; the trash purge drops them with the bytes.

## Web file API

- `GET /files/list?path=folder` — immediate directory contents.
- `POST /files/upload` — multipart fields `file` and destination folder `path`.
- `GET /files/download?path=file` — file content.
- `POST /files/download-zip` — body `{"paths":["a.txt","folder"]}`; streams a ZIP of files and whole folders.
- `DELETE /files/delete?path=file` — move a file to trash.
- `POST /files/batch-delete` — body `{"paths":["a.txt","b.txt"]}`. The complete batch is validated and committed atomically; files and metadata are restored if staging or persistence fails.
- `GET /files/search?q=text` — case-insensitive path search across files and folders; returns `{"files":[ENTRY]}` where each entry is `{name, path, is_directory, version, hash?, size?, modified_at}`, sorted by path. Directories are included so a result can be opened like a normal folder.
- `GET /files/search?q=text&content=1` — also matches text inside a file. A content match adds `"matched":"content"`. Without `content=1` the document body is never read.

Content extraction covers plain text and source files, `docx`/`pptx`/`xlsx`/`odt`/`odp`/`ods` (the
document part only), and the text layer of a PDF. Results are cached per version in
`STATE_DIR/index/`, so an unchanged file is not re-read and an edited one is re-extracted once. Files
over 2 MB are not indexed, cached text is capped at 256 KB, and one query scans at most 20000 files.

## Recycle bin

NoDrive follows the Google Drive trash model: an item enters the bin when it is deleted
directly, and children of a deleted folder are recycled implicitly instead of being listed
on their own.

- `GET /recycle` — returns `{"files":[ENTRY]}` where each entry is `{path, version, size, is_directory, modified_at}`. Only explicitly trashed items are listed, folders first, so deleting one folder yields one entry rather than one per file inside it. Files deleted by a syncing client (implicit, with retained versions and no recycled ancestor) are listed as well, so desktop deletes stay restorable from the web Trash.
- `POST /recycle` — restore with body `{"path":"file or folder"}`. Restoring a folder recreates the whole subtree: nested directories are made again and every recycled file below is restored from its newest version. Parent folder tombstones are cleared so restored items are listed again. Responds with `{path, version, is_directory}`.
- `DELETE /recycle?path=file or folder` — permanently remove recycle state and retained versions. For a folder this purges the archives of every recycled file below it.
- `DELETE /recycle` (no `path`) — empty the bin. Purges every recycled root in one lock and one state write and answers `{"purged": N}`. Use this instead of looping over the listing: one request per row rewrites `state.json` each time, so a thousand-item bin costs seconds per item instead of a single write.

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
  "total_bytes": 1536,
  "folders": [
    {"path": "docs", "bytes": 900, "files": 3}
  ]
}
```

`total_bytes` includes live file bytes and retained version bytes. `folders` sums live files by
top-level folder, sorted by bytes and capped at 20 entries; a file at the root is not in any bucket.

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
- `GET /s/{short-token}` — public download; the short form is what the web UI copies. Supply an optional
  password through `X-Share-Password` or the `password` query parameter. `GET /public/share/{token}`
  still resolves the same share, so links handed out before the short form existed keep working. The
  token is 11 base64url characters (8 random bytes); older shares keep their 43-character token.

Invalid, expired, exhausted, password-mismatched, deleted-file, and unknown shares all return `404`. Prefer the header for passwords because query parameters may appear in logs and browser history.

Password-protected shares are rate limited: after ten wrong passwords a token is blocked for one minute (`429 rate_limited`). Successful downloads reset the counter.

## Change events

`GET /v1/events` opens a Server-Sent Events stream. The server writes `event: change` with the newest
`change_id` whenever the change log advances, sends `: keepalive` every 20 s, and opens the stream
with the current id so a client that subscribes after a change it has not fetched still learns about
it. At most 8 streams are open at once; a ninth gets `503 too_many_streams`.

The id is only a nudge: the client still fetches `/v1/changes` with its own cursor. A missed event
therefore costs a delayed cycle, never a lost change. Clients that cannot hold a stream keep
polling; `/api/config` advertises `capabilities.change_events`.

## Legacy change feed

`GET /sync/changes?since=RFC3339` remains available for older clients.

## Security headers

Every response carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and a restrictive `Content-Security-Policy` (`default-src 'self'`, inline styles allowed, no framing).

## Error shape

```json
{"error":"machine_code","message":"human-readable message","code":400}
```
