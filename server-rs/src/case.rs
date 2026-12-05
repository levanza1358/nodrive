//! Case-duplicate repair at startup. State written before path canonicalisation can hold two
//! spellings of one object; leaving them lets a stale spelling resurface in lookups and keeps a
//! Windows client, which cannot hold both names, from ever settling. Only redundancy is removed: a
//! live file whose content genuinely differs is kept and reported, because choosing which bytes to
//! discard is the user's call.

use std::collections::{BTreeMap, HashMap};
use std::io;

use crate::paths;
use crate::server::{file_hash, now, AppState};
use crate::state::{DirectoryState, FileState, Metadata};

type DeletedFn<V> = fn(&V) -> bool;
type VersionFn<V> = fn(&V) -> String;

fn file_deleted(st: &FileState) -> bool {
    st.deleted
}
fn file_version(st: &FileState) -> String {
    st.version.clone()
}
fn dir_deleted(st: &DirectoryState) -> bool {
    st.deleted
}
fn dir_version(st: &DirectoryState) -> String {
    st.version.clone()
}

/// Keys grouped by case-folded spelling, each group ordered with the entry to keep first: a live
/// entry beats a tombstone, then the newest version wins.
fn case_groups<V: Clone>(
    map: &BTreeMap<String, V>,
    deleted: DeletedFn<V>,
    version: VersionFn<V>,
) -> Vec<Vec<String>> {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for k in map.keys() {
        groups.entry(k.to_lowercase()).or_default().push(k.clone());
    }
    let mut out = Vec::new();
    for keys in groups.values() {
        if keys.len() < 2 {
            continue;
        }
        let mut keys = keys.clone();
        keys.sort_by(|a, b| {
            let (da, db) = (deleted(&map[a]), deleted(&map[b]));
            if da != db {
                return if !da { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
            }
            let (va, vb) = (
                version(&map[a]).parse::<i64>().unwrap_or(0),
                version(&map[b]).parse::<i64>().unwrap_or(0),
            );
            if va != vb {
                return vb.cmp(&va);
            }
            a.cmp(b)
        });
        out.push(keys);
    }
    out.sort_by(|a, b| a[0].cmp(&b[0]));
    out
}

pub fn collapse_case_duplicates_locked(app: &AppState, meta: &mut Metadata) {
    merge_case_directories(app, meta);
    merge_case_files(app, meta);
    prune_case_duplicates(&mut meta.files, file_deleted, file_version);
    prune_case_duplicates(&mut meta.directories, dir_deleted, dir_version);
}

fn merge_case_directories(app: &AppState, meta: &mut Metadata) {
    for mut keys in case_groups(&meta.directories, dir_deleted, dir_version) {
        if !meta.directories[&keys[0]].deleted {
            prefer_physical_spelling(app, &mut keys);
        }
        let keep = keys[0].clone();
        if meta.directories[&keep].deleted {
            continue;
        }
        for drop in keys[1..].iter() {
            if meta.directories.get(drop).map(|d| d.deleted).unwrap_or(false) {
                continue;
            }
            if let Err(e) = merge_tree(app, meta, drop, &keep) {
                eprintln!("case merge: cannot merge {drop} into {keep}: {e}");
                continue;
            }
            meta.directories.remove(drop);
            eprintln!("case merge: merged directory {drop} into {keep}");
        }
    }
}

fn merge_case_files(app: &AppState, meta: &mut Metadata) {
    for mut keys in case_groups(&meta.files, file_deleted, file_version) {
        if !meta.files[&keys[0]].deleted {
            prefer_physical_spelling(app, &mut keys);
        }
        let keep = keys[0].clone();
        let Some(kept) = meta.files.get(&keep).cloned() else {
            continue;
        };
        if kept.deleted {
            continue;
        }
        for drop in keys[1..].iter() {
            let Some(other) = meta.files.get(drop).cloned() else {
                continue;
            };
            if other.deleted {
                continue;
            }
            if !same_physical(app, &keep, drop)
                && app_file_hash_state(app, meta, &keep) != app_file_hash_state(app, meta, drop)
            {
                eprintln!("case conflict: {keep} and {drop} differ in content; keeping both");
                continue;
            }
            // On a case-insensitive volume both keys already name one file; removing the duplicate
            // would delete the survivor, so only the state entry goes.
            if !same_physical(app, &keep, drop) {
                if let Ok(physical) = app.safe_path(drop, false) {
                    if let Err(e) = std::fs::remove_file(&physical) {
                        if e.kind() != io::ErrorKind::NotFound {
                            eprintln!("case merge: cannot remove duplicate {drop}: {e}");
                            continue;
                        }
                    }
                }
            }
            meta.files.remove(drop);
            eprintln!("case merge: dropped duplicate {drop} in favour of {keep}");
        }
    }
}

fn app_file_hash_state(app: &AppState, meta: &Metadata, path: &str) -> String {
    if let Ok(p) = app.safe_path(path, false) {
        let h = file_hash(&p);
        if !h.is_empty() {
            return h;
        }
    }
    meta.files.get(path).map(|s| s.hash.clone()).unwrap_or_default()
}

fn same_physical(app: &AppState, a: &str, b: &str) -> bool {
    let (Ok(pa), Ok(pb)) = (app.safe_path(a, false), app.safe_path(b, false)) else {
        return false;
    };
    same_file(&pa, &pb)
}

#[cfg(unix)]
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    // Windows has no stable inode; a case-insensitive volume makes the two paths resolve to one file,
    // so comparing canonicalised paths is the equivalent test.
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Move every entry and file below `from` into `to`, skipping paths already present with the same
/// content. On a case-insensitive volume the two trees are one directory already, so only state keys
/// move.
fn merge_tree(app: &AppState, meta: &mut Metadata, from: &str, to: &str) -> io::Result<()> {
    let from_physical = app
        .safe_path(from, false)
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    let to_physical = app
        .safe_path(to, false)
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    let shared = same_physical(app, from, to);
    if !shared {
        std::fs::create_dir_all(&to_physical)?;
    }
    let prefix = format!("{from}/");
    let mut conflicts: Vec<String> = Vec::new();
    let keys: Vec<String> = meta
        .files
        .keys()
        .filter(|k| k.starts_with(&prefix))
        .cloned()
        .collect();
    for key in keys {
        let Some(st) = meta.files.get(&key).cloned() else {
            continue;
        };
        let target = format!("{to}/{}", &key[prefix.len()..]);
        let existing = meta.files.get(&target).cloned();
        if let Some(existing) = existing {
            if !existing.deleted && !st.deleted {
                if !same_physical(app, &target, &key)
                    && app_file_hash_state(app, meta, &target) != app_file_hash_state(app, meta, &key)
                {
                    eprintln!("case conflict: {target} and {key} differ in content; keeping both");
                    conflicts.push(key);
                    continue;
                }
                if !shared {
                    if let Ok(source) = app.safe_path(&key, false) {
                        if let Err(e) = std::fs::remove_file(&source) {
                            if e.kind() != io::ErrorKind::NotFound {
                                return Err(e);
                            }
                        }
                    }
                }
                meta.files.remove(&key);
                continue;
            }
        }
        if !st.deleted && !shared {
            let source = app
                .safe_path(&key, false)
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            let destination = app
                .safe_path(&target, false)
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if let Err(e) = std::fs::rename(&source, &destination) {
                if e.kind() != io::ErrorKind::NotFound {
                    return Err(e);
                }
            }
        }
        meta.files.remove(&key);
        meta.files.insert(target.clone(), st);
        if let Some(v) = meta.versions.remove(&key) {
            meta.versions.entry(target).or_default().extend(v);
        }
    }
    let dir_keys: Vec<String> = meta
        .directories
        .keys()
        .filter(|k| k.starts_with(&prefix))
        .cloned()
        .collect();
    for key in dir_keys {
        let Some(st) = meta.directories.get(&key).cloned() else {
            continue;
        };
        let target = format!("{to}/{}", &key[prefix.len()..]);
        meta.directories.remove(&key);
        meta.directories.entry(target).or_insert(st);
    }
    if shared {
        return Ok(());
    }
    for key in conflicts {
        if let Ok(physical) = app.safe_path(&key, false) {
            if std::fs::metadata(&physical).is_ok() {
                return Err(io::Error::other(format!(
                    "merge {from}: source kept for conflicting content"
                )));
            }
        }
    }
    if let Err(e) = std::fs::remove_dir_all(&from_physical) {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    Ok(())
}

/// How the filesystem actually spells a path, resolving each segment case-insensitively.
fn physical_spelling(app: &AppState, p: &str) -> Option<String> {
    let mut current = app.root.clone();
    let mut out = String::new();
    for part in p.split('/') {
        let entries = std::fs::read_dir(&current).ok()?;
        let mut found: Option<String> = None;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == part {
                found = Some(name);
                break;
            }
            if found.is_none() && name.eq_ignore_ascii_case(part) {
                found = Some(name);
            }
        }
        let found = found?;
        current = current.join(&found);
        out = if out.is_empty() {
            found
        } else {
            format!("{out}/{found}")
        };
    }
    Some(out)
}

fn prefer_physical_spelling(app: &AppState, keys: &mut [String]) {
    let real = match physical_spelling(app, &keys[0]) {
        Some(r) => r,
        None => match physical_spelling(app, &keys[0].to_lowercase()) {
            Some(r) => r,
            None => return,
        },
    };
    keys.sort_by_key(|k| (*k != real) as u8);
}

fn prune_case_duplicates<V: Clone>(
    map: &mut BTreeMap<String, V>,
    deleted: DeletedFn<V>,
    version: VersionFn<V>,
) {
    for keys in case_groups(map, deleted, version) {
        for k in keys[1..].iter() {
            if map.get(k).map(|v| deleted(v)).unwrap_or(false) {
                map.remove(k);
            }
        }
    }
}

/// Record a directory entry for every folder holding a live file.
pub fn ensure_parent_dirs(meta: &mut Metadata, path: &str) {
    let parts: Vec<&str> = path.split('/').collect();
    let ts = now();
    for i in 1..parts.len() {
        let parent = parts[..i].join("/");
        if !meta.directories.contains_key(&parent) {
            meta.next_change_id += 1;
            let version = meta.next_change_id.to_string();
            meta.directories.insert(
                parent.clone(),
                DirectoryState {
                    version: version.clone(),
                    deleted: false,
                    recycled: false,
                    explicitly_trashed: false,
                    modified_at: ts,
                },
            );
            meta.changes_mut().push(crate::state::Change {
                change_id: version.clone(),
                path: parent,
                from: String::new(),
                action: "mkdir".into(),
                version,
                hash: String::new(),
                is_directory: true,
                timestamp: ts,
            });
        }
    }
    let _ = paths::parent_dir;
}
