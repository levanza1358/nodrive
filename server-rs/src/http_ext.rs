//! Streaming helpers: request body to a temp file, and a file to a response with `Range` support.
//! A whole-file upload must never be buffered in memory (the cap defaults to unlimited), and a
//! download must answer a resumed `.nodrive-part` range exactly as `http.ServeFile` did.

use std::io;
use std::path::Path;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

/// Write the request body to `destination`, stopping one byte past `cap` so an oversized upload is
/// detected rather than truncated. Returns the byte count and whether the cap was crossed.
pub async fn stream_to_file<B>(body: B, destination: &Path, cap: i64) -> io::Result<(i64, bool)>
where
    B: http_body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    stream_chunks_to_file(BodyExt::into_data_stream(body), destination, cap).await
}

/// The same for a bare stream, which is what a multipart field hands out.
pub async fn stream_chunks_to_file<S, E>(
    mut stream: S,
    destination: &Path,
    cap: i64,
) -> io::Result<(i64, bool)>
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let limit = if cap > 0 { cap + 1 } else { i64::MAX };
    let mut file = tokio::fs::File::create(destination).await?;
    let mut written: i64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| io::Error::other(e.to_string()))?;
        let remaining = limit - written;
        if remaining <= 0 {
            break;
        }
        let take = (chunk.len() as i64).min(remaining) as usize;
        file.write_all(&chunk[..take]).await?;
        written += take as i64;
        if written > limit {
            break;
        }
    }
    file.flush().await?;
    Ok((written.min(limit), cap > 0 && written > cap))
}

/// A header value, or `""` when it is absent or not valid UTF-8. Go's `Header.Get` was the same.
pub fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// The declared body length, or `-1` when unknown or malformed, matching `http.Request.ContentLength`.
pub fn content_length(headers: &HeaderMap) -> i64 {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(-1)
}

/// First value of a query parameter, decoded. Malformed escapes come back as `""` rather than as an
/// error, because every caller treats a missing parameter the same way.
pub fn query_value(query: Option<&str>, key: &str) -> String {
    let Some(query) = query else {
        return String::new();
    };
    for pair in query.split('&') {
        let (k, v) = match pair.split_once('=') {
            Some(pair) => pair,
            None => (pair, ""),
        };
        if decode_component(k) == key {
            return decode_component(v);
        }
    }
    String::new()
}

/// Percent-decoded URL path, the way `net/http` fills `r.URL.Path`. `axum` hands over the raw
/// request target, so a client that encodes a space or a newline in a file name would otherwise
/// look up a different path than the Go server did.
pub fn decode_path(raw: &str) -> String {
    decode_component(raw)
}

fn decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match hex_byte(bytes[i + 1], bytes[i + 2]) {
                Some(b) => {
                    out.push(b);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_byte(a: u8, b: u8) -> Option<u8> {
    let hi = (a as char).to_digit(16)?;
    let lo = (b as char).to_digit(16)?;
    Some((hi * 16 + lo) as u8)
}

/// Read a JSON body with a byte cap. The body is buffered because every JSON body on this server is
/// small; the streaming paths use `stream_to_file` instead.
pub async fn read_json<T: serde::de::DeserializeOwned>(
    req: axum::extract::Request,
    limit: usize,
) -> Result<T, ()> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|_| ())?
        .to_bytes();
    if bytes.len() > limit {
        return Err(());
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

struct ByteRange {
    start: u64,
    end: u64,
}

fn parse_range(value: &str, len: u64) -> Option<ByteRange> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (a, b) = first.split_once('-')?;
    if a.is_empty() {
        let n: u64 = b.trim().parse().ok()?;
        if n == 0 || len == 0 {
            return None;
        }
        let n = n.min(len);
        return Some(ByteRange {
            start: len - n,
            end: len - 1,
        });
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= len {
        return None;
    }
    let end = if b.trim().is_empty() {
        len - 1
    } else {
        b.trim().parse::<u64>().ok()?.min(len - 1)
    };
    if end < start {
        return None;
    }
    Some(ByteRange { start, end })
}

pub fn content_type_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "ini" | "conf" | "env" => {
            "text/plain; charset=utf-8"
        }
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

fn httpdate(secs: i64) -> String {
    let dt = chrono::DateTime::from_timestamp(secs, 0).unwrap_or_default();
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// Serve a file the way `http.ServeFile` did: `Accept-Ranges: bytes`, `Last-Modified`, `206` for a
/// satisfiable range, `416` for one that is not, and `If-Range` honoured so a changed file restarts
/// the download instead of splicing two versions together.
pub async fn serve_file(
    method: &Method,
    headers: &HeaderMap,
    path: &Path,
    extra: HeaderMap,
) -> Response {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return crate::http::error_json(404, "not_found", "file not found");
    };
    if meta.is_dir() {
        return crate::http::error_json(404, "not_found", "file not found");
    }
    let len = meta.len();
    let last_modified = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| httpdate(d.as_secs() as i64));

    let finish = |mut resp: Response| -> Response {
        for (k, v) in extra.iter() {
            resp.headers_mut().insert(k.clone(), v.clone());
        }
        resp
    };

    // If-Range: a range is only honoured while the file is still the one the client started on.
    let range_ok = match headers.get("if-range").and_then(|v| v.to_str().ok()) {
        None => true,
        Some(v) => {
            let v = v.trim();
            let etag_match = extra
                .get(header::ETAG)
                .and_then(|e| e.to_str().ok())
                .map(|e| e == v)
                .unwrap_or(false);
            etag_match || last_modified.as_deref() == Some(v)
        }
    };

    if method == Method::HEAD {
        let mut builder = Response::builder()
            .header(header::CONTENT_TYPE, content_type_for(path))
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, len);
        if let Some(lm) = &last_modified {
            builder = builder.header(header::LAST_MODIFIED, lm);
        }
        return finish(builder.body(Body::empty()).unwrap());
    }

    let requested = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|_| range_ok);
    if let Some(range_value) = requested {
        match parse_range(range_value, len) {
            Some(r) => {
                let n = r.end - r.start + 1;
                let Ok(mut file) = tokio::fs::File::open(path).await else {
                    return crate::http::error_json(500, "storage_error", "cannot read file");
                };
                if tokio::io::AsyncSeekExt::seek(&mut file, io::SeekFrom::Start(r.start))
                    .await
                    .is_err()
                {
                    return crate::http::error_json(500, "storage_error", "cannot read file");
                }
                let stream = ReaderStream::new(tokio::io::AsyncReadExt::take(file, n));
                let mut builder = Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, content_type_for(path))
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", r.start, r.end, len))
                    .header(header::CONTENT_LENGTH, n);
                if let Some(lm) = &last_modified {
                    builder = builder.header(header::LAST_MODIFIED, lm);
                }
                return finish(builder.body(Body::from_stream(stream)).unwrap());
            }
            None => {
                return finish(
                    Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                        .body(Body::empty())
                        .unwrap(),
                );
            }
        }
    }

    let Ok(file) = tokio::fs::File::open(path).await else {
        return crate::http::error_json(500, "storage_error", "cannot read file");
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type_for(path))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len);
    if let Some(lm) = &last_modified {
        builder = builder.header(header::LAST_MODIFIED, lm);
    }
    finish(
        builder
            .body(Body::from_stream(ReaderStream::new(file)))
            .unwrap(),
    )
}
