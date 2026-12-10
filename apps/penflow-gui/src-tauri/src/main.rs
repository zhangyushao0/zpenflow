// `windows_subsystem = "windows"` hides the spawned console on release
// builds. Debug builds keep the console attached so server logs are
// visible while developing.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod os;
mod retry;
mod service;
mod settings;
mod single_instance;

use std::sync::{Arc, RwLock};

use tauri::{
    menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, WindowEvent,
};

use crate::service::{Service, ServiceState};
use crate::settings::{Settings, SharedSettings};

/// Ask NVIDIA's Optimus driver to run Penflow on the dedicated GPU of a
/// two-GPU laptop. There the virtual display is on the NVIDIA adapter, so
/// that's where we capture and encode, but NVIDIA's encoder MFT can't be
/// created (0x8000FFFF, or it isn't even listed) from a process Windows put
/// on the integrated GPU, its default for an ordinary app: the tablet got
/// no picture. Measured on an Iris Xe + RTX 2050 laptop. Mirroring the
/// laptop panel still works: duplication is refused for a process on the
/// dedicated GPU, and capture falls back to Windows.Graphics.Capture on the
/// integrated GPU (penflow-core's `Capturer`). Exported by build.rs.
#[no_mangle]
#[used]
pub static NvOptimusEnablement: u32 = 1;
/// The same request for AMD switchable graphics.
#[no_mangle]
#[used]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

struct AppState {
    settings: SharedSettings,
    service: Arc<Service>,
}

#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Settings {
    state.settings.read().expect("settings poisoned").clone()
}

/// The tray menu's items, kept to relabel them when the language changes.
struct TrayItems {
    show: tauri::menu::MenuItem<tauri::Wry>,
    quit: tauri::menu::MenuItem<tauri::Wry>,
}

/// Tray menu labels: (show, quit).
fn tray_labels(chinese: bool) -> (&'static str, &'static str) {
    if chinese {
        ("显示 Penflow", "退出 Penflow")
    } else {
        ("Show Penflow", "Quit Penflow")
    }
}

/// Whether Windows' display language is Chinese (for `language: system`).
#[tauri::command]
fn system_language_is_chinese() -> bool {
    settings::system_language_is_chinese()
}

/// Open %APPDATA%\Penflow\logs in Explorer.
#[tauri::command]
fn open_log_folder() -> Result<(), String> {
    let dir = penflow_server::logfile::default_dir().ok_or("APPDATA is not set")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::process::Command::new("explorer.exe")
        .arg(&dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Runs off the UI thread: creating or deleting the admin task can wait
/// on a UAC prompt. The OS side effects go first, so a failure (UAC
/// declined) leaves the saved settings matching what the OS does.
#[tauri::command]
async fn save_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    new: Settings,
) -> Result<(), String> {
    settings::validate(&new)?;
    let saved = new.clone();
    tokio::task::spawn_blocking(move || {
        apply_os_settings(&saved)?;
        settings::save(&saved).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("join error: {e}"))??;

    let old_language = state.settings.read().expect("settings poisoned").language;
    *state.settings.write().expect("settings poisoned") = new.clone();
    if new.language != old_language {
        if let Some(items) = app.try_state::<TrayItems>() {
            let (show, quit) = tray_labels(new.language.is_chinese());
            let _ = items.show.set_text(show);
            let _ = items.quit.set_text(quit);
        }
    }
    Ok(())
}

/// Apply the settings that live in the OS rather than in the settings
/// file. The others (bitrate, fps, bindings) take effect on the next
/// session.
fn apply_os_settings(new: &Settings) -> Result<(), String> {
    // The (run_as_admin × autostart) matrix:
    //
    //   run_as_admin | autostart || HKCU Run | Scheduled task (RL=HIGHEST)
    //   -------------+-----------++---------+----------------------------
    //   false        | false     || none    | absent
    //   false        | true      || present | absent
    //   true         | false     || none    | present (no logon trigger)
    //   true         | true      || none    | present (ONLOGON trigger)
    //
    // The scheduled task variant is what makes "no UAC on subsequent
    // launches" possible: HIGHEST run-level tasks bypass the consent
    // dialog when triggered. Cost: one UAC at task-create time.
    //
    // Outside Program Files (portable copy, dev build) there is no task:
    // run_as_admin then elevates through UAC on each launch, and
    // autostart uses the Run key.
    let task_allowed = os::admin_task_allowed();
    if uses_admin_task(new, task_allowed) {
        // Drop any HKCU Run autostart — the task replaces it. Doing
        // this first means a failure to set up the task leaves the
        // user without a duplicate launcher.
        os::set_autostart(false).map_err(|e| format!("autostart cleanup failed: {e}"))?;
        os::create_admin_task(new.autostart)
            .map_err(|e| format!("admin task create failed: {e}"))?;
    } else {
        // Tear down any leftover scheduled task (one UAC if currently
        // unelevated and the task exists; no-op if absent).
        os::delete_admin_task().map_err(|e| format!("admin task delete failed: {e}"))?;
        os::set_autostart(wants_run_key(new, task_allowed))
            .map_err(|e| format!("autostart toggle failed: {e}"))?;
    }

    // The bundled VDD reads its settings file on its next enable, so a
    // saved resolution takes effect on the next tablet connection.
    if matches!(penflow_server::VddController::detect(), Ok(Some(_))) {
        settings::write_installed_vdd_settings(new)
            .map_err(|e| format!("VDD settings write failed: {e}"))?;
    }
    Ok(())
}

#[tauri::command]
async fn get_status(state: tauri::State<'_, AppState>) -> Result<ServiceState, String> {
    Ok(state.service.current_state().await)
}

#[tauri::command]
async fn start_service(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.service.start().await;
    Ok(())
}

#[tauri::command]
async fn stop_service(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.service.stop().await;
    Ok(())
}

#[tauri::command]
fn is_elevated() -> bool {
    os::is_elevated()
}

/// Returns true if a Virtual Display Driver is currently installed and
/// detectable by SetupAPI. The GUI uses this to decide whether to show
/// the "Install VDD" banner.
#[tauri::command]
async fn is_vdd_installed() -> bool {
    tokio::task::spawn_blocking(|| matches!(penflow_server::VddController::detect(), Ok(Some(_))))
        .await
        .unwrap_or(false)
}

/// Whether Penflow's VMulti virtual HID digitizer is installed and
/// reachable. The MSI installer's `PenflowInstallVmulti` custom action
/// ships this driver at install time; this probe lets the GUI surface a
/// "driver missing" banner + "Install" button when that action failed, or
/// when another tablet driver's VMulti took its place
/// ([`vmulti_other_driver`]).
#[tauri::command]
async fn is_vmulti_installed() -> bool {
    use penflow_core::inject::vmulti::{VMultiPen, VMultiPresence};
    // `presence` writes nothing, so this can run during a session.
    tokio::task::spawn_blocking(|| VMultiPen::presence() == VMultiPresence::Penflow)
        .await
        .unwrap_or(false)
}

/// The hardware ID of another tablet driver's VMulti device (Huion /
/// Gaomon), when only that one is installed. It shares the service name
/// and file name with Penflow's, so installing Penflow's replaces it: the
/// GUI explains that instead of only offering the install.
#[tauri::command]
async fn vmulti_other_driver() -> Option<String> {
    use penflow_core::inject::vmulti::{VMultiPen, VMultiPresence};
    tokio::task::spawn_blocking(|| match VMultiPen::presence() {
        VMultiPresence::Other(id) => Some(id),
        _ => None,
    })
    .await
    .unwrap_or(None)
}

/// Manually (re-)install the bundled VMulti driver with an elevated
/// devcon: `install` when there is no device node, `update` when there
/// is one. Triggers one UAC prompt. Ok(()) iff devcon exits 0.
#[tauri::command]
async fn install_vmulti(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    let resource_dir = app
        .path()
        .resource_dir()
        .map_err(|e| format!("resource_dir: {e}"))?;
    let devcon = resource_dir.join("vmulti").join("devcon.exe");
    let inf = resource_dir.join("vmulti").join("vmulti.inf");
    if !devcon.exists() || !inf.exists() {
        return Err(format!(
            "bundled VMulti files not found at {} / {} — was installer/vmulti-driver populated before tauri build (fetch-vmulti.ps1)?",
            devcon.display(),
            inf.display()
        ));
    }
    let code = tokio::task::spawn_blocking(move || {
        // `install` always creates a new device node, so with one already
        // there (driver broken or stopped) it would add a second pen.
        // `update` reinstalls the driver on the existing node instead.
        let verb = match os::vmulti_node_exists(&devcon) {
            Ok(true) => "update",
            Ok(false) => "install",
            Err(e) => return Err(format!("devcon find: {e}")),
        };
        let params = format!(r#"{verb} "{}" pentablet\hid"#, inf.display());
        eprintln!("[gui] VMulti: devcon {params}");
        os::run_elevated_wait(&devcon, &params)
            .map(|code| (verb, code))
            .map_err(|e| format!("run_elevated_wait: {e}"))
    })
    .await
    .map_err(|e| format!("join error: {e}"))??;
    match code {
        (_, 0) => Ok(()),
        (verb, code) => Err(format!("devcon {verb} exited {code}")),
    }
}

/// Install the bundled VDD driver via the elevated pnputil helper.
/// Returns Ok(()) when pnputil completes successfully.
#[tauri::command]
async fn install_vdd(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    use tauri::Manager;
    let resource_dir = app
        .path()
        .resource_dir()
        .map_err(|e| format!("resource_dir: {e}"))?;
    let inf = resource_dir.join("vdd").join("MttVDD.inf");
    if !inf.exists() {
        return Err(format!(
            "bundled VDD driver not found at {} — was the installer/vdd-driver folder populated before tauri build?",
            inf.display()
        ));
    }
    // Run the install on a blocking thread so the elevated helper can
    // block on UAC + pnputil without freezing the tokio runtime.
    let inf_clone = inf.clone();
    tokio::task::spawn_blocking(move || penflow_server::install_driver(&inf_clone))
        .await
        .map_err(|e| format!("join error: {e}"))?
        .map_err(|e| format!("install_driver: {e}"))?;

    // After install, write the GUI-selected VDD settings over the driver's
    // default install location so the next enable publishes the requested
    // resolution.
    let s = state.settings.read().expect("settings poisoned").clone();
    settings::write_installed_vdd_settings(&s)
        .map_err(|e| format!("VDD settings write failed: {e}"))?;
    Ok(())
}

/// Whether the HKCU Run entry should exist: for autostart, unless the
/// admin scheduled task's logon trigger starts Penflow instead. See the
/// table in `save_settings`.
fn wants_run_key(s: &Settings, task_allowed: bool) -> bool {
    s.autostart && !uses_admin_task(s, task_allowed)
}

/// Whether "run as administrator" is served by the no-UAC scheduled
/// task. The task runs Penflow's exe elevated on demand, so it is only
/// safe when that exe can't be swapped by a normal user process
/// (`os::admin_task_allowed`); otherwise every launch elevates through
/// a UAC prompt instead.
fn uses_admin_task(s: &Settings, task_allowed: bool) -> bool {
    s.run_as_admin && task_allowed
}
/// Restore + focus the main window after a tray click or the "Show"
/// menu item. Handles the un-minimized + hidden combo (clicking X
/// hides; if the user had also minimized first the window is both
/// minimized AND hidden).
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[tauri::command]
fn relaunch_as_admin(app: tauri::AppHandle) -> Result<(), String> {
    // Same hand-off ladder as startup: prefer the no-UAC scheduled
    // task if it exists, fall back to ShellExecuteW(runas) only when
    // the task isn't there. This way, after the first time the user
    // enables run_as_admin (which creates the task and burns one UAC
    // for that creation), every subsequent admin re-launch — settings
    // edits, fresh launches — costs zero prompts.
    if os::has_admin_task() {
        if let Err(e) = os::run_admin_task() {
            eprintln!("[gui] schtasks /Run failed: {e}; falling back to UAC");
            os::relaunch_elevated().map_err(|e| e.to_string())?;
        }
    } else {
        os::relaunch_elevated().map_err(|e| e.to_string())?;
    }
    // Schedule the current process to exit so the elevated copy takes
    // over. Give Tauri a tick to flush the command response first.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        app.exit(0);
    });
    Ok(())
}

/// True if any virtual-display-driver monitor is currently attached
/// to the desktop. Used at GUI startup to detect a leaked VDD from a
/// prior abnormally-terminated Penflow process or a fresh MSI install.
fn vdd_currently_attached() -> bool {
    penflow_core::Engine::list_monitors()
        .map(|ms| ms.iter().any(|m| m.attached_to_desktop && m.looks_virtual))
        .unwrap_or(false)
}

fn main() -> std::process::ExitCode {
    // VDD helper sub-mode: when `VddController::enable()` re-launches us
    // elevated via `ShellExecuteW("runas", current_exe, "--vdd-helper
    // enable <instance>")`, we must do the device-toggle and exit — NOT
    // spawn a second Tauri window. Same dispatch trick that
    // `run_session.exe` uses.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(|s| s.as_str()) == Some("--vdd-helper") {
        return penflow_server::vdd::helper_main(&argv[1..]);
    }

    // One GUI per session, decided before anything with side effects: a
    // second launch must not rotate the running copy's log file or touch
    // the autostart entry. It shows the running copy's window and exits.
    // A launch that finds the guard taken waits a few seconds first: the
    // admin hand-off below starts the elevated copy and then exits, which
    // releases the guard to it.
    #[cfg(windows)]
    let instance: &'static single_instance::Guard = match single_instance::acquire(
        &single_instance::Names::for_app("Penflow"),
        std::time::Duration::from_secs(5),
    ) {
        single_instance::Outcome::First(g) => Box::leak(Box::new(g)),
        single_instance::Outcome::AlreadyRunning => return std::process::ExitCode::SUCCESS,
    };

    // Release builds have no console: send every eprintln! diagnostic
    // (engine, session, transport) to %APPDATA%\Penflow\logs\penflow.log,
    // keeping the previous 5 runs. Debug builds keep the console.
    #[cfg(not(debug_assertions))]
    if let Some(dir) = penflow_server::logfile::default_dir() {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let header = format!(
            "Penflow {} (pid {}, started at unix {started})",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        );
        let _ = penflow_server::logfile::redirect_stderr(&dir, 5, &header);
        eprintln!("[gui] {}", penflow_core::sysinfo::summary());
    }

    let initial_settings = settings::load();

    // Sync the autostart registry entry with the saved setting on every
    // launch so manual edits to the Run key don't drift out of band. Same
    // rule as save_settings: with run_as_admin the scheduled task does the
    // logon start, and a Run entry as well meant two launches per logon.
    let task_allowed = os::admin_task_allowed();
    if let Err(e) = os::set_autostart(wants_run_key(&initial_settings, task_allowed)) {
        eprintln!("[gui] autostart sync failed: {e}");
    }

    // Hand off to elevated copy if the user asked for admin and we
    // aren't already there. Skip for the elevated copy itself.
    //
    // Prefer the scheduled-task path: if a Penflow task with RL=HIGHEST
    // exists (created the first time the user toggled run_as_admin),
    // `schtasks /Run` launches an elevated copy WITHOUT a UAC prompt.
    // Fall back to ShellExecuteW(runas) — which DOES prompt — only
    // when no task is registered yet (e.g. fresh install where the
    // user enabled run_as_admin but the task creation hasn't happened
    // yet, or task got deleted out-of-band).
    if initial_settings.run_as_admin && !os::is_elevated() {
        let mut handed_off = false;
        if task_allowed && os::has_admin_task() {
            match os::run_admin_task() {
                Ok(()) => {
                    eprintln!("[gui] handed off via scheduled task (no UAC)");
                    handed_off = true;
                }
                Err(e) => {
                    eprintln!("[gui] schtasks /Run failed: {e}; falling back to UAC path");
                }
            }
        }
        if !handed_off {
            match os::relaunch_elevated() {
                Ok(()) => {
                    eprintln!("[gui] handed off to elevated copy via UAC");
                    handed_off = true;
                }
                Err(e) => {
                    eprintln!("[gui] elevated re-launch failed (continuing unelevated): {e}");
                }
            }
        }
        if handed_off {
            std::process::exit(0);
        }
    }

    // Running elevated with run_as_admin on: re-register the scheduled task
    // from the current definition (no UAC needed when elevated). Tasks
    // created by older versions kept Task Scheduler's defaults, which stop
    // Penflow on battery and after 72 hours; this updates them in place.
    //
    // Outside Program Files, remove a task instead: it would run an exe
    // any normal process can replace, i.e. elevation without a prompt.
    if os::is_elevated() {
        if uses_admin_task(&initial_settings, task_allowed) {
            if let Err(e) = os::create_admin_task(initial_settings.autostart) {
                eprintln!("[gui] refreshing the admin task failed: {e}");
            }
        } else if initial_settings.run_as_admin {
            if let Err(e) = os::delete_admin_task() {
                eprintln!("[gui] removing the admin task failed: {e}");
            }
        }
    }

    // Crash-recovery: if a previous Penflow instance died abnormally
    // (Task Manager kill, BSOD, panic before Drop ran) or the MSI
    // installer left VDD in its install-time enabled state, the device
    // is currently attached to the desktop without anything in user-
    // space holding it. The session-end disable never ran, the
    // persistent CONFIGFLAG_DISABLED was never written, and Windows
    // re-enumerated VDD enabled at boot — issue #22. Catch it here
    // before the GUI even renders, so the first session starts from a
    // clean off-state. Costs one UAC if leftover is real; silent
    // otherwise (no VDD installed, or already disabled).
    if let Ok(Some(mut ctrl)) = penflow_server::VddController::detect() {
        if vdd_currently_attached() {
            eprintln!(
                "[gui] startup: VDD attached without Penflow holding it; disabling for clean state"
            );
            match ctrl.disable() {
                Ok(()) => eprintln!("[gui] startup VDD disable OK"),
                Err(e) => {
                    eprintln!("[gui] startup VDD disable failed: {e} (continuing)");
                }
            }
        }
    }

    let settings: SharedSettings = Arc::new(RwLock::new(initial_settings));
    let service = Arc::new(Service::new(Arc::clone(&settings)));

    let app = tauri::Builder::default()
        .manage(AppState {
            settings: Arc::clone(&settings),
            service: Arc::clone(&service),
        })
        .setup({
            let service = Arc::clone(&service);
            let settings = Arc::clone(&settings);
            move |app| {
                // Apply Win11 Mica to the main window. Falls back silently
                // on Win10 or older where Mica isn't supported (apply_mica
                // returns Err but it's not fatal).
                #[cfg(target_os = "windows")]
                if let Some(window) = app.get_webview_window("main") {
                    match window_vibrancy::apply_mica(&window, Some(true)) {
                        Ok(()) => eprintln!("[gui] Win11 Mica applied"),
                        Err(e) => eprintln!("[gui] Mica unavailable ({e}); window will be opaque"),
                    }
                }

                // Close-to-tray: clicking the window's X must hide the
                // window, not exit the process. Otherwise the background
                // service dies the moment the user closes the settings
                // panel — exactly the bug the user hit. Only the tray's
                // explicit Quit menu (or app.exit) actually shuts down.
                if let Some(window) = app.get_webview_window("main") {
                    let w = window.clone();
                    window.on_window_event(move |event| {
                        if let WindowEvent::CloseRequested { api, .. } = event {
                            api.prevent_close();
                            let _ = w.hide();
                        }
                    });
                }

                // System tray. Left-click toggles window visibility;
                // menu has explicit "Show" + "Quit". Quit exits the app
                // which fires RunEvent::ExitRequested → svc.stop().
                let chinese = settings
                    .read()
                    .expect("settings poisoned")
                    .language
                    .is_chinese();
                let (show_label, quit_label) = tray_labels(chinese);
                let tray_show = MenuItemBuilder::with_id("show", show_label).build(app)?;
                let tray_separator = PredefinedMenuItem::separator(app)?;
                let tray_quit = MenuItemBuilder::with_id("quit", quit_label).build(app)?;
                app.manage(TrayItems {
                    show: tray_show.clone(),
                    quit: tray_quit.clone(),
                });
                let tray_menu = MenuBuilder::new(app)
                    .items(&[&tray_show, &tray_separator, &tray_quit])
                    .build()?;

                let app_handle_menu = app.handle().clone();
                let app_handle_click = app.handle().clone();
                let _tray = TrayIconBuilder::with_id("penflow-tray")
                    .icon(app.default_window_icon().cloned().unwrap())
                    .tooltip("Penflow")
                    .menu(&tray_menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(move |_tray, event| match event.id().as_ref() {
                        "show" => show_main_window(&app_handle_menu),
                        "quit" => app_handle_menu.exit(0),
                        _ => {}
                    })
                    .on_tray_icon_event(move |_tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            if let Some(w) = app_handle_click.get_webview_window("main") {
                                if w.is_visible().unwrap_or(false) {
                                    let _ = w.hide();
                                } else {
                                    show_main_window(&app_handle_click);
                                }
                            }
                        }
                    })
                    .build(app)?;

                // Another launch asks us to come to the front.
                #[cfg(windows)]
                {
                    let handle = app.handle().clone();
                    single_instance::listen(instance, move || {
                        let h = handle.clone();
                        let _ = handle.run_on_main_thread(move || show_main_window(&h));
                    });
                }

                // Auto-start the service on launch.
                let svc = Arc::clone(&service);
                tauri::async_runtime::spawn(async move {
                    svc.start().await;
                });

                // Forward every state transition as a window event.
                let svc_for_pump = Arc::clone(&service);
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut rx = svc_for_pump.subscribe();
                    while let Ok(state) = rx.recv().await {
                        let _ = app_handle.emit("service-state", state);
                    }
                });
                Ok(())
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            get_status,
            start_service,
            stop_service,
            is_elevated,
            relaunch_as_admin,
            is_vdd_installed,
            install_vdd,
            is_vmulti_installed,
            vmulti_other_driver,
            install_vmulti,
            system_language_is_chinese,
            open_log_folder,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build Penflow GUI");

    let cleanup_service = Arc::clone(&service);
    app.run(move |_app_handle, event| match event {
        tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
            // Stop the service synchronously before exit so the
            // VddController inside the running session gets dropped on
            // a live tokio runtime — its Drop impl spawns the elevated
            // helper that disables the virtual display device. Skipping
            // this leaves the virtual monitor attached to the desktop
            // until the next `enable + disable` cycle.
            let svc = Arc::clone(&cleanup_service);
            tauri::async_runtime::block_on(async move {
                svc.stop().await;
            });
        }
        _ => {}
    });

    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod autostart_tests {
    use super::*;

    #[test]
    fn run_key_only_without_admin_task() {
        let mut s = Settings::default();
        for (autostart, admin, task_allowed, want) in [
            (false, false, true, false),
            (true, false, true, true),
            (false, true, true, false),
            (true, true, true, false),
            // Not under Program Files: no task, so autostart needs the Run
            // key (and the launch then elevates through UAC).
            (true, true, false, true),
            (false, true, false, false),
        ] {
            s.autostart = autostart;
            s.run_as_admin = admin;
            assert_eq!(
                wants_run_key(&s, task_allowed),
                want,
                "autostart={autostart} admin={admin} task_allowed={task_allowed}"
            );
        }
    }
}
