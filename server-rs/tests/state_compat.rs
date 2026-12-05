//! The load-bearing test of the migration: a `state.json` written by the Go server must read, and
//! write back, without losing or reshaping a single field. The fixture is a sanitised copy of a live
//! file (paths and secret replaced, 400 files, 60 directories, 300 version histories, 200 changes),
//! so it carries the real shapes: 8- and 9-digit fractional seconds, recycled rows, a comment with
//! `resolved_at`, a protected share, and the login rate limit override.

use nodrive_server::state::Metadata;
use serde_json::Value;

fn fixture() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-production.json");
    std::fs::read_to_string(path).expect("fixture state.json")
}

/// Go trims trailing zeros from fractional seconds, chrono pads them to 3/6/9 digits, so the same
/// instant can be spelled two ways. Normalise both to nanoseconds before comparing values. The
/// separate `every_timestamp_survives_as_the_same_instant` test proves the instants still match.
fn normalise_timestamps(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if matches!(key.as_str(), "modified_at" | "created_at" | "timestamp" | "expires_at" | "resolved_at")
                    && child.is_string()
                {
                    let raw = child.as_str().unwrap().to_string();
                    let parsed = chrono::DateTime::parse_from_rfc3339(&raw)
                        .unwrap_or_else(|e| panic!("{raw}: {e}"));
                    *child = Value::String(parsed.to_utc().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
                } else {
                    normalise_timestamps(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalise_timestamps),
        _ => {}
    }
}

#[test]
fn reads_a_live_state_file() {
    let m: Metadata = serde_json::from_str(&fixture()).expect("live state parses");
    assert!(m.files.len() > 400, "files {}", m.files.len());
    assert!(m.directories.len() > 60, "directories {}", m.directories.len());
    assert!(m.versions.len() >= 300, "version paths {}", m.versions.len());
    assert_eq!(m.changes().len(), 200);
    assert_eq!(m.starred.len(), 1);
    assert_eq!(m.comments.len(), 1);
    assert_eq!(m.shares.len(), 1);
    assert_eq!(m.login_rate_limit, Some(5));
}

#[test]
fn a_full_round_trip_changes_no_value() {
    let mut original: Value = serde_json::from_str(&fixture()).unwrap();
    let m: Metadata = serde_json::from_str(&fixture()).unwrap();
    let mut written: Value = serde_json::to_value(&m).unwrap();
    normalise_timestamps(&mut original);
    normalise_timestamps(&mut written);
    assert_eq!(original, written, "state.json must survive a Rust round trip unchanged");
}

#[test]
fn a_second_round_trip_is_byte_identical() {
    let m: Metadata = serde_json::from_str(&fixture()).unwrap();
    let once = serde_json::to_string(&m).unwrap();
    let m2: Metadata = serde_json::from_str(&once).unwrap();
    let twice = serde_json::to_string(&m2).unwrap();
    assert_eq!(once, twice, "serialisation must be stable, not just value-equal");
}

#[test]
fn every_timestamp_survives_as_the_same_instant() {
    use chrono::DateTime;
    let raw: Value = serde_json::from_str(&fixture()).unwrap();
    let m: Metadata = serde_json::from_str(&fixture()).unwrap();
    let written: Value = serde_json::to_value(&m).unwrap();

    let mut checked = 0;
    for path in m.files.keys() {
        let before = raw["files"][path]["modified_at"].as_str().unwrap();
        let after = written["files"][path]["modified_at"].as_str().unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(before).unwrap(),
            DateTime::parse_from_rfc3339(after).unwrap(),
            "{path}: {before} -> {after}"
        );
        checked += 1;
    }
    for (path, entries) in &m.versions {
        for i in 0..entries.len() {
            let before = raw["versions"][path][i]["created_at"].as_str().unwrap();
            let after = written["versions"][path][i]["created_at"].as_str().unwrap();
            assert_eq!(
                DateTime::parse_from_rfc3339(before).unwrap(),
                DateTime::parse_from_rfc3339(after).unwrap(),
                "{path}[{i}]"
            );
            checked += 1;
        }
    }
    for i in 0..m.changes().len() {
        let before = raw["changes"][i]["timestamp"].as_str().unwrap();
        let after = written["changes"][i]["timestamp"].as_str().unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(before).unwrap(),
            DateTime::parse_from_rfc3339(after).unwrap()
        );
        checked += 1;
    }
    assert!(checked > 900, "only {checked} timestamps compared");
}

#[test]
fn no_omitted_field_becomes_present() {
    let raw: Value = serde_json::from_str(&fixture()).unwrap();
    let m: Metadata = serde_json::from_str(&fixture()).unwrap();
    let written: Value = serde_json::to_value(&m).unwrap();
    // A field the Go server omitted must not appear with a zero value: clients that decode strictly
    // and the version-pruning code both depend on absent meaning "not set".
    for (path, obj) in raw["files"].as_object().unwrap() {
        let after = written["files"][path].as_object().unwrap();
        for key in ["deleted", "recycled", "explicitly_trashed"] {
            if !obj.as_object().unwrap().contains_key(key) {
                assert!(!after.contains_key(key), "{path} gained {key}");
            }
        }
    }
}

#[test]
fn writes_the_fresh_directory_state_the_go_server_writes() {
    // This is the exact 118-byte file the Go server leaves in an empty STATE_DIR.
    let m: Metadata = serde_json::from_str(
        r#"{"secret":"ZX3-HtExIeIqe2qRvtKaxYBXjvCHdWlRCezdBPlROSs","next_change_id":0,"changes":null,"files":{}}"#,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&m).unwrap(),
        r#"{"secret":"ZX3-HtExIeIqe2qRvtKaxYBXjvCHdWlRCezdBPlROSs","next_change_id":0,"changes":null,"files":{}}"#
    );
}
