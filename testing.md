# NoDrive testing

## Automated validation

From the repository root:

```powershell
Set-Location server
go test ./...
go vet ./...
Set-Location ..
node --check web\app.js
cargo test --manifest-path desktop-tauri\src-tauri\Cargo.toml
npm run build --prefix desktop-tauri
```

Build the Windows release and installers with:

```powershell
npm run tauri --prefix desktop-tauri -- build
```

Rust tests cover URL/HTTPS validation, safe paths, endpoint encoding, hashing, old-settings compatibility, selective-sync filtering, global limiting, partial downloads, directory manifests, setting validation, activity deduplication and capping, transfer progress percentages, server-side delete detection, case-preserving delete paths, factory defaults, new-binding detection, and the empty-folder requirement. Go tests cover authentication, v1 conditional mutations, persistence, directory tombstones, resumable uploads, unlimited and capped upload sizes, atomic batch rollback, recycle/restore, versions, search, stats, and protected share links. Startup also verifies trash auto-purge: entries older than 30 days are purged permanently while legacy entries without a timestamp are kept.

Scenario scripts spin up an isolated server on a spare port with a temporary `DATA_DIR`, assert over
HTTP, and clean up after themselves:

```powershell
.\scripts\verify-trash-folder.ps1   # Drive-style folder trash, restore, and purge
.\scripts\verify-stale-delete.ps1   # conditional-delete 412 semantics for files and folders
.\scripts\verify-case-delete.ps1    # one spelling per path: canonical PUT, case-only rename, refused collision, any-case delete
.\scripts\verify-case-sync.ps1      # folder re-spelling re-keys children, keeps the hash, and publishes one rename change
.\scripts\verify-case-merge.ps1     # legacy duplicate spellings are merged on startup; conflicting content is kept
```

Each prints `VERIFY_OK` on success.

## End-to-end checklist

1. Start the server with separate `DATA_DIR` and `STATE_DIR`, then sign in through the web UI.
2. Upload a text file and overwrite it. Confirm version history lists the previous content and restore it.
3. Search by a case-insensitive fragment of its path.
4. Create a share with expiration, password, and a one-download limit. Verify a wrong password fails, one correct download succeeds, a second fails, and revocation removes it from Shares.
5. Delete the file. Confirm Trash lists it, restore it, delete it again, then permanently remove it.
6. Select multiple files and run batch delete. Confirm all successful paths move to Trash.
7. Confirm Dashboard counts storage, rejects an incorrect current password, and accepts a valid password change after restart.
8. Configure `desktop-tauri/` against the server and verify upload, download, delete, reconnect, and conflict-copy behavior.
9. Set include roots and exclusions; confirm paths outside the selected set are neither transferred nor deleted.
10. Set a small bandwidth limit and a positive schedule interval; observe throttled transfer and interval-based cycles while resumed.
11. Restart server and desktop; confirm server state, shares, versions, desktop settings, and sync baseline persist.
12. Trash a server folder whose files are partly missing locally, then resume sync. Confirm the cycle completes instead of stopping at `Delete failed: 412 Precondition Failed`.
13. Point the desktop client at a folder that already contains files and save. Confirm the first bind is refused, then confirm an empty folder is accepted.
14. Run **Settings → Reset client data**. Confirm the destructive button is disabled until `RESET` is typed exactly, then confirm settings, saved password, and activity are cleared, start with Windows is off, synchronized files remain on disk and on the server, and linking a new empty folder downloads the server contents.
15. Sync a file larger than 1 GiB. Confirm it uploads without `413 Request Entity Too Large` (`max_upload_bytes` is `0` unless `MAX_UPLOAD_BYTES` is set) and that a reverse proxy, if present, also permits the body size.

## Known limits

- Batch delete is atomic and has focused rollback tests.
- Empty directory entries are synchronized; platform-specific ACL, owner, and alternate-stream metadata are not.
- Uploads and downloads resume, but content-level delta sync is not implemented.
- Bandwidth is shared across transfer traffic in a sync cycle.
- Recycle bin and version history do not replace an encrypted off-host backup.
- `go test -race` requires a Go environment with CGO enabled.
