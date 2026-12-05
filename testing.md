# NoDrive testing

## Automated validation

From the repository root:

```powershell
cargo test --manifest-path server-rs\Cargo.toml
node --check web\app.js
cargo test --manifest-path desktop-tauri\src-tauri\Cargo.toml
npm run build --prefix desktop-tauri
```

The 105 server tests that used to live in `server/*_test.go` were ported one-for-one into
`server-rs/tests/` with the same names and coverage, and `scripts/verify-rust-parity.sh` compares the
Rust replies against the last Go binary and prints `PARITY_OK`.

Build the Windows release and installers with:

```powershell
npm run tauri --prefix desktop-tauri -- build
```

On a machine without the MSVC toolchain, run the **Windows client** workflow
(`.github/workflows/windows-client.yml`) from the Actions tab; it builds the
portable exe plus NSIS and MSI installers and uploads them as the
`NoDrive-windows` artifact.

Rust tests cover URL/HTTPS validation, safe paths, endpoint encoding, hashing, old-settings compatibility, selective-sync filtering, global limiting, partial downloads, directory manifests, setting validation, activity deduplication and capping, transfer progress percentages, server-side delete detection, case-preserving delete paths, factory defaults, new-binding detection, the empty-folder requirement, and the incremental-apply safety rules: a locally edited file survives a remote upload or delete as a conflict copy, an unedited file is replaced, an untracked local file is never overwritten, and each change carries the `change_id` used to advance the cursor; an upload echoed back as a remote change is adopted without re-downloading identical bytes. The conflict actions are covered by `conflict_choice_keeps_or_discards_only_the_preserved_copy` (keep-mine replaces the file and keep-server removes only the preserved copy, while traversal paths and unknown actions are rejected), and the watcher by `ignores_temp_files_and_filtered_paths` (`.nodrive-*`, `*.nodrive-part`, and excluded paths never trigger a cycle) plus `debounces_until_the_burst_is_quiet` (a save burst triggers one wake-up after 1.5 s of quiet). The ported server tests cover authentication, v1 conditional mutations, persistence, directory tombstones, resumable uploads, unlimited and capped upload sizes, atomic batch rollback, recycle/restore (including a recycled entry reporting the archived size), versions, search including folders, stats, protected share links (header or `?password=`), startup case-duplicate collapsing on case-sensitive and case-insensitive volumes, and password bootstrap from `NODRIVE_PASSWORD`. Startup also verifies trash auto-purge: entries older than 30 days are purged permanently while legacy entries without a timestamp are kept. Added with the reliability work: `TestChangesReportTruncatedFeed` and `TestEmptyChangeLogWithCursorIsTruncated` (a cursor older than the retained window reports `truncated` with `oldest_change_id`, one inside it does not, and an up-to-date cursor reports nothing), `TestCursorAheadOfServerIsTruncated` (a cursor beyond the server's current id, the restored-from-older-backup case, also forces a rebuild), `TestVersionHistoryIsCapped` (history stops at the cap and dropped blobs are removed from disk), `TestVersionHistoryCanBeUnlimited` (`MAX_VERSIONS_PER_FILE=0`), and `TestIndexReferencesHashedAssets` plus `TestStaticAssetsAreRevalidated` (served `index.html` points at `?v=` hashed asset URLs and static responses send `no-cache`). Rust adds `changes_response_reports_truncation_with_legacy_default`, `checkpoint_survives_state_round_trip`, `machine_names_are_filename_safe`, `history_survives_a_restart`, and `history_is_written_atomically`.

When `cargo`/`node` are not installed on the host, the checks can run in containers against
a bind-mounted checkout, for example:

```bash
podman run --rm -v "$PWD":/src:Z -w /src/server-rs -e CARGO_TARGET_DIR=/tmp/nt \
    localhost/nodrive-verify:latest cargo test
# CARGO_TARGET_DIR keeps build output out of the bind mount; a repo-local target/ built by a
# different toolchain makes tauri-build fail to find its generated permission files.
podman run --rm -v "$PWD":/src:Z -w /src/desktop-tauri/src-tauri \
    -e CARGO_HOME=/tmp/cargo -e CARGO_TARGET_DIR=/tmp/nt \
    localhost/nodrive-verify:latest cargo test --lib
podman run --rm -v "$PWD/web":/w:Z -w /w docker.io/library/node:20-alpine node --check app.js
```


Scenario scripts spin up an isolated server on a spare port with a temporary `DATA_DIR`, assert over
HTTP, and clean up after themselves:

```powershell
.\scripts\verify-trash-folder.ps1   # Drive-style folder trash, restore, and purge
.\scripts\verify-stale-delete.ps1   # conditional-delete 412 semantics for files and folders
.\scripts\verify-case-delete.ps1    # one spelling per path: canonical PUT, case-only rename, refused collision, any-case delete
.\scripts\verify-case-sync.ps1      # folder re-spelling re-keys children, keeps the hash, and publishes one rename change
.\scripts\verify-case-merge.ps1     # legacy duplicate spellings are merged on startup; conflicting content is kept
```

On Linux/macOS, `scripts/verify-two-way-sync.sh` needs a server binary
(`SERVER_BIN=server-rs/target/release/nodrive-server`) and asserts a full two-way round trip between
two mirror clients: create/edit/delete propagation, idempotent cursor replay, stale-precondition
`412`, a local edit that survives a remote delete, and simultaneous edits keeping both contents.

Each prints `VERIFY_OK` on success.

## Reliability checks worth repeating

Run these against a scratch server before shipping:

1. **Cursor gap rebuild.** Sync a client, stop the server, delete `state.json`'s change log tail
   (or set `after=0` on a server whose log was pruned), and start the client. It logs "Server history
   moved past this device" and rebuilds from the manifest instead of silently skipping changes.
2. **Stale precondition during download.** Change a file on the server between the manifest request
   and the download of a later file in the same cycle. The cycle finishes; the raced path is reported
   as a skipped stale download and repaired next cycle.
3. **Restart keeps history.** Close and reopen the desktop app. Activity, failed, and conflict rows
   are still there and the overview reads `Synced to change N · <time>`.
4. **Version retention.** Edit one file more than `MAX_VERSIONS_PER_FILE` times and confirm
   `versions/` does not grow past the cap.

Backups round-trip without running the server:

```sh
export GNUPGHOME=$(mktemp -d) && chmod 700 "$GNUPGHOME"
printf '%s\n' "$(head -c 32 /dev/urandom | base64)" >"$GNUPGHOME/pass" && chmod 600 "$GNUPGHOME/pass"
NODRIVE_BACKUP_PASSPHRASE_FILE="$GNUPGHOME/pass" deploy/backup.sh /tmp/backup.tar.gz.gpg data state
file /tmp/backup.tar.gz.gpg            # PGP symmetrically encrypted data (AES256)
NODRIVE_BACKUP_PASSPHRASE_FILE="$GNUPGHOME/pass" deploy/restore.sh /tmp/backup.tar.gz.gpg /tmp/out
```

Also verify that a corrupted `.sha256`, a wrong passphrase, an existing output name, an output inside
`DATA_DIR`, and a non-empty restore destination each stop the script before touching any data.
`backup.ps1`/`restore.ps1` mirror these checks but have not been executed here because PowerShell is
not installed in the test environment.

## End-to-end checklist

1. Start the server with separate `DATA_DIR` and `STATE_DIR`, then sign in through the web UI.
2. Upload a text file and overwrite it. Confirm version history lists the previous content and restore it.
3. Search by a case-insensitive fragment of its path. Confirm folders appear in the results and clicking one opens it in the Files view with matching breadcrumbs and an enabled back button. Confirm an empty result shows the search empty state, not the upload prompt.
4. Create a share with expiration, password, and a one-download limit. Verify a wrong password fails, one correct download succeeds, a second fails, and revocation removes it from Shares.
5. Delete the file. Confirm Trash lists it, restore it, delete it again, then permanently remove it.
6. Select multiple files and run batch delete. Confirm all successful paths move to Trash.
7. Confirm Dashboard counts storage, rejects an incorrect current password, and accepts a valid password change after restart.
8. Configure `desktop-tauri/` against the server and verify upload, download, delete, reconnect, and conflict-copy behavior. Edit a tracked file outside the client, save it repeatedly, and confirm one sync cycle runs about 1.5 s after the last save rather than waiting for the schedule interval.
9. Set include roots and exclusions; confirm paths outside the selected set are neither transferred nor deleted, and that editing an excluded file does not start a cycle.

10. Edit the same file on both sides so a conflict is created. Confirm the Conflicts page shows the preserved copy path, **Keep mine** makes the local copy current and uploads it, and **Discard my copy** needs a second click before removing the preserved copy. Confirm the other file is untouched.
11. Set a small bandwidth limit and a positive schedule interval; observe throttled transfer and interval-based cycles while resumed.
12. Restart server and desktop; confirm server state, shares, versions, desktop settings, and sync baseline persist.
13. Trash a server folder whose files are partly missing locally, then resume sync. Confirm the cycle completes instead of stopping at `Delete failed: 412 Precondition Failed`.
14. Point the desktop client at a folder that already contains files and save. Confirm the first bind is refused, then confirm an empty folder is accepted.
15. Run **Settings → Reset client data**. Confirm the destructive button is disabled until `RESET` is typed exactly, then confirm settings, saved password, and activity are cleared, start with Windows is off, synchronized files remain on disk and on the server, and linking a new empty folder downloads the server contents.
16. Sync a file larger than 1 GiB. Confirm it uploads without `413 Request Entity Too Large` (`max_upload_bytes` is `0` unless `MAX_UPLOAD_BYTES` is set) and that a reverse proxy, if present, also permits the body size.
17. With Compose profile `office` enabled and HTTPS hostnames configured, open/edit DOCX, XLSX, and PPTX. Verify saves appear in NoDrive version history; a stale concurrent update must fail safely, unauthenticated WOPI calls must be rejected, and non-Office files must remain on their existing preview/download paths.

## Known limits

- Batch delete is atomic and has focused rollback tests.
- Empty directory entries are synchronized; platform-specific ACL, owner, and alternate-stream metadata are not.
- Uploads and downloads resume, but content-level delta sync is not implemented.
- Bandwidth is shared across transfer traffic in a sync cycle.
- Recycle bin and version history do not replace an encrypted off-host backup.
- The server suite is `cargo test --manifest-path server-rs/Cargo.toml`; `scripts/verify-rust-parity.sh`
  needs the last Go binary to compare against.
