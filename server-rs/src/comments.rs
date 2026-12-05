//! Comments. A note pinned to a path, stored in the server state so it never syncs as a marker file.
//! Without accounts there is no author to record, which is why a comment carries only a body and a
//! timestamp.

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::json;

use crate::http::error_json;
use crate::http_ext::{query_value, read_json};
use crate::paths::clean_path;
use crate::server::{now, AppState};
use crate::state::Comment;

pub const COMMENT_MAX_BODY: usize = 4000;
pub const COMMENT_MAX_PER_PATH: usize = 200;
pub const COMMENT_LIST_MAX: usize = 200;

pub async fn comments(state: &AppState, req: Request<Body>) -> Response {
    match *req.method() {
        Method::GET => {
            let raw = query_value(req.uri().query(), "path");
            let Ok(path) = clean_path(&raw) else {
                return error_json(400, "invalid_path", "path is required");
            };
            if path.is_empty() {
                return error_json(400, "invalid_path", "path is required");
            }
            let path = state.canonical(&path);
            let meta = state.meta.lock().unwrap();
            let mut list = meta.comments.get(&path).cloned().unwrap_or_default();
            if list.len() > COMMENT_LIST_MAX {
                list = list[list.len() - COMMENT_LIST_MAX..].to_vec();
            }
            crate::http::write_json(200, &json!({"comments": list}))
        }
        Method::POST => {
            #[derive(serde::Deserialize)]
            struct In {
                #[serde(default)]
                path: String,
                #[serde(default)]
                body: String,
            }
            let Ok(input) = read_json::<In>(req, 1 << 16).await else {
                return error_json(400, "invalid_json", "path and body are required");
            };
            let Ok(path) = clean_path(&input.path) else {
                return error_json(400, "invalid_path", "invalid path");
            };
            if path.is_empty() {
                return error_json(400, "invalid_path", "invalid path");
            }
            let path = state.canonical(&path);
            let body = input.body.trim().to_string();
            if body.is_empty() {
                return error_json(400, "invalid_body", "comment is empty");
            }
            if body.len() > COMMENT_MAX_BODY {
                return error_json(413, "comment_too_long", "comment is too long");
            }
            let id = crate::auth::new_session_id();
            let c = Comment {
                id: id.clone(),
                path: path.clone(),
                body,
                created_at: now(),
                resolved_at: None,
            };
            let mut meta = state.meta.lock().unwrap();
            // A comment is only allowed on something that exists; a typo must not leave an orphan
            // list nobody can open.
            let has_file = meta.files.get(&path).map(|s| !s.deleted).unwrap_or(false);
            let has_dir = meta.directories.get(&path).map(|d| !d.deleted).unwrap_or(false);
            if !has_file && !has_dir {
                return error_json(404, "not_found", "no such path");
            }
            if meta.comments.get(&path).map(|c| c.len()).unwrap_or(0) >= COMMENT_MAX_PER_PATH {
                return error_json(409, "too_many_comments", "this file has too many comments");
            }
            meta.comments.entry(path).or_default().push(c.clone());
            match state.save_locked(&mut meta) {
                Ok(()) => crate::http::write_json(201, &json!(c)),
                Err(e) => error_json(500, "storage_error", &format!("cannot persist state: {e}")),
            }
        }
        _ => error_json(405, "method_not_allowed", "GET or POST required"),
    }
}

/// `POST /api/v1/comments/<id>/resolve` and `DELETE /api/v1/comments/<id>`.
pub async fn comment_route(state: &AppState, req: Request<Body>, rest: &str) -> Response {
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.is_empty() || !crate::auth::valid_session_id(parts[0]) {
        return error_json(404, "not_found", "comment not found");
    }
    let id = parts[0];
    let resolve = parts.len() == 2 && parts[1] == "resolve";
    let mut meta = state.meta.lock().unwrap();
    let mut found: Option<(String, usize)> = None;
    for (path, list) in &meta.comments {
        if let Some(index) = list.iter().position(|c| c.id == id) {
            found = Some((path.clone(), index));
            break;
        }
    }
    let Some((path, index)) = found else {
        return error_json(404, "not_found", "comment not found");
    };
    if resolve && *req.method() == Method::POST {
        if let Some(list) = meta.comments.get_mut(&path) {
            list[index].resolved_at = Some(now());
        }
        let out = meta.comments[&path][index].clone();
        return match state.save_locked(&mut meta) {
            Ok(()) => crate::http::write_json(200, &json!(out)),
            Err(e) => error_json(500, "storage_error", &format!("cannot persist state: {e}")),
        };
    }
    if !resolve && *req.method() == Method::DELETE {
        let empty = {
            let list = meta.comments.get_mut(&path).unwrap();
            list.remove(index);
            list.is_empty()
        };
        if empty {
            meta.comments.remove(&path);
        }
        return match state.save_locked(&mut meta) {
            Ok(()) => crate::http::write_json(200, &json!({"id": id, "deleted": true})),
            Err(e) => error_json(500, "storage_error", &format!("cannot persist state: {e}")),
        };
    }
    error_json(405, "method_not_allowed", "POST .../resolve or DELETE required")
}
