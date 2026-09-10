# NoDrive sync

NoDrive uses two-way mirror synchronization between `desktop-tauri/` and the Go server's v1 protocol.

## Durable server state

The server stores logical files in `DATA_DIR` and metadata in a separate `STATE_DIR`:

- `state.json`: file/directory states and tombstones, monotonic change log, versions, shares, and signing secret.
- `versions/`: archived file bytes.
- `uploads/`: temporary resumable-upload sessions.

Every mutation receives a decimal version/change ID. Deletes remain in the manifest as tombstones so offline clients observe them after reconnecting.

Every folder holding a live file has a directory entry with its own version. Writes register missing
parents, and startup backfills any folder that predates that behavior, so conditional folder delete
always has a version to match against.

## Desktop cycle

1. Load the local baseline and server cursor for the server/folder profile.
2. Scan included local files and calculate SHA-256 hashes.
3. Fetch `/api/v1/manifest` and changes after the saved cursor.
4. Compare local, remote, and baseline states.
5. Upload, download, or delete using conditional requests and ETags.
6. Preserve simultaneous edits as conflict copies instead of silently overwriting one side.
7. Persist the new baseline and cursor only after successful reconciliation.

The client retries on later polling cycles after transient failures. Filesystem metadata is not synchronized.

## Folder deletion and trash

The server's recycle bin follows the Google Drive model: deleting a folder marks the folder as
explicitly trashed while the files below it become implicitly recycled. This shapes client
behavior in two ways:

- A directory tombstone from the server removes the local directory only when it is already
  empty. Local files that have not reached the server yet are never destroyed by a remote
  folder delete.
- Restoring a folder from the recycle bin emits `mkdir` changes for every directory in the
  subtree plus `upload` changes for the restored files, so the client rebuilds the tree during
  its next incremental cycle.

## Selective sync

Desktop settings support relative include roots such as:

```text
Documents
Photos/Trips
```

An empty include list mirrors all paths. Include roots cannot contain wildcards.

Exclusion patterns support `*` and `?`, for example:

```text
*.tmp
cache/*
Documents/private/*
```

Filtering is applied to local scans, remote manifest entries, and reconciliation keys. Excluded paths are not transferred or deleted. Paths must be relative and cannot contain empty, `.` or `..` components.

Changing filters can leave previously synchronized files on either side; NoDrive intentionally does not delete newly excluded content.

## Schedule and bandwidth

- Sync interval `0`: continuous polling using the normal short loop.
- Positive interval: run a cycle at that many minutes while sync is resumed.
- Pausing stops automatic cycles until resumed.
- Bandwidth `0`: unlimited.
- Positive bandwidth: aggregate KiB/s limit shared by all uploads and downloads in a sync cycle.

One limiter is shared across transfers in a sync cycle, so aggregate transfer traffic observes the configured rate.

## Activity reporting

Activity is deduplicated per path in the desktop UI, matching the Drive desktop client: one row per
file, showing only the latest action. `nodrive.log` remains append-only so no event is lost.

Transfers in flight publish a progress row with `active: true`, a percentage, and transferred and
total byte counts. Progress is measured as `offset + bytes read`, so resumed downloads report their
true position. `total` is absent for incremental changes that carry `size: -1`, in which case only
transferred bytes are shown. Emission is limited to whole-percent changes or a 200 ms interval, and
leftover active rows are cleared when a cycle ends.

## Binding and reset

A server/folder pair is a binding, identified by a profile directory derived from the server URL and
the canonical folder path. A binding is new until its profile stores `sync-state.json`; the first bind
requires an empty folder so existing local files are never mistaken for content to upload. Resetting
client data deletes settings, the stored password, all profile baselines, and logs, leaving
synchronized files untouched on both sides so the user can link a fresh empty folder.

## Stale baseline and 412

Conditional deletes carry the baseline version. If the server has already moved past that version —
typically because the path was trashed server-side — the request returns `412 Precondition Failed`
and can never succeed on retry. The client therefore skips deletes for paths that already have a
server-side `delete` change, treats a `412` as recoverable by dropping the baseline entry and
continuing the cycle, and clears baseline entries when a server `delete` arrives even if the local
file was already gone. A `412` is correct server behavior; the defect was the client turning it into
a permanent sync failure.

A full reconcile no longer records a baseline for paths that exist only as a server tombstone
(deleted remotely, absent locally). Such an entry has a version but an empty hash, so the next
incremental cycle read it as a local deletion and re-sent a `DELETE` for a file the client never
held — producing a flood of bogus `Deleted remotely` activity right after a factory reset. Deletes
now require both a version and a non-empty hash (`has_remote_content`).

## Path spelling across case-sensitive and case-insensitive filesystems

Content identity is the SHA-256 hash, never the name. The name is a separate, single-valued
attribute: exactly one spelling exists per object, and the client's spelling wins.

A Linux server filesystem distinguishes `Other.zip` from `other.zip`; Windows cannot hold both. The
server therefore never creates a second entry that differs only by letter case:

- Every path-taking endpoint resolves its path through `canonical`, which replaces each segment with
  the spelling already in state when the two differ only by case. That covers v1 `PUT`/`DELETE`,
  upload sessions, folder mutations, and the legacy web upload, download, and delete handlers. A
  `DELETE` under any spelling reaches the stored entry, and the `PUT` response echoes the stored
  `path`. Creating a second spelling of a live file is refused with `412`, because the canonicalized
  `PUT` sees the existing entry and `If-None-Match: *` cannot hold.
- Case folding uses Unicode rules (`strings.ToLower` on the server, `to_lowercase` in the client),
  so `Éclair.txt` and `éclair.txt` are treated as one name too.
- `POST /api/v1/rename` accepts a case-only rename and performs it in place: the state key, the
  version history key, any child entries, and the file on disk all move together, and one `rename`
  change is recorded carrying both `from` and `path`. It refuses (`412`) a destination already held
  by a different object under another case, since no client could keep the two apart.
- Parent segments of a rename destination are canonicalized too, so a rename cannot fork a second
  directory that differs only by case.
- On startup `collapseCaseDuplicatesUnlocked` reduces each case-folded path to one spelling. The
  spelling the filesystem actually uses wins (`physicalSpelling`), then a live entry beats a
  tombstone, then the newest version. It removes only redundancy: shadowing tombstones, live
  directories merged into the survivor with their children moved, and live files whose hash is
  identical. Files whose content genuinely differs are kept and logged as `case conflict`, because
  choosing which bytes to discard is the user's decision. Where the data volume is itself
  case-insensitive, both keys already name one file, so only the redundant state entry is dropped.

The client keeps the server's spelling in `Baseline.path` (baseline keys stay lowercased for
matching) and repairs drift instead of transferring bytes: when the hash matches but the spelling
differs, it sends the rename rather than an upload or delete. Incoming `rename` changes move the
local file and update the baseline. `spelling_drifted` gates this to case-only differences.

Two client-side rules keep a stubborn server from stalling the sync:

- If the rename is refused, the client adopts the server's spelling for the local file
  (`adopt_server_spelling`, logged as `Adopted server spelling`) instead of retrying every cycle.
  One side always yields, so the two converge.
- A manifest that still lists two spellings of one name no longer aborts the whole cycle. The better
  candidate wins (live over tombstone, then newest version) and the other is reported as
  `Ignored duplicate spelling`, so one unresolved pair cannot strand every other file.

One caveat remains: renaming a file only by case on Windows is not reported by the filesystem as a
content change, so the drift is repaired on the next reconcile pass rather than instantly. The end
state is identical either way.

`scripts/verify-case-delete.ps1` covers canonicalized `PUT`, case-only rename on disk and in state,
the refused case collision, and delete under a different spelling. `scripts/verify-case-sync.ps1`
covers a folder re-spelling: children are re-keyed, the file moves on disk, the hash is unchanged,
one `rename` change is published, and reads and deletes still resolve under any case.
`scripts/verify-case-merge.ps1` injects legacy duplicates and asserts the startup merge, including
that conflicting content survives.

## Conflict behavior

Conditional mutation protects against stale writes. If both local and server content changed since the baseline, the client records a conflict and keeps an additional conflict copy for manual review. Version history on the server provides another recovery path for overwritten or deleted file content.

## Operational limits

- Uploads use durable chunks and downloads resume through HTTP Range; delta sync is not implemented.
- Transfers run on the blocking background sync worker, never the UI thread.
- Empty directories are represented durably and synchronized.
- Portable directory presence is synchronized; ACL, owner, alternate streams, and platform-specific attributes are not.
- The incremental cycle hashes only files that are new or have no remote version; an in-place edit that keeps the same byte length is picked up by the next full reconcile, which runs on schedule and at startup.
- A server backup remains required. Recycle bin and version history are not substitutes for off-host backup.
