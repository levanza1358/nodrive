//! Startup repair and periodic sweeps: trash retention, change-log capping, tombstone pruning, disk
//! reconciliation, missing-directory registration and the legacy trash upgrade. Every one of these
//! changes what the manifest reports, so each rule is copied from the Go server rather than invented.

use std::io;

use chrono::{Duration, Utc};

use crate::paths;
use crate::server::{file_hash, now, AppState};
use crate::state::{Change, DirectoryState, FileState, Metadata};

pub const MAX_CHANGES: usize = 5000;
const TRASH_RETENTION_DAYS: i64 = 30;
const TOMBSTONE_AGE_HOURS: i64 = 24;

/// Permanently drop recycle-bin roots older than the retention window. Only explicit roots age out;
/// their implicit children go with them.
pub fn purge_expired_trash_locked(app: &AppState, meta: &mut Metadata, at: chrono::DateTime<Utc>) {
    let cutoff = at - Duration::days(TRASH_RETENTION_DAYS);
    // Go skipped rows with a zero `ModifiedAt` (`!ModifiedAt.IsZero()`): a legacy row has no age to
    // measure, so it cannot have expired. Zero time sorts before any cutoff, so without this guard
    // every freshly migrated entry would be purged on the first boot.
    let aged =
        |stamp: &chrono::DateTime<Utc>| !crate::state::is_zero_time(stamp) && *stamp < cutoff;
    let mut roots: Vec<String> = Vec::new();
    for (path, dir) in &meta.directories {
        if dir.deleted && dir.recycled && dir.explicitly_trashed && aged(&dir.modified_at) {
            roots.push(path.clone());
        }
    }
    for (path, st) in &meta.files {
        if st.deleted
            && st.recycled
            && st.explicitly_trashed
            && !app.has_recycled_ancestor(meta, path)
            && app.deleted_parent(meta, path).is_empty()
            && aged(&st.modified_at)
        {
            roots.push(path.clone());
        }
    }
    let count = roots.len();
    for root in roots {
        app.purge_subtree_locked(meta, &root);
    }
    if count > 0 {
        eprintln!("trash: purged {count} expired entries");
    }
}

/// Bound `state.json` on every write: the change log is capped and deletion rows nothing needs go.
pub fn prune_meta_locked(app: &AppState, meta: &mut Metadata) {
    if meta.changes().len() > MAX_CHANGES {
        let changes = meta.changes_mut();
        let start = changes.len() - MAX_CHANGES;
        *changes = changes[start..].to_vec();
    }
    prune_dead_shares(meta);
    prune_tombstones_locked(app, meta);
}

/// A share whose file is gone — deleted, renamed, or purged — serves nothing: `check_share` already
/// answers 404 for it, so leaving the row behind only shows the owner a link that looks alive.
fn prune_dead_shares(meta: &mut Metadata) {
    if meta.shares.is_empty() {
        return;
    }
    let dead: Vec<String> = meta
        .shares
        .iter()
        .filter(|(_, sh)| !meta.files.get(&sh.path).map(|st| !st.deleted).unwrap_or(false))
        .map(|(token, _)| token.clone())
        .collect();
    for token in dead {
        meta.shares.remove(&token);
    }
}

/// A tombstone is still needed when a retained change row announces it, a version blob holds
/// restorable content, or it belongs to the recycle bin.
fn prune_tombstones_locked(app: &AppState, meta: &mut Metadata) {
    if meta.changes().is_empty() && meta.files.is_empty() {
        return;
    }
    let announced: std::collections::HashSet<String> =
        meta.changes().iter().map(|c| c.path.clone()).collect();
    let recycled: std::collections::HashSet<String> = meta
        .directories
        .iter()
        .filter(|(_, d)| d.deleted && d.recycled)
        .map(|(p, _)| p.clone())
        .collect();
    // Only a folder that actually holds archived content protects its children: an emptied bin
    // leaves recycled flags behind with nothing to restore.
    let mut restorable: std::collections::HashSet<String> = std::collections::HashSet::new();
    for path in meta.versions.keys() {
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            restorable.insert(parts[..i].join("/"));
        }
    }
    let old = now() - Duration::hours(TOMBSTONE_AGE_HOURS);
    let under_recycled = |path: &str| -> bool {
        let mut idx = path.rfind('/');
        while let Some(i) = idx {
            if i == 0 {
                break;
            }
            let ancestor = &path[..i];
            if recycled.contains(ancestor) && restorable.contains(ancestor) {
                return true;
            }
            idx = ancestor.rfind('/');
        }
        false
    };

    let files: Vec<String> = meta
        .files
        .iter()
        .filter(|(path, st)| {
            if !st.deleted || announced.contains(*path) || st.recycled || st.explicitly_trashed {
                return false;
            }
            if under_recycled(path) {
                return false;
            }
            if meta.versions.get(*path).map(|v| !v.is_empty()).unwrap_or(false) {
                return false;
            }
            // A zero time means "written before deletion times existed"; Go skipped those rows
            // (`ModifiedAt.IsZero()`), and zero time would otherwise sort as ancient.
            !crate::state::is_zero_time(&st.modified_at) && st.modified_at <= old
        })
        .map(|(p, _)| p.clone())
        .collect();
    for path in files {
        meta.files.remove(&path);
    }

    let dirs: Vec<String> = meta
        .directories
        .iter()
        .filter(|(path, dir)| {
            if !dir.deleted || announced.contains(*path) || under_recycled(path) {
                return false;
            }
            if dir.recycled && dir.explicitly_trashed && restorable.contains(*path) {
                return false;
            }
            if dir.modified_at > old || crate::state::is_zero_time(&dir.modified_at) {
                return false;
            }
            // The physical folder may still be on disk; dropping the row is what strands it.
            if let Ok(physical) = app.safe_path(path, false) {
                if std::fs::metadata(&physical).is_ok() {
                    return false;
                }
            }
            true
        })
        .map(|(p, _)| p.clone())
        .collect();
    for path in dirs {
        meta.directories.remove(&path);
    }
}

/// Repair live metadata whose bytes are gone: restore from a version blob when possible, otherwise
/// retire the row. Bytes the metadata never recorded are left alone.
pub fn reconcile_disk(app: &AppState) -> io::Result<()> {
    let mut meta = app.meta.lock().unwrap();
    let versioned = |meta: &Metadata, hash: &str| -> bool {
        if hash.is_empty() {
            return false;
        }
        meta.versions
            .values()
            .flatten()
            .any(|v| v.hash.eq_ignore_ascii_case(hash))
    };
    let mut inserts: Vec<(String, FileState, Change)> = Vec::new();
    let paths: Vec<String> = meta.files.keys().cloned().collect();
    for path in paths {
        let st = meta.files[&path].clone();
        if st.deleted {
            continue;
        }
        if let Some(dir) = meta.directories.get(&path).cloned() {
            if !dir.deleted {
                eprintln!("reconcile: {path} is listed as both a file and a folder; dropping the folder row");
                meta.directories.remove(&path);
            }
        }
        let Ok(physical) = app.safe_path(&path, false) else {
            continue;
        };
        match std::fs::metadata(&physical) {
            Ok(_) => continue,
            Err(e) if e.kind() != io::ErrorKind::NotFound => continue,
            Err(_) => {}
        }
        let mut restored = false;
        if let Some(entries) = meta.versions.get(&path) {
            for v in entries.iter().rev() {
                let source = app.versions_dir().join(&v.blob);
                match std::fs::metadata(&source) {
                    Ok(m) if m.len() as i64 == st.size => {}
                    _ => continue,
                }
                if let Some(parent) = physical.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        eprintln!("reconcile: cannot recreate {path}: {e}");
                        break;
                    }
                }
                if let Err(e) = install_copy(&source, &physical) {
                    eprintln!("reconcile: cannot restore {path}: {e}");
                    break;
                }
                eprintln!("reconcile: restored {path} from version {}", v.version);
                restored = true;
                break;
            }
        }
        if restored {
            continue;
        }
        if versioned(&meta, &st.hash) {
            eprintln!("reconcile: {path} is missing from disk and only in version history");
            continue;
        }
        meta.next_change_id += 1;
        let version = meta.next_change_id.to_string();
        let ts = now();
        let tombstone = FileState {
            version: version.clone(),
            hash: String::new(),
            size: 0,
            deleted: true,
            recycled: false,
            explicitly_trashed: false,
            modified_at: ts,
        };
        inserts.push((
            path.clone(),
            tombstone,
            Change {
                change_id: version.clone(),
                path: path.clone(),
                from: String::new(),
                action: "delete".into(),
                version,
                hash: String::new(),
                is_directory: false,
                timestamp: ts,
            },
        ));
        eprintln!("reconcile: {path} was missing from disk with no content anywhere; dropped");
    }
    for (path, st, change) in inserts {
        meta.files.insert(path, st);
        meta.changes_mut().push(change);
    }
    app.save_locked(&mut meta)
}

/// Write `source` to `destination` through a temporary file, so a crash leaves either the old file or
/// the new one.
pub fn install_copy(source: &std::path::Path, destination: &std::path::Path) -> io::Result<()> {
    let temporary = destination.with_extension("nodrive-restore");
    std::fs::copy(source, &temporary)?;
    match std::fs::rename(&temporary, destination) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&temporary);
            Err(e)
        }
    }
}

/// Give every folder holding a live file a directory entry, so `DELETE /v1/folders` has a version to
/// condition on. Legacy uploads only recorded file state.
pub fn register_missing_directories_locked(_app: &AppState, meta: &mut Metadata) {
    let mut needed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (path, st) in &meta.files {
        if st.deleted {
            continue;
        }
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            needed.insert(parts[..i].join("/"));
        }
    }
    let mut missing: Vec<String> = needed
        .into_iter()
        .filter(|p| !meta.directories.contains_key(p))
        .collect();
    missing.sort();
    let ts = now();
    for path in missing {
        meta.next_change_id += 1;
        let version = meta.next_change_id.to_string();
        meta.directories.insert(
            path.clone(),
            DirectoryState {
                version: version.clone(),
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: ts,
            },
        );
        meta.changes_mut().push(Change {
            change_id: version.clone(),
            path,
            from: String::new(),
            action: "mkdir".into(),
            version,
            hash: String::new(),
            is_directory: true,
            timestamp: ts,
        });
    }
}

/// Upgrade pre-recycle-model metadata so old tombstones are reachable from the bin again.
pub fn migrate_trash_locked(app: &AppState, meta: &mut Metadata) {
    let mut archived: std::collections::HashSet<String> = std::collections::HashSet::new();
    for path in meta.versions.keys() {
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            archived.insert(parts[..i].join("/"));
        }
    }
    let dir_paths: Vec<String> = meta.directories.keys().cloned().collect();
    for path in dir_paths {
        let dir = meta.directories[&path].clone();
        if dir.deleted && !dir.recycled {
            // A row from before deletion times were recorded has a zero timestamp; a folder emptied
            // out of the bin has a time but no archived content.
            if !archived.contains(&path) && !crate::state::is_zero_time(&dir.modified_at) {
                continue;
            }
            let mut updated = dir;
            updated.recycled = true;
            updated.explicitly_trashed = app.deleted_parent(meta, &path).is_empty();
            meta.directories.insert(path, updated);
        }
    }
    let file_paths: Vec<String> = meta.files.keys().cloned().collect();
    for path in file_paths {
        let st = meta.files[&path].clone();
        if !st.deleted || !st.recycled || st.explicitly_trashed {
            continue;
        }
        if !app.has_recycled_ancestor(meta, &path) {
            let mut updated = st;
            updated.explicitly_trashed = true;
            meta.files.insert(path, updated);
        }
    }
    // Emptying the bin drops the blobs but keeps the tombstones and their times: a root with a time
    // but no archived content cannot be restored, so it must leave the bin.
    for (path, dir) in meta.directories.iter_mut() {
        if dir.deleted
            && dir.recycled
            && dir.explicitly_trashed
            && !crate::state::is_zero_time(&dir.modified_at)
            && !archived.contains(path)
        {
            dir.recycled = false;
            dir.explicitly_trashed = false;
        }
    }
    for (path, st) in meta.files.iter_mut() {
        if st.deleted
            && st.recycled
            && st.explicitly_trashed
            && !crate::state::is_zero_time(&st.modified_at)
            && meta.versions.get(path).map(|v| v.is_empty()).unwrap_or(true)
            && !meta.versions.contains_key(path)
        {
            st.recycled = false;
            st.explicitly_trashed = false;
        }
    }
    let _ = (paths::parent_dir, file_hash);
}

/// Hashes the live bytes behind a state key, falling back to the recorded hash.
pub fn file_hash_state(app: &AppState, meta: &Metadata, path: &str) -> String {
    if let Ok(p) = app.safe_path(path, false) {
        let h = file_hash(&p);
        if !h.is_empty() {
            return h;
        }
    }
    meta.files.get(path).map(|s| s.hash.clone()).unwrap_or_default()
}
