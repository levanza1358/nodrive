//! Parity with the Go suite that used to live in `server/comments_test.go`: a note is added, listed, resolved (not deleted) and removed
//! once; it survives a trash but not a purge.

mod common;

use common::test_server;

use nodrive_server::comments::COMMENT_MAX_BODY;

async fn add(t: &common::TestServer, path: &str, body: &str) -> common::Reply {
    let payload = serde_json::json!({"path": path, "body": body}).to_string();
    t.send("POST", "/api/v1/comments", &payload).await
}

async fn list(t: &common::TestServer, path: &str) -> Vec<serde_json::Value> {
    let reply = t
        .send("GET", &format!("/api/v1/comments?path={path}"), "")
        .await;
    assert_eq!(reply.status, 200, "list: {}", reply.text());
    reply.json()["comments"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn comments_create_list_resolve_and_delete() {
    let t = test_server();
    t.put("docs/a.txt", "x").await;

    let added = add(&t, "docs/a.txt", "please check page 3").await;
    assert_eq!(added.status, 201, "add: {}", added.text());
    let created = add(&t, "docs/a.txt", "second").await;
    let created = created.json();
    let id = created["id"].as_str().expect("id").to_string();

    assert_eq!(list(&t, "docs/a.txt").await.len(), 2);

    // Resolve keeps the note: it is a state change, not a deletion, so the discussion stays readable.
    let resolved = t
        .send("POST", &format!("/api/v1/comments/{id}/resolve"), "")
        .await;
    assert_eq!(resolved.status, 200, "resolve: {}", resolved.text());
    assert!(
        resolved.json()["resolved_at"].is_string(),
        "resolve did not stamp a time: {}",
        resolved.text()
    );
    assert_eq!(list(&t, "docs/a.txt").await.len(), 2, "resolve removed the comment");

    let deleted = t.send("DELETE", &format!("/api/v1/comments/{id}"), "").await;
    assert_eq!(deleted.status, 200, "delete: {}", deleted.text());
    // Deleting it twice must 404, so a retried request cannot remove a neighbour.
    let again = t.send("DELETE", &format!("/api/v1/comments/{id}"), "").await;
    assert_eq!(again.status, 404, "second delete = {}", again.status);
    assert_eq!(list(&t, "docs/a.txt").await.len(), 1);
}

#[tokio::test]
async fn comments_reject_an_empty_body_or_missing_path() {
    let t = test_server();
    t.put("a.txt", "x").await;
    let cases = [
        ("empty body", serde_json::json!({"path": "a.txt", "body": "   "})),
        ("missing file", serde_json::json!({"path": "nope.txt", "body": "hi"})),
        ("no path", serde_json::json!({"body": "hi"})),
    ];
    for (name, payload) in cases {
        let reply = t.send("POST", "/api/v1/comments", &payload.to_string()).await;
        assert!(reply.status >= 400, "{name} accepted: {}", reply.text());
    }
    // An oversized note is refused rather than truncated: a half-saved review note is worse than none.
    let long = serde_json::json!({"path": "a.txt", "body": "x".repeat(COMMENT_MAX_BODY + 1)}).to_string();
    let reply = t.send("POST", "/api/v1/comments", &long).await;
    assert_eq!(reply.status, 413, "long note = {}", reply.status);
}

#[tokio::test]
async fn comments_outlive_trash_but_not_the_purge() {
    let t = test_server();
    t.put("a.txt", "x").await;
    assert_eq!(add(&t, "a.txt", "keep me").await.status, 201);

    // Trashed: the note stays, because the file can come back.
    {
        let mut meta = t.state.meta.lock().unwrap();
        let mut st = meta.files.get("a.txt").cloned().unwrap();
        st.deleted = true;
        st.recycled = true;
        st.explicitly_trashed = true;
        meta.files.insert("a.txt".into(), st);
    }
    let reply = t.send("GET", "/api/v1/comments?path=a.txt", "").await;
    assert_eq!(reply.status, 200, "list while trashed");
    assert_eq!(
        t.state.meta.lock().unwrap().comments.get("a.txt").map(|v| v.len()),
        Some(1),
        "trashing dropped the comment"
    );

    // Purged: the bytes are gone, so the note goes with them.
    let mut meta = t.state.meta.lock().unwrap();
    t.state.purge_subtree_locked(&mut meta, "a.txt");
    let left = meta.comments.get("a.txt").map(|v| v.len()).unwrap_or(0);
    assert_eq!(left, 0, "purge left {left} comments behind");
}
