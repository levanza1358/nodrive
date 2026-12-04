# NoDrive: parity with Google Drive

Target: every Google Drive behaviour that matters for a personal cloud, minus Stream/Offline mode
and minus multi-user accounts. This file is the specification and the work order; `sync.md`,
`api.md`, `security.md` stay the description of what actually exists today.

Scope decisions (fixed):

- **Single-user.** One password, one owner, one namespace. Sharing stays link-based. No accounts,
  no roles, no per-path ACL, no invitation flow, no audit log per person.
- **Desktop and web only.** No Android/iOS client. The web UI stays responsive enough for a phone
  browser.
- **No Stream/Offline.** The desktop client mirrors the whole selected tree. Selective sync
  (`include_roots` + `exclude_patterns`) already covers the "only some folders" need; there is no
  per-file "keep on device" toggle.

## Status table

Legend: **done** = shipped and verified · **gap** = behaviour differs from Drive · **todo** =
planned in this document.

| Area | Google Drive | NoDrive today | Status |
|---|---|---|---|
| Two-way mirror | background, both directions | worker + folder watcher, both directions | done |
| Newest write wins | server-side authoritative | timestamp compare, no conflict copies | done |
| Large file upload | resumable, chunked | resumable sessions, 1 MiB chunks | done |
| Resume a download | Range requests | HTTP Range continuation | done |
| Parallel transfers | many files, many connections | `thread::scope` worker pool, `TRANSFER_MAX` 8 | done |
| Delta upload | only changed blocks leave the device | 4 MiB content-addressed blocks, `STATE_DIR/blockstore` | done |
| Change propagation | push channel per client | SSE `/api/v1/events`, 30 s poll fallback | done |
| Selective sync | folder checkboxes, per-file offline | `include_roots`, `exclude_patterns` + server folder picker | done |
| Trash | 30 days, restore, empty trash | recycle bin, 30-day purge, restore, purge | done |
| Version history | 30 days / 100 versions, restore | `MAX_VERSIONS_PER_FILE` (default 100), restore | done |
| Search | name + content index | path substring + `&content=1` text cache in `STATE_DIR/index` | done |
| Share links | permissions, roles, expiry, password | expiry, password, download cap, revoke | done (read-only link by design) |
| Comments | per-file comments, resolve | `POST/GET /api/v1/comments`, resolve, preview panel | done |
| Starred / Recent / Shared | first-class views | `/api/v1/starred`, `/api/v1/recent`, web views | done |
| File locking | co-editing locks | WOPI locks only when Collabora is configured | done (Office only) |
| Offline queue | retries with backoff, visible state | retried on next cycle, failed list in UI | done |
| Disk usage per folder | quota per folder | `folders: [{path,bytes,files}]` in `/api/storage/stats` | done |
| Bandwidth limit | per-device cap | per-transfer cap, shared limiter | done |
| Ignore files | lock files, thumbnails, swap, temps | same fixed set as Drive's `ignore_patterns.cc` | done |
| Scheduled sync | no (always on) | configurable interval | done |
| Mobile, Stream/Offline | exists | out of scope | — |

## Work order

All eight steps shipped in 0.7.3. Each stayed additive: no protocol version bump, and every new
endpoint is behind a capability flag in `/api/config` so an older client or server keeps working.

### 1. Push notification channel (removes the 5 s poll lag)

`GET /api/v1/events` is Server-Sent Events over the Go standard library `http.Flusher`, authenticated
with the same bearer token. It emits one `event: change` with the newest `change_id` whenever the
change log advances, plus a `: keepalive` comment every 20 s. The desktop holds the stream open in
its own thread (`events.rs`) and on an event sets the `fs_dirty` flag the folder watcher uses, so the
worker wakes immediately. Subscribers are capped at 8 (`503 too_many_streams` past it) so an
abandoned connection cannot leak goroutines. The poll stays as the fallback: 30 s while a stream is
connected, 5 s while it is not. `/api/config` reports `capabilities.change_events`.

### 2. Parallel transfers

`fetch_many` runs a `thread::scope` worker pool over a shared queue with `TRANSFER_MAX = 8`; the
setting is `transfer_parallelism` (default 4). Only the pull itself runs in a worker; the caller
applies results and writes the baseline from one thread, so `save_state` stays single-writer and a
delete can never be reordered ahead of its upload. `failed_downloads` stays in the cycle thread.

### 3. Delta upload

Fixed 4 MiB blocks hashed with SHA-256. `POST /api/v1/blocks` opens a session and answers which
blocks the server already holds (`missing: [index…]`); `PUT /api/v1/blocks/<id>/<index>` sends only
those; `POST /api/v1/blocks/<id>/commit` assembles into a temp file, proves the whole-file hash, and
commits through the same conditional path a whole-file PUT uses. The store lives in
`STATE_DIR/blockstore`, addressed by content, pruned at 30 days; sessions expire at 24 h. It is a
cache, not state: losing it costs bandwidth, never data. The client uses it for files ≥ 8 MiB and
falls back to the resumable path when the server answers 404. `/api/config` reports
`capabilities.delta_upload`.

### 4. Folder UI for selective sync

The desktop settings screen lists server folders from the manifest with a checkbox each
(`#pickFoldersButton` → `server_folders` command) and writes the result into `include_roots`.
`exclude_patterns` keeps its text field for wildcards.

### 5. Starred, Recent, Shared

`starred` is a `[]string` in `state.json` behind `GET/POST/DELETE /api/v1/starred`. It is server
state, not a synced file: starring on one device must not create a marker file on another. A star on
a deleted path is kept but not listed, so a restore brings it back for free. `recent` reads the change
log newest-first, once per path, skipping deletions. Both are web views next to Files and Trash;
`Shared` reuses the existing share list.

### 6. Comments

`comments: map[path][]comment` in `state.json`; `comment{id, path, body, created_at, resolved_at}`.
Endpoints `GET/POST /api/v1/comments?path=`, `POST /api/v1/comments/<id>/resolve`,
`DELETE /api/v1/comments/<id>`. Bounded at 4000 bytes per note and 200 notes per path, because
state.json is re-marshalled on every mutation. Shown in the web preview panel and as a count on the
file row. Trashing keeps the comments (the file can come back); the trash purge drops them with the
bytes.

### 7. Content search

Extraction is cached per version in `STATE_DIR/index/`, keyed by a hash of the path and stamped with
the file version, so an unchanged file is never re-read and an edited one is re-extracted once.
`/api/files/search?q=` gains `&content=1`; name matches come back without a `matched` field, content
matches carry `matched: "content"`. Formats: plain text and source, docx/pptx/xlsx/odt/odp/ods (the
document part only), and the text layer of a PDF. A file over 2 MB is not indexed, cached text is
capped at 256 KB, and one query scans at most 20000 files. Extraction runs outside the metadata lock.

### 8. Per-folder usage

`/api/storage/stats` gains `folders: [{path, bytes, files}]`, summed by top-level folder, sorted by
bytes and capped at 20 entries. Each entry on the dashboard links back to that folder.

## Non-goals

- Multi-user accounts, RBAC, per-file permissions, audit log.
- Google Docs-style real-time co-editing. Collabora already covers Office editing when configured.
- Stream/Offline mode.
- Mobile clients.
- Video transcoding, OCR, or photo AI.

## Rules that do not change

Every step above keeps the invariants in `sync.md`: conditional mutations, tombstones, cursor
integrity, no deletion on a first bind, no deletion from an empty or failed scan, atomic state
writes, and recovery of overwritten bytes from version history. A performance feature that weakens
one of those is rejected, not tuned.
