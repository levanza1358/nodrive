//! `state.json`: the single metadata file the server keeps. Every field name, every `omitempty`,
//! and the on-disk layout are the ones the Go server wrote, so a server built from this crate opens
//! an existing `STATE_DIR` unchanged and a server built from the old code can still read what this
//! one writes. Anything that would change the shape of this file is a data migration, not a refactor.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_empty_str(v: &str) -> bool {
    v.is_empty()
}

fn is_empty_map<V>(v: &BTreeMap<String, V>) -> bool {
    v.is_empty()
}

fn is_empty_vec<V>(v: &Vec<V>) -> bool {
    v.is_empty()
}

/// Go's zero `time.Time` is year 1 and marshals as `"0001-01-01T00:00:00Z"`, so a row written before
/// deletion times were recorded carries exactly that. It is compared through [`is_zero_time`], never
/// with `timestamp() != 0`, which is true for 1970 and false for this value.
pub fn zero_time() -> DateTime<Utc> {
    DateTime::<Utc>::from_naive_utc_and_offset(
        chrono::NaiveDate::from_ymd_opt(1, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap(),
        Utc,
    )
}

pub fn is_zero_time(at: &DateTime<Utc>) -> bool {
    *at == zero_time()
}

fn default_zero_time() -> DateTime<Utc> {
    zero_time()
}

/// One entry in the change log. `change_id` is a decimal string, not a number, because the cursor a
/// client stores is that exact string.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub change_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub from: String,
    pub action: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub hash: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_directory: bool,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileState {
    pub version: String,
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub hash: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub size: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub recycled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub explicitly_trashed: bool,
    /// A row from before deletion times were recorded carries Go's zero time, which is what a
    /// missing `modified_at` decodes to — not the Unix epoch, which `is_zero_time` would reject.
    #[serde(default = "default_zero_time")]
    pub modified_at: DateTime<Utc>,
}

impl FileState {
    /// A row that exists in state but has no bytes and no version yet. Used where the Go code
    /// compared against the zero struct.
    pub fn empty() -> Self {
        FileState {
            version: String::new(),
            hash: String::new(),
            size: 0,
            deleted: false,
            recycled: false,
            explicitly_trashed: false,
            modified_at: zero_time(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectoryState {
    pub version: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub recycled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub explicitly_trashed: bool,
    #[serde(default = "default_zero_time")]
    pub modified_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionEntry {
    pub version: String,
    pub hash: String,
    pub size: i64,
    pub blob: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Share {
    pub token: String,
    pub path: String,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub password_salt: String,
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub password_hash: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub max_downloads: i32,
    pub downloads: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comment {
    pub id: String,
    pub path: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
}

/// `state.json` root.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    pub secret: String,
    pub next_change_id: i64,
    /// Go writes `null` when the log is empty and there is no `omitempty` on this field, so a
    /// missing value has to serialize back as `null` and not as `[]`.
    pub changes: Option<Vec<Change>>,
    pub files: BTreeMap<String, FileState>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub directories: BTreeMap<String, DirectoryState>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub versions: BTreeMap<String, Vec<VersionEntry>>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub shares: BTreeMap<String, Share>,
    #[serde(default, skip_serializing_if = "is_empty_vec")]
    pub starred: Vec<String>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub comments: BTreeMap<String, Vec<Comment>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_rate_limit: Option<i32>,
}

impl Metadata {
    /// The change log as a slice, whether it was stored as `null`, missing, or a list.
    pub fn changes(&self) -> &[Change] {
        self.changes.as_deref().unwrap_or(&[])
    }

    pub fn changes_mut(&mut self) -> &mut Vec<Change> {
        self.changes.get_or_insert_with(Vec::new)
    }

    /// Normalise the maps after a load so the rest of the code never has to test for `None`.
    /// Go did the same in `newServerWithState` for `Files`, `Directories`, `Versions`, `Shares`.
    pub fn normalize(&mut self) {
        // The Go maps were never nullable in JSON, but a hand-edited file can hold `null`.
        // `serde` already turns `null` into an empty map for a `BTreeMap`, so only the log needs
        // attention: Go leaves `changes: null` in place and appends to it.
        if self.changes.is_none() {
            self.changes = Some(Vec::new());
        }
    }
}

/// The manifest body: every row, live and tombstoned, plus the current cursor. `files` and
/// `directories` are the raw state maps, so a client sees exactly what the change log is relative to.
pub fn metadata_manifest(meta: &Metadata) -> serde_json::Value {
    serde_json::json!({
        "change_id": meta.next_change_id.to_string(),
        "files": meta.files,
        "directories": meta.directories,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn parse(s: &str) -> Metadata {
        serde_json::from_str(s).expect("valid state.json")
    }

    #[test]
    fn reads_the_minimal_state_the_go_server_writes_on_a_fresh_directory() {
        let m = parse(r#"{"secret":"abc","next_change_id":0,"changes":null,"files":{}}"#);
        assert_eq!(m.secret, "abc");
        assert!(m.changes().is_empty());
        assert!(m.files.is_empty());
    }

    #[test]
    fn writes_null_changes_the_way_go_did() {
        let m = parse(r#"{"secret":"abc","next_change_id":0,"changes":null,"files":{}}"#);
        let out = serde_json::to_string(&m).unwrap();
        assert_eq!(out, r#"{"secret":"abc","next_change_id":0,"changes":null,"files":{}}"#);
    }

    #[test]
    fn round_trips_a_full_row_without_leaking_default_fields() {
        let m = parse(
            r#"{"secret":"s","next_change_id":9,"changes":[{"change_id":"9","path":"a/b.txt","action":"upload","version":"9","hash":"deadbeef","timestamp":"2026-12-05T00:07:09.70890518Z"}],"files":{"a/b.txt":{"version":"9","hash":"deadbeef","size":3,"modified_at":"2026-12-05T00:07:09.70890518Z"}}}"#,
        );
        let out = serde_json::to_string(&m).unwrap();
        // `deleted`, `recycled`, `explicitly_trashed`, `from`, `is_directory` are absent in the
        // source and must stay absent: Go marked them `omitempty`.
        assert!(!out.contains("\"deleted\""));
        assert!(!out.contains("\"from\""));
        assert!(!out.contains("\"is_directory\""));
        assert!(out.contains("\"change_id\":\"9\""));
        // An 8-digit fraction must survive as a value even though chrono renders it with 9.
        let back: Value = serde_json::from_str(&out).unwrap();
        let ts = back["files"]["a/b.txt"]["modified_at"].as_str().unwrap();
        assert!(ts.starts_with("2026-12-05T00:07:09.70890518"), "{ts}");
    }

    #[test]
    fn keeps_a_recycled_rows_flags() {
        let m = parse(
            r#"{"secret":"s","next_change_id":1,"changes":[],"files":{"x.pdf":{"version":"4","deleted":true,"recycled":true,"explicitly_trashed":true,"modified_at":"2026-12-01T00:00:00Z"}}}"#,
        );
        let st = &m.files["x.pdf"];
        assert!(st.deleted && st.recycled && st.explicitly_trashed);
        assert_eq!(st.size, 0);
    }

    #[test]
    fn reads_a_comment_with_and_without_a_resolution_time() {
        let m = parse(
            r#"{"secret":"s","next_change_id":1,"changes":[],"files":{},"comments":{"a.txt":[{"id":"c1","path":"a.txt","body":"note","created_at":"2026-12-04T10:00:00Z"},{"id":"c2","path":"a.txt","body":"done","created_at":"2026-12-04T11:00:00Z","resolved_at":"2026-12-04T12:00:00Z"}]}}"#,
        );
        let list = &m.comments["a.txt"];
        assert!(list[0].resolved_at.is_none());
        assert!(list[1].resolved_at.is_some());
        assert!(serde_json::to_string(&m).unwrap().contains("\"resolved_at\""));
    }

    #[test]
    fn keeps_a_share_with_its_password_and_counter() {
        let m = parse(
            r#"{"secret":"s","next_change_id":1,"changes":[],"files":{},"shares":{"t":{"token":"t","path":"a","expires_at":"2027-01-01T00:00:00Z","password_salt":"c2FsdA","password_hash":"pbkdf2-sha256$h","max_downloads":3,"downloads":1}}}"#,
        );
        let sh = &m.shares["t"];
        assert_eq!(sh.max_downloads, 3);
        assert_eq!(sh.downloads, 1);
        assert!(!sh.password_hash.is_empty());
    }

    #[test]
    fn keeps_the_login_rate_limit_override() {
        for raw in [r#""login_rate_limit":5"#, r#""login_rate_limit":0"#] {
            let m = parse(&format!(r#"{{"secret":"s","next_change_id":1,"changes":[],"files":{{}},{raw}}}"#));
            assert!(m.login_rate_limit.is_some());
        }
        let m = parse(r#"{"secret":"s","next_change_id":1,"changes":[],"files":{}}"#);
        assert!(m.login_rate_limit.is_none());
    }
}
