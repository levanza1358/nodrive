//! Forced silent auto-update from the Forgejo release feed.
//!
//! A newer release is installed without asking: the user is never left on a build that is known to
//! be broken. The NSIS installer is run with `/S /UPDATE`, which skips the post-uninstall hook, so
//! `%LOCALAPPDATA%\NoDrive` and the credential in Credential Manager survive the swap.

use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use crate::sync;

// The wrapper must not flash a console window: an update is invisible.
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

const FEED: &str = "https://git.miraya.my.id/api/v1/repos/kmzway000/nodrive/releases?limit=1";
// The settings page lists the same feed; the release body is the changelog, so nothing has to be
// maintained twice.
const HISTORY: &str = "https://git.miraya.my.id/api/v1/repos/kmzway000/nodrive/releases?limit=20";

// A build that fails to install must not be retried on the next tick: without this a broken asset
// turns into an endless download loop that never leaves the user any better off.
static ATTEMPTED: Mutex<Option<String>> = Mutex::new(None);

#[derive(Deserialize)]
pub struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
}

// ReleaseNote is one entry of the settings changelog: the tag, its date, and the notes the release
// carried. Everything here is untrusted text from the feed, so the UI escapes it.
#[derive(serde::Serialize)]
pub struct ReleaseNote {
    version: String,
    date: String,
    notes: String,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

// start runs the check on its own thread: it sleeps, looks, and never blocks a sync. The first look
// waits a minute so an update cannot kill the process during the first cycle after launch.
pub fn start(shared: sync::Shared) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        let (busy, allowed) = shared
            .lock()
            .map(|rt| (rt.busy, rt.snapshot.settings.auto_update))
            .unwrap_or((true, false));
        if allowed && !busy {
            check();
        }
        std::thread::sleep(Duration::from_secs(15 * 60));
    });
}

// check looks for a newer build and installs it. It never prompts: a failure is logged and the next
// check tries again with whatever release is current then. The caller must keep it off a running
// sync cycle, since replacing the executable mid-transfer would lose the transfer.
pub fn check() {
    if !cfg!(windows) || tauri::is_dev() {
        return;
    }
    let current = env!("CARGO_PKG_VERSION");
    let release = match latest() {
        Ok(release) => release,
        Err(error) => {
            sync::log_line("Debug", "Update", "", format!("check skipped: {error}"));
            return;
        }
    };
    if !newer(&release.tag_name, current) {
        sync::log_line("Debug", "Update", "", format!("{current} is current"));
        return;
    }
    let version = release.tag_name.trim().trim_start_matches('v').to_string();
    match ATTEMPTED.lock() {
        Ok(slot) if slot.as_deref() == Some(version.as_str()) => return,
        Ok(mut slot) => *slot = Some(version.clone()),
        Err(_) => return,
    }
    sync::log_line(
        "Info",
        "Update",
        "",
        format!("installing {version} over {current}"),
    );
    if let Err(error) = install(&release, &version) {
        sync::log_line("Error", "Update", "", format!("update failed: {error}"));
        eprintln!("auto-update failed: {error}");
    }
}

fn latest() -> Result<Release, String> {
    let client = client(Duration::from_secs(15))?;
    let body = client
        .get(FEED)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .text()
        .map_err(|e| e.to_string())?;
    let list: Vec<Release> = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    list.into_iter().next().ok_or_else(|| "no release".to_string())
}

// history returns the changelog newest-first. A release without notes is dropped: an entry that
// says nothing is noise, and the count of versions shown would be misleading anyway.
pub fn history() -> Result<Vec<ReleaseNote>, String> {
    let client = client(Duration::from_secs(10))?;
    let body = client
        .get(HISTORY)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .text()
        .map_err(|e| e.to_string())?;
    let list: Vec<Release> = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    Ok(notes(list))
}

fn notes(list: Vec<Release>) -> Vec<ReleaseNote> {
    list.into_iter()
        .filter(|r| !r.body.trim().is_empty())
        .map(|r| ReleaseNote {
            version: r.tag_name.trim().trim_start_matches('v').to_string(),
            date: r.created_at.get(..10).unwrap_or("").to_string(),
            notes: r.body.trim().to_string(),
        })
        .collect()
}

fn install(release: &Release, version: &str) -> Result<(), String> {
    let setup = asset(release, &format!("NoDrive_{version}_x64-setup.exe"))?;
    // The release carries one checksum file; CI names it SHA256SUMS-windows.txt while the local
    // release script writes SHA256SUMS.txt. Accept either rather than skip an update over a name.
    let sums = asset(release, "SHA256SUMS-windows.txt")
        .or_else(|_| asset(release, "SHA256SUMS.txt"))?;
    let dir = staging_dir()?;
    let exe = dir.join(&setup.name);

    let client = client(Duration::from_secs(600))?;
    let expected = checksum(&client, &sums.browser_download_url, &setup.name)?;
    let mut response = client
        .get(&setup.browser_download_url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
    let mut file = fs::File::create(&exe).map_err(|e| e.to_string())?;
    response.copy_to(&mut file).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    let actual = sha256(&exe)?;
    if !actual.eq_ignore_ascii_case(&expected) {
        let _ = fs::remove_file(&exe);
        return Err(format!("checksum mismatch: expected {expected}, got {actual}"));
    }
    sync::log_line("Info", "Update", "", format!("downloaded and verified {version}"));
    // /UPDATE keeps the settings and the stored password, /S makes it silent, and /R is what puts
    // the client back: .onInstSuccess runs the new binary again. The installer is spawned detached
    // so it outlives this process, which is the executable it is about to replace.
    spawn_installer(&exe)?;
    sync::log_line("Info", "Update", "", "installer started, exiting".to_string());
    std::process::exit(0);
}

// installer_args builds the silent upgrade command line. A client started at login keeps its
// --hidden flag across the restart, so an update never pops the window in the user's face.
fn installer_args(hidden: bool) -> Vec<String> {
    let mut args = vec!["/S".to_string(), "/UPDATE".to_string(), "/R".to_string()];
    if hidden {
        args.push("/ARGS".to_string());
        args.push("--hidden".to_string());
    }
    args
}

#[cfg(windows)]
fn spawn_installer(exe: &Path) -> Result<(), String> {
    let hidden = std::env::args().any(|x| x == "--hidden");
    Command::new(exe)
        .args(installer_args(hidden))
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot start installer: {e}"))
}

#[cfg(not(windows))]
fn spawn_installer(_exe: &Path) -> Result<(), String> {
    Err("auto-update is Windows only".to_string())
}

fn asset<'a>(release: &'a Release, name: &str) -> Result<&'a Asset, String> {
    release
        .assets
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("release {} has no {name}", release.tag_name))
}

fn client(timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .timeout(timeout)
        .user_agent(concat!("NoDrive/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

// staging_dir keeps the installer under the app's own data directory. The directory survives an
// update and is removed on a real uninstall, so a leftover never outlives the install.
fn staging_dir() -> Result<PathBuf, String> {
    let dir = sync::app_dir().join("updates");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|x| x == "exe") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(dir)
}

fn checksum(client: &Client, url: &str, name: &str) -> Result<String, String> {
    let body = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .text()
        .map_err(|e| e.to_string())?;
    parse_checksums(&body, name).ok_or_else(|| format!("{name} is not listed in the checksums"))
}

// parse_checksums reads the `<hex> *<name>` lines sha256sum writes.
pub fn parse_checksums(body: &str, name: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let listed = fields.next()?.trim_start_matches('*');
        (listed == name && hash.len() == 64).then(|| hash.to_string())
    })
}

fn sha256(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn parse_version(version: &str) -> (u64, u64, u64) {
    let mut parts = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap_or(0)
        });
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

pub fn newer(candidate: &str, current: &str) -> bool {
    parse_version(candidate) > parse_version(current)
}

#[cfg(test)]
mod tests {
    use super::{installer_args, notes, newer, parse_checksums, parse_version};

    // A release without notes would render as an empty card, so it is dropped instead.
    #[test]
    fn changelog_keeps_only_releases_with_notes() {
        let body = r#"[
            {"tag_name":"v0.1.3","created_at":"2026-12-02T08:36:11Z","body":"Fix a.\r\n"},
            {"tag_name":"v0.1.2","created_at":"2026-12-01T10:00:00Z","body":"   "},
            {"tag_name":"v0.1.1","created_at":"2026-11-30T10:00:00Z","body":"Add b."}
        ]"#;
        let list: Vec<super::Release> = serde_json::from_str(body).unwrap();
        let list = notes(list);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].version, "0.1.3");
        assert_eq!(list[0].date, "2026-12-02");
        assert_eq!(list[0].notes, "Fix a.");
        assert_eq!(list[1].version, "0.1.1");
    }

    // /R is what brings the client back after the swap; dropping it leaves the user with no app.
    #[test]
    fn installer_restarts_the_app() {
        assert_eq!(
            installer_args(false),
            vec!["/S", "/UPDATE", "/R"],
            "silent upgrade must relaunch"
        );
        assert_eq!(
            installer_args(true),
            vec!["/S", "/UPDATE", "/R", "/ARGS", "--hidden"],
            "an autostart client must come back hidden"
        );
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(newer("v0.1.10", "0.1.9"));
        assert!(newer("0.2.0", "0.1.99"));
        assert!(!newer("v0.1.7", "0.1.7"));
        assert!(!newer("0.1.6", "0.1.7"));
        assert_eq!(parse_version("v1.2.3-beta"), (1, 2, 3));
    }

    #[test]
    fn checksums_match_the_sha256sum_format() {
        let body = "aaaabbbb *NoDrive.exe\n\
                    1f006873da1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5  *NoDrive_0.1.7_x64-setup.exe\n";
        assert_eq!(
            parse_checksums(body, "NoDrive_0.1.7_x64-setup.exe").as_deref(),
            Some("1f006873da1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5")
        );
        assert!(parse_checksums(body, "NoDrive_0.1.8_x64-setup.exe").is_none());
        // A short field is not a SHA-256 and must not be accepted as one.
        assert!(parse_checksums(body, "NoDrive.exe").is_none());
    }
}
