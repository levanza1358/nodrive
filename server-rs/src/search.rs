//! Search. Name matching is a substring scan over the state; content matching is opt-in because it
//! reads (or re-reads) one document per live file, which must not run under the state lock.

use std::path::Path;

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::{json, Value};

use crate::http::error_json;
use crate::http_ext::query_value;
use crate::paths::path_name;
use crate::server::AppState;

pub async fn search(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let q = query_value(req.uri().query(), "q").trim().to_lowercase();
    if q.is_empty() {
        return error_json(400, "invalid_query", "q required");
    }
    let content = query_value(req.uri().query(), "content") == "1";

    let mut out: Vec<Value> = Vec::new();
    let mut matched: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut candidates: Vec<(String, String)> = Vec::new();
    let mut folders: Vec<Value> = Vec::new();
    {
        let meta = state.meta.lock().unwrap();
        for (p, st) in &meta.files {
            if st.deleted || !p.to_lowercase().contains(&q) {
                continue;
            }
            out.push(json!({
                "name": path_name(p),
                "path": p,
                "is_directory": false,
                "version": st.version,
                "hash": st.hash,
                "size": st.size,
                "modified_at": st.modified_at,
            }));
            matched.insert(p.clone());
        }
        if content {
            // A snapshot, so extraction can run outside the lock: a deep search can take a second and
            // would otherwise block every upload on the server.
            for (p, st) in &meta.files {
                if st.deleted || matched.contains(p) {
                    continue;
                }
                if candidates.len() >= crate::content::SEARCH_MAX_SCAN {
                    break;
                }
                candidates.push((p.clone(), st.version.clone()));
            }
        }
        for (p, st) in &meta.directories {
            if st.deleted || !p.to_lowercase().contains(&q) {
                continue;
            }
            folders.push(json!({
                "name": path_name(p),
                "path": p,
                "is_directory": true,
                "version": st.version,
                "modified_at": st.modified_at,
            }));
        }
    }
    for (path, version) in candidates {
        let text = crate::content::content_text(state, &path, &version);
        if text.is_empty() || !text.to_lowercase().contains(&q) {
            continue;
        }
        let st = {
            let meta = state.meta.lock().unwrap();
            meta.files.get(&path).cloned()
        };
        let Some(st) = st.filter(|s| !s.deleted) else {
            continue;
        };
        out.push(json!({
            "name": path_name(&path),
            "path": path,
            "is_directory": false,
            "version": st.version,
            "hash": st.hash,
            "size": st.size,
            "modified_at": st.modified_at,
            "matched": "content",
        }));
    }
    out.extend(folders);
    out.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["path"].as_str().unwrap_or(""))
    });
    crate::http::write_json(200, &json!({"files": out}))
}

pub fn unused(_: &Path) {}
