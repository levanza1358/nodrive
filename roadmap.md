# NoDrive roadmap

## Implemented

- [x] CGO-free Go server with durable sync protocol v1.
- [x] Static responsive web file manager with light/dark themes.
- [x] Tauri 2 Windows desktop mirror client.
- [x] Conditional mutation, tombstones, persistent cursor, and conflict copies.
- [x] Recycle bin with restore and permanent deletion.
- [x] File version history and restore.
- [x] Case-insensitive path search.
- [x] Storage dashboard.
- [x] Web multi-select and batch deletion.
- [x] Expiring, optional-password, optional-download-limit share links.
- [x] Desktop selective sync include roots and wildcard exclusions.
- [x] Desktop per-transfer bandwidth limit and configurable sync interval.
- [x] Folder watcher that wakes the worker shortly after local edits settle.
- [x] Windows release builds with NSIS/MSI configuration.
- [x] Windows installers built on GitHub Actions (`windows-client.yml`), including portable exe.
- [x] Linux desktop build: binary plus deb/rpm packages.
- [x] Change-log gap detection (`oldest_change_id`/`truncated`) with client-side full rebuild.
- [x] Sync checkpoint (`Synced to change N`) and activity/conflict history persisted across restarts.
- [x] Optional Collabora/WOPI Office editing behind HTTPS.
- [x] Version history retention cap (`MAX_VERSIONS_PER_FILE`).
- [x] Content-hashed static asset URLs so a CDN cannot serve a stale `app.js`.

## Validation and release

- [x] Focused Go server tests for new file-management features and persistence.
- [x] Rust tests for desktop filtering, validation, and backward-compatible settings.
- [x] Static web syntax validation and browser smoke testing.
- [x] Windows installers produced by CI and verified as PE executables.
- [ ] Repeat full desktop ↔ server ↔ web tests on a clean Windows machine.
- [ ] Test large files and large directory trees under realistic network conditions.
- [ ] Run race detection in a CGO-enabled Go environment.
- [ ] Sign Windows installers and executable for distribution.

## Future work

- [x] Transactional rollback semantics for batch deletion.
- [x] Durable empty-directory synchronization.
- [x] Chunked resumable uploads and Range-based resumed downloads.
- [x] Shared desktop bandwidth limiting.
- [x] Configurable Authenticode signing script.
- [x] Recycle entries older than 30 days are purged at server startup.
- [x] Version history retention cap (`MAX_VERSIONS_PER_FILE`, default 100).
- [ ] macOS packaging.
- [ ] Five-client (5 komputer) smoke harness across real machines.

NoDrive currently remains a single-user personal cloud. Multi-user accounts, collaborative editing, and mobile clients are outside the implemented scope.
