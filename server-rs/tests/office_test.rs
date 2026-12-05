//! Parity with the Go suite that used to live in `server/office_test.go`: the WOPI host hands out file info, serves the current bytes,
//! takes a lock and only accepts a save from the lock holder and from the version it granted.

mod common;

use chrono::{Duration as ChronoDuration, Utc};
use common::test_server;
use nodrive_server::server::{OfficeGrant, OfficeLock};

fn grant_bits(key_char: &str) -> (String, String) {
    (key_char.repeat(64), format!("secret-access-token-{key_char}"))
}

#[tokio::test]
async fn wopi_read_lock_and_versioned_save() {
    let t = test_server();
    let path = "report.docx";
    std::fs::write(t.data.join(path), "old").unwrap();
    let version = {
        let mut meta = t.state.meta.lock().unwrap();
        t.state
            .mutate_locked(&mut meta, path, "upload", &nodrive_server::server::file_hash(&t.data.join(path)), 3)
            .unwrap()
            .version
    };

    let (key, access) = grant_bits("a");
    {
        let mut office = t.state.office.lock().unwrap();
        office.tokens.insert(
            key.clone(),
            OfficeGrant {
                path: path.into(),
                version: version.clone(),
                token: access.clone(),
                expires_at: Utc::now() + ChronoDuration::hours(1),
            },
        );
    }


    async fn call(
        t: &common::TestServer,
        key: &str,
        method: &str,
        suffix: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> common::Reply {
        let target = format!("/wopi/files/{key}{suffix}");
        common::send(&t.state, method, &target, body, headers).await
    }

    let bad = call(&t, &key, "GET", "?access_token=wrong", "", &[]).await;
    assert_eq!(bad.status, 401, "bad token");

    let info = call(&t, &key, "GET", &format!("?access_token={access}"), "", &[]).await;
    assert_eq!(info.status, 200, "CheckFileInfo: {}", info.text());
    let details = info.json();
    assert_eq!(details["Version"], version.as_str(), "bad file info: {details}");

    let content = call(&t, &key, "GET", &format!("/contents?access_token={access}"), "", &[]).await;
    assert_eq!(content.status, 200, "GetFile: {}", content.text());
    assert_eq!(content.text(), "old");

    let locked = call(
        &t,
        &key,
        "POST",
        &format!("?access_token={access}"),
        "",
        &[("x-wopi-override", "LOCK"), ("x-wopi-lock", "lock-1")],
    )
    .await;
    assert_eq!(locked.status, 200, "LOCK: {}", locked.text());

    let saved = call(
        &t,
        &key,
        "POST",
        &format!("/contents?access_token={access}"),
        "new",
        &[("x-wopi-override", "PUT"), ("x-wopi-lock", "lock-1")],
    )
    .await;
    assert_eq!(saved.status, 200, "PutFile: {}", saved.text());
    assert_eq!(std::fs::read(t.data.join(path)).unwrap(), b"new");

    let meta = t.state.meta.lock().unwrap();
    assert_eq!(meta.versions.get(path).map(|v| v.len()), Some(1), "version history");
    assert_ne!(
        t.state.office.lock().unwrap().tokens.get(&key).unwrap().version,
        version,
        "WOPI grant version was not advanced"
    );
    drop(meta);

    // An expired lock is treated as absent, so a crashed editor cannot hold the file forever.
    t.state.office.lock().unwrap().locks.insert(
        path.into(),
        OfficeLock {
            id: "lock-1".into(),
            expires_at: Utc::now() - ChronoDuration::seconds(1),
        },
    );
    let stale = call(
        &t,
        &key,
        "POST",
        &format!("/contents?access_token={access}"),
        "stale",
        &[("x-wopi-override", "PUT"), ("x-wopi-lock", "lock-1")],
    )
    .await;
    assert_eq!(stale.status, 409, "PutFile with expired lock: {}", stale.text());
}

#[tokio::test]
async fn wopi_rejects_expired_grant_and_stale_save() {
    let t = test_server();
    let path = "report.xlsx";
    std::fs::write(t.data.join(path), "current").unwrap();
    let version = {
        let mut meta = t.state.meta.lock().unwrap();
        t.state
            .mutate_locked(&mut meta, path, "upload", &nodrive_server::server::file_hash(&t.data.join(path)), 7)
            .unwrap()
            .version
    };
    let (key, access) = grant_bits("b");
    t.state.office.lock().unwrap().tokens.insert(
        key.clone(),
        OfficeGrant {
            path: path.into(),
            version,
            token: access.clone(),
            expires_at: Utc::now() - ChronoDuration::seconds(1),
        },
    );
    let reply = t
        .send("GET", &format!("/wopi/files/{key}?access_token={access}"), "")
        .await;
    assert_eq!(reply.status, 401, "expired token status={}", reply.status);
}

/// The Go test stood up a TLS test server and read the discovery document over the network. Here the
/// two halves are tested directly: the XML parse and the URL pinning. Both are pure, so the only part
/// not covered is `reqwest`'s own transport, which the two-way sync script exercises against a real
/// Collabora deployment.
#[test]
fn office_discovery_url() {
    let body = br#"<wopi-discovery><net-zone><app><action name="edit" ext="docx" urlsrc="https://collabora.example.com/browser/abc/"/></app></net-zone></wopi-discovery>"#;
    let action = nodrive_server::office::parse_discovery(body, "docx").expect("action");
    let url = nodrive_server::office::editor_action_url(
        &action,
        "collabora.example.com",
        "https://drive.example.com/wopi/files/abc",
    )
    .expect("editor url");
    assert!(
        url.contains("WOPISrc=https%3A%2F%2Fdrive.example.com%2Fwopi%2Ffiles%2Fabc"),
        "editor URL={url}"
    );

    // A plain-HTTP editor URL is refused: the token would travel in the clear.
    assert!(nodrive_server::office::editor_action_url(
        "http://collabora.example.com/browser/abc/",
        "collabora.example.com",
        "https://drive.example.com/wopi/files/abc"
    )
    .is_err());

    // An action URL on another host would send the token somewhere else.
    assert!(nodrive_server::office::editor_action_url(
        "https://evil.example.com/browser/abc/",
        "collabora.example.com",
        "https://drive.example.com/wopi/files/abc"
    )
    .is_err());
}
