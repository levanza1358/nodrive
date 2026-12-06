//! Resumable uploads. A client posts `{path, size}` and gets a session; it then PUTs the file in
//! 1 MiB chunks, each carrying its `Content-Range`, and the last chunk commits through the same
//! conditional path a whole-file PUT uses. The session state is two files in `STATE_DIR/uploads`
//! (`<id>.json` and `<id>.data`), which is what lets an interrupted upload resume after a restart.

use std::path::Path;

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::json;

use crate::http::error_json;
use crate::http_ext::{content_length, header_str, read_json};
use crate::paths::clean_path;
use crate::server::{file_hash, now, quote, AppState, CommitError};
use crate::v1::tempfile_in;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct UploadSession {
    pub path: String,
    pub size: i64,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub async fn resumable(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    #[derive(serde::Deserialize)]
    struct In {
        path: String,
        size: i64,
    }
    let Ok(input) = read_json::<In>(req, 1 << 20).await else {
        return error_json(400, "invalid_json", "path and size required");
    };
    let Ok(path) = clean_path(&input.path) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    if path.is_empty() {
        return error_json(400, "invalid_path", "invalid path");
    }
    let path = state.canonical(&path);
    if state.safe_path(&path, false).is_err() {
        return error_json(400, "invalid_path", "invalid path");
    }
    if input.size <= 0 || state.cfg.exceeds_upload(input.size) {
        return error_json(413, "upload_too_large", "upload exceeds limit");
    }
    let dir = state.uploads_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return error_json(500, "storage_error", "cannot access upload sessions");
    }
    state.cleanup_uploads();
    let id = crate::auth::new_session_id();
    let session = UploadSession {
        path: path.clone(),
        size: input.size,
        created_at: Some(now()),
    };
    let meta = serde_json::to_vec(&session).unwrap_or_default();
    if std::fs::write(dir.join(format!("{id}.json")), meta).is_err()
        || std::fs::write(dir.join(format!("{id}.data")), b"").is_err()
    {
        let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
        return error_json(500, "storage_error", "cannot create upload session");
    }
    crate::http::write_json(
        201,
        &json!({"id": id, "path": path, "size": input.size, "offset": 0}),
    )
}

pub async fn resumable_id(state: &AppState, req: Request<Body>, id: &str) -> Response {
    if !crate::auth::valid_session_id(id) {
        return error_json(404, "not_found", "upload session not found");
    }
    let _upload = state.upload.lock().await;
    let dir = state.uploads_dir();
    let meta_path = dir.join(format!("{id}.json"));
    let data_path = dir.join(format!("{id}.data"));
    let Ok(bytes) = std::fs::read(&meta_path) else {
        return error_json(404, "not_found", "upload session not found");
    };
    let Ok(session) = serde_json::from_slice::<UploadSession>(&bytes) else {
        return error_json(404, "not_found", "upload session not found");
    };
    let Ok(info) = std::fs::metadata(&data_path) else {
        return error_json(404, "not_found", "upload session not found");
    };
    let method = req.method().clone();
    let headers = req.headers().clone();
    match method {
        Method::DELETE => {
            let _ = std::fs::remove_file(&meta_path);
            let _ = std::fs::remove_file(&data_path);
            Response::builder()
                .status(204)
                .body(Body::empty())
                .unwrap()
        }
        Method::GET => crate::http::write_json(
            200,
            &json!({"id": id, "path": session.path, "size": session.size, "offset": info.len()}),
        ),
        Method::PUT => {
            let offset = info.len() as i64;
            if offset < session.size {
                let Some((start, end, total)) = parse_content_range(&header_str(&headers, "content-range"))
                else {
                    return error_json(409, "invalid_range", "chunk must start at current offset and match session size");
                };
                if start != offset || total != session.size || end < start || end >= total {
                    return error_json(409, "invalid_range", "chunk must start at current offset and match session size");
                }
                let want = end - start + 1;
                let declared = content_length(&headers);
                if declared >= 0 && declared != want {
                    return error_json(400, "invalid_range", "chunk length does not match Content-Range");
                }
                if end + 1 == total
                    && header_str(&headers, "if-match").is_empty()
                    && header_str(&headers, "if-none-match") != "*"
                {
                    return error_json(
                        428,
                        "precondition_required",
                        "commit requires If-Match or If-None-Match: *",
                    );
                }
                let written = append_chunk(req, &data_path, want).await;
                match written {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = truncate_to(&data_path, offset as u64);
                        return error_json(400, "invalid_chunk", "cannot store complete chunk");
                    }
                    Err(e) => {
                        let _ = truncate_to(&data_path, offset as u64);
                        return error_json(400, "invalid_chunk", &format!("cannot store complete chunk: {e}"));
                    }
                }
                if end + 1 < total {
                    return crate::http::write_json(
                        200,
                        &json!({"id": id, "offset": end + 1, "size": total}),
                    );
                }
            } else if offset != session.size {
                return error_json(409, "invalid_range", "upload session exceeds declared size");
            } else if header_str(&headers, "if-match").is_empty()
                && header_str(&headers, "if-none-match") != "*"
            {
                return error_json(
                    428,
                    "precondition_required",
                    "commit requires If-Match or If-None-Match: *",
                );
            }
            commit_session(state, &session, &meta_path, &data_path, &headers).await
        }
        _ => error_json(405, "method_not_allowed", "GET, PUT, or DELETE required"),
    }
}

async fn append_chunk(req: Request<Body>, data_path: &Path, want: i64) -> std::io::Result<bool> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(data_path)
        .await?;
    let mut stream = req.into_body().into_data_stream();
    let mut written: i64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| std::io::Error::other(e.to_string()))?;
        let room = want + 1 - written;
        if room <= 0 {
            break;
        }
        let take = (chunk.len() as i64).min(room) as usize;
        file.write_all(&chunk[..take]).await?;
        written += take as i64;
    }
    file.flush().await?;
    Ok(written == want)
}

async fn commit_session(
    state: &AppState,
    session: &UploadSession,
    meta_path: &Path,
    data_path: &Path,
    headers: &HeaderMap,
) -> Response {
    let Ok(destination) = state.safe_path(&session.path, false) else {
        return error_json(500, "storage_error", "cannot create destination directory");
    };
    let Some(parent) = destination.parent() else {
        return error_json(500, "storage_error", "cannot create destination directory");
    };
    if std::fs::create_dir_all(parent).is_err() {
        return error_json(500, "storage_error", "cannot create destination directory");
    }
    let Ok(tmp) = tempfile_in(parent, ".upload-") else {
        return error_json(500, "storage_error", "cannot prepare upload");
    };
    if let Err(e) = std::fs::copy(data_path, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return error_json(500, "storage_error", &format!("cannot prepare upload: {e}"));
    }
    let hash = file_hash(data_path);
    let result = {
        let mut meta = state.meta.lock().unwrap();
        state.commit_v1_put(
            &mut meta,
            &session.path,
            &destination,
            &tmp,
            &hash,
            session.size,
            &header_str(headers, "if-match"),
            &header_str(headers, "if-none-match"),
        )
    };
    let _ = std::fs::remove_file(&tmp);
    match result {
        Ok(st) => {
            let _ = std::fs::remove_file(meta_path);
            let _ = std::fs::remove_file(data_path);
            let mut resp = crate::http::write_json(
                200,
                &json!({"path": session.path, "version": st.version, "size": session.size, "hash": hash}),
            );
            resp.headers_mut()
                .insert(header::ETAG, quote(&st.version).parse().unwrap());
            resp
        }
        Err(CommitError::Precondition(current)) => {
            crate::http::precondition_error_json("condition does not match current state", current.as_ref())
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

fn truncate_to(path: &Path, len: u64) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(len)
}

pub fn parse_content_range(value: &str) -> Option<(i64, i64, i64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: i64 = start.trim().parse().ok()?;
    let end: i64 = end.trim().parse().ok()?;
    let total: i64 = total.trim().parse().ok()?;
    if start < 0 || total <= 0 {
        return None;
    }
    Some((start, end, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_parsing() {
        assert_eq!(parse_content_range("bytes 0-1048575/9000000"), Some((0, 1048575, 9000000)));
        assert_eq!(parse_content_range("bytes 10-10/11"), Some((10, 10, 11)));
        assert_eq!(parse_content_range("bytes=0-1/2"), None);
        assert_eq!(parse_content_range("garbage"), None);
    }
}
