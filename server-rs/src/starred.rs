//! Starred paths and the recent list. A star is a personal marker, not content, so it lives in the
//! server state next to the shares and must never sync as a hidden file.

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::json;

use crate::http::error_json;
use crate::http_ext::{query_value, read_json};
use crate::paths::{clean_path, path_name};
use crate::server::AppState;

pub const STAR_LIMIT: usize = 500;

pub async fn starred(state: &AppState, req: Request<Body>) -> Response {
    match *req.method() {
        Method::GET => {
            let meta = state.meta.lock().unwrap();
            // A star on a deleted path is left in the list rather than removed: the file may come
            // back from the trash, and the star with it.
            let out: Vec<String> = meta
                .starred
                .iter()
                .filter(|path| {
                    meta.files.get(*path).map(|s| !s.deleted).unwrap_or(false)
                        || meta.directories.get(*path).map(|d| !d.deleted).unwrap_or(false)
                })
                .cloned()
                .collect();
            crate::http::write_json(200, &json!({"paths": out}))
        }
        Method::POST | Method::DELETE => {
            let posting = *req.method() == Method::POST;
            #[derive(serde::Deserialize)]
            struct In {
                #[serde(default)]
                path: String,
            }
            let Ok(input) = read_json::<In>(req, 1 << 16).await else {
                return error_json(400, "invalid_json", "request must be JSON");
            };
            let Ok(path) = clean_path(&input.path) else {
                return error_json(400, "invalid_path", "invalid path");
            };
            if path.is_empty() {
                return error_json(400, "invalid_path", "invalid path");
            }
            let path = state.canonical(&path);
            let mut meta = state.meta.lock().unwrap();
            let present = meta.starred.iter().any(|p| *p == path);
            let mut changed = false;
            if posting && present {
                // Idempotent: a double click costs nothing.
            } else if posting && meta.starred.len() >= STAR_LIMIT {
                return error_json(409, "too_many_starred", "too many starred paths");
            } else if posting {
                meta.starred.push(path.clone());
                changed = true;
            } else if present {
                meta.starred.retain(|p| *p != path);
                changed = true;
            }
            if changed {
                if let Err(e) = state.save_locked(&mut meta) {
                    return error_json(500, "storage_error", &format!("cannot persist state: {e}"));
                }
            }
            crate::http::write_json(200, &json!({"path": path, "starred": posting}))
        }
        _ => error_json(405, "method_not_allowed", "GET, POST or DELETE required"),
    }
}

/// "What did I touch last", newest first, from the change log. Deletions are skipped: the list is for
/// opening a file again.
pub async fn recent(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let mut limit = 20usize;
    if let Ok(n) = query_value(req.uri().query(), "limit").parse::<usize>() {
        if n > 0 && n <= 100 {
            limit = n;
        }
    }
    let meta = state.meta.lock().unwrap();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut items = Vec::new();
    for c in meta.changes().iter().rev() {
        if items.len() >= limit {
            break;
        }
        if c.action.starts_with("delete") || seen.contains(&c.path) {
            continue;
        }
        let Some(st) = meta.files.get(&c.path).filter(|s| !s.deleted) else {
            continue;
        };
        seen.insert(c.path.clone());
        items.push(json!({
            "path": c.path,
            "name": path_name(&c.path),
            "is_directory": false,
            "size": st.size,
            "version": st.version,
            "modified_at": st.modified_at,
        }));
    }
    crate::http::write_json(200, &json!({"files": items}))
}
