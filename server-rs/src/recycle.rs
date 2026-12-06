//! The recycle bin. Only explicit roots are listed; a file deleted through a folder delete is
//! implicit and appears as part of its folder, so the bin shows one row instead of thousands.

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::json;

use crate::http::error_json;
use crate::http_ext::{query_value, read_json};
use crate::paths::clean_path;
use crate::server::AppState;

#[derive(serde::Serialize)]
struct RecycleEntry {
    path: String,
    version: String,
    #[serde(skip_serializing_if = "is_zero")]
    size: i64,
    is_directory: bool,
    modified_at: chrono::DateTime<chrono::Utc>,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

pub async fn recycle(state: &AppState, req: Request<Body>) -> Response {
    match *req.method() {
        Method::GET => {
            let meta = state.meta.lock().unwrap();
            let mut items: Vec<RecycleEntry> = Vec::new();
            for (path, st) in &meta.files {
                let mut size = st.size;
                if size == 0 {
                    // A delete replaces the row with a tombstone that no longer carries the size.
                    if let Some(vs) = meta.versions.get(path) {
                        if let Some(last) = vs.last() {
                            size = last.size;
                        }
                    }
                }
                let explicit = st.deleted && st.recycled && st.explicitly_trashed;
                let implicit = st.deleted
                    && st.recycled
                    && meta.versions.get(path).map(|v| !v.is_empty()).unwrap_or(false)
                    && !state.has_recycled_ancestor(&meta, path)
                    && state.deleted_parent(&meta, path).is_empty();
                if explicit || implicit {
                    items.push(RecycleEntry {
                        path: path.clone(),
                        version: st.version.clone(),
                        size,
                        is_directory: false,
                        modified_at: st.modified_at,
                    });
                }
            }
            for (path, dir) in &meta.directories {
                if dir.deleted && dir.recycled && dir.explicitly_trashed {
                    items.push(RecycleEntry {
                        path: path.clone(),
                        version: dir.version.clone(),
                        size: 0,
                        is_directory: true,
                        modified_at: dir.modified_at,
                    });
                }
            }
            drop(meta);
            items.sort_by(|a, b| {
                if a.is_directory != b.is_directory {
                    return b.is_directory.cmp(&a.is_directory);
                }
                a.path.cmp(&b.path)
            });
            crate::http::write_json(200, &json!({"files": items}))
        }
        Method::POST => {
            #[derive(serde::Deserialize)]
            struct In {
                #[serde(default)]
                path: String,
            }
            let Ok(input) = read_json::<In>(req, 1 << 20).await else {
                return error_json(400, "invalid_json", "path required");
            };
            let Ok(path) = clean_path(&input.path) else {
                return error_json(404, "not_found", "recycled item not found");
            };
            let mut meta = state.meta.lock().unwrap();
            let is_directory = meta
                .directories
                .get(&path)
                .map(|d| d.deleted && d.recycled)
                .unwrap_or(false);
            let result = if is_directory {
                match state.restore_subtree_locked(&mut meta, &path) {
                    Ok(()) => state.save_locked(&mut meta),
                    Err(e) => Err(e),
                }
            } else {
                let version = meta
                    .files
                    .get(&path)
                    .filter(|s| s.deleted && s.recycled)
                    .and_then(|_| meta.versions.get(&path))
                    .and_then(|v| v.last())
                    .map(|v| v.version.clone());
                match version {
                    Some(v) => match state.restore_version_locked(&mut meta, &path, &v) {
                        Ok(_) => state.save_locked(&mut meta),
                        Err(e) => Err(e),
                    },
                    None => return error_json(404, "not_found", "recycled item not found"),
                }
            };
            if let Err(e) = result {
                // A path reused while its old copy sat in the bin is a user-fixable conflict, not a
                // storage fault: the bin row stays put and the message says what to move.
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    return error_json(409, "restore_conflict", &format!("cannot restore item: {e}"));
                }
                return error_json(500, "restore_failed", &format!("cannot restore item: {e}"));
            }
            let version = if is_directory {
                meta.directories.get(&path).map(|d| d.version.clone()).unwrap_or_default()
            } else {
                meta.files.get(&path).map(|s| s.version.clone()).unwrap_or_default()
            };
            crate::http::write_json(
                200,
                &json!({"path": path, "version": version, "is_directory": is_directory}),
            )
        }
        Method::DELETE => {
            let raw = query_value(req.uri().query(), "path");
            let mut meta = state.meta.lock().unwrap();
            // No `path` empties the bin in one lock and one save. Doing it row by row through this
            // endpoint rewrites the whole metadata file per item, which is what made emptying a
            // thousand files take minutes.
            if raw.is_empty() {
                let roots = state.recycled_roots(&meta);
                if roots.is_empty() {
                    return crate::http::write_json(200, &json!({"purged": 0}));
                }
                state.purge_roots_locked(&mut meta, &roots);
                if let Err(e) = state.save_locked(&mut meta) {
                    return error_json(
                        500,
                        "storage_error",
                        &format!("cannot persist state: {e}"),
                    );
                }
                return crate::http::write_json(200, &json!({"purged": roots.len()}));
            }
            let Ok(path) = clean_path(&raw) else {
                return error_json(404, "not_found", "recycled item not found");
            };
            let known = meta
                .directories
                .get(&path)
                .map(|d| d.deleted && d.recycled)
                .unwrap_or(false)
                || meta
                    .files
                    .get(&path)
                    .map(|s| s.deleted && s.recycled)
                    .unwrap_or(false);
            if !known {
                return error_json(404, "not_found", "recycled item not found");
            }
            state.purge_subtree_locked(&mut meta, &path);
            if let Err(e) = state.save_locked(&mut meta) {
                return error_json(500, "storage_error", &format!("cannot persist state: {e}"));
            }
            crate::http::write_json(200, &json!({"success": true}))
        }
        _ => error_json(405, "method_not_allowed", "GET, POST, or DELETE required"),
    }
}
