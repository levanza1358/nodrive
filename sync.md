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

## Safety invariants

- Treat the persisted baseline as the only evidence that a local path was previously synchronized. A missing baseline is not proof that a local file is safe to delete or overwrite.
- Apply server deletes only when the matching baseline/version proves the local object is the synchronized copy. A local edit newer than the delete survives and goes back up; an older one is replaced.
- Send mutations with the observed server precondition (`If-Match`/`If-None-Match`). A stale precondition means the other side wrote first: refresh state and let the newer write win, never retry an unconditional write.
- Persist baseline and change cursor only after all changes represented by that state are applied and durable locally. The incremental cycle advances the cursor to each change's own `change_id` as that change is applied, so a crash replays at most the change in flight instead of the whole batch. On partial failure, retain the prior cursor so the next cycle can replay idempotently.
- Recheck or safely stage local data around transfers so an edit during upload/download is not mistaken for the bytes that were committed. Never replace a newer local edit with a stale transfer result.
- Adopt a remote change without a transfer when the local file already holds exactly the announced hash; the server echoes an upload change back for bytes the client just sent, and downloading them again would rewrite identical content every cycle.
- Never advance the cursor over changes that were not applied. The server caps its change log, so a
  cursor older than the retained window, or ahead of the server's current id after a backup restore,
  makes `/api/v1/changes` answer `truncated: true`; the client then discards nothing locally and
  rebuilds from a full manifest instead of treating the partial list as complete.
- A stale precondition while downloading one file is not a cycle failure. The client skips that path
  and lets the next cycle pick up the newer version, so one raced file cannot stall every other
  transfer.
- Filtering is symmetric: excluded paths are outside the sync set and must not be transferred, removed, or used to infer deletion of included paths.

## Desktop cycle

1. Load the local baseline and server cursor for the server/folder profile.
2. Scan included local files and calculate SHA-256 hashes.
3. Fetch `/api/v1/manifest` and changes after the saved cursor.
4. Compare local, remote, and baseline states.
5. Upload, download, or delete using conditional requests and ETags. A download accepts a weak
   ETag on the same version: a proxy in front of the server downgrades `"7"` to `W/"7"` for content
   it rewrites, and an exact string compare read every such file as "changed again" and skipped it
   forever (three images never arrived, one warning per cycle, no error).
6. Resolve simultaneous edits by write time: the newer content replaces the older one, with no
   extra file and nothing for the user to answer.
7. Persist the new baseline, cursor, and a checkpoint (`{at, change_id, full}` in
   `sync-state.json`) only after successful reconciliation. The checkpoint is what the desktop shows
   as "Synced to change N", so catching up is a verifiable position rather than a vague timestamp.

Reconcile picks a full pass when the cursor is empty, the last full pass is unknown, or the last
full pass is 30 minutes old; otherwise it asks for changes after the saved cursor.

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

A fixed ignore set is always applied, with no configuration, matching what Google Drive for desktop
skips (`ignore_patterns.cc`): Office and LibreOffice lock files (`~$*`, `.~lock.*#`), OS thumbnails
(`desktop.ini`, `Thumbs.db`, `.DS_Store`, `Icon\r`), editor swap files (`*.swp`), Word owner-file
temps (`~RF<hex>.TMP`), and `EFS<n>.tmp`. An open document therefore does not look edited on every
other device, and neither side ever sees a lock file as content.

Changing filters can leave previously synchronized files on either side; NoDrive intentionally does not delete newly excluded content.

## Schedule and bandwidth

- Sync interval `0`: continuous polling using the normal short loop.
- Positive interval: run a cycle at that many minutes while sync is resumed.
- Local edits do not wait for the interval: a folder watcher debounces the burst a save produces
  (1.5 s of quiet) and wakes the worker immediately. The interval still governs server-side checks,
  so remote changes appear within one interval at most.
- Server edits do not wait either: the client holds an event stream (`GET /api/v1/events`) and turns
  any event into the same immediate wake-up. While the stream is up the fallback poll drops from 5 s
  to 30 s, because an event already covers every change. A stream that cannot be opened (older
  server, buffering proxy) leaves the 5 s poll in charge, so a remote change still lands within one
  poll.
- The watcher ignores the client's own temporary files (`.nodrive-*`, `*.nodrive-part`) and every
  path filtered by include roots or exclusion patterns, and it drops events produced while a cycle
  is running so its own downloads cannot trigger a redundant follow-up cycle.
- Pausing stops automatic cycles until resumed.
- Bandwidth `0`: unlimited.
- Positive bandwidth: aggregate KiB/s limit shared by all uploads and downloads in a sync cycle.

One limiter is shared across transfers in a sync cycle, so aggregate transfer traffic observes the configured rate.

- Downloads on a first bind run in a bounded worker pool (`transfer_parallelism`, default 4, hard
  cap 8). Only the transfer itself runs in a worker; the cycle thread applies every result and writes
  the baseline, so `sync-state.json` keeps a single writer and a delete can never be reordered ahead
  of its upload. A per-file failure stays attached to its own path.
- Files at or above 8 MiB upload as 4 MiB blocks: the client sends only the blocks the server lacks,
  so editing one region costs one block instead of the whole file. A server that predates the block
  endpoints answers `404` and the client falls back to the resumable upload. A `412` on the commit is
  reported like any other precondition failure, so the next cycle retries with the right version.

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
requires an empty folder so existing local files are never mistaken for content to upload. The setup
screen offers that folder (`Choose…` opens a directory picker, prefilled with the app's own default),
and a rejection names the folder it refused. Resetting client data deletes settings, the stored
password, all profile baselines, and logs, leaving synchronized files untouched on both sides so the
user can link a fresh empty folder.

A first bind is read-only towards the server. It pulls the whole server copy in, then lists the
folder **again** before reconciling: the listing taken at the start of the cycle predates those
downloads, so every file just pulled in looks absent locally and the delete arm would mirror that as
a user deletion. On 2026-12-04 that tombstoned 23 files on the server (62 on 2026-12-03); they
survived only in version history. `DeleteAllowance` also refuses deletion outright for that one
cycle, because the wipe guard counts against the baseline and a first bind has none.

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
- A folder rename publishes one `rename` row per moved child, not only the two folder rows. Each
  row carries `from` and `path`, so a client applying the change feed alone (without a full
  reconcile) also moves the files. Directories are emitted before files, sorted so every parent
  folder is created before a child moves into it. Each child row gets a fresh change id: the feed
  is filtered by `id > cursor`, so reusing the child's own version — always older than the cursor —
  would hide the row. The child's `version` and `hash` are unchanged, because its bytes did not
  change.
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

## Simultaneous writes

There is no conflict resolution step. Every path has exactly one current version on each side, and
the later write is the current one:

- A local file whose bytes differ from the baseline was edited here. If the server version was
  written later, it replaces the local file; if the local file is later, it is uploaded over the
  server version.
- Times come from different clocks, so a one-second slack counts a same-moment write as arriving
  from the server. A version with no `modified_at` (an older server) is treated as the later write,
  because its content is what every other device already sees.
- A remote delete competes the same way: an edit newer than the delete puts the file back, an older
  edit is removed with it.
- Nothing is set aside, so no `(conflict …)` copy exists and the desktop has no Conflicts page.

What the scheme does not keep is both halves of a real simultaneous edit: the second writer's bytes
win and the first are gone. Version history on the server still holds the overwritten content for
recovery, which is why the very same bytes are never duplicated on disk under a generated name.

## History survives restart

The activity feed, failed rows, and last sync time are written to
`profiles/<hash>/history.json` next to `sync-state.json`, capped at the same 200 entries. Reopening
the desktop app shows what happened while it was closed instead of an empty feed. The file is written
best-effort and atomically; a read-only profile directory never fails a sync cycle. Saving new
settings switches the profile, so the feed reloads for the new server/folder binding instead of
showing the previous one's transfers.

The change cursor lives in `sync-state.json` as a checkpoint `{at, change_id, full}`. The UI renders
it as `Synced to change N · <time>`, which is the confirmation that the device reached a specific
point in the server history rather than merely having finished a cycle. A full reconcile and a
`truncated` rebuild both write a new checkpoint; `reset_client` clears it along with the binding.

## Five-client expectations

Five computers syncing the same tree is the intended deployment, not an edge case:

- Every client keeps its own baseline and cursor; the server does not track per-device cursors.
- Concurrent edits to one path resolve by write time: five writers end up with one current version,
  and the others are recoverable from the server's version history.
- A client that was offline long enough for the change log to be truncated rebuilds from the
  manifest instead of silently skipping the gap.
- Vector clocks, per-device versioning, and real-time presence are not implemented. Two clients
  editing the same file at the same moment end with the later write on disk and the earlier bytes in
  version history.

## Operational limits

- Uploads use durable chunks and downloads resume through HTTP Range; delta sync is not implemented.
- Transfers run on the blocking background sync worker, never the UI thread.
- Empty directories are represented durably and synchronized.
- Portable directory presence is synchronized; ACL, owner, alternate streams, and platform-specific attributes are not.
- The folder watcher relies on OS notifications; if a platform drops events, the scheduled or
  continuous cycle still detects the change because every included file is hashed each cycle.
- Every incremental cycle hashes each included local file to compare against its baseline, and the full reconcile on schedule/startup hashes the whole tree; there is no mtime shortcut, so an in-place edit that keeps the same byte length is still detected on the next cycle.
- A server backup remains required. `deploy/backup.sh` and `deploy/backup.ps1` encrypt with gpg
  (recipient key or passphrase file) and write a sha256 sidecar that restore verifies before
  decrypting. Recycle bin and version history are not substitutes for off-host backup.
