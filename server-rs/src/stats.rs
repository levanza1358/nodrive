//! Storage dashboard and the activity feed. Numbers come from state, never from a disk walk: the
//! same rows the file list reports must be the ones the dashboard counts.

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::{json, Value};

use crate::http_ext::query_value;
use crate::server::AppState;

pub async fn storage_stats(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let meta = state.meta.lock().unwrap();
    let mut live_bytes: i64 = 0;
    let mut version_bytes: i64 = 0;
    let mut live_files = 0i64;
    let mut recycled_files = 0i64;
    let mut versions = 0i64;
    for st in meta.files.values() {
        if !st.deleted {
            live_files += 1;
            live_bytes += st.size;
        } else if st.recycled {
            recycled_files += 1;
        }
    }
    for entries in meta.versions.values() {
        versions += entries.len() as i64;
        for v in entries {
            version_bytes += v.size;
        }
    }
    // Per-folder totals answer "what is eating the disk". Only live files count; trash and versions
    // are reported separately, so a folder's number always matches what the file list shows.
    let mut folders: std::collections::BTreeMap<String, (i64, i64)> = std::collections::BTreeMap::new();
    for (p, st) in &meta.files {
        if st.deleted {
            continue;
        }
        let name = match p.find('/') {
            Some(i) => p[..i].to_string(),
            None => String::new(),
        };
        let bucket = folders.entry(name).or_default();
        bucket.0 += st.size;
        bucket.1 += 1;
    }
    drop(meta);
    let mut list: Vec<Value> = folders
        .into_iter()
        .map(|(path, (bytes, files))| json!({"path": path, "bytes": bytes, "files": files}))
        .collect();
    list.sort_by(|a, b| {
        let ab = a["bytes"].as_i64().unwrap_or(0);
        let bb = b["bytes"].as_i64().unwrap_or(0);
        bb.cmp(&ab).then_with(|| {
            a["path"]
                .as_str()
                .unwrap_or("")
                .cmp(b["path"].as_str().unwrap_or(""))
        })
    });
    list.truncate(20);
    crate::http::write_json(
        200,
        &json!({
            "live_files": live_files,
            "live_bytes": live_bytes,
            "recycled_files": recycled_files,
            "versions": versions,
            "version_bytes": version_bytes,
            "total_bytes": live_bytes + version_bytes,
            "folders": list,
        }),
    )
}

pub async fn activity(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let mut limit = 8usize;
    if let Ok(n) = query_value(req.uri().query(), "limit").parse::<usize>() {
        if n > 0 && n <= 50 {
            limit = n;
        }
    }
    let meta = state.meta.lock().unwrap();
    let mut changes: Vec<_> = meta.changes().to_vec();
    changes.reverse();
    changes.truncate(limit);
    crate::http::write_json(200, &json!({"changes": changes}))
}
