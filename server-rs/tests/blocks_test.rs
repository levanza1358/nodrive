//! Parity with the Go suite that used to live in `server/blocks_test.go`: a delta upload only sends the blocks the server lacks, and a
//! commit refuses bytes that do not hash to what the client promised.

mod common;

use common::test_server;
use nodrive_server::blocks::BLOCK_SIZE;

fn block_of(fill: u8, size: usize) -> (Vec<u8>, String) {
    let data = vec![fill; size];
    use sha2::{Digest, Sha256};
    (data.clone(), hex::encode(Sha256::digest(&data)))
}

#[tokio::test]
async fn delta_upload_sends_only_missing_blocks() {
    let t = test_server();
    // Two blocks keep the test small while still proving position and order.
    let size = BLOCK_SIZE + 1024;
    let (first, first_hash) = block_of(b'a', BLOCK_SIZE as usize);
    let (last, last_hash) = block_of(b'b', 1024);
    let mut full = first.clone();
    full.extend_from_slice(&last);
    use sha2::{Digest, Sha256};
    let full_hash = hex::encode(Sha256::digest(&full));

    async fn open(
        t: &common::TestServer,
        size: i64,
        hash: &str,
        blocks: &[&str],
    ) -> common::Reply {
        let body = serde_json::json!({
            "path": "big.bin", "size": size, "hash": hash, "blocks": blocks,
        })
        .to_string();
        t.send("POST", "/api/v1/blocks", &body).await
    }

    // A path the server has never seen: every block is needed.
    let opened = open(&t, size, &full_hash, &[&first_hash, &last_hash]).await;
    assert_eq!(opened.status, 201, "{}", opened.text());
    let created = opened.json();
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["missing"].as_array().unwrap().len(), 2, "want both blocks");

    async fn put(t: &common::TestServer, id: &str, index: usize, body: &[u8]) -> common::Reply {
        t.send("PUT", &format!("/api/v1/blocks/{id}/{index}"), &String::from_utf8_lossy(body))
            .await
    }
    async fn commit(t: &common::TestServer, id: &str) -> common::Reply {
        t.send_with("POST", &format!("/api/v1/blocks/{id}/commit"), "", &[("if-none-match", "*")])
            .await
    }

    // A commit before the blocks arrive must say which are missing, not fail obscurely.
    let early = commit(&t, &id).await;
    assert_eq!(early.status, 409, "{}", early.text());
    assert!(early.text().contains("blocks_missing"), "{}", early.text());

    // A block whose bytes do not match its promised digest is refused.
    let (bogus, _) = block_of(b'z', BLOCK_SIZE as usize);
    assert_eq!(put(&t, &id, 0, &bogus).await.status, 400);
    assert_eq!(put(&t, &id, 0, &first).await.status, 200);
    assert_eq!(put(&t, &id, 1, &last).await.status, 200);
    let committed = commit(&t, &id).await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    let stored = std::fs::read(t.data.join("big.bin")).expect("file exists");
    assert_eq!(stored, full, "stored bytes differ");

    // The same file again, unchanged: the server holds every block, so nothing is needed.
    let again = open(&t, size, &full_hash, &[&first_hash, &last_hash]).await;
    let missing = again.json()["missing"].as_array().unwrap().len();
    assert_eq!(missing, 0, "missing on an identical file");

    // Edit the tail only: exactly one block is missing, which is the whole bandwidth claim. The
    // edited data must not be the same bytes, or nothing changed and the count proves nothing.
    let (_, edited_hash) = block_of(b'c', 1024);
    assert_ne!(edited_hash, last_hash, "the edited block is byte-identical");
    let delta = open(&t, size, &full_hash, &[&first_hash, &edited_hash]).await;
    let missing = delta.json()["missing"].clone();
    assert_eq!(missing, serde_json::json!([1]), "missing after a tail edit");
}

#[tokio::test]
async fn delta_upload_rejects_a_mismatched_file() {
    let t = test_server();
    let (block, hash) = block_of(b'a', BLOCK_SIZE as usize);
    // The declared whole-file hash does not belong to this block content, so commit must refuse it
    // rather than storing bytes under a hash the client did not ask for.
    let body = serde_json::json!({
        "path": "x.bin", "size": BLOCK_SIZE, "hash": "0".repeat(64), "blocks": [hash],
    })
    .to_string();
    let opened = t.send("POST", "/api/v1/blocks", &body).await;
    assert_eq!(opened.status, 201, "{}", opened.text());
    let id = opened.json()["id"].as_str().unwrap().to_string();
    let put = t
        .send("PUT", &format!("/api/v1/blocks/{id}/0"), &String::from_utf8_lossy(&block))
        .await;
    assert_eq!(put.status, 200, "{}", put.text());
    let committed = t
        .send_with("POST", &format!("/api/v1/blocks/{id}/commit"), "", &[("if-none-match", "*")])
        .await;
    assert_eq!(committed.status, 400, "commit accepted a wrong hash: {}", committed.text());
}

#[tokio::test]
async fn delta_upload_rejects_a_bad_block_list() {
    let t = test_server();
    let cases = [
        (
            "wrong count",
            serde_json::json!({"path": "a.bin", "size": BLOCK_SIZE + 1, "hash": "h", "blocks": ["a"]}),
        ),
        (
            "short digest",
            serde_json::json!({"path": "a.bin", "size": 1, "hash": "h", "blocks": ["abc"]}),
        ),
        (
            "traversal",
            serde_json::json!({"path": "../x", "size": 1, "hash": "h", "blocks": ["a".repeat(64)]}),
        ),
        (
            "zero size",
            serde_json::json!({"path": "a.bin", "size": 0, "hash": "h", "blocks": []}),
        ),
    ];
    for (name, payload) in cases {
        let reply = t.send("POST", "/api/v1/blocks", &payload.to_string()).await;
        assert!(reply.status != 200 && reply.status != 201, "{name} accepted: {}", reply.text());
    }
}
