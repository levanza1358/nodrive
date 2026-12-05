//! Parity with the Go suite that used to live in `server/starred_test.go`: a star is idempotent, filtered by deletion, and removable
//! twice; the recent list shows each path once, newest first.

mod common;

use common::test_server;

async fn star(t: &common::TestServer, method: &str, path: &str) -> common::Reply {
    let payload = serde_json::json!({"path": path}).to_string();
    t.send(method, "/api/v1/starred", &payload).await
}

async fn listed(t: &common::TestServer) -> Vec<String> {
    let reply = t.send("GET", "/api/v1/starred", "").await;
    assert_eq!(reply.status, 200, "list: {}", reply.text());
    reply.json()["paths"]
        .as_array()
        .map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn starred_is_idempotent_and_filtered_by_deletion() {
    let t = test_server();
    t.put("docs/a.txt", "x").await;

    assert_eq!(star(&t, "POST", "docs/a.txt").await.status, 200);
    // Starring twice must not duplicate the entry; the web client may send it more than once.
    star(&t, "POST", "docs/a.txt").await;
    assert_eq!(listed(&t).await, vec!["docs/a.txt".to_string()]);

    // A deleted file keeps its star but is not listed, so a restore brings it back for free.
    {
        let mut meta = t.state.meta.lock().unwrap();
        let mut st = meta.files.get("docs/a.txt").cloned().unwrap();
        st.deleted = true;
        meta.files.insert("docs/a.txt".into(), st);
    }
    assert!(listed(&t).await.is_empty(), "starred after delete");

    {
        let mut meta = t.state.meta.lock().unwrap();
        let mut st = meta.files.get("docs/a.txt").cloned().unwrap();
        st.deleted = false;
        meta.files.insert("docs/a.txt".into(), st);
    }
    assert_eq!(listed(&t).await.len(), 1, "starred after restore");

    assert_eq!(star(&t, "DELETE", "docs/a.txt").await.status, 200);
    // Unstarring something that was never starred is a no-op, not an error.
    assert_eq!(star(&t, "DELETE", "docs/a.txt").await.status, 200);
    assert!(listed(&t).await.is_empty(), "starred after unstar");
}

#[tokio::test]
async fn starred_rejects_an_invalid_path() {
    let t = test_server();
    assert_eq!(star(&t, "POST", "../escape.txt").await.status, 400);
    assert_eq!(t.send("POST", "/api/v1/starred", "{").await.status, 400);
}

#[tokio::test]
async fn recent_lists_each_file_once_newest_first() {
    let t = test_server();
    async fn put(t: &common::TestServer, path: &str) {
        let version = t.state.meta.lock().unwrap().files.get(path).map(|s| s.version.clone());
        let reply = match version {
            Some(v) if !v.is_empty() => {
                t.send_with(
                    "PUT",
                    &format!("/api/v1/files/{path}"),
                    "x",
                    &[("if-match", &format!("\"{v}\""))],
                )
                .await
            }
            _ => t.put(path, "x").await,
        };
        assert_eq!(reply.status, 200, "put {path}: {}", reply.text());
    }
    for path in ["a.txt", "b.txt", "a.txt"] {
        put(&t, path).await;
    }

    let reply = t.send("GET", "/api/v1/recent?limit=10", "").await;
    assert_eq!(reply.status, 200, "recent: {}", reply.text());
    let files = reply.json()["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 2, "recent = {files:?}, want 2 unique files");
    // a.txt was written last, so it is the newest entry and appears once.
    assert_eq!(files[0]["path"], "a.txt");
    assert_eq!(files[0]["name"], "a.txt");
}
