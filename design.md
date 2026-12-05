# NoDrive architecture

## Components

- `server-rs/`: Rust HTTP server (axum + tokio), no C dependencies beyond what the toolchain ships.
- `web/`: static HTML, CSS, and JavaScript served by the Rust process.
- `desktop-tauri/`: primary Windows client using Tauri 2, Rust, and vanilla TypeScript.

## Storage model

`DATA_DIR` contains current logical files and directories. A separate `STATE_DIR` contains:

- `state.json`: signing secret, monotonically increasing change ID, file and directory states/tombstones, version index, shares, starred paths, per-path comments, and change log.
- `versions/`: immutable archived file content, pruned to `MAX_VERSIONS_PER_FILE` per path (default 100).
- `uploads/`: temporary resumable-upload sessions, automatically expired after 24 hours.
- `blocks/`: open delta-upload sessions, each a JSON file naming a path, size, whole-file hash, and block list; expired after 24 hours.
- `blockstore/`: content-addressed 4 MiB blocks (filename is the SHA-256), pruned at 30 days. A cache, not state: an unreferenced block costs bandwidth to resend, never data.
- `index/`: extracted text cached per file version, keyed by a hash of the path and stamped with the version. Pruned at 30 days; a stale entry is simply re-extracted.

File content is stored by logical path, not content-addressed. Metadata is JSON, not SQLite.
`state.json` is re-marshalled under the write lock on every mutation, so everything added to it
(starred paths, comments) is explicitly bounded.

## Static web serving

The server process serves `web/` directly. `index.html` is rewritten per request so
`/app.js` and `/styles.css` carry a `?v=<sha256[:12]>` of their own content, and
static responses send `Cache-Control: no-cache`. This keeps a browser or CDN
from pairing a new page with an old script after an upgrade.

## Sync protocol

Protocol v1 exposes a manifest containing file and directory states. Mutations use decimal versions and conditional headers:

- Files: raw or resumable upload, download with HTTP Range support, conditional delete.
- Directories: durable create and conditional delete.
- Deleted files and directories remain as tombstones for offline clients.
- `/v1/changes` reports `oldest_change_id` and `truncated`; a client whose cursor is older than the retained log, or ahead of the server (restore from an older backup), rebuilds from the manifest instead of advancing a cursor over unseen changes.

The Tauri worker compares the current local scan, remote manifest, and persisted baseline. SHA-256 verifies file content. Concurrent changes resolve by write time: the later write is the current version. Partial downloads use stable `.nodrive-part` files; resumable uploads use server sessions. Older servers remain compatible through raw file PUT fallback. The worker stores a checkpoint (`{at, change_id, full}`) with the baseline, shown in the UI as `Synced to change N · <time>`, and persists activity history to `profiles/<hash>/history.json`.

A change reaches a client two ways. `GET /api/v1/events` is a Server-Sent Events stream that
announces the newest change ID whenever the log advances (keepalive comment every 20 s, at most 8
subscribers); the client's event thread sets the same dirty flag the folder watcher uses, so the
worker wakes immediately. While the stream is up the fallback poll runs at 30 s instead of 5 s. The
poll remains the whole mechanism for an older server or a proxy that buffers the stream.

Large uploads are block-based. Files at or above 8 MiB are cut into 4 MiB blocks, the client asks
`POST /api/v1/blocks` which of its block hashes the server lacks, and only those are sent before a
commit that proves the whole-file hash. The commit goes through the same conditional path as a raw
PUT, so the precondition, archiving, and version semantics are unchanged.

## Recovery features

Current bytes are archived before overwrite, delete, and rename. Recycle restore and version restore create new current versions. Shares reference live paths and can expire, require a password, enforce a download count, or be revoked.

Optional Office editing routes `.docx`, `.xlsx`, and similar files through Collabora
Online over WOPI (`server-rs/src/office.rs`). It needs two HTTPS origins, is single-user,
and saves through the same versioned mutation path. It is off unless
`COLLABORA_URL` and `NODRIVE_PUBLIC_URL` are set.

## Concurrency and limits

- Server metadata mutation is serialized with a mutex and persisted through temporary-file replacement.
- Batch delete validates all paths first and stages files so filesystem and state failures can roll back the complete batch.
- Desktop network work runs outside the UI thread.
- One cycle-wide bandwidth limiter is shared by all transfers.
- Portable directory presence is synchronized. ACLs, ownership, alternate streams, and platform-specific attributes are intentionally not copied.
