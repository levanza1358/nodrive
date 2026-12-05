//! Parity with the Go suite that used to live in `server/content_test.go`: content search reads inside a document, the cache follows
//! the version, and a file past the size cap is never read.

mod common;

use std::io::Write;

use common::test_server;

fn docx_bytes(body: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        writer
            .start_file("word/document.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(
                format!(
                    r#"<?xml version="1.0"?><w:document xmlns:w="w"><w:body><w:p><w:r><w:t>{body}</w:t></w:r></w:p></w:body></w:document>"#
                )
                .as_bytes(),
            )
            .unwrap();
        writer.finish().unwrap();
    }
    buf
}

async fn results(t: &common::TestServer, query: &str) -> Vec<serde_json::Value> {
    let reply = t
        .send("GET", &format!("/api/files/search?q={query}&content=1"), "")
        .await;
    assert_eq!(reply.status, 200, "search {query}: {}", reply.text());
    reply.json()["files"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn content_search_finds_text_inside_a_document() {
    let t = test_server();
    let body = docx_bytes("quarterly revenue grew in Lisbon");
    let reply = common::send_bytes(
        &t.state,
        "PUT",
        "/api/v1/files/report.docx",
        body,
        &[("if-none-match", "*")],
    )
    .await;
    assert_eq!(reply.status, 200, "put: {}", reply.text());

    // A word inside the document matches, and the result says why so the UI can label it.
    let got = results(&t, "lisbon").await;
    assert_eq!(got.len(), 1, "content hit = {got:?}");
    assert_eq!(got[0]["path"], "report.docx");
    assert_eq!(got[0]["matched"], "content");
    // A word not in it matches nothing: the answer cannot be a blanket "everything matches".
    assert!(results(&t, "reykjavik").await.is_empty(), "false positive");
    // Name search still works and is not labelled as a content hit.
    let got = results(&t, "report").await;
    assert_eq!(got.len(), 1, "name hit = {got:?}");
    assert!(got[0].get("matched").is_none(), "name hit = {got:?}");

    // Without content=1 the document body is never read.
    let plain = t.send("GET", "/api/files/search?q=quarterly", "").await;
    let files = plain.json()["files"].as_array().cloned().unwrap_or_default();
    assert!(files.is_empty(), "name-only search read the content: {files:?}");
}

#[tokio::test]
async fn content_search_refreshes_its_cache_on_a_new_version() {
    let t = test_server();
    async fn put(t: &common::TestServer, name: &str, body: &str, version: &str) {
        let reply = if version.is_empty() {
            t.put(name, body).await
        } else {
            t.send_with("PUT", &format!("/api/v1/files/{name}"), body, &[("if-match", &format!("\"{version}\""))])
                .await
        };
        assert_eq!(reply.status, 200, "put: {}", reply.text());
    }
    async fn hits(t: &common::TestServer, query: &str) -> usize {
        let reply = t
            .send("GET", &format!("/api/files/search?q={query}&content=1"), "")
            .await;
        reply.json()["files"].as_array().map(|a| a.len()).unwrap_or(0)
    }

    put(&t, "notes.txt", "alpha content", "").await;
    assert_eq!(hits(&t, "alpha").await, 1);
    assert_eq!(hits(&t, "bravo").await, 0);

    let version = t.state.meta.lock().unwrap().files.get("notes.txt").unwrap().version.clone();
    put(&t, "notes.txt", "bravo content", &version).await;
    // The cache is keyed by version: a stale entry would keep the old body searchable forever.
    assert_eq!(hits(&t, "alpha").await, 0, "the old body is still searchable after an edit");
    assert_eq!(hits(&t, "bravo").await, 1, "the new body is not searchable");
}

#[tokio::test]
async fn content_search_skips_an_oversized_file() {
    let t = test_server();
    // Written straight to disk and registered, because going through PUT would need a 2 MB body
    // through the test request for no extra coverage.
    let big = vec![b'x'; (nodrive_server::content::SEARCH_MAX_FILE + 1) as usize];
    std::fs::write(t.data.join("big.txt"), &big).unwrap();
    assert_eq!(t.put("small.txt", "just-a-name").await.status, 200);
    {
        let mut meta = t.state.meta.lock().unwrap();
        let mut st = meta.files.get("small.txt").cloned().unwrap();
        st.version = "1".into();
        meta.files.insert("small.txt".into(), st);
        let mut row = nodrive_server::state::FileState::empty();
        row.version = "1".into();
        row.hash = "h".into();
        row.size = big.len() as i64;
        meta.files.insert("big.txt".into(), row);
    }
    assert_eq!(
        nodrive_server::content::content_text(&t.state, "big.txt", "1"),
        "",
        "read a file past the size limit"
    );
    let version = t.state.current_file_version("small.txt");
    assert!(
        nodrive_server::content::content_text(&t.state, "small.txt", &version).contains("just-a-name"),
        "a small text file must still be indexed"
    );
}
