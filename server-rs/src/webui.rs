//! The static web client. `index.html` gets `?v=<content hash>` appended to its own `app.js` and
//! `styles.css` references: those filenames carry no hash, so an edge cache could otherwise pair a
//! fresh page with a stale script for hours. Everything is served with `Cache-Control: no-cache` so a
//! browser revalidates instead of trusting an old copy.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, Method, Request};
use axum::response::Response;

use crate::server::AppState;

/// `GET /` and every non-API path. A missing `index.html` means the server was started without a web
/// tree, which is a 404 rather than an error: the desktop client uses the API directly.
pub async fn serve(state: &AppState, req: Request<Body>, path: &str) -> Response {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let mut resp = crate::http::error_json(405, "method_not_allowed", "GET required");
        resp.headers_mut()
            .insert(header::ALLOW, "GET, HEAD".parse().unwrap());
        return resp;
    }
    let dir = PathBuf::from(&state.cfg.web_dir);
    if !dir.join("index.html").is_file() {
        return crate::http::error_json(404, "not_found", "no web UI configured");
    }
    let clean = clean_url_path(path);
    if clean == "/" || clean == "/index.html" {
        return render_index(&dir, &req);
    }
    let Some(relative) = clean.strip_prefix('/') else {
        return crate::http::error_json(404, "not_found", "not found");
    };
    let Some(file) = resolve(&dir, relative) else {
        return crate::http::error_json(404, "not_found", "not found");
    };
    let mut extra = axum::http::HeaderMap::new();
    extra.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    crate::http_ext::serve_file(req.method(), req.headers(), &file, extra).await
}

fn render_index(dir: &Path, req: &Request<Body>) -> Response {
    let Ok(page) = std::fs::read_to_string(dir.join("index.html")) else {
        return crate::http::error_json(404, "not_found", "index.html is missing");
    };
    let body = with_asset_versions(&page, dir);
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::ETAG, etag(&body));
    if req.method() == Method::HEAD {
        return builder
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::empty())
            .unwrap();
    }
    builder = builder.header(header::CONTENT_LENGTH, body.len());
    builder.body(Body::from(body)).unwrap()
}

/// Replace `"/app.js"` with `"/app.js?v=<hash>"`. A missing file keeps the plain reference rather than
/// breaking the page.
pub fn with_asset_versions(page: &str, dir: &Path) -> String {
    let mut page = page.to_string();
    for asset in ["/app.js", "/styles.css"] {
        let tag = format!("\"{asset}\"");
        if !page.contains(&tag) {
            continue;
        }
        let Ok(content) = std::fs::read(dir.join(asset.trim_start_matches('/'))) else {
            continue;
        };
        let version = short_hash(&content);
        page = page.replace(&tag, &format!("\"{asset}?v={version}\""));
    }
    page
}

fn short_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(bytes)[..6])
}

fn etag(body: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("\"{}\"", &hex::encode(Sha256::digest(body.as_bytes()))[..16])
}

/// Collapse `.`/`..` and duplicate slashes. The result always starts with `/`.
fn clean_url_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    if path.ends_with('/') && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// A path inside the web directory, or `None` when it would escape it or names a directory.
fn resolve(dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut out = dir.to_path_buf();
    for part in relative.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        out.push(part);
    }
    let meta = std::fs::metadata(&out).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_paths_collapse_and_cannot_escape() {
        assert_eq!(clean_url_path("/"), "/");
        assert_eq!(clean_url_path("/a//b/./c"), "/a/b/c");
        assert_eq!(clean_url_path("/a/../b"), "/b");
        assert_eq!(clean_url_path("/.."), "/");
        assert!(resolve(Path::new("web"), "../secret").is_none());
        assert!(resolve(Path::new("web"), "a/../../secret").is_none());
    }

    #[test]
    fn asset_urls_carry_a_content_hash() {
        let dir = std::env::temp_dir().join(format!("ndrs-web-{}", crate::auth::new_session_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.js"), b"console.log(1)").unwrap();
        let page = r#"<script src="/app.js"></script><link href="/styles.css">"#;
        let out = with_asset_versions(page, &dir);
        assert!(out.contains("/app.js?v="), "{out}");
        // A missing stylesheet keeps its plain reference.
        assert!(out.contains("\"/styles.css\""), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
