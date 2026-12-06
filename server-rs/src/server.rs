//! The server object: the metadata file under its lock, the on-disk helpers that mutate it, and the
//! handful of pieces of volatile state (rate limiters, event subscribers, office grants) that the Go
//! server kept in struct fields. Every mutation path goes through `save_locked` so the change log is
//! bounded and the event stream is told exactly once.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::auth;
use crate::case;
use crate::config::Config;
use crate::integrity;
use crate::paths::{self, safe_path, PathError};
use crate::state::{Change, DirectoryState, FileState, Metadata, VersionEntry};

pub const EVENT_MAX_SUBSCRIBERS: usize = 8;
const EVENT_CHANNEL: usize = 16;

#[derive(Debug)]
pub enum CommitError {
    Precondition(Option<FileState>),
    NotFound,
    Io(io::Error),
    /// The path — or a folder above it — is still sitting in the recycle bin. Overwriting it would
    /// replace the trash row and throw the archived copy away.
    Conflict(String),
}

impl From<io::Error> for CommitError {
    fn from(e: io::Error) -> Self {
        CommitError::Io(e)
    }
}

#[derive(Debug)]
pub enum ArchiveError {
    NothingToArchive,
    Io(io::Error),
}

impl From<io::Error> for ArchiveError {
    fn from(e: io::Error) -> Self {
        ArchiveError::Io(e)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RateState {
    pub count: i32,
    pub until: Option<Instant>,
}

impl RateState {
    pub fn blocked(&self) -> bool {
        self.until.map(|u| Instant::now() < u).unwrap_or(false)
    }
}

pub struct OfficeGrant {
    pub path: String,
    pub version: String,
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

pub struct OfficeLock {
    pub id: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Default)]
pub struct OfficeState {
    pub tokens: HashMap<String, OfficeGrant>,
    pub locks: HashMap<String, OfficeLock>,
}

/// Fan-out for `/api/v1/events`. A broadcast channel is the shape the Go hub emulated by hand: a slow
/// subscriber lags instead of blocking the writer.
pub struct EventHub {
    tx: broadcast::Sender<String>,
    subscribers: AtomicUsize,
}

impl EventHub {
    fn new() -> EventHub {
        let (tx, _) = broadcast::channel(EVENT_CHANNEL);
        EventHub {
            tx,
            subscribers: AtomicUsize::new(0),
        }
    }

    /// Register a subscriber, or `None` when the stream cap is reached.
    pub fn subscribe(&self) -> Option<EventSubscriber> {
        let mut current = self.subscribers.load(Ordering::SeqCst);
        loop {
            if current >= EVENT_MAX_SUBSCRIBERS {
                return None;
            }
            match self.subscribers.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
        Some(EventSubscriber {
            rx: self.tx.subscribe(),
            hub: self as *const EventHub,
        })
    }

    pub fn count(&self) -> usize {
        self.subscribers.load(Ordering::SeqCst)
    }

    pub fn broadcast(&self, change_id: i64) {
        let _ = self.tx.send(change_id.to_string());
    }
}

pub struct EventSubscriber {
    pub rx: broadcast::Receiver<String>,
    hub: *const EventHub,
}

// The pointer is only used to decrement the count on drop; the hub outlives every subscriber because
// it is owned by the AppState that owns the connection.
unsafe impl Send for EventSubscriber {}

impl Drop for EventSubscriber {
    fn drop(&mut self) {
        if !self.hub.is_null() {
            unsafe {
                (*self.hub).subscribers.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

pub struct AppState {
    pub cfg: Config,
    pub root: PathBuf,
    pub root_real: PathBuf,
    pub state_dir: PathBuf,
    pub meta_path: PathBuf,
    pub meta: Mutex<Metadata>,
    pub last_event: Mutex<i64>,
    pub events: EventHub,
    pub login_limit: Mutex<i32>,
    pub login_fails: Mutex<HashMap<String, RateState>>,
    pub share_fails: Mutex<HashMap<String, RateState>>,
    pub password: RwLock<String>,
    pub office: Mutex<OfficeState>,
    pub craft_install: tokio::sync::Mutex<()>,
    /// An upload session is mutated in several steps with awaits between them, so this one is an
    /// async mutex: a std guard held across an await would make the handler future non-Send.
    pub upload: tokio::sync::Mutex<()>,
}

pub fn now() -> DateTime<Utc> {
    Utc::now()
}

pub fn file_hash(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    hex::encode(Sha256::digest(&bytes))
}

impl AppState {
    pub fn new(cfg: Config) -> Result<AppState, String> {
        let root = std::path::absolute(Path::new(&cfg.data_dir)).map_err(|e| e.to_string())?;
        let state_dir = std::path::absolute(Path::new(&cfg.state_dir)).map_err(|e| e.to_string())?;
        if state_dir == root || state_dir.starts_with(&root) {
            return Err("STATE_DIR must be outside DATA_DIR".into());
        }
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
        let root_real = std::fs::canonicalize(&root).map_err(|e| e.to_string())?;
        let meta_path = state_dir.join("state.json");

        let mut meta = Metadata::default();
        let present = if let Ok(bytes) = std::fs::read(&meta_path) {
            meta = serde_json::from_slice(&bytes).map_err(|_| "invalid metadata file".to_string())?;
            true
        } else {
            false
        };
        if let Some(limit) = meta.login_rate_limit {
            if limit >= 0 {
                // handled by caller through login_limit below
            }
        }

        let app = AppState {
            login_limit: Mutex::new(cfg.login_limit),
            login_fails: Mutex::new(HashMap::new()),
            share_fails: Mutex::new(HashMap::new()),
            password: RwLock::new(String::new()),
            office: Mutex::new(OfficeState::default()),
            craft_install: tokio::sync::Mutex::new(()),
            upload: tokio::sync::Mutex::new(()),
            last_event: Mutex::new(0),
            events: EventHub::new(),
            cfg,
            root,
            root_real,
            state_dir,
            meta_path,
            meta: Mutex::new(meta),
        };
        app.prepare(present)?;
        Ok(app)
    }

    fn prepare(&self, present: bool) -> Result<(), String> {
        std::fs::create_dir_all(self.state_dir.join("versions")).map_err(|e| e.to_string())?;
        let mut meta = self.meta.lock().unwrap();
        if let Some(limit) = meta.login_rate_limit {
            if limit >= 0 {
                *self.login_limit.lock().unwrap() = limit;
            }
        }
        if meta.secret.is_empty() {
            meta.secret = auth::new_secret();
        }
        if !present {
            self.import_files_locked(&mut meta)?;
        }
        self.migrate_trash_locked(&mut meta);
        case::collapse_case_duplicates_locked(self, &mut meta);
        self.register_missing_directories_locked(&mut meta);
        self.save_locked(&mut meta).map_err(|e| e.to_string())?;
        self.purge_expired_trash_locked(&mut meta, now());
        self.prune_meta_locked(&mut meta);
        self.save_locked(&mut meta).map_err(|e| e.to_string())?;
        drop(meta);
        self.reconcile_disk().map_err(|e| e.to_string())?;

        let password_path = self.state_dir.join("password");
        match std::fs::read_to_string(&password_path) {
            Ok(v) => *self.password.write().unwrap() = v.trim().to_string(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let env_password = std::env::var("NODRIVE_PASSWORD").unwrap_or_default();
                if env_password.is_empty() {
                    return Err("password setup required; set NODRIVE_PASSWORD".into());
                }
                let hash = auth::password_hash(&env_password);
                std::fs::write(&password_path, &hash).map_err(|e| e.to_string())?;
                *self.password.write().unwrap() = hash;
            }
            Err(e) => return Err(e.to_string()),
        }
        Ok(())
    }

    fn import_files_locked(&self, meta: &mut Metadata) -> Result<(), String> {
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path == self.state_dir {
                    continue;
                }
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Some(rel) = crate::paths::rel_of(&self.root, &self.root_real, &path) else {
                    continue;
                };
                if rel.starts_with(".nodrive-") {
                    continue;
                }
                let hash = file_hash(&path);
                let size = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(DateTime::<Utc>::from)
                    .unwrap_or_else(now);
                meta.next_change_id += 1;
                let version = meta.next_change_id.to_string();
                meta.files.insert(
                    rel.clone(),
                    FileState {
                        version: version.clone(),
                        hash: hash.clone(),
                        size,
                        deleted: false,
                        recycled: false,
                        explicitly_trashed: false,
                        modified_at: modified,
                    },
                );
                meta.changes_mut().push(Change {
                    change_id: version.clone(),
                    path: rel,
                    from: String::new(),
                    action: "upload".into(),
                    version,
                    hash,
                    is_directory: false,
                    timestamp: now(),
                });
            }
        }
        Ok(())
    }

    /// Compact JSON, temp file, rename. `prune_meta` runs first because it bounds the file that is
    /// about to be marshalled under this same lock.
    pub fn save_locked(&self, meta: &mut Metadata) -> io::Result<()> {
        self.prune_meta_locked(meta);
        let bytes = serde_json::to_vec(meta).map_err(io::Error::other)?;
        let tmp = self.meta_path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, &self.meta_path)?;
        let mut last = self.last_event.lock().unwrap();
        if meta.next_change_id != *last {
            *last = meta.next_change_id;
            self.events.broadcast(meta.next_change_id);
        }
        Ok(())
    }

    pub fn save(&self) -> io::Result<()> {
        let mut meta = self.meta.lock().unwrap();
        self.save_locked(&mut meta)
    }

    pub fn safe_path(&self, rel: &str, exist: bool) -> Result<PathBuf, PathError> {
        safe_path(&self.root, &self.root_real, rel, exist)
    }

    // ---- case-insensitive path funnel -------------------------------------------------------

    pub fn canonical(&self, p: &str) -> String {
        let meta = self.meta.lock().unwrap();
        canonical_locked(&meta, p, true)
    }

    pub fn canonical_dir(&self, p: &str) -> String {
        let meta = self.meta.lock().unwrap();
        canonical_locked(&meta, p, false)
    }

    pub fn case_collision(&self, p: &str, include_files: bool) -> String {
        let meta = self.meta.lock().unwrap();
        case_collision_locked(&meta, p, include_files)
    }

    // ---- mutations ---------------------------------------------------------------------------

    /// A file row with a fresh change id plus the change row that announces it.
    /// Append one log entry and persist it. The Go `mutateUnlocked` saved inside too, and the whole
    /// no-stale-state guarantee depends on that: a caller that forgot to save left the version on
    /// disk but not in `state.json`, so the change never reached an event stream.
    pub fn mutate_locked(
        &self,
        meta: &mut Metadata,
        path: &str,
        action: &str,
        hash: &str,
        size: i64,
    ) -> io::Result<FileState> {
        meta.next_change_id += 1;
        let version = meta.next_change_id.to_string();
        let st = FileState {
            version: version.clone(),
            hash: hash.to_string(),
            size,
            deleted: action == "delete",
            recycled: false,
            explicitly_trashed: false,
            modified_at: now(),
        };
        meta.files.insert(path.to_string(), st.clone());
        meta.changes_mut().push(Change {
            change_id: version.clone(),
            path: path.to_string(),
            from: String::new(),
            action: action.into(),
            version,
            hash: hash.to_string(),
            is_directory: false,
            timestamp: st.modified_at,
        });
        self.save_locked(meta)?;
        Ok(st)
    }

    /// Conditional PUT, the only path a whole-file write takes.
    pub fn commit_v1_put(
        &self,
        meta: &mut Metadata,
        path: &str,
        destination: &Path,
        temporary: &Path,
        hash: &str,
        size: i64,
        if_match: &str,
        if_none_match: &str,
    ) -> Result<FileState, CommitError> {
        let current = meta.files.get(path).cloned();
        if !if_match.is_empty() {
            match &current {
                Some(cur) if match_header(if_match, &cur.version) => {}
                other => return Err(CommitError::Precondition(other.clone())),
            }
        } else if if_none_match == "*" {
            if let Some(cur) = &current {
                if !cur.deleted {
                    return Err(CommitError::Precondition(Some(cur.clone())));
                }
            }
        }
        // A recycled row at this path, or a recycled folder above it, is not free space: writing
        // here replaced the tombstone and lost the archived version.
        if let Some(owner) = trash_conflict_locked(meta, path, if_match) {
            return Err(CommitError::Conflict(owner));
        }
        if let Some(cur) = &current {
            if !cur.deleted {
                match self.archive_locked(meta, path, destination, cur) {
                    Ok(()) | Err(ArchiveError::NothingToArchive) => {}
                    Err(ArchiveError::Io(e)) => return Err(CommitError::Io(e)),
                }
                if let Err(e) = std::fs::remove_file(destination) {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(CommitError::Io(e));
                    }
                }
            }
        }
        std::fs::rename(temporary, destination)?;
        revive_ancestors_locked(meta, path);
        Ok(self.mutate_locked(meta, path, "upload", hash, size)?)
    }

    pub fn commit_v1_delete(
        &self,
        meta: &mut Metadata,
        path: &str,
        destination: &Path,
        if_match: &str,
    ) -> Result<FileState, CommitError> {
        let Some(current) = meta.files.get(path).cloned() else {
            return Err(CommitError::NotFound);
        };
        if !match_header(if_match, &current.version) {
            return Err(CommitError::Precondition(Some(current)));
        }
        if current.deleted {
            return Err(CommitError::NotFound);
        }
        match self.archive_locked(meta, path, destination, &current) {
            Ok(()) | Err(ArchiveError::NothingToArchive) => {}
            Err(ArchiveError::Io(e)) => return Err(CommitError::Io(e)),
        }
        if let Err(e) = std::fs::remove_file(destination) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(CommitError::Io(e));
            }
        }
        let mut st = self.mutate_locked(meta, path, "delete", "", 0)?;
        st.recycled = true;
        st.explicitly_trashed = true;
        meta.files.insert(path.to_string(), st.clone());
        self.save_locked(meta)?;
        Ok(st)
    }

    // ---- version archive ---------------------------------------------------------------------

    pub fn versions_dir(&self) -> PathBuf {
        self.state_dir.join("versions")
    }

    /// Copy the current bytes into `versions/<version>-<hash>` and record the entry.
    pub fn archive_locked(
        &self,
        meta: &mut Metadata,
        path: &str,
        source: &Path,
        st: &FileState,
    ) -> Result<(), ArchiveError> {
        if st.deleted {
            return Ok(());
        }
        let blob = format!("{}-{}", st.version, st.hash);
        let destination = self.versions_dir().join(&blob);
        let exists = std::fs::symlink_metadata(&destination).is_ok();
        if !exists {
            let mut source = source.to_path_buf();
            if std::fs::metadata(&source).is_err() {
                // The live bytes may be gone; another archived version with the same size is the only
                // remaining copy and must be kept before the row becomes a tombstone.
                if let Some(entries) = meta.versions.get(path) {
                    for v in entries.iter().rev() {
                        let older = self.versions_dir().join(&v.blob);
                        if std::fs::metadata(&older).map(|m| m.len() as i64).ok() == Some(st.size) {
                            source = older;
                            break;
                        }
                    }
                }
            }
            // A missing source is not an error — there may be nothing to archive — but a failed write
            // is. `std::fs::copy` reports both as `NotFound`, so the source is checked first and only
            // then does any copy error mean the destination could not be written.
            if std::fs::metadata(&source).is_err() {
                return Err(ArchiveError::NothingToArchive);
            }
            std::fs::copy(&source, &destination).map_err(ArchiveError::Io)?;
        }
        meta.versions
            .entry(path.to_string())
            .or_default()
            .push(VersionEntry {
                version: st.version.clone(),
                hash: st.hash.clone(),
                size: st.size,
                blob: blob.clone(),
                created_at: now(),
            });
        self.prune_versions_locked(meta, path, &blob);
        Ok(())
    }

    /// Drop the oldest entries beyond the cap, never the blob that is the only copy of a live file.
    pub fn prune_versions_locked(&self, meta: &mut Metadata, path: &str, keep: &str) {
        let cap = self.cfg.max_versions;
        if cap == 0 {
            return;
        }
        let Some(entries) = meta.versions.get(path) else {
            return;
        };
        if entries.len() <= cap {
            return;
        }
        let mut drop = entries.len() - cap;
        for (i, entry) in entries[..drop].iter().enumerate() {
            if entry.blob == keep {
                drop = i + 1;
                break;
            }
        }
        let (removed, kept): (Vec<_>, Vec<_>) = {
            let entries = meta.versions.get(path).unwrap();
            (entries[..drop].to_vec(), entries[drop..].to_vec())
        };
        for entry in &removed {
            let _ = std::fs::remove_file(self.versions_dir().join(&entry.blob));
        }
        meta.versions.insert(path.to_string(), kept);
    }

    /// Restore one archived version as the live file.
    pub fn restore_version_locked(
        &self,
        meta: &mut Metadata,
        path: &str,
        version: &str,
    ) -> io::Result<FileState> {
        let Some(entries) = meta.versions.get(path) else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let Some(selected) = entries.iter().rev().find(|e| e.version == version).cloned() else {
            return Err(io::ErrorKind::NotFound.into());
        };
        if restore_blocked_locked(meta, path, false) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("a folder already exists at {path}"),
            ));
        }
        let destination = self
            .safe_path(path, false)
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let source = self.versions_dir().join(&selected.blob);
        if let Some(current) = meta.files.get(path).cloned() {
            if !current.deleted {
                match self.archive_locked(meta, path, &destination, &current) {
                    Ok(()) | Err(ArchiveError::NothingToArchive) => {}
                    Err(ArchiveError::Io(e)) => return Err(e),
                }
                if let Err(e) = std::fs::remove_file(&destination) {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(e);
                    }
                }
            }
        }
        std::fs::copy(&source, &destination)?;
        revive_ancestors_locked(meta, path);
        Ok(self.mutate_locked(meta, path, "upload", &selected.hash, selected.size)?)
    }

    pub fn current_file_version(&self, path: &str) -> String {
        let meta = self.meta.lock().unwrap();
        meta.files.get(path).map(|s| s.version.clone()).unwrap_or_default()
    }

    // ---- recycle -----------------------------------------------------------------------------

    pub fn restore_subtree_locked(&self, meta: &mut Metadata, root: &str) -> io::Result<()> {
        let mut files: Vec<String> = meta
            .files
            .iter()
            .filter(|(p, st)| {
                st.deleted
                    && st.recycled
                    && paths::subtree_of(p, root)
                    && meta.versions.get(*p).map(|v| !v.is_empty()).unwrap_or(false)
            })
            .map(|(p, _)| p.clone())
            .collect();
        let mut dirs: Vec<String> = meta
            .directories
            .iter()
            .filter(|(p, d)| d.deleted && paths::subtree_of(p, root))
            .map(|(p, _)| p.clone())
            .collect();
        dirs.sort();
        files.sort();
        // Check every target before touching the disk: a half-restored tree that then failed left
        // the folder live with only part of its contents, and the rest still flagged as recycled.
        for path in dirs.iter().chain(files.iter()) {
            if restore_blocked_locked(meta, path, dirs.contains(path)) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} already exists", path),
                ));
            }
        }
        for path in dirs {
            let physical = self
                .safe_path(&path, false)
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            std::fs::create_dir_all(&physical)?;
            meta.next_change_id += 1;
            let version = meta.next_change_id.to_string();
            let ts = now();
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
        for path in files {
            let Some(entries) = meta.versions.get(&path) else {
                continue;
            };
            let Some(last) = entries.last() else { continue };
            let version = last.version.clone();
            self.restore_version_locked(meta, &path, &version)?;
        }
        revive_ancestors_locked(meta, root);
        Ok(())
    }

    /// Purge every recycled file below one of `roots`. Emptying the bin hands the whole set over at
    /// once, so one lock and one save cover the whole batch instead of one save per row.
    pub fn purge_roots_locked(&self, meta: &mut Metadata, roots: &[String]) {
        if roots.is_empty() {
            return;
        }
        let below = |path: &str| roots.iter().any(|root| paths::subtree_of(path, root));
        let paths: Vec<String> = meta
            .files
            .iter()
            .filter(|(p, st)| st.deleted && st.recycled && below(p))
            .map(|(p, _)| p.clone())
            .collect();
        for path in paths {
            if let Some(entries) = meta.versions.remove(&path) {
                for v in entries {
                    let _ = std::fs::remove_file(self.versions_dir().join(&v.blob));
                }
            }
            self.drop_index(&path);
            if let Some(st) = meta.files.get_mut(&path) {
                st.recycled = false;
                st.explicitly_trashed = false;
            }
        }
        meta.shares.retain(|_, sh| !below(&sh.path));
        meta.comments.retain(|p, _| !below(p));
        for root in roots {
            self.drop_index(root);
        }
        for (path, dir) in meta.directories.iter_mut() {
            if dir.deleted && dir.recycled && below(path) {
                dir.recycled = false;
                dir.explicitly_trashed = false;
            }
        }
    }

    pub fn purge_subtree_locked(&self, meta: &mut Metadata, root: &str) {
        self.purge_roots_locked(meta, &[root.to_string()]);
    }

    /// Every row the bin would list, as purge roots. A folder is a root on its own; a file is a
    /// root when nothing above it is recycled, so a shared subtree is visited once.
    pub fn recycled_roots(&self, meta: &Metadata) -> Vec<String> {
        let mut roots: Vec<String> = meta
            .files
            .iter()
            .filter(|(p, st)| st.deleted && st.recycled && !self.has_recycled_ancestor(meta, p))
            .map(|(p, _)| p.clone())
            .filter(|p| self.deleted_parent(meta, p).is_empty())
            .collect();
        roots.extend(
            meta.directories
                .iter()
                .filter(|(p, d)| d.deleted && d.recycled && !self.has_recycled_ancestor(meta, p))
                .map(|(p, _)| p.clone()),
        );
        roots
    }

    pub fn deleted_parent(&self, meta: &Metadata, path: &str) -> String {
        let parts: Vec<&str> = path.split('/').collect();
        for i in (1..parts.len()).rev() {
            let parent = parts[..i].join("/");
            if meta.directories.get(&parent).map(|d| d.deleted).unwrap_or(false) {
                return parent;
            }
        }
        String::new()
    }

    pub fn has_recycled_ancestor(&self, meta: &Metadata, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        for i in (1..parts.len()).rev() {
            let parent = parts[..i].join("/");
            if meta
                .directories
                .get(&parent)
                .map(|d| d.deleted && d.recycled)
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    // ---- integrity (delegated) ---------------------------------------------------------------

    pub fn prune_meta_locked(&self, meta: &mut Metadata) {
        integrity::prune_meta_locked(self, meta);
    }

    pub fn purge_expired_trash_locked(&self, meta: &mut Metadata, at: DateTime<Utc>) {
        integrity::purge_expired_trash_locked(self, meta, at);
    }

    pub fn register_missing_directories_locked(&self, meta: &mut Metadata) {
        integrity::register_missing_directories_locked(self, meta);
    }

    pub fn migrate_trash_locked(&self, meta: &mut Metadata) {
        integrity::migrate_trash_locked(self, meta);
    }

    pub fn reconcile_disk(&self) -> io::Result<()> {
        integrity::reconcile_disk(self)
    }

    // ---- content index ----------------------------------------------------------------------

    pub fn index_dir(&self) -> PathBuf {
        self.state_dir.join("index")
    }

    pub fn drop_index(&self, path: &str) {
        let _ = std::fs::remove_file(self.index_dir().join(crate::content::index_key(path)));
    }

    pub fn drop_index_file(&self, rel: &str) {
        self.drop_index(rel);
    }

    // ---- upload / block scratch dirs --------------------------------------------------------

    pub fn uploads_dir(&self) -> PathBuf {
        self.state_dir.join("uploads")
    }

    pub fn block_sessions_dir(&self) -> PathBuf {
        self.state_dir.join("blocks")
    }

    pub fn block_store_dir(&self) -> PathBuf {
        self.state_dir.join("blockstore")
    }

    pub fn cleanup_uploads(&self) {
        cleanup_older_than(&self.uploads_dir(), Duration::from_secs(24 * 3600));
    }

    pub fn cleanup_blocks(&self) {
        cleanup_older_than(&self.block_sessions_dir(), Duration::from_secs(24 * 3600));
        cleanup_older_than(&self.block_store_dir(), Duration::from_secs(30 * 24 * 3600));
    }

    pub fn cleanup_index(&self) {
        cleanup_older_than(&self.index_dir(), Duration::from_secs(30 * 24 * 3600));
    }
}

fn cleanup_older_than(dir: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - age;
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|m| m < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Walk each segment of `p` and swap in the spelling the state already holds.
pub fn canonical_locked(meta: &Metadata, p: &str, leaf_may_be_file: bool) -> String {
    if p.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = p.split('/').collect();
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        let candidate = if out.is_empty() {
            (*part).to_string()
        } else {
            format!("{out}/{part}")
        };
        let leaf = leaf_may_be_file && i == parts.len() - 1;
        match case_variant_locked(meta, &candidate, leaf) {
            Some(k) => out = k,
            None => out = candidate,
        }
    }
    out
}

/// The live path stored under `p` ignoring case, or `None`.
fn case_variant_locked(meta: &Metadata, p: &str, allow_file: bool) -> Option<String> {
    if meta.directories.get(p).map(|d| !d.deleted).unwrap_or(false) {
        return Some(p.to_string());
    }
    if allow_file && meta.files.get(p).map(|f| !f.deleted).unwrap_or(false) {
        return Some(p.to_string());
    }
    let collision = case_collision_locked(meta, p, allow_file);
    if !collision.is_empty() {
        return Some(collision);
    }
    if meta.directories.contains_key(p) {
        return Some(p.to_string());
    }
    if allow_file && meta.files.contains_key(p) {
        return Some(p.to_string());
    }
    None
}

/// A live entry stored under a different spelling of `p`, or `""`.
pub fn case_collision_locked(meta: &Metadata, p: &str, include_files: bool) -> String {
    let lower = p.to_lowercase();
    for (k, d) in &meta.directories {
        if k != p && !d.deleted && k.to_lowercase() == lower {
            return k.clone();
        }
    }
    if include_files {
        for (k, f) in &meta.files {
            if k != p && !f.deleted && k.to_lowercase() == lower {
                return k.clone();
            }
        }
    }
    String::new()
}

/// The bin entry a write at `path` would overwrite. `replacing_version` is the version the client
/// proved it was replacing (`If-Match`); naming the recycled row's own version is a deliberate
/// recreate from a sync client and is allowed, so it never counts as a conflict. Writing into a
/// folder that is still in the bin is always refused: that would revive the folder silently and
/// drop it out of the bin.
pub fn trash_conflict_locked(meta: &Metadata, path: &str, replacing_version: &str) -> Option<String> {
    let allowed = |version: &str| !replacing_version.is_empty() && match_header(replacing_version, version);
    if let Some(st) = meta.files.get(path) {
        if st.deleted && st.recycled && !allowed(&st.version) {
            return Some(path.to_string());
        }
    }
    if let Some(d) = meta.directories.get(path) {
        if d.deleted && d.recycled && !allowed(&d.version) {
            return Some(path.to_string());
        }
    }
    let parts: Vec<&str> = path.split('/').collect();
    for i in (1..parts.len()).rev() {
        let parent = parts[..i].join("/");
        if meta
            .directories
            .get(&parent)
            .map(|d| d.deleted && d.recycled && !allowed(&d.version))
            .unwrap_or(false)
        {
            return Some(parent);
        }
    }
    None
}

/// Would restoring `path` collide with something live: a file where a folder goes, a folder where a
/// file goes, or a file sitting on an ancestor directory. Without this the restore reached the
/// filesystem and failed with a raw OS error (183/5) that the client saw as a 500.
pub fn restore_blocked_locked(meta: &Metadata, path: &str, want_dir: bool) -> bool {
    if want_dir {
        if meta.files.get(path).map(|f| !f.deleted).unwrap_or(false) {
            return true;
        }
        if meta.directories.get(path).map(|d| !d.deleted).unwrap_or(false) {
            return true;
        }
    } else if meta.directories.get(path).map(|d| !d.deleted).unwrap_or(false) {
        return true;
    }
    let parts: Vec<&str> = path.split('/').collect();
    for i in 1..parts.len() {
        let parent = parts[..i].join("/");
        if meta.files.get(&parent).map(|f| !f.deleted).unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Register or clear tombstones on parent folders so a stored file is visible in listings.
pub fn revive_ancestors_locked(meta: &mut Metadata, path: &str) {
    let parts: Vec<&str> = path.split('/').collect();
    for i in 1..parts.len() {
        let parent = parts[..i].join("/");
        let needs = match meta.directories.get(&parent) {
            Some(d) => d.deleted,
            None => true,
        };
        if needs {
            meta.next_change_id += 1;
            let version = meta.next_change_id.to_string();
            let ts = now();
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
            meta.changes_mut().push(Change {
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
}

pub fn quote(v: &str) -> String {
    format!("\"{v}\"")
}

/// `If-Match`/`If-None-Match` comparison: bare version, quoted version, or `*`.
pub fn match_header(header: &str, version: &str) -> bool {
    header == version || header == quote(version) || header == "*"
}

pub fn unix_now() -> i64 {
    now().timestamp()
}
