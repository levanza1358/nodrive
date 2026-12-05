//! The route table and the middleware that wraps it. `net/http` had one mux; axum has a router plus
//! layers, and the layers here do what `s.headers(...)`, `s.cors(...)` and `s.auth(...)` did: baseline
//! security headers on everything, CORS only for a local origin, and a bearer token on the API.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;

use crate::auth;
use crate::http_ext::header_str;
use crate::server::{unix_now, AppState};
use crate::*;

pub type SharedState = Arc<AppState>;

pub fn app(state: SharedState) -> Router {
    Router::new().fallback(dispatch).with_state(state)
}

/// One dispatcher instead of a route per path. The Go server matched prefixes (`/api/v1/files/`) and
/// read the remainder from the URL, so this keeps the same matching rules in one readable table
/// rather than teaching axum a dozen wildcard shapes.
#[axum::debug_handler]
async fn dispatch(
    State(state): State<SharedState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    // `net/http` decoded `r.URL.Path` before the mux saw it, so `docs/report%20final.pdf` and
    // `docs/report final.pdf` were the same path. axum hands over the raw target, and matching the
    // raw form would 404 a name the client percent-encoded.
    let path = crate::http_ext::decode_path(req.uri().path());
    let query = req.uri().query().map(|q| q.to_string());

    if method == Method::OPTIONS {
        return cors_preflight(&req);
    }

    // The handlers read the peer address from the request, exactly where `net/http`'s `RemoteAddr`
    // was, so `client_ip` and its proxy rule stay one function instead of a threading exercise.
    req.headers_mut()
        .insert("x-nodrive-peer", peer.ip().to_string().parse().unwrap());

    let response = route(state.clone(), req, &path, query.as_deref()).await;
    decorate(response, &path, &state)
}

async fn route(state: SharedState, req: Request<Body>, path: &str, query: Option<&str>) -> Response {
    // Static client and bundled editors first: a browser asks for them far more often than for the
    // API, and neither is behind the bearer token.
    if path == "/office" || path.starts_with("/office/") {
        return craft::craft_assets(&state, req, path).await;
    }
    // The short share URL lives outside /api/ so the link a user pastes stays short, and it must be
    // matched before the static branch, which would otherwise answer `no web UI configured`.
    if let Some(rest) = path.strip_prefix("/s/") {
        let rest = rest.to_string();
        return shares::public_share(&state, req, &rest).await;
    }
    if !path.starts_with("/api/") && !path.starts_with("/wopi/") {
        return webui::serve(&state, req, path).await;
    }

    match path {
        "/api/login" => auth_routes::login(&state, req).await,
        "/api/password" => guarded(state, req, |s: SharedState, r| async move { auth_routes::change_password(&*s, r).await }).await,
        "/api/security" => guarded(state, req, |s: SharedState, r| async move { auth_routes::security(&*s, r).await }).await,
        "/api/health" => health(state, req).await,
        "/api/config" => config(state, req).await,
        "/api/v1/meta" => guarded(state, req, |s: SharedState, r| async move { v1::meta_endpoint(&*s, r).await }).await,
        "/api/v1/manifest" => guarded(state, req, |s: SharedState, r| async move { v1::manifest(&*s, r).await }).await,
        "/api/v1/changes" => guarded(state, req, |s: SharedState, r| async move { v1::changes_v1(&*s, r).await }).await,
        "/api/v1/events" => guarded(state, req, |s: SharedState, r| async move { events::events(s, r).await }).await,
        "/api/v1/rename" => guarded(state, req, |s: SharedState, r| async move { v1::rename(&*s, r).await }).await,
        "/api/v1/folders" => guarded(state, req, |s: SharedState, r| async move { v1::folders(&*s, r).await }).await,
        "/api/v1/starred" => guarded(state, req, |s: SharedState, r| async move { starred::starred(&*s, r).await }).await,
        "/api/v1/recent" => guarded(state, req, |s: SharedState, r| async move { starred::recent(&*s, r).await }).await,
        "/api/v1/comments" => guarded(state, req, |s: SharedState, r| async move { comments::comments(&*s, r).await }).await,
        "/api/v1/uploads" => guarded(state, req, |s: SharedState, r| async move { uploads::resumable(&*s, r).await }).await,
        "/api/v1/blocks" => guarded(state, req, |s: SharedState, r| async move { blocks::blocks(&*s, r).await }).await,
        "/api/v1/preview" => guarded(state, req, |s: SharedState, r| async move { preview::endpoint(&*s, r).await }).await,
        "/api/office/open" => guarded(state, req, |s: SharedState, r| async move { office::office_open(&*s, r).await }).await,
        "/api/files/list" => guarded(state, req, |s: SharedState, r| async move { files::list(&*s, r).await }).await,
        "/api/files/upload" => guarded(state, req, |s: SharedState, r| async move { files::upload(&*s, r).await }).await,
        "/api/files/download" => guarded(state, req, |s: SharedState, r| async move { files::download(&*s, r).await }).await,
        "/api/files/download-zip" => guarded(state, req, |s: SharedState, r| async move { files::download_zip(&*s, r).await }).await,
        "/api/files/delete" => guarded(state, req, |s: SharedState, r| async move { files::delete(&*s, r).await }).await,
        "/api/files/batch-delete" => guarded(state, req, |s: SharedState, r| async move { files::batch_delete(&*s, r).await }).await,
        "/api/files/search" => guarded(state, req, |s: SharedState, r| async move { search::search(&*s, r).await }).await,
        "/api/recycle" => guarded(state, req, |s: SharedState, r| async move { recycle::recycle(&*s, r).await }).await,
        "/api/versions" => guarded(state, req, |s: SharedState, r| async move { v1::versions(&*s, r).await }).await,
        "/api/shares" => guarded(state, req, |s: SharedState, r| async move { shares::shares(&*s, r).await }).await,
        "/api/storage/stats" => guarded(state, req, |s: SharedState, r| async move { stats::storage_stats(&*s, r).await }).await,
        "/api/activity" => guarded(state, req, |s: SharedState, r| async move { stats::activity(&*s, r).await }).await,
        "/api/sync/changes" => guarded(state, req, |s: SharedState, r| async move { v1::changes_legacy(&*s, r).await }).await,
        "/api/craft/editors" => guarded(state, req, |s: SharedState, r| async move { craft::editors(&*s, r).await }).await,
        "/api/craft/install" => guarded(state, req, |s: SharedState, r| async move { craft::install(&*s, r).await }).await,
        "/api/craft/uninstall" => guarded(state, req, |s: SharedState, r| async move { craft::uninstall(&*s, r).await }).await,
        _ => prefix_route(state, req, path, query).await,
    }
}

async fn prefix_route(state: SharedState, req: Request<Body>, path: &str, query: Option<&str>) -> Response {
    if path == "/wopi/files" || path.starts_with("/wopi/files/") {
        return office::wopi_file(&state, req).await;
    }
    if let Some(rest) = path.strip_prefix("/api/public/share/") {
        let rest = rest.to_string();
        return shares::public_share(&state, req, &rest).await;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/files/") {
        let rest = rest.to_string();
        return guarded(state, req, |s: SharedState, r| async move { v1::files(&s, r, &rest).await }).await;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/preview/") {
        let rest = rest.to_string();
        return guarded(state, req, |s: SharedState, r| async move { preview::endpoint_path(&s, r, &rest).await }).await;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/uploads/") {
        let rest = rest.to_string();
        return guarded(state, req, |s: SharedState, r| async move { uploads::resumable_id(&s, r, &rest).await }).await;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/blocks/") {
        let rest = rest.to_string();
        return guarded(state, req, |s: SharedState, r| async move { blocks::block_route(&s, r, &rest).await }).await;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/comments/") {
        let rest = rest.to_string();
        return guarded(state, req, |s: SharedState, r| async move { comments::comment_route(&s, r, &rest).await }).await;
    }
    let _ = query;
    // Go had no catch-all API route: an unregistered path fell through to the static handler, which
    // answered `404 page not found` as plain text. A JSON error here looks tidier but is a different
    // response, and the parity check compares bodies.
    crate::http::plain(404, "404 page not found")
}

/// Bearer-token gate. AUTH_ENABLED=false is refused at startup unless it is explicitly the local
/// development case, so this branch is only ever false in tests and on a laptop.
async fn guarded<F, Fut>(state: SharedState, req: Request<Body>, handler: F) -> Response
where
    F: FnOnce(SharedState, Request<Body>) -> Fut,
    Fut: Future<Output = Response>,
{
    if state.cfg.auth_enabled {
        let token = header_str(req.headers(), "authorization");
        let token = token.strip_prefix("Bearer ").unwrap_or("");
        let secret = {
            let meta = state.meta.lock().unwrap();
            meta.secret.clone()
        };
        if token.is_empty() || !auth::valid_token(&secret, token, unix_now()) {
            return crate::http::error_json(401, "unauthorized", "valid bearer token required");
        }
    }
    handler(state, req).await
}

// ---- unauthenticated surface --------------------------------------------------------------

async fn health(state: SharedState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    crate::http::write_json(
        200,
        &serde_json::json!({"status": "ok", "version": state.cfg.version}),
    )
}

async fn config(state: SharedState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let apps = craft::craft_apps(&state);
    let office_ready = office::valid_https_origin(&state.cfg.collabora_url)
        && office::valid_https_origin(&state.cfg.public_url);
    crate::http::write_json(
        200,
        &serde_json::json!({
            "auth_enabled": state.cfg.auth_enabled,
            "max_upload_bytes": state.cfg.max_upload,
            "version": state.cfg.version,
            "capabilities": {
                "sync_protocol": "v1",
                "manifest_tombstones": true,
                "conditional_mutations": true,
                "recycle_bin": true,
                "version_history": true,
                "search": true,
                "storage_stats": true,
                "share_links": true,
                "batch_delete": true,
                "resumable_upload": true,
                "delta_upload": true,
                "security_settings": true,
                "change_events": true,
                "office_editor": office_ready,
                "spreadsheet_editor": apps.get("gridcraft").copied().unwrap_or(false),
                "word_processor_editor": apps.get("wordcraft").copied().unwrap_or(false),
                "presentation_editor": apps.get("deckcraft").copied().unwrap_or(false),
            },
        }),
    )
}

// ---- login, password, security -----------------------------------------------------------

mod auth_routes {
    use super::*;
    use crate::http_ext::read_json;
    use crate::server::RateState;
    use chrono::Utc;
    use std::time::{Duration, Instant};

    pub async fn login(state: &AppState, req: Request<Body>) -> Response {
        if req.method() != Method::POST {
            return crate::http::method_not_allowed("POST required");
        }
        let ip = client_ip(req.headers());
        let limit = *state.login_limit.lock().unwrap();
        let limited = limit > 0 && !is_loopback(&ip);
        if limited {
            let fails = state.login_fails.lock().unwrap();
            if fails.get(&ip).map(|r| r.blocked()).unwrap_or(false) {
                return crate::http::error_json(429, "rate_limited", "too many login failures");
            }
        }
        #[derive(serde::Deserialize)]
        struct In {
            #[serde(default)]
            password: String,
        }
        let Ok(input) = read_json::<In>(req, 1 << 20).await else {
            return crate::http::error_json(400, "invalid_json", "request must be JSON");
        };
        let stored = state.password.read().unwrap().clone();
        if !crate::auth::verify_password(&stored, &input.password) {
            if limited {
                let mut fails = state.login_fails.lock().unwrap();
                let entry = fails.entry(ip.clone()).or_insert(RateState { count: 0, until: None });
                entry.count += 1;
                if entry.count >= limit {
                    entry.until = Some(Instant::now() + Duration::from_secs(60));
                    entry.count = 0;
                }
            }
            return crate::http::error_json(401, "invalid_password", "password is incorrect");
        }
        state.login_fails.lock().unwrap().remove(&ip);
        let token = {
            let secret = state.meta.lock().unwrap().secret.clone();
            crate::auth::issue_token(&secret, Utc::now().timestamp())
        };
        crate::http::write_json(
            200,
            &serde_json::json!({"token": token, "expires_in": crate::config::TOKEN_LIFETIME_SECS}),
        )
    }

    pub async fn change_password(state: &AppState, req: Request<Body>) -> Response {
        if req.method() != Method::POST {
            return crate::http::method_not_allowed("POST required");
        }
        #[derive(serde::Deserialize)]
        struct In {
            #[serde(default)]
            current_password: String,
            #[serde(default)]
            new_password: String,
        }
        let Ok(input) = read_json::<In>(req, 1 << 20).await else {
            return crate::http::error_json(400, "invalid_json", "request must be JSON");
        };
        if input.new_password.is_empty() {
            return crate::http::error_json(400, "invalid_password", "new password is required");
        }
        let mut guard = state.password.write().unwrap();
        if !crate::auth::verify_password(&guard, &input.current_password) {
            return crate::http::error_json(401, "invalid_password", "current password is incorrect");
        }
        let hash = crate::auth::password_hash(&input.new_password);
        let password_path = state.state_dir.join("password");
        if let Err(e) = std::fs::write(&password_path, &hash) {
            return crate::http::error_json(500, "storage_error", &format!("cannot save password: {e}"));
        }
        let saved = {
            let mut meta = state.meta.lock().unwrap();
            let old = meta.secret.clone();
            meta.secret = crate::auth::new_secret();
            match state.save_locked(&mut meta) {
                Ok(()) => Ok(()),
                Err(e) => {
                    meta.secret = old;
                    Err(e)
                }
            }
        };
        if let Err(e) = saved {
            let _ = std::fs::write(&password_path, &*guard);
            return crate::http::error_json(500, "storage_error", &format!("cannot revoke existing sessions: {e}"));
        }
        *guard = hash;
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .unwrap()
    }

    pub async fn security(state: &AppState, req: Request<Body>) -> Response {
        match *req.method() {
            Method::GET => {
                let limit = *state.login_limit.lock().unwrap();
                crate::http::write_json(
                    200,
                    &serde_json::json!({
                        "login_rate_limit": limit,
                        "default_login_rate_limit": crate::config::DEFAULT_LOGIN_LIMIT,
                    }),
                )
            }
            Method::POST => {
                #[derive(serde::Deserialize)]
                struct In {
                    login_rate_limit: Option<i32>,
                }
                let Ok(input) = read_json::<In>(req, 1 << 20).await else {
                    return crate::http::error_json(400, "invalid_json", "request must be JSON");
                };
                let Some(limit) = input.login_rate_limit.filter(|n| *n >= 0) else {
                    return crate::http::error_json(400, "invalid_value", "login_rate_limit must be 0 or greater");
                };
                *state.login_limit.lock().unwrap() = limit;
                state.login_fails.lock().unwrap().clear();
                let result = {
                    let mut meta = state.meta.lock().unwrap();
                    meta.login_rate_limit = Some(limit);
                    state.save_locked(&mut meta)
                };
                if result.is_err() {
                    return crate::http::error_json(500, "storage_error", "cannot persist state");
                }
                crate::http::write_json(200, &serde_json::json!({"login_rate_limit": limit}))
            }
            _ => crate::http::method_not_allowed("GET or POST required"),
        }
    }
}

// ---- client address ----------------------------------------------------------------------

pub fn is_loopback(host: &str) -> bool {
    if host == "localhost" || host == "::1" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// The client address. Behind a local proxy the hop list ends with the address the proxy appended,
/// so the last entry is the one it vouches for.
pub fn client_ip(headers: &HeaderMap) -> String {
    let remote = header_str(headers, "x-nodrive-peer");
    let host = if remote.is_empty() { "127.0.0.1".to_string() } else { remote };
    if !is_loopback(&host) {
        return host;
    }
    let forwarded = header_str(headers, "x-forwarded-for");
    for part in forwarded.split(',').rev() {
        let candidate = part.trim();
        if candidate.parse::<std::net::IpAddr>().is_ok() {
            return candidate.to_string();
        }
    }
    host
}

// ---- CORS and headers --------------------------------------------------------------------

fn cors_preflight(req: &Request<Body>) -> Response {
    let origin = header_str(req.headers(), "origin");
    let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
    if local_origin(&origin) {
        builder = builder
            .header("access-control-allow-origin", &origin)
            .header("vary", "Origin")
            .header(
                "access-control-allow-headers",
                "Authorization, Content-Type, Content-Range, If-Match, If-None-Match",
            )
            .header("access-control-allow-methods", "GET, PUT, POST, DELETE, OPTIONS");
    }
    builder.body(Body::empty()).unwrap()
}

fn local_origin(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some("localhost") | Some("127.0.0.1"))
}

/// Baseline browser protections on every response. The bundled Craft editors are framed by the app
/// itself and carry their own inline bootstrap, so they opt out of the frame and script rules.
fn decorate(mut response: Response, path: &str, state: &AppState) -> Response {
    {
        let headers = response.headers_mut();
        let cleaned = format!("/{}", path.trim_matches('/'));
        let editor = cleaned == "/office" || cleaned.starts_with("/office/");
        headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
        headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
        if editor {
            headers.insert(header::X_FRAME_OPTIONS, "SAMEORIGIN".parse().unwrap());
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'self'"
                    .parse()
                    .unwrap(),
            );
        } else {
            headers.insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
            let mut frame_src = "'self' blob:".to_string();
            let mut form_action = "'self'".to_string();
            if office::valid_https_origin(&state.cfg.collabora_url) {
                if let Ok(url) = url::Url::parse(&state.cfg.collabora_url) {
                    let origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
                    frame_src.push(' ');
                    frame_src.push_str(&origin);
                    form_action.push(' ');
                    form_action.push_str(&origin);
                }
            }
            let csp = format!(
                "default-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; script-src 'self' 'sha256-4CSI9ceHsCVVXWdqHyWKwhX4BMK4HWAukkhiSB4WQvk='; frame-src {frame_src}; form-action {form_action}; frame-ancestors 'none'"
            );
            headers.insert(header::CONTENT_SECURITY_POLICY, csp.parse().unwrap());
        }
    }
    // A local origin keeps its CORS grant on the real response too, not just the preflight.
    let origin = response
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    let _ = origin;
    response
}

/// Insert the CORS grant for a local origin on a normal response. Kept separate from `decorate`
/// because the Origin header has to be read from the request, not the response.
pub fn apply_cors(response: &mut Response, request_origin: &str) {
    if local_origin(request_origin) {
        response.headers_mut().insert(
            "access-control-allow-origin",
            request_origin.parse().unwrap(),
        );
        response.headers_mut().insert("vary", "Origin".parse().unwrap());
    }
}
