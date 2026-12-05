//! Share links. A share is a token in `state.json` pointing at one path, with an expiry, an optional
//! password and an optional download cap. Every failure mode — unknown, expired, exhausted, wrong
//! password, file deleted — answers the same 404, so the response cannot be used to probe for a
//! token's existence.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use chrono::Duration;
use serde_json::json;

use crate::auth;
use crate::config::SHARE_PASSWORD_LIMIT;
use crate::http::error_json;
use crate::http_ext::{content_length, header_str, query_value, read_json};
use crate::paths::{clean_path, path_name};
use crate::server::{now, AppState, RateState};
use crate::state::Share;
use std::time::{Duration as StdDuration, Instant};

pub async fn shares(state: &AppState, req: Request<Body>) -> Response {
    match *req.method() {
        Method::GET => {
            let meta = state.meta.lock().unwrap();
            let shares: Vec<_> = meta
                .shares
                .values()
                .map(|sh| {
                    json!({
                        "token": sh.token,
                        "url": format!("/s/{}", sh.token),
                        "path": sh.path,
                        "expires_at": sh.expires_at,
                        "max_downloads": sh.max_downloads,
                        "downloads": sh.downloads,
                        "password_protected": !sh.password_hash.is_empty(),
                    })
                })
                .collect();
            crate::http::write_json(200, &json!({"shares": shares}))
        }
        Method::POST => {
            #[derive(serde::Deserialize)]
            struct In {
                #[serde(default)]
                path: String,
                #[serde(default)]
                expires_in: i64,
                #[serde(default)]
                expires_hours: i64,
                #[serde(default)]
                password: String,
                #[serde(default)]
                max_downloads: i32,
            }
            let Ok(input) = read_json::<In>(req, 1 << 20).await else {
                return error_json(400, "invalid_json", "invalid share request");
            };
            if input.max_downloads < 0 {
                return error_json(400, "invalid_json", "invalid share request");
            }
            let expires_in = if input.expires_in > 0 {
                input.expires_in
            } else {
                input.expires_hours * 3600
            };
            if expires_in <= 0 {
                return error_json(400, "invalid_json", "positive expiration required");
            }
            let Ok(path) = clean_path(&input.path) else {
                return error_json(404, "not_found", "file not found");
            };
            let mut meta = state.meta.lock().unwrap();
            let live = meta.files.get(&path).map(|s| !s.deleted).unwrap_or(false);
            if !live {
                return error_json(404, "not_found", "file not found");
            }
            let token = auth::new_share_link_token();
            let mut sh = Share {
                token: token.clone(),
                path: path.clone(),
                expires_at: now() + Duration::seconds(expires_in),
                password_salt: String::new(),
                password_hash: String::new(),
                max_downloads: input.max_downloads,
                downloads: 0,
            };
            if !input.password.is_empty() {
                sh.password_salt = auth::new_share_token();
                // The salt the verifier needs is 16 raw bytes; the stored form is base64url of them.
                let raw = base64::Engine::decode(
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                    &sh.password_salt,
                )
                .unwrap_or_default();
                let salt = base64::Engine::encode(
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                    &raw[..raw.len().min(16)],
                );
                sh.password_salt = salt.clone();
                sh.password_hash = auth::share_password(&input.password, &salt);
            }
            meta.shares.insert(token.clone(), sh.clone());
            match state.save_locked(&mut meta) {
                Ok(()) => crate::http::write_json(
                    201,
                    &json!({
                        "token": sh.token,
                        "url": format!("/s/{}", sh.token),
                        "path": sh.path,
                        "expires_at": sh.expires_at,
                        "max_downloads": sh.max_downloads,
                    }),
                ),
                Err(e) => error_json(500, "storage_error", &format!("cannot persist share: {e}")),
            }
        }
        Method::DELETE => {
            let token = query_value(req.uri().query(), "token");
            let mut meta = state.meta.lock().unwrap();
            let known = meta.shares.remove(&token).is_some();
            let saved = state.save_locked(&mut meta);
            if !known {
                return error_json(404, "not_found", "share not found");
            }
            match saved {
                Ok(()) => crate::http::write_json(200, &json!({"success": true})),
                Err(e) => error_json(500, "storage_error", &format!("cannot persist state: {e}")),
            }
        }
        _ => error_json(405, "method_not_allowed", "GET, POST, or DELETE required"),
    }
}

/// `GET /api/public/share/<token>`, unauthenticated, served with the same range support a normal
/// download has.
pub async fn public_share(state: &AppState, req: Request<Body>, token: &str) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let mut password = header_str(req.headers(), "x-share-password");
    if password.is_empty() {
        password = query_value(req.uri().query(), "password");
    }
    // Everything that touches the metadata happens under the lock; the download is streamed after it
    // is released, so a long transfer never blocks a sync.
    let allowed = check_share(state, token, &password);
    let Ok((share_path, physical)) = allowed else {
        return error_json(404, "not_found", "share not found");
    };
    let filename = path_name(&share_path).replace('"', "");
    let mut extra = HeaderMap::new();
    extra.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\"").parse().unwrap(),
    );
    // A share must serve what is current, never a cached copy from before the file changed.
    extra.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    crate::http_ext::serve_file(req.method(), req.headers(), &physical, extra).await
}

pub fn unused_headers(_: &HeaderMap, _: i64) -> StatusCode {
    let _ = content_length;
    StatusCode::OK
}

/// Validate a share and count the download. Every failure answers the same `Err(())`, so the caller
/// cannot leak which condition failed.
fn check_share(state: &AppState, token: &str, password: &str) -> Result<(String, std::path::PathBuf), ()> {
    let mut meta = state.meta.lock().unwrap();
    let Some(mut sh) = meta.shares.get(token).cloned() else {
        return Err(());
    };
    let st = meta.files.get(&sh.path).cloned();
    if !sh.password_hash.is_empty() {
        let blocked = state
            .share_fails
            .lock()
            .unwrap()
            .get(token)
            .map(|r| r.blocked())
            .unwrap_or(false);
        if blocked {
            return Err(());
        }
    }
    let valid_password = sh.password_hash.is_empty()
        || auth::valid_share_password(password, &sh.password_salt, &sh.password_hash);
    let expired = now() > sh.expires_at;
    let exhausted = sh.max_downloads > 0 && sh.downloads >= sh.max_downloads;
    if !valid_password && !sh.password_hash.is_empty() {
        let mut fails = state.share_fails.lock().unwrap();
        let entry = fails
            .entry(token.to_string())
            .or_insert(RateState { count: 0, until: None });
        entry.count += 1;
        if entry.count >= SHARE_PASSWORD_LIMIT {
            entry.until = Some(Instant::now() + StdDuration::from_secs(60));
            entry.count = 0;
        }
    }
    let file_deleted = st.as_ref().map(|s| s.deleted).unwrap_or(true);
    if expired || exhausted || !valid_password || file_deleted {
        return Err(());
    }
    state.share_fails.lock().unwrap().remove(token);
    let physical = state.safe_path(&sh.path, true).map_err(|_| ())?;
    sh.downloads += 1;
    let served = sh.path.clone();
    meta.shares.insert(token.to_string(), sh);
    state.save_locked(&mut meta).map_err(|_| ())?;
    Ok((served, physical))
}
