use chrono::{Local, Utc};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, ETAG, IF_MATCH, IF_NONE_MATCH, RANGE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{Read, Seek, SeekFrom, Write},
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
}

#[derive(Clone, Serialize)]
pub struct Snapshot {
    pub status: String,
    pub running: bool,
    pub last_sync: Option<String>,
    pub settings: Settings,
    pub activity: Vec<Activity>,
    pub failed: Vec<Activity>,
    pub conflicts: Vec<Activity>,
}

#[derive(Clone, Deserialize)]
struct ChangeEntry {
    path: String,
    #[serde(default)]
    from: String,
    action: String,
    version: String,
    #[serde(default)]
    hash: String,
    #[serde(default)]
    is_directory: bool,
}
#[derive(Deserialize)]
struct ChangesResponse {
    changes: Vec<ChangeEntry>,
    change_id: String,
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
#[derive(Clone, Deserialize)]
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
}
#[derive(Deserialize)]
struct Login {
    token: String,
}

#[derive(Deserialize)]
struct ServerConfig {
    #[serde(default = "auth_default")]
    auth_enabled: bool,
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
fn login(client: &Client, server_url: &str, password: &str) -> Result<String, String> {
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

pub struct Runtime {
    pub snapshot: Snapshot,
    pub password: String,
    pub generation: u64,
}

pub type Shared = Arc<Mutex<Runtime>>;

fn default_server() -> String {
    "http://localhost:1325".into()
}
fn default_folder() -> String {
    dirs::home_dir()
        .unwrap_or_default()
        .join("NoDrive")
        .display()
        .to_string()
}
fn yes() -> bool {
    true
}
fn app_dir() -> PathBuf {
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
    }
}

// is_new_binding reports whether this server/folder pair has never completed a cycle, which is
// what makes the empty-folder requirement apply only to a first bind.
pub fn is_new_binding(settings: &Settings) -> bool {
    !profile(settings).join("sync-state.json").exists()
}

// ensure_empty_folder rejects a first bind onto a populated folder. A missing folder is fine
// because it is created on the first cycle. Partial-download leftovers are ignored.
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
        return Err(
            "The sync folder must be empty the first time it is linked. Choose an empty folder."
                .into(),
        );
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
    if let Ok(entry) = keyring::Entry::new("NoDrive", "sync-password") {
        match entry.delete_credential() {
            Ok(_) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

pub fn load() -> Runtime {
    let settings = fs::read(settings_path())
        .ok()
        .and_then(|x| serde_json::from_slice(&x).ok())
        .unwrap_or_else(defaults);
    let password = keyring::Entry::new("NoDrive", "sync-password")
        .ok()
        .and_then(|x| x.get_password().ok())
        .unwrap_or_default();
    let running = !password.is_empty();
    Runtime {
        snapshot: Snapshot {
            status: if running { "Syncing" } else { "Paused" }.into(),
            running,
            last_sync: None,
            settings,
            activity: vec![],
            failed: vec![],
            conflicts: vec![],
        },
        password,
        generation: 0,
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
        keyring::Entry::new("NoDrive", "sync-password")
            .map_err(|e| e.to_string())?
            .set_password(password)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn is_auth_error(message: &str) -> bool {
    message.starts_with("login failed") || message.starts_with("login temporarily blocked")
}

pub const ACTIVITY_CAP: usize = 200;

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
    }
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
    snapshot.activity.retain(|x| x.active);
    snapshot.failed.clear();
}

fn deleted_on_server(changes: &[ChangeEntry], key: &str) -> bool {
    changes
        .iter()
        .any(|c| c.path.to_lowercase() == key && c.action == "delete")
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
        if level == "Error" {
            upsert(&mut rt.snapshot.failed, item.clone(), 100);
        }
        if category == "Conflict" {
            upsert(&mut rt.snapshot.conflicts, item.clone(), 100);
        }
        let _ = append_log(&item);
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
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

fn hash(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut b = [0; 131072];
    loop {
        let n = f.read(&mut b).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn profile(settings: &Settings) -> PathBuf {
    let root = fs::canonicalize(&settings.sync_folder)
        .unwrap_or_else(|_| PathBuf::from(&settings.sync_folder));
    let mut h = Sha256::new();
    h.update(format!(
        "{}/\n{}",
        settings.server_url.trim_end_matches('/').to_lowercase(),
        root.display().to_string().to_uppercase()
    ));
    app_dir()
        .join("profiles")
        .join(&hex::encode(h.finalize())[..24])
}

fn load_state(settings: &Settings) -> Result<SyncState, String> {
    let path = profile(settings).join("sync-state.json");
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

fn safe(root: &Path, rel: &str) -> Result<PathBuf, String> {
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

fn is_included(settings: &Settings, path: &str) -> bool {
    let path = normalized_rule(path);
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

fn endpoint(base: &str, path: &str) -> String {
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

pub fn test_url(server_url: &str, password: &str) -> Result<(), String> {
    let settings = Settings {
        server_url: server_url.trim_end_matches('/').to_string(),
        sync_folder: default_folder(),
        start_with_windows: false,
        include_roots: vec![],
        exclude_patterns: vec![],
        bandwidth_limit_kib: 0,
        schedule_interval_minutes: 0,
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
    let state = load_state(&settings)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let do_full = state.cursor.is_empty() || state.last_full_sync_secs == 0
        || now.saturating_sub(state.last_full_sync_secs) >= 1800;
    if do_full {
        full_reconcile(&client, &auth, &settings, &root, shared, app)
    } else {
        incremental_reconcile(&client, &auth, &settings, &root, state, shared, app)
    }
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
    let mut local_dirs = BTreeMap::new();
    let mut local = BTreeMap::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .skip(1)
    {
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| String::from("File is outside the sync folder."))?
            .to_string_lossy()
            .replace('\\', "/");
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
        if entry.file_type().is_dir() {
            local_dirs.insert(rel.to_lowercase(), rel);
        } else if entry.file_type().is_file() {
            local.insert(rel.to_lowercase(), (rel, hash(entry.path())?));
        }
    }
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
    let mut state = load_state(settings)?;
    let keys: BTreeMap<String, ()> = local
        .keys()
        .chain(remote.keys())
        .chain(state.baseline.keys())
        .filter(|path| is_included(settings, path))
        .map(|x| (x.clone(), ()))
        .collect();
    for key in keys.keys() {
        let l = local.get(key).cloned();
        let r = remote.get(key).cloned();
        let b = state.baseline.get(key).cloned();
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
            (None, Some((p, h)), None, _, _) => upload(
                client, auth, settings, root, &p, &h, None, &mut state, key, shared, app,
                &limiter,
            )?,
            (None, Some((p, h)), Some((_, r)), _, _) if r.deleted => upload(
                client, auth, settings, root, &p, &h, Some(&r.version), &mut state, key, shared,
                app, &limiter,
            )?,
            (None, None, Some((p, r)), _, _) if !r.deleted => download(
                client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
            )?,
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
            (None, Some((p, _)), Some((_, r)), _, _) if !r.deleted => {
                conflict(root, &p, shared, app)?;
                download(
                    client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
                )?;
            }
            (Some(_), Some((p, h)), Some((rp, r)), true, false) if !r.deleted => {
                if let Err(error) = upload(
                    client, auth, settings, root, &p, &h, Some(&r.version), &mut state, key, shared,
                    app, &limiter,
                ) {
                    if !is_precondition_failed(&error) {
                        return Err(error);
                    }
                    conflict(root, &p, shared, app)?;
                    download(
                        client, auth, settings, root, &rp, &r, &mut state, key, shared, app, &limiter,
                    )?;
                }
            },
            (Some(_), None, Some((p, r)), true, false) if !r.deleted => delete_remote(
                client, auth, settings, &p, &r, &mut state, key, shared, app,
            )?,
            (Some(_), _, Some((p, r)), false, true) if !r.deleted => download(
                client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
            )?,
            (Some(_), Some((p, _)), Some((_, r)), true, true) if !r.deleted => {
                conflict(root, &p, shared, app)?;
                download(
                    client, auth, settings, root, &p, &r, &mut state, key, shared, app, &limiter,
                )?;
            }
            (Some(_), Some((p, _)), Some((_, r)), true, true) if r.deleted => {
                conflict(root, &p, shared, app)?;
                state.baseline.remove(key);
            }
            (Some(_), Some((p, _)), None, true, true) => {
                conflict(root, &p, shared, app)?;
                state.baseline.remove(key);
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
                if let Some((p, _)) = local.get(key) {
                    fs::remove_file(safe(root, p)?).map_err(|e| e.to_string())?;
                    push(shared, app, "Info", "Delete", p, "Deleted locally");
                }
                state.baseline.remove(key);
            }
            _ => {}
        }
        save_state(settings, &state)?;
    }
    sync_directories(
        client, auth, settings, root, &local_dirs, &remote_dirs, &mut state, shared, app,
    )?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    state.cursor = manifest.change_id;
    state.last_full_sync_secs = now;
    save_state(settings, &state)?;
    if let Ok(mut rt) = shared.lock() {
        rt.snapshot.activity.retain(|x| !x.active);
        rt.snapshot.last_sync = Some(Local::now().to_rfc3339());
        rt.snapshot.status = "Up to date".into();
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
) -> Result<(), String> {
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
    for ch in &changes_resp.changes {
        if !is_included(settings, &ch.path) {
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
                    let remote = Remote {
                        version: ch.version.clone(),
                        hash: ch.hash.clone(),
                        size: -1,
                        deleted: false,
                        is_directory: false,
                    };
                    download(client, auth, settings, root, &ch.path, &remote, &mut state, &ch.path.to_lowercase(), shared, app, &limiter)?;
                }
            }
            "delete" => {
                if ch.is_directory {
                    let local_path = safe(root, &ch.path)?;
                    if remove_dir_if_empty(&local_path) {
                        push(shared, app, "Info", "Delete", &ch.path, "Deleted locally");
                    }
                    state.directories.remove(&ch.path.to_lowercase());
                } else {
                    let local_path = safe(root, &ch.path)?;
                    let existed = local_path.exists();
                    if existed {
                        fs::remove_file(&local_path).map_err(|e| e.to_string())?;
                    }
                    // Drop the baseline entry even when the file was already absent, otherwise
                    // the next cycle reads it as a local deletion and issues a doomed DELETE.
                    state.baseline.remove(&ch.path.to_lowercase());
                    if existed {
                        push(shared, app, "Info", "Delete", &ch.path, "Deleted locally");
                    }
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
                        fs::rename(&old, &new).map_err(|e| e.to_string())?;
                        push(shared, app, "Info", "Rename", &ch.path, "Renamed locally");
                    }
                }
                if ch.is_directory {
                    state.directories.insert(key, ch.version.clone());
                } else if let Some(b) = state.baseline.get_mut(&key) {
                    b.version = ch.version.clone();
                    b.path = ch.path.clone();
                }
            }
            _ => {}
        }
        save_state(settings, &state)?;
    }
    // Upload side: scan local files that differ from baseline
    let mut local = BTreeMap::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .skip(1)
    {
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| String::from("File is outside the sync folder."))?
            .to_string_lossy()
            .replace('\\', "/");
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
        if entry.file_type().is_file() {
            let key = rel.to_lowercase();
            local.insert(key, (rel, hash(entry.path())?));
        }
    }
    for (key, (p, h)) in &local {
        let b = state.baseline.get(key);
        let r_opt = changes_resp.changes.iter().find(|c| c.path.to_lowercase() == *key);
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
            let version = r_opt.map(|c| c.version.as_str());
            if let Err(error) = upload(client, auth, settings, root, p, h, version, &mut state, key, shared, app, &limiter) {
                if !is_precondition_failed(&error) {
                    return Err(error);
                }
                if let Some(r) = r_opt {
                    conflict(root, p, shared, app)?;
                    let remote = Remote {
                        version: r.version.clone(),
                        hash: r.hash.clone(),
                        size: -1,
                        deleted: false,
                        is_directory: r.is_directory,
                    };
                    download(client, auth, settings, root, &r.path, &remote, &mut state, key, shared, app, &limiter)?;
                }
            }
        }
    }
    // Detect locally deleted files
    let to_remove: Vec<String> = state.baseline.keys()
        .filter(|k| !local.contains_key(*k) && is_included(settings, k))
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
                    let remote = Remote {
                        version: b.version.clone(),
                        hash: String::new(),
                        size: -1,
                        deleted: false,
                        is_directory: false,
                    };
                    delete_remote(client, auth, settings, &path, &remote, &mut state, &key, shared, app)?;
                }
            }
        }
        state.baseline.remove(&key);
        save_state(settings, &state)?;
    }
    state.cursor = changes_resp.change_id;
    save_state(settings, &state)?;
    if let Ok(mut rt) = shared.lock() {
        rt.snapshot.activity.retain(|x| !x.active);
        rt.snapshot.last_sync = Some(Local::now().to_rfc3339());
        rt.snapshot.status = "Up to date".into();
        let _ = app.emit("state-changed", rt.snapshot.clone());
    }
    Ok(())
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
                        push(shared, app, "Info", "Rename", local_path, "Folder renamed remotely");
                    }
                    None => {
                        let source = safe(root, local_path)?;
                        let target = safe(root, remote_path)?;
                        if source.is_dir() && source != target && !target.exists() {
                            fs::rename(&source, &target).map_err(|e| e.to_string())?;
                        }
                        state.directories.insert(key.clone(), version.clone());
                        push(shared, app, "Info", "Rename", remote_path, "Adopted server spelling");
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

fn upload(
    c: &Client,
    a: &str,
    s: &Settings,
    root: &Path,
    p: &str,
    h: &str,
    v: Option<&str>,
    st: &mut SyncState,
    k: &str,
    shared: &Shared,
    app: &AppHandle,
    limiter: &Arc<BandwidthLimiter>,
) -> Result<(), String> {
    let path = safe(root, p)?;
    let size = fs::metadata(&path).map_err(|e| e.to_string())?.len();
    let mut body = serde_json::json!({"path": p, "size": size, "hash": h});
    if let Some(version) = v {
        body["version"] = version.into();
    }
    if size == 0 {
        let uploaded = upload_legacy(
            c,
            a,
            s,
            &path,
            p,
            v,
            limiter,
            Reporter::new(shared, app, "Upload", p, 0, Some(0)),
        )?;
        let stored = server_path(&uploaded.path, p);
        st.baseline.insert(
            k.into(),
            Baseline {
                hash: uploaded.hash,
                version: uploaded.version,
                path: stored,
            },
        );
        push(shared, app, "Info", "Upload", p, "Uploaded");
        return Ok(());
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
            &path,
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
        upload_resumable(c, a, s, &path, &session, v, limiter, reporter)?
    };
    if !uploaded.hash.eq_ignore_ascii_case(h) {
        return Err(format!("Server hash mismatch: {p}"));
    }
    let stored = server_path(&uploaded.path, p);
    st.baseline.insert(
        k.into(),
        Baseline {
            hash: uploaded.hash,
            version: uploaded.version,
            path: stored,
        },
    );
    push(shared, app, "Info", "Upload", p, "Uploaded");
    Ok(())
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

fn upload_legacy(
    c: &Client,
    a: &str,
    s: &Settings,
    path: &Path,
    p: &str,
    v: Option<&str>,
    limiter: &Arc<BandwidthLimiter>,
    reporter: Reporter,
) -> Result<Upload, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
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
    path: &Path,
    session: &UploadSession,
    version: Option<&str>,
    limiter: &Arc<BandwidthLimiter>,
    mut reporter: Reporter,
) -> Result<Upload, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if session.offset > size {
        return Err("Upload offset exceeds file size".into());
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
    let target = safe(root, p)?;
    fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
    let part = part_path(&target);
    let mut offset = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if offset > r.size.max(0) as u64
        || (offset == r.size.max(0) as u64
            && offset > 0
            && !hash(&part)?.eq_ignore_ascii_case(&r.hash))
    {
        fs::remove_file(&part).map_err(|e| e.to_string())?;
        offset = 0;
    }
    if offset > 0 && offset == r.size.max(0) as u64 {
        fs::rename(&part, &target).map_err(|e| e.to_string())?;
        st.baseline.insert(
            k.into(),
            Baseline {
                hash: r.hash.clone(),
                version: r.version.clone(),
                path: p.into(),
            },
        );
        push(shared, app, "Info", "Download", p, "Downloaded");
        return Ok(());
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
    response = response.error_for_status().map_err(|e| e.to_string())?;
    if response.headers().get(ETAG).and_then(|x| x.to_str().ok())
        != Some(&format!("\"{}\"", r.version))
    {
        return Err(format!("ETag mismatch: {p}"));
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
    if r.size >= 0 && fs::metadata(&part).map_err(|e| e.to_string())?.len() != r.size as u64 {
        return Err(format!("Size mismatch: {p}"));
    }
    let actual = hash(&part)?;
    if !actual.eq_ignore_ascii_case(&r.hash) {
        return Err(format!("Hash mismatch: {p}"));
    }
    if target.exists() {
        fs::remove_file(&target).map_err(|e| e.to_string())?;
    }
    fs::rename(part, target).map_err(|e| e.to_string())?;
    st.baseline.insert(
        k.into(),
        Baseline {
            hash: actual,
            version: r.version.clone(),
            path: p.into(),
        },
    );
    push(shared, app, "Info", "Download", p, "Downloaded");
    Ok(())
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
        adopt_server_spelling(root, from, to, hash, version, st, k, shared, app)?;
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
    push(shared, app, "Info", "Rename", &path, "Renamed remotely");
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
    shared: &Shared,
    app: &AppHandle,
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
    push(shared, app, "Info", "Rename", remote_path, "Adopted server spelling");
    Ok(())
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
fn conflict(root: &Path, p: &str, shared: &Shared, app: &AppHandle) -> Result<(), String> {
    let source = safe(root, p)?;
    if !source.exists() {
        return Ok(());
    }
    let stem = source
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("file");
    let ext = source
        .extension()
        .and_then(|x| x.to_str())
        .map(|x| format!(".{x}"))
        .unwrap_or_default();
    let parent = source.parent().unwrap();
    let machine = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "device".into());
    for i in 0..1000 {
        let n = if i == 0 { "".into() } else { format!("-{i}") };
        let target = parent.join(format!(
            "{stem} (conflict {machine} {}{n}){ext}",
            Utc::now().format("%Y%m%d-%H%M%S")
        ));
        if !target.exists() {
            fs::rename(&source, &target).map_err(|e| e.to_string())?;
            push(
                shared,
                app,
                "Warning",
                "Conflict",
                p,
                format!(
                    "Conflict preserved as {}",
                    target.file_name().unwrap().to_string_lossy()
                ),
            );
            return Ok(());
        }
    }
    Err("Cannot allocate conflict filename".into())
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
    fn clearing_history_keeps_running_transfers() {
        let mut snapshot = load().snapshot;
        let mut running = entry("Info", "Download", "big.bin", "big.bin");
        running.active = true;
        snapshot.activity.push(running);
        snapshot.activity.push(entry("Info", "Upload", "done.txt", "Uploaded"));
        snapshot.failed.push(entry("Error", "Sync", "", "boom"));
        clear_history(&mut snapshot);
        assert_eq!(snapshot.activity.len(), 1);
        assert_eq!(snapshot.activity[0].path, "big.bin");
        assert!(snapshot.failed.is_empty());
    }

    fn change(path: &str, action: &str) -> ChangeEntry {
        ChangeEntry {
            path: path.into(),
            from: String::new(),
            action: action.into(),
            version: "9".into(),
            hash: String::new(),
            is_directory: false,
        }
    }

    fn baseline(hash: &str, version: &str, path: &str) -> Baseline {
        Baseline { hash: hash.into(), version: version.into(), path: path.into() }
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
        };
        assert!(better_remote(&remote("5", false), &remote("9", true)));
        assert!(!better_remote(&remote("9", true), &remote("5", false)));
        assert!(better_remote(&remote("9", false), &remote("5", false)));
        assert!(!better_remote(&remote("5", false), &remote("9", false)));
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
    fn defaults_pass_validation_except_for_the_local_url() {
        let d = defaults();
        assert!(!d.sync_folder.is_empty());
        assert!(d.include_roots.is_empty());
        assert!(d.exclude_patterns.is_empty());
        assert_eq!(d.bandwidth_limit_kib, 0);
        assert_eq!(d.schedule_interval_minutes, 0);
        assert!(validate(&d).is_ok());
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
}
