//! Bundled Craft editors (GridCraft, WordCraft, DeckCraft). The web builds are 37-70 MB of wasm, too
//! big to pin in the repository and too big to copy into `WEB_DIR` on a hardened deployment, so the
//! server installs them from their upstream release into `STATE_DIR/office` and serves them from
//! there. A copy already vendored in `WEB_DIR/office` still wins, so both layouts work.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, Request};
use axum::response::Response;
use serde_json::json;

use crate::http::error_json;
use crate::http_ext::read_json;
use crate::paths::path_name;
use crate::server::AppState;

const CRAFT_MAX_BYTES: u64 = 512 << 20;

/// One pinned editor build. Public so a test can name an app without going through the catalog.
pub struct CraftApp {
    pub app: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
}

/// Pinned upstream artefacts. The checksum is the release asset's own hash, so a tampered or
/// truncated download is rejected before anything is unpacked.
const CATALOG: &[CraftApp] = &[
    CraftApp {
        app: "wordcraft",
        name: "WordCraft",
        version: "0.19.1",
        url: "https://github.com/storytold/wordcraft/releases/download/v0.19.1/wordcraft-web-0.19.1.zip",
        sha256: "4124c4979e85619f00c12129b87164c841befeffafd752ab07cfe6ddc02a051a",
    },
    CraftApp {
        app: "deckcraft",
        name: "DeckCraft",
        version: "0.20.0",
        url: "https://github.com/storytold/deckcraft/releases/download/v0.20.0/deckcraft-web-0.20.0.zip",
        sha256: "43df09982a8472b7abf3519b9018c049f3b5024e77f7983ed7fd9644860e0551",
    },
    CraftApp {
        app: "gridcraft",
        name: "GridCraft",
        version: "0.20.0",
        url: "https://github.com/storytold/gridcraft/releases/download/v0.20.0/gridcraft-web-0.20.0.zip",
        sha256: "0ae1cc078775c692fcdb1f034367024d56f41cd143d9e47086f1b63796f07e4e",
    },
];

pub fn craft_for(app: &str) -> Option<&'static CraftApp> {
    CATALOG.iter().find(|c| c.app == app)
}

impl CraftApp {
    /// Release archives wrap everything in one top folder; this is its name.
    fn zip_root(&self) -> String {
        format!("{}-web-{}/", self.app, self.version)
    }
}

/// Every candidate directory, vendored first.
fn candidate_dirs(state: &AppState, app: &str) -> [PathBuf; 2] {
    [
        Path::new(&state.cfg.web_dir).join("office").join(app),
        state.state_dir.join("office").join(app),
    ]
}

fn installed_dir(state: &AppState, app: &str) -> Option<PathBuf> {
    candidate_dirs(state, app)
        .into_iter()
        .find(|dir| dir.join("index.html").is_file())
}

/// Settings data: ready or not, where it lives, and which version.
pub fn craft_status(state: &AppState) -> Vec<serde_json::Value> {
    CATALOG
        .iter()
        .map(|c| {
            let dir = installed_dir(state, c.app);
            let mut entry = json!({
                "app": c.app,
                "name": c.name,
                "available_version": c.version,
                "installed": dir.is_some(),
            });
            if let Some(dir) = &dir {
                let marker = read_marker(dir);
                entry["location"] = json!(dir.to_string_lossy());
                entry["version"] = json!(marker.0);
                entry["installed_at"] = json!(marker.1);
                entry["vendored"] = json!(dir == &candidate_dirs(state, c.app)[0]);
            }
            entry
        })
        .collect()
}

pub fn read_marker(dir: &Path) -> (String, String) {
    #[derive(serde::Deserialize)]
    struct Marker {
        #[serde(default)]
        version: String,
        #[serde(default)]
        installed_at: String,
    }
    match std::fs::read(dir.join("nodrive-craft.json")) {
        Ok(bytes) => match serde_json::from_slice::<Marker>(&bytes) {
            Ok(m) => (m.version, m.installed_at),
            Err(_) => (String::new(), String::new()),
        },
        Err(_) => (String::new(), String::new()),
    }
}

pub async fn editors(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != axum::http::Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    crate::http::write_json(
        200,
        &json!({
            "editors": craft_status(state),
            "state_dir": state.state_dir.to_string_lossy(),
        }),
    )
}

async fn requested_app(req: Request<Body>) -> Result<&'static CraftApp, Response> {
    #[derive(serde::Deserialize)]
    struct In {
        #[serde(default)]
        app: String,
    }
    let Ok(input) = read_json::<In>(req, 1 << 16).await else {
        return Err(error_json(400, "invalid_json", "request must be JSON"));
    };
    match craft_for(&input.app) {
        Some(c) => Ok(c),
        None => Err(error_json(
            400,
            "unknown_app",
            "app must be gridcraft, wordcraft or deckcraft",
        )),
    }
}

pub async fn install(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != axum::http::Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    let craft = match requested_app(req).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Some(dir) = installed_dir(state, craft.app) {
        return crate::http::write_json(
            200,
            &json!({
                "status": "already_installed",
                "location": dir.to_string_lossy(),
                "editors": craft_status(state),
            }),
        );
    }
    // One install at a time: two concurrent extractions into the same target would race.
    let Ok(_guard) = state.craft_install.try_lock() else {
        return error_json(409, "busy", "another editor is installing right now");
    };
    let outcome = {
        let state_dir = state.state_dir.clone();
        let craft = craft.app.to_string();
        tokio::task::spawn_blocking(move || install_craft(&state_dir, &craft))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
    };
    match outcome {
        Ok(()) => crate::http::write_json(
            200,
            &json!({
                "status": "installed",
                "location": installed_dir(state, craft.app).map(|d| d.to_string_lossy().into_owned()),
                "editors": craft_status(state),
            }),
        ),
        Err(message) => error_json(502, "install_failed", &message),
    }
}

/// Delete every copy, so Settings can go back to "Install" and a later install starts clean. A failed
/// removal is reported: the caller must never be told the editor is gone while files remain.
pub async fn uninstall(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != axum::http::Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    let craft = match requested_app(req).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Ok(_guard) = state.craft_install.try_lock() else {
        return error_json(409, "busy", "an editor is being installed or removed right now");
    };
    let mut removed = Vec::new();
    for dir in candidate_dirs(state, craft.app) {
        if std::fs::symlink_metadata(&dir).is_err() {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            return error_json(
                502,
                "uninstall_failed",
                &format!("cannot remove {}: {e}", dir.display()),
            );
        }
        removed.push(dir.to_string_lossy().into_owned());
    }
    if removed.is_empty() {
        return crate::http::write_json(
            200,
            &json!({"status": "not_installed", "editors": craft_status(state)}),
        );
    }
    crate::http::write_json(
        200,
        &json!({"status": "uninstalled", "removed": removed, "editors": craft_status(state)}),
    )
}

pub fn install_craft(state_dir: &Path, app: &str) -> Result<(), String> {
    let Some(craft) = craft_for(app) else {
        return Err("unknown app".into());
    };
    let base = state_dir.join("office");
    std::fs::create_dir_all(&base)
        .map_err(|e| format!("cannot create {}: {e}", base.display()))?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30 * 60))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(craft.url)
        .send()
        .map_err(|e| format!("download failed: {e}"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("download failed: HTTP {}", response.status().as_u16()));
    }
    let zip_path = base.join(format!("{}-{}.zip", craft.app, crate::auth::new_session_id()));
    let mut file = std::fs::File::create(&zip_path).map_err(|e| format!("cannot stage download: {e}"))?;
    let written = copy_capped(response, &mut file, CRAFT_MAX_BYTES)
        .map_err(|e| format!("download failed: {e}"))?;
    drop(file);
    if written > CRAFT_MAX_BYTES {
        let _ = std::fs::remove_file(&zip_path);
        return Err("download exceeded the size limit".into());
    }
    let got = crate::server::file_hash(&zip_path);
    if !got.eq_ignore_ascii_case(craft.sha256) {
        let _ = std::fs::remove_file(&zip_path);
        return Err(format!("checksum mismatch: got {got}"));
    }
    extract_craft(&zip_path, &base.join(craft.app), craft)
}

/// Stream the response body into `file`, refusing to go past the cap.
fn copy_capped(
    mut response: reqwest::blocking::Response,
    file: &mut std::fs::File,
    cap: u64,
) -> std::io::Result<u64> {
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = response.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > cap {
            return Ok(total);
        }
        file.write_all(&buf[..n])?;
    }
    file.flush()?;
    Ok(total)
}

/// Unpack beside the target and only swap it in once every member is written, so a failed install
/// never leaves a half-served editor behind.
pub fn extract_craft(zip_path: &Path, target: &Path, craft: &CraftApp) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("archive is unreadable: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("archive is unreadable: {e}"))?;
    let parent = target.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let staging = parent.join(format!("{}-staging-{}", craft.app, crate::auth::new_session_id()));
    std::fs::create_dir_all(&staging).map_err(|e| format!("cannot create staging directory: {e}"))?;
    let root = craft.zip_root();
    let mut total: u64 = 0;
    let result = (|| -> Result<(), String> {
        for i in 0..archive.len() {
            let mut member = archive.by_index(i).map_err(|e| e.to_string())?;
            let raw = member.name().replace('\\', "/");
            if raw.contains("..") {
                return Err("archive contains an unsafe path".into());
            }
            let cleaned = format!("/{}", raw.trim_start_matches('/'));
            let rel = cleaned
                .trim_start_matches('/')
                .strip_prefix(root.trim_end_matches('/'))
                .unwrap_or("")
                .trim_start_matches('/')
                .to_string();
            // The archive also carries a bare entry for the wrapper folder; it must not become a
            // stray directory beside the served files.
            if rel.is_empty() || rel == root.trim_end_matches('/') {
                continue;
            }
            let destination = staging.join(&rel);
            if !destination.starts_with(&staging) {
                return Err("archive escapes the install directory".into());
            }
            if member.is_dir() {
                std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
                continue;
            }
            total += member.size();
            if total > CRAFT_MAX_BYTES {
                return Err("archive expands past the size limit".into());
            }
            if let Some(dir) = destination.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            let mut out = std::fs::File::create(&destination).map_err(|e| e.to_string())?;
            std::io::copy(&mut member, &mut out).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
        if !staging.join("index.html").is_file() {
            return Err("archive has no index.html".into());
        }
        let marker = json!({
            "version": craft.version,
            "installed_at": crate::server::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        });
        std::fs::write(
            staging.join("nodrive-craft.json"),
            serde_json::to_vec(&marker).unwrap_or_default(),
        )
        .map_err(|e| e.to_string())?;
        if target.exists() {
            std::fs::remove_dir_all(target).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&staging, target).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    let _ = std::fs::remove_file(zip_path);
    result
}

/// Which apps are installed, for the capability flags in `/api/config`.
pub fn craft_apps(state: &AppState) -> std::collections::HashMap<String, bool> {
    CATALOG
        .iter()
        .map(|c| (c.app.to_string(), installed_dir(state, c.app).is_some()))
        .collect()
}

/// `/office/<app>/...`. The hashed `.js`/`.wasm` names may be cached forever; `index.html` is
/// revalidated so an upgrade is picked up.
pub async fn craft_assets(state: &AppState, req: Request<Body>, path: &str) -> Response {
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        return crate::http::error_json(405, "method_not_allowed", "GET required");
    }
    let clean = clean_url_path(path);
    let rest = clean.trim_start_matches('/');
    let rest = rest.strip_prefix("office").unwrap_or(rest).trim_start_matches('/');
    let (app, rel) = match rest.split_once('/') {
        Some((app, rel)) => (app, rel.to_string()),
        None => (rest, String::new()),
    };
    if craft_for(app).is_none() {
        return error_json(404, "not_found", "not found");
    }
    let Some(dir) = installed_dir(state, app) else {
        return error_json(404, "not_found", "editor is not installed");
    };
    if !path.ends_with('/') && rel.is_empty() {
        // The page loads its assets through relative URLs, so it needs the trailing slash.
        let mut resp = Response::builder()
            .status(301)
            .header(header::LOCATION, format!("/office/{app}/"))
            .body(Body::empty())
            .unwrap();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
        return resp;
    }
    let rel = if rel.is_empty() { "index.html".to_string() } else { rel };
    let Some(file) = resolve(&dir, &rel) else {
        return error_json(404, "not_found", "not found");
    };
    let mut extra = axum::http::HeaderMap::new();
    match path_name(&rel).rsplit_once('.').map(|(_, e)| e.to_lowercase()).as_deref() {
        Some("wasm") => {
            extra.insert(header::CONTENT_TYPE, "application/wasm".parse().unwrap());
            extra.insert(
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable".parse().unwrap(),
            );
        }
        Some("js") => {
            extra.insert(
                header::CONTENT_TYPE,
                "text/javascript; charset=utf-8".parse().unwrap(),
            );
            extra.insert(
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable".parse().unwrap(),
            );
        }
        Some("html") => {
            extra.insert(
                header::CONTENT_TYPE,
                "text/html; charset=utf-8".parse().unwrap(),
            );
            extra.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
        }
        _ => {}
    }
    crate::http_ext::serve_file(req.method(), req.headers(), &file, extra).await
}

fn clean_url_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

fn resolve(dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut out = dir.to_path_buf();
    for part in relative.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        out.push(part);
    }
    if !std::fs::metadata(&out).ok()?.is_file() {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_pins_every_app() {
        for app in ["gridcraft", "wordcraft", "deckcraft"] {
            let c = craft_for(app).expect("catalog entry");
            assert_eq!(c.sha256.len(), 64);
            assert!(c.url.ends_with(&format!("{}-web-{}.zip", c.app, c.version)));
        }
        assert!(craft_for("nope").is_none());
    }

    #[test]
    fn archive_paths_cannot_escape_the_install_dir() {
        let dir = Path::new("/tmp/office/gridcraft");
        assert!(resolve(dir, "../secret").is_none());
        assert!(resolve(dir, "a/../../secret").is_none());
    }
}
