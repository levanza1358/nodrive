mod secret;
mod sync;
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
) -> Result<Snapshot, String> {
    let settings = Settings {
        server_url: server_url.trim_end_matches('/').to_string(),
        sync_folder: sync_folder.trim().to_string(),
        start_with_windows,
        include_roots,
        exclude_patterns,
        bandwidth_limit_kib,
        schedule_interval_minutes,
    };
    sync::validate(&settings)?;
    if sync::is_new_binding(&settings) {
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
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    rt.snapshot.settings = settings;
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

#[tauri::command]
fn toggle_sync(app: AppHandle, state: State<'_, AppState>) -> Result<Snapshot, String> {
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
    rt.snapshot.running = !rt.snapshot.running;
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

#[tauri::command]
fn open_main(app: AppHandle) {
    hide_summary(&app);
    show(&app);
}

#[tauri::command]
fn retry_sync(app: AppHandle, state: State<'_, AppState>) -> Result<Snapshot, String> {
    let mut rt = state.0.lock().map_err(|e| e.to_string())?;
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
    rt.snapshot.conflicts.clear();
    rt.snapshot.checkpoint = None;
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
fn resolve_conflict(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    action: String,
) -> Result<Snapshot, String> {
    sync::resolve_conflict(&state.0, &app, &path, &action)?;
    Ok(state.0.lock().map_err(|e| e.to_string())?.snapshot.clone())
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

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

const TRAY_ID: &str = "nodrive";
const SUMMARY_WIDTH: f64 = 344.0;
const SUMMARY_HEIGHT: f64 = 400.0;

// The toggle item is kept managed so its label can follow the paused state without rebuilding
// the menu, which Windows would not let us swap cheaply.
struct TrayMenu(MenuItem<tauri::Wry>);

// TRAY_TONE remembers what the tray currently shows: 0 running, 1 paused, 2 never applied. The
// one-second worker loop is the only writer, so the shell is touched only when the state flips.
static TRAY_TONE: AtomicU8 = AtomicU8::new(2);

// Windows reports a double click as Click, DoubleClick, Click. The trailing Click would reopen
// the summary the user just replaced with the main window, so it is swallowed for a moment.
static LAST_DOUBLE: Mutex<Option<Instant>> = Mutex::new(None);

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

// show_summary parks the panel above the tray icon. It always shows instead of toggling: the
// panel hides itself when it loses focus, so by the time the click is released a toggle would
// read "hidden" and reopen what the user just dismissed.
fn show_summary(app: &AppHandle, rect: Rect) {
    let Some(window) = app.get_webview_window("summary") else {
        return;
    };
    place_summary(app, &window, rect);
    let _ = window.show();
    let _ = window.set_focus();
}

fn recent_double_click() -> bool {
    LAST_DOUBLE
        .lock()
        .ok()
        .and_then(|slot| *slot)
        .is_some_and(|at| at.elapsed() < Duration::from_millis(600))
}

fn worker(app: AppHandle, shared: Shared) {
    thread::spawn(move || {
        let mut last_run = None;
        let mut generation = 0;
        loop {
            let (running, interval, current_generation, fs_dirty) = shared
                .lock()
                .map(|x| {
                    (
                        x.snapshot.running,
                        x.snapshot.settings.schedule_interval_minutes,
                        x.generation,
                        x.fs_dirty,
                    )
                })
                .unwrap_or((false, 0, generation, false));
            let due = last_run
                .map(|last: std::time::Instant| {
                    last.elapsed()
                        >= Duration::from_secs(if interval == 0 { 5 } else { interval * 60 })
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
    tauri::Builder::default()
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
                            show_summary(app, rect);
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
                .shadow(true)
                .always_on_top(true)
                .skip_taskbar(true)
                .visible(false)
                .build()?;
            let handle = app.handle().clone();
            summary.on_window_event(move |event| {
                if let WindowEvent::Focused(false) = event {
                    hide_summary(&handle);
                }
            });
            if std::env::args().any(|x| x == "--hidden") {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            worker(app.handle().clone(), shared.clone());
            watch::start(shared.clone());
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
            resolve_conflict,
            open_sync_folder,
            open_log
        ])
        .run(tauri::generate_context!())
        .expect("error while running NoDrive");
}

#[cfg(test)]
mod tests {
    use super::gray_rgba;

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
}
