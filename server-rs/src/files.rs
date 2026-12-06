//! The web client's file API: list, multipart upload, download, zip, delete, batch delete. These are
//! the legacy shapes (`/api/files/*`) kept alongside the sync protocol, so the web UI never has to
//! know about versions and cursors.

use std::io::Write;
use std::path::Path;

use axum::body::Body;
use axum::extract::multipart::Multipart;
use axum::extract::FromRequest;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::http::error_json;
use crate::http_ext::{read_json, serve_file};
use crate::paths::{clean_path, parent_dir, path_name};
use crate::server::{file_hash, now, quote, AppState};

use crate::state::{FileState, VersionEntry};
use crate::v1::{conditional, tempfile_in};

pub async fn list(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let requested = crate::http_ext::query_value(req.uri().query(), "path");
    let Ok(physical) = state.safe_path(&requested, true) else {
        return error_json(404, "not_found", "directory not found");
    };
    let wanted = requested.trim_matches('/').to_string();
    let root_dir = physical == state.root_real || physical == state.root;

    let mut out: Vec<Value> = Vec::new();
    {
        let meta = state.meta.lock().unwrap();
        // A row says so when a share link points at it, so the owner can see what is public.
        let shared: std::collections::HashSet<&str> =
            meta.shares.values().map(|sh| sh.path.as_str()).collect();
        for (path, st) in &meta.files {
            if st.deleted {
                continue;
            }
            let in_dir = parent_dir(path) == wanted || (root_dir && !path.contains('/'));
            if !in_dir {
                continue;
            }
            out.push(json!({
                "name": path_name(path),
                "path": path,
                "is_directory": false,
                "shared": shared.contains(path.as_str()),
                "version": st.version,
                "etag": quote(&st.version),
                "hash": st.hash,
                "size": st.size,
                "modified_at": st.modified_at,
                "comments": meta.comments.get(path).map(|c| c.len()).unwrap_or(0),
            }));
        }
        for (path, dir) in &meta.directories {
            if dir.deleted {
                continue;
            }
            let in_dir = parent_dir(path) == wanted || (root_dir && !path.contains('/'));
            if !in_dir {
                continue;
            }
            out.push(json!({
                "name": path_name(path),
                "path": path,
                "is_directory": true,
                "version": dir.version,
                "etag": quote(&dir.version),
                "size": 0,
                "modified_at": dir.modified_at,
            }));
        }
    }
    // The disk can hold entries state has never recorded; list them too, with whatever state says.
    if let Ok(entries) = std::fs::read_dir(&physical) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.to_lowercase().starts_with(".nodrive") || name.starts_with(".upload-") {
                continue;
            }
            let rel = match crate::paths::rel_of(&state.root, &state.root_real, &entry.path()) {
                Some(r) => r,
                None => continue,
            };
            let st = {
                let meta = state.meta.lock().unwrap();
                if entry.path().is_dir() {
                    match meta.directories.get(&rel) {
                        Some(dir) => FileState {
                            version: dir.version.clone(),
                            hash: String::new(),
                            size: 0,
                            deleted: dir.deleted,
                            recycled: false,
                            explicitly_trashed: false,
                            modified_at: dir.modified_at,
                        },
                        None => FileState::empty(),
                    }
                } else {
                    meta.files.get(&rel).cloned().unwrap_or_else(FileState::empty)
                }
            };
            if st.deleted {
                continue;
            }
            let mut item = json!({
                "name": name,
                "path": rel,
                "is_directory": entry.path().is_dir(),
                "version": st.version,
                "etag": quote(&st.version),
                "hash": st.hash,
            });
            if let Ok(info) = entry.metadata() {
                item["size"] = json!(info.len());
                if let Ok(modified) = info.modified() {
                    item["modified_at"] = json!(DateTime::<Utc>::from(modified));
                }
            }
            out.push(item);
        }
    }
    // One row per case-folded path: a case-insensitive client cannot show two.
    let mut seen = std::collections::HashSet::new();
    out.retain(|item| {
        let key = item["path"].as_str().unwrap_or("").to_lowercase();
        seen.insert(key)
    });
    crate::http::write_json(200, &json!({"files": out}))
}

pub async fn upload(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    let Ok(multipart) = Multipart::from_request(req, &()).await else {
        return error_json(400, "invalid_form", "multipart form required");
    };
    upload_multipart(state, multipart).await
}

async fn upload_multipart(state: &AppState, mut multipart: Multipart) -> Response {
    let mut form_path = String::new();
    let mut filename = String::new();
    let mut staged: Option<std::path::PathBuf> = None;
    let mut staged_dir: Option<std::path::PathBuf> = None;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => return error_json(400, "invalid_form", "multipart form required"),
        };
        let name = field.name().unwrap_or("").to_string();
        if name == "path" {
            form_path = match field.text().await {
                Ok(v) => v,
                Err(_) => return error_json(400, "invalid_form", "multipart form required"),
            };
            continue;
        }
        if name != "file" {
            continue;
        }
        filename = field.file_name().unwrap_or("").to_string();
        // The directory has to exist before the temp file can sit beside its destination, and the
        // destination is only known after the path is assembled, so the body lands in STATE_DIR and
        // is renamed into place on commit.
        let dir = state.state_dir.clone();
        let Ok(tmp) = tempfile_in(&dir, ".upload-") else {
            return error_json(500, "storage_error", "cannot create temporary file");
        };
        let (n, too_large) =
            match crate::http_ext::stream_chunks_to_file(field, &tmp, state.cfg.max_upload).await {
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
        staged = Some(tmp);
        staged_dir = Some(dir);
        let _ = n;
    }

    let Some(tmp) = staged else {
        return error_json(400, "missing_file", "file is required");
    };
    let combined = if form_path.is_empty() {
        filename.clone()
    } else {
        format!("{}/{}", form_path.trim_end_matches('/'), filename)
    };
    let Ok(path) = clean_path(&combined) else {
        let _ = std::fs::remove_file(&tmp);
        return error_json(400, "invalid_path", "invalid path");
    };
    if path.is_empty() {
        let _ = std::fs::remove_file(&tmp);
        return error_json(400, "invalid_path", "invalid path");
    }
    let path = state.canonical(&path);
    let Ok(physical) = state.safe_path(&path, false) else {
        let _ = std::fs::remove_file(&tmp);
        return error_json(400, "invalid_path", "invalid path");
    };
    if let Some(parent) = physical.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Rename into place first: the commit step renames a temporary itself, so give it one that lives
    // on the destination volume.
    let destination_dir = physical.parent().unwrap_or(&state.state_dir);
    let Ok(local_tmp) = tempfile_in(destination_dir, ".upload-") else {
        let _ = std::fs::remove_file(&tmp);
        return error_json(500, "storage_error", "cannot create temporary file");
    };
    if let Err(e) = std::fs::copy(&tmp, &local_tmp) {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&local_tmp);
        return error_json(500, "storage_error", &format!("cannot store upload: {e}"));
    }
    let _ = std::fs::remove_file(&tmp);
    let _ = staged_dir;
    let size = std::fs::metadata(&local_tmp).map(|m| m.len() as i64).unwrap_or(0);
    let hash = file_hash(&local_tmp);
    let result = {
        let mut meta = state.meta.lock().unwrap();
        commit_legacy_put(state, &mut meta, &path, &physical, &local_tmp, &hash, size)
    };
    let _ = std::fs::remove_file(&local_tmp);
    match result {
        Ok(st) => crate::http::write_json(
            200,
            &json!({"path": path, "name": filename, "size": size, "hash": st.hash, "modified_at": st.modified_at}),
        ),
        Err(e) => error_json(500, "storage_error", &format!("cannot persist state: {e}")),
    }
}

fn commit_legacy_put(
    state: &AppState,
    meta: &mut crate::state::Metadata,
    path: &str,
    destination: &Path,
    temporary: &Path,
    hash: &str,
    size: i64,
) -> std::io::Result<FileState> {
    // A recycled row here means the old copy is still in the bin; overwriting it loses the archive.
    if let Some(owner) = crate::server::trash_conflict_locked(meta, path, "") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{owner} is still in the trash"),
        ));
    }
    if let Some(current) = meta.files.get(path).cloned() {
        if !current.deleted {
            match state.archive_locked(meta, path, destination, &current) {
                Ok(()) | Err(crate::server::ArchiveError::NothingToArchive) => {}
                Err(crate::server::ArchiveError::Io(e)) => return Err(e),
            }
            if let Err(e) = std::fs::remove_file(destination) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e);
                }
            }
        }
    }
    std::fs::rename(temporary, destination)?;
    crate::server::revive_ancestors_locked(meta, path);
    state.mutate_locked(meta, path, "upload", hash, size)
}

pub async fn download(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let raw = crate::http_ext::query_value(req.uri().query(), "path");
    let Ok(path) = clean_path(&raw) else {
        return error_json(404, "not_found", "file not found");
    };
    let path = state.canonical(&path);
    let st = {
        let meta = state.meta.lock().unwrap();
        meta.files.get(&path).cloned()
    };
    let Some(st) = st else {
        return error_json(404, "not_found", "file not found");
    };
    if st.deleted || !conditional(req.headers(), &st.version) {
        return error_json(404, "not_found", "file not found");
    }
    let Ok(physical) = state.safe_path(&path, true) else {
        return error_json(404, "not_found", "file not found");
    };
    let mut extra = HeaderMap::new();
    extra.insert(header::ETAG, quote(&st.version).parse().unwrap());
    extra.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    serve_file(req.method(), req.headers(), &physical, extra).await
}

pub async fn download_zip(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    // `read_json` consumes the request, so the method and headers a range download needs are copied
    // out first.
    let method = req.method().clone();
    let headers = req.headers().clone();
    #[derive(serde::Deserialize)]
    struct In {
        #[serde(default)]
        paths: Vec<String>,
    }
    let Ok(input) = read_json::<In>(req, 1 << 20).await else {
        return error_json(400, "invalid_json", "non-empty paths array required");
    };
    if input.paths.is_empty() {
        return error_json(400, "invalid_json", "non-empty paths array required");
    }
    struct Entry {
        zip_path: String,
        physical: std::path::PathBuf,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (files, dirs) = {
        let meta = state.meta.lock().unwrap();
        (
            meta.files.clone(),
            meta.directories
                .iter()
                .filter(|(_, d)| !d.deleted)
                .map(|(p, _)| p.clone())
                .collect::<std::collections::HashSet<_>>(),
        )
    };
    for raw in &input.paths {
        let Ok(path) = clean_path(raw) else {
            return error_json(400, "invalid_path", "paths must be safe and unique");
        };
        if path.is_empty() || !seen.insert(path.clone()) {
            return error_json(400, "invalid_path", "paths must be safe and unique");
        }
        if let Some(st) = files.get(&path) {
            if !st.deleted {
                let Ok(physical) = state.safe_path(&path, true) else {
                    return error_json(404, "not_found", &format!("{path} not found"));
                };
                entries.push(Entry {
                    zip_path: path,
                    physical,
                });
                continue;
            }
        }
        let prefix = format!("{path}/");
        let has_prefix = files
            .iter()
            .any(|(fp, st)| !st.deleted && fp.starts_with(&prefix));
        if dirs.contains(&path) || has_prefix {
            let mut found = false;
            let mut members: Vec<(&String, &FileState)> = files
                .iter()
                .filter(|(fp, st)| !st.deleted && fp.starts_with(&prefix))
                .collect();
            members.sort_by(|a, b| a.0.cmp(b.0));
            for (fp, _) in members {
                let Ok(physical) = state.safe_path(fp, true) else {
                    continue;
                };
                entries.push(Entry {
                    zip_path: fp.clone(),
                    physical,
                });
                found = true;
            }
            if !found {
                return error_json(404, "not_found", &format!("{path} is empty"));
            }
            continue;
        }
        return error_json(404, "not_found", &format!("{path} not found"));
    }
    if entries.is_empty() {
        return error_json(404, "not_found", "nothing to download");
    }
    let Ok(tmp) = tempfile_in(&state.state_dir, "download-") else {
        return error_json(500, "zip_failed", "cannot create archive");
    };
    let archive_path = tmp.with_extension("zip");
    let pairs: Vec<(String, std::path::PathBuf)> = entries
        .into_iter()
        .map(|e| (e.zip_path, e.physical))
        .collect();
    let archive = build_zip(&pairs, &archive_path);
    let _ = std::fs::remove_file(&tmp);
    if let Err((status, message)) = archive {
        let _ = std::fs::remove_file(&archive_path);
        return error_json(status, "zip_failed", &message);
    }
    let mut extra = HeaderMap::new();
    extra.insert(
        header::CONTENT_TYPE,
        "application/zip".parse().unwrap(),
    );
    extra.insert(
        header::CONTENT_DISPOSITION,
        "attachment; filename=\"nodrive-download.zip\"".parse().unwrap(),
    );
    let response = serve_file(&method, &headers, &archive_path, extra).await;
    let _ = std::fs::remove_file(&archive_path);
    response
}

fn build_zip(
    entries: &[(String, std::path::PathBuf)],
    destination: &Path,
) -> Result<(), (u16, String)> {
    let file = std::fs::File::create(destination).map_err(|_| (500, "cannot create archive".to_string()))?;
    let mut zw = zip::ZipWriter::new(file);
    let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut used: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (zip_path, physical) in entries {
        let count = used.entry(zip_path.clone()).or_insert(0);
        let mut name = zip_path.clone();
        if *count > 0 {
            let ext = Path::new(zip_path)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let stem = zip_path.trim_end_matches(&ext);
            name = format!("{stem} ({count}){ext}");
        }
        *count += 1;
        let Ok(bytes) = std::fs::read(physical) else {
            return Err((409, format!("{zip_path} disappeared")));
        };
        let modified = std::fs::metadata(physical)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| {
                let d = m.duration_since(std::time::UNIX_EPOCH).ok()?;
                DateTime::<Utc>::from_timestamp(d.as_secs() as i64, 0)
            })
            .unwrap_or_else(now);
        let options = options.last_modified_time(
            zip::DateTime::from_date_and_time(
                modified.year() as u16,
                modified.month() as u8,
                modified.day() as u8,
                modified.hour() as u8,
                modified.minute() as u8,
                modified.second() as u8,
            )
            .unwrap_or_default(),
        );
        if zw.start_file(&name, options).is_err() {
            return Err((500, format!("cannot read {zip_path}")));
        }
        if let Err(e) = zw.write_all(&bytes) {
            return Err((500, format!("cannot read {zip_path}: {e}")));
        }
    }
    zw.finish().map_err(|_| (500, "cannot finish archive".to_string()))?;
    Ok(())
}

use chrono::Datelike;
use chrono::Timelike;

pub async fn delete(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::DELETE {
        return crate::http::method_not_allowed("DELETE required");
    }
    let raw = crate::http_ext::query_value(req.uri().query(), "path");
    let Ok(path) = clean_path(&raw) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    if path.is_empty() {
        return error_json(400, "invalid_path", "invalid path");
    }
    let path = state.canonical(&path);
    let st = {
        let meta = state.meta.lock().unwrap();
        meta.files.get(&path).cloned()
    };
    let Some(st) = st.filter(|s| !s.deleted) else {
        return error_json(404, "not_found", "file not found");
    };
    let Ok(physical) = state.safe_path(&path, true) else {
        return error_json(404, "not_found", "file not found");
    };
    let result = {
        let mut meta = state.meta.lock().unwrap();
        state.commit_v1_delete(&mut meta, &path, &physical, &st.version)
    };
    match result {
        Ok(ns) => crate::http::write_json(200, &json!({"success": true, "version": ns.version})),
        Err(e) => error_json(500, "delete_failed", &format!("cannot delete file or persist state: {e:?}")),
    }
}

pub async fn batch_delete(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    #[derive(serde::Deserialize)]
    struct In {
        #[serde(default)]
        paths: Vec<String>,
    }
    let Ok(input) = read_json::<In>(req, 1 << 20).await else {
        return error_json(400, "invalid_json", "non-empty paths array required");
    };
    if input.paths.is_empty() {
        return error_json(400, "invalid_json", "non-empty paths array required");
    }
    struct Item {
        path: String,
        physical: std::path::PathBuf,
        backup: Option<std::path::PathBuf>,
        state: FileState,
        prev_versions: Vec<VersionEntry>,
        blobs: Vec<String>,
    }
    let mut items: Vec<Item> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut meta = state.meta.lock().unwrap();
    for raw in &input.paths {
        let Ok(path) = clean_path(raw) else {
            return error_json(400, "invalid_path", "paths must be safe and unique");
        };
        if path.is_empty() || !seen.insert(path.clone()) {
            return error_json(400, "invalid_path", "paths must be safe and unique");
        }
        let st = meta.files.get(&path).cloned();
        let physical = state.safe_path(&path, true);
        let regular = physical
            .as_ref()
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.is_file())
            .unwrap_or(false);
        match st {
            Some(st) if !st.deleted && physical.is_ok() && regular => {
                items.push(Item {
                    path,
                    physical: physical.unwrap(),
                    backup: None,
                    state: st,
                    prev_versions: Vec::new(),
                    blobs: Vec::new(),
                });
            }
            _ => return error_json(404, "not_found", &format!("{path} not found")),
        }
    }
    let Ok(stage) = tempfile_in(&state.state_dir, "batch-delete-") else {
        return error_json(500, "delete_failed", "batch delete failed");
    };
    let stage_dir = stage.with_extension(format!("d{}", crate::auth::new_session_id()));
    if std::fs::create_dir_all(&stage_dir).is_err() {
        return error_json(500, "delete_failed", "batch delete failed");
    }
    let _ = std::fs::remove_file(&stage);
    for (i, item) in items.iter_mut().enumerate() {
        let backup = stage_dir.join(i.to_string());
        if std::fs::copy(&item.physical, &backup).is_err() {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return error_json(500, "delete_failed", "batch delete failed");
        }
        item.backup = Some(backup);
    }
    let base_changes = meta.changes().len();
    let base_next_id = meta.next_change_id;

    let rollback = |meta: &mut crate::state::Metadata, failed: usize, items: &[Item]| {
        let failed = failed.min(items.len());
        for item in items.iter().take(failed) {
            if std::fs::metadata(&item.physical).is_err() {
                if let Some(parent) = item.physical.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Some(backup) = &item.backup {
                    let _ = std::fs::copy(backup, &item.physical);
                }
            }
            meta.files.insert(item.path.clone(), item.state.clone());
            let keep: std::collections::HashSet<&String> =
                item.prev_versions.iter().map(|v| &v.blob).collect();
            if let Some(current) = meta.versions.get(&item.path) {
                for v in current {
                    if !keep.contains(&v.blob) {
                        let _ = std::fs::remove_file(state.versions_dir().join(&v.blob));
                    }
                }
            }
            if item.prev_versions.is_empty() {
                meta.versions.remove(&item.path);
            } else {
                meta.versions.insert(item.path.clone(), item.prev_versions.clone());
            }
            for blob in &item.blobs {
                if !keep.contains(blob) {
                    let _ = std::fs::remove_file(state.versions_dir().join(blob));
                }
            }
        }
        if meta.changes().len() > base_changes {
            let changes = meta.changes_mut();
            changes.truncate(base_changes);
        }
        meta.next_change_id = base_next_id;
        let _ = state.save_locked(meta);
    };

    for i in 0..items.len() {
        let prev = meta.versions.get(&items[i].path).cloned().unwrap_or_default();
        items[i].prev_versions = prev.clone();
        let before: std::collections::HashSet<String> = prev.iter().map(|v| v.blob.clone()).collect();
        let backup = items[i].backup.clone().unwrap_or_default();
        let state_row = items[i].state.clone();
        match state.archive_locked(&mut meta, &items[i].path, &backup, &state_row) {
            Ok(()) | Err(crate::server::ArchiveError::NothingToArchive) => {}
            Err(_) => {
                rollback(&mut meta, i, &items);
                let _ = std::fs::remove_dir_all(&stage_dir);
                return error_json(500, "delete_failed", "batch delete failed");
            }
        }
        if let Some(entries) = meta.versions.get(&items[i].path) {
            let added: Vec<String> = entries
                .iter()
                .filter(|v| !before.contains(&v.blob))
                .map(|v| v.blob.clone())
                .collect();
            items[i].blobs = added;
        }
    }
    for i in 0..items.len() {
        if std::fs::remove_file(&items[i].physical).is_err() {
            rollback(&mut meta, i, &items);
            let _ = std::fs::remove_dir_all(&stage_dir);
            return error_json(500, "delete_failed", "batch delete failed");
        }
        meta.next_change_id += 1;
        let version = meta.next_change_id.to_string();
        let ts = now();
        meta.files.insert(
            items[i].path.clone(),
            FileState {
                version: version.clone(),
                hash: String::new(),
                size: 0,
                deleted: true,
                recycled: true,
                explicitly_trashed: true,
                modified_at: ts,
            },
        );
        meta.changes_mut().push(crate::state::Change {
            change_id: version.clone(),
            path: items[i].path.clone(),
            from: String::new(),
            action: "delete".into(),
            version,
            hash: String::new(),
            is_directory: false,
            timestamp: ts,
        });
    }
    if state.save_locked(&mut meta).is_err() {
        rollback(&mut meta, items.len(), &items);
        let _ = std::fs::remove_dir_all(&stage_dir);
        return error_json(500, "delete_failed", "batch delete failed");
    }
    let _ = std::fs::remove_dir_all(&stage_dir);
    let deleted: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
    crate::http::write_json(200, &json!({"deleted": deleted}))
}

pub fn stamped_response(status: StatusCode, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .body(Body::from(body))
        .unwrap()
}
