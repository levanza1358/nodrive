# NoDrive architecture

## Components

- `server/`: CGO-free Go standard-library HTTP server.
- `web/`: static HTML, CSS, and JavaScript served by the Go process.
- `desktop-tauri/`: primary Windows client using Tauri 2, Rust, and vanilla TypeScript.
- `desktop/`: legacy WPF client.

## Storage model

`DATA_DIR` contains current logical files and directories. A separate `STATE_DIR` contains:

- `state.json`: signing secret, monotonically increasing change ID, file and directory states/tombstones, version index, shares, and change log.
- `versions/`: immutable archived file content.
- `uploads/`: temporary resumable-upload sessions, automatically expired after 24 hours.

File content is stored by logical path, not content-addressed. Metadata is JSON, not SQLite.

## Sync protocol

Protocol v1 exposes a manifest containing file and directory states. Mutations use decimal versions and conditional headers:

- Files: raw or resumable upload, download with HTTP Range support, conditional delete.
- Directories: durable create and conditional delete.
- Deleted files and directories remain as tombstones for offline clients.

The Tauri worker compares the current local scan, remote manifest, and persisted baseline. SHA-256 verifies file content. Concurrent changes generate conflict copies. Partial downloads use stable `.nodrive-part` files; resumable uploads use server sessions. Older servers remain compatible through raw file PUT fallback.

## Recovery features

Current bytes are archived before overwrite, delete, and rename. Recycle restore and version restore create new current versions. Shares reference live paths and can expire, require a password, enforce a download count, or be revoked.

## Concurrency and limits

- Server metadata mutation is serialized with a mutex and persisted through temporary-file replacement.
- Batch delete validates all paths first and stages files so filesystem and state failures can roll back the complete batch.
- Desktop network work runs outside the UI thread.
- One cycle-wide bandwidth limiter is shared by all transfers.
- Portable directory presence is synchronized. ACLs, ownership, alternate streams, and platform-specific attributes are intentionally not copied.
