//! The sync protocol surface: manifest, meta, change cursor, per-file PUT/GET/DELETE, rename,
//! folders and version history. This is the part clients talk to most, so every status code and body
//! shape here is the one `api.md` already documents.

use std::io;
use std::path::Path;

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::http::{
    directory_precondition_error_json, error_json, precondition_error_json, write_json,
};
use crate::http_ext::{content_length, header_str, read_json, serve_file, stream_to_file};
use crate::paths::{clean_path, subtree_of};
use crate::server::{file_hash, match_header, now, quote, AppState, CommitError};
use crate::state::{metadata_manifest, DirectoryState};

pub fn conditional(headers: &HeaderMap, version: &str) -> bool {
    let if_match = header_str(headers, "if-match");
    if !if_match.is_empty() && !match_header(&if_match, version) {
        return false;
    }
    header_str(headers, "if-none-match") != "*"
}

pub async fn meta_endpoint(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let meta = state.meta.lock().unwrap();
    write_json(
        200,
        &json!({
            "change_id": meta.next_change_id.to_string(),
            "protocol": "v1",
            "max_upload_bytes": state.cfg.max_upload,
        }),
    )
}

pub async fn manifest(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let meta = state.meta.lock().unwrap();
    let body = metadata_manifest(&meta);
    write_json(200, &body)
}

pub async fn changes_v1(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let raw = crate::http_ext::query_value(req.uri().query(), "after");
    let after: i64 = if raw.is_empty() {
        0
    } else {
        match raw.parse() {
            Ok(v) => v,
            Err(_) => return error_json(400, "invalid_after", "after must be an integer change_id"),
        }
    };
    let meta = state.meta.lock().unwrap();
    let out: Vec<_> = meta
        .changes()
        .iter()
        .filter(|c| c.change_id.parse::<i64>().unwrap_or(0) > after)
        .cloned()
        .collect();
    let current = meta.next_change_id;
    let oldest = if meta.changes().is_empty() {
        current
    } else {
        meta.changes()[0].change_id.parse::<i64>().unwrap_or(current)
    };
    // A cursor older than the retained log, an empty log, or a cursor ahead of the server all mean
    // "this server cannot replay what you missed"; the client rebuilds from a full manifest.
    let mut truncated = after + 1 < oldest && after < current;
    if meta.changes().is_empty() {
        truncated = after < current;
    }
    if after > current {
        truncated = true;
    }
    write_json(
        200,
        &json!({
            "changes": out,
            "change_id": current.to_string(),
            "oldest_change_id": oldest.to_string(),
            "truncated": truncated,
        }),
    )
}

/// `GET /api/v1/files/{path}` and its mutating verbs.
pub async fn files(state: &AppState, req: Request<Body>, raw_path: &str) -> Response {
    let Ok(path) = clean_path(raw_path) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    if path.is_empty() {
        return error_json(400, "invalid_path", "invalid path");
    }
    let path = state.canonical(&path);
    let Ok(physical) = state.safe_path(&path, false) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    match *req.method() {
        Method::GET => {
            let st = {
                let meta = state.meta.lock().unwrap();
                meta.files.get(&path).cloned()
            };
            let Some(st) = st else {
                return error_json(404, "not_found", "file not found");
            };
            if st.deleted {
                return error_json(404, "not_found", "file not found");
            }
            let if_match = header_str(req.headers(), "if-match");
            if !if_match.is_empty() && !match_header(&if_match, &st.version) {
                return precondition_error_json("condition does not match current state", Some(&st));
            }
            if match_header(&header_str(req.headers(), "if-none-match"), &st.version) {
                let mut resp = Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::ETAG, quote(&st.version))
                    .header(header::CACHE_CONTROL, "no-cache")
                    .body(Body::empty())
                    .unwrap();
                resp.headers_mut()
                    .insert(header::ETAG, quote(&st.version).parse().unwrap());
                return resp;
            }
            let mut extra = HeaderMap::new();
            extra.insert(header::ETAG, quote(&st.version).parse().unwrap());
            extra.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
            let real = state
                .safe_path(&path, true)
                .unwrap_or_else(|_| physical.clone());
            serve_file(req.method(), req.headers(), &real, extra).await
        }
        Method::PUT => put_file(state, req, &path, &physical).await,
        Method::DELETE => delete_file(state, req, &path, &physical).await,
        _ => error_json(405, "method_not_allowed", "GET, PUT, or DELETE required"),
    }
}

async fn put_file(state: &AppState, req: Request<Body>, path: &str, physical: &Path) -> Response {
    let if_match = header_str(req.headers(), "if-match");
    let if_none_match = header_str(req.headers(), "if-none-match");
    if if_match.is_empty() && if_none_match != "*" {
        return error_json(
            StatusCode::PRECONDITION_REQUIRED.as_u16(),
            "precondition_required",
            "If-Match or If-None-Match: * is required",
        );
    }
    if state.cfg.exceeds_upload(content_length(req.headers())) {
        return error_json(413, "upload_too_large", "upload exceeds limit");
    }
    let Some(dir) = physical.parent() else {
        return error_json(500, "storage_error", "cannot create directory");
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        return error_json(500, "storage_error", &format!("cannot create directory: {e}"));
    }
    let tmp = match tempfile_in(dir, ".upload-") {
        Ok(p) => p,
        Err(e) => return error_json(500, "storage_error", &format!("cannot create temporary file: {e}")),
    };
    let (n, too_large) = match stream_to_file(req.into_body(), &tmp, state.cfg.max_upload).await {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return error_json(500, "storage_error", &format!("cannot store upload: {e}"));
        }
    };
    if too_large {
        let _ = std::fs::remove_file(&tmp);
        return error_json(413, "upload_too_large", "upload exceeds limit");
    }
    let hash = file_hash(&tmp);
    let committed = {
        let mut meta = state.meta.lock().unwrap();
        state.commit_v1_put(&mut meta, path, physical, &tmp, &hash, n, &if_match, &if_none_match)
    };
    let _ = std::fs::remove_file(&tmp);
    match committed {
        Ok(st) => {
            let mut resp = write_json(
                200,
                &json!({"path": path, "version": st.version, "size": n, "hash": hash}),
            );
            resp.headers_mut()
                .insert(header::ETAG, quote(&st.version).parse().unwrap());
            resp
        }
        Err(CommitError::Precondition(current)) => {
            precondition_error_json("condition does not match current state", current.as_ref())
        }
        Err(CommitError::NotFound) => error_json(404, "not_found", "file not found"),
        Err(CommitError::Conflict(owner)) => crate::http::trash_conflict_json(&owner),
        Err(CommitError::Io(e)) => error_json(
            500,
            "storage_error",
            &format!("cannot store file or persist state: {e}"),
        ),
    }
}

async fn delete_file(state: &AppState, req: Request<Body>, path: &str, physical: &Path) -> Response {
    let if_match = header_str(req.headers(), "if-match");
    if if_match.is_empty() {
        return error_json(
            StatusCode::PRECONDITION_REQUIRED.as_u16(),
            "precondition_required",
            "If-Match is required",
        );
    }
    let result = {
        let mut meta = state.meta.lock().unwrap();
        state.commit_v1_delete(&mut meta, path, physical, &if_match)
    };
    match result {
        Ok(st) => write_json(200, &json!({"success": true, "version": st.version})),
        Err(CommitError::Precondition(current)) => {
            precondition_error_json("If-Match does not match current state", current.as_ref())
        }
        Err(CommitError::NotFound) => error_json(404, "not_found", "file not found"),
        Err(CommitError::Conflict(owner)) => crate::http::trash_conflict_json(&owner),
        Err(CommitError::Io(e)) => error_json(
            500,
            "delete_failed",
            &format!("cannot delete file or persist state: {e}"),
        ),
    }
}

pub fn tempfile_in(dir: &Path, prefix: &str) -> io::Result<std::path::PathBuf> {
    for _ in 0..16 {
        let candidate = dir.join(format!("{prefix}{}", crate::auth::new_session_id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("cannot allocate a temporary file"))
}

// ---- rename ------------------------------------------------------------------------------

pub async fn rename(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        let mut resp = error_json(405, "method_not_allowed", "POST required");
        resp.headers_mut().insert(header::ALLOW, "POST".parse().unwrap());
        return resp;
    }
    #[derive(serde::Deserialize)]
    struct In {
        #[serde(default)]
        from: String,
        #[serde(default)]
        to: String,
        #[serde(default)]
        version: String,
    }
    let Ok(input) = read_json::<In>(req, 1 << 20).await else {
        return error_json(400, "invalid_json", "rename body is invalid");
    };
    let (Ok(from), Ok(to)) = (clean_path(&input.from), clean_path(&input.to)) else {
        return error_json(400, "invalid_path", "from and to must be different safe paths");
    };
    if from.is_empty() || to.is_empty() || from == to {
        return error_json(400, "invalid_path", "from and to must be different safe paths");
    }
    let from = state.canonical(&from);
    // Only the leaf of the destination is taken literally; its parents reuse the stored spelling so
    // a rename cannot fork a second directory that differs only by case.
    let to = match to.rfind('/') {
        Some(i) if i > 0 => format!("{}{}", state.canonical_dir(&to[..i]), &to[i..]),
        _ => to,
    };
    let (Ok(from_physical), Ok(to_physical)) = (state.safe_path(&from, false), state.safe_path(&to, false))
    else {
        return error_json(400, "invalid_path", "invalid rename path");
    };
    let mut meta = state.meta.lock().unwrap();
    if from == to {
        if let Some(st) = meta.files.get(&to) {
            return write_json(
                200,
                &json!({"from": from, "to": to, "from_version": st.version, "version": st.version, "hash": st.hash}),
            );
        }
        if let Some(dir) = meta.directories.get(&to) {
            return write_json(
                200,
                &json!({"from": from, "to": to, "from_version": dir.version, "version": dir.version}),
            );
        }
        return error_json(404, "not_found", "path not found");
    }
    let collision = crate::server::case_collision_locked(&meta, &to, true);
    if !collision.is_empty() && collision != from {
        return precondition_error_json("destination already exists under a different case", None);
    }
    // The destination's bin row is not free space: moving onto it used to replace the row and drop
    // the archived copy. A move has no version contract on the destination, so it is always refused.
    if let Some(owner) = crate::server::trash_conflict_locked(&meta, &to, "") {
        return error_json(
            409,
            "restore_conflict",
            &format!("{owner} is still in the trash; restore or purge it first"),
        );
    }
    if from.eq_ignore_ascii_case(&to) {
        return match recase_locked(state, &mut meta, &from, &to, &from_physical, &to_physical, &input.version) {
            Ok(version) => write_json(
                200,
                &json!({"from": from, "to": to, "from_version": version, "version": version}),
            ),
            Err(RecaseError::Precondition(st)) => {
                precondition_error_json("source version does not match", st.as_ref())
            }
            Err(RecaseError::NotFound) => error_json(404, "not_found", "path not found"),
            Err(RecaseError::Io(e)) => {
                error_json(500, "rename_failed", &format!("cannot change path case: {e}"))
            }
        };
    }

    let is_dir = match meta.directories.get(&from) {
        Some(dir) => {
            if dir.deleted || !match_header(&input.version, &dir.version) {
                return precondition_error_json("source version does not match", None);
            }
            true
        }
        None => std::fs::metadata(&from_physical)
            .map(|m| m.is_dir())
            .unwrap_or(false),
    };
    if !is_dir {
        let Some(old) = meta.files.get(&from).cloned() else {
            return precondition_error_json("source version does not match", None);
        };
        if old.deleted || !match_header(&input.version, &old.version) {
            return precondition_error_json("source version does not match", Some(&old));
        }
        if let Some(target) = meta.files.get(&to) {
            if !target.deleted {
                return precondition_error_json("destination already exists", Some(target));
            }
        }
        if let Some(parent) = to_physical.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return error_json(500, "storage_error", &format!("cannot create destination directory: {e}"));
            }
        }
        if let Err(e) = std::fs::rename(&from_physical, &to_physical) {
            return error_json(500, "rename_failed", &format!("cannot rename file: {e}"));
        }
        // One move row says exactly what happened; the source keeps a tombstone but publishes no
        // change of its own, or another device would delete the file before the move arrives.
        meta.next_change_id += 1;
        let tombstone = meta.next_change_id.to_string();
        meta.files.insert(
            from.clone(),
            crate::state::FileState {
                version: tombstone,
                hash: old.hash.clone(),
                size: old.size,
                deleted: true,
                recycled: false,
                explicitly_trashed: false,
                modified_at: now(),
            },
        );
        meta.files.insert(to.clone(), old.clone());
        // A share follows the file it points at; leaving the old path behind would make the prune
        // step drop a link the owner never revoked.
        for sh in meta.shares.values_mut() {
            if sh.path == from {
                sh.path = to.clone();
            }
        }
        meta.next_change_id += 1;
        let id = meta.next_change_id.to_string();
        meta.changes_mut().push(crate::state::Change {
            change_id: id,
            path: to.clone(),
            from: from.clone(),
            action: "rename".into(),
            version: old.version.clone(),
            hash: old.hash.clone(),
            is_directory: false,
            timestamp: now(),
        });
        if let Err(e) = state.save_locked(&mut meta) {
            return error_json(500, "storage_error", &format!("cannot persist rename: {e}"));
        }
        if let Some(versions) = meta.versions.remove(&from) {
            meta.versions.insert(to.clone(), versions);
            let _ = state.save_locked(&mut meta);
        }
        return write_json(
            200,
            &json!({"from": from, "to": to, "from_version": old.version, "version": old.version, "hash": old.hash}),
        );
    }

    // Folder move. Only a live folder is a collision; a tombstone at the destination means the folder
    // is back.
    if let Some(dest) = meta.directories.get(&to) {
        if !dest.deleted {
            return precondition_error_json("destination already exists", None);
        }
    }
    if let Some(parent) = to_physical.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return error_json(500, "storage_error", &format!("cannot create destination directory: {e}"));
        }
    }
    if let Some(prior) = meta.directories.get(&to) {
        if prior.deleted {
            if let Err(e) = std::fs::remove_dir_all(&to_physical) {
                if e.kind() != io::ErrorKind::NotFound {
                    return error_json(500, "rename_failed", &format!("cannot clear the deleted destination: {e}"));
                }
            }
        }
    }
    if let Err(e) = std::fs::rename(&from_physical, &to_physical) {
        return error_json(500, "rename_failed", &format!("cannot rename folder: {e}"));
    }
    rekey(&mut meta.files, &from, &to);
    rekey(&mut meta.directories, &from, &to);
    rekey(&mut meta.versions, &from, &to);
    // Shares on files inside the moved folder move with them, the same rule `rekey` applies.
    for sh in meta.shares.values_mut() {
        if let Some(rest) = sh.path.strip_prefix(&format!("{from}/")) {
            sh.path = format!("{to}/{rest}");
        }
    }
    let ts = now();
    let prefix_to = format!("{to}/");

    meta.next_change_id += 1;
    let create_version = meta.next_change_id.to_string();
    meta.directories.insert(
        to.clone(),
        DirectoryState {
            version: create_version.clone(),
            deleted: false,
            recycled: false,
            explicitly_trashed: false,
            modified_at: ts,
        },
    );
    meta.changes_mut().push(crate::state::Change {
        change_id: create_version.clone(),
        path: to.clone(),
        from: String::new(),
        action: "mkdir".into(),
        version: create_version.clone(),
        hash: String::new(),
        is_directory: true,
        timestamp: ts,
    });

    let mut subdirs: Vec<String> = meta
        .directories
        .iter()
        .filter(|(p, d)| {
            **p != to && !d.deleted && p.starts_with(&prefix_to)
        })
        .map(|(p, _)| p.clone())
        .collect();
    subdirs.sort();
    for path in subdirs {
        let version = meta.directories[&path].version.clone();
        meta.next_change_id += 1;
        let id = meta.next_change_id.to_string();
        let from_path = format!("{from}/{}", &path[prefix_to.len()..]);
        meta.changes_mut().push(crate::state::Change {
            change_id: id,
            path,
            from: from_path,
            action: "rename".into(),
            version,
            hash: String::new(),
            is_directory: true,
            timestamp: ts,
        });
    }
    let mut child_files: Vec<String> = meta
        .files
        .iter()
        .filter(|(p, st)| !st.deleted && p.starts_with(&prefix_to))
        .map(|(p, _)| p.clone())
        .collect();
    child_files.sort();
    for path in child_files {
        let st = meta.files[&path].clone();
        meta.next_change_id += 1;
        let id = meta.next_change_id.to_string();
        let from_path = format!("{from}/{}", &path[prefix_to.len()..]);
        meta.changes_mut().push(crate::state::Change {
            change_id: id,
            path,
            from: from_path,
            action: "rename".into(),
            version: st.version,
            hash: st.hash,
            is_directory: false,
            timestamp: ts,
        });
    }
    // The emptied source is announced last, after every child has moved out of it.
    meta.next_change_id += 1;
    let tombstone = meta.next_change_id.to_string();
    meta.directories.insert(
        from.clone(),
        DirectoryState {
            version: tombstone.clone(),
            deleted: true,
            recycled: false,
            explicitly_trashed: false,
            modified_at: ts,
        },
    );
    meta.changes_mut().push(crate::state::Change {
        change_id: tombstone.clone(),
        path: from.clone(),
        from: String::new(),
        action: "delete".into(),
        version: tombstone,
        hash: String::new(),
        is_directory: true,
        timestamp: ts,
    });
    if let Err(e) = state.save_locked(&mut meta) {
        return error_json(500, "storage_error", &format!("cannot persist rename: {e}"));
    }
    write_json(
        200,
        &json!({"from": from, "to": to, "from_version": create_version, "version": create_version}),
    )
}

enum RecaseError {
    Precondition(Option<crate::state::FileState>),
    NotFound,
    Io(io::Error),
}

fn recase_locked(
    state: &AppState,
    meta: &mut crate::state::Metadata,
    from: &str,
    to: &str,
    from_physical: &Path,
    to_physical: &Path,
    if_match: &str,
) -> Result<String, RecaseError> {
    if let Some(st) = meta.files.get(from).cloned() {
        if !st.deleted {
            if !match_header(if_match, &st.version) {
                return Err(RecaseError::Precondition(Some(st)));
            }
            std::fs::rename(from_physical, to_physical).map_err(RecaseError::Io)?;
            meta.next_change_id += 1;
            let version = meta.next_change_id.to_string();
            let mut updated = st;
            updated.version = version.clone();
            updated.modified_at = now();
            meta.files.remove(from);
            meta.files.insert(to.to_string(), updated.clone());
            if let Some(v) = meta.versions.remove(from) {
                meta.versions.insert(to.to_string(), v);
            }
            meta.changes_mut().push(crate::state::Change {
                change_id: version.clone(),
                path: to.to_string(),
                from: from.to_string(),
                action: "rename".into(),
                version: version.clone(),
                hash: updated.hash,
                is_directory: false,
                timestamp: updated.modified_at,
            });
            state.save_locked(meta).map_err(RecaseError::Io)?;
            return Ok(version);
        }
    }
    let mut dir = match meta.directories.get(from).cloned() {
        Some(dir) if !dir.deleted => {
            if !match_header(if_match, &dir.version) {
                return Err(RecaseError::Precondition(None));
            }
            dir
        }
        _ => {
            let is_dir = std::fs::metadata(from_physical).map(|m| m.is_dir()).unwrap_or(false);
            if !is_dir {
                return Err(RecaseError::NotFound);
            }
            DirectoryState {
                version: String::new(),
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: now(),
            }
        }
    };
    std::fs::rename(from_physical, to_physical).map_err(RecaseError::Io)?;
    rekey(&mut meta.files, from, to);
    rekey(&mut meta.directories, from, to);
    rekey(&mut meta.versions, from, to);
    meta.next_change_id += 1;
    let version = meta.next_change_id.to_string();
    dir.version = version.clone();
    dir.modified_at = now();
    meta.directories.remove(from);
    meta.directories.insert(to.to_string(), dir.clone());
    meta.changes_mut().push(crate::state::Change {
        change_id: version.clone(),
        path: to.to_string(),
        from: from.to_string(),
        action: "rename".into(),
        version: version.clone(),
        hash: String::new(),
        is_directory: true,
        timestamp: dir.modified_at,
    });
    state.save_locked(meta).map_err(RecaseError::Io)?;
    Ok(version)
}

/// Move every entry below `from/` to `to/` inside a map.
pub fn rekey<V>(map: &mut std::collections::BTreeMap<String, V>, from: &str, to: &str) {
    let prefix = format!("{from}/");
    let keys: Vec<String> = map.keys().filter(|k| k.starts_with(&prefix)).cloned().collect();
    for key in keys {
        if let Some(v) = map.remove(&key) {
            map.insert(format!("{to}/{}", &key[prefix.len()..]), v);
        }
    }
}

// ---- folders -----------------------------------------------------------------------------

pub async fn folders(state: &AppState, req: Request<Body>) -> Response {
    let method = req.method().clone();
    let query = req.uri().query().map(|q| q.to_string());
    let if_match = header_str(req.headers(), "if-match");
    let raw_path = match method {
        Method::POST => {
            #[derive(serde::Deserialize)]
            struct In {
                #[serde(default)]
                path: String,
            }
            let Ok(input) = read_json::<In>(req, 1 << 20).await else {
                return error_json(400, "invalid_json", "folder body is invalid");
            };
            input.path
        }
        Method::DELETE => {
            if if_match.is_empty() {
                return error_json(
                    StatusCode::PRECONDITION_REQUIRED.as_u16(),
                    "precondition_required",
                    "If-Match is required",
                );
            }
            crate::http_ext::query_value(query.as_deref(), "path")
        }
        _ => {
            let mut resp = error_json(405, "method_not_allowed", "POST or DELETE required");
            resp.headers_mut()
                .insert(header::ALLOW, "POST, DELETE".parse().unwrap());
            return resp;
        }
    };
    let Ok(path) = clean_path(&raw_path) else {
        return error_json(400, "invalid_path", "invalid folder path");
    };
    if path.is_empty() {
        return error_json(400, "invalid_path", "invalid folder path");
    }
    let path = state.canonical_dir(&path);
    let Ok(physical) = state.safe_path(&path, false) else {
        return error_json(400, "invalid_path", "invalid folder path");
    };
    let mut meta = state.meta.lock().unwrap();
    if method == Method::POST {
        // Creating a folder on a path whose old copy is still in the bin replaced the trash row, so
        // the bin then listed only stranded children and restore answered 404.
        if let Some(owner) = crate::server::trash_conflict_locked(&meta, &path, "") {
            return error_json(
                409,
                "restore_conflict",
                &format!("{owner} is still in the trash; restore or purge it first"),
            );
        }
        if let Err(e) = std::fs::create_dir_all(&physical) {
            return error_json(500, "storage_error", &format!("cannot create folder: {e}"));
        }
        let mut state_dir = mutate_directory_locked(state, &mut meta, &path, false);
        if state_dir.version.is_empty() {
            state_dir = meta.directories[&path].clone();
        }
        return match state.save_locked(&mut meta) {
            Ok(()) => {
                let mut resp = write_json(
                    201,
                    &json!({"path": path, "is_directory": true, "version": state_dir.version}),
                );
                resp.headers_mut()
                    .insert(header::ETAG, quote(&state_dir.version).parse().unwrap());
                resp
            }
            Err(e) => error_json(500, "storage_error", &format!("cannot persist state: {e}")),
        };
    }
    let current = meta.directories.get(&path).cloned();
    let Some(current) = current.filter(|d| !d.deleted) else {
        return error_json(404, "not_found", "folder not found");
    };
    if !match_header(&if_match, &current.version) {
        return directory_precondition_error_json("If-Match does not match current state", Some(&current));
    }
    if let Err(e) = delete_tree_locked(state, &mut meta, &path, &physical) {
        return error_json(500, "delete_failed", &format!("cannot delete folder: {e}"));
    }
    // One save for both the delete row and its recycle flags: a second save that failed would leave
    // a deleted folder with no Recycled flag — in the tree, invisible in the bin, never purged.
    meta.next_change_id += 1;
    let version = meta.next_change_id.to_string();
    let ts = now();
    let tombstone = DirectoryState {
        version: version.clone(),
        deleted: true,
        recycled: true,
        explicitly_trashed: true,
        modified_at: ts,
    };
    meta.directories.insert(path.clone(), tombstone);
    meta.changes_mut().push(crate::state::Change {
        change_id: version.clone(),
        path,
        from: String::new(),
        action: "delete".into(),
        version: version.clone(),
        hash: String::new(),
        is_directory: true,
        timestamp: ts,
    });
    match state.save_locked(&mut meta) {
        Ok(()) => write_json(200, &json!({"success": true, "version": version})),
        Err(e) => error_json(500, "delete_failed", &format!("cannot persist state: {e}")),
    }
}

fn mutate_directory_locked(
    _state: &AppState,
    meta: &mut crate::state::Metadata,
    path: &str,
    deleted: bool,
) -> DirectoryState {
    meta.next_change_id += 1;
    let version = meta.next_change_id.to_string();
    let ts = now();
    let st = DirectoryState {
        version: version.clone(),
        deleted,
        recycled: false,
        explicitly_trashed: false,
        modified_at: ts,
    };
    meta.directories.insert(path.to_string(), st.clone());
    meta.changes_mut().push(crate::state::Change {
        change_id: version.clone(),
        path: path.to_string(),
        from: String::new(),
        action: if deleted { "delete" } else { "mkdir" }.into(),
        version,
        hash: String::new(),
        is_directory: true,
        timestamp: ts,
    });
    st
}

/// Recycle every file below `physical`, archive its content, then remove the tree.
fn delete_tree_locked(
    state: &AppState,
    meta: &mut crate::state::Metadata,
    root: &str,
    physical: &Path,
) -> io::Result<()> {
    struct Target {
        path: String,
        physical: Option<std::path::PathBuf>,
        st: crate::state::FileState,
    }
    let mut files: Vec<Target> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut walked: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut stack = vec![physical.to_path_buf()];
    let mut walk_error: Option<io::Error> = None;
    while let Some(current) = stack.pop() {
        let read = match std::fs::read_dir(&current) {
            Ok(r) => r,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    walk_error = Some(e);
                }
                continue;
            }
        };
        for entry in read.flatten() {
            let p = entry.path();
            let rel = match crate::paths::rel_of(&state.root, &state.root_real, &p) {
                Some(r) => r,
                None => continue,
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                dirs.push(rel);
                stack.push(p);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let st = match meta.files.get(&rel) {
                Some(st) if !st.deleted && !st.hash.is_empty() => st.clone(),
                _ => {
                    let hash = file_hash(&p);
                    if hash.is_empty() {
                        return Err(io::Error::other(format!("cannot hash {rel}")));
                    }
                    let size = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
                    let modified = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .map(DateTime::<Utc>::from)
                        .unwrap_or_else(now);
                    meta.next_change_id += 1;
                    crate::state::FileState {
                        version: meta.next_change_id.to_string(),
                        hash,
                        size,
                        deleted: false,
                        recycled: false,
                        explicitly_trashed: false,
                        modified_at: modified,
                    }
                }
            };
            walked.insert(rel.clone());
            files.push(Target {
                path: rel,
                physical: Some(p),
                st,
            });
        }
    }
    if let Some(e) = walk_error {
        return Err(e);
    }
    // The state can know about children the disk does not; a row whose bytes vanished still has to
    // be retired with the folder.
    let mut extra: Vec<String> = meta
        .files
        .iter()
        .filter(|(p, st)| !st.deleted && subtree_of(p, root) && !walked.contains(*p))
        .map(|(p, _)| p.clone())
        .collect();
    extra.sort();
    for path in extra {
        let st = meta.files[&path].clone();
        files.push(Target {
            path,
            physical: None,
            st,
        });
    }
    let mut extra_dirs: Vec<String> = meta
        .directories
        .iter()
        .filter(|(p, d)| !d.deleted && *p != root && subtree_of(p, root) && !dirs.contains(p))
        .map(|(p, _)| p.clone())
        .collect();
    extra_dirs.sort();
    dirs.extend(extra_dirs);

    let next_id = meta.next_change_id;
    let mut added: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for target in &files {
        let before = meta.versions.get(&target.path).map(|v| v.len()).unwrap_or(0);
        let source = target.physical.clone().unwrap_or_default();
        match state.archive_locked(meta, &target.path, &source, &target.st) {
            Ok(()) | Err(crate::server::ArchiveError::NothingToArchive) => {}
            Err(crate::server::ArchiveError::Io(e)) => {
                for (path, count) in added {
                    if let Some(entries) = meta.versions.get_mut(&path) {
                        entries.truncate(count);
                        if entries.is_empty() {
                            meta.versions.remove(&path);
                        }
                    }
                }
                meta.next_change_id = next_id;
                return Err(io::Error::other(format!("archive {}: {e}", target.path)));
            }
        }
        added.entry(target.path.clone()).or_insert(before);
    }
    if let Err(e) = std::fs::remove_dir_all(physical) {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(io::Error::other(format!("remove {root}: {e}")));
        }
    }
    let ts = now();
    for target in &files {
        meta.next_change_id += 1;
        let version = meta.next_change_id.to_string();
        meta.files.insert(
            target.path.clone(),
            crate::state::FileState {
                version: version.clone(),
                hash: String::new(),
                size: 0,
                deleted: true,
                recycled: true,
                explicitly_trashed: false,
                modified_at: ts,
            },
        );
        meta.changes_mut().push(crate::state::Change {
            change_id: version.clone(),
            path: target.path.clone(),
            from: String::new(),
            action: "delete".into(),
            version,
            hash: String::new(),
            is_directory: false,
            timestamp: ts,
        });
    }
    for path in dirs.iter().rev() {
        meta.next_change_id += 1;
        let version = meta.next_change_id.to_string();
        meta.directories.insert(
            path.clone(),
            DirectoryState {
                version: version.clone(),
                deleted: true,
                recycled: true,
                explicitly_trashed: false,
                modified_at: ts,
            },
        );
        meta.changes_mut().push(crate::state::Change {
            change_id: version.clone(),
            path: path.clone(),
            from: String::new(),
            action: "delete".into(),
            version,
            hash: String::new(),
            is_directory: true,
            timestamp: ts,
        });
    }
    Ok(())
}

// ---- version history ---------------------------------------------------------------------

pub async fn versions(state: &AppState, req: Request<Body>) -> Response {
    match *req.method() {
        Method::GET => {
            let raw = crate::http_ext::query_value(req.uri().query(), "path");
            let Ok(path) = clean_path(&raw) else {
                return error_json(400, "invalid_path", "invalid path");
            };
            if path.is_empty() {
                return error_json(400, "invalid_path", "invalid path");
            }
            let meta = state.meta.lock().unwrap();
            // Go did `append([]versionEntry(nil), ...)`, which stays nil for an unknown path and
            // marshals as `null`. The client tests for null, so an empty array is not equivalent.
            let list = meta.versions.get(&path).cloned();
            write_json(200, &json!({"path": path, "versions": list}))
        }
        Method::POST => {
            #[derive(serde::Deserialize)]
            struct In {
                #[serde(default)]
                path: String,
                #[serde(default)]
                version: String,
            }
            let Ok(input) = read_json::<In>(req, 1 << 20).await else {
                return error_json(400, "invalid_json", "path and version required");
            };
            let Ok(path) = clean_path(&input.path) else {
                return error_json(404, "not_found", "version not found");
            };
            if path.is_empty() {
                return error_json(404, "not_found", "version not found");
            }
            let mut meta = state.meta.lock().unwrap();
            match state.restore_version_locked(&mut meta, &path, &input.version) {
                Ok(st) => {
                    let saved = state.save_locked(&mut meta);
                    if saved.is_err() {
                        return error_json(500, "storage_error", "cannot persist state");
                    }
                    write_json(200, &json!({"path": path, "version": st.version}))
                }
                Err(_) => error_json(404, "not_found", "version not found"),
            }
        }
        _ => error_json(405, "method_not_allowed", "GET or POST required"),
    }
}

/// The legacy timestamp-cursor endpoint, `/api/sync/changes`.
pub async fn changes_legacy(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let since = crate::http_ext::query_value(req.uri().query(), "since");
    let after: i64 = if since.is_empty() {
        0
    } else {
        match DateTime::parse_from_rfc3339(&since) {
            Ok(t) => t.timestamp_nanos_opt().unwrap_or(0),
            Err(_) => return error_json(400, "invalid_since", "since must be RFC3339"),
        }
    };
    let meta = state.meta.lock().unwrap();
    let out: Vec<Value> = meta
        .changes()
        .iter()
        .filter(|c| c.timestamp.timestamp_nanos_opt().unwrap_or(0) > after)
        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
        .collect();
    write_json(200, &json!({"changes": out}))
}
