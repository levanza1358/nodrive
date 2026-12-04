// Push notification listener. The server holds an SSE stream open on /api/v1/events and writes the
// newest change id whenever the change log advances. This thread turns that into the same fs_dirty
// flag the folder watcher sets, so a server-side edit is fetched immediately instead of on the next
// poll. The poll stays as the fallback: when the stream is down, the worker keeps its short interval.
use crate::sync::{self, Shared};
use std::{
    io::{BufRead, BufReader},
    thread,
    time::Duration,
};

// RECONNECT is the wait after a dropped stream. A server restart, a sleeping laptop, and a proxy
// timeout all land here, and a short retry costs nothing because a rejected stream is one request.
const RECONNECT: Duration = Duration::from_secs(3);
pub fn start(shared: Shared) {
    thread::spawn(move || loop {
        let (url, password, running) = {
            match shared.lock() {
                Ok(rt) => (
                    rt.snapshot.settings.server_url.clone(),
                    rt.password.clone(),
                    rt.snapshot.running && !rt.snapshot.needs_setup,
                ),
                Err(_) => (String::new(), String::new(), false),
            }
        };
        if !running || url.is_empty() || password.is_empty() {
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        if let Err(e) = stream(&shared, &url, &password) {
            sync::log_line("Debug", "Sync", "", format!("Event stream: {e}"));
            thread::sleep(RECONNECT);
        }
        // A stream that ended tells the worker to go back to the short poll interval.
        if let Ok(mut rt) = shared.lock() {
            rt.streaming = false;
        }
    });
}

// stream holds one connection until it fails or the settings change under it, then returns so the
// caller reconnects with whatever server and password are current.
fn stream(shared: &Shared, url: &str, password: &str) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        // No overall timeout: this response never ends on purpose. The read loop below is what
        // decides the stream is dead.
        .timeout(None)
        .build()
        .map_err(|e| e.to_string())?;
    let token = sync::login(&client, url, password)?;
    let resp = client
        .get(sync::endpoint(url, "api/v1/events"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "text/event-stream")
        .send()
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        // An older server has no such endpoint. Nothing to do but stay quiet: the poll already
        // covers it, and logging every 3 s would bury the real errors.
        return Err(format!("status {}", resp.status().as_u16()));
    }
    // While the stream is up the worker polls slowly: a change arrives as an event, so a fast poll
    // would only duplicate it.
    if let Ok(mut rt) = shared.lock() {
        rt.streaming = true;
    }
    let mut lines = BufReader::new(resp).lines();
    loop {
        match lines.next() {
            Some(Ok(line)) => {
                let Some(id) = line.strip_prefix("data: ") else {
                    continue;
                };
                let id = id.trim();
                if id.is_empty() {
                    continue;
                }
                // Any event means the log may have moved. The worker re-reads its own cursor and
                // asks the server what changed since, so the id itself is not needed here.
                if let Ok(mut rt) = shared.lock() {
                    rt.fs_dirty = true;
                }
                if settings_changed(shared, url, password) {
                    return Ok(());
                }
            }
            Some(Err(e)) => return Err(e.to_string()),
            None => return Err("stream closed".into()),
        }
    }
}

// settings_changed reports whether the stream is talking to the wrong server or with a password the
// user has since replaced. Reconnecting immediately is cheaper than holding a stale token.
fn settings_changed(shared: &Shared, url: &str, password: &str) -> bool {
    match shared.lock() {
        Ok(rt) => {
            rt.snapshot.settings.server_url != url
                || rt.password != password
                || !rt.snapshot.running
                || rt.snapshot.needs_setup
        }
        Err(_) => true,
    }
}
