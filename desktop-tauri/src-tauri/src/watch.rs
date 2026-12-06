// Local change watcher. The interval remains the fallback (and the only way remote changes are
// discovered), but an edit in the sync folder no longer waits for the next tick: the watcher
// debounces the burst a save produces and sets a flag the worker turns into an immediate cycle.
use crate::sync::{self, Settings, Shared};
use notify::{EventKind, RecursiveMode, Watcher};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const QUIET: Duration = Duration::from_millis(1500);

#[derive(Default)]
struct Debounce(Option<Instant>);

impl Debounce {
    fn note(&mut self, now: Instant) {
        self.0 = Some(now);
    }

    // discard drops a pending burst. Used when the events came from the sync cycle's own writes.
    fn discard(&mut self) {
        self.0 = None;
    }

    // ready reports true once the burst has been quiet for QUIET, and clears the pending event.
    fn ready(&mut self, now: Instant) -> bool {
        match self.0 {
            Some(last) if now.duration_since(last) >= QUIET => {
                self.0 = None;
                true
            }
            _ => false,
        }
    }
}

// relevant ignores the client's own temp files and anything the include/exclude rules filter out,
// so watching a folder with an exclusion never triggers a cycle that would skip those paths.
fn relevant(root: &Path, settings: &Settings, path: &Path) -> bool {
    let rel = match path.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => return false,
    };
    if rel.is_empty() {
        return false;
    }
    let name = rel.rsplit('/').next().unwrap_or(&rel).to_lowercase();
    if name.starts_with(".nodrive-") || name.ends_with(".nodrive-part") {
        return false;
    }
    sync::is_included(settings, &rel)
}

pub fn start(shared: Shared) {
    thread::spawn(move || {
        let (tx, rx) = mpsc::channel();
        let mut watcher: Option<notify::RecommendedWatcher> = None;
        let mut watching: Option<String> = None;
        let mut debounce = Debounce::default();
        loop {
            let settings = match shared.lock() {
                Ok(rt) => rt.snapshot.settings.clone(),
                Err(_) => sync::defaults(),
            };
            let dir = PathBuf::from(&settings.sync_folder);
            // Rebuild when the folder changes, and retry later when the folder was missing at
            // startup (the user can pick one after the app has started).
            let stale = watching.as_deref() != Some(settings.sync_folder.as_str());
            if stale || (watcher.is_none() && dir.is_dir()) {
                watching = Some(settings.sync_folder.clone());
                watcher = None;
                if dir.is_dir() {
                    if let Ok(mut w) = notify::recommended_watcher(tx.clone()) {
                        if w.watch(&dir, RecursiveMode::Recursive).is_ok() {
                            watcher = Some(w);
                        }
                    }
                }
            }
            let root = Path::new(&settings.sync_folder);
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(Ok(event))
                    if watcher.is_some()
                        && matches!(
                            event.kind,
                            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                        )
                        && event
                            .paths
                            .iter()
                            .any(|path| relevant(root, &settings, path)) =>
                {
                    debounce.note(Instant::now());
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Only our own sender exists; if the channel dies the watcher was dropped.
                    thread::sleep(Duration::from_secs(1));
                }
            }
            if debounce.ready(Instant::now()) {
                match shared.lock() {
                    // Events during a cycle are mostly our own downloads; the interval still
                    // catches a real local edit that slipped in, so do not queue an extra cycle.
                    Ok(rt) if rt.busy => debounce.discard(),
                    Ok(mut rt) => rt.fs_dirty = true,
                    Err(_) => {}
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            server_url: "https://drive.example.com".into(),
            sync_folder: "/sync".into(),
            start_with_windows: false,
            include_roots: vec!["Documents".into()],
            exclude_patterns: vec!["*.tmp".into()],
            bandwidth_limit_kib: 0,
            schedule_interval_minutes: 0,
            transfer_parallelism: 4,
            auto_update: true,
        }
    }

    #[test]
    fn ignores_temp_files_and_filtered_paths() {
        let root = Path::new("/sync");
        let s = settings();
        assert!(relevant(root, &s, Path::new("/sync/Documents/a.txt")));
        assert!(relevant(root, &s, Path::new("/sync/Documents/new")));
        assert!(!relevant(root, &s, Path::new("/sync/a.txt")));
        assert!(!relevant(root, &s, Path::new("/sync/Documents/a.tmp")));
        assert!(!relevant(root, &s, Path::new("/sync/Documents/.nodrive-state")));
        assert!(!relevant(root, &s, Path::new("/sync/Documents/a.txt.nodrive-part")));
        assert!(!relevant(root, &s, Path::new("/elsewhere/a.txt")));
        assert!(!relevant(root, &s, root));
    }

    #[test]
    fn debounces_until_the_burst_is_quiet() {
        let start = Instant::now();
        let mut d = Debounce::default();
        assert!(!d.ready(start));
        d.note(start);
        assert!(!d.ready(start + Duration::from_millis(500)));
        d.note(start + Duration::from_millis(1000));
        assert!(!d.ready(start + Duration::from_millis(2000)));
        assert!(d.ready(start + Duration::from_millis(2600)));
        // The pending event is consumed: a quiet watcher does not fire again.
        assert!(!d.ready(start + Duration::from_millis(4000)));
    }
}
