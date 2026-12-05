//! Shared harness for the parity tests. The Go tests called handlers directly with an
//! `httptest.ResponseRecorder`; here a request goes through the real router (`router::app`) so the
//! tests also cover the match table, the auth gate and the security headers.
//!
//! Every server gets fresh `DATA_DIR`, `STATE_DIR` and `WEB_DIR` temp directories, and the password
//! file is written before construction so nothing depends on the process environment.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request};
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

use nodrive_server::config::Config;
use nodrive_server::server::AppState;

pub const TEST_PASSWORD: &str = "test-password";

pub struct TestServer {
    pub state: Arc<AppState>,
    pub cfg: Config,
    pub data: PathBuf,
    pub state_dir: PathBuf,
    pub web: PathBuf,
    _data: TempDir,
    _state: TempDir,
    _web: TempDir,
}

/// The Go tests started every server from a fresh pair of temp directories with a fixed password;
/// this is the same server, plus an empty `WEB_DIR` so a static-asset test can write into it.
pub fn test_server() -> TestServer {
    with_config(|_| {})
}

pub fn with_config(edit: impl FnOnce(&mut Config)) -> TestServer {
    let data = TempDir::new().unwrap();
    let state_dir = TempDir::new().unwrap();
    let web = TempDir::new().unwrap();
    let cfg = configure(data.path(), state_dir.path(), web.path(), edit);
    let state = boot(&cfg, TEST_PASSWORD);
    TestServer {
        state,
        cfg,
        data: data.path().to_path_buf(),
        state_dir: state_dir.path().to_path_buf(),
        web: web.path().to_path_buf(),
        _data: data,
        _state: state_dir,
        _web: web,
    }
}

/// A server whose `STATE_DIR` already holds `state.json` and, optionally, a pre-made `DATA_DIR`,
/// which is how the Go tests reproduced a legacy install.
pub fn with_existing_state(
    state_json: Option<&str>,
    edit: impl FnOnce(&mut Config),
    prepare_data: impl FnOnce(&Path),
) -> TestServer {
    let t = {
        let data = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let web = TempDir::new().unwrap();
        (data, state_dir, web)
    };
    let (data, state_dir, web) = t;
    if let Some(raw) = state_json {
        std::fs::write(Path::new(state_dir.path()).join("state.json"), raw).unwrap();
    }
    prepare_data(data.path());
    let cfg = configure(data.path(), state_dir.path(), web.path(), edit);
    let state = boot(&cfg, TEST_PASSWORD);
    TestServer {
        state,
        cfg,
        data: data.path().to_path_buf(),
        state_dir: state_dir.path().to_path_buf(),
        web: web.path().to_path_buf(),
        _data: data,
        _state: state_dir,
        _web: web,
    }
}

fn configure(
    data_dir: &Path,
    state_dir: &Path,
    web_dir: &Path,
    edit: impl FnOnce(&mut Config),
) -> Config {
    let mut cfg = Config {
        data_dir: data_dir.to_string_lossy().into_owned(),
        state_dir: state_dir.to_string_lossy().into_owned(),
        listen_addr: "127.0.0.1:0".into(),
        web_dir: web_dir.to_string_lossy().into_owned(),
        max_upload: 0,
        max_versions: 100,
        login_limit: 5,
        auth_enabled: false,
        collabora_url: String::new(),
        public_url: String::new(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    edit(&mut cfg);
    cfg
}

fn boot(cfg: &Config, password: &str) -> Arc<AppState> {
    let password_file = Path::new(&cfg.state_dir).join("password");
    if !password_file.exists() {
        std::fs::write(&password_file, nodrive_server::auth::password_hash(password)).unwrap();
    }
    Arc::new(AppState::new(cfg.clone()).expect("server starts"))
}

impl TestServer {
    /// Re-open the same directories, which is how the Go tests simulated a restart.
    pub fn restart(&mut self) -> Arc<AppState> {
        let state = boot(&self.cfg, TEST_PASSWORD);
        self.state = state.clone();
        state
    }

    pub async fn send(&self, method: &str, target: &str, body: &str) -> Reply {
        send(&self.state, method, target, body, &[]).await
    }

    pub async fn send_with(&self, method: &str, target: &str, body: &str, headers: &[(&str, &str)]) -> Reply {
        send(&self.state, method, target, body, headers).await
    }

    /// A request from another address, for the login rate limiter.
    pub async fn send_from(&self, ip: &str, target: &str, body: &str) -> Reply {
        send_from_peer(&self.state, "POST", target, body, &[], ip).await
    }

    pub async fn put(&self, path: &str, body: &str) -> Reply {
        self.send_with("PUT", &format!("/api/v1/files/{path}"), body, &[("if-none-match", "*")])
            .await
    }

    /// Write a file and return the version the server assigned.
    pub async fn put_version(&self, path: &str, body: &str) -> String {
        let reply = self.put(path, body).await;
        assert_eq!(reply.status, 200, "put {path}: {}", reply.text());
        reply.json()["version"].as_str().unwrap().to_string()
    }

    /// Overwrite a file whose current version is `version`.
    pub async fn overwrite(&self, path: &str, body: &str, version: &str) -> Reply {
        self.send_with(
            "PUT",
            &format!("/api/v1/files/{path}"),
            body,
            &[("if-match", &format!("\"{version}\""))],
        )
        .await
    }

    pub fn version_of(&self, path: &str) -> String {
        self.state
            .meta
            .lock()
            .unwrap()
            .files
            .get(path)
            .map(|s| s.version.clone())
            .unwrap_or_default()
    }

    pub async fn delete(&self, path: &str) -> Reply {
        let version = self.version_of(path);
        self.send_with(
            "DELETE",
            &format!("/api/v1/files/{path}"),
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await
    }
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("response is not JSON ({e}): {}", self.text()))
    }

    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }
}

pub async fn send(
    state: &Arc<AppState>,
    method: &str,
    target: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Reply {
    send_from_peer(state, method, target, body, headers, "127.0.0.1").await
}

pub async fn send_from_peer(
    state: &Arc<AppState>,
    method: &str,
    target: &str,
    body: &str,
    headers: &[(&str, &str)],
    ip: &str,
) -> Reply {
    send_bytes_from_peer(state, method, target, body.as_bytes().to_vec(), headers, ip).await
}

/// A request with a raw byte body, for uploads that are not UTF-8 (Office files, images).
pub async fn send_bytes(
    state: &Arc<AppState>,
    method: &str,
    target: &str,
    body: Vec<u8>,
    headers: &[(&str, &str)],
) -> Reply {
    send_bytes_from_peer(state, method, target, body, headers, "127.0.0.1").await
}

pub async fn send_bytes_from_peer(
    state: &Arc<AppState>,
    method: &str,
    target: &str,
    body: Vec<u8>,
    headers: &[(&str, &str)],
    ip: &str,
) -> Reply {
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(target);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut req = builder.body(Body::from(body)).unwrap();
    // The dispatcher reports the client address exactly like `net/http`'s `RemoteAddr`.
    let peer: SocketAddr = format!("{ip}:40000").parse().expect("peer address");
    req.extensions_mut().insert(ConnectInfo(peer));
    let response = nodrive_server::router::app(state.clone())
        .oneshot(req)
        .await
        .expect("router answers");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    Reply { status, headers, body }
}

// ---- live SSE ----------------------------------------------------------------------------

/// A real HTTP stream, because the SSE handler is an endless body and `oneshot` would never return.
/// The response is chunked, so the reader decodes the framing before looking for `data:` lines.
pub struct LiveStream {
    pub status: u16,
    pub content_type: String,
    reader: tokio::io::BufReader<tokio::net::TcpStream>,
    pending: Vec<u8>,
    chunk_left: usize,
}

impl LiveStream {
    /// The next complete `data:` payload, skipping keepalive comments and the retry line exactly
    /// like the Go helper did.
    pub async fn next_event(&mut self, deadline: std::time::Duration) -> String {
        let read = async {
            loop {
                if let Some(line) = self.next_line().await {
                    let trimmed = line.trim();
                    if let Some(data) = trimmed.strip_prefix("data: ") {
                        return data.to_string();
                    }
                }
            }
        };
        tokio::time::timeout(deadline, read)
            .await
            .expect("no event before the deadline")
    }

    /// One line of decoded body, or `None` at a chunk boundary that needs more reading.
    async fn next_line(&mut self) -> Option<String> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=pos).collect();
                return Some(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
            }
            if self.chunk_left == 0 {
                // A chunk size line, then its bytes; the trailing CRLF is consumed next round.
                let mut size_line = String::new();
                loop {
                    let mut byte = [0u8; 1];
                    if self.reader.read(&mut byte).await.expect("read") == 0 {
                        panic!("stream closed while waiting for an event");
                    }
                    if byte[0] == b'\n' {
                        break;
                    }
                    if byte[0] != b'\r' {
                        size_line.push(byte[0] as char);
                    }
                }
                let size = usize::from_str_radix(size_line.trim(), 16).expect("chunk size");
                assert!(size > 0, "stream ended: {size_line}");
                self.chunk_left = size;
            }
            let mut buf = vec![0u8; self.chunk_left];
            let n = self.reader.read(&mut buf).await.expect("read");
            assert!(n > 0, "stream closed mid-chunk");
            self.chunk_left -= n;
            self.pending.extend_from_slice(&buf[..n]);
            if self.chunk_left == 0 {
                // Swallow the CRLF that terminates the chunk.
                let mut crlf = [0u8; 2];
                let _ = self.reader.read(&mut crlf).await;
            }
        }
    }
}

/// Serve one streaming request on a real socket, so the response body can be read incrementally.
pub async fn open_stream(state: &Arc<AppState>, target: &str) -> LiveStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = nodrive_server::router::app(state.clone());
    tokio::spawn(async move {
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        let _ = axum::serve(listener, service).await;
    });
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if socket.read(&mut byte).await.unwrap() == 0 {
            panic!("connection closed before the response head");
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .expect("status line");
    let content_type = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-type: ").map(|v| v.trim().to_string()))
        .unwrap_or_default();
    LiveStream {
        status,
        content_type,
        reader: tokio::io::BufReader::new(socket),
        pending: Vec::new(),
        chunk_left: 0,
    }
}
