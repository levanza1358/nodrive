//! WOPI host for a Collabora editor. Opening a file creates a grant keyed by a random 64-hex id; the
//! editor then talks to `/wopi/files/<key>` with an access token. The grant pins the file version it
//! was issued for, so a save from an editor that started on an older version is refused instead of
//! silently overwriting a newer edit.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use chrono::Duration;
use rand::RngCore;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::http::error_json;
use crate::http_ext::{header_str, query_value, read_json};
use crate::paths::clean_path;
use crate::server::{now, file_hash, AppState, CommitError, OfficeGrant, OfficeLock};
use crate::v1::tempfile_in;

const OFFICE_TOKEN_TTL_SECS: i64 = 24 * 3600;
const OFFICE_LOCK_MINUTES: i64 = 30;

const OFFICE_EXTENSIONS: &[&str] = &[
    "docx", "xlsx", "pptx", "odt", "ods", "odp", "doc", "xls", "ppt",
];

fn extension(path: &str) -> String {
    path.rsplit_once('.')
        .map(|(_, ext)| ext.to_lowercase())
        .unwrap_or_default()
}

/// An HTTPS origin with no user, path, query or fragment. Anything looser would let an operator
/// point the editor at a host that then receives the file.
pub fn valid_https_origin(raw: &str) -> bool {
    match url::Url::parse(raw.trim()) {
        Ok(u) => {
            u.scheme() == "https"
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.path() == "/"
                && u.query().is_none()
                && u.fragment().is_none()
        }
        Err(_) => false,
    }
}

/// `POST /api/office/open`.
pub async fn office_open(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    if !valid_https_origin(&state.cfg.collabora_url) || !valid_https_origin(&state.cfg.public_url) {
        return error_json(503, "office_disabled", "Office editing requires HTTPS origins");
    }
    #[derive(serde::Deserialize)]
    struct In {
        #[serde(default)]
        path: String,
    }
    let Ok(input) = read_json::<In>(req, 1 << 20).await else {
        return error_json(400, "invalid_request", "path is required");
    };
    let Ok(path) = clean_path(&input.path) else {
        return error_json(
            400,
            "unsupported_file",
            "file type is not supported by the Office editor",
        );
    };
    if path.is_empty() || !OFFICE_EXTENSIONS.contains(&extension(&path).as_str()) {
        return error_json(
            400,
            "unsupported_file",
            "file type is not supported by the Office editor",
        );
    }
    let path = state.canonical(&path);
    if state.safe_path(&path, true).is_err() {
        return error_json(404, "not_found", "file not found");
    }
    let version = {
        let meta = state.meta.lock().unwrap();
        match meta.files.get(&path) {
            Some(st) if !st.deleted => st.version.clone(),
            _ => return error_json(404, "not_found", "file not found"),
        }
    };
    let public_url = state.cfg.public_url.trim_end_matches('/').to_string();
    if public_url.is_empty() {
        return error_json(
            503,
            "office_disabled",
            "NODRIVE_PUBLIC_URL is required for Office editing",
        );
    }
    let key = random_hex();
    let access_token = random_hex();
    let expires = now() + Duration::seconds(OFFICE_TOKEN_TTL_SECS);
    {
        let mut office = state.office.lock().unwrap();
        let at = now();
        office.tokens.retain(|_, g| g.expires_at > at);
        office.tokens.insert(
            key.clone(),
            OfficeGrant {
                path: path.clone(),
                version,
                token: access_token.clone(),
                expires_at: expires,
            },
        );
    }
    let wopi_src = format!("{public_url}/wopi/files/{key}");
    let editor_url = match collabora_editor_url(&state.cfg.collabora_url, &path, &wopi_src) {
        Ok(u) => u,
        Err(_) => {
            state.office.lock().unwrap().tokens.remove(&key);
            return error_json(502, "editor_unavailable", "cannot read Office editor discovery");
        }
    };
    crate::http::write_json(
        200,
        &json!({
            "editor_url": editor_url,
            "wopi_src": wopi_src,
            "access_token": access_token,
            "access_token_ttl": expires.timestamp_millis(),
        }),
    )
}

fn random_hex() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Ask Collabora for its discovery document and pick the `edit` action for this extension.
///
/// The request runs on a blocking worker: `reqwest::blocking` must not be polled from an async
/// context, and the discovery document is small.
fn collabora_editor_url(base: &str, path: &str, wopi_src: &str) -> Result<String, String> {
    let ext = extension(path);
    let base_owned = base.to_string();
    let wopi_src = wopi_src.to_string();
    tokio::task::block_in_place(|| {
        discover_editor_url(&base_owned, &ext, &wopi_src)
    })
}

pub fn discover_editor_url(base: &str, ext: &str, wopi_src: &str) -> Result<String, String> {
    let parsed = url::Url::parse(base).map_err(|e| e.to_string())?;
    if !valid_https_origin(base) {
        return Err("COLLABORA_URL must be an HTTPS origin".into());
    }
    let host = parsed.host_str().unwrap_or("").to_string();
    let redirect_host = host.clone();
    let discovery_url = format!("{}/hosting/discovery", parsed.as_str().trim_end_matches('/'));
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            // A redirect off the configured origin would carry the request somewhere else.
            match attempt.url().host_str() {
                Some(h) if attempt.url().scheme() == "https" && h.eq_ignore_ascii_case(&redirect_host) => {
                    attempt.stop()
                }
                _ => attempt.stop(),
            }
        }))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client.get(&discovery_url).send().map_err(|e| e.to_string())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("discovery status {}", response.status().as_u16()));
    }
    let body = response.bytes().map_err(|e| e.to_string())?;
    let action_url = parse_discovery(&body, ext)?;
    editor_action_url(&action_url, &host, wopi_src)
}

/// Turn the discovery answer into the URL to load: HTTPS, same host as the configured origin, and
/// carrying the `WOPISrc` the editor calls back on.
pub fn editor_action_url(action_url: &str, host: &str, wopi_src: &str) -> Result<String, String> {
    let mut url = url::Url::parse(action_url.trim()).map_err(|e| e.to_string())?;
    if url.scheme() != "https" || url.host_str().is_none() || !url.username().is_empty() {
        return Err("invalid editor action URL".into());
    }
    if !url.host_str().unwrap_or("").eq_ignore_ascii_case(host) {
        return Err("invalid editor action URL".into());
    }
    url.query_pairs_mut().append_pair("WOPISrc", wopi_src);
    Ok(url.to_string())
}

/// The `<action>` for `ext` from a discovery document. Public so the parse rule can be tested without
/// a live Collabora.
pub fn parse_discovery(body: &[u8], ext: &str) -> Result<String, String> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_reader(body);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == "action" {
                    let mut name = String::new();
                    let mut action_ext = String::new();
                    let mut urlsrc = String::new();
                    for attr in e.attributes().flatten() {
                        match local_name(attr.key.as_ref()) {
                            "name" => name = String::from_utf8_lossy(&attr.value).into_owned(),
                            "ext" => action_ext = String::from_utf8_lossy(&attr.value).into_owned(),
                            "urlsrc" => urlsrc = String::from_utf8_lossy(&attr.value).into_owned(),
                            _ => {}
                        }
                    }
                    if action_ext.eq_ignore_ascii_case(ext) && name.eq_ignore_ascii_case("edit") {
                        return Ok(urlsrc);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
        buf.clear();
    }
    Err("editor action not found".into())
}

fn local_name(raw: &[u8]) -> &str {
    let name = match raw.iter().position(|b| *b == b':') {
        Some(i) => &raw[i + 1..],
        None => raw,
    };
    std::str::from_utf8(name).unwrap_or("")
}

/// `/wopi/files/<key>` and `/wopi/files/<key>/contents`.
pub async fn wopi_file(state: &AppState, req: Request<Body>) -> Response {
    let raw = req.uri().path().to_string();
    let key = raw
        .trim_start_matches("/wopi/files")
        .trim_start_matches('/')
        .trim_end_matches("/contents")
        .trim_end_matches('/')
        .to_string();
    if key.len() != 64 || hex::decode(&key).is_err() {
        return error_json(404, "not_found", "file not found");
    }
    let Some(grant) = wopi_grant(state, &req, &key) else {
        return error_json(401, "unauthorized", "valid editor token required");
    };
    let path = state.canonical(&grant.path);
    let is_contents = raw.ends_with("/contents");
    let Ok(physical) = state.safe_path(&path, true) else {
        return error_json(404, "not_found", "file not found");
    };
    match *req.method() {
        Method::GET => {
            if is_contents {
                if !grant_current(state, &path, &grant.version) {
                    return wopi_conflict(state, &path);
                }
                let mut extra = HeaderMap::new();
                extra.insert(
                    header::CONTENT_TYPE,
                    "application/octet-stream".parse().unwrap(),
                );
                return crate::http_ext::serve_file(req.method(), req.headers(), &physical, extra)
                    .await;
            }
            check_file_info(state, &path, &physical, &grant).await
        }
        Method::POST => {
            if !grant_current(state, &path, &grant.version) {
                return wopi_conflict(state, &path);
            }
            let override_header = header_str(req.headers(), "x-wopi-override").to_uppercase();
            if is_contents && override_header == "PUT" {
                return put_file(state, req, &key, &path, &physical, &grant).await;
            }
            wopi_post(state, req, &key, &path)
        }
        _ => {
            let mut resp = error_json(405, "method_not_allowed", "GET or POST required");
            resp.headers_mut()
                .insert(header::ALLOW, "GET, POST".parse().unwrap());
            resp
        }
    }
}

fn wopi_grant(state: &AppState, req: &Request<Body>, key: &str) -> Option<OfficeGrant> {
    let mut token = query_value(req.uri().query(), "access_token");
    if token.is_empty() {
        token = header_str(req.headers(), "x-wopi-access-token");
    }
    if token.is_empty() {
        return None;
    }
    let mut office = state.office.lock().unwrap();
    let grant = office.tokens.get(key)?;
    let matches: bool = grant.token.as_bytes().ct_eq(token.as_bytes()).into();
    if !matches {
        return None;
    }
    if now() > grant.expires_at {
        office.tokens.remove(key);
        return None;
    }
    Some(OfficeGrant {
        path: grant.path.clone(),
        version: grant.version.clone(),
        token: grant.token.clone(),
        expires_at: grant.expires_at,
    })
}

fn grant_current(state: &AppState, path: &str, version: &str) -> bool {
    let meta = state.meta.lock().unwrap();
    match meta.files.get(path) {
        Some(st) => !st.deleted && st.version == version,
        None => false,
    }
}

fn wopi_conflict(state: &AppState, path: &str) -> Response {
    let version = state.current_file_version(path);
    let mut resp = Response::builder()
        .status(StatusCode::CONFLICT)
        .body(Body::empty())
        .unwrap();
    if let Ok(v) = version.parse() {
        resp.headers_mut().insert("x-wopi-itemversion", v);
    }
    resp
}

async fn check_file_info(
    state: &AppState,
    path: &str,
    physical: &std::path::Path,
    grant: &OfficeGrant,
) -> Response {
    let Ok(info) = std::fs::metadata(physical) else {
        return error_json(404, "not_found", "file not found");
    };
    let current = {
        let meta = state.meta.lock().unwrap();
        meta.files.get(path).cloned()
    };
    let Some(current) = current.filter(|s| !s.deleted) else {
        return error_json(404, "not_found", "file not found");
    };
    if current.version != grant.version {
        return wopi_conflict(state, path);
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    crate::http::write_json(
        200,
        &json!({
            "BaseFileName": name,
            "OwnerId": "nodrive",
            "Size": info.len(),
            "UserId": "nodrive",
            "Version": current.version,
            "UserFriendlyName": "NoDrive user",
            "UserCanWrite": true,
            "ReadOnly": false,
            "SupportsLocks": true,
            "SupportsUpdate": true,
            "UserCanNotWriteRelative": true,
        }),
    )
}

/// WOPI lock and override operations. Lock ownership keeps two editors from saving over each other;
/// an expired lock is treated as absent so a crashed editor cannot block the file forever.
fn wopi_post(state: &AppState, req: Request<Body>, key: &str, path: &str) -> Response {
    let action = header_str(req.headers(), "x-wopi-override").to_uppercase();
    let lock_id = header_str(req.headers(), "x-wopi-lock");
    let _ = key;
    let mut office = state.office.lock().unwrap();
    expire_lock(&mut office, path);
    let existing = office.locks.get(path).map(|l| l.id.clone()).unwrap_or_default();
    let respond_lock = |id: &str| -> Response<Body> {
        let mut resp = Response::builder().status(200).body(Body::empty()).unwrap();
        if !id.is_empty() {
            if let Ok(v) = id.parse() {
                resp.headers_mut().insert("x-wopi-lock", v);
            }
        }
        resp
    };
    let conflict_lock = |id: &str| -> Response<Body> {
        let mut resp = Response::builder()
            .status(StatusCode::CONFLICT)
            .body(Body::empty())
            .unwrap();
        if let Ok(v) = id.parse() {
            resp.headers_mut().insert("x-wopi-lock", v);
        }
        resp
    };
    match action.as_str() {
        "GET_LOCK" => respond_lock(&existing),
        "LOCK" | "REFRESH_LOCK" | "UNLOCK" | "UNLOCK_AND_RELOAD" => {
            if lock_id.is_empty() {
                return conflict_lock(&existing);
            }
            match action.as_str() {
                "LOCK" => {
                    let old_lock = header_str(req.headers(), "x-wopi-oldlock");
                    if !existing.is_empty() && existing != lock_id && existing != old_lock {
                        return conflict_lock(&existing);
                    }
                    office.locks.insert(
                        path.to_string(),
                        OfficeLock {
                            id: lock_id,
                            expires_at: now() + Duration::minutes(OFFICE_LOCK_MINUTES),
                        },
                    );
                }
                "REFRESH_LOCK" => {
                    if existing != lock_id {
                        return conflict_lock(&existing);
                    }
                    office.locks.insert(
                        path.to_string(),
                        OfficeLock {
                            id: existing,
                            expires_at: now() + Duration::minutes(OFFICE_LOCK_MINUTES),
                        },
                    );
                }
                _ => {
                    if existing != lock_id {
                        return conflict_lock(&existing);
                    }
                    office.locks.remove(path);
                }
            }
            respond_lock("")
        }
        "RENAME" => error_json(
            501,
            "unsupported_operation",
            "rename through editor is not supported",
        ),
        _ => error_json(501, "unsupported_operation", "unsupported WOPI operation"),
    }
}

fn expire_lock(office: &mut crate::server::OfficeState, path: &str) {
    let expired = office
        .locks
        .get(path)
        .map(|l| now() > l.expires_at)
        .unwrap_or(false);
    if expired {
        office.locks.remove(path);
    }
}

async fn put_file(
    state: &AppState,
    req: Request<Body>,
    key: &str,
    path: &str,
    physical: &std::path::Path,
    grant: &OfficeGrant,
) -> Response {
    let declared = crate::http_ext::content_length(req.headers());
    if state.cfg.exceeds_upload(declared) {
        return error_json(413, "upload_too_large", "upload exceeds limit");
    }
    let lock_id = header_str(req.headers(), "x-wopi-lock");
    {
        let mut office = state.office.lock().unwrap();
        expire_lock(&mut office, path);
        let held = office.locks.get(path).map(|l| l.id.clone()).unwrap_or_default();
        if held.is_empty() || held != lock_id {
            let mut resp = error_json(409, "lock_conflict", "lock does not match");
            if let Ok(v) = held.parse() {
                resp.headers_mut().insert("x-wopi-lock", v);
            }
            return resp;
        }
    }
    let Some(parent) = physical.parent() else {
        return error_json(500, "storage_error", "cannot save file");
    };
    let Ok(tmp) = tempfile_in(parent, ".wopi-") else {
        return error_json(500, "storage_error", "cannot save file");
    };
    let (size, too_large) =
        match crate::http_ext::stream_to_file(req.into_body(), &tmp, state.cfg.max_upload).await {
            Ok(r) => r,
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
                return error_json(500, "storage_error", "cannot save file");
            }
        };
    if too_large {
        let _ = std::fs::remove_file(&tmp);
        return error_json(413, "upload_too_large", "upload exceeds limit");
    }
    let hash = file_hash(&tmp);
    let result = {
        let mut meta = state.meta.lock().unwrap();
        state.commit_v1_put(
            &mut meta,
            path,
            physical,
            &tmp,
            &hash,
            size,
            &format!("\"{}\"", grant.version),
            "",
        )
    };
    let _ = std::fs::remove_file(&tmp);
    match result {
        Ok(st) => {
            {
                let mut office = state.office.lock().unwrap();
                if let Some(grant) = office.tokens.get_mut(key) {
                    grant.version = st.version.clone();
                }
            }
            let mut resp = Response::builder().status(200).body(Body::empty()).unwrap();
            if let Ok(v) = st.version.parse() {
                resp.headers_mut().insert("x-wopi-itemversion", v);
            }
            resp
        }
        Err(CommitError::Precondition(_)) => {
            let mut resp = error_json(409, "save_conflict", "file changed during editing");
            if let Ok(v) = state.current_file_version(path).parse() {
                resp.headers_mut().insert("x-wopi-itemversion", v);
            }
            resp
        }
        Err(_) => error_json(409, "save_conflict", "file changed during editing"),
    }
}

