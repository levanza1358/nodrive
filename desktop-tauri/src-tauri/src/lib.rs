mod events;
mod secret;
pub mod sync;
mod update;
mod watch;

use std::{
    process::Command,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use sync::{Settings, Shared, Snapshot};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Rect, State, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

struct AppState(Shared);

#[derive(serde::Serialize)]
struct BuildInfo {
    version: String,
    build: String,
}

#[derive(serde::Serialize)]
struct PlatformInfo {
    os: String,
    secret_store: String,
    autostart: String,
    // suggested_folder pre-fills the setup screen so a first run does not need the user to invent
    // a path. It is the same location the app already falls back to.
    suggested_folder: String,
}

// platform_info tells the UI where credentials and autostart actually live, so the settings copy
// matches the host instead of always claiming Windows.
#[tauri::command]
fn platform_info() -> PlatformInfo {
    PlatformInfo {
        os: std::env::consts::OS.into(),
        secret_store: secret::location(),
        autostart: if cfg!(windows) {
            "Start with Windows".into()
        } else {
            "Start at login".into()
        },
        suggested_folder: sync::suggested_folder(),
    }
}

#[tauri::command]
fn get_snapshot(state: State<'_, AppState>) -> Result<Snapshot, String> {
    Ok(state.0.lock().map_err(|e| e.to_string())?.snapshot.clone())
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    server_url: String,
    sync_folder: String,
    password: String,
    start_with_windows: bool,
    include_roots: Vec<String>,
    exclude_patterns: Vec<String>,
    bandwidth_limit_kib: u64,
    schedule_interval_minutes: u64,
    transfer_parallelism: u64,
    auto_update: bool,
) -> Result<Snapshot, String> {
    let settings = Settings {
        server_url: server_url.trim_end_matches('/').to_string(),
        sync_folder: sync_folder.trim().to_string(),
        start_with_windows,
        include_roots,
        exclude_patterns,
        bandwidth_limit_kib,
        schedule_interval_minutes,
        transfer_parallelism,
        auto_update,
    };
    sync::validate(&settings)?;
    let first_bind = sync::is_new_binding(&settings);
    if first_bind {
        sync::ensure_empty_folder(&settings.sync_folder)?;
    }
    let password_to_check = if password.is_empty() {
        state.0.lock().map_err(|e| e.to_string())?.password.clone()
    } else {
        password.clone()
    };
    sync::test_url(&settings.server_url, &password_to_check)?;
    sync::save_settings(&settings, &password)?;
    set_autostart(start_with_windows)?;
    if first_bind {
        pin_to_quick_access(&app, &state, &settings.sync_folder);
    }
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    rt.snapshot.settings = settings;
    rt.snapshot.needs_setup = false;
    sync::refresh_history(&mut rt.snapshot);
    if !password.is_empty() {
        rt.password = password;
    }
    rt.snapshot.running = !rt.password.is_empty();
    rt.snapshot.status = if rt.snapshot.running {
        "Syncing"
    } else {
        "Paused"
    }
    .into();
    rt.generation += 1;
    let snapshot = rt.snapshot.clone();
    let _ = app.emit("state-changed", snapshot.clone());
    Ok(snapshot)
}

// sign_in is the whole first-run experience: the address of the server to sync with, and its
// password. The folder is the app's own default, so nothing else has to be chosen, and after the
// first login the window is never needed again.
#[tauri::command]
fn sign_in(
    app: AppHandle,
    state: State<'_, AppState>,
    server_url: String,
    password: String,
    sync_folder: Option<String>,
) -> Result<Snapshot, String> {
    let server_url = server_url.trim().trim_end_matches('/').to_string();
    if server_url.is_empty() {
        return Err("Enter the server address".into());
    }
    let password = password.trim().to_string();
    if password.is_empty() {
        return Err("Enter the server password".into());
    }
    // The setup screen offers a folder but may leave it untouched, in which case the default
    // location applies. It used to have no folder field at all, so a populated default folder made
    // sign-in fail with "choose an empty folder" and no way to choose one.
    let chosen = sync_folder.unwrap_or_default();
    let settings = Settings {
        server_url,
        sync_folder: if chosen.trim().is_empty() {
            sync::defaults().sync_folder
        } else {
            chosen.trim().to_string()
        },
        ..sync::defaults()
    };
    sync::validate(&settings)?;
    let first_bind = sync::is_new_binding(&settings);
    if first_bind {
        sync::prepare_folder(&settings.sync_folder)?;
    }
    sync::test_url(&settings.server_url, &password)?;
    sync::save_settings(&settings, &password)?;
    set_autostart(true)?;
    if first_bind {
        pin_to_quick_access(&app, &state, &settings.sync_folder);
    }
    let folder = settings.sync_folder.clone();
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    rt.snapshot.settings = settings;
    rt.snapshot.needs_setup = false;
    rt.snapshot.delete_blocked.clear();
    rt.password = password;
    rt.snapshot.running = true;
    rt.snapshot.status = "Syncing".into();
    rt.generation += 1;
    sync::refresh_history(&mut rt.snapshot);
    let snapshot = rt.snapshot.clone();
    let _ = app.emit("state-changed", snapshot.clone());
    drop(rt);
    // Open the folder once so the user sees where the files are, then the window hides itself.
    let _ = open(&folder);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    Ok(snapshot)
}

#[tauri::command]
fn test_connection(server_url: String, password: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    let password = password.filter(|p| !p.is_empty()).map(Ok).unwrap_or_else(|| {
        state
            .0
            .lock()
            .map(|rt| rt.password.clone())
            .map_err(|e| e.to_string())
    })?;
    sync::test_url(&server_url, &password)
}

// can_run mirrors the condition the worker loop applies before a cycle. The commands used to flip
// the flag on regardless, so a client without a bound folder or a stored password reported
// "Syncing" while the worker silently skipped every cycle.
fn can_run(rt: &sync::Runtime) -> bool {
    !rt.password.is_empty() && !rt.snapshot.needs_setup
}

#[tauri::command]
fn toggle_sync(app: AppHandle, state: State<'_, AppState>) -> Result<Snapshot, String> {
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    if rt.snapshot.running {
        rt.snapshot.running = false;
        rt.snapshot.status = "Paused".into();
    } else if !can_run(&rt) {
        return Err(if rt.snapshot.needs_setup {
            "Finish setup first".into()
        } else {
            "Enter the server password first".into()
        });
    } else {
        rt.snapshot.running = true;
        rt.snapshot.status = "Syncing".into();
    }
    rt.generation += 1;
    let snapshot = rt.snapshot.clone();
    let _ = app.emit("state-changed", snapshot.clone());
    Ok(snapshot)
}

#[tauri::command]
fn open_main(app: AppHandle) {
    hide_summary(&app);
    show(&app);
}

#[tauri::command]
fn retry_sync(app: AppHandle, state: State<'_, AppState>) -> Result<Snapshot, String> {
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    if !can_run(&rt) {
        return Err(if rt.snapshot.needs_setup {
            "Finish setup first".into()
        } else {
            "Enter the server password first".into()
        });
    }
    rt.snapshot.running = true;
    rt.snapshot.status = "Syncing".into();
    rt.generation += 1;
    let snapshot = rt.snapshot.clone();
    let _ = app.emit("state-changed", snapshot.clone());
    Ok(snapshot)
}

// build_info derives the build stamp from the executable's own timestamp, so it always matches
// the running binary instead of a value frozen when the build script last ran.
#[tauri::command]
fn build_info() -> BuildInfo {
    BuildInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        build: sync::build_stamp(),
    }
}

#[tauri::command]
fn server_version(server_url: String) -> Option<String> {
    sync::server_version(&server_url)
}

// server_folders lets the settings screen offer the server's top-level folders as checkboxes.
#[tauri::command]
fn server_folders(
    state: State<'_, AppState>,
    server_url: String,
    password: String,
) -> Result<Vec<String>, String> {
    // An empty password means "the one already saved", the same rule save_settings uses, so the
    // folder picker works without retyping it.
    let password = if password.is_empty() {
        state.0.lock().map_err(|e| e.to_string())?.password.clone()
    } else {
        password
    };
    if password.is_empty() {
        return Err("Enter the password first".into());
    }
    sync::server_folders(&server_url, &password)
}

// release_history feeds the settings changelog. The UI opens it on demand so an offline machine
// only shows "unavailable" there instead of blocking the page.
#[tauri::command]
fn release_history() -> Result<Vec<update::ReleaseNote>, String> {
    update::history()
}

#[tauri::command]
fn reset_client(app: AppHandle, state: State<'_, AppState>) -> Result<Snapshot, String> {
    sync::reset_to_factory()?;
    set_autostart(false)?;
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    rt.password.clear();
    rt.snapshot.settings = sync::defaults();
    rt.snapshot.running = false;
    rt.snapshot.status = "Paused".into();
    rt.snapshot.last_sync = None;
    rt.snapshot.activity.clear();
    rt.snapshot.failed.clear();
    rt.snapshot.checkpoint = None;
    rt.snapshot.needs_setup = true;
    rt.generation += 1;
    let snapshot = rt.snapshot.clone();
    let _ = app.emit("state-changed", snapshot.clone());
    Ok(snapshot)
}

#[tauri::command]
fn clear_activity(app: AppHandle, state: State<'_, AppState>) -> Result<Snapshot, String> {
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    sync::clear_history(&mut rt.snapshot);
    let snapshot = rt.snapshot.clone();
    let _ = app.emit("state-changed", snapshot.clone());
    Ok(snapshot)
}

#[tauri::command]
fn open_sync_folder(state: State<'_, AppState>) -> Result<(), String> {
    open(
        &state
            .0
            .lock()
            .map_err(|e| e.to_string())?
            .snapshot
            .settings
            .sync_folder,
    )
}

#[tauri::command]
fn open_log() -> Result<(), String> {
    open(&sync::log_path().display().to_string())
}

// open_web opens the server's web app in the default browser, using the server this device syncs to.
// An optional view jumps straight to a section the desktop client has no screen for, such as trash.
#[tauri::command]
fn open_web(state: State<'_, AppState>, view: Option<String>) -> Result<(), String> {
    let base = state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .snapshot
        .settings
        .server_url
        .trim_end_matches('/')
        .to_string();
    let url = match view.as_deref() {
        Some("trash") => format!("{base}/?view=trash"),
        _ => base,
    };
    open(&url)
}

// open_activity_path opens one activity row: the file with its default app, or the folder itself.
// The path comes from the UI, so it goes through the same guard the sync engine uses.
#[tauri::command]
fn open_activity_path(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let root = state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .snapshot
        .settings
        .sync_folder
        .clone();
    let target = sync::safe(std::path::Path::new(&root), &path)?;
    if !target.exists() {
        return Err(format!("Could not find {path} on this PC"));
    }
    open(&target.display().to_string())
}

fn open(path: &str) -> Result<(), String> {
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(opener)
        .arg(path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(windows)]
fn set_autostart(enabled: bool) -> Result<(), String> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
            winreg::enums::KEY_SET_VALUE,
        )
        .map_err(|e| e.to_string())?;
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        key.set_value("NoDrive", &format!("\"{}\" --hidden", exe.display()))
            .map_err(|e| e.to_string())
    } else {
        match key.delete_value("NoDrive") {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

// Linux and macOS start NoDrive through the freedesktop autostart entry, which both GNOME and
// KDE honour, so no desktop-specific integration is needed.
#[cfg(not(windows))]
fn set_autostart(enabled: bool) -> Result<(), String> {
    let dir = dirs::config_dir()
        .ok_or_else(|| "Cannot locate the user configuration directory".to_string())?
        .join("autostart");
    let entry = dir.join("nodrive.desktop");
    if !enabled {
        return match std::fs::remove_file(&entry) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        };
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(
        entry,
        format!(
            "[Desktop Entry]\nType=Application\nName=NoDrive\nComment=NoDrive sync client\nExec=\"{}\" --hidden\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
            exe.display()
        ),
    )
    .map_err(|e| e.to_string())
}

// pin_to_quick_access asks Explorer to pin the freshly bound sync folder to Quick access, which is
// what the Explorer sidebar shows. It runs once, on the first bind of a folder, and never blocks a
// successful setup: an unsupported Windows build or an Explorer refusal is reported in the activity
// feed instead.
#[cfg(windows)]
fn pin_to_quick_access(app: &AppHandle, state: &State<'_, AppState>, folder: &str) {
    if let Err(e) = pin_to_quick_access_impl(folder) {
        sync::push(
            &state.0,
            app,
            "Warning",
            "Link",
            folder,
            format!("Could not pin the folder to Quick access: {e}"),
        );
    }
}

#[cfg(not(windows))]
fn pin_to_quick_access(_app: &AppHandle, _state: &State<'_, AppState>, _folder: &str) {}

#[cfg(windows)]
fn pin_to_quick_access_impl(folder: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    // "pintohome" is Explorer's own Pin to Quick access verb; ShellExecuteW runs it without opening
    // the folder. The shell returns a value above 32 on success.
    let ws = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let (verb, target) = (ws("pintohome"), ws(folder));
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_HIDE,
        )
    } as isize;
    if code > 32 {
        return Ok(());
    }
    Err(format!("Explorer returned {code}"))
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

const TRAY_ID: &str = "nodrive";
const SUMMARY_WIDTH: f64 = 344.0;
const SUMMARY_HEIGHT: f64 = 448.0;

// The toggle item is kept managed so its label can follow the paused state without rebuilding
// the menu, which Windows would not let us swap cheaply.
struct TrayMenu(MenuItem<tauri::Wry>);

// TRAY_TONE remembers what the tray currently shows: 0 running, 1 paused, 2 never applied. The
// one-second worker loop is the only writer, so the shell is touched only when the state flips.
static TRAY_TONE: AtomicU8 = AtomicU8::new(2);

// Windows reports a double click as Click, DoubleClick, Click. The trailing Click would reopen
// the summary the user just replaced with the main window, so it is swallowed for a moment.
static LAST_DOUBLE: Mutex<Option<Instant>> = Mutex::new(None);

// The panel hides itself when it loses focus, which is what a tray click does before the click is
// even released. Remembering when that happened is what lets a second click read as "it was open".
static LAST_BLUR: Mutex<Option<Instant>> = Mutex::new(None);

// gray_rgba flattens pixels toward a light gray while keeping their alpha, so a paused tray
// reads as inactive without losing the icon's silhouette.
fn gray_rgba(rgba: &[u8]) -> Vec<u8> {
    rgba.chunks_exact(4)
        .flat_map(|pixel| {
            let luma =
                (pixel[0] as u32 * 299 + pixel[1] as u32 * 587 + pixel[2] as u32 * 114) / 1000;
            let gray = (luma * 35 / 100 + 160 * 65 / 100) as u8;
            [gray, gray, gray, pixel[3]]
        })
        .collect()
}

// gray_icon builds the muted variant from the icon Tauri already loaded, so no image-decoding
// feature is needed.
fn gray_icon(app: &AppHandle) -> Option<Image<'static>> {
    let source = app.default_window_icon()?;
    let rgba = gray_rgba(source.rgba());
    Some(Image::new_owned(rgba, source.width(), source.height()))
}

// apply_tray keeps icon, tooltip, and menu label in step with `running`. Calling it from the
// worker loop covers every path that flips the flag: the commands, a rejected password, a reset.
fn apply_tray(app: &AppHandle, running: bool) {
    let tone = u8::from(!running);
    if TRAY_TONE.swap(tone, Ordering::Relaxed) == tone {
        return;
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let icon = if running {
            app.default_window_icon().cloned()
        } else {
            gray_icon(app)
        };
        let _ = tray.set_icon(icon);
        let _ = tray.set_tooltip(Some(if running {
            "NoDrive · syncing"
        } else {
            "NoDrive · paused"
        }));
    }
    let _ = app
        .state::<TrayMenu>()
        .0
        .set_text(if running { "Pause" } else { "Resume" });
}

fn hide_summary(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("summary") {
        let _ = window.hide();
    }
}

// place_summary parks the popup above the tray icon, right-aligned with it and clamped to the
// screen that owns the icon, so a taskbar at the bottom or top both work.
fn place_summary(app: &AppHandle, window: &WebviewWindow, rect: Rect) {
    let icon = rect.position.to_physical::<i32>(1.0);
    let icon_size = rect.size.to_physical::<u32>(1.0);
    let Some(monitor) = app
        .monitor_from_point(icon.x as f64, icon.y as f64)
        .ok()
        .flatten()
    else {
        return;
    };
    let scale = monitor.scale_factor();
    let width = (SUMMARY_WIDTH * scale).round() as u32;
    let height = (SUMMARY_HEIGHT * scale).round() as u32;
    let _ = window.set_size(PhysicalSize::new(width, height));
    let area = monitor.work_area();
    let max_x = area.position.x + area.size.width as i32 - width as i32;
    let x = (icon.x + icon_size.width as i32 - width as i32).clamp(area.position.x, max_x);
    let above = icon.y - height as i32;
    let y = if above >= area.position.y {
        above
    } else {
        icon.y + icon_size.height as i32
    };
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

// show_summary parks the panel above the tray icon and opens it.
fn show_summary(app: &AppHandle, rect: Rect) {
    let Some(window) = app.get_webview_window("summary") else {
        return;
    };
    place_summary(app, &window, rect);
    let _ = window.show();
    let _ = window.set_focus();
}

// summary_open tells whether the panel is up, or was up until the focus loss this very click
// caused. Windows moves focus before the tray reports the click, so a plain is_visible check would
// always answer "closed" and reopen the panel the user meant to dismiss.
fn summary_open(app: &AppHandle) -> bool {
    if let Some(window) = app.get_webview_window("summary") {
        if window.is_visible().unwrap_or(false) {
            return true;
        }
    }
    within_click_window(LAST_BLUR.lock().ok().and_then(|slot| *slot), Instant::now())
}

// toggle_summary is what a left click on the tray does: open the panel, or close it when it is
// already showing.
fn toggle_summary(app: &AppHandle, rect: Rect) {
    if summary_open(app) {
        hide_summary(app);
        if let Ok(mut slot) = LAST_BLUR.lock() {
            *slot = None;
        }
    } else {
        show_summary(app, rect);
    }
}

// within_click_window answers whether `at` is recent enough to belong to the click in progress.
fn within_click_window(at: Option<Instant>, now: Instant) -> bool {
    at.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(600))
}

fn recent_double_click() -> bool {
    within_click_window(
        LAST_DOUBLE.lock().ok().and_then(|slot| *slot),
        Instant::now(),
    )
}

fn worker(app: AppHandle, shared: Shared) {
    thread::spawn(move || {
        let mut last_run = None;
        let mut generation = 0;
        loop {
            let (running, interval, current_generation, fs_dirty, streaming) = shared
                .lock()
                .map(|x| {
                    (
                        // A stored password from an earlier profile must not start a sync before
                        // the setup screen has bound a server and folder.
                        x.snapshot.running && !x.snapshot.needs_setup,
                        x.snapshot.settings.schedule_interval_minutes,
                        x.generation,
                        x.fs_dirty,
                        x.streaming,
                    )
                })
                .unwrap_or((false, 0, generation, false, false));
            let due = last_run
                .map(|last: std::time::Instant| {
                    last.elapsed()
                        >= Duration::from_secs(if interval != 0 {
                            interval * 60
                        } else if streaming {
                            30
                        } else {
                            5
                        })
                })
                .unwrap_or(true);
            apply_tray(&app, running);
            // A local edit wakes the cycle early; the flag is cleared before the run so an edit
            // that happens during the cycle schedules the next one instead of being lost.
            let changed = running && fs_dirty;
            if changed {
                if let Ok(mut rt) = shared.lock() {
                    rt.fs_dirty = false;
                }
            }
            if running && (due || changed || current_generation != generation) {
                generation = current_generation;
                last_run = Some(std::time::Instant::now());
                if let Ok(mut rt) = shared.lock() {
                    rt.busy = true;
                }
                let outcome = sync::reconcile(&shared, &app);
                if let Ok(mut rt) = shared.lock() {
                    rt.busy = false;
                }
                if let Err(error) = outcome {
                    let auth = sync::is_auth_error(&error);
                    if let Ok(mut rt) = shared.lock() {
                        rt.snapshot.activity.retain(|x| !x.active);
                        rt.snapshot.status = "Sync failed".into();
                        if auth {
                            rt.snapshot.running = false;
                            rt.snapshot.status = "Paused — fix password".into();
                            generation = rt.generation;
                        }
                    }
                    let last = shared
                        .lock()
                        .ok()
                        .and_then(|rt| rt.snapshot.failed.first().map(|x| x.message.clone()));
                    if last.as_deref() != Some(error.as_str()) {
                        sync::push(&shared, &app, "Error", "Sync", "", error);
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
            // Routine feed rows age out on their own, so the feed never needs a sync to be running.
            sync::feed_tick(&shared, &app);
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let shared = Arc::new(std::sync::Mutex::new(sync::load()));
    let mut builder = tauri::Builder::default();
    // Only one client may run at a time: a second launch hands its arguments to the first and
    // exits. Dev builds skip this so two test instances can run side by side.
    if !tauri::is_dev() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // An autostart launch must not pop the window over whatever the user is doing.
            if args.iter().any(|x| x == "--hidden") {
                return;
            }
            hide_summary(app);
            show(app);
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState(shared.clone()))
        .setup(move |app| {
            let show_item = MenuItem::with_id(app, "show", "Show NoDrive", true, None::<&str>)?;
            let pause_item = MenuItem::with_id(app, "toggle", "Pause", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Exit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &pause_item, &quit_item])?;
            app.manage(TrayMenu(pause_item.clone()));
            TrayIconBuilder::with_id(TRAY_ID)
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("NoDrive")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        hide_summary(app);
                        show(app);
                    }
                    "toggle" => {
                        let state = app.state::<AppState>();
                        let _ = toggle_sync(app.clone(), state);
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    let app = tray.app_handle();
                    match event {
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            rect,
                            ..
                        } => {
                            // Swallow the click that follows a double click, otherwise the summary
                            // would pop back up behind the window the user just opened.
                            if recent_double_click() {
                                return;
                            }
                            toggle_summary(app, rect);
                        }
                        TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        } => {
                            if let Ok(mut slot) = LAST_DOUBLE.lock() {
                                *slot = Some(Instant::now());
                            }
                            hide_summary(app);
                            show(app);
                        }
                        _ => {}
                    }
                })
                .build(app)?;
            // The summary is a frameless, always-on-top panel that is created hidden and shown
            // from the tray. It ignores its own close button so only the tray toggles it.
            let summary = WebviewWindowBuilder::new(app, "summary", WebviewUrl::App("summary.html".into()))
                .title("NoDrive")
                .inner_size(SUMMARY_WIDTH, SUMMARY_HEIGHT)
                .resizable(false)
                .decorations(false)
                // Windows draws its own 1px frame around a shadowed frameless window, but only on
                // three sides, which reads as a half-drawn border. The panel draws its own edge.
                .shadow(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .visible(false)
                .build()?;
            let handle = app.handle().clone();
            summary.on_window_event(move |event| {
                if let WindowEvent::Focused(false) = event {
                    if let Ok(mut slot) = LAST_BLUR.lock() {
                        *slot = Some(Instant::now());
                    }
                    hide_summary(&handle);
                }
            });
            // The window is created hidden so a login that is already saved never flashes it. It
            // is shown only when this machine still has to sign in; everything else lives in the
            // Explorer folder and the tray.
            let signed_in = shared
                .lock()
                .map(|rt| !rt.snapshot.needs_setup && !rt.password.is_empty())
                .unwrap_or(false);
            if std::env::args().any(|x| x == "--hidden") || signed_in {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            } else {
                show(app.handle());
            }
            worker(app.handle().clone(), shared.clone());
            watch::start(shared.clone());
            events::start(shared.clone());
            update::start(shared.clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            sign_in,
            save_settings,
            test_connection,
            toggle_sync,
            open_main,
            retry_sync,
            clear_activity,
            reset_client,
            build_info,
            platform_info,
            server_version,
            server_folders,
            release_history,
            open_sync_folder,
            open_log,
            open_web,
            open_activity_path
        ])
        .run(tauri::generate_context!())
        .expect("error while running NoDrive");
}

#[cfg(test)]
mod tests {
    use super::{gray_rgba, within_click_window};
    use std::time::{Duration, Instant};

    #[test]
    fn paused_icon_keeps_alpha_and_drops_color() {
        let source = [255u8, 0, 0, 255, 0, 64, 200, 128];
        let gray = gray_rgba(&source);
        assert_eq!(gray.len(), source.len(), "every pixel keeps its four channels");
        assert_eq!(&gray[..3], &[gray[0]; 3], "red becomes a neutral gray");
        assert_eq!(gray[3], 255, "opaque pixels stay opaque");
        assert_eq!(&gray[4..7], &[gray[4]; 3], "blue becomes a neutral gray");
        assert_eq!(gray[7], 128, "translucency is preserved");
        assert!(gray[0] > 100, "the muted icon stays visible on dark taskbars");
    }

    #[test]
    fn a_fresh_focus_loss_counts_as_an_open_panel() {
        let now = Instant::now();
        assert!(within_click_window(Some(now), now), "same click closes it");
        assert!(within_click_window(
            Some(now - Duration::from_millis(120)),
            now
        ));
        assert!(
            !within_click_window(Some(now - Duration::from_millis(5000)), now),
            "an old focus loss is not this click"
        );
        assert!(!within_click_window(None, now), "never shown means closed");
    }
}
