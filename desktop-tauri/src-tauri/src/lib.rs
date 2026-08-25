mod sync;

use std::{process::Command, sync::Arc, thread, time::Duration};
use sync::{Settings, Shared, Snapshot};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent,
};
use winreg::{enums::HKEY_CURRENT_USER, RegKey};

struct AppState(Shared);

#[derive(serde::Serialize)]
struct BuildInfo {
    version: String,
    build: String,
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

fn open(path: &str) -> Result<(), String> {
    Command::new("explorer")
        .arg(path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn set_autostart(enabled: bool) -> Result<(), String> {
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

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn worker(app: AppHandle, shared: Shared) {
    thread::spawn(move || {
        let mut last_run = None;
        let mut generation = 0;
        loop {
            let (running, interval, current_generation) = shared
                .lock()
                .map(|x| {
                    (
                        x.snapshot.running,
                        x.snapshot.settings.schedule_interval_minutes,
                        x.generation,
                    )
                })
                .unwrap_or((false, 0, generation));
            let due = last_run
                .map(|last: std::time::Instant| {
                    last.elapsed()
                        >= Duration::from_secs(if interval == 0 { 5 } else { interval * 60 })
                })
                .unwrap_or(true);
            if running && (due || current_generation != generation) {
                generation = current_generation;
                last_run = Some(std::time::Instant::now());
                if let Err(error) = sync::reconcile(&shared, &app) {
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
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let shared = Arc::new(std::sync::Mutex::new(sync::load()));
    tauri::Builder::default()
        .manage(AppState(shared.clone()))
        .setup(move |app| {
            let show_item = MenuItem::with_id(app, "show", "Open NoDrive", true, None::<&str>)?;
            let pause_item =
                MenuItem::with_id(app, "toggle", "Pause / Resume", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &pause_item, &quit_item])?;
            TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("NoDrive")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show(app),
                    "toggle" => {
                        let state = app.state::<AppState>();
                        let _ = toggle_sync(app.clone(), state);
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show(tray.app_handle());
                    }
                })
                .build(app)?;
            if std::env::args().any(|x| x == "--hidden") {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            worker(app.handle().clone(), shared.clone());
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
            retry_sync,
            clear_activity,
            reset_client,
            build_info,
            open_sync_folder,
            open_log
        ])
        .run(tauri::generate_context!())
        .expect("error while running NoDrive");
}
