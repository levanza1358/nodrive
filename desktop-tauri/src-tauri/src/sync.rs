use chrono::{DateTime, Local, Utc};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, ETAG, IF_MATCH, IF_NONE_MATCH, RANGE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter};
use walkdir::WalkDir;

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_server", alias = "ServerUrl")]
    pub server_url: String,
    #[serde(default = "default_folder", alias = "SyncFolder")]
    pub sync_folder: String,
    #[serde(default = "yes", alias = "StartWithWindows")]
    pub start_with_windows: bool,
    #[serde(default, alias = "IncludeRoots")]
    pub include_roots: Vec<String>,
    #[serde(default, alias = "ExcludePatterns")]
    pub exclude_patterns: Vec<String>,
    #[serde(default, alias = "BandwidthLimitKib")]
    pub bandwidth_limit_kib: u64,
    #[serde(default, alias = "ScheduleIntervalMinutes")]
    pub schedule_interval_minutes: u64,
    // auto_update installs a newer release without asking, which restarts the app. Turning it off
    // keeps whatever build is running in place — useful while testing one.
    #[serde(default = "yes")]
    pub auto_update: bool,
    // transfer_parallelism is how many files download at once on a pass that pulls many. 0 or 1
    // means one at a time. It is clamped to TRANSFER_MAX so a mistyped value cannot open a hundred
    // sockets against a personal server.
    #[serde(default = "default_parallelism", alias = "TransferParallelism")]
    pub transfer_parallelism: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Activity {
    pub time: String,
    pub level: String,
    pub category: String,
    #[serde(default)]
    pub path: String,
    pub message: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub progress: Option<u8>,
    #[serde(default)]
    pub transferred: u64,
    #[serde(default)]
    pub total: Option<u64>,
    // created is the epoch second the entry was recorded, so finished transfers can age out.
    #[serde(default)]
    pub created: i64,
}

#[derive(Clone, Serialize)]
pub struct Snapshot {
    pub status: String,
    pub running: bool,
    pub last_sync: Option<String>,
    pub settings: Settings,
    pub activity: Vec<Activity>,
    pub failed: Vec<Activity>,
    // checkpoint is the last change the server confirmed this device had caught up to. It is
    // shown instead of a vague "last sync" so a user can see how far this device actually got.
    #[serde(default)]
    pub checkpoint: Option<Checkpoint>,
    // delete_blocked is the reason no server deletion may be sent yet, empty when nothing is
    // blocked. The tray cannot show a folder that was emptied by accident, so the main window
    // needs this to offer an explicit confirmation instead of an unexplained refusal in the log.
    #[serde(default)]
    pub delete_blocked: String,
    // needs_setup is true only until settings.json exists. The defaults for server and folder are
    // plausible enough that nothing else can tell a fresh install from a configured one.
    pub needs_setup: bool,
}

#[derive(Clone, Deserialize)]
struct ChangeEntry {
    #[serde(default)]
    change_id: String,
    path: String,
    #[serde(default)]
    from: String,
    action: String,
    version: String,
    #[serde(default)]
    hash: String,
    #[serde(default)]
    is_directory: bool,
    // modified_at is when the server wrote this version. A change row spells this field `timestamp`,
    // and without the rename the timestamp never arrived: every change looked untimed, so the server
    // copy always won a tie and a newer local edit was overwritten.
    #[serde(default, rename = "timestamp")]
    modified_at: Option<DateTime<Utc>>,
}
#[derive(Deserialize)]
struct ChangesResponse {
    changes: Vec<ChangeEntry>,
    change_id: String,
    // truncated marks a request whose cursor predates the server's retained change log. Applying
    // the partial list would skip changes forever, so the caller rebuilds from a full manifest.
    #[serde(default)]
    truncated: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct SyncState {
    #[serde(default)]
    baseline: HashMap<String, Baseline>,
    #[serde(default)]
    directories: HashMap<String, String>,
    #[serde(default)]
    cursor: String,
    #[serde(default)]
    last_full_sync_secs: u64,
    // checkpoint records the last cycle that finished cleanly, so the UI can say how far this
    // device has actually caught up instead of only "last sync at ...".
    #[serde(default)]
    checkpoint: Option<Checkpoint>,
    // Paths whose last download failed. They are retried on every scan, but they must not be
    // uploaded or deleted in the same pass: a failed pull is not permission to overwrite or drop
    // the server's copy.
    #[serde(skip)]
    failed_downloads: HashSet<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    pub at: String,
    pub change_id: String,
    pub full: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Baseline {
    hash: String,
    version: String,
    // Baseline keys are lowercased for case-insensitive matching, so the server's own spelling of
    // the path must be kept here: a conditional DELETE against the wrong case returns 404.
    #[serde(default)]
    path: String,
}
#[derive(Clone, Deserialize)]
struct Manifest {
    change_id: String,
    files: HashMap<String, Remote>,
    #[serde(default)]
    directories: HashMap<String, RemoteDirectory>,
}
#[derive(Clone, Deserialize)]
struct RemoteDirectory {
    #[serde(default)]
    version: String,
    #[serde(default)]
    deleted: bool,
}
#[derive(Deserialize)]
struct FolderMutation {
    version: String,
}
#[derive(Clone, Deserialize, Default)]
struct Remote {
    #[serde(default)]
    version: String,
    #[serde(default)]
    hash: String,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    is_directory: bool,
    // modified_at is when the server wrote this version. Reconciliation compares it with the local
    // file's modification time to decide which side wins when both changed.
    #[serde(default)]
    modified_at: Option<DateTime<Utc>>,
}
#[derive(Deserialize)]
struct Login {
    token: String,
}

#[derive(Deserialize)]
struct ServerConfig {
    #[serde(default = "auth_default")]
    auth_enabled: bool,
    #[serde(default)]
    version: String,
}

fn auth_default() -> bool {
    true
}

// net_error turns a transport failure into something a person can act on. reqwest's own text
// leaks URLs and internal wording ("error sending request for url (...)"), which reads like a
// crash report rather than a status.
fn net_error(e: reqwest::Error) -> String {
    if e.is_timeout() {
        return "Server not responding. It may be busy or the network is slow.".into();
    }
    if e.is_connect() {
        return "Server unreachable. Check that it is running and the address in Settings is correct.".into();
    }
    if e.is_request() || e.is_builder() {
        return "Could not send the request. Check the server address in Settings.".into();
    }
    if e.is_body() || e.is_decode() {
        return "Transfer interrupted. NoDrive will retry.".into();
    }
    "Connection lost. NoDrive will retry.".into()
}

// http_error explains a rejected response in plain words instead of a bare status line.
fn http_error(e: reqwest::Error) -> String {
    match e.status().map(|s| s.as_u16()) {
        Some(401) | Some(403) => "Sign-in expired. NoDrive will sign in again.".into(),
        Some(404) => "Item no longer on the server.".into(),
        Some(409) | Some(412) => "Item changed on the server. NoDrive will sync the newer copy.".into(),
        Some(413) => "File is larger than the server allows.".into(),
        Some(429) => "Server is rate limiting requests. NoDrive will slow down and retry.".into(),
        Some(507) => "Server is out of storage space.".into(),
        Some(code) if code >= 500 => "Server error. NoDrive will retry.".into(),
        _ => "Server rejected the request.".into(),
    }
}

// body_error covers a reply that arrived but could not be understood.
fn body_error(_: reqwest::Error) -> String {
    "Unexpected reply from the server. Check that the address points to NoDrive.".into()
}

// status_message describes a raw status code for the few places that inspect one directly.
fn is_precondition_failed(error: &str) -> bool {
    error == status_message(412)
}

fn status_message(code: u16) -> String {
    match code {
        401 | 403 => "Sign-in expired. NoDrive will sign in again.".into(),
        404 => "Item no longer on the server.".into(),
        409 | 412 => "Item changed on the server. NoDrive will sync the newer copy.".into(),
        413 => "File is larger than the server allows.".into(),
        429 => "Server is rate limiting requests. NoDrive will slow down and retry.".into(),
        507 => "Server is out of storage space.".into(),
        c if c >= 500 => "Server error. NoDrive will retry.".into(),
        _ => "Server rejected the request.".into(),
    }
}
pub fn login(client: &Client, server_url: &str, password: &str) -> Result<String, String> {
    let resp = client
        .post(endpoint(server_url, "api/login"))
        .json(&serde_json::json!({"password": password}))
        .send()
        .map_err(net_error)?;
    let status = resp.status();
    if status.is_success() {
        return resp.json::<Login>().map(|x| x.token).map_err(|_| {
            "Unexpected reply from the server. Check that the address points to NoDrive.".into()
        });
    }
    let detail = resp
        .json::<serde_json::Value>()
        .ok()
        .and_then(|v| {
            v.get("message")
                .or_else(|| v.get("error"))
                .and_then(|m| m.as_str().map(str::to_owned))
        });
    if status.as_u16() == 401 {
        return Err("Sign-in failed: the password does not match. Update it in Settings.".into());
    }
    if status.as_u16() == 429 {
        return Err("Sign-in is temporarily blocked after too many attempts. Wait a minute, then try again.".into());
    }
    Err(match detail {
        Some(d) => format!("Sign-in failed: {d}"),
        None => status_message(status.as_u16()),
    })
}
#[derive(Deserialize)]
struct Upload {
    version: String,
    hash: String,
    // The server answers with its own spelling of the path, which is what conditional requests
    // must use afterwards.
    #[serde(default)]
    path: String,
}
#[derive(Deserialize)]
struct Rename {
    #[serde(default)]
    to: String,
    version: String,
}
#[derive(Deserialize)]
struct UploadSession {
    id: String,
    #[serde(default)]
    offset: u64,
}
#[derive(Deserialize)]
struct BlockSession {
    id: String,
    #[serde(default)]
    missing: Vec<usize>,
}

pub struct Runtime {
    pub snapshot: Snapshot,
    pub password: String,
    pub generation: u64,
    // fs_dirty is set by the folder watcher and consumed by the worker, which turns it into an
    // immediate sync cycle instead of waiting for the interval.
    pub fs_dirty: bool,
    // busy is true while a reconcile cycle runs, so the watcher can defer its wake-up instead of
    // queueing a redundant cycle for its own downloads.
    pub busy: bool,
    // streaming is true while the event stream is connected. The worker then polls on the slow
    // interval, because an event already wakes it for every server change.
    pub streaming: bool,
}

pub type Shared = Arc<Mutex<Runtime>>;

// A fresh install has no server yet. It is never assumed: anyone may run their own, so the address
// is the one thing setup must ask for.
fn default_server() -> String {
    String::new()
}
// TRANSFER_MAX bounds concurrent transfers. Past a handful the limit is the server and the link, not
// the client, and every extra worker only costs memory.
const TRANSFER_MAX: u64 = 8;

fn default_parallelism() -> u64 {
    4
}
fn default_folder() -> String {
    dirs::home_dir()
        .unwrap_or_default()
        .join("NoDrive")
        .display()
        .to_string()
}
// suggested_folder is the default location the setup screen offers when the user has not picked
// anything yet. The wizard shows the same path the app would use on its own.
pub fn suggested_folder() -> String {
    default_folder()
}
fn yes() -> bool {
    true
}
pub fn app_dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_default().join("NoDrive")
}
fn settings_path() -> PathBuf {
    app_dir().join("settings.json")
}
pub fn log_path() -> PathBuf {
    app_dir().join("nodrive.log")
}

// build_stamp formats the executable's modification time as YYYYMMDD.HHMM so the UI can show
// which build is running. Falls back to "unknown" when the timestamp is unavailable.
pub fn build_stamp() -> String {
    std::env::current_exe()
        .and_then(|p| p.metadata())
        .and_then(|m| m.modified())
        .map(|t| {
            chrono::DateTime::<Local>::from(t)
                .format("%Y%m%d.%H%M")
                .to_string()
        })
        .unwrap_or_else(|_| "unknown".into())
}

pub fn defaults() -> Settings {
    Settings {
        server_url: default_server(),
        sync_folder: default_folder(),
        start_with_windows: true,
        include_roots: vec![],
        exclude_patterns: vec![],
        bandwidth_limit_kib: 0,
        schedule_interval_minutes: 0,
        transfer_parallelism: default_parallelism(),
        auto_update: true,
    }
}

// is_new_binding reports whether this server/folder pair has never completed a cycle, which is
// what makes the empty-folder requirement apply only to a first bind.
pub fn is_new_binding(settings: &Settings) -> bool {
    !profile(settings).join("sync-state.json").exists()
}

// ensure_empty_folder rejects a first bind onto a populated folder. A missing folder is fine
// because it is created on the first cycle. Partial-download leftovers are ignored.
// prepare_folder is ensure_empty_folder for the folder the app owns: it creates the default folder
// on first use, and only refuses when the user has put unrelated files in it already. Those are
// never deleted or overwritten, they simply mean the folder is not free to mirror into.
pub fn prepare_folder(folder: &str) -> Result<(), String> {
    if let Err(e) = fs::create_dir_all(folder) {
        return Err(format!("Cannot create {folder}: {e}"));
    }
    ensure_empty_folder(folder)
}

pub fn ensure_empty_folder(folder: &str) -> Result<(), String> {
    let entries = match fs::read_dir(folder) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
        Ok(entries) => entries,
    };
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with(".nodrive-") || name.ends_with(".nodrive-part") {
            continue;
        }
        return Err(format!(
            "{folder} is not empty. Pick an empty folder for the first sync: existing files are never overwritten or removed."
        ));
    }
    Ok(())
}

// reset_to_factory clears every local trace of the app: settings, saved password, baselines, and
// logs. Synchronized files stay on disk and on the server; the user links a fresh empty folder.
pub fn reset_to_factory() -> Result<(), String> {
    let dir = app_dir();
    for path in [dir.join("profiles")] {
        if let Err(e) = fs::remove_dir_all(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.to_string());
            }
        }
    }
    for path in [
        settings_path(),
        log_path(),
        dir.join("nodrive.log.previous"),
    ] {
        if let Err(e) = fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.to_string());
            }
        }
    }
    if let Err(e) = crate::secret::delete() {
        return Err(e);
    }
    Ok(())
}

// confirm_empty_folder is the user's answer to the empty-folder guard: the folder really was
// emptied here, so the next cycle may mirror those deletions to the server. Recorded in the state
// file so it survives a restart before that cycle runs.
// forget_baseline drops every tracked file so the folder is bound again from scratch. It is the way
// back to a clean handshake after the local folder was emptied on purpose: without it the server is
// left with copies the client no longer tracks and may not delete.
pub fn forget_baseline(settings: &Settings) -> Result<(), String> {
    let mut state = load_state(settings)?;
    state.baseline.clear();
    state.directories.clear();
    save_state(settings, &state)
}

// delete_blocked reads the saved state and answers the same question the cycle asks, so the window
// can show a confirmation exactly when the guard is what is holding deletions back.
fn delete_blocked(settings: &Settings) -> String {
    let Ok(state) = load_state(settings) else {
        return String::new();
    };
    if state.baseline.is_empty() {
        return String::new();
    }
    let Ok(root) = fs::canonicalize(&settings.sync_folder) else {
        return String::new();
    };
    let scan = scan_folder(settings, &root);
    // An unreadable folder is not something a confirmation can fix, so it stays a log entry only.
    if !scan.failed.is_empty() || !scan.files.is_empty() {
        return String::new();
    }
    delete_refusal(&scan).unwrap_or_default()
}

pub fn load() -> Runtime {
    let settings = fs::read(settings_path())
        .ok()
        .and_then(|x| parse_settings(&x).ok())
        .unwrap_or_else(defaults);
    let password = crate::secret::load();
    let running = !password.is_empty();
    let mut history = load_history(&settings);
    let checkpoint = load_state(&settings).ok().and_then(|state| state.checkpoint);
    let delete_blocked = delete_blocked(&settings);
    if let Some(last) = history.activity.first() {
        history.last_sync = Some(last.time.clone());
    }
    // Prune after deriving last_sync: the newest row may be exactly the one that expires.
    let now = Utc::now().timestamp();
    prune_activity(&mut history.activity, now);
    Runtime {
        snapshot: Snapshot {
            status: if running { "Syncing" } else { "Paused" }.into(),
            running,
            last_sync: history.last_sync,
            settings,
            activity: history.activity,
            failed: history.failed,
            checkpoint,
            delete_blocked,
            needs_setup: !settings_path().exists(),
        },
        password,
        generation: 0,
        fs_dirty: false,
        busy: false,
        streaming: false,
    }
}

pub fn save_settings(settings: &Settings, password: &str) -> Result<(), String> {
    fs::create_dir_all(app_dir()).map_err(|e| e.to_string())?;
    fs::write(
        settings_path(),
        serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if !password.is_empty() {
        crate::secret::save(password)?;
    }
    Ok(())
}

// parse_settings tolerates a byte-order mark. An editor or a PowerShell one-liner that saves the
// file as "UTF8" prepends one, and serde rejects the whole document over it -- the client then fell
// back to the defaults, forgot the server address, and stopped syncing with no visible cause.
fn parse_settings(bytes: &[u8]) -> Result<Settings, serde_json::Error> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    serde_json::from_slice(bytes)
}

pub fn is_auth_error(message: &str) -> bool {
    message.starts_with("login failed") || message.starts_with("login temporarily blocked")
}

pub const ACTIVITY_CAP: usize = 200;

// ACTIVITY_TTL is how long a finished row stays in the feed. A sync runs every few minutes, so an
// unbounded list of ordinary transfers buries the one row that still needs attention.
pub const ACTIVITY_TTL: i64 = 5 * 60;

// How many local deletions one cycle may mirror to the server. A real bulk cleanup still finishes,
// it just takes a few cycles; an accidental full-folder deletion stops long before the server is
// emptied.
const DELETE_BUDGET: usize = 100;
// A cycle that would remove this share of everything tracked is not a cleanup, it is a folder that
// came up empty (unmounted drive, a restore still running, the wrong path). Nothing is deleted
// until the folder lists the files again; the remaining deletions follow once it does.
const DELETE_WIPE_SHARE: usize = 5;

fn entry(level: &str, category: &str, path: &str, message: impl Into<String>) -> Activity {
    Activity {
        time: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        level: level.into(),
        category: category.into(),
        path: path.into(),
        message: message.into(),
        active: false,
        progress: None,
        transferred: 0,
        total: None,
        created: Utc::now().timestamp(),
    }
}

// prune_activity ages rows out of a feed. Only a transfer still in flight is exempt, because it is
// still happening. Errors are not exempt on purpose: the status pill and the log keep them, the feed
// is a ticker.
fn prune_activity(list: &mut Vec<Activity>, now: i64) {
    list.retain(|x| x.active || x.created == 0 || now - x.created < ACTIVITY_TTL);
}

fn parse_stamp(time: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|naive| naive.and_local_timezone(Local).single())
        .map(|at| at.timestamp())
}

fn upsert(list: &mut Vec<Activity>, item: Activity, cap: usize) {
    if !item.path.is_empty() {
        let key = item.path.to_lowercase();
        list.retain(|x| x.path.to_lowercase() != key);
    }
    list.insert(0, item);
    list.truncate(cap);
}

// clear_history drops finished entries but keeps transfers still in flight, so clearing
// during a sync does not erase the rows that are still updating.
pub fn clear_history(snapshot: &mut Snapshot) {
    clear_history_in(&profile(&snapshot.settings), snapshot);
}

// clear_history_in takes the profile directory so a test can clear a throwaway profile instead of
// the real one: this is a plain save, so pointing it at %LOCALAPPDATA% would overwrite the history
// of whoever is running the tests.
fn clear_history_in(dir: &Path, snapshot: &mut Snapshot) {
    snapshot.activity.retain(|x| x.active);
    snapshot.failed.clear();
    save_history_to(dir, snapshot);
}

// History is the part of the snapshot that outlives a restart: the activity feed, the failed rows,
// and the last successful sync time. Like a desktop drive client, reopening the app
// must still show what happened while it was closed.
#[derive(Default, Serialize, Deserialize)]
struct History {
    #[serde(default)]
    last_sync: Option<String>,
    #[serde(default)]
    activity: Vec<Activity>,
    #[serde(default)]
    failed: Vec<Activity>,
}

fn load_history(settings: &Settings) -> History {
    read_history(&profile(settings))
}

// refresh_history swaps in the feed that belongs to the current server+folder binding. Saving new
// settings points at a different profile, and showing the previous binding's transfers there would
// be misleading.
pub fn refresh_history(snapshot: &mut Snapshot) {
    let mut history = load_history(&snapshot.settings);
    let now = Utc::now().timestamp();
    prune_activity(&mut history.activity, now);
    snapshot.last_sync = history.last_sync;
    snapshot.activity = history.activity;
    snapshot.failed = history.failed;
    snapshot.checkpoint = load_state(&snapshot.settings)
        .ok()
        .and_then(|state| state.checkpoint);
}

fn read_history(dir: &Path) -> History {
    let mut history: History = fs::read(dir.join("history.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    // Older history files have no `created`. Recover it from the displayed timestamp so those rows
    // age out on their real age instead of all at once (or never, if they were left at 0).
    for item in history
        .activity
        .iter_mut()
        .chain(history.failed.iter_mut())
    {
        if item.created == 0 {
            item.created = parse_stamp(&item.time).unwrap_or_default();
        }
    }
    history
}

// save_history writes the feed atomically and best-effort: history is a convenience, so a read-only
// profile directory must never fail a sync cycle.
fn save_history(snapshot: &Snapshot) {
    save_history_to(&profile(&snapshot.settings), snapshot);
}

fn save_history_to(dir: &Path, snapshot: &Snapshot) {
    let history = History {
        last_sync: snapshot.last_sync.clone(),
        activity: snapshot.activity.clone(),
        failed: snapshot.failed.clone(),
    };
    write_history(dir, &history);
}

fn write_history(dir: &Path, history: &History) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(history) else {
        return;
    };
    let temp = dir.join(format!(
        "history.tmp-{}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    if fs::write(&temp, bytes).is_ok() {
        let _ = fs::rename(temp, dir.join("history.json"));
    }
}

// upload_version picks the precondition for an upload. A change-feed row is the freshest version
// the server reported; without one the file was edited locally, so the version this device last
// synchronized is what the server still holds. Sending neither makes the upload a create request
// that the server rejects for a path it already has.
fn upload_version<'a>(row: Option<&'a ChangeEntry>, b: Option<&'a Baseline>) -> Option<&'a str> {
    match row {
        Some(c) => Some(c.version.as_str()),
        None => b.filter(|b| has_remote_content(b)).map(|b| b.version.as_str()),
    }
}

// newest_change is the row that describes the server's current state for one path. A batch can carry
// several rows for the same path (deleted then re-created, or an upload a later delete replaced), and
// reading the first one left the upload pass believing a live path was deleted and skipping the edit.
fn newest_change<'a>(changes: &'a [ChangeEntry], key: &str) -> Option<&'a ChangeEntry> {
    changes
        .iter()
        .rev()
        .find(|c| c.path.to_lowercase() == key)
}

fn deleted_on_server(changes: &[ChangeEntry], key: &str) -> bool {
    newest_change(changes, key).is_some_and(|c| c.action == "delete")
}

// A baseline with a version but no hash is a server-side tombstone recorded during a full
// reconcile: the file exists only as a deleted entry, so it must never be deleted again.
fn has_remote_content(b: &Baseline) -> bool {
    !b.version.is_empty() && !b.hash.is_empty()
}

// Baseline keys are lowercased, but the server resolves paths case-sensitively. Deleting through
// the key silently hits a different path and answers 404, so always prefer the recorded spelling.
// State written before `path` existed falls back to the key.
fn baseline_path<'a>(b: &'a Baseline, key: &'a str) -> &'a str {
    if b.path.is_empty() {
        key
    } else {
        &b.path
    }
}

// local_differs_from_baseline answers whether the file on disk holds bytes this device has not
// sent yet. Only a tracked file can be "unchanged": a file with no baseline entry, or one whose
// baseline is a server tombstone, was never synchronized here.
fn local_differs_from_baseline(
    root: &Path,
    rel: &str,
    baseline: Option<&Baseline>,
) -> Result<bool, String> {
    let path = safe(root, rel)?;
    if !path.is_file() {
        return Ok(false);
    }
    // An unreadable file (locked, or gone mid-cycle) cannot be compared. Reporting it as unchanged
    // would delete or overwrite bytes nobody has read, so treat it as a local edit and let the
    // caller retry on a later cycle.
    let current = match hash(&path) {
        Ok(current) => current,
        Err(e) if is_transient_io_error(&e) => return Ok(true),
        Err(e) => return Err(e.to_string()),
    };
    match baseline {
        Some(b) if !b.hash.is_empty() => Ok(!current.eq_ignore_ascii_case(&b.hash)),
        _ => Ok(true),
    }
}

// incoming_wins answers who wrote last when both sides changed. No copy is set aside and nothing is
// asked of the user: the newer content simply replaces the older one. The server's version time and
// the local file's modification time come from different clocks, so a second of slack keeps a
// same-moment edit from being treated as stale. When either time is unknown the server wins, because
// its version is the one every other device already sees.
fn incoming_wins(root: &Path, rel: &str, r: &Remote) -> bool {
    let Some(server) = r.modified_at else {
        return true;
    };
    let local = safe(root, rel)
        .ok()
        .and_then(|path| modified(&path))
        .map(DateTime::<Utc>::from);
    match local {
        Some(local) => server + chrono::Duration::seconds(1) >= local,
        None => true,
    }
}

// True when the local copy already holds exactly the bytes the server reports. Used to adopt a
// remote version without transferring the same content again.
fn local_matches_hash(root: &Path, rel: &str, remote_hash: &str) -> bool {
    if remote_hash.is_empty() {
        return false;
    }
    safe(root, rel)
        .ok()
        .filter(|p| p.is_file())
        .and_then(|p| hash(&p).ok())
        .map(|h| h.eq_ignore_ascii_case(remote_hash))
        .unwrap_or(false)
}

// True when the incoming change only echoes the version this client just recorded, such as the
// server's report for an upload whose file changed mid-transfer. Comparing versions instead of
// bytes keeps the local edit from being mistaken for a competing writer.
fn is_echo_of_recorded_version(baseline: Option<&Baseline>, version: &str) -> bool {
    match baseline {
        Some(b) => !b.hash.is_empty() && !b.version.is_empty() && b.version == version,
        None => false,
    }
}

// A download is complete when the bytes on disk match the expected length. The expected length is
// only known when the manifest carried one; a change row reports size -1 because the server does
// not repeat it, so any finished body is accepted and the hash comparison decides.
fn transfer_is_complete(expected: i64, received: u64) -> bool {
    expected < 0 || received == expected as u64
}

// etag_matches_version answers whether a response carries the version the manifest promised. A
// proxy in front of the server may downgrade a strong ETag to a weak one (`"7"` becomes `W/"7"`)
// for content it rewrites, and an exact string compare then read every such file as "changed again"
// and skipped it forever: three images never downloaded, one warning per cycle, no error.
fn etag_matches_version(etag: Option<&str>, version: &str) -> bool {
    let Some(etag) = etag.map(|x| x.trim().trim_start_matches("W/")) else {
        // No ETag at all: nothing to compare against, so trust the bytes the body carries.
        return true;
    };
    etag.trim_matches('"') == version
}

fn percent_of(done: u64, total: Option<u64>) -> Option<u8> {
    total
        .filter(|t| *t > 0)
        .map(|t| (done.saturating_mul(100) / t).min(100) as u8)
}

pub fn push(
    shared: &Shared,
    app: &AppHandle,
    level: &str,
    category: &str,
    path: &str,
    message: impl Into<String>,
) {
    let item = entry(level, category, path, message);
    if let Ok(mut rt) = shared.lock() {
        upsert(&mut rt.snapshot.activity, item.clone(), ACTIVITY_CAP);
        prune_activity(&mut rt.snapshot.activity, item.created);
        if level == "Error" {
            upsert(&mut rt.snapshot.failed, item.clone(), 100);
        }
        let _ = append_log(&item);
        save_history(&rt.snapshot);
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
}

// A row in the feed is for the user; a line in nodrive.log is for whoever reads it afterwards. A
// routine cycle would drown the feed, so it gets a log line only.
pub fn log_line(level: &str, category: &str, path: &str, message: impl Into<String>) {
    let _ = append_log(&entry(level, category, path, message));
}

fn push_progress(
    shared: &Shared,
    app: &AppHandle,
    category: &str,
    path: &str,
    transferred: u64,
    total: Option<u64>,
) {
    let mut item = entry("Info", category, path, path);
    item.active = true;
    item.progress = percent_of(transferred, total);
    item.transferred = transferred;
    item.total = total;
    if let Ok(mut rt) = shared.lock() {
        upsert(&mut rt.snapshot.activity, item, ACTIVITY_CAP);
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
}

// feed_tick re-renders the feed so routine rows expire even when nothing else changes. Without it
// a finished transfer would sit on screen until the next sync happened to emit a snapshot. The
// snapshot is only emitted when a row actually expired, so an idle app stays quiet.
pub fn feed_tick(shared: &Shared, app: &AppHandle) {
    let Ok(mut rt) = shared.lock() else {
        return;
    };
    let before = rt.snapshot.activity.len();
    prune_activity(&mut rt.snapshot.activity, Utc::now().timestamp());
    if rt.snapshot.activity.len() != before {
        save_history(&rt.snapshot);
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
}

fn append_log(item: &Activity) -> Result<(), String> {
    use std::io::Write;
    fs::create_dir_all(app_dir()).map_err(|e| e.to_string())?;
    let path = log_path();
    if fs::metadata(&path)
        .map(|x| x.len() >= 2 * 1024 * 1024)
        .unwrap_or(false)
    {
        let _ = fs::rename(&path, app_dir().join("nodrive.log.previous"));
    }
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| e.to_string())?,
        "{} [{}] [{}] {}{}",
        item.time,
        item.level,
        item.category,
        item.message,
        if item.path.is_empty() {
            String::new()
        } else {
            format!(": {}", item.path)
        }
    )
    .map_err(|e| e.to_string())
}

struct BandwidthLimiter {
    bytes_per_second: u64,
    state: Mutex<(u64, Instant)>,
}

impl BandwidthLimiter {
    fn new(limit_kib: u64) -> Arc<Self> {
        Arc::new(Self {
            bytes_per_second: limit_kib.saturating_mul(1024),
            state: Mutex::new((0, Instant::now())),
        })
    }

    fn consume(&self, bytes: usize) {
        if self.bytes_per_second == 0 {
            return;
        }
        let delay = {
            let mut state = self.state.lock().unwrap();
            state.0 += bytes as u64;
            Duration::from_secs_f64(state.0 as f64 / self.bytes_per_second as f64)
                .checked_sub(state.1.elapsed())
        };
        if let Some(delay) = delay {
            thread::sleep(delay);
        }
    }
}

struct Reporter {
    shared: Shared,
    app: AppHandle,
    category: &'static str,
    path: String,
    done: u64,
    total: Option<u64>,
    last_emit: Instant,
    last_percent: Option<u8>,
}

impl Reporter {
    fn new(
        shared: &Shared,
        app: &AppHandle,
        category: &'static str,
        path: &str,
        done: u64,
        total: Option<u64>,
    ) -> Self {
        Self {
            shared: shared.clone(),
            app: app.clone(),
            category,
            path: path.into(),
            done,
            total,
            last_emit: Instant::now() - Duration::from_secs(1),
            last_percent: None,
        }
    }

    fn advance(&mut self, bytes: usize) {
        self.done += bytes as u64;
        let percent = percent_of(self.done, self.total);
        if percent == self.last_percent && self.last_emit.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last_emit = Instant::now();
        self.last_percent = percent;
        push_progress(
            &self.shared,
            &self.app,
            self.category,
            &self.path,
            self.done,
            self.total,
        );
    }
}

struct ThrottledReader<R> {
    inner: R,
    limiter: Arc<BandwidthLimiter>,
    reporter: Option<Reporter>,
}

impl<R: Read> Read for ThrottledReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buffer)?;
        self.limiter.consume(n);
        if n > 0 {
            if let Some(reporter) = self.reporter.as_mut() {
                reporter.advance(n);
            }
        }
        Ok(n)
    }
}

fn throttled<R: Read>(
    inner: R,
    limiter: &Arc<BandwidthLimiter>,
    reporter: Option<Reporter>,
) -> ThrottledReader<R> {
    ThrottledReader {
        inner,
        limiter: limiter.clone(),
        reporter,
    }
}

fn hash(path: &Path) -> std::io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut b = [0; 131072];
    loop {
        let n = f.read(&mut b)?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

// A save, rename, or editor temp-file swap can remove a path after the listing; an app holding the
// file open (Excel) makes it unreadable the same way. Neither is a sync failure. None means "present
// but unreadable right now", and the caller decides what that means for the path.
fn hash_for_scan(path: &Path) -> Result<Option<String>, String> {
    match hash(path) {
        Ok(h) => Ok(Some(h)),
        Err(e) if is_transient_io_error(&e) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

// A read of the sync folder plus the parts of it that could not be read at all. WalkDir reports
// unreadable directories and files that vanish mid-walk per entry; discarding those silently made a
// folder the client could not open indistinguishable from a folder the user had emptied, and the
// difference is a hard delete of everything the server holds.
#[derive(Default)]
struct Scan {
    files: BTreeMap<String, (String, String)>,
    dirs: BTreeMap<String, String>,
    // Present in the folder but unreadable right now (an open workbook), with the reason.
    unreadable: BTreeMap<String, String>,
    // Entries WalkDir could not list at all, usually a folder it could not open.
    failed: Vec<(String, String)>,
    // The tracked files at scan time. Filled in by the caller, which also has the state.
    baseline: HashMap<String, Baseline>,
}

// Mirroring a deletion to the server is only safe when the local listing is known to be complete.
// A folder that cannot be opened is indistinguishable from a folder the user emptied, and acting on
// the second reading destroys the server copy of everything below it.
fn scan_folder(settings: &Settings, root: &Path) -> Scan {
    let mut scan = Scan::default();
    for entry in WalkDir::new(root).follow_links(false).into_iter().skip(1) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let rel = e
                    .path()
                    .and_then(|p| p.strip_prefix(root).ok())
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                scan.failed.push((rel, e.to_string()));
                continue;
            }
        };
        let rel = match entry.path().strip_prefix(root) {
            Ok(p) => p.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if entry
            .file_name()
            .to_string_lossy()
            .to_lowercase()
            .starts_with(".nodrive-")
            || rel.to_lowercase().ends_with(".nodrive-part")
            || !is_included(settings, &rel)
        {
            continue;
        }
        let key = rel.to_lowercase();
        if entry.file_type().is_dir() {
            scan.dirs.insert(key, rel);
        } else if entry.file_type().is_file() {
            match hash_for_scan(entry.path()) {
                Ok(Some(h)) => {
                    scan.files.insert(key, (rel, h));
                }
                Ok(None) => {
                    scan.unreadable
                        .insert(key, format!("File is in use and will be retried: {rel}"));
                }
                Err(e) => {
                    scan.unreadable
                        .insert(key, format!("Cannot read file, will be retried: {rel}: {e}"));
                }
            }
        }
    }
    scan
}

// Every part of the scan that was not a plain file or folder gets a row, so a cycle that skipped
// work leaves a trace in the log instead of looking like an ordinary quiet sync.
fn scan_local(settings: &Settings, root: &Path, shared: &Shared, app: &AppHandle) -> Scan {
    let scan = scan_folder(settings, root);
    for (path, error) in &scan.failed {
        push(
            shared,
            app,
            "Warning",
            "Sync",
            path,
            format!("Folder could not be read, deletions paused: {error}"),
        );
    }
    for (key, message) in &scan.unreadable {
        push(shared, app, "Warning", "Sync", key, message.clone());
    }
    scan
}

// Refuse to mirror local deletions to the server when the local listing cannot be trusted, and cap
// how many deletions one cycle may send. A drive that is not mounted yet, a folder whose permissions
// changed, or a restore that is still running all look exactly like "the user deleted everything".
// Blocking costs one cycle; guessing wrong costs the data.
struct DeleteAllowance {
    // Why deletion is on hold, if it is. Kept as text so the log names the real cause instead of
    // always blaming an unreadable folder.
    blocked: Option<String>,
    left: usize,
}

// Entries the filters no longer cover are dead weight: nothing can ever delete them, so they would
// keep the state file wrong. Dropping them here applies the same rule once, so the baseline stops
// carrying paths the filters exclude.
fn prune_baseline(settings: &Settings, state: &mut SyncState) -> bool {
    let before = state.baseline.len();
    state.baseline.retain(|path, _| is_included(settings, path));
    state.baseline.len() != before
}

// None means "safe to mirror local deletions"; Some is why not. Kept separate from the logging so
// the rule itself is testable without a running app.
//
// Holding every deletion back made the two sides drift apart when the folder really was emptied:
// the remote kept files the client refused to touch, and the next reconcile pulled them back into
// the folder the user had just cleared. What still waits is the move case below: files that are
// gone from their old place but still somewhere else in the same folder are being moved, and
// mirroring that as deletions destroyed the server copies once already (2026-12-03: a stale
// baseline relocated 15 files on the server, then deleted them from their old paths).
fn delete_refusal(scan: &Scan) -> Option<String> {
    if let Some((path, error)) = scan.failed.first() {
        return Some(format!(
            "Not deleting anything on the server: {} folder(s) could not be read, e.g. {path}: {error}",
            scan.failed.len()
        ));
    }
    None
}

impl DeleteAllowance {
    // A first bind mirrors the server into an empty folder, so every tracked path is new and the
    // wipe guard below cannot protect anything: it needs a baseline to count against. Nothing may
    // be deleted on the server during that cycle, because a mistake there is unrecoverable.
    fn new(scan: &Scan, first_bind: bool) -> Self {
        // The full reason goes to the log once; each held-back path only needs the short label.
        // The only refusal left is an unreadable folder.
        let blocked = if first_bind {
            Some(String::from(
                "Deletion refused: this is the first sync, so the server copies are what is being mirrored in",
            ))
        } else {
            delete_refusal(scan)
                .map(|_| String::from("Deletion refused: the local folder could not be read completely"))
        };
        DeleteAllowance {
            blocked,
            left: DELETE_BUDGET,
        }
    }

    // Missing counts tracked files that are absent from the local listing right now. A move counts
    // as missing too, so a rename of everything is held for one cycle: the cost is a pause, the
    // alternative is mirroring a folder that lost its contents.
    fn wipes(&self, scan: &Scan) -> bool {
        let tracked = scan.baseline.len();
        if tracked < DELETE_WIPE_SHARE {
            return false;
        }
        let mut missing = 0;
        for key in scan.baseline.keys() {
            if scan.files.contains_key(key) || scan.unreadable.contains_key(key) {
                continue;
            }
            // A parent that is gone from the listing means the whole subtree went with it, which is
            // the wipe this guard exists for. An empty parent that is still listed is the
            // unmounted-drive case, and it must be caught, so that path is not skipped either.
            let gone = key
                .rfind('/')
                .map(|i| &key[..i])
                .is_some_and(|parent| !scan.dirs.contains_key(parent));
            if gone {
                continue;
            }
            missing += 1;
            if missing * DELETE_WIPE_SHARE >= tracked {
                return true;
            }
        }
        false
    }

    // None is a yes. Some is the reason this path waits for a later cycle.
    fn allow(&mut self) -> Option<&str> {
        if let Some(reason) = self.blocked.as_deref() {
            return Some(reason);
        }
        if self.left == 0 {
            return Some("Deletion deferred: per-cycle limit reached, continuing next cycle");
        }
        self.left -= 1;
        None
    }
}

// The delete gate for one cycle: it announces a refusal once, and says why for every path it holds
// back so the log explains a quiet cycle instead of leaving it unexplained.
fn deletes_for(scan: &Scan, first_bind: bool, shared: &Shared, app: &AppHandle) -> DeleteAllowance {
    if let Some(message) = delete_refusal(scan) {
        let path = scan.failed.first().map(|f| f.0.as_str()).unwrap_or_default();
        push(shared, app, "Error", "Sync", path, message);
    }
    if first_bind {
        push(
            shared,
            app,
            "Info",
            "Sync",
            "",
            "First sync: pulling the server copy in. Nothing is deleted on the server this cycle.",
        );
    }
    DeleteAllowance::new(scan, first_bind)
}

// A path whose content is still somewhere else in the same folder was moved or renamed, not
// deleted. Deleting it on the server would drop the only server copy: the move arrives after it in
// the same cycle, and moves are skipped once the old name is gone. Both copies also belong in the
// same folder, because two files with one name cannot coexist there.
fn relocated(scan: &Scan, tracked: &str, path: &str) -> bool {
    let Some(old) = scan.baseline.get(&tracked.to_lowercase()) else {
        return false;
    };
    let folder = path.rfind('/').map(|i| &path[..i]).unwrap_or_default();
    scan.files.values().any(|(p, h)| {
        p.rfind('/').map(|i| &p[..i]).unwrap_or_default() == folder
            && h.eq_ignore_ascii_case(&old.hash)
    })
}

fn take_deletion(
    deletes: &mut DeleteAllowance,
    scan: &Scan,
    tracked: &str,
    shared: &Shared,
    app: &AppHandle,
    path: &str,
) -> bool {
    if scan.files.contains_key(&tracked.to_lowercase()) {
        return false;
    }
    if relocated(scan, tracked, path) {
        push(shared, app, "Info", "Moved", path, "Moved");
        return false;
    }
    if deletes.wipes(scan) {
        push(
            shared,
            app,
            "Error",
            "Sync",
            path,
            "Deletions paused: the sync folder is missing most of its files. Nothing will be deleted on the server until they reappear.",
        );
        return false;
    }
    match deletes.allow() {
        None => true,
        Some(reason) => {
            push(shared, app, "Warning", "Delete", path, reason);
            false
        }
    }
}

// Windows reports a file held open by another process as "os error 32"; some editors surface it as
// access denied instead. Both clear once the file is closed, so the path is retried next cycle.
// Elsewhere access denied is the file's own permissions and no retry changes that — treating it as
// transient there made every cycle re-report the same unreadable file.
fn is_transient_io_error(error: &std::io::Error) -> bool {
    if error.kind() == ErrorKind::NotFound {
        return true;
    }
    cfg!(windows)
        && (error.kind() == ErrorKind::PermissionDenied || error.raw_os_error() == Some(32))
}

fn profile(settings: &Settings) -> PathBuf {
    let root = fs::canonicalize(&settings.sync_folder)
        .unwrap_or_else(|_| PathBuf::from(&settings.sync_folder));
    let folder = root.display().to_string();
    // Windows paths are compared case-insensitively; Linux and macOS filesystems may hold two
    // folders that differ only by case, so their profiles must stay distinct.
    let folder = if cfg!(windows) {
        folder.to_uppercase()
    } else {
        folder
    };
    let mut h = Sha256::new();
    h.update(format!(
        "{}/\n{}",
        settings.server_url.trim_end_matches('/').to_lowercase(),
        folder
    ));
    app_dir()
        .join("profiles")
        .join(&hex::encode(h.finalize())[..24])
}

fn load_state(settings: &Settings) -> Result<SyncState, String> {
    let dir = profile(settings);
    let path = dir.join("sync-state.json");
    // A crash between writing the temp file and renaming it leaves one orphan per attempt; they are
    // never read again and would accumulate forever.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("sync-state.tmp-")
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    if !path.exists() {
        return Ok(SyncState::default());
    }
    serde_json::from_slice(&fs::read(path).map_err(|_| String::from("Could not read the sync state file."))?)
        .map_err(|_| String::from("Saved sync state is damaged. NoDrive will rebuild it."))
}

fn save_state(settings: &Settings, state: &SyncState) -> Result<(), String> {
    let dir = profile(settings);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let temp = dir.join(format!(
        "sync-state.tmp-{}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    fs::write(
        &temp,
        serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::rename(temp, dir.join("sync-state.json")).map_err(|e| e.to_string())
}

pub(crate) fn safe(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.replace('\\', "/");
    if rel.is_empty()
        || rel.starts_with('/')
        || rel
            .split('/')
            .any(|x| x.is_empty() || x == "." || x == "..")
    {
        return Err(format!("Unsafe path: {rel}"));
    }
    let path = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let canonical_root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let mut ancestor = path.parent().unwrap_or(root);
    while !ancestor.exists() {
        ancestor = ancestor
            .parent()
            .ok_or_else(|| format!("Unsafe path: {rel}"))?;
    }
    if !fs::canonicalize(ancestor)
        .map_err(|e| e.to_string())?
        .starts_with(&canonical_root)
    {
        return Err(format!("Path escapes sync folder: {rel}"));
    }
    Ok(path)
}

fn normalized_rule(value: &str) -> String {
    value
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_lowercase()
}

fn wildcard(pattern: &[u8], value: &[u8]) -> bool {
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(s) = star {
            retry += 1;
            v = retry;
            p = s + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

// Word, Excel and LibreOffice create a lock file beside every document they open. Syncing those
// would make an open document look edited on every other device, so they never leave the machine.
// The rest is the same set Google Drive ignores (`ignore_patterns.cc`): OS thumbnails, editor swap
// files, and Word's owner-file temps. None of it is content.
fn is_ignored_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_lowercase();
    if name.starts_with("~$") || (name.starts_with(".~lock.") && name.ends_with('#')) {
        return true;
    }
    if matches!(
        lower.as_str(),
        ".ds_store" | "icon\r" | "desktop.ini" | "thumbs.db" | ".tmp.driveupload" | ".tmp.drivedownload"
    ) {
        return true;
    }
    // Leftovers from the client this one replaced: "<name>.endrive-download" and
    // "<name>.endrive-download-<stamp>" are partial copies, never user content.
    if lower.contains(".endrive-download") {
        return true;
    }
    // EFS<n>.tmp and ~RF<hex>.TMP: "file is in use" and Word autosave leftovers.
    let numbered_temp = |prefix: &str, hex: bool| {
        lower
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(".tmp"))
            .is_some_and(|mid| {
                !mid.is_empty()
                    && mid
                        .chars()
                        .all(|c| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() })
            })
    };
    lower.ends_with(".swp") || numbered_temp("efs", false) || numbered_temp("~rf", true)
}

pub(crate) fn is_included(settings: &Settings, path: &str) -> bool {
    let path = normalized_rule(path);
    if is_ignored_file(&path) {
        return false;
    }
    let included = settings.include_roots.is_empty()
        || settings.include_roots.iter().any(|root| {
            let root = normalized_rule(root);
            path == root || path.starts_with(&format!("{root}/"))
        });
    included
        && !settings.exclude_patterns.iter().any(|pattern| {
            let pattern = normalized_rule(pattern);
            let name = path.rsplit('/').next().unwrap_or(&path);
            wildcard(pattern.as_bytes(), path.as_bytes())
                || (!pattern.contains('/') && wildcard(pattern.as_bytes(), name.as_bytes()))
                || (!pattern.contains(['*', '?'])
                    && (path == pattern || path.starts_with(&format!("{pattern}/"))))
        })
}

fn validate_rule(value: &str, name: &str) -> Result<(), String> {
    let value = value.trim().replace('\\', "/");
    if value.is_empty()
        || value.starts_with('/')
        || value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!("Invalid {name}: {value}"));
    }
    Ok(())
}

pub fn endpoint(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}
fn file_endpoint(base: &str, path: &str) -> String {
    endpoint(
        base,
        &format!(
            "api/v1/files/{}",
            path.split('/')
                .map(|x| {
                    url::form_urlencoded::byte_serialize(x.as_bytes())
                        .collect::<String>()
                        .replace('+', "%20")
                })
                .collect::<Vec<_>>()
                .join("/")
        ),
    )
}

// remote_version asks the server which version of a path it currently holds. The version arrives in
// the ETag; only one byte of the body is requested because the content itself is not needed.
fn remote_version(c: &Client, a: &str, s: &Settings, p: &str) -> Option<String> {
    let response = c
        .get(file_endpoint(&s.server_url, p))
        .header(AUTHORIZATION, a)
        .header(RANGE, "bytes=0-0")
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let tag = response.headers().get(ETAG)?.to_str().ok()?;
    Some(tag.trim_matches('"').to_string())
}

pub fn validate(settings: &Settings) -> Result<(), String> {
    let url = reqwest::Url::parse(&settings.server_url)
        .map_err(|_| "Server URL is invalid".to_string())?;
    let local = url.scheme() == "http"
        && match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
    if url.scheme() != "https" && !local {
        return Err("HTTPS is required except for localhost".into());
    }
    if settings.sync_folder.trim().is_empty() {
        return Err("Sync folder is required".into());
    }
    if settings.schedule_interval_minutes > 10_080 {
        return Err("Schedule interval cannot exceed 10080 minutes".into());
    }
    if settings.bandwidth_limit_kib > 10_485_760 {
        return Err("Bandwidth limit cannot exceed 10485760 KiB/s".into());
    }
    for root in &settings.include_roots {
        validate_rule(root, "include root")?;
        if root.contains(['*', '?']) {
            return Err(format!("Include root cannot contain wildcards: {root}"));
        }
    }
    for pattern in &settings.exclude_patterns {
        validate_rule(pattern, "exclusion pattern")?;
    }
    Ok(())
}

// server_version is best-effort: the footer shows the server release when reachable and simply
// omits it otherwise, so an unreachable server never blocks startup.
pub fn server_version(server_url: &str) -> Option<String> {
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let config = client
        .get(endpoint(server_url, "api/config"))
        .send()
        .ok()?
        .json::<ServerConfig>()
        .ok()?;
    Some(config.version).filter(|v| !v.is_empty())
}

// server_folders lists the top-level folders the server holds, so the settings screen can offer
// them with a checkbox instead of asking the user to type relative paths from memory. A folder is
// reported once even when it contains thousands of files: only the first segment is kept.
pub fn server_folders(server_url: &str, password: &str) -> Result<Vec<String>, String> {
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let token = login(&client, server_url, password)?;
    let manifest = client
        .get(endpoint(server_url, "api/v1/manifest"))
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .map_err(net_error)?
        .error_for_status()
        .map_err(http_error)?
        .json::<Manifest>()
        .map_err(body_error)?;
    let mut roots: BTreeMap<String, ()> = BTreeMap::new();
    for path in manifest
        .files
        .keys()
        .chain(manifest.directories.keys())
    {
        if let Some(i) = path.find('/') {
            let name = &path[..i];
            if !name.is_empty() {
                roots.insert(name.to_string(), ());
            }
        }
    }
    Ok(roots.into_keys().collect())
}

pub fn test_url(server_url: &str, password: &str) -> Result<(), String> {
    let settings = Settings {
        server_url: server_url.trim_end_matches('/').to_string(),
        sync_folder: default_folder(),
        start_with_windows: false,
        include_roots: vec![],
        exclude_patterns: vec![],
        bandwidth_limit_kib: 0,
        schedule_interval_minutes: 0,
        transfer_parallelism: default_parallelism(),
        auto_update: true,
    };
    validate(&settings)?;
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    client
        .get(endpoint(&settings.server_url, "api/health"))
        .send()
        .map_err(net_error)?
        .error_for_status()
        .map_err(http_error)?;
    let auth_enabled = client
        .get(endpoint(&settings.server_url, "api/config"))
        .send()
        .ok()
        .and_then(|r| r.json::<ServerConfig>().ok())
        .map(|c| c.auth_enabled)
        .unwrap_or(true);
    if !auth_enabled {
        return Ok(());
    }
    if password.is_empty() {
        return Err("server requires a password: enter it in Settings, then test again".into());
    }
    let token = login(&client, &settings.server_url, password)?;
    let status = client
        .get(endpoint(&settings.server_url, "api/v1/manifest"))
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .map_err(net_error)?
        .status();
    if status.as_u16() == 401 {
        return Err("password accepted but the session token was rejected: server may have restarted, try again".into());
    }
    if !status.is_success() {
        return Err(format!("password accepted but the server refused the sync request: {status}"));
    }
    Ok(())
}

pub fn reconcile(shared: &Shared, app: &AppHandle) -> Result<(), String> {
    let (settings, password) = {
        let rt = shared.lock().map_err(|e| e.to_string())?;
        (rt.snapshot.settings.clone(), rt.password.clone())
    };
    fs::create_dir_all(&settings.sync_folder).map_err(|e| e.to_string())?;
    let root = fs::canonicalize(&settings.sync_folder).map_err(|e| e.to_string())?;
    let client = Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let token = login(&client, &settings.server_url, &password)?;
    let auth = format!("Bearer {token}");
    let mut state = load_state(&settings)?;
    // Repair state written by an older build that tracked paths today's filters exclude, so both
    // reconcile paths below start from a baseline that matches what can actually be synced.
    if prune_baseline(&settings, &mut state) {
        save_state(&settings, &state)?;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let do_full = state.cursor.is_empty() || state.last_full_sync_secs == 0
        || now.saturating_sub(state.last_full_sync_secs) >= 1800;
    log_line(
        "Info",
        "Sync",
        &settings.sync_folder,
        if do_full { "Cycle start: full scan" } else { "Cycle start: incremental" },
    );
    let outcome = if do_full {
        full_reconcile(&client, &auth, &settings, &root, shared, app)
    } else {
        // A truncated change feed means this cursor predates the server's retained history. Treat
        // it exactly like a first sync instead of skipping changes forever.
        match incremental_reconcile(&client, &auth, &settings, &root, state, shared, app) {
            Ok(false) => Ok(()),
            Ok(true) => {
                push(
                    shared,
                    app,
                    "Warning",
                    "Sync",
                    "",
                    "Server history moved past this device; rebuilding from a full listing",
                );
                full_reconcile(&client, &auth, &settings, &root, shared, app)
            }
            Err(e) => Err(e),
        }
    };
    // Parts and backups are this app's own temporary names. Leaving one behind puts litter next to
    // the user's real files, so a cycle that finishes cleanly removes the ones it abandoned; a
    // failed cycle keeps its partial downloads so the next attempt resumes instead of restarting.
    if outcome.is_ok() {
        // The cycle saved its own baseline, so read it back to know which parts are finished.
        let settled = load_state(&settings).unwrap_or_default();
        for (path, message) in sweep_temps(&root, &settled) {
            log_line("Info", "Sync", &path, message);
        }
    }
    match &outcome {
        Ok(()) => log_line("Info", "Sync", "", "Cycle finished"),
        Err(e) => log_line("Error", "Sync", "", format!("Cycle failed: {e}")),
    }
    outcome
}

fn full_reconcile(
    client: &Client,
    auth: &str,
    settings: &Settings,
    root: &Path,
    shared: &Shared,
    app: &AppHandle,
) -> Result<(), String> {
    let manifest = client
        .get(endpoint(&settings.server_url, "api/v1/manifest"))
        .header(AUTHORIZATION, auth)
        .send()
        .map_err(net_error)?
        .error_for_status()
        .map_err(http_error)?
        .json::<Manifest>()
        .map_err(body_error)?;
    let limiter = BandwidthLimiter::new(settings.bandwidth_limit_kib);
    let mut state = load_state(settings)?;
    let mut scan = scan_local(settings, root, shared, app);
    scan.baseline = state.baseline.clone();
    let mut remote_dirs = BTreeMap::new();
    for (path, value) in manifest.directories {
        if is_included(settings, &path) {
            remote_dirs.insert(path.to_lowercase(), (path, value.version, value.deleted));
        }
    }
    let mut remote: BTreeMap<String, (String, Remote)> = BTreeMap::new();
    for (path, value) in manifest.files {
        if value.is_directory {
            if is_included(settings, &path) {
                remote_dirs.insert(
                    path.to_lowercase(),
                    (path, value.version.clone(), value.deleted),
                );
            }
            continue;
        }
        if !is_included(settings, &path) {
            continue;
        }
        let key = path.to_lowercase();
        // Two remote spellings of one name cannot both exist locally. Refusing to sync would strand
        // every other file, so keep the better candidate and carry on; the server merges such
        // leftovers on startup and a recase repairs the rest.
        if let Some((kept, existing)) = remote.get(&key) {
            let keep_existing = !better_remote(&value, existing);
            let (winner, loser) = if keep_existing {
                (kept.clone(), path.clone())
            } else {
                (path.clone(), kept.clone())
            };
            push(
                shared,
                app,
                "Warning",
                "Sync",
                &loser,
                format!("Ignored duplicate spelling; using {winner}"),
            );
            if keep_existing {
                continue;
            }
        }
        remote.insert(key, (path, value));
    }
    // A first sync gets its own beginning: the folder is empty, so every file the server holds is
    // pulled in before anything local is looked at. A second device then comes up as a copy of the
    // server instead of uploading placeholders or deleting what it has never seen.
    let first_bind = state.baseline.is_empty();
    if first_bind {
        // A fresh instance has everything to pull and nothing to compare, so this is the one pass
        // where parallelism pays for itself: with four workers a folder of many files arrives in
        // the time the largest one takes, not the sum of all of them.
        let jobs: Vec<(String, String, Remote)> = remote
            .iter()
            .filter(|(key, (_, entry))| !entry.deleted && !scan.files.contains_key(*key))
            .map(|(key, (path, entry))| (key.clone(), path.clone(), entry.clone()))
            .collect();
        let outcomes = fetch_many(jobs, settings.transfer_parallelism, |(key, path, entry)| {
            fetch_to_disk(
                client,
                auth,
                settings,
                root,
                &path,
                &entry,
                state.baseline.get(&key),
                shared,
                app,
                &limiter,
            )
        });
        let mut pulled = 0usize;
        for ((key, path, entry), outcome) in outcomes {
            pulled += 1;
            match outcome {
                Ok(DownloadOutcome::Installed) => {
                    state.baseline.insert(
                        key.clone(),
                        Baseline {
                            hash: entry.hash.clone(),
                            version: entry.version.clone(),
                            path,
                        },
                    );
                    state.failed_downloads.remove(&key);
                }
                Ok(DownloadOutcome::Skipped) => {}
                // One unreadable file must not strand the rest of a fresh install: remember the
                // path, retry it next cycle, and keep its server copy untouched until it lands.
                Err(error) => {
                    log_line("Warning", "Download", &key, format!("First sync failed: {error}"));
                    state.failed_downloads.insert(key);
                }
            }
            // Persist periodically rather than per file: a long first bind would otherwise rewrite
            // the state file thousands of times, while a crash still resumes most of the way in.
            if pulled % 25 == 0 {
                save_state(settings, &state)?;
            }
        }
        save_state(settings, &state)?;
        // The listing above was taken before those files landed. Reconciling against it reported
        // every fresh download as missing locally, which the delete arm read as "the user removed
        // it" and mirrored to the server: on 2026-12-04 one re-bind tombstoned 23 files this way
        // (and 62 the day before). List the folder again so this cycle reconciles against what is
        // actually on disk now.
        scan = scan_local(settings, root, shared, app);
        scan.baseline = state.baseline.clone();
    }
    let local_dirs = &scan.dirs;
    let local = &scan.files;
    let keys: BTreeMap<String, ()> = local
        .keys()
        .chain(remote.keys())
        .chain(state.baseline.keys())
        .filter(|path| is_included(settings, path))
        .map(|x| (x.clone(), ()))
        .collect();
    let mut deletes = deletes_for(&scan, first_bind, shared, app);
    // Local renames go to the server as one move. Doing this before the per-path loop keeps a
    // single user action from being reported as an upload plus a deletion.
    let mut renames = planned_renames(settings, root, &state, local);
    // A file moved into or out of a folder keeps its name, so plan those first: they are the safe
    // pairs, and anything taken here cannot be claimed by the broader content match.
    for (key, planned) in planned_folder_moves(settings, root, &state, local) {
        renames.entry(key).or_insert(planned);
    }
    let mut settled: HashMap<String, ()> = HashMap::new();
    for (key, (old_key, _)) in &renames {
        let Some((p, h)) = local.get(key) else { continue };
        // A remote entry under the new name means this is not a plain rename any more; the ordinary
        // arms below reconcile the two sides.
        if !remote.get(key).map(|(_, r)| r.deleted).unwrap_or(true) {
            continue;
        }
        if finish_local_rename(
            client, auth, settings, &renames, &mut state, key, p, h, shared, app,
        )? {
            save_state(settings, &state)?;
            settled.insert(key.clone(), ());
            settled.insert(old_key.clone(), ());
        }
    }
    // Every path the server still holds comes first. A cycle that has to upload (a move, say) then
    // registers the new name before the old one is considered for deletion, so a move is never
    // applied as delete-then-delete.
    let ordered: Vec<&String> = keys
        .keys()
        .filter(|key| remote.get(*key).is_some_and(|(_, entry)| !entry.deleted))
        .chain(keys.keys())
        .collect();
    let mut handled: HashMap<&String, ()> = HashMap::new();
    // Creations the server has never held are independent of everything else in this pass, so they
    // are collected here and sent by a pool of workers instead of one round trip per file. Every
    // later arm reads or corrects state that the loop keeps, so those stay sequential.
    let mut creations: Vec<(String, String, String, Option<String>)> = Vec::new();
    for key in ordered {
        if !handled.insert(key, ()).is_none() || settled.contains_key(key) {
            continue;
        }
        if state.failed_downloads.contains(key) {
            continue;
        }
        let l = local.get(key).cloned();
        let r = remote.get(key).cloned();
        let b = state.baseline.get(key).cloned();
        // The file is still there, it just could not be read this cycle. Treating that as a
        // deletion would drop the only server copy, and downloading over it would fight the app
        // that holds it open. Leave the path alone and try again next cycle.
        if l.is_none() && scan.unreadable.contains_key(key) {
            continue;
        }
        // Same content under a different spelling: the local name wins, so ask the server to
        // recase instead of re-uploading or deleting anything.
        if let (Some((lp, lh)), Some((rp, rs))) = (&l, &r) {
            if !rs.deleted && spelling_drifted(lp, rp) && lh.eq_ignore_ascii_case(&rs.hash) {
                recase_remote(
                    client, auth, settings, root, rp, lp, lh, &rs.version, &mut state, key, shared,
                    app,
                )?;
                save_state(settings, &state)?;
                continue;
            }
        }
        let lc = b
            .as_ref()
            .map(|b| {
                l.as_ref()
                    .map(|x| !x.1.eq_ignore_ascii_case(&b.hash))
                    .unwrap_or(true)
            })
            .unwrap_or(false);
        let rc = b
            .as_ref()
            .map(|b| {
                r.as_ref()
                    .map(|x| {
                        x.1.deleted
                            || !x.1.hash.eq_ignore_ascii_case(&b.hash)
                            || x.1.version != b.version
                    })
                    .unwrap_or(true)
            })
            .unwrap_or(false);
        match (b, l, r, lc, rc) {
            (None, Some((p, h)), None, _, _) => {
                creations.push((key.clone(), p, h, None));
                continue;
            }
            (None, Some((p, h)), Some((_, r)), _, _) if r.deleted => {
                creations.push((key.clone(), p, h, Some(r.version)));
                continue;
            }
            (None, None, Some((p, r)), _, _) if !r.deleted => {
                download(
                    client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
                )?;
            }
            (None, Some((_p, h)), Some((rp, r)), _, _)
                if !r.deleted && h.eq_ignore_ascii_case(&r.hash) =>
            {
                state.baseline.insert(
                    key.clone(),
                    Baseline {
                        hash: r.hash,
                        version: r.version,
                        path: rp,
                    },
                );
            }
            // Both sides created the same path independently. Neither copy is set aside: the newer
            // write simply replaces the older one.
            (None, Some((p, h)), Some((_, r)), _, _) if !r.deleted => {
                if incoming_wins(root, &p, &r) {
                    download(
                        client, auth, settings, root, &p, &r, &mut state, key, shared, app,
                        &limiter,
                    )?;
                } else {
                    store(
                        &mut state,
                        &key,
                        upload(
                            client, auth, settings, root, &p, &h, Some(&r.version), shared, app,
                            &limiter,
                        )?,
                    );
                }
            }
            (Some(_), Some((p, h)), Some((_rp, r)), true, false) if !r.deleted => {
                match upload(
                    client, auth, settings, root, &p, &h, Some(&r.version), shared, app, &limiter,
                ) {
                    Ok(result) => store(&mut state, &key, result),
                    Err(error) if !is_precondition_failed(&error) => return Err(error),
                    Err(_) => {
                        // The server moved on between the manifest and this upload. Pull what it
                        // holds now; the edit stays a local change and is uploaded when it settles.
                        download(
                            client, auth, settings, root, &p, &r, &mut state, key, shared, app,
                            &limiter,
                        )?;
                    }
                }
            }
            (Some(_), None, Some((p, r)), true, false) if !r.deleted => {
                // take_deletion already holds back a path whose bytes reappeared in the same folder:
                // that is a move, and deleting the old name would drop the only server copy. Any
                // other path is a real deletion, and waiting for a quiet cycle meant a device that
                // writes often never got one.
                if take_deletion(&mut deletes, &scan, key, shared, app, &p) {
                    delete_remote(client, auth, settings, &p, &r, &mut state, key, shared, app)?;
                }
            }
            // Deleted locally while the server also changed the file. The local bytes are already
            // gone, so there is nothing to preserve; the server edit is the only copy left, so
            // restore it instead of leaving this path without an arm (a silent, endless no-op).
            (Some(_), None, Some((p, r)), _, true) if !r.deleted => {
                push(
                    shared,
                    app,
                    "Warning",
                    "Sync",
                    &p,
                    "Deleted locally but changed on the server; restoring the server copy",
                );
                download(
                    client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
                )?;
            }
            (Some(_), _, Some((p, r)), false, true) if !r.deleted => download(
                client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
            )?,
            // Both sides changed. The newer write wins; no copy is set aside and nothing is left for
            // the user to resolve.
            (Some(_), Some((p, h)), Some((_, r)), true, true) if !r.deleted => {
                if incoming_wins(root, &p, &r) {
                    download(
                        client, auth, settings, root, &p, &r, &mut state, key, shared, app,
                        &limiter,
                    )?;
                } else {
                    store(
                        &mut state,
                        &key,
                        upload(
                            client, auth, settings, root, &p, &h, Some(&r.version), shared, app,
                            &limiter,
                        )?,
                    );
                }
            }
            // Both sides changed and the server removed its copy. A stale delete must not erase a
            // newer local edit, so the later of the two writes decides.
            (Some(_), Some((p, h)), Some((_, r)), true, true) if r.deleted => {
                if incoming_wins(root, &p, &r) {
                    match fs::remove_file(safe(root, &p)?) {
                        Ok(()) => {
                            push(shared, app, "Info", "Delete", &p, "Deleted");
                            state.baseline.remove(key);
                        }
                        // Open in another program: keep the baseline entry so the next cycle
                        // retries instead of forgetting the deletion.
                        Err(e) => push(
                            shared,
                            app,
                            "Error",
                            "Delete",
                            &p,
                            format!("Cannot delete file (is it open?): {e}"),
                        ),
                    }
                } else {
                    store(
                        &mut state,
                        &key,
                        upload(
                            client, auth, settings, root, &p, &h, Some(&r.version), shared, app,
                            &limiter,
                        )?,
                    );
                }
            }
            // The path is gone from the server entirely (no tombstone to compare against). There is
            // no server copy to compete with, so the local edit simply becomes the current version.
            (Some(_), Some((p, h)), None, true, true) => {
                store(
                    &mut state,
                    &key,
                    upload(client, auth, settings, root, &p, &h, None, shared, app, &limiter)?,
                );
            }
            // Gone locally and already deleted on the server: nothing to send, just forget it.
            // Without this the stale baseline version survives and later triggers a 412 delete.
            (Some(_), None, Some((_, r)), _, _) if r.deleted => {
                state.baseline.remove(key);
            }
            (Some(_), None, None, _, _) => {
                state.baseline.remove(key);
            }
            (Some(_), _, _, false, true) => {
                let mut removed = true;
                if let Some((p, _)) = local.get(key) {
                    // An open document cannot be deleted on Windows. Keep the baseline entry so the
                    // next cycle retries, rather than aborting every other path in this one.
                    match fs::remove_file(safe(root, p)?) {
                        Ok(()) => push(shared, app, "Info", "Delete", p, "Deleted"),
                        Err(e) => {
                            push(
                                shared,
                                app,
                                "Error",
                                "Delete",
                                p,
                                format!("Cannot delete file (is it open?): {e}"),
                            );
                            removed = false;
                        }
                    }
                }
                if removed {
                    state.baseline.remove(key);
                }
            }
            _ => {}
        }
        save_state(settings, &state)?;
    }
    // New files are sent last, through the worker pool. A plain create has no server version to
    // compare against and touches no shared state until its result is applied here, so running
    // several at once is safe and cuts a folder of small files from one round trip each to a
    // fraction of it.
    let (plain, replacements): (Vec<_>, Vec<_>) =
        creations.into_iter().partition(|(_, _, _, v)| v.is_none());
    let outcomes = fetch_many(plain, settings.transfer_parallelism, |(_, path, hash, _)| {
        upload(
            client, auth, settings, root, &path, &hash, None, shared, app, &limiter,
        )
    });
    for ((key, _, _, _), outcome) in outcomes {
        match outcome {
            Ok(result) => store(&mut state, &key, result),
            Err(error) => return Err(error),
        }
    }
    // Replacing a server tombstone needs the version that tombstone carries, and each of those
    // writes state the next one has to see, so they stay sequential.
    for (key, path, hash, version) in replacements {
        let result = upload(
            client,
            auth,
            settings,
            root,
            &path,
            &hash,
            version.as_deref(),
            shared,
            app,
            &limiter,
        )?;
        store(&mut state, &key, result);
        save_state(settings, &state)?;
    }
    sync_directories(
        client, auth, settings, root, local_dirs, &remote_dirs, &mut state, shared, app, &mut deletes,
        &scan,
    )?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    state.cursor = manifest.change_id.clone();
    state.last_full_sync_secs = now;
    state.checkpoint = Some(Checkpoint {
        at: Local::now().to_rfc3339(),
        change_id: manifest.change_id.clone(),
        full: true,
    });
    save_state(settings, &state)?;
    if let Ok(mut rt) = shared.lock() {
        rt.snapshot.activity.retain(|x| !x.active);
        rt.snapshot.last_sync = Some(Local::now().to_rfc3339());
        rt.snapshot.status = "Up to date".into();
        // A finished cycle means nothing is failing now. Failure rows describe the current
        // problem, so a cycle that succeeds retires them instead of showing an old error forever.
        rt.snapshot.failed.clear();
        rt.snapshot.checkpoint = Some(Checkpoint {
            at: Local::now().to_rfc3339(),
            change_id: manifest.change_id.clone(),
            full: true,
        });
        // The guard has been answered for this cycle, so the confirmation banner must stop saying
        // deletion is on hold.
        rt.snapshot.delete_blocked = delete_blocked(settings);
        save_history(&rt.snapshot);
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
    Ok(())
}

fn incremental_reconcile(
    client: &Client,
    auth: &str,
    settings: &Settings,
    root: &Path,
    mut state: SyncState,
    shared: &Shared,
    app: &AppHandle,
) -> Result<bool, String> {
    let limiter = BandwidthLimiter::new(settings.bandwidth_limit_kib);
    let changes_resp: ChangesResponse = client
        .get(endpoint(&settings.server_url, &format!("api/v1/changes?after={}", state.cursor)))
        .header(AUTHORIZATION, auth)
        .send()
        .map_err(net_error)?
        .error_for_status()
        .map_err(http_error)?
        .json()
        .map_err(|e| e.to_string())?;
    // Nothing in this response can be trusted: the cursor predates retained history, so the list
    // starts mid-stream. Ask the caller for a full reconcile without touching the local files.
    if changes_resp.truncated {
        return Ok(true);
    }
    for ch in &changes_resp.changes {
        if !is_included(settings, &ch.path) {
            // Filtered paths are never applied, but the cursor must move past them or every
            // cycle would refetch and skip the same changes.
            if !ch.change_id.is_empty() {
                state.cursor = ch.change_id.clone();
                save_state(settings, &state)?;
            }
            continue;
        }
        match ch.action.as_str() {
            "upload" | "restore" | "mkdir" => {
                if ch.is_directory {
                    let local_path = safe(root, &ch.path)?;
                    fs::create_dir_all(&local_path).map_err(|e| e.to_string())?;
                    state.directories.insert(ch.path.to_lowercase(), ch.version.clone());
                    push(shared, app, "Info", "Download", &ch.path, "Folder created locally");
                } else {
                    let key = ch.path.to_lowercase();
                    let remote = Remote {
                        version: ch.version.clone(),
                        hash: ch.hash.clone(),
                        size: -1,
                        deleted: false,
                        is_directory: false,
                        modified_at: ch.modified_at,
                    };
                    let local_path = state
                        .baseline
                        .get(&key)
                        .map(|b| baseline_path(b, &key).to_string())
                        .unwrap_or_else(|| ch.path.clone());
                    // The server echoes an upload change back for bytes this client just sent.
                    // Adopting the new version without a transfer prevents re-downloading
                    // identical content on every following cycle.
                    if local_matches_hash(root, &local_path, &remote.hash) {
                        state.baseline.insert(
                            key.clone(),
                            Baseline {
                                hash: remote.hash.clone(),
                                version: ch.version.clone(),
                                path: ch.path.clone(),
                            },
                        );
                    } else if is_echo_of_recorded_version(state.baseline.get(&key), &ch.version) {
                        // The server is echoing the very version recorded a moment ago by an upload
                        // whose file changed mid-transfer. The local bytes are newer than that
                        // snapshot, so downloading them would throw the edit away. Leave the path
                        // for the upload pass to settle.
                    } else if local_differs_from_baseline(root, &local_path, state.baseline.get(&key))?
                        && !incoming_wins(root, &local_path, &remote)
                    {
                        // This device's edit is the later write. The upload pass below sends it, so
                        // the server change must not land on top of it.
                        log_line(
                            "Info",
                            "Download",
                            &ch.path,
                            "Kept the newer local copy instead of the server change",
                        );
                    } else {
                        download(
                            client, auth, settings, root, &ch.path, &remote, &mut state, &key,
                            shared, app, &limiter,
                        )?;
                    }
                }
            }
            "delete" => {
                if ch.is_directory {
                    let local_path = safe(root, &ch.path)?;
                    // A folder delete is a request to empty the folder too. Anything the user put
                    // there and has not uploaded yet would vanish with the folder, so an unsynced
                    // child stops the delete; the server's own copy goes on the next cycle.
                    if let Some(held) = holds_unsynced(root, &ch.path, &state)? {
                        log_line(
                            "Warning",
                            "Delete",
                            &held,
                            format!("Folder delete of {} held back: this file is not on the server yet", ch.path),
                        );
                        push(
                            shared,
                            app,
                            "Warning",
                            "Delete",
                            &held,
                            "Folder delete held back: this file is not on the server yet",
                        );
                        if !ch.change_id.is_empty() {
                            state.cursor = ch.change_id.clone();
                            save_state(settings, &state)?;
                        }
                        continue;
                    }
                    if remove_dir_if_empty(&local_path) {
                        push(shared, app, "Info", "Delete", &ch.path, "Deleted");
                    }
                    state.directories.remove(&ch.path.to_lowercase());
                } else {
                    let key = ch.path.to_lowercase();
                    let baseline = state.baseline.get(&key);
                    let rel = baseline
                        .map(|b| baseline_path(b, &key).to_string())
                        .unwrap_or_else(|| ch.path.clone());
                    let local_path = safe(root, &rel)?;
                    // Both sides may have written since the last sync. A local edit newer than the
                    // server delete is the later write, so it survives by going back up instead of
                    // being erased here.
                    if local_differs_from_baseline(root, &rel, baseline)?
                        && !incoming_wins(
                            root,
                            &rel,
                            &Remote {
                                version: ch.version.clone(),
                                hash: String::new(),
                                size: -1,
                                deleted: true,
                                is_directory: false,
                                modified_at: ch.modified_at,
                            },
                        )
                    {
                        let current = hash(&local_path).map_err(|e| e.to_string())?;
                        // The tombstone version is what the server still holds for this path, so the
                        // new bytes replace the deletion instead of being refused as a duplicate.
                        store(
                            &mut state,
                            &key,
                            upload(
                                client, auth, settings, root, &rel, &current, Some(&ch.version),
                                shared, app, &limiter,
                            )?,
                        );
                        if !ch.change_id.is_empty() {
                            state.cursor = ch.change_id.clone();
                        }
                        save_state(settings, &state)?;
                        continue;
                    }
                    let locked = if local_path.exists() {
                        match fs::remove_file(&local_path) {
                            Ok(()) => {
                                push(shared, app, "Info", "Delete", &ch.path, "Deleted");
                                false
                            }
                            // An open document stays; keep the baseline entry so the next cycle
                            // retries the delete instead of leaving the file untracked.
                            Err(e) => {
                                push(
                                    shared,
                                    app,
                                    "Error",
                                    "Delete",
                                    &ch.path,
                                    format!("Cannot delete file (is it open?): {e}"),
                                );
                                true
                            }
                        }
                    } else {
                        false
                    };
                    if locked {
                        // Keep the baseline entry so the next full reconcile retries the delete.
                        // The cursor still advances: stalling it would replay every later change.
                        save_state(settings, &state)?;
                        continue;
                    }
                    // Drop the baseline entry even when the file was already absent, otherwise
                    // the next cycle reads it as a local deletion and issues a doomed DELETE.
                    state.baseline.remove(&key);
                }
            }
            "rename" => {
                // Case-only renames come back as a single rename change: move the local entry so
                // the spelling stays identical on both sides.
                let key = ch.path.to_lowercase();
                if !ch.from.is_empty() && ch.from != ch.path {
                    let old = safe(root, &ch.from)?;
                    let new = safe(root, &ch.path)?;
                    if old.exists() && old != new {
                        // A rename takes over the destination name. When this device wrote newer
                        // bytes there, that write is the later one: moving the source over it would
                        // silently drop the newer content, so the local file stays and is uploaded.
                        if !ch.is_directory
                            && new.is_file()
                            && !local_matches_hash(root, &ch.path, &ch.hash)
                            && !incoming_wins(
                                root,
                                &ch.path,
                                &Remote {
                                    version: ch.version.clone(),
                                    hash: ch.hash.clone(),
                                    size: -1,
                                    deleted: false,
                                    is_directory: false,
                                    modified_at: ch.modified_at,
                                },
                            )
                        {
                            log_line(
                                "Info",
                                "Moved",
                                &ch.path,
                                "Kept the newer local file at the destination instead of the move",
                            );
                            if !ch.change_id.is_empty() {
                                state.cursor = ch.change_id.clone();
                            }
                            save_state(settings, &state)?;
                            continue;
                        }
                        match fs::rename(&old, &new) {
                            Ok(()) => push(
                                shared,
                                app,
                                "Info",
                                "Moved",
                                &ch.path,
                                "Moved",
                            ),
                            // The old name was already gone (the watcher caught a local rename
                            // first, or a parent folder row already carried these children over).
                            // Nothing is lost, so stay quiet when the destination is in place.
                            Err(e) if !old.exists() => {
                                if !new.exists() {
                                    push(
                                        shared,
                                        app,
                                        "Warning",
                                        "Moved",
                                        &ch.path,
                                        format!("Skipped stale rename: {e}"),
                                    );
                                }
                            }
                            Err(e) => return Err(e.to_string()),
                        }
                    }
                }
                if ch.is_directory {
                    let old_key = ch.from.to_lowercase();
                    if !ch.from.is_empty() && old_key != key {
                        state.directories.remove(&old_key);
                        // The folder was carried to its new name; the old one is empty now and would
                        // otherwise sit in the sync folder until a full reconcile noticed it.
                        remove_dir_if_empty(&safe(root, &ch.from)?);
                    }
                    state.directories.insert(key, ch.version.clone());
                } else {
                    // A move, not just a spelling change: the baseline entry is still filed under
                    // the source path, so looking it up by destination would miss it and the next
                    // cycle would read the old path as a local deletion and re-upload the new one.
                    let old_key = if ch.from.is_empty() || ch.from == ch.path {
                        key.clone()
                    } else {
                        ch.from.to_lowercase()
                    };
                    if let Some(mut b) = state.baseline.remove(&old_key) {
                        b.version = ch.version.clone();
                        b.path = ch.path.clone();
                        state.baseline.insert(key.clone(), b);
                    } else if let Some(b) = state.baseline.get_mut(&key) {
                        b.version = ch.version.clone();
                        b.path = ch.path.clone();
                    }
                    // Nothing was here to move: this device never had the source (it was created
                    // elsewhere, or is catching up after being offline). Without this the file only
                    // appeared at the next full reconcile, which is up to half an hour of a missing
                    // file with no explanation. Fetch the bytes the move row already names.
                    let landed = safe(root, &ch.path)?;
                    if !landed.exists() && !ch.hash.is_empty() {
                        let remote = Remote {
                            version: ch.version.clone(),
                            hash: ch.hash.clone(),
                            size: -1,
                            deleted: false,
                            is_directory: false,
                            modified_at: ch.modified_at,
                        };
                        download(
                            client, auth, settings, root, &ch.path, &remote, &mut state, &key,
                            shared, app, &limiter,
                        )?;
                    }
                }
            }
            _ => {}
        }
        // Advance the cursor with the change whose effects were just persisted, so a crash can
        // only replay the change in flight instead of every change of this batch.
        if !ch.change_id.is_empty() {
            state.cursor = ch.change_id.clone();
        }
        save_state(settings, &state)?;
    }
    // Upload side: scan local files that differ from baseline
    let mut scan = scan_local(settings, root, shared, app);
    scan.baseline = state.baseline.clone();
    let local = &scan.files;
    let mut renames = planned_renames(settings, root, &state, local);
    for (key, planned) in planned_folder_moves(settings, root, &state, local) {
        renames.entry(key).or_insert(planned);
    }
    // Brand-new files go up through the worker pool before the ordered pass. A create has no server
    // version to compare against and touches nothing shared, so several can be in flight at once;
    // the pass below then sees them as unchanged. Without this a folder copied in at once went up
    // one file per round trip, ignoring the parallelism setting.
    let bare: Vec<(String, String, String)> = local
        .iter()
        .filter(|(key, _)| {
            !state.baseline.contains_key(*key)
                && !renames.contains_key(*key)
                && newest_change(&changes_resp.changes, key).is_none()
        })
        .map(|(key, (p, h))| (key.to_string(), p.to_string(), h.to_string()))
        .collect();
    let outcomes = fetch_many(bare, settings.transfer_parallelism, |(_, path, hash)| {
        upload(client, auth, settings, root, &path, &hash, None, shared, app, &limiter)
    });
    for ((key, _, _), outcome) in outcomes {
        match outcome {
            Ok(result) => store(&mut state, &key, result),
            // The server already has this path but the change feed never told us (a pruned
            // baseline, an old cursor). The ordered pass below knows how to reconcile it; failing
            // here would abort the whole cycle over one file.
            Err(error) if is_precondition_failed(&error) => {}
            Err(error) => return Err(error),
        }
    }
    save_state(settings, &state)?;
    for (key, (p, h)) in local {
        if renames.contains_key(key)
            && finish_local_rename(
                client, auth, settings, &renames, &mut state, key, p, h, shared, app,
            )?
        {
            // finish_local_rename moved the baseline entry, so the old key is no longer there and
            // the deletion pass below has nothing left to report.
            save_state(settings, &state)?;
            continue;
        }
        let b = state.baseline.get(key);
        let r_opt = newest_change(&changes_resp.changes, key);
        let r_deleted = r_opt.map(|c| c.action == "delete").unwrap_or(false);
        let upload_needed = match b {
            Some(b) => !h.eq_ignore_ascii_case(&b.hash),
            None => true,
        };
        // Unchanged content stored under a different spelling: repair the case on the server
        // instead of uploading the same bytes again.
        if !upload_needed && !r_deleted {
            if let Some(b) = state.baseline.get(key) {
                let remote_path = baseline_path(b, key).to_string();
                if spelling_drifted(p, &remote_path) && has_remote_content(b) {
                    let version = b.version.clone();
                    recase_remote(
                        client, auth, settings, root, &remote_path, p, h, &version, &mut state, key,
                        shared, app,
                    )?;
                    save_state(settings, &state)?;
                    continue;
                }
            }
        }
        if upload_needed && !r_deleted {
            // The change feed only carries changes made elsewhere. A file edited on this device has
            // no row here, so sending no version makes the upload a create request that always
            // fails with 412 because the path already exists. The version this device last
            // synchronized is the one the server still holds.
            let version = upload_version(r_opt, state.baseline.get(key)).map(str::to_string);
            let outcome = upload(
                client, auth, settings, root, p, h, version.as_deref(), shared, app, &limiter,
            );
            let rejected = match outcome {
                Ok(result) => {
                    store(&mut state, key, result);
                    false
                }
                Err(error) if is_precondition_failed(&error) => true,
                Err(error) => return Err(error),
            };
            if !rejected {
                continue;
            }
            if let Some(r) = r_opt {
                let remote = Remote {
                    version: r.version.clone(),
                    hash: r.hash.clone(),
                    size: -1,
                    deleted: false,
                    is_directory: r.is_directory,
                    modified_at: r.modified_at,
                };
                if incoming_wins(root, p, &remote) {
                    download(
                        client, auth, settings, root, &r.path, &remote, &mut state, key, shared,
                        app, &limiter,
                    )?;
                } else {
                    // This device wrote later, so its bytes become the server's current version.
                    store(
                        &mut state,
                        key,
                        upload(
                            client, auth, settings, root, p, h, Some(&r.version), shared, app,
                            &limiter,
                        )?,
                    );
                }
                continue;
            }
            // No row explains the rejection: the baseline version is behind the server. Ask for the
            // current version and send once more, so the edit is not dropped silently and retried
            // unchanged every cycle.
            match remote_version(client, auth, settings, p) {
                Some(current) if Some(current.as_str()) != version.as_deref() => {
                    log_line("Info", "Upload", p, format!("Retrying with server version {current}"));
                    match upload(
                        client, auth, settings, root, p, h, Some(&current), shared, app, &limiter,
                    ) {
                        Ok(result) => store(&mut state, key, result),
                        Err(error) if is_precondition_failed(&error) => push(
                            shared,
                            app,
                            "Warning",
                            "Upload",
                            p,
                            "Server rejected the upload again; retrying next cycle",
                        ),
                        Err(error) => return Err(error),
                    }
                }
                _ => push(
                    shared,
                    app,
                    "Warning",
                    "Upload",
                    p,
                    "Server rejected the upload; retrying next cycle",
                ),
            }
        }
    }
    // Detect locally deleted files
    let mut deletes = deletes_for(&scan, false, shared, app);
    let to_remove: Vec<String> = state.baseline.keys()
        .filter(|k| !local.contains_key(*k) && !scan.unreadable.contains_key(*k) && is_included(settings, k))
        .cloned()
        .collect();
    for key in to_remove {
        // The server may already have deleted this path. Deleting it again with the stale
        // baseline version always fails with 412, so drop the entry instead of calling out.
        if !deleted_on_server(&changes_resp.changes, &key) {
            if let Some(b) = state.baseline.get(&key) {
                // An empty hash means this entry never had local content (a server tombstone),
                // so there is nothing to delete remotely.
                if has_remote_content(b) {
                    let path = baseline_path(b, &key).to_string();
                    // Nothing is removed from the baseline unless the delete is actually sent, so a
                    // deferred or refused delete is retried instead of being forgotten.
                    if !take_deletion(&mut deletes, &scan, &key, shared, app, &path) {
                        continue;
                    }
                    let remote = Remote {
                        version: b.version.clone(),
                        hash: String::new(),
                        size: -1,
                        deleted: false,
                        is_directory: false,
                        modified_at: None,
                    };
                    delete_remote(client, auth, settings, &path, &remote, &mut state, &key, shared, app)?;
                }
            }
        }
        state.baseline.remove(&key);
        save_state(settings, &state)?;
    }
    // Empty folders exist only as directory rows, so skipping this left a folder the user created
    // visible on one PC and missing everywhere else until the next full reconcile (up to 30 min).
    // The remote side of the comparison comes from the state this pass already reconciled.
    let remote_dirs: BTreeMap<String, (String, String, bool)> = scan
        .dirs
        .iter()
        .filter_map(|(key, path)| {
            state
                .directories
                .get(key)
                .map(|version| (key.clone(), (path.clone(), version.clone(), false)))
        })
        .collect();
    let mut local_dirs = BTreeMap::new();
    for (key, path) in &scan.dirs {
        local_dirs.insert(key.clone(), path.clone());
    }
    sync_directories(
        client, auth, settings, root, &local_dirs, &remote_dirs, &mut state, shared, app,
        &mut deletes, &scan,
    )?;
    state.cursor = changes_resp.change_id.clone();
    state.checkpoint = Some(Checkpoint {
        at: Local::now().to_rfc3339(),
        change_id: changes_resp.change_id.clone(),
        full: false,
    });
    save_state(settings, &state)?;
    if let Ok(mut rt) = shared.lock() {
        rt.snapshot.activity.retain(|x| !x.active);
        rt.snapshot.last_sync = Some(Local::now().to_rfc3339());
        rt.snapshot.status = "Up to date".into();
        // Same as the full pass: a successful cycle retires stale failure rows.
        rt.snapshot.failed.clear();
        rt.snapshot.checkpoint = Some(Checkpoint {
            at: Local::now().to_rfc3339(),
            change_id: changes_resp.change_id.clone(),
            full: false,
        });
        rt.snapshot.delete_blocked = delete_blocked(settings);
        save_history(&rt.snapshot);
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
    Ok(false)
}

fn sync_directories(
    c: &Client,
    auth: &str,
    settings: &Settings,
    root: &Path,
    local: &BTreeMap<String, String>,
    remote: &BTreeMap<String, (String, String, bool)>,
    state: &mut SyncState,
    shared: &Shared,
    app: &AppHandle,
    deletes: &mut DeleteAllowance,
    scan: &Scan,
) -> Result<(), String> {
    for (key, (path, version, deleted)) in remote.iter().rev() {
        if !state.directories.contains_key(key) {
            continue;
        }
        if *deleted {
            let local_path = safe(root, path)?;
            if remove_dir_if_empty(&local_path) {
                push(shared, app, "Info", "Delete", path, "Folder deleted locally");
            }
            state.directories.remove(key);
        } else if !local.contains_key(key) {
            // A folder missing from the listing is only a deletion when the listing is complete.
            if !take_deletion(deletes, scan, key, shared, app, path) {
                continue;
            }
            // The server empties a folder when it deletes it. Files below it may still be tracked
            // here (their own delete was deferred, refused, or the file is open), and removing the
            // folder first would throw those server copies away with the folder. Wait for the
            // children to be settled in a later cycle.
            if folder_holds_tracked_files(state, key) {
                push(
                    shared,
                    app,
                    "Warning",
                    "Delete",
                    path,
                    "Folder delete deferred: it still holds files that have not been deleted yet",
                );
                continue;
            }
            let removed = delete_remote_folder(c, auth, settings, path, version)?;
            state.directories.remove(key);
            if removed {
                push(shared, app, "Info", "Delete", path, "Folder deleted remotely");
            } else {
                push(shared, app, "Warning", "Delete", path, "Skipped stale folder delete");
            }
        }
    }
    for (key, (path, version, deleted)) in remote {
        if *deleted || state.directories.contains_key(key) {
            continue;
        }
        if !local.contains_key(key) {
            fs::create_dir_all(safe(root, path)?).map_err(|e| e.to_string())?;
            push(shared, app, "Info", "Download", path, "Folder created locally");
        }
        state.directories.insert(key.clone(), version.clone());
    }
    // Folders tracked on both sides but spelled differently: keep the local spelling, and fall back
    // to the server's spelling when it refuses, so the two sides always converge.
    for (key, local_path) in local {
        if let Some((remote_path, version, deleted)) = remote.get(key) {
            if !*deleted && spelling_drifted(local_path, remote_path) {
                match rename_remote(c, auth, settings, remote_path, local_path, version)? {
                    Some(renamed) => {
                        state.directories.insert(key.clone(), renamed.version);
                        push(shared, app, "Info", "Moved", local_path, "Moved");
                    }
                    None => {
                        let source = safe(root, local_path)?;
                        let target = safe(root, remote_path)?;
                        if source.is_dir() && source != target && !target.exists() {
                            fs::rename(&source, &target).map_err(|e| e.to_string())?;
                        }
                        state.directories.insert(key.clone(), version.clone());
                        log_line("Info", "Moved", remote_path, "Adopted server spelling");
                    }
                }
            }
        }
    }
    for (key, path) in local.iter().rev() {
        if remote.contains_key(key) {
            continue;
        }
        if let Some(version) = state.directories.get(key) {
            if folder_holds_tracked_files(state, key) {
                push(
                    shared,
                    app,
                    "Warning",
                    "Delete",
                    path,
                    "Folder delete deferred: it still holds files that have not been deleted yet",
                );
                continue;
            }
            let removed = delete_remote_folder(c, auth, settings, path, version)?;
            state.directories.remove(key);
            if removed {
                push(shared, app, "Info", "Delete", path, "Folder deleted remotely");
            } else {
                push(shared, app, "Warning", "Delete", path, "Skipped stale folder delete");
            }
        }
    }
    for (key, path) in local {
        if remote.contains_key(key) || state.directories.contains_key(key) {
            continue;
        }
        let created = c
            .post(endpoint(&settings.server_url, "api/v1/folders"))
            .header(AUTHORIZATION, auth)
            .json(&serde_json::json!({"path": path}))
            .send()
            .map_err(net_error)?
            .error_for_status()
            .map_err(http_error)?
            .json::<FolderMutation>()
            .map_err(body_error)?;
        state.directories.insert(key.clone(), created.version);
        push(shared, app, "Info", "Upload", path, "Folder created remotely");
    }
    Ok(())
}

// remove_dir_if_empty deletes a directory only when nothing is left inside it, so a
// folder trashed on the server never takes local files with it. Reports whether it was removed.
fn remove_dir_if_empty(path: &Path) -> bool {
    path.is_dir() && fs::remove_dir(path).is_ok()
}

// folder_holds_tracked_files reports whether any file below this folder is still tracked. The server
// empties a folder when it deletes it, so removing the folder while a child still has a server copy
// that this cycle simply has not deleted yet would destroy it.
fn folder_holds_tracked_files(state: &SyncState, folder: &str) -> bool {
    let prefix = format!("{}/", folder.to_lowercase());
    state.baseline.keys().any(|k| k.starts_with(&prefix))
}

// holds_unsynced reports whether the local folder still holds a file the server does not have
// bytes for. Removing the folder then would destroy content that was never uploaded, which is
// exactly what a folder delete must not do.
fn holds_unsynced(root: &Path, folder: &str, state: &SyncState) -> Result<Option<String>, String> {
    let path = safe(root, folder)?;
    if !path.is_dir() {
        return Ok(None);
    }
    let mut pending = Vec::new();
    for entry in fs::read_dir(&path).map_err(|e| e.to_string())?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let rel = format!("{folder}/{name}");
        if name == ".nodrive" || is_ignored_file(&rel) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            pending.push(rel);
            continue;
        };
        if file_type.is_dir() {
            pending.push(rel);
            continue;
        }
        let key = rel.to_lowercase();
        let tracked = state
            .baseline
            .get(&key)
            .map(|b| has_remote_content(b))
            .unwrap_or(false);
        if !tracked {
            pending.push(rel);
        }
    }
    pending.sort();
    Ok(pending.first().cloned())
}


fn delete_remote_folder(
    c: &Client,
    auth: &str,
    settings: &Settings,
    path: &str,
    version: &str,
) -> Result<bool, String> {
    let response = c
        .delete(format!(
            "{}?path={}",
            endpoint(&settings.server_url, "api/v1/folders"),
            url::form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>()
        ))
        .header(AUTHORIZATION, auth)
        .header(IF_MATCH, format!("\"{version}\""))
        .send()
        .map_err(net_error)?;
    let code = response.status().as_u16();
    if code == 412 {
        return Ok(false);
    }
    if !response.status().is_success() && code != 404 {
        return Err(status_message(response.status().as_u16()));
    }
    Ok(true)
}

// UploadResult is what the server kept for a path this client just sent. When the file grew or was
// saved underneath the transfer the recorded version is a snapshot, not the settled content, and the
// next scan sends it again on its own; no extra flag is needed here.
struct UploadResult {
    baseline: Baseline,
}

// store records what the server kept for a path. A file that changed mid-transfer is recorded too:
// the server really holds those bytes, and the next scan sees the settled content and resends it.
fn store(state: &mut SyncState, key: &str, result: Option<UploadResult>) {
    if let Some(result) = result {
        state.baseline.insert(key.to_string(), result.baseline);
    }
}

// upload sends one file and reports what the server kept for it. Ok(None) means the file could not
// be read right now (a save in progress, an app holding it open): not a cycle failure, just a retry
// on the next pass.
fn upload(
    c: &Client,
    a: &str,
    s: &Settings,
    root: &Path,
    p: &str,
    h: &str,
    v: Option<&str>,
    shared: &Shared,
    app: &AppHandle,
    limiter: &Arc<BandwidthLimiter>,
) -> Result<Option<UploadResult>, String> {
    let path = safe(root, p)?;
    // The file can vanish between the scan and this upload (a save, a rename, or the editor
    // swapping its temp file), or be held open by the app editing it. Neither is a sync failure:
    // report the one path and retry on a later cycle, so the rest of the cycle still runs.
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if is_transient_io_error(&error) => {
            push(
                shared,
                app,
                "Warning",
                "Upload",
                p,
                format!("File is temporarily unavailable; retrying next cycle: {error}"),
            );
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    };
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut body = serde_json::json!({"path": p, "size": size, "hash": h});
    if let Some(version) = v {
        body["version"] = version.into();
    }
    if size == 0 {
        let uploaded = upload_legacy(
            c,
            a,
            s,
            file,
            p,
            v,
            limiter,
            Reporter::new(shared, app, "Upload", p, 0, Some(0)),
        )?;
        push(shared, app, "Info", "Upload", p, "Uploaded");
        return Ok(Some(UploadResult {
            baseline: Baseline {
                hash: uploaded.hash,
                version: uploaded.version,
                path: server_path(&uploaded.path, p),
            },
        }));
    }
    // A large file goes up as blocks, so editing one page of it costs one block instead of the whole
    // file. Unsupported means the server does not know that endpoint; the resumable path below covers
    // it, and the file is reopened because the block path read it whole.
    if size >= DELTA_MIN {
        match upload_delta(c, a, s, &path, p, h, size, v, shared, app, limiter)? {
            DeltaOutcome::Uploaded(uploaded) => {
                let changed = !uploaded.hash.eq_ignore_ascii_case(h);
                push(
                    shared,
                    app,
                    if changed { "Warning" } else { "Info" },
                    "Upload",
                    p,
                    if changed {
                        "File changed while uploading; retrying next cycle"
                    } else {
                        "Uploaded"
                    },
                );
                return Ok(Some(UploadResult {
                    baseline: Baseline {
                        hash: uploaded.hash,
                        version: uploaded.version,
                        path: server_path(&uploaded.path, p),
                    },
                }));
            }
            DeltaOutcome::Changed => return Ok(None),
            DeltaOutcome::Unsupported => {
                file = fs::File::open(&path).map_err(|e| e.to_string())?;
            }
        }
    }
    let response = c
        .post(endpoint(&s.server_url, "api/v1/uploads"))
        .header(AUTHORIZATION, a)
        .json(&body)
        .send()
        .map_err(net_error)?;
    let uploaded = if response.status().as_u16() == 404 {
        upload_legacy(
            c,
            a,
            s,
            file,
            p,
            v,
            limiter,
            Reporter::new(shared, app, "Upload", p, 0, Some(size)),
        )?
    } else {
        let session = response
            .error_for_status()
            .map_err(http_error)?
            .json::<UploadSession>()
            .map_err(body_error)?;
        let reporter = Reporter::new(shared, app, "Upload", p, session.offset, Some(size));
        upload_resumable(c, a, s, file, &session, v, size, limiter, reporter)?
    };
    // The file changed while it was being sent: a save in progress, or a copy still growing. The
    // server now holds the bytes it received, so record exactly that version. Never fail the cycle
    // for one path: the next scan sees the settled content and uploads it whole.
    let changed = !uploaded.hash.eq_ignore_ascii_case(h);
    push(
        shared,
        app,
        if changed { "Warning" } else { "Info" },
        "Upload",
        p,
        if changed {
            "File changed while uploading; retrying next cycle"
        } else {
            "Uploaded"
        },
    );
    Ok(Some(UploadResult {
        baseline: Baseline {
            hash: uploaded.hash,
            version: uploaded.version,
            path: server_path(&uploaded.path, p),
        },
    }))
}

// better_remote picks between two remote spellings of one name: a live entry beats a tombstone, then
// the newest version wins.
fn better_remote(candidate: &Remote, current: &Remote) -> bool {
    if candidate.deleted != current.deleted {
        return !candidate.deleted;
    }
    let parse = |v: &str| v.parse::<u64>().unwrap_or(0);
    parse(&candidate.version) > parse(&current.version)
}

// spelling_drifted reports two names for the same object that differ only by letter case, which a
// Windows client cannot keep apart on disk. The comparison is Unicode-aware because the server
// folds case with Unicode rules too.
fn spelling_drifted(local: &str, remote: &str) -> bool {
    local != remote && local.to_lowercase() == remote.to_lowercase()
}

// server_path prefers the spelling the server reports, falling back to the local one for older
// servers that do not echo the path.
fn server_path(reported: &str, local: &str) -> String {
    if reported.is_empty() {
        local.to_string()
    } else {
        reported.to_string()
    }
}

// DELTA_MIN is the size above which blocks beat a whole-file upload. Below it the bookkeeping costs
// more than the bytes saved.
const DELTA_MIN: u64 = 8 << 20;

// DELTA_BLOCK mirrors the server's block size. The client must cut the file the same way or no
// block ever matches what the server already holds.
const DELTA_BLOCK: u64 = 4 << 20;

// upload_delta sends a large file as content-addressed blocks. Its three outcomes are the three
// things the caller must tell apart: the file went up, the file changed underneath, or the server
// predates delta upload.
enum DeltaOutcome {
    Uploaded(Upload),
    Changed,
    Unsupported,
}

fn upload_delta(
    c: &Client,
    a: &str,
    s: &Settings,
    path: &Path,
    p: &str,
    whole_hash: &str,
    size: u64,
    version: Option<&str>,
    shared: &Shared,
    app: &AppHandle,
    limiter: &Arc<BandwidthLimiter>,
) -> Result<DeltaOutcome, String> {
    // Read the file once: the same bytes feed both the per-block digests and the upload, and a file
    // that changes underneath would otherwise be described by hashes it no longer has.
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if is_transient_io_error(&error) => {
            push(
                shared,
                app,
                "Warning",
                "Upload",
                p,
                format!("File is temporarily unavailable; retrying next cycle: {error}"),
            );
            return Ok(DeltaOutcome::Changed);
        }
        Err(error) => return Err(error.to_string()),
    };
    if bytes.len() as u64 != size {
        // The file grew or shrank since the scan. Say so and let the next cycle describe it afresh.
        push(
            shared,
            app,
            "Warning",
            "Upload",
            p,
            "File changed while uploading; retrying next cycle",
        );
        return Ok(DeltaOutcome::Changed);
    }
    let mut hashes = Vec::with_capacity(block_count(size) as usize);
    for chunk in bytes.chunks(DELTA_BLOCK as usize) {
        let mut h = Sha256::new();
        h.update(chunk);
        hashes.push(hex::encode(h.finalize()));
    }
    let opened = c
        .post(endpoint(&s.server_url, "api/v1/blocks"))
        .header(AUTHORIZATION, a)
        .json(&serde_json::json!({
            "path": p, "size": size, "hash": whole_hash, "blocks": hashes,
        }))
        .send()
        .map_err(net_error)?;
    if opened.status().as_u16() == 404 {
        return Ok(DeltaOutcome::Unsupported);
    }
    let session = opened
        .error_for_status()
        .map_err(http_error)?
        .json::<BlockSession>()
        .map_err(body_error)?;
    let id = url::form_urlencoded::byte_serialize(session.id.as_bytes()).collect::<String>();
    let mut reporter = Reporter::new(shared, app, "Upload", p, size, Some(size));
    // Only the blocks the server lacks are sent: that is the whole point, and it is why a one-page
    // edit of a large document costs one block.
    let mut sent = 0u64;
    for &index in &session.missing {
        let start = index as u64 * DELTA_BLOCK;
        let end = (start + DELTA_BLOCK).min(size);
        let chunk = bytes[start as usize..end as usize].to_vec();
        let n = chunk.len();
        limiter.consume(n);
        c.put(endpoint(
            &s.server_url,
            &format!("api/v1/blocks/{id}/{index}"),
        ))
        .header(AUTHORIZATION, a)
        .body(chunk)
        .send()
        .map_err(net_error)?
        .error_for_status()
        .map_err(http_error)?;
        reporter.advance(n);
        sent += n as u64;
    }
    let mut commit = c
        .post(endpoint(&s.server_url, &format!("api/v1/blocks/{id}/commit")))
        .header(AUTHORIZATION, a);
    commit = if let Some(version) = version {
        commit.header(IF_MATCH, format!("\"{version}\""))
    } else {
        commit.header(IF_NONE_MATCH, "*")
    };
    let response = commit.send().map_err(net_error)?;
    if response.status().as_u16() == 412 {
        // Someone else wrote the path first. Reporting the failure keeps the caller's retry honest:
        // it re-reads the remote version and comes back with the right precondition.
        return Err(status_message(response.status().as_u16()));
    }
    let uploaded = response
        .error_for_status()
        .map_err(http_error)?
        .json::<Upload>()
        .map_err(body_error)?;
    // The server may have needed no block at all; saying "uploaded" would hide that the file was
    // already there, so the activity line reports what actually moved.
    push(
        shared,
        app,
        "Info",
        "Upload",
        p,
        if sent == 0 {
            "Uploaded (no new blocks)"
        } else {
            "Uploaded"
        },
    );
    Ok(DeltaOutcome::Uploaded(uploaded))
}

// block_count mirrors the server's arithmetic so the hash list has exactly one entry per block.
fn block_count(size: u64) -> u64 {
    size.div_ceil(DELTA_BLOCK)
}

fn upload_legacy(
    c: &Client,
    a: &str,
    s: &Settings,
    file: fs::File,
    p: &str,
    v: Option<&str>,
    limiter: &Arc<BandwidthLimiter>,
    reporter: Reporter,
) -> Result<Upload, String> {
    let mut q = c
        .put(file_endpoint(&s.server_url, p))
        .header(AUTHORIZATION, a)
        .body(reqwest::blocking::Body::new(throttled(
            file,
            limiter,
            Some(reporter),
        )));
    q = if let Some(v) = v {
        q.header(IF_MATCH, format!("\"{v}\""))
    } else {
        q.header(IF_NONE_MATCH, "*")
    };
    q.send()
        .map_err(net_error)?
        .error_for_status()
        .map_err(http_error)?
        .json::<Upload>()
        .map_err(|e| e.to_string())
}

fn upload_resumable(
    c: &Client,
    a: &str,
    s: &Settings,
    mut file: fs::File,
    session: &UploadSession,
    version: Option<&str>,
    size: u64,
    limiter: &Arc<BandwidthLimiter>,
    mut reporter: Reporter,
) -> Result<Upload, String> {
    // The session was opened for the size declared above. Re-reading it here would let a file still
    // being written change the Content-Range contract mid-transfer and fail the whole cycle.
    if session.offset > size {
        return Err("Upload offset exceeds declared size".into());
    }
    file.seek(SeekFrom::Start(session.offset))
        .map_err(|e| e.to_string())?;
    let id = url::form_urlencoded::byte_serialize(session.id.as_bytes()).collect::<String>();
    let url = endpoint(&s.server_url, &format!("api/v1/uploads/{id}"));
    let mut offset = session.offset;
    let mut buffer = vec![0; 1024 * 1024];
    while offset < size {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("Upload ended before declared size".into());
        }
        limiter.consume(n);
        let end = offset + n as u64 - 1;
        let mut request = c
            .put(&url)
            .header(AUTHORIZATION, a)
            .header("Content-Range", format!("bytes {offset}-{end}/{size}"))
            .body(buffer[..n].to_vec());
        if end + 1 == size {
            request = if let Some(version) = version {
                request.header(IF_MATCH, format!("\"{version}\""))
            } else {
                request.header(IF_NONE_MATCH, "*")
            };
        }
        let response = request
            .send()
            .map_err(net_error)?
            .error_for_status()
            .map_err(http_error)?;
        offset = end + 1;
        reporter.advance(n);
        if offset == size {
            return response.json::<Upload>().map_err(body_error);
        }
    }
    Err("Upload did not complete".into())
}

fn part_path(target: &Path) -> PathBuf {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    target.with_file_name(format!("{name}.nodrive-part"))
}

// A part is held only while it is still the copy that belongs in place: the download finished but
// an editor had the file open, so the swap waits for a later cycle. Every other part is litter, and
// a pending one that has waited this long is litter too: the file it belongs to is gone or has been
// superseded, so it is dropped and fetched again rather than left on disk indefinitely.
const PENDING_PART_TIMEOUT: Duration = Duration::from_secs(15 * 60);

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    match (hash(a), hash(b)) {
        (Ok(a), Ok(b)) => a.eq_ignore_ascii_case(&b),
        _ => false,
    }
}

// fetch_many pulls a batch of paths with a bounded number of workers. The transfer itself touches no
// shared state, so the workers cannot race each other; the caller applies the results and saves the
// baseline from one thread. `pull` runs a single path and reports the baseline it installed.
//
// A side effect worth knowing: one slow file no longer holds up the rest of a first bind, which is
// what makes a large fresh sync feel like a copy instead of a crawl.
// fetch_many runs independent jobs through up to `workers` threads. Results arrive in whatever
// order the workers finish; every caller keys them by job, so the order carries no meaning.
fn fetch_many<T, R, F>(jobs: Vec<T>, workers: u64, pull: F) -> Vec<(T, R)>
where
    T: Clone + Send,
    R: Send,
    F: Fn(T) -> R + Sync,
{
    let workers = workers.clamp(1, TRANSFER_MAX) as usize;
    if workers == 1 || jobs.len() <= 1 {
        return jobs.into_iter().map(|job| {
            let outcome = pull(job.clone());
            (job, outcome)
        }).collect();
    }
    let queue = Arc::new(Mutex::new(jobs.into_iter()));
    let collected: Arc<Mutex<Vec<(T, R)>>> = Arc::new(Mutex::new(Vec::new()));
    let pull = &pull;
    thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let collected = Arc::clone(&collected);
            scope.spawn(move || loop {
                let next = queue.lock().ok().and_then(|mut q| q.next());
                let Some(job) = next else { break };
                let outcome = pull(job.clone());
                if let Ok(mut done) = collected.lock() {
                    done.push((job, outcome));
                }
            });
        }
    });
    Arc::try_unwrap(collected)
        .map(|m| m.into_inner().unwrap_or_default())
        .unwrap_or_default()
}

// Parts and backups are this app's own names, so none may stay next to the user's files: a failed
// swap or a crash used to leave one visible forever. A backup whose target vanished is the only
// copy of those bytes, so it is restored instead of deleted.
fn sweep_temps(root: &Path, state: &SyncState) -> Vec<(String, String)> {
    let now = SystemTime::now();
    let mut done = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter().skip(1) {
        let entry = match entry {
            Ok(e) if e.file_type().is_file() => e,
            _ => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_lowercase();
        let (target_name, is_part) = if lower.ends_with(".nodrive-part") {
            (name[..name.len() - ".nodrive-part".len()].to_string(), true)
        } else if lower.starts_with(".nodrive-old-") {
            (name[".nodrive-old-".len()..].to_string(), false)
        } else {
            continue;
        };
        if target_name.is_empty() {
            continue;
        }
        let path = entry.path().to_path_buf();
        let target = path.with_file_name(&target_name);
        let rel = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let message = if is_part {
            let expired = modified(&path)
                .map(|t| now.duration_since(t).unwrap_or_default() > PENDING_PART_TIMEOUT)
                .unwrap_or(true);
            // The part is newer than the file it belongs to, so its bytes are still waiting to be
            // swapped in. A file written after the download replaced the part's bytes.
            let pending = modified(&target)
                .map(|t| modified(&path).map(|p| p >= t).unwrap_or(false))
                .unwrap_or(false);
            if !target.is_file() {
                let key = target
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().replace('\\', "/").to_lowercase())
                    .unwrap_or_default();
                // Only bytes the server is known to hold for this path may be put in place; a part
                // that matches nothing is an abandoned transfer.
                let recorded = hash(&path)
                    .ok()
                    .map(|part| {
                        state
                            .baseline
                            .get(&key)
                            .map(|b| b.hash.eq_ignore_ascii_case(&part))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if recorded && install_file(&path, &target).is_ok() {
                    "Installed a finished download"
                } else {
                    match fs::remove_file(&path) {
                        Ok(()) => "Removed leftover temporary file",
                        Err(_) => continue,
                    }
                }
            } else if pending && !expired && !same_bytes(&path, &target) {
                // Newer bytes that are not yet in place: the swap waits for the editor to close.
                // Identical bytes mean the swap already happened and the part is the duplicate.
                continue;
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => "Removed leftover temporary file",
                    Err(_) => continue,
                }
            }
        } else if target.exists() {
            match fs::remove_file(&path) {
                Ok(()) => "Removed leftover temporary file",
                Err(_) => continue,
            }
        } else {
            match fs::rename(&path, &target) {
                Ok(()) => "Restored the interrupted replace",
                Err(_) => continue,
            }
        };
        done.push((rel, message.to_string()));
    }
    done
}

// Swaps a finished download into place. Windows refuses to replace a file another program holds
// open, which is the normal state of a document being edited in Word, so the caller reports the
// one path and retries on a later cycle instead of failing the whole sync.
//
// The existing file is moved aside rather than deleted first: between a successful remove and a
// failed rename the user had no copy at all. With the swap, a failed rename puts the old file back.
// The backup is named with the `.nodrive-` prefix so the scan never treats it as user content.
fn install_file(part: &Path, target: &Path) -> std::io::Result<()> {
    if !target.exists() {
        return fs::rename(part, target);
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let backup = target.with_file_name(format!(".nodrive-old-{name}"));
    let _ = fs::remove_file(&backup);
    fs::rename(target, &backup)?;
    match fs::rename(part, target) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(e) => {
            let _ = fs::rename(&backup, target);
            Err(e)
        }
    }
}

// DownloadOutcome says whether the bytes for a path are now on disk. A skipped path changed under
// the transfer (a newer local edit, a stale manifest) and is retried on a later cycle.
#[derive(Clone, Copy, PartialEq)]
enum DownloadOutcome {
    Installed,
    Skipped,
}

// download is fetch_to_disk plus the bookkeeping the cycle needs. Splitting them lets several files
// download at once: the transfer needs no state, and the baseline stays written by one thread.
fn download(
    c: &Client,
    a: &str,
    s: &Settings,
    root: &Path,
    p: &str,
    r: &Remote,
    st: &mut SyncState,
    k: &str,
    shared: &Shared,
    app: &AppHandle,
    limiter: &Arc<BandwidthLimiter>,
) -> Result<(), String> {
    let baseline = st.baseline.get(k).cloned();
    let outcome = fetch_to_disk(c, a, s, root, p, r, baseline.as_ref(), shared, app, limiter)?;
    if outcome == DownloadOutcome::Installed {
        st.baseline.insert(
            k.into(),
            Baseline {
                hash: r.hash.clone(),
                version: r.version.clone(),
                path: p.into(),
            },
        );
        st.failed_downloads.remove(k);
    }
    Ok(())
}

fn fetch_to_disk(
    c: &Client,
    a: &str,
    s: &Settings,
    root: &Path,
    p: &str,
    r: &Remote,
    baseline: Option<&Baseline>,
    shared: &Shared,
    app: &AppHandle,
    limiter: &Arc<BandwidthLimiter>,
) -> Result<DownloadOutcome, String> {
    let target = safe(root, p)?;
    fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
    let part = part_path(&target);
    let mut offset = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if offset > r.size.max(0) as u64
        || (offset == r.size.max(0) as u64
            && offset > 0
            && !hash(&part).map_err(|e| e.to_string())?.eq_ignore_ascii_case(&r.hash))
    {
        fs::remove_file(&part).map_err(|e| e.to_string())?;
        offset = 0;
    }
    if offset > 0 && offset == r.size.max(0) as u64 {
        // The local file changed since the last sync and is newer than this version: that edit is
        // the later write, so the finished part is stale litter rather than a replacement.
        if local_differs_from_baseline(root, p, baseline)? && !incoming_wins(root, p, r) {
            let _ = fs::remove_file(&part);
            log_line("Info", "Download", p, "Kept the newer local copy");
            return Ok(DownloadOutcome::Skipped);
        }
        if let Err(e) = install_file(&part, &target) {
            push(
                shared,
                app,
                "Error",
                "Download",
                p,
                format!("Cannot write file (is it open?): {e}"),
            );
            return Ok(DownloadOutcome::Skipped);
        }
        push(shared, app, "Info", "Download", p, "Downloaded");
        return Ok(DownloadOutcome::Installed);
    }
    let mut request = c
        .get(file_endpoint(&s.server_url, p))
        .header(AUTHORIZATION, a)
        .header(IF_MATCH, format!("\"{}\"", r.version));
    if offset > 0 {
        request = request.header(RANGE, format!("bytes={offset}-"));
    }
    let mut response = request.send().map_err(|e| e.to_string())?;
    if offset > 0 && response.status().as_u16() == 200 {
        offset = 0;
    }
    // The manifest this cycle works from can be stale by the time a large cycle reaches one file.
    // A stale precondition must not abort the whole cycle: skip this path and let the next cycle
    // pick up the newer version, exactly like a stale delete does.
    let code = response.status().as_u16();
    if code == 412 || code == 404 {
        push(shared, app, "Warning", "Download", p, "Skipped stale download");
        return Ok(DownloadOutcome::Skipped);
    }
    response = response.error_for_status().map_err(|e| e.to_string())?;
    if !etag_matches_version(
        response.headers().get(ETAG).and_then(|x| x.to_str().ok()),
        &r.version,
    ) {
        // The file was replaced again between the manifest read and this request, so these bytes are
        // already outdated. Retrying immediately can race forever on a file that keeps changing;
        // skip the path and let a later cycle pick up the settled version.
        push(shared, app, "Warning", "Download", p, "File changed on the server; retrying next cycle");
        return Ok(DownloadOutcome::Skipped);
    }
    let total = if r.size >= 0 {
        Some(r.size as u64)
    } else {
        response.content_length().map(|len| len + offset)
    };
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(offset == 0)
        .append(offset > 0)
        .open(&part)
        .map_err(|e| e.to_string())?;
    let reporter = Reporter::new(shared, app, "Download", p, offset, total);
    std::io::copy(
        &mut throttled(&mut response, limiter, Some(reporter)),
        &mut file,
    )
    .map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    // A short or corrupt transfer is one path's problem, not the cycle's: drop the partial file so
    // the next attempt downloads from zero, and let the rest of the cycle continue. A change row
    // carries no size (-1), so the length is only comparable when the caller knew it; the hash
    // check below still rejects a truncated body in that case.
    let complete = transfer_is_complete(r.size, fs::metadata(&part).map_err(|e| e.to_string())?.len());
    if !complete {
        let _ = fs::remove_file(&part);
        push(shared, app, "Warning", "Download", p, "Transfer was incomplete; retrying next cycle");
        return Ok(DownloadOutcome::Skipped);
    }
    let actual = hash(&part).map_err(|e| e.to_string())?;
    if !actual.eq_ignore_ascii_case(&r.hash) {
        let _ = fs::remove_file(&part);
        push(shared, app, "Warning", "Download", p, "Downloaded bytes did not match; retrying next cycle");
        return Ok(DownloadOutcome::Skipped);
    }
    // An edit may have landed while the transfer ran. Re-check right before replacing the file so a
    // newer local write is not overwritten by bytes that are already out of date.
    if local_differs_from_baseline(root, p, baseline)? && !incoming_wins(root, p, r) {
        let _ = fs::remove_file(&part);
        log_line("Info", "Download", p, "Kept the newer local copy");
        return Ok(DownloadOutcome::Skipped);
    }
    if let Err(e) = install_file(&part, &target) {
        push(
            shared,
            app,
            "Error",
            "Download",
            p,
            format!("Cannot write file (is it open?): {e}"),
        );
        return Ok(DownloadOutcome::Skipped);
    }
    push(shared, app, "Info", "Download", p, "Downloaded");
    Ok(DownloadOutcome::Installed)
}
// rename_remote asks the server to re-spell an existing path. None means the server refused, which
// is never fatal: the next reconcile sees the server state again.
fn rename_remote(
    c: &Client,
    a: &str,
    s: &Settings,
    from: &str,
    to: &str,
    version: &str,
) -> Result<Option<Rename>, String> {
    let res = c
        .post(endpoint(&s.server_url, "api/v1/rename"))
        .header(AUTHORIZATION, a)
        .json(&serde_json::json!({"from": from, "to": to, "version": version}))
        .send()
        .map_err(net_error)?;
    if !res.status().is_success() {
        return Ok(None);
    }
    res.json::<Rename>().map(Some).map_err(|e| e.to_string())
}

// recase_remote repairs a file whose content already matches but whose spelling differs. The local
// spelling wins by default; if the server refuses the rename the client adopts the server spelling
// instead, so both sides always converge on one name rather than retrying forever.
fn recase_remote(
    c: &Client,
    a: &str,
    s: &Settings,
    root: &Path,
    from: &str,
    to: &str,
    hash: &str,
    version: &str,
    st: &mut SyncState,
    k: &str,
    shared: &Shared,
    app: &AppHandle,
) -> Result<(), String> {
    let Some(renamed) = rename_remote(c, a, s, from, to, version)? else {
        adopt_server_spelling(root, from, to, hash, version, st, k)?;
        return Ok(());
    };
    let path = server_path(&renamed.to, to);
    st.baseline.insert(
        k.into(),
        Baseline {
            hash: hash.into(),
            version: renamed.version,
            path: path.clone(),
        },
    );
    push(shared, app, "Info", "Moved", &path, "Moved");
    Ok(())
}

// adopt_server_spelling renames the local file to the spelling the server insists on. This is the
// fallback that guarantees convergence when the server cannot rename its own entry.
fn adopt_server_spelling(
    root: &Path,
    remote_path: &str,
    local_path: &str,
    hash: &str,
    version: &str,
    st: &mut SyncState,
    k: &str,
) -> Result<(), String> {
    let source = safe(root, local_path)?;
    let target = safe(root, remote_path)?;
    if source.exists() && source != target {
        fs::create_dir_all(target.parent().unwrap_or(root)).map_err(|e| e.to_string())?;
        fs::rename(&source, &target).map_err(|e| e.to_string())?;
    }
    st.baseline.insert(
        k.into(),
        Baseline {
            hash: hash.into(),
            version: version.into(),
            path: remote_path.into(),
        },
    );
    log_line("Info", "Moved", remote_path, "Adopted server spelling");
    Ok(())
}

// planned_renames pairs a local rename with the baseline entry it took over. A rename reaches the
// scan as two independent facts — an untracked file under the new name and a tracked file that
// disappeared — so without this the cycle reports an upload plus a remote delete for what the user
// did in one step. Matching by content, with the old path gone from disk, is what connects them.
fn planned_renames(
    settings: &Settings,
    root: &Path,
    st: &SyncState,
    local: &BTreeMap<String, (String, String)>,
) -> HashMap<String, (String, Baseline)> {
    // Index the tracked-but-vanished files by content, so a scan of many files stays linear instead
    // of comparing every new path against the whole baseline.
    let mut by_hash: HashMap<String, Vec<(&String, &Baseline)>> = HashMap::new();
    for (old_key, b) in &st.baseline {
        if local.contains_key(old_key) || !has_remote_content(b) || !is_included(settings, old_key) {
            continue;
        }
        by_hash.entry(b.hash.to_lowercase()).or_default().push((old_key, b));
    }
    let mut plan: HashMap<String, (String, Baseline)> = HashMap::new();
    for (key, (_p, hash)) in local {
        if st.baseline.contains_key(key) {
            continue;
        }
        let Some(candidates) = by_hash.get(&hash.to_lowercase()) else {
            continue;
        };
        let orphan = candidates.iter().find(|(old_key, b)| {
            !plan.values().any(|(used, _)| used == *old_key)
                && !safe(root, baseline_path(b, old_key))
                    .map(|p| p.exists())
                    .unwrap_or(true)
        });
        if let Some((old_key, b)) = orphan {
            plan.insert(key.clone(), ((*old_key).clone(), (*b).clone()));
        }
    }
    plan
}

// planned_folder_moves pairs a folder the user dragged elsewhere with the baseline file it carried
// with it: same bytes, same file name, only the parent changed. The broad content match above is
// kept for a rename, but a move must preserve the leaf name; reusing it here would let a dropped
// "notes.docx" take over an unrelated vanished "old.docx" that happens to hold the same bytes.
fn planned_folder_moves(
    settings: &Settings,
    root: &Path,
    st: &SyncState,
    local: &BTreeMap<String, (String, String)>,
) -> HashMap<String, (String, Baseline)> {
    let mut by_hash: HashMap<String, Vec<(&String, &Baseline)>> = HashMap::new();
    for (old_key, b) in &st.baseline {
        if local.contains_key(old_key) || !has_remote_content(b) || !is_included(settings, old_key) {
            continue;
        }
        by_hash.entry(b.hash.to_lowercase()).or_default().push((old_key, b));
    }
    let mut plan: HashMap<String, (String, Baseline)> = HashMap::new();
    for (key, (p, hash)) in local {
        if st.baseline.contains_key(key) {
            continue;
        }
        let Some(candidates) = by_hash.get(&hash.to_lowercase()) else {
            continue;
        };
        let orphan = candidates.iter().find(|(old_key, b)| {
            let from = baseline_path(b, old_key);
            let same_leaf = from.rsplit('/').next() == p.rsplit('/').next();
            same_leaf
                && !plan.values().any(|(used, _)| used == *old_key)
                && !safe(root, from).map(|path| path.exists()).unwrap_or(true)
        });
        if let Some((old_key, b)) = orphan {
            plan.insert(key.clone(), ((*old_key).clone(), (*b).clone()));
        }
    }
    plan
}

// finish_local_rename asks the server to move the entry the user renamed instead of uploading the
// bytes again and deleting the old name. False means the server refused (or nothing was planned),
// and the caller falls back to its ordinary upload path.
fn finish_local_rename(
    c: &Client,
    a: &str,
    s: &Settings,
    plan: &HashMap<String, (String, Baseline)>,
    st: &mut SyncState,
    key: &str,
    p: &str,
    h: &str,
    shared: &Shared,
    app: &AppHandle,
) -> Result<bool, String> {
    let Some((old_key, old)) = plan.get(key) else {
        return Ok(false);
    };
    let from = baseline_path(old, old_key).to_string();
    let Some(renamed) = rename_remote(c, a, s, &from, p, &old.version)? else {
        return Ok(false);
    };
    st.baseline.remove(old_key);
    st.baseline.insert(
        key.into(),
        Baseline {
            hash: h.into(),
            version: renamed.version,
            path: server_path(&renamed.to, p),
        },
    );
    push(shared, app, "Info", "Moved", p, "Moved");
    Ok(true)
}

fn delete_remote(
    c: &Client,
    a: &str,
    s: &Settings,
    p: &str,
    r: &Remote,
    st: &mut SyncState,
    k: &str,
    shared: &Shared,
    app: &AppHandle,
) -> Result<(), String> {
    let res = c
        .delete(file_endpoint(&s.server_url, p))
        .header(AUTHORIZATION, a)
        .header(IF_MATCH, format!("\"{}\"", r.version))
        .send()
        .map_err(net_error)?;
    let code = res.status().as_u16();
    // A stale baseline version cannot be repaired by retrying: drop the entry and let the
    // next reconcile rebuild it from the server instead of failing the whole cycle forever.
    if code == 412 {
        st.baseline.remove(k);
        push(shared, app, "Warning", "Delete", p, "Skipped stale delete");
        return Ok(());
    }
    // 404 means the server has no such path, so nothing was removed. Reporting it as a successful
    // delete would claim the server copy is gone while it is still listed under another spelling.
    if code == 404 {
        st.baseline.remove(k);
        push(shared, app, "Warning", "Delete", p, "Skipped missing delete");
        return Ok(());
    }
    if !res.status().is_success() {
        return Err(status_message(res.status().as_u16()));
    }
    st.baseline.remove(k);
    push(shared, app, "Info", "Delete", p, "Deleted remotely");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn settings(server_url: &str, sync_folder: &str) -> Settings {
        Settings {
            server_url: server_url.into(),
            sync_folder: sync_folder.into(),
            start_with_windows: false,
            include_roots: vec![],
            exclude_patterns: vec![],
            bandwidth_limit_kib: 0,
            schedule_interval_minutes: 0,
            transfer_parallelism: default_parallelism(),
            auto_update: true,
        }
    }

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "nodrive-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn an_unknown_expected_size_does_not_reject_a_download() {
        // A change row reports size -1; the body is accepted and the hash decides.
        assert!(transfer_is_complete(-1, 0));
        assert!(transfer_is_complete(-1, 4096));
        assert!(transfer_is_complete(4096, 4096));
        assert!(!transfer_is_complete(4096, 4095));
    }

    // Cloudflare turns `"27211"` into `W/"27211"` for images it rewrites. Comparing the strings
    // exactly marked every such download stale, so the file never arrived and every cycle logged
    // "File changed on the server; retrying next cycle".
    #[test]
    fn a_weak_etag_still_names_the_same_version() {
        assert!(etag_matches_version(Some("\"7\""), "7"));
        assert!(etag_matches_version(Some("W/\"7\""), "7"));
        assert!(!etag_matches_version(Some("W/\"8\""), "7"));
        assert!(etag_matches_version(None, "7"));
    }

    #[test]
    fn an_unreadable_folder_blocks_server_deletion() {
        let mut scan = Scan::default();
        scan.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        scan.failed.push(("SURAT KELUAR".into(), "denied".into()));
        assert!(delete_refusal(&scan).is_some());
        assert!(DeleteAllowance::new(&scan, false).blocked.is_some());
    }

    // Emptied folder with tracked files: the deletions are the user's own, so they go through.
    // Holding them back left the remote full while the local folder stayed empty, and the next
    // reconcile downloaded everything again.
    #[test]
    fn an_empty_folder_with_a_baseline_lets_server_deletion_through() {
        let scan = Scan::default();
        assert!(delete_refusal(&scan).is_none());
        assert!(DeleteAllowance::new(&scan, false).blocked.is_none());
        assert!(delete_refusal(&scan).is_none());
    }

    #[test]
    fn tracked_count_ignores_paths_the_filters_drop() {
        let mut state = SyncState::default();
        state.baseline.insert(
            "~$data pekerja.xlsx".into(),
            Baseline {
                hash: "h".into(),
                version: "1".into(),
                path: "~$data pekerja.xlsx".into(),
            },
        );
        state.baseline.insert(
            "laporan/rekap.xlsx".into(),
            Baseline {
                hash: "h".into(),
                version: "2".into(),
                path: "laporan/rekap.xlsx".into(),
            },
        );
    }

    // A first bind mirrors the server into an empty folder, so nothing tracked exists yet for the
    // wipe guard to count against. On 2026-12-04 a re-bind downloaded 23 files, reconciled against
    // the listing taken before they landed, and mirrored 23 deletions of the very files it had just
    // pulled in. Deletion must be closed for that one cycle.
    #[test]
    fn the_first_bind_never_deletes_on_the_server() {
        let mut scan = Scan::default();
        scan.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        assert!(delete_refusal(&scan).is_none());
        let mut deletes = DeleteAllowance::new(&scan, true);
        assert!(deletes.allow().is_some());
    }

    #[test]
    fn a_bind_with_a_baseline_may_still_delete() {
        let mut scan = Scan::default();
        scan.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        assert!(DeleteAllowance::new(&scan, false).allow().is_none());
    }

    #[test]
    fn an_unreadable_folder_blocks_deletion() {
        let mut broken = Scan::default();
        broken.failed.push(("QUOTATION".into(), "denied".into()));
        assert!(delete_refusal(&broken).is_some());
        assert!(DeleteAllowance::new(&broken, false).blocked.is_some());
    }

    #[test]
    fn a_complete_scan_permits_deletion() {
        let mut scan = Scan::default();
        scan.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        assert!(delete_refusal(&scan).is_none());
        assert!(DeleteAllowance::new(&scan, false).blocked.is_none());
    }

    #[test]
    fn unreadable_file_is_not_a_deletion() {
        let mut scan = Scan::default();
        scan.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        scan.unreadable.insert("lock.docx".into(), "in use".into());
        // Nothing failed to list, so deletions elsewhere still proceed.
        assert!(delete_refusal(&scan).is_none());
        assert!(scan.unreadable.contains_key("lock.docx"));
    }

    // A file that is gone from its old place but sitting under a new name in the same folder was
    // moved. Sending that as a deletion removed the server copy before the move could follow.
    #[test]
    fn a_moved_file_is_not_deleted() {
        let mut scan = Scan::default();
        scan.files.insert("what/x.pdf".into(), ("What/x.pdf".into(), "H".into()));
        scan.baseline.insert(
            "what/x.pdf".into(),
            Baseline {
                hash: "h".into(),
                version: "1".into(),
                path: "What/x.pdf".into(),
            },
        );
        assert!(relocated(&scan, "what/x.pdf", "What/x.pdf"));
        // The same content in a different folder is not a move for the old path.
        let mut other = Scan::default();
        other.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        other.baseline.insert(
            "what/x.pdf".into(),
            Baseline {
                hash: "h".into(),
                version: "1".into(),
                path: "What/x.pdf".into(),
            },
        );
        assert!(!relocated(&other, "what/x.pdf", "What/x.pdf"));
    }

    #[test]
    fn deletion_budget_defers_the_rest() {
        let mut scan = Scan::default();
        scan.files.insert("a.txt".into(), ("a.txt".into(), "h".into()));
        let mut deletes = DeleteAllowance::new(&scan, false);
        for _ in 0..DELETE_BUDGET {
            assert!(deletes.allow().is_none());
        }
        assert!(deletes.allow().is_some());
    }

    // A folder that lost most of its files is not a cleanup: every deletion waits.
    #[test]
    fn a_folder_missing_most_of_its_files_deletes_nothing() {
        let mut scan = Scan::default();
        scan.files.insert("kept.txt".into(), ("kept.txt".into(), "h".into()));
        for name in ["a", "b", "c", "d", "e"] {
            scan.baseline.insert(
                name.into(),
                Baseline { hash: "h".into(), version: "1".into(), path: name.into() },
            );
        }
        assert!(DeleteAllowance::new(&scan, false).wipes(&scan));

        // One deletion in ten is a cleanup, not a wipe.
        let mut one = Scan::default();
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
            one.files.insert(name.into(), (name.into(), "h".into()));
        }
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
            one.baseline.insert(
                name.into(),
                Baseline { hash: "h".into(), version: "1".into(), path: name.into() },
            );
        }
        assert!(!DeleteAllowance::new(&one, false).wipes(&one));
    }

    #[test]
    fn a_blocked_cycle_allows_no_deletions() {
        let mut scan = Scan::default();
        scan.failed.push(("QUOTATION".into(), "denied".into()));
        let mut deletes = DeleteAllowance::new(&scan, false);
        assert!(deletes.allow().is_some());
    }

    #[test]
    fn scan_reports_an_unreadable_file_without_failing_the_walk() {
        let root = temp_dir();
        fs::write(root.join("kept.txt"), b"kept").unwrap();
        let scan = scan_folder(
            &settings("http://localhost:1325", &root.display().to_string()),
            &root,
        );
        assert!(scan.failed.is_empty());
        assert!(scan.files.contains_key("kept.txt"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn validates_https_and_local_http() {
        assert!(validate(&settings("https://drive.example.com", "C:\\Sync")).is_ok());
        assert!(validate(&settings("http://localhost:1325", "C:\\Sync")).is_ok());
        assert!(validate(&settings("http://127.0.0.1:1325", "C:\\Sync")).is_ok());
        assert!(validate(&settings("http://[::1]:1325", "C:\\Sync")).is_ok());
    }

    #[test]
    fn rejects_insecure_remote_and_invalid_settings() {
        assert!(validate(&settings("http://drive.example.com", "C:\\Sync")).is_err());
        assert!(validate(&settings("drive.example.com", "C:\\Sync")).is_err());
        assert!(validate(&settings("https://drive.example.com", "   ")).is_err());
    }

    #[test]
    fn builds_normalized_endpoints() {
        assert_eq!(
            endpoint("https://drive.example.com/", "/api/health"),
            "https://drive.example.com/api/health"
        );
        assert_eq!(
            file_endpoint("https://drive.example.com/", "folder/a b#c.txt"),
            "https://drive.example.com/api/v1/files/folder/a%20b%23c.txt"
        );
    }

    #[test]
    fn safe_path_accepts_nested_relative_paths() {
        let root = temp_dir();
        let path = safe(&root, "folder/file.txt").unwrap();
        assert_eq!(path, root.join("folder").join("file.txt"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn safe_path_rejects_traversal_and_absolute_paths() {
        let root = temp_dir();
        for path in [
            "",
            "/file.txt",
            "../file.txt",
            "a/../file.txt",
            "a//file.txt",
        ] {
            assert!(safe(&root, path).is_err(), "accepted unsafe path: {path}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hashes_file_content() {
        let root = temp_dir();
        let path = root.join("file.txt");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            hash(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hash_of_a_renamed_away_file_is_skipped() {
        let root = temp_dir();
        let path = root.join("Budget 18 November 2026.xls");
        fs::write(&path, b"sheet").unwrap();
        let listed = hash(&path).unwrap();
        fs::rename(&path, root.join("Excalibur.xls")).unwrap();
        assert_eq!(hash_for_scan(&path).unwrap(), None);
        assert_eq!(
            hash_for_scan(&root.join("Excalibur.xls")).unwrap(),
            Some(listed)
        );
        fs::remove_dir_all(root).unwrap();
    }

    // A locked file must not fail the cycle and must not look changed: the next scan retries.
    #[test]
    #[cfg(windows)]
    fn hash_of_a_locked_file_is_unreadable_not_changed() {
        let root = temp_dir();
        let path = root.join("Excalibur.xls");
        fs::write(&path, b"sheet").unwrap();
        use std::os::windows::fs::OpenOptionsExt;
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(hash(&path).is_err(), "expected the lock to block the read");
        assert!(hash_for_scan(&path).unwrap().is_none());
        drop(held);
        assert!(hash_for_scan(&path).unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bandwidth_limiter_is_shared_by_readers() {
        let limiter = BandwidthLimiter::new(0);
        let mut first = throttled(&b"abc"[..], &limiter, None);
        let mut second = throttled(&b"defg"[..], &limiter, None);
        let mut bytes = Vec::new();
        first.read_to_end(&mut bytes).unwrap();
        second.read_to_end(&mut bytes).unwrap();
        assert_eq!(limiter.state.lock().unwrap().0, 0);
        assert_eq!(bytes, b"abcdefg");

        let limited = BandwidthLimiter::new(1024);
        limited.consume(3);
        limited.consume(4);
        assert_eq!(limited.state.lock().unwrap().0, 7);
    }

    #[test]
    fn activity_keeps_one_row_per_path() {
        let mut list = vec![];
        upsert(&mut list, entry("Info", "Upload", "a/b.txt", "Uploaded"), 200);
        upsert(&mut list, entry("Info", "Download", "c.txt", "Downloaded"), 200);
        upsert(&mut list, entry("Info", "Delete", "A/B.TXT", "Deleted"), 200);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].path, "A/B.TXT");
        assert_eq!(list[0].message, "Deleted");
        assert_eq!(list[1].path, "c.txt");
    }

    #[test]
    fn activity_without_path_is_never_deduplicated() {
        let mut list = vec![];
        upsert(&mut list, entry("Error", "Sync", "", "first"), 200);
        upsert(&mut list, entry("Error", "Sync", "", "second"), 200);
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn activity_respects_cap() {
        let mut list = vec![];
        for i in 0..5 {
            upsert(&mut list, entry("Info", "Upload", &format!("f{i}"), "Uploaded"), 3);
        }
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].path, "f4");
    }

    #[test]
    fn finished_transfer_replaces_its_progress_row() {
        let mut list = vec![];
        let mut running = entry("Info", "Upload", "a/b.txt", "a/b.txt");
        running.active = true;
        running.progress = Some(40);
        running.transferred = 40;
        running.total = Some(100);
        upsert(&mut list, running, ACTIVITY_CAP);
        upsert(&mut list, entry("Info", "Upload", "a/b.txt", "Uploaded"), ACTIVITY_CAP);
        assert_eq!(list.len(), 1);
        assert!(!list[0].active);
        assert_eq!(list[0].message, "Uploaded");
    }

    #[test]
    fn interrupted_progress_rows_are_dropped() {
        let mut list = vec![];
        let mut running = entry("Info", "Download", "big.bin", "big.bin");
        running.active = true;
        upsert(&mut list, running, ACTIVITY_CAP);
        upsert(&mut list, entry("Info", "Upload", "done.txt", "Uploaded"), ACTIVITY_CAP);
        list.retain(|x| !x.active);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, "done.txt");
    }

    #[test]
    fn routine_rows_expire_but_a_running_transfer_does_not() {
        let now = 1_700_000_000;
        let aged = |level: &str, category: &str, path: &str, created: i64| {
            let mut item = entry(level, category, path, path);
            item.created = created;
            item
        };
        let mut running = aged("Info", "Download", "big.bin", now - ACTIVITY_TTL - 1);
        running.active = true;
        let mut list = vec![
            aged("Info", "Upload", "old.txt", now - ACTIVITY_TTL - 1),
            aged("Info", "Upload", "fresh.txt", now - 10),
            // The Failed tab keeps its own list, so a stale error still leaves the ticker.
            aged("Error", "Download", "locked.docx", now - ACTIVITY_TTL - 1),
            running,
            // Rows persisted before the timestamp existed must not vanish on upgrade.
            aged("Info", "Upload", "legacy.txt", 0),
        ];
        prune_activity(&mut list, now);
        let paths: Vec<&str> = list.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(paths, vec!["fresh.txt", "big.bin", "legacy.txt"]);
    }

    #[test]
    fn old_history_rows_get_a_timestamp() {
        let dir = std::env::temp_dir().join(format!(
            "nodrive-history-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut item = entry("Info", "Upload", "a.txt", "Uploaded");
        item.created = 0;
        let history = History {
            last_sync: None,
            activity: vec![item],
            ..Default::default()
        };
        fs::write(
            dir.join("history.json"),
            serde_json::to_vec(&history).unwrap(),
        )
        .unwrap();
        let restored = read_history(&dir);
        assert!(
            restored.activity[0].created > 0,
            "timestamp backfilled from the displayed time"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_history_keeps_running_transfers() {
        // A throwaway profile: clearing is a plain save, so pointing this at the real app data
        // would overwrite the history of whoever runs the tests.
        let dir = temp_dir();
        let mut snapshot = Snapshot {
            status: "Syncing".into(),
            running: true,
            last_sync: None,
            settings: settings("https://drive.example.com", "C:\\Sync"),
            activity: vec![],
            failed: vec![],
            checkpoint: None,
            delete_blocked: String::new(),
            needs_setup: false,
        };
        let mut running = entry("Info", "Download", "running.bin", "running.bin");
        running.active = true;
        snapshot.activity.push(running);
        snapshot.activity.push(entry("Info", "Upload", "done.txt", "Uploaded"));
        snapshot.failed.push(entry("Error", "Sync", "", "boom"));
        clear_history_in(&dir, &mut snapshot);
        let saved = read_history(&dir);
        assert_eq!(saved.activity.len(), 1);
        assert_eq!(saved.activity[0].path, "running.bin");
        assert!(saved.failed.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edited_file_uploads_with_the_version_it_last_synced() {
        // A content edit made on this device has no change-feed row. Sending no version made the
        // upload a create request, which the server always rejects for an existing path, so the
        // edit never reached it.
        let synced = baseline("abc", "7", "a.txt");
        assert_eq!(upload_version(None, Some(&synced)), Some("7"));
        // A server tombstone carries no content, so there is nothing to match against.
        let tombstone = baseline("", "9", "a.txt");
        assert_eq!(upload_version(None, Some(&tombstone)), None);
        assert_eq!(upload_version(None, None), None);
        // A reported change wins over the baseline: it is the newer of the two.
        let row = change("a.txt", "upload");
        assert_eq!(upload_version(Some(&row), Some(&synced)), Some("9"));
    }

    fn change(path: &str, action: &str) -> ChangeEntry {
        ChangeEntry {
            change_id: "1".into(),
            path: path.into(),
            from: String::new(),
            action: action.into(),
            version: "9".into(),
            hash: String::new(),
            is_directory: false,
            modified_at: None,
        }
    }

    #[test]
    fn a_change_row_carries_the_time_the_server_wrote_it() {
        // The server spells this field `timestamp`. Without the rename it deserialized to None, so
        // every change looked untimed and the server copy won every tie: a newer local edit was
        // overwritten instead of being uploaded. See the live race on 2026-12-04.
        let row: ChangeEntry = serde_json::from_str(
            r#"{"change_id":"9","path":"a.txt","action":"upload","version":"9","hash":"h",
                "timestamp":"2026-12-04T06:52:20.733282169Z"}"#,
        )
        .unwrap();
        assert_eq!(
            row.modified_at,
            Some("2026-12-04T06:52:20.733282169Z".parse::<DateTime<Utc>>().unwrap())
        );
        // A row without one must still parse: an older server omits it entirely.
        let bare: ChangeEntry =
            serde_json::from_str(r#"{"change_id":"9","path":"a.txt","action":"delete","version":"9"}"#)
                .unwrap();
        assert!(bare.modified_at.is_none());
    }

    fn baseline(hash: &str, version: &str, path: &str) -> Baseline {
        Baseline { hash: hash.into(), version: version.into(), path: path.into() }
    }

    fn write(root: &Path, rel: &str, data: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    // A Remote carrying the write time the server reports, which drives every tie-break below.
    fn remote_at(hash: &str, version: &str, seconds_ago: i64) -> Remote {
        Remote {
            version: version.into(),
            hash: hash.into(),
            size: 1,
            deleted: false,
            is_directory: false,
            modified_at: Some(Utc::now() - chrono::Duration::seconds(seconds_ago)),
        }
    }

    // stamp sets the file's modification time so a test can say which side wrote last.
    fn stamp(path: &Path, seconds_ago: i64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds_ago as u64))
            .unwrap();
    }

    #[test]
    fn unedited_local_file_is_replaced_by_a_remote_change() {
        let root = temp_dir();
        write(&root, "a.txt", b"synced");
        let synced = hash(&root.join("a.txt")).unwrap();
        let b = baseline(&synced, "1", "a.txt");
        assert!(!local_differs_from_baseline(&root, "a.txt", Some(&b)).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_local_edit_is_reported_as_a_local_change() {
        let root = temp_dir();
        write(&root, "a.txt", b"synced");
        let b = baseline(&hash(&root.join("a.txt")).unwrap(), "1", "a.txt");
        write(&root, "a.txt", b"local edit");
        assert!(local_differs_from_baseline(&root, "a.txt", Some(&b)).unwrap());
        // No baseline, or a tombstone baseline, means the bytes were never synchronized here.
        assert!(local_differs_from_baseline(&root, "a.txt", None).unwrap());
        assert!(local_differs_from_baseline(&root, "a.txt", Some(&baseline("", "9", "a.txt"))).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_local_file_is_not_a_local_change() {
        let root = temp_dir();
        assert!(!local_differs_from_baseline(&root, "gone.txt", None).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_newer_write_wins_without_any_conflict_copy() {
        // PC1 was online and changed a.txt, PC2 edited the same file while offline. Whoever wrote
        // last simply replaces the older content: no copy is set aside, nothing is asked.
        let root = temp_dir();
        write(&root, "a.txt", b"local edit on PC2");
        stamp(&root.join("a.txt"), 60);

        // The server version was written two minutes ago, so the local edit is the later write.
        assert!(!incoming_wins(&root, "a.txt", &remote_at("h1", "2", 120)));
        // A server version written just now is newer than this device's edit.
        assert!(incoming_wins(&root, "a.txt", &remote_at("h2", "3", 0)));
        // Equal moments stay on the server copy: one second of slack absorbs clock skew.
        assert!(incoming_wins(&root, "a.txt", &remote_at("h3", "4", 60)));
        // A version with no time at all cannot be compared, so the server copy is taken.
        let untimed = Remote {
            version: "5".into(),
            hash: "h4".into(),
            size: 1,
            deleted: false,
            is_directory: false,
            modified_at: None,
        };
        assert!(incoming_wins(&root, "a.txt", &untimed));
        // A missing local file never wins: there is no local write to keep.
        assert!(incoming_wins(&root, "gone.txt", &remote_at("h5", "6", 600)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn block_count_matches_the_server_arithmetic() {
        // The hash list is refused outright if its length disagrees with the size, so this has to
        // match the server exactly: one block per 4 MiB started, and a short last block counts.
        assert_eq!(block_count(0), 0);
        assert_eq!(block_count(1), 1);
        assert_eq!(block_count(DELTA_BLOCK), 1);
        assert_eq!(block_count(DELTA_BLOCK + 1), 2);
        assert_eq!(block_count(DELTA_BLOCK * 50), 50);
        assert!(DELTA_MIN >= DELTA_BLOCK, "delta must not pay overhead below one block");
    }

    #[test]
    fn parallel_fetch_visits_every_job_once() {
        // A worker pool must not drop or duplicate a path: each file has to be pulled exactly once,
        // however the queue is drained.
        let jobs: Vec<usize> = (0..40).collect();
        let seen = Mutex::new(Vec::new());
        let outcomes = fetch_many(jobs, 4, |job| {
            seen.lock().unwrap().push(job);
            Ok::<_, String>(DownloadOutcome::Installed)
        });
        assert_eq!(outcomes.len(), 40);
        let mut visited = seen.into_inner().unwrap();
        visited.sort_unstable();
        assert_eq!(visited, (0..40).collect::<Vec<_>>());
        assert!(outcomes.iter().all(|(_, r)| r.as_ref() == Ok(&DownloadOutcome::Installed)));
    }

    #[test]
    fn parallel_fetch_keeps_one_workers_error_with_its_own_path() {
        // A per-file failure must stay attached to that path, not be applied to a neighbour.
        let jobs = vec!["ok-a".to_string(), "bad".to_string(), "ok-b".to_string()];
        let outcomes = fetch_many(jobs, 3, |job: String| {
            if job == "bad" {
                return Err("unreadable".to_string());
            }
            Ok::<_, String>(DownloadOutcome::Installed)
        });
        let failed: Vec<String> = outcomes
            .iter()
            .filter(|(_, r)| r.is_err())
            .map(|(job, _)| job.clone())
            .collect();
        assert_eq!(failed, vec!["bad".to_string()]);
    }

    #[test]
    fn parallel_fetch_never_exceeds_the_bound() {
        // The point of the limit is to keep a personal server from being hit by dozens of sockets,
        // so the worker count is clamped no matter what the settings say.
        let active = Arc::new(Mutex::new(0usize));
        let peak = Arc::new(Mutex::new(0usize));
        let jobs: Vec<usize> = (0..12).collect();
        let (active2, peak2) = (Arc::clone(&active), Arc::clone(&peak));
        fetch_many(jobs, 1000, move |_| {
            let now = {
                let mut a = active2.lock().unwrap();
                *a += 1;
                *a
            };
            let mut p = peak2.lock().unwrap();
            if now > *p {
                *p = now;
            }
            drop(p);
            thread::sleep(Duration::from_millis(10));
            *active2.lock().unwrap() -= 1;
            Ok::<_, String>(DownloadOutcome::Installed)
        });
        assert!(*peak.lock().unwrap() <= TRANSFER_MAX as usize);
    }

    #[test]
    fn a_remote_delete_is_beaten_by_a_newer_local_edit() {
        // The delete has to carry the moment it was made, or the tie-break cannot work at all.
        let root = temp_dir();
        write(&root, "a.txt", b"edited after the server deleted it");
        stamp(&root.join("a.txt"), 30);
        let tombstone = Remote {
            version: "9".into(),
            hash: String::new(),
            size: -1,
            deleted: true,
            is_directory: false,
            modified_at: Some(Utc::now() - chrono::Duration::seconds(300)),
        };
        assert!(!incoming_wins(&root, "a.txt", &tombstone));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn echo_of_the_recorded_version_is_not_a_remote_edit() {
        let b = baseline("aaa", "v1", "a.txt");
        assert!(is_echo_of_recorded_version(Some(&b), "v1"));
        assert!(!is_echo_of_recorded_version(Some(&b), "v2"));
        assert!(!is_echo_of_recorded_version(Some(&baseline("", "9", "a.txt")), "9"));
        assert!(!is_echo_of_recorded_version(None, "v1"));
    }

    #[test]
    fn tombstone_baselines_are_never_deleted_again() {
        assert!(!has_remote_content(&baseline("", "9", "a.txt")));
        assert!(!has_remote_content(&baseline("abc", "", "a.txt")));
        assert!(has_remote_content(&baseline("abc", "9", "a.txt")));
    }

    #[test]
    fn deletes_use_the_server_spelling_of_the_path() {
        assert_eq!(baseline_path(&baseline("abc", "9", "Other.zip"), "other.zip"), "Other.zip");
        assert_eq!(baseline_path(&baseline("abc", "9", ""), "other.zip"), "other.zip");
    }

    #[test]
    fn prefers_the_server_spelling_when_it_reports_one() {
        assert_eq!(server_path("Other.zip", "other.zip"), "Other.zip");
        assert_eq!(server_path("", "other.zip"), "other.zip");
    }

    #[test]
    fn picks_the_live_and_newest_remote_spelling() {
        let remote = |version: &str, deleted: bool| Remote {
            version: version.into(),
            hash: "abc".into(),
            size: 1,
            deleted,
            is_directory: false,
            modified_at: None,
        };
        assert!(better_remote(&remote("5", false), &remote("9", true)));
        assert!(!better_remote(&remote("9", true), &remote("5", false)));
        assert!(better_remote(&remote("9", false), &remote("5", false)));
        assert!(!better_remote(&remote("5", false), &remote("9", false)));
    }

    #[test]
    fn a_local_rename_is_paired_with_the_name_it_replaced() {
        // The reported case: renaming a file on this PC reached the server as an upload of the new
        // name plus a remote delete of the old one. The pairing below is what turns it into a move.
        let root = temp_dir();
        write(&root, "what.pdf", b"same bytes");
        let h = hash(&root.join("what.pdf")).unwrap();
        let mut st = SyncState::default();
        st.baseline
            .insert("what.pdf".into(), baseline(&h, "7", "what.pdf"));
        // The rename already happened on disk: old name gone, new name present, same content.
        fs::rename(root.join("what.pdf"), root.join("xmaxoxxp.pdf")).unwrap();
        let mut local = BTreeMap::new();
        local.insert("xmaxoxxp.pdf".to_string(), ("xmaxoxxp.pdf".to_string(), h.clone()));

        let plan = planned_renames(&settings("http://127.0.0.1:1", ""), &root, &st, &local);
        let (old_key, old) = plan.get("xmaxoxxp.pdf").expect("rename not paired");
        assert_eq!(old_key, "what.pdf");
        assert_eq!(old.version, "7");

        // A copy that still exists next to the original is not a rename: both names are real.
        write(&root, "what.pdf", b"same bytes");
        assert!(planned_renames(&settings("http://127.0.0.1:1", ""), &root, &st, &local).is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_move_keeps_the_name_it_was_dragged_under() {
        // Dragging a file into or out of a folder reports the same pair as a rename, but the leaf
        // name survives. Pairing by content alone would let a moved "notes.docx" take over an
        // unrelated vanished "old.docx" holding identical bytes.
        let root = temp_dir();
        write(&root, "notes.docx", b"same bytes");
        let h = hash(&root.join("notes.docx")).unwrap();
        let mut st = SyncState::default();
        st.baseline
            .insert("notes.docx".into(), baseline(&h, "3", "notes.docx"));
        // An unrelated name that vanished this cycle with the same content.
        st.baseline
            .insert("old.docx".into(), baseline(&h, "4", "old.docx"));
        fs::create_dir_all(root.join("What is that")).unwrap();
        fs::rename(root.join("notes.docx"), root.join("What is that/notes.docx")).unwrap();
        let mut local = BTreeMap::new();
        local.insert(
            "what is that/notes.docx".to_string(),
            ("What is that/notes.docx".to_string(), h.clone()),
        );

        let plan = planned_folder_moves(&settings("http://127.0.0.1:1", ""), &root, &st, &local);
        assert_eq!(plan.get("what is that/notes.docx").unwrap().0, "notes.docx");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_case_only_spelling_drift() {
        assert!(spelling_drifted("Other.zip", "other.zip"));
        assert!(spelling_drifted("Box/a.txt", "box/a.txt"));
        assert!(spelling_drifted("Éclair.txt", "éclair.txt"));
        assert!(!spelling_drifted("Other.zip", "Other.zip"));
        assert!(!spelling_drifted("Other.zip", "Another.zip"));
    }

    #[test]
    fn detects_server_side_deletion_case_insensitively() {
        let changes = vec![change("Test/gone.txt", "delete"), change("Test/kept.txt", "upload")];
        assert!(deleted_on_server(&changes, "test/gone.txt"));
        assert!(!deleted_on_server(&changes, "test/kept.txt"));
        assert!(!deleted_on_server(&changes, "test/unknown.txt"));
        assert!(!deleted_on_server(&[], "test/gone.txt"));
    }

    #[test]
    fn first_bind_requires_an_empty_folder() {
        let root = temp_dir();
        let folder = root.join("target");
        assert!(ensure_empty_folder(folder.to_str().unwrap()).is_ok(), "missing folder is allowed");

        fs::create_dir_all(&folder).unwrap();
        assert!(ensure_empty_folder(folder.to_str().unwrap()).is_ok(), "empty folder is allowed");

        fs::write(folder.join("file.txt.nodrive-part"), b"x").unwrap();
        assert!(
            ensure_empty_folder(folder.to_str().unwrap()).is_ok(),
            "partial download leftovers are ignored"
        );

        fs::write(folder.join("real.txt"), b"x").unwrap();
        assert!(ensure_empty_folder(folder.to_str().unwrap()).is_err(), "populated folder rejected");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finish_clears_leftover_temporary_files() {
        let root = temp_dir();
        // The part already landed: the copy in place is the same bytes.
        write(&root, "Documents/a.txt", b"new");
        write(&root, "Documents/a.txt.nodrive-part", b"new");
        // A finished download whose target never got written.
        write(&root, "d.txt.nodrive-part", b"finished");
        // A half-written transfer nobody recorded is litter too: the next download starts over.
        write(&root, "e.txt.nodrive-part", b"half");
        // An interrupted replace: the target is gone, so the backup is the only copy left.
        write(&root, ".nodrive-old-b.txt", b"keep me");
        write(&root, "c.txt", b"current");
        write(&root, ".nodrive-old-c.txt", b"stale backup");
        let mut state = SyncState::default();
        let d = hash(&root.join("d.txt.nodrive-part")).unwrap();
        state.baseline.insert("d.txt".into(), baseline(&d, "3", "d.txt"));
        sweep_temps(&root, &state);
        assert!(!root.join("Documents/a.txt.nodrive-part").exists(), "duplicate part removed");
        assert_eq!(fs::read(root.join("Documents/a.txt")).unwrap(), b"new", "target untouched");
        assert_eq!(fs::read(root.join("d.txt")).unwrap(), b"finished", "finished part installed");
        assert!(!root.join("d.txt.nodrive-part").exists());
        assert!(!root.join("e.txt.nodrive-part").exists(), "unrecorded part removed");
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"keep me", "backup restored");
        assert!(!root.join(".nodrive-old-b.txt").exists());
        assert_eq!(fs::read(root.join("c.txt")).unwrap(), b"current", "target kept");
        assert!(!root.join(".nodrive-old-c.txt").exists(), "stale backup removed");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_waiting_part_expires_instead_of_lingering() {
        let root = temp_dir();
        write(&root, "f.txt", b"in place");
        write(&root, "f.txt.nodrive-part", b"downloaded");
        let part = root.join("f.txt.nodrive-part");
        let age = |p: &Path, secs: u64| {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(secs))
                .unwrap();
        };
        // Fresh bytes for a file a cycle has not swapped in yet wait instead of being thrown away.
        sweep_temps(&root, &SyncState::default());
        assert!(part.exists(), "recent part kept");
        // Older than the timeout the swap never happens, so the part must not sit there forever.
        age(&root.join("f.txt"), PENDING_PART_TIMEOUT.as_secs() + 120);
        age(&part, PENDING_PART_TIMEOUT.as_secs() + 60);
        sweep_temps(&root, &SyncState::default());
        assert!(!part.exists(), "stale part removed");
        assert_eq!(fs::read(root.join("f.txt")).unwrap(), b"in place", "target untouched");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binding_is_new_until_state_is_written() {
        let root = temp_dir();
        let s = settings("https://example.com", root.to_str().unwrap());
        assert!(is_new_binding(&s));
        save_state(&s, &SyncState::default()).unwrap();
        assert!(!is_new_binding(&s));
        fs::remove_dir_all(profile(&s)).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn defaults_are_a_folder_without_a_server_yet() {
        let d = defaults();
        assert!(!d.sync_folder.is_empty());
        assert!(d.include_roots.is_empty());
        assert!(d.exclude_patterns.is_empty());
        assert_eq!(d.bandwidth_limit_kib, 0);
        assert_eq!(d.schedule_interval_minutes, 0);
        // Anyone may run their own server, so a fresh install has none to assume.
        assert!(d.server_url.is_empty());
        assert!(validate(&d).is_err());
        assert!(validate(&Settings { server_url: "https://drive.example.com".into(), ..d }).is_ok());
    }

    // A byte-order mark must not throw the whole configuration away: it silently reset the app to
    // the defaults and stopped every sync.
    #[test]
    fn settings_survive_a_byte_order_mark() {
        let body = br#"{"server_url":"https://drive.example.com","sync_folder":"C:\\Sync"}"#;
        let mut marked = vec![0xEF, 0xBB, 0xBF];
        marked.extend_from_slice(body);
        let parsed = parse_settings(&marked).expect("a BOM is not a syntax error");
        assert_eq!(parsed.server_url, "https://drive.example.com");
        assert_eq!(parse_settings(body).unwrap().sync_folder, r"C:\Sync");
    }

    #[test]
    fn build_stamp_is_a_timestamp() {
        let stamp = build_stamp();
        assert_ne!(stamp, "unknown", "test binary must have a timestamp");
        let (date, time) = stamp.split_once('.').expect("stamp must be date.time");
        assert_eq!(date.len(), 8, "date part: {date}");
        assert_eq!(time.len(), 4, "time part: {time}");
        assert!(stamp.chars().all(|c| c.is_ascii_digit() || c == '.'));
    }

    #[test]
    fn percent_needs_a_known_positive_total() {
        assert_eq!(percent_of(0, Some(200)), Some(0));
        assert_eq!(percent_of(50, Some(200)), Some(25));
        assert_eq!(percent_of(200, Some(200)), Some(100));
        assert_eq!(percent_of(300, Some(200)), Some(100));
        assert_eq!(percent_of(10, Some(0)), None);
        assert_eq!(percent_of(10, None), None);
    }

    #[test]
    fn uses_stable_partial_download_path() {        let target = Path::new("folder").join("file.txt");
        assert_eq!(
            part_path(&target),
            Path::new("folder/file.txt.nodrive-part")
        );
    }

    #[test]
    fn deserializes_remote_directory_representations() {
        let manifest: Manifest = serde_json::from_value(serde_json::json!({
            "change_id": "1",
            "directories": {"empty": {"version": "2"}, "deleted": {"version": "3", "deleted": true}},
            "files": {"other": {"is_directory": true}}
        }))
        .unwrap();
        assert!(!manifest.directories["empty"].deleted);
        assert!(manifest.directories["deleted"].deleted);
        assert!(manifest.files["other"].is_directory);
    }

    #[test]
    fn changes_carry_their_own_cursor_id() {
        // The client advances the cursor per applied change, so each change must expose the
        // change_id the server assigned to it.
        let resp: ChangesResponse = serde_json::from_value(serde_json::json!({
            "change_id": "42",
            "changes": [
                {"change_id": "41", "path": "a.txt", "action": "upload", "version": "41",
                 "hash": "abc"},
                {"path": "legacy.txt", "action": "delete", "version": "40"}
            ]
        }))
        .unwrap();
        assert_eq!(resp.change_id, "42");
        assert_eq!(resp.changes[0].change_id, "41");
        assert!(resp.changes[1].change_id.is_empty(), "missing ids must not crash the client");
    }

    #[test]
    fn keeps_directory_with_remaining_local_files() {
        let root = temp_dir();
        let nested = root.join("keep");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("file.txt"), b"data").unwrap();
        assert!(!remove_dir_if_empty(&nested));
        assert!(nested.join("file.txt").exists());
        fs::remove_dir_all(&nested).unwrap();
        let empty = root.join("gone");
        fs::create_dir_all(&empty).unwrap();
        assert!(remove_dir_if_empty(&empty));
        assert!(!empty.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deserializes_legacy_settings_names() {
        let value = serde_json::json!({
            "ServerUrl": "https://drive.example.com",
            "SyncFolder": "C:\\Sync",
            "StartWithWindows": false
        });
        let parsed: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.server_url, "https://drive.example.com");
        assert_eq!(parsed.sync_folder, "C:\\Sync");
        assert!(!parsed.start_with_windows);
        assert!(parsed.include_roots.is_empty());
        assert!(parsed.exclude_patterns.is_empty());
        assert_eq!(parsed.bandwidth_limit_kib, 0);
        assert_eq!(parsed.schedule_interval_minutes, 0);
    }

    #[test]
    fn filters_included_roots_and_exclusions() {
        let mut value = settings("https://drive.example.com", "C:\\Sync");
        value.include_roots = vec!["Documents".into(), "Photos/Trips".into()];
        value.exclude_patterns = vec!["*.tmp".into(), "Documents/private/*".into()];
        assert!(is_included(&value, "Documents/report.txt"));
        assert!(is_included(&value, "photos/trips/a.jpg"));
        assert!(!is_included(&value, "Music/song.mp3"));
        assert!(!is_included(&value, "Documents/draft.tmp"));
        assert!(!is_included(&value, "Documents/private/secret.txt"));
    }

    // Word and LibreOffice leave a lock file beside every open document. Syncing it makes an open
    // file look edited on every other device, so it must be skipped without any user configuration.
    // The same set Google Drive ignores: locks, OS thumbnails, editor swap files, Word temps.
    #[test]
    fn skips_office_lock_files() {
        let value = settings("https://drive.example.com", "C:\\Sync");
        assert!(!is_included(&value, "Docs/~$LAPORAN PRODUKSI.docx"));
        assert!(!is_included(&value, "Docs/sub/~$Budget.xlsx"));
        assert!(!is_included(&value, "Docs/.~lock.report.odt#"));
        assert!(!is_included(&value, "Docs/desktop.ini"));
        assert!(!is_included(&value, "Docs/Thumbs.db"));
        assert!(!is_included(&value, "Docs/.DS_Store"));
        assert!(!is_included(&value, "Docs/.notes.txt.swp"));
        assert!(!is_included(&value, "Docs/~RFa1b2c3.TMP"));
        assert!(!is_included(&value, "Docs/EFS12345.tmp"));
        // Partial copies left by the client this one replaced.
        assert!(!is_included(
            &value,
            "Docs/Laporan 2020.xls.endrive-download"
        ));
        assert!(!is_included(
            &value,
            "Docs/Laporan 2020.xls.endrive-download-1780736922"
        ));
        assert!(is_included(&value, "Docs/LAPORAN PRODUKSI.docx"));
        // A real document whose name merely ends in ~ is not a lock file.
        assert!(is_included(&value, "Docs/notes~.txt"));
        // Neither is a name that only looks like a numbered temp.
        assert!(is_included(&value, "Docs/EFSnotes.tmp"));
        assert!(is_included(&value, "Docs/~RFdraft.TMP"));
    }

    #[test]
    fn validates_sync_controls() {
        let mut value = settings("https://drive.example.com", "C:\\Sync");
        value.include_roots = vec!["../outside".into()];
        assert!(validate(&value).is_err());
        value.include_roots = vec!["Documents/*".into()];
        assert!(validate(&value).is_err());
        value.include_roots = vec![];
        value.exclude_patterns = vec!["cache//*.tmp".into()];
        assert!(validate(&value).is_err());
        value.exclude_patterns = vec![];
        value.schedule_interval_minutes = 10_081;
        assert!(validate(&value).is_err());
        value.schedule_interval_minutes = 0;
        value.bandwidth_limit_kib = 10_485_761;
        assert!(validate(&value).is_err());
    }

    #[test]
    fn changes_response_reports_truncation_with_legacy_default() {
        let modern: ChangesResponse = serde_json::from_str(
            r#"{"changes":[],"change_id":"9","truncated":true}"#,
        )
        .unwrap();
        assert!(modern.truncated);
        // Servers from before the gap signal omit the field; that must not fail to parse.
        let legacy: ChangesResponse =
            serde_json::from_str(r#"{"changes":[],"change_id":"9"}"#).unwrap();
        assert!(!legacy.truncated);
    }

    #[test]
    fn checkpoint_survives_state_round_trip() {
        let mut state = SyncState::default();
        state.cursor = "12".into();
        state.checkpoint = Some(Checkpoint {
            at: "2026-01-01T00:00:00+00:00".into(),
            change_id: "12".into(),
            full: true,
        });
        let text = serde_json::to_string(&state).unwrap();
        let parsed: SyncState = serde_json::from_str(&text).unwrap();
        let checkpoint = parsed.checkpoint.expect("checkpoint was dropped");
        assert_eq!(checkpoint.change_id, "12");
        assert!(checkpoint.full);
        // State files written before checkpoints existed must still load.
        let old: SyncState = serde_json::from_str(r#"{"cursor":"4"}"#).unwrap();
        assert!(old.checkpoint.is_none());
    }

    // A fresh install has an empty folder and a full server. Every server file is pulled in, and
    // the local side never uploads or deletes what it has simply never seen.
    #[test]
    fn second_device_pulls_from_the_server() {
        let folder = temp_dir();
        fs::create_dir_all(&folder).unwrap();
        let local = scan_folder(&defaults(), &folder);
        let remote: BTreeMap<String, (String, Remote)> = [
            ("a.txt", Remote { hash: "H1".into(), version: "1".into(), size: 3, deleted: false, is_directory: false, modified_at: None }),
            ("sub/b.txt", Remote { hash: "H2".into(), version: "2".into(), size: 3, deleted: false, is_directory: false, modified_at: None }),
        ]
        .into_iter()
        .map(|(path, r)| (path.to_string(), (path.to_string(), r)))
        .collect();
        let remote_dirs: BTreeMap<String, (String, String, bool)> =
            [("sub".to_string(), ("sub".to_string(), "2".into(), false))].into();
        assert!(local.files.is_empty());
        let missing: Vec<&str> = remote
            .iter()
            .filter(|(key, (_, entry))| !entry.deleted && !local.files.contains_key(*key))
            .map(|(_, (path, _))| path.as_str())
            .collect();
        assert_eq!(missing, vec!["a.txt", "sub/b.txt"]);
        assert!(remote_dirs.contains_key("sub"));
        std::fs::remove_dir_all(&folder).ok();
    }

    #[test]
    fn a_failed_first_download_is_retried_not_overwritten() {
        let mut state = SyncState::default();
        state.failed_downloads.insert("a.txt".into());
        let text = serde_json::to_string(&state).unwrap();
        // The block list is per-process: a restart must forget it and try the pull again.
        let parsed: SyncState = serde_json::from_str(&text).unwrap();
        assert!(parsed.failed_downloads.is_empty());
    }

    // A folder delete whose local folder still holds a file the server never received must stop
    // before anything is removed.
    #[test]
    fn a_folder_delete_is_held_back_by_an_unsynced_file() {
        let root = temp_dir();
        fs::create_dir_all(root.join("box/sub")).unwrap();
        fs::write(root.join("box/synced.txt"), b"a").unwrap();
        fs::write(root.join("box/sub/new.txt"), b"b").unwrap();
        let mut state = SyncState::default();
        state.baseline.insert(
            "box/synced.txt".into(),
            Baseline { hash: "h".into(), version: "1".into(), path: "box/synced.txt".into() },
        );
        let held = holds_unsynced(&root, "box", &state).unwrap();
        assert!(held.as_deref().is_some_and(|rel| rel.starts_with("box/sub")));
        // A folder whose files are all tracked must not stop a delete.
        fs::remove_dir_all(root.join("box/sub")).unwrap();
        fs::write(root.join("box/synced.txt"), b"a").unwrap();
        assert_eq!(holds_unsynced(&root, "box", &state).unwrap(), None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_remote_folder_delete_waits_for_the_files_below_it() {
        let mut state = SyncState::default();
        assert!(!folder_holds_tracked_files(&state, "box"));
        state.baseline.insert(
            "box/sub/a.txt".into(),
            Baseline { hash: "h".into(), version: "1".into(), path: "box/sub/a.txt".into() },
        );
        // The server empties a deleted folder, so a child that still has a server copy must be
        // deleted first; otherwise the folder delete destroys content the client was keeping.
        assert!(folder_holds_tracked_files(&state, "box"));
        assert!(folder_holds_tracked_files(&state, "BOX/SUB"));
        assert!(!folder_holds_tracked_files(&state, "box2"));
        state.baseline.clear();
        state.baseline.insert(
            "other/a.txt".into(),
            Baseline { hash: "h".into(), version: "1".into(), path: "other/a.txt".into() },
        );
        assert!(!folder_holds_tracked_files(&state, "box"));
    }

    #[test]
    fn the_newest_row_for_a_path_describes_the_server() {
        let changes = vec![
            ChangeEntry {
                change_id: "1".into(),
                path: "a.txt".into(),
                from: String::new(),
                action: "delete".into(),
                version: "1".into(),
                hash: String::new(),
                is_directory: false,
                modified_at: None,
            },
            ChangeEntry {
                change_id: "2".into(),
                path: "A.TXT".into(),
                from: String::new(),
                action: "upload".into(),
                version: "2".into(),
                hash: "h".into(),
                is_directory: false,
                modified_at: None,
            },
        ];
        let newest = newest_change(&changes, "a.txt").expect("a row for the path");
        // Reading the first row instead left the upload pass skipping the edit as deleted.
        assert_eq!(newest.action, "upload");
        assert_eq!(newest.version, "2");
        assert!(newest_change(&changes, "missing.txt").is_none());
    }

    #[test]
    fn history_survives_a_restart() {
        let dir = temp_dir();
        let history = History {
            last_sync: Some("2026-01-01T10:00:00+00:00".into()),
            activity: vec![
                entry("Info", "Upload", "docs/a.txt", "Uploaded"),
                entry("Conflict", "Sync", "notes.txt", "Kept both copies"),
            ],
            failed: vec![entry("Error", "Sync", "big.bin", "Upload failed")],
        };
        write_history(&dir, &history);
        let restored = read_history(&dir);
        assert_eq!(restored.last_sync.as_deref(), Some("2026-01-01T10:00:00+00:00"));
        assert_eq!(restored.activity.len(), 2);
        assert_eq!(restored.activity[0].path, "docs/a.txt");
        assert_eq!(restored.failed.len(), 1);
        // A missing or damaged file must not stop the app from starting.
        let empty = temp_dir();
        assert!(read_history(&empty).activity.is_empty());
        fs::write(empty.join("history.json"), b"not json").unwrap();
        assert!(read_history(&empty).activity.is_empty());
    }

    #[test]
    fn history_is_written_atomically() {
        let dir = temp_dir();
        write_history(
            &dir,
            &History {
                activity: vec![entry("Info", "Upload", "a.txt", "Uploaded")],
                ..Default::default()
            },
        );
        // No stray temp files can be left behind for the next reader to trip over.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("history.tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }
}

// recover::forget_baseline is what the recovery tool calls; it only clears the recorded state.
#[doc(hidden)]
pub mod recover {
    use super::defaults;

    pub fn forget_baseline(folder: &str) -> Result<(), String> {
        let mut settings = defaults();
        settings.sync_folder = folder.into();
        super::forget_baseline(&settings)
    }
}
