//! Response helpers. `write_json` appends a newline exactly as Go's `json.Encoder` did, and object
//! keys come out sorted because `serde_json`'s map is a `BTreeMap`, which is also what Go did — so a
//! differential test can compare bodies byte for byte.

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};

use crate::state::{DirectoryState, FileState};

pub fn json_response(status: StatusCode, value: &Value) -> Response {
    let mut bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap()
}

pub fn write_json(status: u16, value: &Value) -> Response {
    json_response(StatusCode::from_u16(status).unwrap(), value)
}

pub fn error_json(status: u16, code: &str, message: &str) -> Response {
    write_json(
        status,
        &json!({"error": code, "message": message, "code": status}),
    )
}

pub fn method_not_allowed(message: &str) -> Response {
    error_json(405, "method_not_allowed", message)
}

/// A path is still occupied by a recycled copy. The bin row survives untouched, so the client can
/// restore or purge it and retry.
pub fn trash_conflict_json(owner: &str) -> Response {
    error_json(
        409,
        "restore_conflict",
        &format!("{owner} is still in the trash; restore or purge it first"),
    )
}

/// The `net/http` default body for a status with no handler: `404 page not found`. Go's fallthrough
/// to the static handler produced exactly this, so an unknown API path keeps the same bytes.
pub fn plain(status: u16, body: &str) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub fn precondition_error_json(message: &str, current: Option<&FileState>) -> Response {
    let mut body = json!({
        "error": "precondition_failed",
        "message": message,
        "code": 412,
        "current": current,
    });
    if let Some(cur) = current {
        body["version"] = json!(cur.version);
    }
    write_json(412, &body)
}

pub fn directory_precondition_error_json(message: &str, current: Option<&DirectoryState>) -> Response {
    let mut body = json!({
        "error": "precondition_failed",
        "message": message,
        "code": 412,
        "current": current,
    });
    if let Some(cur) = current {
        body["version"] = json!(cur.version);
    }
    write_json(412, &body)
}
