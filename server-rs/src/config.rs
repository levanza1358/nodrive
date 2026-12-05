//! Environment-derived configuration, read once at startup. The Go server read most of these per
//! request (`os.Getenv`); the values cannot change under a running process, so reading them once is
//! the same thing without the repeated lookups.

use std::env;

pub const TOKEN_LIFETIME_SECS: i64 = 24 * 60 * 60;
pub const PASSWORD_ITERATIONS: u32 = 100_000;
pub const DEFAULT_MAX_UPLOAD: i64 = 0;
pub const DEFAULT_LOGIN_LIMIT: i32 = 5;
pub const SHARE_PASSWORD_LIMIT: i32 = 10;
pub const TRASH_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
pub const DEFAULT_MAX_VERSIONS_PER_FILE: usize = 100;

pub fn getenv(key: &str, fallback: &str) -> String {
    match env::var(key) {
        Ok(v) if !v.is_empty() => v,
        _ => fallback.to_string(),
    }
}

pub fn build_version() -> String {
    // One VERSION file at the repository root, kept equal to the client version by
    // scripts/bump-version.mjs, so a release bump moves one number. It is embedded at compile time
    // exactly like Go's `//go:embed VERSION`: a deployed binary must not need the checkout to
    // report its version.
    let version = include_str!("../../VERSION").trim();
    if version.is_empty() {
        return env!("CARGO_PKG_VERSION").to_string();
    }
    version.to_string()
}

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: String,
    pub state_dir: String,
    pub listen_addr: String,
    pub web_dir: String,
    pub max_upload: i64,
    pub max_versions: usize,
    pub login_limit: i32,
    pub auth_enabled: bool,
    pub collabora_url: String,
    pub public_url: String,
    pub version: String,
}

impl Config {
    pub fn from_env() -> Config {
        let data_dir = getenv("DATA_DIR", "./data");
        let state_dir = getenv("STATE_DIR", &format!("{data_dir}-state"));
        let max_upload = env::var("MAX_UPLOAD_BYTES")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|n| *n >= 0)
            .unwrap_or(DEFAULT_MAX_UPLOAD);
        let max_versions = env::var("MAX_VERSIONS_PER_FILE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_VERSIONS_PER_FILE);
        let login_limit = env::var("LOGIN_RATE_LIMIT")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .filter(|n| *n >= 0)
            .unwrap_or(DEFAULT_LOGIN_LIMIT);
        Config {
            data_dir,
            state_dir,
            listen_addr: getenv("LISTEN_ADDR", "localhost:1325"),
            web_dir: getenv("WEB_DIR", "../web"),
            max_upload,
            max_versions,
            login_limit,
            auth_enabled: !env::var("AUTH_ENABLED")
                .map(|v| v.eq_ignore_ascii_case("false"))
                .unwrap_or(false),
            collabora_url: env::var("COLLABORA_URL")
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/')
                .to_string(),
            public_url: env::var("NODRIVE_PUBLIC_URL")
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/')
                .to_string(),
            version: build_version(),
        }
    }

    /// A cap of 0 means unlimited.
    pub fn exceeds_upload(&self, n: i64) -> bool {
        self.max_upload > 0 && n > self.max_upload
    }
}
