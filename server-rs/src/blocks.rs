//! Delta upload. A large file is cut into fixed 4 MiB blocks; the client sends only the block hashes,
//! the server answers which ones it lacks, and only those are uploaded. The block store is a cache:
//! losing it costs bandwidth, never data, which is why it is pruned by age instead of kept in step
//! with the version history.

use std::io::Read;
use std::path::Path;

use axum::body::Body;
use axum::http::{header, Method, Request};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::json;

use crate::http::error_json;
use crate::http_ext::{content_length, header_str, read_json};
use crate::paths::clean_path;
use crate::server::{file_hash, now, quote, AppState, CommitError};
use crate::v1::tempfile_in;

pub const BLOCK_SIZE: i64 = 4 << 20;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct BlockSession {
    pub path: String,
    pub size: i64,
    pub hash: String,
    pub blocks: Vec<String>,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// How many blocks a size needs; a short last block still counts as one.
pub fn block_count(size: i64) -> usize {
    if size <= 0 {
        return 0;
    }
    ((size + BLOCK_SIZE - 1) / BLOCK_SIZE) as usize
}

/// The byte length of one block: every block is full except the last.
pub fn block_length(size: i64, index: usize) -> i64 {
    let start = index as i64 * BLOCK_SIZE;
    let left = size - start;
    if left > BLOCK_SIZE {
        BLOCK_SIZE
    } else {
        left.max(0)
    }
}

/// True when the store holds this block, refreshing its timestamp so a block still in use is not
/// pruned as stale.
fn has_block(state: &AppState, hash: &str) -> bool {
    let path = state.block_store_dir().join(hash.to_lowercase());
    if std::fs::metadata(&path).is_err() {
        return false;
    }
    // Refresh the timestamp so a block still in use is not pruned as stale.
    if let Ok(file) = std::fs::File::options().write(true).open(&path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    true
}

pub async fn blocks(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    let Ok(mut input) = read_json::<BlockSession>(req, 1 << 22).await else {
        return error_json(400, "invalid_json", "path, size, hash and blocks are required");
    };
    let Ok(path) = clean_path(&input.path) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    if path.is_empty() {
        return error_json(400, "invalid_path", "invalid path");
    }
    input.path = state.canonical(&path);
    if state.safe_path(&input.path, false).is_err() {
        return error_json(400, "invalid_path", "invalid path");
    }
    if input.size <= 0 || state.cfg.exceeds_upload(input.size) {
        return error_json(413, "upload_too_large", "upload exceeds limit");
    }
    if input.blocks.len() != block_count(input.size) {
        return error_json(400, "invalid_blocks", "block list does not match size");
    }
    if input.blocks.iter().any(|h| h.len() != 64) {
        return error_json(400, "invalid_blocks", "each block needs a sha-256 hex digest");
    }
    if std::fs::create_dir_all(state.block_sessions_dir()).is_err() {
        return error_json(500, "storage_error", "cannot create block session");
    }
    state.cleanup_blocks();
    let id = crate::auth::new_session_id();
    input.created_at = Some(now());
    let bytes = serde_json::to_vec(&input).unwrap_or_default();
    if std::fs::write(state.block_sessions_dir().join(format!("{id}.json")), bytes).is_err() {
        return error_json(500, "storage_error", "cannot create block session");
    }
    let missing: Vec<usize> = input
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, hash)| !has_block(state, hash))
        .map(|(i, _)| i)
        .collect();
    crate::http::write_json(
        201,
        &json!({"id": id, "size": input.size, "block_size": BLOCK_SIZE, "missing": missing}),
    )
}

/// `PUT /api/v1/blocks/<id>/<index>` and `POST /api/v1/blocks/<id>/commit`.
pub async fn block_route(state: &AppState, req: Request<Body>, rest: &str) -> Response {
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 2 || !crate::auth::valid_session_id(parts[0]) {
        return error_json(404, "not_found", "block session not found");
    }
    let (id, tail) = (parts[0], parts[1]);
    let session_path = state.block_sessions_dir().join(format!("{id}.json"));
    let Ok(bytes) = std::fs::read(&session_path) else {
        return error_json(404, "not_found", "block session not found");
    };
    let Ok(session) = serde_json::from_slice::<BlockSession>(&bytes) else {
        return error_json(404, "not_found", "block session not found");
    };
    if tail == "commit" {
        return commit(state, req, id, &session).await;
    }
    if req.method() != Method::PUT {
        return crate::http::method_not_allowed("PUT required");
    }
    let Ok(index) = tail.parse::<usize>() else {
        return error_json(400, "invalid_block", "block index out of range");
    };
    if index >= session.blocks.len() {
        return error_json(400, "invalid_block", "block index out of range");
    }
    let want = block_length(session.size, index);
    let declared = content_length(req.headers());
    if declared >= 0 && declared != want {
        return error_json(400, "invalid_block", "block length does not match its position");
    }
    let dir = state.block_sessions_dir();
    let Ok(tmp) = tempfile_in(&dir, ".block-") else {
        return error_json(500, "storage_error", "cannot store block");
    };
    if let Err(e) = write_exact(req, &tmp, want).await {
        let _ = std::fs::remove_file(&tmp);
        return error_json(400, "invalid_block", &format!("cannot store complete block: {e}"));
    }
    // The bytes must hash to the digest the client promised: the assembled file is only accepted if
    // it matches the declared hash anyway, and a lying block would fail there with no clue why.
    let got = file_hash(&tmp);
    if !got.eq_ignore_ascii_case(&session.blocks[index]) {
        let _ = std::fs::remove_file(&tmp);
        return error_json(400, "block_mismatch", "block content does not match its hash");
    }
    if std::fs::create_dir_all(state.block_store_dir()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return error_json(500, "storage_error", "cannot store block");
    }
    if std::fs::rename(&tmp, state.block_store_dir().join(session.blocks[index].to_lowercase())).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return error_json(500, "storage_error", "cannot store block");
    }
    crate::http::write_json(200, &json!({"index": index, "size": want}))
}

async fn write_exact(req: Request<Body>, path: &Path, want: i64) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(path).await?;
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
    if written != want {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}

async fn commit(state: &AppState, req: Request<Body>, id: &str, session: &BlockSession) -> Response {
    if req.method() != Method::POST {
        return crate::http::method_not_allowed("POST required");
    }
    let missing: Vec<usize> = session
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, hash)| !has_block(state, hash))
        .map(|(i, _)| i)
        .collect();
    if !missing.is_empty() {
        // Report, do not guess: the client uploads those blocks and commits again.
        return crate::http::write_json(
            409,
            &json!({
                "code": 409,
                "error": "blocks_missing",
                "message": "some blocks were not uploaded",
                "missing": missing,
            }),
        );
    }
    let Ok(destination) = state.safe_path(&session.path, false) else {
        return error_json(500, "storage_error", "cannot create destination directory");
    };
    let Some(parent) = destination.parent() else {
        return error_json(500, "storage_error", "cannot create destination directory");
    };
    if std::fs::create_dir_all(parent).is_err() {
        return error_json(500, "storage_error", "cannot create destination directory");
    }
    let Ok(assembled) = tempfile_in(parent, ".upload-") else {
        return error_json(500, "storage_error", "cannot assemble file");
    };
    if let Err(e) = assemble(state, session, &assembled) {
        let _ = std::fs::remove_file(&assembled);
        return error_json(500, "storage_error", &format!("cannot assemble file: {e}"));
    }
    let hash = file_hash(&assembled);
    if !hash.eq_ignore_ascii_case(&session.hash) {
        let _ = std::fs::remove_file(&assembled);
        return error_json(400, "hash_mismatch", "assembled file does not match the declared hash");
    }
    let if_match = header_str(req.headers(), "if-match");
    let if_none_match = header_str(req.headers(), "if-none-match");
    if if_match.is_empty() && if_none_match != "*" {
        let _ = std::fs::remove_file(&assembled);
        return error_json(428, "precondition_required", "commit requires If-Match or If-None-Match: *");
    }
    let size = std::fs::metadata(&assembled).map(|m| m.len() as i64).unwrap_or(0);
    let result = {
        let mut meta = state.meta.lock().unwrap();
        state.commit_v1_put(&mut meta, &session.path, &destination, &assembled, &hash, size, &if_match, &if_none_match)
    };
    let _ = std::fs::remove_file(&assembled);
    match result {
        Ok(st) => {
            // A committed session is finished; a retried commit therefore 404s instead of
            // overwriting a version the client has not seen.
            let _ = std::fs::remove_file(state.block_sessions_dir().join(format!("{id}.json")));
            let mut resp = crate::http::write_json(
                200,
                &json!({"path": session.path, "version": st.version, "size": size, "hash": hash}),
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

/// Copy exactly the right byte count from each stored block. A short block is an error rather than a
/// silently truncated file.
fn assemble(state: &AppState, session: &BlockSession, destination: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::fs::File::create(destination)?;
    for (i, hash) in session.blocks.iter().enumerate() {
        let want = block_length(session.size, i);
        let source = state.block_store_dir().join(hash.to_lowercase());
        let mut file = std::fs::File::open(&source)?;
        let mut buf = vec![0u8; want as usize];
        file.read_exact(&mut buf)?;
        out.write_all(&buf)?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_geometry() {
        assert_eq!(block_count(0), 0);
        assert_eq!(block_count(1), 1);
        assert_eq!(block_count(BLOCK_SIZE), 1);
        assert_eq!(block_count(BLOCK_SIZE + 1), 2);
        assert_eq!(block_length(BLOCK_SIZE + 1, 0), BLOCK_SIZE);
        assert_eq!(block_length(BLOCK_SIZE + 1, 1), 1);
        assert_eq!(block_length(9 << 20, 2), 1 << 20);
    }

}
