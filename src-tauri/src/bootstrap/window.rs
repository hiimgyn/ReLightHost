use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow};

use crate::domain::config::WindowPlacement;

const LABEL: &str = "main";

/// How long a window stays hidden before it is destroyed. Lets multi-step
/// UI work finish first (e.g. "reload device" stops the stream, then starts
/// it again from JS), and makes a quick reopen instant.
const DESTROY_DELAY: Duration = Duration::from_secs(10);

/// Bumped by every show/hide, so a pending destroy can tell it is outdated.
static VISIBILITY_ID: AtomicU32 = AtomicU32::new(0);

/// Serializes creating and destroying the window. Never taken on the UI
/// thread, which both of those wait for.
static WINDOW_LOCK: Mutex<()> = Mutex::new(());

/// The window is created here, not by Tauri (`"create": false` in
/// tauri.conf.json). Started in the tray there is none — and no WebView2 —
/// until it is asked for: startup runs in the backend
/// (core::session::run_startup).
pub fn setup_main_window(app: &mut tauri::App<tauri::Wry>) -> tauri::Result<()> {
    if !std::env::args().any(|arg| arg == "--start-hidden") {
        match create_with_retry(app.handle(), None) {
            Ok(window) => {
                let _ = window.show();
            }
            // Audio and the tray still work; the tray can try again.
            Err(e) => log::error!("Failed to create the main window: {e}"),
        }
    }
    Ok(())
}

/// Shows the main window, recreating it if it was destroyed into the tray.
/// `panel` ("audio-settings" / "app-settings") also opens that dialog.
///
/// Runs on its own thread: building a webview from an event handler on the
/// UI thread deadlocks on Windows (tauri-apps/wry#583).
pub(crate) fn show_main_window(app: &AppHandle, panel: Option<&'static str>) {
    VISIBILITY_ID.fetch_add(1, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        let _lock = WINDOW_LOCK.lock();
        let window = match app.get_webview_window(LABEL) {
            Some(window) => {
                if let Some(panel) = panel {
                    let _ = window.emit(&format!("tray-open-{panel}"), ());
                }
                window
            }
            None => match create_with_retry(&app, panel) {
                Ok(window) => window,
                Err(e) => {
                    log::error!("Failed to create the main window: {e}");
                    return;
                }
            },
        };
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.emit("rh:window-visibility", true);
    });
}

/// Hotkey/MIDI "toggle window".
pub(crate) fn toggle_main_window(app: &AppHandle) {
    match app.get_webview_window(LABEL) {
        Some(w) if w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false) => close_to_tray(&w),
        _ => show_main_window(app, None),
    }
}

/// Remembers where the window is (in config.json), for the next time it is
/// created — in this run or the next. Skips a hidden window (saved when it
/// was hidden) and a minimized one (it reports a parked off-screen position).
pub(crate) fn save_placement(app: &AppHandle) {
    let Some(window) = app.get_webview_window(LABEL) else { return };
    if !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
        return;
    }
    if let (Ok(position), Ok(size)) = (window.outer_position(), window.inner_size()) {
        let placement = WindowPlacement {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
            maximized: window.is_maximized().unwrap_or(false),
        };
        if let Err(e) = app.state::<crate::AppState>().config_manager.set_window_placement(placement) {
            log::warn!("Failed to save the window placement: {e}");
        }
    }
}

/// Hides the window at once, then frees it (see `destroy_if_still_hidden`).
fn close_to_tray(window: &WebviewWindow) {
    save_placement(window.app_handle());
    hide(window);
    destroy_if_still_hidden(window.app_handle());
}

/// After `DESTROY_DELAY`, destroys the window if it stayed hidden, which ends
/// its WebView2 processes. Audio, plugins, tray and hotkeys all live in this
/// process and carry on.
fn destroy_if_still_hidden(app: &AppHandle) {
    let id = VISIBILITY_ID.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(DESTROY_DELAY);
        let _lock = WINDOW_LOCK.lock();
        if VISIBILITY_ID.load(Ordering::SeqCst) != id {
            return;
        }
        let Some(window) = app.get_webview_window(LABEL) else { return };
        if window.is_visible().unwrap_or(true) {
            return;
        }
        if let Err(e) = window.destroy() {
            log::warn!("Failed to destroy the hidden main window: {e}");
            return;
        }
        // `destroy` is only queued: wait it out while holding the lock, so a
        // concurrent show can't pick up the dying window.
        for _ in 0..100 {
            if app.get_webview_window(LABEL).is_none() {
                log::info!("Main window destroyed while in the tray");
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        log::warn!("The main window is still there 2 s after destroying it");
    });
}

fn hide(window: &WebviewWindow) {
    let _ = window.emit("rh:window-visibility", false);
    let _ = window.hide();
}

/// WebView2 refuses to start ("resource is in use") while the previous
/// window's browser process is still exiting, so keep trying for a moment.
fn create_with_retry(app: &AppHandle, panel: Option<&str>) -> tauri::Result<WebviewWindow> {
    for _ in 0..10 {
        match create(app, panel) {
            Ok(window) => return Ok(window),
            Err(e) => log::warn!("Creating the main window failed, retrying: {e}"),
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    create(app, panel)
}

fn create(app: &AppHandle, panel: Option<&str>) -> tauri::Result<WebviewWindow> {
    let mut config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == LABEL)
        .cloned()
        .ok_or(tauri::Error::WindowNotFound)?;
    // Shown by the caller once it is in place.
    config.visible = false;
    if let Some(panel) = panel {
        // The page isn't listening for events yet; Header.tsx reads the hash.
        config.url = WebviewUrl::App(format!("index.html#{panel}").into());
    }
    let window = tauri::WebviewWindowBuilder::from_config(app, &config)?.build()?;
    attach_events(&window);
    place_default(&window);
    if let Some(last) = app.state::<crate::AppState>().config_manager.get_window_placement() {
        restore_placement(&window, last);
    }
    log::info!("Main window created");
    Ok(window)
}

fn restore_placement(window: &WebviewWindow, last: WindowPlacement) {
    // The monitor it was on may be gone: keep the default placement then.
    let title_bar_x = last.x as f64 + last.width as f64 / 2.0;
    let title_bar_y = last.y as f64 + 16.0;
    if !matches!(window.monitor_from_point(title_bar_x, title_bar_y), Ok(Some(_))) {
        return;
    }
    // Position first: moving to a monitor with another DPI rescales the window.
    let _ = window.set_position(PhysicalPosition::new(last.x, last.y));
    if last.maximized {
        // Keeps the default size, centered, for when it is un-maximized.
        let _ = window.center();
        let _ = window.maximize();
    } else {
        let _ = window.set_size(PhysicalSize::new(last.width, last.height));
    }
}

fn attach_events(window: &WebviewWindow) {
    let app_handle = window.app_handle().clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            let state = app_handle.state::<crate::AppState>();
            if state.config_manager.get_minimize_to_tray() {
                if let Some(w) = app_handle.get_webview_window(LABEL) {
                    close_to_tray(&w);
                }
            } else {
                crate::commands::system::shutdown_for_exit(&app_handle);
                app_handle.exit(0);
            }
        }
        tauri::WindowEvent::Resized(size) => {
            if let Some(w) = app_handle.get_webview_window(LABEL) {
                let is_min = size.width == 0 && size.height == 0;
                if is_min {
                    let _ = w.emit("rh:window-visibility", false);
                } else if w.is_visible().unwrap_or(false) {
                    let _ = w.emit("rh:window-visibility", true);
                }
            }
        }
        _ => {}
    });
}

/// Sizes the window to the primary monitor and centers it.
fn place_default(window: &WebviewWindow) {
    const RATIO: f64 = 860.0 / 560.0;
    // Matches the hard floor in tauri.conf.json (minWidth/minHeight) — kept
    // in sync here too so this computation's own floor never disagrees with
    // the OS-enforced one.
    // Fits a 1280×720 logical desktop (1080p at 150 %, 1366×768 laptops)
    // with the taskbar showing.
    const MIN_W: f64 = 1024.0;
    const MIN_H: f64 = 640.0;

    let Ok(Some(monitor)) = window.primary_monitor() else { return };
    let scale: f64 = monitor.scale_factor();
    let logical_w = monitor.size().width as f64 / scale;
    let logical_h = monitor.size().height as f64 / scale;

    let from_w = (logical_w * 0.65).round();
    let from_h = (from_w / RATIO).round();
    let (mut win_w, mut win_h): (f64, f64) = if from_h <= logical_h * 0.9 {
        (from_w, from_h)
    } else {
        let h = (logical_h * 0.9).round();
        ((h * RATIO).round(), h)
    };

    // Never larger than the screen (the OS minimum still wins on a
    // screen smaller than MIN_W × MIN_H).
    win_w = win_w.max(MIN_W).min(logical_w);
    win_h = win_h.max(MIN_H).min(logical_h);

    let _ = window.set_size(tauri::LogicalSize::new(win_w, win_h));
    // Re-center explicitly: resizing after creation keeps the
    // window's top-left corner fixed on most platforms, so the
    // `center: true` config alone (which only applies at the
    // original size) would drift off-center once this runs.
    let _ = window.center();
}
