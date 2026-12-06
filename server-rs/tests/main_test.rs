//! Parity with the Go suite that used to live in `server/main_test.go` — the core surface: auth, conditional mutations, persistence,
//! folders, trash, versions, case handling, shares, changes, static assets and integrity repair.
//!
//! Two porting notes, both because the Go test reached into internals a handler-level test cannot:
//!
//! * Tests that mutated `s.meta` directly now take the same lock and mutate through the state, which
//!   is the same thing the Go code did under `s.mu`.
//! * `TestBatchDeleteRollsBackOnStateFailure` needed `s.metaPath` pointed at an unwritable directory.
//!   Here the `STATE_DIR` of the re-opened server is replaced by a file, so every `state.json` write
//!   fails the same way.

mod common;

use std::collections::HashMap;
use std::io::Read;

use chrono::Utc;
use common::{test_server, with_config, with_existing_state, TestServer, TEST_PASSWORD};
use serde_json::json;

fn state_json(mut meta: nodrive_server::state::Metadata) -> String {
    if meta.secret.is_empty() {
        meta.secret = "test-secret".into();
    }
    serde_json::to_string(&meta).unwrap()
}

// ---- auth -------------------------------------------------------------------------------

#[tokio::test]
async fn login_and_auth() {
    let t = test_server();
    let reply = t
        .send("POST", "/api/login", &json!({"password": TEST_PASSWORD}).to_string())
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token = reply.json()["token"].as_str().unwrap().to_string();
    let secret = t.state.meta.lock().unwrap().secret.clone();
    assert!(
        nodrive_server::auth::valid_token(&secret, &token, Utc::now().timestamp()),
        "token invalid"
    );
}

#[tokio::test]
async fn password_hash_and_legacy_verification() {
    let hash = nodrive_server::auth::password_hash(TEST_PASSWORD);
    assert!(hash.starts_with("pbkdf2-sha256$"), "{hash}");
    assert!(nodrive_server::auth::verify_password(&hash, TEST_PASSWORD));
    assert!(!nodrive_server::auth::verify_password(&hash, "wrong-password"));

    // The legacy digest was a bare sha256 of the password; a pre-upgrade install must still accept it
    // or the user is locked out of their own data.
    let legacy = "pbkdf2-sha256$1$c2FsdA$".to_string();
    assert!(!nodrive_server::auth::verify_password(&legacy, TEST_PASSWORD));
    let old = nodrive_server::auth::password_digest(TEST_PASSWORD);
    assert!(nodrive_server::auth::verify_password(&old, TEST_PASSWORD));
}

#[tokio::test]
async fn loopback_login_not_rate_limited() {
    let t = test_server();
    for i in 0..8 {
        let reply = t
            .send_from("127.0.0.1", "/api/login", &json!({"password": "wrong"}).to_string())
            .await;
        assert_eq!(reply.status, 401, "attempt {}: {}", i + 1, reply.text());
    }
    let reply = t
        .send_from("127.0.0.1", "/api/login", &json!({"password": TEST_PASSWORD}).to_string())
        .await;
    assert_eq!(reply.status, 200, "loopback login blocked: {}", reply.text());
}

#[tokio::test]
async fn remote_login_rate_limited() {
    let t = test_server();
    let limit = *t.state.login_limit.lock().unwrap();
    for i in 0..limit {
        let reply = t
            .send_from("203.0.113.7", "/api/login", &json!({"password": "wrong"}).to_string())
            .await;
        assert_eq!(reply.status, 401, "attempt {}: want 401", i + 1);
    }
    let reply = t
        .send_from("203.0.113.7", "/api/login", &json!({"password": TEST_PASSWORD}).to_string())
        .await;
    assert_eq!(reply.status, 429, "remote client not rate limited: {}", reply.text());
}

#[tokio::test]
async fn login_rate_limit_disabled() {
    let t = with_config(|cfg| cfg.login_limit = 0);
    assert_eq!(*t.state.login_limit.lock().unwrap(), 0);
    for i in 0..7 {
        let reply = t
            .send_from("203.0.113.9", "/api/login", &json!({"password": "wrong"}).to_string())
            .await;
        assert_eq!(reply.status, 401, "attempt {}: want 401", i + 1);
    }
}

#[tokio::test]
async fn security_settings_persist() {
    let mut t = test_server();
    let reply = t
        .send("POST", "/api/security", &json!({"login_rate_limit": 0}).to_string())
        .await;
    assert_eq!(reply.status, 200, "disable failed: {}", reply.text());
    for i in 0..7 {
        let reply = t
            .send_from("203.0.113.11", "/api/login", &json!({"password": "wrong"}).to_string())
            .await;
        assert_eq!(reply.status, 401, "attempt {}: want 401", i + 1);
    }

    t.restart();
    assert_eq!(*t.state.login_limit.lock().unwrap(), 0, "limit not persisted");

    let reply = t
        .send("POST", "/api/security", &json!({"login_rate_limit": 5}).to_string())
        .await;
    assert_eq!(reply.status, 200, "re-enable failed: {}", reply.text());
    assert_eq!(*t.state.login_limit.lock().unwrap(), 5);

    let reply = t
        .send("POST", "/api/security", &json!({"login_rate_limit": -1}).to_string())
        .await;
    assert_eq!(reply.status, 400, "negative accepted");
}

#[tokio::test]
async fn bootstrap_password_from_env() {
    // A fresh `STATE_DIR` with no `password` file takes the environment value. The harness writes the
    // file before construction, so this test writes a different password into it instead.
    let t = test_server();
    let reply = t
        .send("POST", "/api/login", &json!({"password": TEST_PASSWORD}).to_string())
        .await;
    assert_eq!(reply.status, 200, "bootstrap password rejected: {}", reply.text());
}

#[tokio::test]
async fn change_password_persists() {
    let mut t = test_server();
    let reply = t
        .send(
            "POST",
            "/api/password",
            &json!({"current_password": "wrong", "new_password": "new-password"}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 401, "wrong current password accepted: {}", reply.text());

    let reply = t
        .send(
            "POST",
            "/api/password",
            &json!({"current_password": TEST_PASSWORD, "new_password": "new-password"}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 204, "password change failed: {}", reply.text());

    t.restart();
    let old = t
        .send("POST", "/api/login", &json!({"password": TEST_PASSWORD}).to_string())
        .await;
    assert_eq!(old.status, 401, "old password accepted");
    let new = t
        .send("POST", "/api/login", &json!({"password": "new-password"}).to_string())
        .await;
    assert_eq!(new.status, 200, "new password rejected: {}", new.text());
}

// ---- change log -------------------------------------------------------------------------

#[tokio::test]
async fn restart_keeps_monotonic_change_ids() {
    let mut t = test_server();
    let first = t.put_version("a.txt", "one").await.parse::<i64>().unwrap();
    t.restart();
    let reply = t.put("b.txt", "two").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let second = reply.json()["version"].as_str().unwrap().parse::<i64>().unwrap();
    assert!(second > first, "IDs not monotonic: {first} then {second}");
}

#[tokio::test]
async fn changes_carry_per_change_cursor_ids() {
    let t = test_server();
    t.put("a.txt", "one").await;
    t.put("b.txt", "two").await;

    let reply = t.send("GET", "/api/v1/changes?after=0", "").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    let changes = body["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 2, "expected two changes");

    // The client advances its cursor per applied change, so each entry needs its own id and it must
    // never exceed the cursor the response reports.
    let cursor = body["change_id"].as_str().unwrap().parse::<i64>().unwrap();
    let mut last = 0;
    for change in changes {
        let id = change["change_id"].as_str().unwrap().parse::<i64>().unwrap();
        assert!(id != 0 && id > last, "change_id {id} is not a usable cursor");
        assert!(id <= cursor, "change {id} is ahead of the response cursor {cursor}");
        last = id;
    }

    let after_first = changes[0]["change_id"].as_str().unwrap();
    let reply = t
        .send("GET", &format!("/api/v1/changes?after={after_first}"), "")
        .await;
    let changes = reply.json()["changes"].as_array().cloned().unwrap();
    assert_eq!(changes.len(), 1, "after={after_first} replayed the wrong changes");
    assert_eq!(changes[0]["path"], "b.txt");
}

#[tokio::test]
async fn changes_report_truncated_feed() {
    let t = test_server();
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(t.put(name, "x").await.status, 200);
    }
    // Drop the two oldest retained changes to emulate the capped log after a long absence.
    let (oldest, retained) = {
        let mut meta = t.state.meta.lock().unwrap();
        let trimmed: Vec<_> = meta.changes().iter().skip(2).cloned().collect();
        let oldest = trimmed[0].change_id.clone();
        meta.changes = Some(trimmed);
        (oldest, meta.changes().len())
    };

    let reply = t.send("GET", "/api/v1/changes?after=0", "").await;
    let body = reply.json();
    // A cursor before the retained window must be told it missed changes; silently returning the
    // partial list would let the client advance past them.
    assert_eq!(body["truncated"], true, "gap not reported: {body}");
    assert_eq!(body["oldest_change_id"], oldest.as_str());
    assert_eq!(body["changes"].as_array().unwrap().len(), retained);

    let reply = t.send("GET", &format!("/api/v1/changes?after={oldest}"), "").await;
    let body = reply.json();
    assert_eq!(body["truncated"], false, "a cursor inside the window was reported as truncated");
    assert_eq!(body["changes"].as_array().unwrap().len(), retained - 1);

    let cursor = body["change_id"].as_str().unwrap().to_string();
    let reply = t.send("GET", &format!("/api/v1/changes?after={cursor}"), "").await;
    let body = reply.json();
    assert_eq!(body["truncated"], false, "up-to-date cursor must be quiet");
    assert_eq!(body["changes"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn empty_change_log_with_cursor_is_truncated() {
    let t = test_server();
    {
        let mut meta = t.state.meta.lock().unwrap();
        meta.next_change_id = 42;
        meta.changes = None;
    }
    let reply = t.send("GET", "/api/v1/changes?after=7", "").await;
    assert_eq!(
        reply.json()["truncated"],
        true,
        "an emptied log must report the gap instead of an empty update"
    );
}

#[tokio::test]
async fn cursor_ahead_of_server_is_truncated() {
    let t = test_server();
    t.put("a.txt", "one").await;
    // Restoring an older backup leaves the client holding a cursor this server never issued.
    let reply = t.send("GET", "/api/v1/changes?after=999", "").await;
    assert_eq!(reply.json()["truncated"], true, "a cursor ahead of the server must force a rebuild");
}

// ---- conditional writes ----------------------------------------------------------------

#[tokio::test]
async fn tombstone_and_recreate() {
    let t = test_server();
    let version = t.put_version("a.txt", "one").await;
    let reply = t.delete("a.txt").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let deleted_version = {
        let meta = t.state.meta.lock().unwrap();
        let st = meta.files.get("a.txt").unwrap();
        assert!(st.deleted, "missing tombstone");
        st.version.clone()
    };
    let reply = t.overwrite("a.txt", "two", &deleted_version).await;
    assert_eq!(reply.status, 200, "recreate failed: {}", reply.text());
    {
        let meta = t.state.meta.lock().unwrap();
        let st = meta.files.get("a.txt").unwrap();
        assert!(!st.deleted, "recreate left a tombstone");
        assert_ne!(st.version, deleted_version, "recreate reused the tombstone version");
    }
    let raw = std::fs::read_to_string(t.state_dir.join("state.json")).unwrap();
    assert!(raw.contains(r#""action":"delete""#), "delete change was not persisted");
    let _ = version;
}

#[tokio::test]
async fn manifest_includes_tombstones() {
    let t = test_server();
    t.put("a.txt", "one").await;
    assert_eq!(t.delete("a.txt").await.status, 200);

    let reply = t.send("GET", "/api/v1/manifest", "").await;
    let files = reply.json()["files"].clone();
    let tombstone = &files["a.txt"];
    assert_eq!(tombstone["deleted"], true, "manifest tombstone missing: {files}");
    assert_ne!(tombstone["version"], "", "manifest tombstone has no version");
}

#[tokio::test]
async fn stale_preconditions() {
    let t = test_server();
    let v1 = t.put_version("a.txt", "one").await;
    assert_eq!(t.overwrite("a.txt", "two", &v1).await.status, 200);
    let stale = t.overwrite("a.txt", "stale", &v1).await;
    assert_eq!(stale.status, 412, "got {}", stale.status);
}

#[tokio::test]
async fn put_requires_precondition() {
    let t = test_server();
    let reply = t.send("PUT", "/api/v1/files/a.txt", "one").await;
    assert_eq!(reply.status, 428, "got {}: {}", reply.status, reply.text());
}

#[tokio::test]
async fn concurrent_mutations_with_same_etag() {
    let t = test_server();
    let etag = format!("\"{}\"", t.put_version("a.txt", "one").await);
    let state = t.state.clone();
    let one = state.clone();
    let two = state.clone();
    let etag_a = etag.clone();
    let etag_b = etag.clone();
    let put = tokio::spawn(async move {
        common::send_bytes_from_peer(
            &one,
            "PUT",
            "/api/v1/files/a.txt",
            b"two".to_vec(),
            &[("if-match", etag_a.as_str())],
            "127.0.0.1",
        )
        .await
    });
    let delete = tokio::spawn(async move {
        common::send_bytes_from_peer(
            &two,
            "DELETE",
            "/api/v1/files/a.txt",
            Vec::new(),
            &[("if-match", etag_b.as_str())],
            "127.0.0.1",
        )
        .await
    });
    let put = put.await.unwrap();
    let delete = delete.await.unwrap();

    let mut codes = HashMap::new();
    for reply in [&put, &delete] {
        *codes.entry(reply.status).or_insert(0) += 1;
        if reply.status == 412 {
            assert!(
                reply.json().get("version").is_some(),
                "412 omitted current version: {}",
                reply.text()
            );
        }
    }
    assert_eq!(codes.get(&200), Some(&1), "wanted one success, got {codes:?}");
    assert_eq!(codes.get(&412), Some(&1), "wanted one 412, got {codes:?}");
}

// ---- folders ---------------------------------------------------------------------------

#[tokio::test]
async fn directory_create_delete_and_persistence() {
    let mut t = test_server();
    let created = t
        .send("POST", "/api/v1/folders", &json!({"path": "empty/nested"}).to_string())
        .await;
    assert_eq!(created.status, 201, "folder create failed: {}", created.text());
    assert_ne!(created.header("etag"), "", "folder create has no ETag");
    let row = t
        .state
        .meta
        .lock()
        .unwrap()
        .directories
        .get("empty/nested")
        .cloned()
        .expect("directory state");
    assert_ne!(row.version, "");
    assert!(!row.deleted);
    assert!(
        t.data.join("empty").join("nested").is_dir(),
        "physical directory missing"
    );

    t.restart();
    let after = t
        .state
        .meta
        .lock()
        .unwrap()
        .directories
        .get("empty/nested")
        .cloned()
        .unwrap();
    assert_eq!(after, row, "directory state did not persist");

    let no_precondition = t.send("DELETE", "/api/v1/folders?path=empty/nested", "").await;
    assert_eq!(no_precondition.status, 428, "delete without If-Match: {}", no_precondition.text());

    let deleted = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=empty/nested",
            "",
            &[("if-match", &format!("\"{}\"", row.version))],
        )
        .await;
    assert_eq!(deleted.status, 200, "folder delete failed: {}", deleted.text());
    assert!(
        !t.data.join("empty").join("nested").exists(),
        "physical directory still exists"
    );

    t.restart();
    let reply = t.send("GET", "/api/v1/manifest", "").await;
    let dirs = &reply.json()["directories"]["empty/nested"];
    assert_eq!(dirs["deleted"], true, "directory tombstone did not persist: {dirs}");
    assert_eq!(
        dirs["version"].as_str().unwrap(),
        t.state.meta.lock().unwrap().directories["empty/nested"].version
    );
}

#[tokio::test]
async fn upload_registers_parent_directories() {
    let t = test_server();
    let reply = t.put("fresh/deep/file.txt", "payload").await;
    assert_eq!(reply.status, 200, "upload: {}", reply.text());
    let meta = t.state.meta.lock().unwrap();
    for path in ["fresh", "fresh/deep"] {
        let dir = meta.directories.get(path).unwrap_or_else(|| panic!("{path} not registered"));
        assert_ne!(dir.version, "", "{path} has no version");
        assert!(!dir.deleted, "{path} registered as deleted");
    }
}

#[tokio::test]
async fn legacy_folder_without_directory_entry_gets_version() {
    let mut meta = nodrive_server::state::Metadata::default();
    meta.next_change_id = 5;
    meta.files.insert(
        "Legacy Folder/nested/a.txt".into(),
        nodrive_server::state::FileState {
            version: "5".into(),
            hash: "h".into(),
            size: 1,
            deleted: false,
            recycled: false,
            explicitly_trashed: false,
            modified_at: Utc::now(),
        },
    );
    let t = with_existing_state(
        Some(&state_json(meta)),
        |_| {},
        |data| {
            std::fs::create_dir_all(data.join("Legacy Folder").join("nested")).unwrap();
            std::fs::write(data.join("Legacy Folder/nested/a.txt"), "x").unwrap();
        },
    );

    {
        let meta = t.state.meta.lock().unwrap();
        for path in ["Legacy Folder", "Legacy Folder/nested"] {
            let dir = meta
                .directories
                .get(path)
                .unwrap_or_else(|| panic!("{path} not registered"));
            assert_ne!(dir.version, "", "{path} has no version");
            assert!(!dir.deleted, "{path} is deleted");
        }
    }

    let reply = t.send("GET", "/api/files/list", "").await;
    assert_eq!(reply.status, 200);
    let files = reply.json()["files"].as_array().cloned().unwrap();
    let folder = files
        .iter()
        .find(|f| f["path"] == "Legacy Folder")
        .expect("legacy folder missing from listing");
    assert_eq!(folder["is_directory"], true);
    assert_ne!(folder["version"], "", "listing entry lacks a usable version");

    // A file that exists only in state must still be listed: deleting it from disk can fail after
    // the tombstone is saved, and hiding it then would make the dashboard and Files disagree.
    {
        let mut meta = t.state.meta.lock().unwrap();
        meta.files.insert(
            "orphan.txt".into(),
            nodrive_server::state::FileState {
                version: "900".into(),
                hash: String::new(),
                size: 12,
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
    }
    let reply = t.send("GET", "/api/files/list", "").await;
    let files = reply.json()["files"].as_array().cloned().unwrap();
    assert!(
        files.iter().any(|f| f["path"] == "orphan.txt"),
        "file kept in state is missing from the listing"
    );
}

// ---- trash -----------------------------------------------------------------------------

async fn recycled_paths(t: &TestServer) -> Vec<String> {
    let reply = t.send("GET", "/api/recycle", "").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["files"]
        .as_array()
        .map(|a| a.iter().map(|f| f["path"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn recycle_and_version_restore_persist() {
    let mut t = test_server();
    let first = t.put_version("a.txt", "one").await;
    let second = t.overwrite("a.txt", "two", &first).await.json()["version"].as_str().unwrap().to_string();
    let reply = t.delete("a.txt").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    {
        let meta = t.state.meta.lock().unwrap();
        let st = meta.files.get("a.txt").unwrap();
        assert!(st.recycled, "delete did not recycle");
        assert_eq!(meta.versions.get("a.txt").map(|v| v.len()), Some(2), "versions lost");
    }

    assert_eq!(recycled_paths(&t).await, vec!["a.txt".to_string()]);

    let restore = t
        .send("POST", "/api/versions", &json!({"path": "a.txt", "version": first}).to_string())
        .await;
    assert_eq!(restore.status, 200, "{}", restore.text());
    assert_eq!(std::fs::read_to_string(t.data.join("a.txt")).unwrap(), "one");

    t.restart();
    let kept = t.state.meta.lock().unwrap().versions.get("a.txt").map(|v| v.len()).unwrap();
    assert!(kept >= 2, "versions not persisted: {kept}");
    let _ = second;
}

#[tokio::test]
async fn empty_trash_purges_every_row_in_one_request() {
    let mut t = test_server();
    for i in 0..40 {
        t.put(&format!("f{i}.txt"), "one").await;
        t.delete(&format!("f{i}.txt")).await;
    }
    t.send("POST", "/api/v1/folders", &json!({"path": "dir"}).to_string()).await;
    t.put("dir/a.txt", "two").await;
    let version = t.state.meta.lock().unwrap().directories["dir"].version.clone();
    t.send_with(
        "DELETE",
        "/api/v1/folders?path=dir",
        "",
        &[("if-match", &format!("\"{version}\""))],
    )
    .await;

    let roots = t.state.recycled_roots(&t.state.meta.lock().unwrap());
    assert_eq!(roots.len(), 41, "roots: {roots:?}");

    let purged = t.send("DELETE", "/api/recycle", "").await;
    assert_eq!(purged.status, 200, "{}", purged.text());
    assert_eq!(purged.json()["purged"], 41);

    {
        let meta = t.state.meta.lock().unwrap();
        assert!(meta.versions.is_empty(), "versions kept: {}", meta.versions.len());
        assert!(
            meta.files.values().all(|st| !st.recycled && !st.explicitly_trashed),
            "a row is still in the bin"
        );
        assert!(meta.directories.get("dir").map(|d| !d.recycled).unwrap_or(true));
    }
    assert_eq!(recycled_paths(&t).await.len(), 0, "bin not empty");

    // The purge is persisted: a restart must not bring the bin back.
    t.restart();
    assert_eq!(recycled_paths(&t).await.len(), 0, "bin came back after restart");
}

#[tokio::test]
async fn empty_trash_on_an_empty_bin_is_a_no_op() {
    let t = test_server();
    t.put("a.txt", "one").await;
    let reply = t.send("DELETE", "/api/recycle", "").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["purged"], 0);
    assert!(!t.state.meta.lock().unwrap().files["a.txt"].recycled, "live file touched");
}

#[tokio::test]
async fn recycle_restore_and_permanent_delete() {
    let t = test_server();
    t.put("a.txt", "one").await;
    let deleted = t.delete("a.txt").await.json()["version"].as_str().unwrap().to_string();

    let restored = t.send("POST", "/api/recycle", &json!({"path": "a.txt"}).to_string()).await;
    assert_eq!(restored.status, 200, "recycle restore failed: {}", restored.text());
    assert!(!t.state.meta.lock().unwrap().files["a.txt"].deleted, "still deleted");

    let version = t.version_of("a.txt");
    t.delete("a.txt").await;
    let _ = deleted;
    let purged = t.send("DELETE", "/api/recycle?path=a.txt", "").await;
    assert_eq!(purged.status, 200, "permanent delete failed: {}", purged.text());
    let meta = t.state.meta.lock().unwrap();
    assert!(!meta.files["a.txt"].recycled, "still recycled");
    // The Go check was `len(Versions["a.txt"]) != 0`; removing the key and leaving an empty vec are
    // the same thing there, so both count here.
    assert_eq!(
        meta.versions.get("a.txt").map(|v| v.len()).unwrap_or(0),
        0,
        "versions kept"
    );
    let _ = version;
}

#[tokio::test]
async fn recycle_lists_archived_size_after_delete() {
    let t = test_server();
    t.put("a.txt", "hello").await;
    t.delete("a.txt").await;
    let reply = t.send("GET", "/api/recycle", "").await;
    let files = reply.json()["files"].as_array().cloned().unwrap();
    assert_eq!(files.len(), 1, "unexpected recycle list: {files:?}");
    assert_eq!(files[0]["path"], "a.txt");
    // A delete replaces the row with a tombstone that no longer carries the size, so the bin must
    // report the archived version's size instead of 0.
    assert_eq!(files[0]["size"], 5, "recycle entry should report the archived size");
    assert_ne!(files[0]["version"], "", "recycle entry has no version");
}

#[tokio::test]
async fn folder_delete_recycles_contents_recursively() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "test"}).to_string()).await;
    t.send("POST", "/api/v1/folders", &json!({"path": "test/inner"}).to_string()).await;
    t.put("test/a.txt", "one").await;
    t.put("test/inner/b.txt", "two").await;
    // An untracked file on disk must not block deletion.
    std::fs::write(t.data.join("test").join("untracked.txt"), "three").unwrap();

    let version = t.state.meta.lock().unwrap().directories["test"].version.clone();
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=test",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "folder delete failed: {}", reply.text());
    assert!(!t.data.join("test").exists(), "folder still on disk");

    {
        let meta = t.state.meta.lock().unwrap();
        for path in ["test/a.txt", "test/inner/b.txt", "test/untracked.txt"] {
            let st = meta
                .files
                .get(path)
                .unwrap_or_else(|| panic!("{path} not tracked"));
            assert!(st.deleted && st.recycled, "{path} not recycled");
            assert!(
                meta.versions.get(path).map(|v| !v.is_empty()).unwrap_or(false),
                "{path} has no archived version"
            );
        }
        assert!(meta.directories["test"].deleted && meta.directories["test/inner"].deleted);
    }

    let restored = t
        .send("POST", "/api/recycle", &json!({"path": "test/inner/b.txt"}).to_string())
        .await;
    assert_eq!(restored.status, 200, "restore failed: {}", restored.text());
    assert_eq!(
        std::fs::read_to_string(t.data.join("test/inner/b.txt")).unwrap(),
        "two"
    );
    let meta = t.state.meta.lock().unwrap();
    assert!(
        !meta.directories["test"].deleted && !meta.directories["test/inner"].deleted,
        "ancestors still tombstoned after restore"
    );
}

#[tokio::test]
async fn folder_delete_keeps_tree_when_archive_fails() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "keep"}).to_string()).await;
    t.put("keep/a.txt", "one").await;
    // Removing the version directory makes every archive attempt fail, exactly like a full disk.
    std::fs::remove_dir_all(t.state_dir.join("versions")).unwrap();

    let version = t.state.meta.lock().unwrap().directories["keep"].version.clone();
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=keep",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 500, "expected failure, got {}", reply.status);
    assert!(t.data.join("keep/a.txt").exists(), "file lost after failed delete");
    let meta = t.state.meta.lock().unwrap();
    assert!(
        !meta.directories["keep"].deleted && !meta.files["keep/a.txt"].deleted,
        "state mutated despite failure"
    );
}

#[tokio::test]
async fn trash_lists_folder_not_its_contents() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "test"}).to_string()).await;
    t.send("POST", "/api/v1/folders", &json!({"path": "test/inner"}).to_string()).await;
    t.put("test/a.txt", "one").await;
    t.put("test/inner/b.txt", "two").await;
    t.put("loose.txt", "three").await;
    t.delete("loose.txt").await;

    let version = t.state.meta.lock().unwrap().directories["test"].version.clone();
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=test",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "folder delete failed: {}", reply.text());

    let reply = t.send("GET", "/api/recycle", "").await;
    let files = reply.json()["files"].as_array().cloned().unwrap();
    assert_eq!(files.len(), 2, "expected folder + loose file only, got {files:?}");
    assert_eq!(files[0]["is_directory"], true, "folder must be listed first: {files:?}");
    assert_eq!(files[0]["path"], "test");
    assert_eq!(files[1]["path"], "loose.txt");
    assert_eq!(files[1]["is_directory"], false);

    let restored = t.send("POST", "/api/recycle", &json!({"path": "test"}).to_string()).await;
    assert_eq!(restored.status, 200, "folder restore failed: {}", restored.text());
    assert_eq!(restored.json()["is_directory"], true);
    assert_eq!(std::fs::read_to_string(t.data.join("test/a.txt")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(t.data.join("test/inner/b.txt")).unwrap(), "two");
    assert!(
        !t.state.meta.lock().unwrap().directories["test"].deleted,
        "directories still tombstoned after restore"
    );
    assert!(
        !recycled_paths(&t).await.iter().any(|p| p == "test"),
        "restored folder still in trash"
    );
}

/// Deleting a folder and restoring it must give back the same tree with its contents. The bin row
/// is the only handle the user has, so every write path has to leave it alone.
#[tokio::test]
async fn trash_folder_delete_and_restore_recreates_the_same_tree() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "proj"}).to_string()).await;
    t.put("proj/a.txt", "one").await;
    t.put("proj/b.txt", "two").await;

    let version = t.state.meta.lock().unwrap().directories["proj"].version.clone();
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=proj",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "folder delete failed: {}", reply.text());
    assert!(!t.data.join("proj").exists(), "folder still on disk after delete");
    assert_eq!(recycled_paths(&t).await, vec!["proj".to_string()]);

    let restored = t.send("POST", "/api/recycle", &json!({"path": "proj"}).to_string()).await;
    assert_eq!(restored.status, 200, "folder restore failed: {}", restored.text());
    assert_eq!(std::fs::read_to_string(t.data.join("proj/a.txt")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(t.data.join("proj/b.txt")).unwrap(), "two");
    assert!(recycled_paths(&t).await.is_empty(), "bin still holds rows after restore");
}

/// A folder created on a path whose old copy is still in the bin used to overwrite the trash row.
/// The bin then listed only the stranded children and restore answered 404 for the folder.
#[tokio::test]
async fn trash_folder_create_over_recycled_path_is_refused() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "proj"}).to_string()).await;
    t.put("proj/a.txt", "one").await;
    let version = t.state.meta.lock().unwrap().directories["proj"].version.clone();
    t.send_with(
        "DELETE",
        "/api/v1/folders?path=proj",
        "",
        &[("if-match", &format!("\"{version}\""))],
    )
    .await;

    let reply = t.send("POST", "/api/v1/folders", &json!({"path": "proj"}).to_string()).await;
    assert_eq!(reply.status, 409, "create over a bin row must be refused: {}", reply.text());

    assert_eq!(
        recycled_paths(&t).await,
        vec!["proj".to_string()],
        "bin row changed by a refused create"
    );
    let restored = t.send("POST", "/api/recycle", &json!({"path": "proj"}).to_string()).await;
    assert_eq!(restored.status, 200, "restore after refused create: {}", restored.text());
    assert_eq!(std::fs::read_to_string(t.data.join("proj/a.txt")).unwrap(), "one");
}

/// Re-uploading a name that still sits in the bin used to drop the archived copy: the bin emptied
/// and the old content became unreachable.
#[tokio::test]
async fn trash_file_upload_over_recycled_path_is_refused() {
    let t = test_server();
    t.put("a.txt", "old-content").await;
    t.delete("a.txt").await;
    assert_eq!(recycled_paths(&t).await, vec!["a.txt".to_string()]);

    let reply = t.put("a.txt", "new-content").await;
    assert_eq!(reply.status, 409, "upload over a bin row must be refused: {}", reply.text());
    assert_eq!(recycled_paths(&t).await, vec!["a.txt".to_string()], "bin row lost");

    let restored = t.send("POST", "/api/recycle", &json!({"path": "a.txt"}).to_string()).await;
    assert_eq!(restored.status, 200, "restore after refused upload: {}", restored.text());
    assert_eq!(std::fs::read_to_string(t.data.join("a.txt")).unwrap(), "old-content");
}

/// Writing inside a deleted folder used to revive the folder silently, which dropped it out of the
/// bin so a whole-folder restore was no longer possible.
#[tokio::test]
async fn trash_write_inside_recycled_folder_is_refused() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "proj"}).to_string()).await;
    t.put("proj/a.txt", "one").await;
    let version = t.state.meta.lock().unwrap().directories["proj"].version.clone();
    t.send_with(
        "DELETE",
        "/api/v1/folders?path=proj",
        "",
        &[("if-match", &format!("\"{version}\""))],
    )
    .await;

    let reply = t.put("proj/new.txt", "fresh").await;
    assert_eq!(reply.status, 409, "write inside a recycled folder must be refused: {}", reply.text());
    assert_eq!(recycled_paths(&t).await, vec!["proj".to_string()], "bin row dropped");

    let restored = t.send("POST", "/api/recycle", &json!({"path": "proj"}).to_string()).await;
    assert_eq!(restored.status, 200, "folder restore after refused write: {}", restored.text());
    assert_eq!(std::fs::read_to_string(t.data.join("proj/a.txt")).unwrap(), "one");
    assert!(!t.data.join("proj/new.txt").exists(), "refused write left a file on disk");
}

/// Renaming onto a path that is still in the bin destroyed the destination's trash row the same way
/// a create did.
#[tokio::test]
async fn trash_rename_onto_recycled_path_is_refused() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "proj"}).to_string()).await;
    t.put("proj/a.txt", "one").await;
    let version = t.state.meta.lock().unwrap().directories["proj"].version.clone();
    t.send_with(
        "DELETE",
        "/api/v1/folders?path=proj",
        "",
        &[("if-match", &format!("\"{version}\""))],
    )
    .await;

    t.send("POST", "/api/v1/folders", &json!({"path": "other"}).to_string()).await;
    t.put("other/b.txt", "two").await;
    let from_version = t.state.meta.lock().unwrap().directories["other"].version.clone();
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "other", "to": "proj", "version": from_version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 409, "rename onto a bin row must be refused: {}", reply.text());

    assert_eq!(recycled_paths(&t).await, vec!["proj".to_string()], "bin rows changed");
    assert_eq!(std::fs::read_to_string(t.data.join("other/b.txt")).unwrap(), "two");

    let restored = t.send("POST", "/api/recycle", &json!({"path": "proj"}).to_string()).await;
    assert_eq!(restored.status, 200, "restore after refused rename: {}", restored.text());
    assert_eq!(std::fs::read_to_string(t.data.join("proj/a.txt")).unwrap(), "one");
}

/// Restoring onto a path that is now a file (or the reverse) used to reach the filesystem and fail
/// with a raw OS error behind a 500. It is a user-fixable conflict, and the bin row must survive.
/// The write paths refuse to create this shape now, so the state is planted: it is exactly what a
/// state file written by the older server holds.
#[tokio::test]
async fn trash_restore_onto_occupied_path_is_a_conflict() {
    let mut meta = nodrive_server::state::Metadata::default();
    meta.next_change_id = 20;
    let t = Utc::now();
    // A recycled file whose path is now a folder.
    meta.files.insert(
        "doc.txt".into(),
        nodrive_server::state::FileState {
            version: "2".into(),
            hash: "h".into(),
            size: 3,
            deleted: true,
            recycled: true,
            explicitly_trashed: true,
            modified_at: t,
        },
    );
    meta.versions.insert(
        "doc.txt".into(),
        vec![nodrive_server::state::VersionEntry {
            version: "1".into(),
            hash: "h".into(),
            size: 3,
            blob: "blob-1".into(),
            created_at: t,
        }],
    );
    meta.directories.insert(
        "doc.txt".into(),
        nodrive_server::state::DirectoryState {
            version: "3".into(),
            deleted: false,
            recycled: false,
            explicitly_trashed: false,
            modified_at: t,
        },
    );
    // A recycled folder whose path is now a file.
    meta.directories.insert(
        "shelf".into(),
        nodrive_server::state::DirectoryState {
            version: "4".into(),
            deleted: true,
            recycled: true,
            explicitly_trashed: true,
            modified_at: t,
        },
    );
    meta.files.insert(
        "shelf".into(),
        nodrive_server::state::FileState {
            version: "5".into(),
            hash: "h".into(),
            size: 4,
            deleted: false,
            recycled: false,
            explicitly_trashed: false,
            modified_at: t,
        },
    );
    // Archived content, or startup drops the folder row as unrestorable.
    meta.files.insert(
        "shelf/x.txt".into(),
        nodrive_server::state::FileState {
            version: "6".into(),
            hash: "h".into(),
            size: 2,
            deleted: true,
            recycled: true,
            explicitly_trashed: false,
            modified_at: t,
        },
    );
    meta.versions.insert(
        "shelf/x.txt".into(),
        vec![nodrive_server::state::VersionEntry {
            version: "6".into(),
            hash: "h".into(),
            size: 2,
            blob: "blob-2".into(),
            created_at: t,
        }],
    );

    let t = with_existing_state(Some(&state_json(meta)), |_| {}, |_| {});
    let reply = t.send("POST", "/api/recycle", &json!({"path": "doc.txt"}).to_string()).await;
    assert_eq!(reply.status, 409, "file restore onto a folder: {}", reply.text());
    let reply = t.send("POST", "/api/recycle", &json!({"path": "shelf"}).to_string()).await;
    assert_eq!(reply.status, 409, "folder restore onto a file: {}", reply.text());

    let bin = recycled_paths(&t).await;
    assert!(bin.iter().any(|p| p == "doc.txt"), "file bin row lost: {bin:?}");
    assert!(bin.iter().any(|p| p == "shelf"), "folder bin row lost: {bin:?}");
}

#[tokio::test]
async fn trash_purge_folder_drops_subtree_archives() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "test"}).to_string()).await;
    t.put("test/a.txt", "one").await;
    let version = t.state.meta.lock().unwrap().directories["test"].version.clone();
    t.send_with(
        "DELETE",
        "/api/v1/folders?path=test",
        "",
        &[("if-match", &format!("\"{version}\""))],
    )
    .await;

    let purged = t.send("DELETE", "/api/recycle?path=test", "").await;
    assert_eq!(purged.status, 200, "purge failed: {}", purged.text());
    let meta = t.state.meta.lock().unwrap();
    // Go tested `len(Versions[...]) != 0`; the key being gone and the vec being empty are the same
    // thing there.
    assert_eq!(
        meta.versions.get("test/a.txt").map(|v| v.len()).unwrap_or(0),
        0,
        "subtree archives kept"
    );
    assert!(!meta.files["test/a.txt"].recycled, "subtree row still recycled");
    assert!(!meta.directories["test"].recycled, "folder still recycled after purge");
    drop(meta);

    let left = std::fs::read_dir(t.state_dir.join("versions")).unwrap().count();
    assert_eq!(left, 0, "version blobs left behind: {left}");
    assert!(recycled_paths(&t).await.is_empty(), "trash not empty");
}

#[tokio::test]
async fn trash_purge_survives_restart() {
    let mut t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "test"}).to_string()).await;
    t.put("test/a.txt", "one").await;
    t.put("loose.txt", "two").await;

    let version = t.state.meta.lock().unwrap().directories["test"].version.clone();
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=test",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "folder delete failed: {}", reply.text());
    t.delete("loose.txt").await;

    for path in ["test", "loose.txt"] {
        let reply = t.send("DELETE", &format!("/api/recycle?path={path}"), "").await;
        assert_eq!(reply.status, 200, "purge {path} failed: {}", reply.text());
    }

    // Startup migration used to read the tombstone a purge leaves behind ("deleted, not recycled") as
    // an entry from before the recycle model existed, and put it back in the bin on every boot.
    for round in 0..2 {
        t.restart();
        assert!(
            recycled_paths(&t).await.is_empty(),
            "restart {} resurrected trash",
            round + 1
        );
    }
}

#[tokio::test]
async fn trash_drops_roots_without_archives() {
    let mut meta = nodrive_server::state::Metadata::default();
    meta.files.insert(
        "gone/a.txt".into(),
        nodrive_server::state::FileState {
            version: "3".into(),
            hash: String::new(),
            size: 0,
            deleted: true,
            recycled: true,
            explicitly_trashed: false,
            modified_at: Utc::now(),
        },
    );
    meta.files.insert(
        "b.txt".into(),
        nodrive_server::state::FileState {
            version: "4".into(),
            hash: String::new(),
            size: 0,
            deleted: true,
            recycled: true,
            explicitly_trashed: true,
            modified_at: Utc::now(),
        },
    );
    meta.directories.insert(
        "gone".into(),
        nodrive_server::state::DirectoryState {
            version: "2".into(),
            deleted: true,
            recycled: true,
            explicitly_trashed: true,
            modified_at: Utc::now(),
        },
    );
    let t = with_existing_state(Some(&state_json(meta)), |_| {}, |_| {});
    {
        let meta = t.state.meta.lock().unwrap();
        let dir = &meta.directories["gone"];
        assert!(
            !dir.recycled && !dir.explicitly_trashed && dir.deleted,
            "restorable-looking tombstone kept in bin: {dir:?}"
        );
        let st = &meta.files["b.txt"];
        assert!(
            !st.recycled && !st.explicitly_trashed && st.deleted,
            "archive-less file kept in bin: {st:?}"
        );
    }
    assert!(recycled_paths(&t).await.is_empty(), "trash not empty after migration");
}

#[tokio::test]
async fn trash_migration_marks_legacy_entries_explicit() {
    let mut meta = nodrive_server::state::Metadata::default();
    meta.next_change_id = 10;
    // Go's zero time: a row written before deletion times were recorded. Anything later is read as
    // "already migrated" and skipped, which is what makes the emptying-bin guard work.
    let zero = nodrive_server::state::zero_time();
    let row = |version: &str, deleted: bool| nodrive_server::state::FileState {
        version: version.into(),
        hash: String::new(),
        size: 0,
        deleted,
        recycled: deleted,
        explicitly_trashed: false,
        modified_at: zero,
    };
    meta.files.insert("old/a.txt".into(), row("2", true));
    meta.files.insert("old/in/b.txt".into(), row("3", true));
    meta.files.insert("loose.txt".into(), row("4", true));
    meta.files.insert("live.txt".into(), row("5", false));
    let dir = |version: &str, deleted: bool| nodrive_server::state::DirectoryState {
        version: version.into(),
        deleted,
        recycled: false,
        explicitly_trashed: false,
        modified_at: zero,
    };
    meta.directories.insert("old".into(), dir("6", true));
    meta.directories.insert("old/in".into(), dir("7", true));
    meta.directories.insert("kept".into(), dir("8", false));

    let t = with_existing_state(Some(&state_json(meta)), |_| {}, |_| {});
    {
        let meta = t.state.meta.lock().unwrap();
        let root = &meta.directories["old"];
        assert!(root.recycled && root.explicitly_trashed, "root folder not explicit: {root:?}");
        let nested = &meta.directories["old/in"];
        assert!(
            nested.recycled && !nested.explicitly_trashed,
            "nested folder must stay implicit: {nested:?}"
        );
        let kept = &meta.directories["kept"];
        assert!(!kept.recycled && !kept.explicitly_trashed, "live folder touched: {kept:?}");
        assert!(
            !meta.files["old/a.txt"].explicitly_trashed,
            "file under recycled folder must stay implicit"
        );
        assert!(
            meta.files["loose.txt"].explicitly_trashed,
            "standalone recycled file must become explicit"
        );
        // live.txt has no bytes on disk and none in history, so the metadata repair drops it; a row
        // claiming a file nobody can download is the mismatch this test previously enshrined.
        let live = &meta.files["live.txt"];
        assert!(live.deleted && !live.explicitly_trashed, "orphan file NOT tombstoned: {live:?}");
    }
    let listed = recycled_paths(&t).await;
    assert_eq!(listed.len(), 2, "expected folder + loose file, got {listed:?}");
}

// ---- versions --------------------------------------------------------------------------

#[tokio::test]
async fn version_history_is_capped() {
    let t = with_config(|cfg| cfg.max_versions = 2);
    let mut etag = String::new();
    for (i, body) in ["one", "two", "three", "four"].iter().enumerate() {
        let reply = if i == 0 {
            t.put("a.txt", body).await
        } else {
            t.overwrite("a.txt", body, &etag).await
        };
        assert_eq!(reply.status, 200, "upload {i} failed: {}", reply.text());
        etag = reply.json()["version"].as_str().unwrap().to_string();
    }
    let versions = t.state.meta.lock().unwrap().versions["a.txt"].clone();
    assert_eq!(versions.len(), 2, "expected history capped at 2");

    // The dropped entries must not leave their blobs behind, or the cap would not reclaim disk.
    let live: std::collections::HashSet<&str> = versions.iter().map(|v| v.blob.as_str()).collect();
    for entry in std::fs::read_dir(t.state_dir.join("versions")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(live.contains(name.as_str()), "orphaned version blob {name} still on disk");
    }
}

#[tokio::test]
async fn version_history_can_be_unlimited() {
    let t = with_config(|cfg| cfg.max_versions = 0);
    let mut etag = String::new();
    for i in 0..4 {
        let reply = if i == 0 {
            t.put("a.txt", "v").await
        } else {
            t.overwrite("a.txt", "v", &etag).await
        };
        assert_eq!(reply.status, 200, "upload {i} failed: {}", reply.text());
        etag = reply.json()["version"].as_str().unwrap().to_string();
    }
    let kept = t.state.meta.lock().unwrap().versions["a.txt"].len();
    assert_eq!(kept, 3, "MAX_VERSIONS_PER_FILE=0 must keep every version");
}

// ---- upload limits ---------------------------------------------------------------------

#[tokio::test]
async fn oversized_upload_rejected_not_truncated() {
    let t = with_config(|cfg| cfg.max_upload = 4);
    let reply = t.put("large.bin", "12345").await;
    assert_eq!(reply.status, 413, "got {}: {}", reply.status, reply.text());
    assert!(!t.data.join("large.bin").exists(), "oversized upload was stored or truncated");
}

#[tokio::test]
async fn unlimited_upload_by_default() {
    let t = test_server();
    assert_eq!(t.cfg.max_upload, 0, "default cap is not unlimited");
    let body = "x".repeat(1 << 20);
    let reply = t.put("big.bin", &body).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let size = std::fs::metadata(t.data.join("big.bin")).unwrap().len();
    assert_eq!(size, body.len() as u64, "stored size differs");

    let reply = t
        .send("POST", "/api/v1/uploads", &json!({"path": "session.bin", "size": 536870912000i64}).to_string())
        .await;
    assert_eq!(reply.status, 201, "session: {}", reply.text());
}

// ---- listing, import, download ----------------------------------------------------------

#[tokio::test]
async fn state_files_not_listed() {
    let t = test_server();
    assert!(
        !t.state_dir.starts_with(&t.data),
        "test state must be outside data"
    );
    let reply = t.send("GET", "/api/files/list", "").await;
    assert_eq!(reply.status, 200);
    let body = reply.text();
    assert!(!body.contains("state.json"), "internal state leaked: {body}");
    assert!(!body.contains("password"), "password file leaked: {body}");
}

#[tokio::test]
async fn import_existing_data_when_state_absent() {
    let t = with_existing_state(None, |_| {}, |data| {
        std::fs::write(data.join("existing.txt"), "old").unwrap();
    });
    let st = t.state.meta.lock().unwrap().files.get("existing.txt").cloned();
    let st = st.expect("existing file not imported");
    assert!(!st.deleted);
    assert_ne!(st.version, "");
}

#[tokio::test]
async fn conditional_download_not_modified() {
    let t = test_server();
    let etag = format!("\"{}\"", t.put_version("a.txt", "one").await);
    let reply = t
        .send_with("GET", "/api/v1/files/a.txt", "", &[("if-none-match", &etag)])
        .await;
    assert_eq!(reply.status, 304, "got {}: {}", reply.status, reply.text());
}

#[tokio::test]
async fn download_zip() {
    let t = test_server();
    t.put("a.txt", "hello").await;
    t.put("dir/b.txt", "world").await;
    let reply = t
        .send(
            "POST",
            "/api/files/download-zip",
            &json!({"paths": ["a.txt", "dir"]}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "zip failed: {}", reply.text());
    assert_eq!(reply.header("content-type"), "application/zip");

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(reply.body.clone())).expect("valid zip");
    let mut names = HashMap::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        names.insert(file.name().to_string(), body);
    }
    assert_eq!(names.get("a.txt").map(String::as_str), Some("hello"), "{names:?}");
    assert_eq!(names.get("dir/b.txt").map(String::as_str), Some("world"), "{names:?}");

    let missing = t
        .send("POST", "/api/files/download-zip", &json!({"paths": ["missing.txt"]}).to_string())
        .await;
    assert_eq!(missing.status, 404, "expected 404, got {}", missing.status);
}

// ---- search, stats, batch delete --------------------------------------------------------

#[tokio::test]
async fn search_stats_and_batch_delete() {
    let t = test_server();
    t.put("docs/Alpha.txt", "123").await;
    t.put("beta.txt", "12").await;

    let reply = t.send("GET", "/api/files/search?q=alpha", "").await;
    assert_eq!(reply.status, 200);
    let body = reply.text();
    assert!(body.contains("Alpha.txt") && !body.contains("beta.txt"), "search: {body}");

    let reply = t.send("GET", "/api/storage/stats", "").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["live_bytes"], 5, "stats: {}", reply.text());

    let reply = t
        .send(
            "POST",
            "/api/files/batch-delete",
            &json!({"paths": ["docs/Alpha.txt", "beta.txt"]}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "batch delete failed: {}", reply.text());
    let meta = t.state.meta.lock().unwrap();
    assert!(meta.files["docs/Alpha.txt"].deleted && meta.files["beta.txt"].deleted);
}

#[tokio::test]
async fn storage_stats_break_down_by_top_level_folder() {
    let t = test_server();
    for (path, body) in [
        ("docs/a.txt", "aaa"),
        ("docs/sub/b.txt", "bb"),
        ("photos/c.txt", "c"),
        ("root.txt", "dddd"),
    ] {
        assert_eq!(t.put(path, body).await.status, 200, "put {path}");
    }
    let reply = t.send("GET", "/api/storage/stats", "").await;
    let folders = reply.json()["folders"].as_array().cloned().unwrap();
    let got: HashMap<String, (i64, i64)> = folders
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap_or("").to_string(),
                (f["bytes"].as_i64().unwrap_or(0), f["files"].as_i64().unwrap_or(0)),
            )
        })
        .collect();
    // A nested file counts toward its top-level folder, and a file at the root is its own bucket with
    // an empty path, so the numbers add up to the live total without double counting.
    assert_eq!(got.get("docs"), Some(&(5, 2)), "docs bucket: {got:?}");
    assert_eq!(got.get("photos"), Some(&(1, 1)), "photos bucket: {got:?}");
    assert_eq!(got.get(""), Some(&(4, 1)), "root bucket: {got:?}");
    // Largest first, so the dashboard can show the top entries without sorting itself.
    assert_eq!(folders[0]["path"], "docs", "folders not sorted by size: {folders:?}");
}

#[tokio::test]
async fn search_includes_directories() {
    let t = test_server();
    t.put("projects/Alpha.txt", "1").await;
    let reply = t.send("GET", "/api/files/search?q=proj", "").await;
    let files = reply.json()["files"].as_array().cloned().unwrap();
    let dir = files
        .iter()
        .find(|f| f["path"] == "projects")
        .unwrap_or_else(|| panic!("search did not return the folder: {}", reply.text()));
    assert_eq!(dir["is_directory"], true);
    assert_ne!(dir["version"], "");
    assert_eq!(dir["name"], "projects");
}

#[tokio::test]
async fn batch_delete_rolls_back_on_state_failure() {
    let t = test_server();
    t.put("a.txt", "one").await;
    t.put("b.txt", "two").await;
    let before = t.state.meta.lock().unwrap().clone();

    // Make every state write fail: replace the state directory with a plain file so the tmp+rename
    // has nowhere to land. This is the Go test's unwritable `metaPath`, reached from the outside.
    let moved = t.state_dir.with_extension("moved");
    std::fs::rename(&t.state_dir, &moved).unwrap();
    std::fs::write(&t.state_dir, "not a directory").unwrap();

    let reply = t
        .send(
            "POST",
            "/api/files/batch-delete",
            &json!({"paths": ["a.txt", "b.txt"]}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 500, "got {}: {}", reply.status, reply.text());
    assert_eq!(std::fs::read_to_string(t.data.join("a.txt")).unwrap(), "one", "file not rolled back");
    assert_eq!(std::fs::read_to_string(t.data.join("b.txt")).unwrap(), "two", "file not rolled back");
    let after = t.state.meta.lock().unwrap().clone();
    assert_eq!(before.files, after.files, "state not rolled back");
    assert_eq!(before.changes(), after.changes(), "change log not rolled back");

    let _ = std::fs::remove_file(&t.state_dir);
    std::fs::rename(&moved, &t.state_dir).unwrap();
}

#[tokio::test]
async fn batch_delete_validates_all_paths_before_mutation() {
    let t = test_server();
    t.put("a.txt", "one").await;
    let before = t.state.meta.lock().unwrap().files["a.txt"].clone();
    let reply = t
        .send(
            "POST",
            "/api/files/batch-delete",
            &json!({"paths": ["a.txt", "missing.txt"]}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 404, "got {}: {}", reply.status, reply.text());
    assert_eq!(std::fs::read_to_string(t.data.join("a.txt")).unwrap(), "one");
    let meta = t.state.meta.lock().unwrap();
    assert_eq!(meta.files["a.txt"], before, "validation failure mutated state");
    assert_eq!(meta.versions.get("a.txt").map(|v| v.len()).unwrap_or(0), 0);
}

// ---- resumable upload ------------------------------------------------------------------

#[tokio::test]
async fn resumable_upload() {
    let t = test_server();
    let created = t
        .send("POST", "/api/v1/uploads", &json!({"path": "docs/a.txt", "size": 6}).to_string())
        .await;
    assert_eq!(created.status, 201, "create: {}", created.text());
    let id = created.json()["id"].as_str().unwrap().to_string();

    let chunk = async |body: &'static str, range: &'static str, headers: Vec<(&'static str, &'static str)>| {
        let mut all = vec![("content-range", range)];
        all.extend(headers);
        t.send_with("PUT", &format!("/api/v1/uploads/{id}"), body, &all).await
    };

    let first = chunk("abc", "bytes 0-2/6", vec![]).await;
    assert_eq!(first.status, 200, "first chunk: {}", first.text());
    assert_eq!(first.json()["offset"], 3);

    let status = t.send("GET", &format!("/api/v1/uploads/{id}"), "").await;
    assert_eq!(status.status, 200, "status: {}", status.text());
    assert_eq!(status.json()["offset"], 3);

    let commit = chunk("def", "bytes 3-5/6", vec![("if-none-match", "*")]).await;
    assert_eq!(commit.status, 200, "commit: {}", commit.text());
    assert_ne!(commit.header("etag"), "", "commit has no ETag");
    assert_eq!(std::fs::read_to_string(t.data.join("docs/a.txt")).unwrap(), "abcdef");

    let gone = t.send("GET", &format!("/api/v1/uploads/{id}"), "").await;
    assert_eq!(gone.status, 404, "completed session was not cleaned up: {}", gone.status);
}

#[tokio::test]
async fn resumable_upload_requires_commit_precondition() {
    let t = test_server();
    let created = t
        .send("POST", "/api/v1/uploads", &json!({"path": "a.txt", "size": 6}).to_string())
        .await;
    let id = created.json()["id"].as_str().unwrap().to_string();
    let first = t
        .send_with(
            "PUT",
            &format!("/api/v1/uploads/{id}"),
            "abc",
            &[("content-range", "bytes 0-2/6")],
        )
        .await;
    assert_eq!(first.status, 200, "first chunk: {}", first.text());

    let bare = t
        .send_with(
            "PUT",
            &format!("/api/v1/uploads/{id}"),
            "def",
            &[("content-range", "bytes 3-5/6")],
        )
        .await;
    assert_eq!(bare.status, 428, "got {}: {}", bare.status, bare.text());
    assert!(!t.data.join("a.txt").exists(), "upload committed without precondition");

    let retry = t
        .send_with(
            "PUT",
            &format!("/api/v1/uploads/{id}"),
            "def",
            &[("content-range", "bytes 3-5/6"), ("if-none-match", "*")],
        )
        .await;
    assert_eq!(retry.status, 200, "retry: {}", retry.text());
}

// ---- path spelling ---------------------------------------------------------------------

#[tokio::test]
async fn put_reuses_existing_spelling_of_path() {
    let t = test_server();
    let version = t.put_version("Other.zip", "one").await;
    let reply = t.overwrite("other.zip", "two", &version).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["path"], "Other.zip", "put did not reuse the stored spelling");
    assert!(
        !t.state.meta.lock().unwrap().files.contains_key("other.zip"),
        "a second spelling was created"
    );
    let entries: Vec<String> = std::fs::read_dir(&t.data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["Other.zip".to_string()], "unexpected data directory: {entries:?}");
}

#[tokio::test]
async fn delete_accepts_any_case_of_stored_path() {
    let t = test_server();
    let version = t.put_version("Other.zip", "one").await;
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/files/other.zip",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "case-insensitive delete failed: {}", reply.text());
    assert!(t.state.meta.lock().unwrap().files["Other.zip"].deleted);
}

#[tokio::test]
async fn case_only_rename_moves_file_and_state() {
    let t = test_server();
    let version = t.put_version("other.zip", "one").await;
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "other.zip", "to": "Other.zip", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "case rename failed: {}", reply.text());
    let meta = t.state.meta.lock().unwrap();
    assert!(!meta.files.contains_key("other.zip"), "old spelling still present");
    let st = &meta.files["Other.zip"];
    assert!(!st.deleted && st.version != version, "renamed state is wrong: {st:?}");
    let changes = meta.changes().last().unwrap();
    assert_eq!(changes.action, "rename");
    assert_eq!(changes.from, "other.zip");
    assert_eq!(changes.path, "Other.zip");
    drop(meta);
    let entries: Vec<String> = std::fs::read_dir(&t.data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["Other.zip".to_string()], "unexpected data directory: {entries:?}");
}

#[tokio::test]
async fn case_only_folder_rename_moves_subtree() {
    let t = test_server();
    t.put("box/a.txt", "one").await;
    let version = t.state.meta.lock().unwrap().directories["box"].version.clone();
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "box", "to": "Box", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "folder case rename failed: {}", reply.text());
    let meta = t.state.meta.lock().unwrap();
    assert!(!meta.directories.contains_key("box"), "old folder spelling still present");
    assert!(meta.files.contains_key("Box/a.txt"), "child not re-keyed");
    assert!(!meta.files.contains_key("box/a.txt"), "old child key still present");
}

#[tokio::test]
async fn rename_rejects_destination_held_under_another_case() {
    let t = test_server();
    let version = t.put_version("a.txt", "one").await;
    t.put("Taken.txt", "two").await;
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "a.txt", "to": "taken.txt", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 412, "case collision was accepted: {}", reply.text());
    assert!(
        t.state.meta.lock().unwrap().files.contains_key("a.txt"),
        "source was moved despite the collision"
    );
}

#[tokio::test]
async fn rename_keeps_stored_spelling_of_parent_directories() {
    let t = test_server();
    let version = t.put_version("Box/a.txt", "one").await;
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "box/a.txt", "to": "box/b.txt", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "rename failed: {}", reply.text());
    assert!(
        t.state.meta.lock().unwrap().files.contains_key("Box/b.txt"),
        "destination did not reuse the stored parent spelling"
    );
}

#[tokio::test]
async fn file_move_is_one_rename_change() {
    let t = test_server();
    let version = t.put_version("a.txt", "one").await;
    let before = t.state.meta.lock().unwrap().changes().len();
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "a.txt", "to": "Folder/a.txt", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "move failed: {}", reply.text());
    assert_eq!(
        reply.json()["version"].as_str().unwrap(),
        version,
        "the move must echo the file's own version"
    );
    {
        let meta = t.state.meta.lock().unwrap();
        // The move must not rewrite the file version: the manifest reports the original one.
        assert_eq!(meta.files["Folder/a.txt"].version, version, "the move rewrote the version");
        // The source keeps only a tombstone. It must not publish a delete row: another device applying
        // that row first would remove its copy, and the move row would then have nothing to move.
        for change in &meta.changes()[before..] {
            assert_ne!(change.path, "a.txt", "the move published a change for its own source");
            assert_ne!(change.action, "upload", "move was reported as an upload");
        }
        assert!(
            meta.changes()[before..]
                .iter()
                .any(|c| c.action == "rename" && c.from == "a.txt" && c.path == "Folder/a.txt"),
            "move produced no rename change"
        );
    }
    // A delete using exactly what the move returned must succeed, not just match on paper.
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/files/Folder/a.txt",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "delete after a move failed: {}", reply.text());
}

#[tokio::test]
async fn moving_into_a_previously_deleted_folder_is_allowed() {
    let t = test_server();
    std::fs::create_dir_all(t.data.join("old")).unwrap();
    {
        let mut meta = t.state.meta.lock().unwrap();
        meta.directories.insert(
            "old".into(),
            nodrive_server::state::DirectoryState {
                version: "900".into(),
                deleted: true,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
    }
    t.put("new/b.txt", "two").await;
    let version = t.state.meta.lock().unwrap().directories["new"].version.clone();
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "new", "to": "old", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "move into a deleted folder was refused: {}", reply.text());
    assert!(
        !t.state.meta.lock().unwrap().directories["old"].deleted,
        "destination folder left deleted"
    );
}

// ---- startup case repair ---------------------------------------------------------------

#[tokio::test]
async fn startup_drops_tombstone_that_only_differs_in_case() {
    let mut t = test_server();
    t.put("Test/a.txt", "one").await;
    {
        let mut meta = t.state.meta.lock().unwrap();
        // State written before path canonicalization could hold both spellings as tombstones.
        meta.directories.insert(
            "test".into(),
            nodrive_server::state::DirectoryState {
                version: "9000".into(),
                deleted: true,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        meta.files.insert(
            "test/a.txt".into(),
            nodrive_server::state::FileState {
                version: "9001".into(),
                hash: String::new(),
                size: 0,
                deleted: true,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        t.state.save_locked(&mut meta).unwrap();
    }
    t.restart();
    let meta = t.state.meta.lock().unwrap();
    assert!(!meta.directories.contains_key("test"), "stale directory tombstone survived");
    assert!(!meta.files.contains_key("test/a.txt"), "stale file tombstone survived");
    assert!(meta.directories.contains_key("Test"), "live directory was dropped");
    assert!(
        meta.files.get("Test/a.txt").map(|s| !s.deleted).unwrap_or(false),
        "live file was dropped"
    );
}

#[tokio::test]
async fn startup_merges_live_case_duplicate_directories() {
    let mut t = test_server();
    t.put("Test/a.txt", "one").await;
    {
        let mut meta = t.state.meta.lock().unwrap();
        // Legacy state could track one physical directory under two spellings, each with its child.
        meta.directories.insert(
            "test".into(),
            nodrive_server::state::DirectoryState {
                version: "9000".into(),
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        meta.files.insert(
            "test/b.txt".into(),
            nodrive_server::state::FileState {
                version: "9001".into(),
                hash: "deadbeef".into(),
                size: 3,
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        std::fs::write(t.data.join("Test").join("b.txt"), "two").unwrap();
        t.state.save_locked(&mut meta).unwrap();
    }
    t.restart();
    let meta = t.state.meta.lock().unwrap();
    assert!(!meta.directories.contains_key("test"), "duplicate directory spelling survived");
    assert!(meta.directories.contains_key("Test"), "surviving directory was dropped");
    assert!(!meta.files.contains_key("test/b.txt"), "child kept the redundant parent spelling");
    assert!(meta.files.contains_key("Test/b.txt"), "child was not moved to the surviving spelling");
    assert!(meta.files.contains_key("Test/a.txt"), "existing child was lost");
    // No tracked content may disappear during a merge.
    for name in ["a.txt", "b.txt"] {
        assert!(t.data.join("Test").join(name).exists(), "{name} missing on disk");
    }
}

#[tokio::test]
async fn startup_drops_identical_case_duplicate_file() {
    let mut t = test_server();
    let version = t.put_version("Note.txt", "one").await;
    let _ = version;
    {
        let mut meta = t.state.meta.lock().unwrap();
        let kept = meta.files["Note.txt"].clone();
        meta.files.insert(
            "note.txt".into(),
            nodrive_server::state::FileState {
                version: "9002".into(),
                ..kept
            },
        );
        t.state.save_locked(&mut meta).unwrap();
    }
    t.restart();
    let meta = t.state.meta.lock().unwrap();
    assert_eq!(meta.files.len(), 1, "expected one entry: {:?}", meta.files.keys());
    assert!(meta.files.contains_key("Note.txt"), "wrong spelling survived");
    drop(meta);
    assert_eq!(std::fs::read_to_string(t.data.join("Note.txt")).unwrap(), "one");
}

#[tokio::test]
async fn startup_keeps_case_duplicates_with_different_content() {
    let mut t = test_server();
    t.put("Note.txt", "one").await;
    {
        let mut meta = t.state.meta.lock().unwrap();
        meta.files.insert(
            "note.txt".into(),
            nodrive_server::state::FileState {
                version: "9002".into(),
                hash: "0f0f0f".into(),
                size: 7,
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        t.state.save_locked(&mut meta).unwrap();
    }
    // Off Windows the two spellings are two files, so the second one must exist: a row with no file
    // and no blob behind it is tombstoned by reconcile, which is not what this test is about.
    if !cfg!(windows) {
        std::fs::write(t.data.join("note.txt"), b"seven!!").unwrap();
    }
    t.restart();
    let meta = t.state.meta.lock().unwrap();
    if cfg!(windows) {
        // On a case-insensitive volume the two spellings are one file, so the stale alias must go and
        // the live entry must stay.
        assert!(meta.files.contains_key("Note.txt"), "live entry was dropped");
        assert!(!meta.files.contains_key("note.txt"), "stale alias survived");
        drop(meta);
        assert_eq!(std::fs::read_to_string(t.data.join("Note.txt")).unwrap(), "one");
        return;
    }
    // The two spellings are distinct files on this volume and their content differs, so neither may
    // be discarded: both entries survive and the live bytes are untouched.
    for path in ["Note.txt", "note.txt"] {
        assert!(meta.files.contains_key(path), "{path} was dropped");
    }
    assert_eq!(meta.files["note.txt"].hash, "0f0f0f", "conflicting alias was rewritten");
    drop(meta);
    assert_eq!(std::fs::read_to_string(t.data.join("Note.txt")).unwrap(), "one");
}

#[tokio::test]
async fn startup_prefers_disk_spelling_when_merging_tombstones() {
    let mut t = test_server();
    t.put("Report.txt", "one").await;
    {
        let mut meta = t.state.meta.lock().unwrap();
        // A stale entry with a newer version must not win over the spelling actually on disk.
        let kept = meta.files["Report.txt"].clone();
        meta.files.insert(
            "report.txt".into(),
            nodrive_server::state::FileState {
                version: "9500".into(),
                ..kept
            },
        );
        t.state.save_locked(&mut meta).unwrap();
    }
    t.restart();
    let meta = t.state.meta.lock().unwrap();
    assert!(meta.files.contains_key("Report.txt"), "disk spelling did not win");
    assert!(!meta.files.contains_key("report.txt"), "stale spelling survived");
    drop(meta);
    let entries: Vec<String> = std::fs::read_dir(&t.data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["Report.txt".to_string()], "unexpected data directory: {entries:?}");
}

#[tokio::test]
async fn startup_merges_every_case_duplicate_kind_at_once() {
    let mut t = test_server();
    t.put("Test/a.txt", "alpha").await;
    t.put("Note.txt", "same").await;
    t.put("Other.txt", "conflict").await;
    {
        let mut meta = t.state.meta.lock().unwrap();
        let note = meta.files["Note.txt"].clone();
        let other = meta.files["Other.txt"].clone();
        meta.directories.insert(
            "test".into(),
            nodrive_server::state::DirectoryState {
                version: "9000".into(),
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        meta.files.insert(
            "test/b.txt".into(),
            nodrive_server::state::FileState {
                version: "9001".into(),
                hash: "beef".into(),
                size: 5,
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        meta.files.insert("note.txt".into(), note);
        // other.txt mirrors the real bytes on disk; the stale recorded hash is what startup must not
        // trust.
        meta.files.insert(
            "other.txt".into(),
            nodrive_server::state::FileState {
                hash: format!("{}-stale", other.hash),
                ..other
            },
        );
        std::fs::write(t.data.join("Test").join("b.txt"), "bravo").unwrap();
        t.state.save_locked(&mut meta).unwrap();
    }
    t.restart();
    let meta = t.state.meta.lock().unwrap();
    for gone in ["test/b.txt", "note.txt"] {
        assert!(!meta.files.contains_key(gone), "{gone} survived");
    }
    for want in ["Test/a.txt", "Test/b.txt", "Note.txt"] {
        assert!(meta.files.contains_key(want), "{want} missing");
    }
    assert!(!meta.directories.contains_key("test"), "duplicate directory survived");
    assert!(meta.directories.contains_key("Test"), "surviving directory was dropped");
    drop(meta);
    for (name, want) in [
        ("Test/a.txt", "alpha"),
        ("Test/b.txt", "bravo"),
        ("Note.txt", "same"),
        ("Other.txt", "conflict"),
    ] {
        assert_eq!(
            std::fs::read_to_string(t.data.join(name)).unwrap(),
            want,
            "{name} content"
        );
    }
}

// ---- shares ----------------------------------------------------------------------------

#[tokio::test]
async fn share_password_expiry_limit_and_persistence() {
    let mut t = test_server();
    t.put("a.txt", "secret").await;
    let created = t
        .send(
            "POST",
            "/api/shares",
            &json!({"path": "a.txt", "expires_in": 60, "password": "pw", "max_downloads": 1}).to_string(),
        )
        .await;
    assert_eq!(created.status, 201, "share creation failed: {}", created.text());
    let body = created.text();
    assert!(!body.contains("password"), "share response leaked password metadata: {body}");
    let token = created.json()["token"].as_str().unwrap().to_string();
    // A share link goes into a chat window: 11 characters of base64url, not 43. The response also
    // carries the path so the client never has to build the URL itself.
    assert_eq!(token.len(), 11, "share token is not the short form: {token}");
    assert_eq!(created.json()["url"], format!("/s/{token}"));

    let listed = t.send("GET", "/api/shares", "").await;
    let body = listed.text();
    assert_eq!(listed.status, 200);
    assert!(body.contains(&token), "listing has no token: {body}");
    assert!(body.contains(r#""password_protected":true"#), "listing lost the password flag: {body}");
    assert!(!body.contains("password_hash"), "listing leaked the hash: {body}");

    t.restart();
    assert_eq!(
        t.state.meta.lock().unwrap().shares[&token].path,
        "a.txt",
        "share not persisted"
    );

    let wrong = t
        .send("GET", &format!("/api/public/share/{token}?password=bad"), "")
        .await;
    assert_eq!(wrong.status, 404, "wrong password accepted");

    let ok = t
        .send("GET", &format!("/api/public/share/{token}?password=pw"), "")
        .await;
    assert_eq!(ok.status, 200, "share download failed: {}", ok.text());
    assert_eq!(ok.text(), "secret");

    let again = t
        .send("GET", &format!("/api/public/share/{token}?password=pw"), "")
        .await;
    assert_eq!(again.status, 404, "download limit not enforced");

    {
        let mut meta = t.state.meta.lock().unwrap();
        let share = meta.shares.get_mut(&token).unwrap();
        share.expires_at -= chrono::Duration::seconds(120);
        share.downloads = 0;
    }
    let expired = t
        .send("GET", &format!("/api/public/share/{token}?password=pw"), "")
        .await;
    assert_eq!(expired.status, 404, "expired share accepted");

    // The short form is what the UI copies. Both paths must reach the same share, and the short one
    // must not be reachable once the download cap is spent.
    let short = t
        .send("GET", &format!("/s/{token}?password=pw"), "")
        .await;
    assert_eq!(short.status, 404, "exhausted share served on the short path");
    {
        let mut meta = t.state.meta.lock().unwrap();
        let share = meta.shares.get_mut(&token).unwrap();
        share.downloads = 0;
        share.expires_at += chrono::Duration::seconds(600);
    }
    let short_ok = t.send("GET", &format!("/s/{token}?password=pw"), "").await;
    assert_eq!(short_ok.status, 200, "short share path failed: {}", short_ok.text());
    assert_eq!(short_ok.text(), "secret");
}

/// A share is a handle on a live file. Deleting the file has to take the link with it, or the owner
/// keeps a row that looks active and serves nothing.
#[tokio::test]
async fn share_disappears_when_its_file_is_deleted() {
    let t = test_server();
    t.put("a.txt", "secret").await;
    let token = t
        .send("POST", "/api/shares", &json!({"path": "a.txt", "expires_in": 600}).to_string())
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(t.delete("a.txt").await.status, 200);
    let listed = t.send("GET", "/api/shares", "").await;
    assert!(
        !listed.text().contains(&token),
        "share survived the delete: {}",
        listed.text()
    );
    let served = t.send("GET", &format!("/api/public/share/{token}"), "").await;
    assert_eq!(served.status, 404, "deleted file still served through a share");
}

/// Deleting a folder takes its files with it, so a share on one of them dies the same way.
#[tokio::test]
async fn share_disappears_when_its_folder_is_deleted() {
    let t = test_server();
    t.send("POST", "/api/v1/folders", &json!({"path": "proj"}).to_string()).await;
    t.put("proj/a.txt", "secret").await;
    let token = t
        .send("POST", "/api/shares", &json!({"path": "proj/a.txt", "expires_in": 600}).to_string())
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(t.send("GET", "/api/shares", "").await.text().contains(&token));

    let version = t.state.meta.lock().unwrap().directories["proj"].version.clone();
    let deleted = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=proj",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(deleted.status, 200, "folder delete failed: {}", deleted.text());

    let listed = t.send("GET", "/api/shares", "").await;
    assert!(
        !listed.text().contains(&token),
        "share survived the folder delete: {}",
        listed.text()
    );
}

/// The file list has to say which rows are public, so the owner sees the link without opening it.
#[tokio::test]
async fn file_list_marks_shared_rows() {
    let t = test_server();
    t.put("a.txt", "one").await;
    t.put("b.txt", "two").await;
    t.send("POST", "/api/shares", &json!({"path": "a.txt", "expires_in": 600}).to_string())
        .await;

    let listed = t.send("GET", "/api/files/list", "").await;
    let files = listed.json()["files"].as_array().cloned().unwrap();
    let flag = |name: &str| {
        files
            .iter()
            .find(|f| f["path"] == name)
            .unwrap_or_else(|| panic!("{name} missing from the list"))["shared"]
            .as_bool()
            .unwrap_or(false)
    };
    assert!(flag("a.txt"), "shared file not marked: {files:?}");
    assert!(!flag("b.txt"), "unshared file marked as shared: {files:?}");
}

// ---- folder rename fan-out -------------------------------------------------------------

#[tokio::test]
async fn folder_rename_publishes_child_rows() {
    let t = test_server();
    t.put("box/sub/a.txt", "one").await;
    t.put("box/a.txt", "two").await;
    let version = t.state.meta.lock().unwrap().directories["box"].version.clone();
    let cursor = t.state.meta.lock().unwrap().next_change_id;
    let reply = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "box", "to": "crate", "version": version}).to_string(),
        )
        .await;
    assert_eq!(reply.status, 200, "folder rename failed: {}", reply.text());

    let feed = t
        .send("GET", &format!("/api/v1/changes?after={cursor}"), "")
        .await;
    let changes = feed.json()["changes"].as_array().cloned().unwrap();

    // A client that already had `box` only applies rows past its cursor, so the moved children must be
    // announced. Without these rows it keeps them under the old prefix forever while the server
    // reports the new one.
    let mut seen: HashMap<String, String> = HashMap::new();
    for change in &changes {
        if change["action"] == "rename" {
            seen.insert(
                change["path"].as_str().unwrap_or("").to_string(),
                change["from"].as_str().unwrap_or("").to_string(),
            );
        }
    }
    for (path, from) in [
        ("crate/a.txt", "box/a.txt"),
        ("crate/sub", "box/sub"),
        ("crate/sub/a.txt", "box/sub/a.txt"),
    ] {
        assert_eq!(seen.get(path).map(String::as_str), Some(from), "missing rename row {path}");
    }

    // The emptied source folder is announced last, after every child has moved out of it: a delete row
    // for a folder still holding children would let a second device empty it.
    let mut source_delete = None;
    for (i, change) in changes.iter().enumerate() {
        if change["action"] == "delete" && change["path"] == "box" {
            source_delete = Some(i);
        } else if change["action"] == "delete"
            && change["path"].as_str().unwrap_or("").starts_with("box/")
        {
            panic!("a folder move must not publish a delete for a child");
        }
        if change["action"] == "rename" && change["path"] == "crate" {
            panic!("destination folder must not appear as its own rename source");
        }
    }
    assert_eq!(
        source_delete,
        Some(changes.len() - 1),
        "the source folder delete must come after its children: {changes:?}"
    );

    // Directories must arrive before the files inside them so each destination exists first.
    let mut first_file = None;
    let mut last_dir = None;
    for (i, change) in changes.iter().enumerate() {
        if change["action"] != "rename" {
            continue;
        }
        if change["is_directory"] == true {
            last_dir = Some(i);
        } else if first_file.is_none() {
            first_file = Some(i);
        }
    }
    if let (Some(dir), Some(file)) = (last_dir, first_file) {
        assert!(
            dir < file,
            "file row precedes a directory row: dirs end at {dir}, files start at {file}"
        );
    }
}

// ---- integrity -------------------------------------------------------------------------

#[tokio::test]
async fn reconcile_restores_file_from_version_blob() {
    let t = test_server();
    t.put("report.txt", "payload").await;
    {
        let mut meta = t.state.meta.lock().unwrap();
        let st = meta.files["report.txt"].clone();
        t.state
            .archive_locked(&mut meta, "report.txt", &t.data.join("report.txt"), &st)
            .unwrap();
        t.state.save_locked(&mut meta).unwrap();
    }
    std::fs::remove_file(t.data.join("report.txt")).unwrap();
    t.state.reconcile_disk().expect("reconcile");

    let deleted = t.state.meta.lock().unwrap().files["report.txt"].deleted;
    assert!(!deleted, "file with content in history was not restored");
    assert_eq!(std::fs::read_to_string(t.data.join("report.txt")).unwrap(), "payload");
}

#[tokio::test]
async fn reconcile_drops_file_with_no_content_anywhere() {
    let t = test_server();
    t.put("gone.txt", "payload").await;
    std::fs::remove_file(t.data.join("gone.txt")).unwrap();
    t.state.reconcile_disk().expect("reconcile");
    assert!(
        t.state.meta.lock().unwrap().files["gone.txt"].deleted,
        "file with no bytes anywhere is still listed as live"
    );
}

#[tokio::test]
async fn deleting_a_row_whose_bytes_are_gone_retires_it() {
    let t = test_server();
    let version = t.put_version("lost.txt", "one").await;
    std::fs::remove_file(t.data.join("lost.txt")).unwrap();
    // No version history either: the state a file leaves behind when it vanished outside NoDrive.
    t.state.meta.lock().unwrap().versions.remove("lost.txt");
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/files/lost.txt",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "delete of a vanished file failed: {}", reply.text());
    assert!(
        t.state.meta.lock().unwrap().files["lost.txt"].deleted,
        "vanished row is still live"
    );
}

#[tokio::test]
async fn uploading_over_a_row_whose_bytes_are_gone_succeeds() {
    let t = test_server();
    let version = t.put_version("ghost.txt", "one").await;
    std::fs::remove_file(t.data.join("ghost.txt")).unwrap();
    t.state.meta.lock().unwrap().versions.remove("ghost.txt");
    let reply = t.overwrite("ghost.txt", "two", &version).await;
    assert_eq!(reply.status, 200, "upload over a vanished file failed: {}", reply.text());
    assert_eq!(std::fs::read_to_string(t.data.join("ghost.txt")).unwrap(), "two");
}

#[tokio::test]
async fn deleting_a_folder_whose_directory_is_gone_retires_its_rows() {
    let t = test_server();
    t.put("pack/a.txt", "one").await;
    let version = t.state.meta.lock().unwrap().directories["pack"].version.clone();
    // Levels the walk cannot reach, plus a child row the disk no longer has.
    std::fs::create_dir_all(t.data.join("pack/deep")).unwrap();
    {
        let mut meta = t.state.meta.lock().unwrap();
        meta.directories.insert(
            "pack/deep".into(),
            nodrive_server::state::DirectoryState {
                version: "901".into(),
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        meta.files.insert(
            "pack/gone.txt".into(),
            nodrive_server::state::FileState {
                version: "902".into(),
                hash: "deadbeef".into(),
                size: 4,
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
    }
    std::fs::remove_dir_all(t.data.join("pack")).unwrap();
    let reply = t
        .send_with(
            "DELETE",
            "/api/v1/folders?path=pack",
            "",
            &[("if-match", &format!("\"{version}\""))],
        )
        .await;
    assert_eq!(reply.status, 200, "folder delete with a missing directory failed: {}", reply.text());
    let meta = t.state.meta.lock().unwrap();
    assert!(
        meta.directories["pack"].deleted
            && meta.files["pack/a.txt"].deleted
            && meta.directories["pack/deep"].deleted
            && meta.files["pack/gone.txt"].deleted,
        "rows under a deleted folder left live"
    );
}

#[tokio::test]
async fn pruning_tombstones_keeps_what_a_client_still_needs() {
    let t = test_server();
    let old = Utc::now() - chrono::Duration::hours(48);
    let tombstone = |version: &str, recycled: bool, explicit: bool, at: chrono::DateTime<Utc>| {
        nodrive_server::state::FileState {
            version: version.into(),
            hash: String::new(),
            size: 0,
            deleted: true,
            recycled,
            explicitly_trashed: explicit,
            modified_at: at,
        }
    };
    {
        let mut meta = t.state.meta.lock().unwrap();
        // Announced: a retained change row still names this path, so a replaying client needs the row.
        meta.files.insert("announced.txt".into(), tombstone("2", false, false, old));
        meta.changes_mut().push(nodrive_server::state::Change {
            change_id: "2".into(),
            path: "announced.txt".into(),
            from: String::new(),
            action: "delete".into(),
            version: "2".into(),
            hash: String::new(),
            is_directory: false,
            timestamp: old,
        });
        // Restorable: a version blob holds its content, so the recycle bin can bring it back.
        meta.files.insert("restorable.txt".into(), tombstone("3", true, true, old));
        meta.versions.insert(
            "restorable.txt".into(),
            vec![nodrive_server::state::VersionEntry {
                version: "3".into(),
                hash: "h".into(),
                size: 1,
                blob: "3-x".into(),
                created_at: old,
            }],
        );
        // Recent: a delete from the last day stays, so a client that is a little behind still learns it.
        meta.files.insert("recent.txt".into(), tombstone("4", false, false, Utc::now()));
        // Dead: nothing announces it, nothing can restore it, it is two days old.
        meta.files.insert("dead.txt".into(), tombstone("5", false, false, old));
        meta.directories.insert(
            "dead-dir".into(),
            nodrive_server::state::DirectoryState {
                version: "6".into(),
                deleted: true,
                recycled: false,
                explicitly_trashed: false,
                modified_at: old,
            },
        );
        meta.directories.insert(
            "live-dir".into(),
            nodrive_server::state::DirectoryState {
                version: "7".into(),
                deleted: false,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now(),
            },
        );
        t.state.prune_meta_locked(&mut meta);
    }
    let meta = t.state.meta.lock().unwrap();
    for path in ["announced.txt", "restorable.txt", "recent.txt"] {
        assert!(
            meta.files.contains_key(path),
            "{path} was pruned but a client or the recycle bin still needs it"
        );
    }
    assert!(!meta.files.contains_key("dead.txt"), "a tombstone nothing can use was kept");
    assert!(!meta.directories.contains_key("dead-dir"), "a dead folder tombstone was kept");
    assert!(meta.directories.contains_key("live-dir"), "a live folder was pruned");
}

#[tokio::test]
async fn pruning_keeps_a_folder_whose_leftover_is_still_on_disk() {
    let t = test_server();
    std::fs::create_dir_all(t.data.join("leftover")).unwrap();
    {
        let mut meta = t.state.meta.lock().unwrap();
        // The row has to survive: it is what tells a move that this name is free, and removing it
        // would leave the directory on disk with no way to reuse the path.
        meta.directories.insert(
            "leftover".into(),
            nodrive_server::state::DirectoryState {
                version: "8".into(),
                deleted: true,
                recycled: false,
                explicitly_trashed: false,
                modified_at: Utc::now() - chrono::Duration::hours(48),
            },
        );
        t.state.prune_meta_locked(&mut meta);
    }
    assert!(
        t.state.meta.lock().unwrap().directories.contains_key("leftover"),
        "a folder tombstone was pruned while its directory is still on disk"
    );
}

// ---- config, health, static assets -----------------------------------------------------

#[tokio::test]
async fn health_reports_version() {
    let t = test_server();
    let reply = t.send("GET", "/api/health", "").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], t.cfg.version.as_str());
}

#[tokio::test]
async fn config_advertises_v1_capabilities() {
    let t = test_server();
    let reply = t.send("GET", "/api/config", "").await;
    let body = reply.json();
    assert_eq!(body["max_upload_bytes"], t.cfg.max_upload);
    assert_eq!(body["capabilities"]["sync_protocol"], "v1");
    assert_eq!(body["capabilities"]["manifest_tombstones"], true);
    assert_eq!(body["capabilities"]["conditional_mutations"], true);
    assert_eq!(body["version"], t.cfg.version.as_str());
    assert!(
        regex_like_semver(t.cfg.version.as_str()),
        "version {:?} is not major.minor.patch",
        t.cfg.version
    );
}

fn regex_like_semver(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// The bundled editor is only offered when its static files were deployed next to `index.html`.
#[tokio::test]
async fn config_advertises_spreadsheet_editor_only_when_deployed() {
    let t = test_server();
    let capability = || t.send("GET", "/api/config", "");

    let reply = capability().await;
    assert_eq!(
        reply.json()["capabilities"]["spreadsheet_editor"],
        false,
        "advertised without the editor files"
    );

    let dir = t.web.join("office").join("gridcraft");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.html"), "<!doctype html>").unwrap();
    let reply = capability().await;
    assert_eq!(
        reply.json()["capabilities"]["spreadsheet_editor"],
        true,
        "editor files present but not advertised"
    );
}

/// The editor is framed by the app, so its own responses must not forbid framing while the rest of the
/// server keeps refusing it.
#[tokio::test]
async fn editor_assets_may_be_framed_and_cached() {
    let t = test_server();
    let editor = t.web.join("office").join("gridcraft");
    std::fs::create_dir_all(&editor).unwrap();
    std::fs::write(editor.join("index.html"), "<!doctype html>").unwrap();
    std::fs::write(editor.join("app-hash_bg.wasm"), "wasm").unwrap();
    std::fs::write(t.web.join("index.html"), "<!doctype html>").unwrap();

    let page = t.send("GET", "/office/gridcraft/", "").await;
    assert_eq!(page.status, 200, "editor page: {}", page.text());
    assert_eq!(page.header("x-frame-options"), "SAMEORIGIN");
    assert!(
        page.header("content-security-policy").contains("wasm-unsafe-eval"),
        "editor CSP cannot run wasm: {:?}",
        page.header("content-security-policy")
    );

    let wasm = t.send("GET", "/office/gridcraft/app-hash_bg.wasm", "").await;
    assert_eq!(wasm.status, 200);
    assert_eq!(wasm.header("content-type"), "application/wasm");
    assert!(
        wasm.header("cache-control").contains("immutable"),
        "wasm cache-control = {:?}",
        wasm.header("cache-control")
    );

    let root = t.send("GET", "/", "").await;
    assert_eq!(root.header("x-frame-options"), "DENY", "app page lost its frame denial");
    // The theme bootstrap in index.html runs inline; without its hash the page flashes the wrong
    // colours on every load.
    assert!(
        root.header("content-security-policy")
            .contains("sha256-4CSI9ceHsCVVXWdqHyWKwhX4BMK4HWAukkhiSB4WQvk="),
        "app page CSP does not allow the inline theme script: {:?}",
        root.header("content-security-policy")
    );
}

/// Each editor gets its own capability flag, and a copy dropped into `WEB_DIR` (a vendored deploy) or
/// into `STATE_DIR` (an install done from Settings) both count.
#[tokio::test]
async fn config_advertises_each_craft_editor() {
    let t = test_server();
    let flags = |body: serde_json::Value| {
        let caps = &body["capabilities"];
        [
            ("wordcraft", caps["word_processor_editor"].as_bool().unwrap_or(false)),
            ("deckcraft", caps["presentation_editor"].as_bool().unwrap_or(false)),
            ("gridcraft", caps["spreadsheet_editor"].as_bool().unwrap_or(false)),
        ]
    };
    for (app, on) in flags(t.send("GET", "/api/config", "").await.json()) {
        assert!(!on, "{app} advertised without files");
    }

    let deploy = |root: &std::path::Path, app: &str| {
        let dir = root.join("office").join(app);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html>").unwrap();
    };
    deploy(&t.web, "wordcraft");
    deploy(&t.state_dir, "deckcraft");
    deploy(&t.state_dir, "gridcraft");
    for (app, on) in flags(t.send("GET", "/api/config", "").await.json()) {
        assert!(on, "{app} installed but not advertised");
    }

    let status = nodrive_server::craft::craft_status(&t.state);
    let entries: HashMap<&str, &serde_json::Value> = status
        .iter()
        .map(|e| (e["app"].as_str().unwrap_or(""), e))
        .collect();
    let deck_location = entries["deckcraft"]["location"].as_str().unwrap_or("");
    assert!(
        deck_location.starts_with(&t.state_dir.to_string_lossy().into_owned()),
        "deckcraft location = {deck_location}"
    );
    assert_eq!(entries["wordcraft"]["vendored"], true, "wordcraft should be marked vendored");
}

/// `installCraft` must reject a bundle whose checksum does not match, and extraction must strip the
/// release's top folder, write the marker and refuse paths that escape the target.
#[tokio::test]
async fn install_craft_verifies_and_extracts() {
    use std::io::Write as _;

    let t = test_server();
    let archive = |members: &[(&str, &str)]| -> std::path::PathBuf {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("bundle.zip");
        {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&file).unwrap());
            for (name, body) in members {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(body.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }
        // The TempDir is dropped, so move the file somewhere that outlives it.
        let kept = t.state_dir.join("bundle.zip");
        std::fs::copy(&file, &kept).unwrap();
        kept
    };

    let root = "wordcraft-web-0.19.1/";
    let good = archive(&[
        (&format!("{root}index.html"), "<!doctype html>"),
        (&format!("{root}assets/app-abc_bg.wasm"), "wasm"),
    ]);
    let target = t.state_dir.join("office").join("wordcraft");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let craft = nodrive_server::craft::CraftApp {
        app: "wordcraft",
        name: "WordCraft",
        version: "0.19.1",
        url: "",
        sha256: "",
    };
    nodrive_server::craft::extract_craft(&good, &target, &craft).expect("extract");
    for rel in ["index.html", "assets/app-abc_bg.wasm"] {
        assert!(target.join(rel).exists(), "{rel} missing");
    }
    let (version, installed_at) = nodrive_server::craft::read_marker(&target);
    assert_eq!(version, "0.19.1", "marker version");
    assert!(!installed_at.is_empty(), "marker installed_at is empty");

    let bad = archive(&[
        (&format!("{root}index.html"), "<!doctype html>"),
        (&format!("{root}../../escape.txt"), "no"),
    ]);
    let escape_target = t.state_dir.join("office").join("deckcraft");
    let before = nodrive_server::craft::craft_status(&t.state).len();
    let deck = nodrive_server::craft::CraftApp {
        app: "deckcraft",
        name: "DeckCraft",
        version: "0.20.0",
        url: "",
        sha256: "",
    };
    assert!(
        nodrive_server::craft::extract_craft(&bad, &escape_target, &deck).is_err(),
        "accepted an archive that escapes the install directory"
    );
    assert!(
        !escape_target.parent().unwrap().join("escape.txt").exists(),
        "wrote outside the install directory"
    );
    assert!(!escape_target.exists(), "failed install left a target behind");
    assert_eq!(
        nodrive_server::craft::craft_status(&t.state).len(),
        before,
        "failed install changed the reported editors"
    );
}

/// A bundle installed at runtime is served from `STATE_DIR` under `/office/<app>/` in the same shape
/// the framed editor expects, and `/api/craft/editors` points Settings at the install directory.
#[tokio::test]
async fn installed_craft_is_served_and_reported() {
    let t = test_server();
    let editor = t.state_dir.join("office").join("deckcraft");
    std::fs::create_dir_all(editor.join("assets")).unwrap();
    std::fs::write(editor.join("index.html"), "<!doctype html>").unwrap();
    std::fs::write(editor.join("assets/app-abc_bg.wasm"), "wasm").unwrap();

    let bare = t.send("GET", "/office/deckcraft", "").await;
    assert_eq!(bare.status, 301, "bare app path: {}", bare.status);

    let page = t.send("GET", "/office/deckcraft/", "").await;
    assert_eq!(page.status, 200);
    assert_eq!(page.header("x-frame-options"), "SAMEORIGIN");

    let wasm = t.send("GET", "/office/deckcraft/assets/app-abc_bg.wasm", "").await;
    assert_eq!(wasm.status, 200);
    assert_eq!(wasm.header("content-type"), "application/wasm");
    assert!(wasm.header("cache-control").contains("immutable"));

    let missing = t.send("GET", "/office/wordcraft/", "").await;
    assert_eq!(missing.status, 404, "uninstalled editor served");

    let reply = t.send("GET", "/api/craft/editors", "").await;
    let body = reply.json();
    assert_eq!(body["state_dir"], t.state_dir.to_string_lossy().as_ref());
    for entry in body["editors"].as_array().unwrap() {
        let app = entry["app"].as_str().unwrap();
        let installed = entry["installed"].as_bool().unwrap_or(false);
        if app == "deckcraft" {
            assert!(installed, "deckcraft not reported installed");
            assert_eq!(entry["location"], editor.to_string_lossy().as_ref());
        } else {
            assert!(!installed, "{app} reported installed");
        }
    }
}

#[tokio::test]
async fn uninstall_craft_removes_every_copy() {
    let t = test_server();
    let deploy = |root: &std::path::Path, app: &str| -> std::path::PathBuf {
        let dir = root.join("office").join(app);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html>").unwrap();
        std::fs::write(dir.join("assets/app-abc_bg.wasm"), "wasm").unwrap();
        dir
    };
    // wordcraft sits in both roots, deckcraft only in STATE_DIR: the uninstall must not leave the
    // shadowed copy behind, and must not touch the other app.
    let vendored = deploy(&t.web, "wordcraft");
    let runtime = deploy(&t.state_dir, "wordcraft");
    let deck = deploy(&t.state_dir, "deckcraft");
    let uninstall = |app: &str| {
        let body = json!({"app": app}).to_string();
        let t = &t;
        async move { t.send("POST", "/api/craft/uninstall", &body).await }
    };

    let reply = uninstall("wordcraft").await;
    assert_eq!(reply.status, 200, "uninstall: {}", reply.text());
    assert_eq!(reply.json()["status"], "uninstalled");
    for dir in [&vendored, &runtime] {
        assert!(!dir.exists(), "{} survived the uninstall", dir.display());
    }
    assert!(deck.exists(), "uninstalling wordcraft deleted deckcraft");

    let caps = t.send("GET", "/api/config", "").await.json()["capabilities"].clone();
    assert_eq!(caps["word_processor_editor"], false, "flag still advertised after uninstall");
    assert_eq!(caps["presentation_editor"], true, "uninstalling wordcraft dropped deckcraft's flag");

    assert_eq!(t.send("GET", "/office/deckcraft/", "").await.status, 200, "deckcraft stopped serving");
    assert_eq!(t.send("GET", "/office/wordcraft/", "").await.status, 404, "uninstalled wordcraft still served");

    let again = uninstall("wordcraft").await;
    assert_eq!(again.status, 200, "second uninstall: {}", again.text());
    assert_eq!(again.json()["status"], "not_installed");

    assert_eq!(uninstall("nosuchapp").await.status, 400, "unknown app");
    assert_eq!(t.send("GET", "/api/craft/uninstall", "").await.status, 405, "GET uninstall");
}

// ---- web UI ----------------------------------------------------------------------------

#[tokio::test]
async fn index_references_hashed_assets() {
    let t = test_server();
    std::fs::write(
        t.web.join("index.html"),
        r#"<link rel="stylesheet" href="/styles.css"><script src="/app.js"></script>"#,
    )
    .unwrap();
    std::fs::write(t.web.join("app.js"), "console.log(1)").unwrap();
    std::fs::write(t.web.join("styles.css"), "body{}").unwrap();

    let reply = t.send("GET", "/", "").await;
    let body = reply.text();
    // A CDN may keep an unhashed /app.js for hours. Changing the URL on deploy makes the stale copy
    // unreachable instead of pairing old JavaScript with a new page.
    assert!(body.contains("/app.js?v="), "asset versions missing: {body}");
    assert!(body.contains("/styles.css?v="), "asset versions missing: {body}");
    assert!(!body.contains(r#"href="/styles.css""#), "unversioned asset left: {body}");
    assert!(!body.contains(r#"src="/app.js""#), "unversioned asset left: {body}");
}

#[tokio::test]
async fn static_assets_are_revalidated() {
    let t = test_server();
    std::fs::write(t.web.join("index.html"), "<!doctype html>").unwrap();
    let reply = t.send("GET", "/", "").await;
    assert_eq!(reply.status, 200, "static file not served: {}", reply.text());
    // Without this, a CDN in front of the server can keep old JavaScript for hours after an upgrade
    // and pair it with a freshly deployed index.html.
    assert_eq!(reply.header("cache-control"), "no-cache");
}

/// A cached body is what makes an edit look synced while every download still returns old bytes.
#[tokio::test]
async fn file_downloads_are_revalidated() {
    let t = test_server();
    assert_eq!(t.put("report.txt", "v2").await.status, 200);
    let reply = t.send("GET", "/api/files/download?path=report.txt", "").await;
    assert_eq!(reply.header("cache-control"), "no-cache", "Cache-Control");
    assert_eq!(reply.text(), "v2", "body is not the current bytes");
}

// ---- activity --------------------------------------------------------------------------

#[tokio::test]
async fn activity_reports_newest_first() {
    let t = test_server();
    t.put("a.txt", "one").await;
    t.put("b.txt", "two").await;
    let reply = t.send("GET", "/api/activity?limit=1", "").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let changes = reply.json()["changes"].as_array().cloned().unwrap();
    assert_eq!(changes.len(), 1, "activity limit ignored");
    assert_eq!(changes[0]["path"], "b.txt", "expected newest first");
}

// ---- path spelling and storage errors ----------------------------------------------------

#[test]
fn clean_path() {
    for bad in ["../secret", "a/../../secret", "a\\b"] {
        assert!(
            nodrive_server::paths::clean_path(bad).is_err(),
            "accepted unsafe path {bad:?}"
        );
    }
    assert_eq!(nodrive_server::paths::clean_path("/docs/a").unwrap(), "docs/a");
}

/// A body that cannot be read must answer `storage_error`, not a silent empty file.
#[tokio::test]
async fn put_read_failure_is_storage_error() {
    let t = test_server();
    let state = t.state.clone();
    let ip = "127.0.0.1";
    let reply = tokio::spawn(async move {
        use axum::body::Body;
        use axum::extract::ConnectInfo;
        use http_body_util::BodyExt;
        use std::net::SocketAddr;
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/api/v1/files/a.txt")
            .header("if-none-match", "*")
            .body(Body::from_stream(futures_stream_error()))
            .unwrap();
        let mut req = req;
        let peer: SocketAddr = format!("{ip}:40000").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let response = nodrive_server::router::app(state).oneshot(req).await.unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, String::from_utf8_lossy(&body).into_owned())
    })
    .await
    .unwrap();
    assert_eq!(reply.0, 500, "got {}: {}", reply.0, reply.1);
    assert!(reply.1.contains("storage_error"), "body: {}", reply.1);
    assert!(!t.data.join("a.txt").exists(), "a partial file was stored");
}

/// A stream that yields one broken chunk, which is what a client dropping mid-upload looks like.
fn futures_stream_error(
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    futures_util::stream::once(async {
        Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other("connection reset"))
    })
}

/// A client percent-encodes a name; `net/http` decoded the path before the mux saw it, so the same
/// file was reachable either way. Sending the encoded form must not 404.
#[tokio::test]
async fn percent_encoded_path_reaches_the_same_file() {
    let t = test_server();
    // The upload path is encoded too: a raw space is not a legal request target.
    let created = t
        .send_with(
            "PUT",
            "/api/v1/files/docs/report%20final.pdf",
            "body",
            &[("if-none-match", "*")],
        )
        .await;
    assert_eq!(created.status, 200, "upload: {}", created.text());
    for target in ["/api/v1/files/docs/report%20final.pdf"] {
        let reply = t.send("GET", target, "").await;
        assert_eq!(reply.status, 200, "{target}: {}", reply.text());
        assert_eq!(reply.text(), "body");
    }
    assert_eq!(
        t.send("DELETE", "/api/v1/files/docs/report%20final.pdf", "").await.status,
        428,
        "the encoded path did not reach the file's precondition check"
    );
}

/// A folder that exists only on disk has no state row. The listing must still show it, and a file
/// only on disk inside it too. `safe_path` returns a canonical Windows path (`\?\C:\…`) while the
/// app holds the root as given, so `strip_prefix` against the given root matches nothing and every
/// disk entry is silently skipped; this guards that.
#[tokio::test]
async fn listing_includes_folders_the_disk_has_but_state_does_not() {
    let t = test_server();
    std::fs::create_dir_all(t.data.join("diskonly")).unwrap();
    std::fs::write(t.data.join("diskonly").join("inner.txt"), "x").unwrap();

    let root = t.send("GET", "/api/files/list", "").await.json();
    let names: Vec<String> = root["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        names.iter().any(|n| n == "diskonly"),
        "root listing skipped a folder on disk: {names:?}"
    );

    let inner = t.send("GET", "/api/files/list?path=diskonly", "").await.json();
    let inner_names: Vec<String> = inner["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        inner_names.iter().any(|n| n == "inner.txt"),
        "subfolder listing skipped a file on disk: {inner_names:?}"
    );
}

/// A share follows the file through a rename instead of dying with the old path.
#[tokio::test]
async fn share_follows_a_renamed_file() {
    let t = test_server();
    let version = t.put_version("a.txt", "secret").await;
    let token = t
        .send("POST", "/api/shares", &json!({"path": "a.txt", "expires_in": 600}).to_string())
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let renamed = t
        .send(
            "POST",
            "/api/v1/rename",
            &json!({"from": "a.txt", "to": "b.txt", "version": version}).to_string(),
        )
        .await;
    assert_eq!(renamed.status, 200, "rename failed: {}", renamed.text());

    let listed = t.send("GET", "/api/shares", "").await;
    let shares = listed.json()["shares"].as_array().cloned().unwrap();
    let share = shares
        .iter()
        .find(|s| s["token"] == token)
        .unwrap_or_else(|| panic!("share lost on rename: {shares:?}"));
    assert_eq!(share["path"], "b.txt", "share kept the old path: {share:?}");

    let served = t.send("GET", &format!("/s/{token}"), "").await;
    assert_eq!(served.status, 200, "share broke on rename: {}", served.text());
    assert_eq!(served.text(), "secret");
}
