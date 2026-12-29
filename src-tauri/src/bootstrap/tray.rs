use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use tauri::image::Image;
use super::window::show_main_window;
use tauri::{include_image, Emitter, Manager};

const TRAY_ID: &str = "main";
const TRAY_TOOLTIP_ACTIVE: &str = "ReLightHost";
const TRAY_TOOLTIP_MUTED: &str = "ReLightHost (Muted)";
const TRAY_MENU_MUTE: &str = "Mute Audio";
const TRAY_MENU_UNMUTE: &str = "Unmute Audio";
const TRAY_MENU_LOOPBACK_ENABLE: &str = "Enable Monitor Output";
const TRAY_MENU_LOOPBACK_DISABLE: &str = "Disable Monitor Output";

/// Icon outline while safe mode holds plugins bypassed (amber), whatever the
/// configured one.
const SAFE_MODE_BORDER: [u8; 3] = [255, 176, 32];
/// Plugins safe mode holds bypassed (see core::session).
static SAFE_COUNT: AtomicUsize = AtomicUsize::new(0);

fn tooltip(muted: bool) -> String {
    let base = if muted { TRAY_TOOLTIP_MUTED } else { TRAY_TOOLTIP_ACTIVE };
    match SAFE_COUNT.load(Ordering::Relaxed) {
        0 => base.to_string(),
        count => format!("{base} — {count} plugin(s) bypassed after an unclean exit"),
    }
}

/// Shows (count > 0) or clears the safe-mode notice: a menu item that
/// re-enables the plugins, the tooltip, and an amber outline on the icon.
pub(crate) fn sync_safe_mode_tray_state(app: &tauri::AppHandle<tauri::Wry>, count: usize) {
    if SAFE_COUNT.swap(count, Ordering::Relaxed) == count {
        return;
    }
    let tray_state = app.state::<crate::TrayState>();
    // Fails when the item isn't in the menu, which is fine.
    let _ = tray_state.menu.remove(&tray_state.safe_item);
    if count > 0 {
        let _ = tray_state.safe_item.set_text(format!("Re-enable {count} Bypassed Plugin(s)"));
        if let Err(error) = tray_state.menu.insert(&tray_state.safe_item, 0) {
            log::warn!("Failed to add the tray re-enable item: {error}");
        }
    }
    let muted = app.state::<crate::AppState>().audio_manager.is_muted();
    refresh_tray_icon(app, muted);
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(tooltip(muted)));
    }
}

/// `#rrggbb` → `[r, g, b]`.
pub(crate) fn parse_hex_color(color: &str) -> Option<[u8; 3]> {
    let hex = color.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

/// Size the taskbar draws tray icons at (16 px at 100% scaling).
fn tray_icon_size() -> usize {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
        // SAFETY: no preconditions; returns 0 on failure.
        (unsafe { GetSystemMetrics(SM_CXSMICON) }).max(16) as usize
    }
    #[cfg(not(target_os = "windows"))]
    32
}

/// `src` shrunk to `size`×`size` with an outline that follows the logo's
/// shape. Drawn at the final size: an outline on the full-size logo would
/// blur away when the taskbar shrinks it.
fn with_border(src: &Image<'_>, [r, g, b]: [u8; 3], size: usize) -> Image<'static> {
    let border = ((size as f32 / 16.0).round() as usize).max(1);
    let inner = size - 2 * border;
    let (sw, sh, rgba) = (src.width() as usize, src.height() as usize, src.rgba());

    // Box-average each target pixel, alpha-premultiplied (0..=1 channels).
    let mut logo = vec![[0f32; 4]; size * size];
    for y in 0..inner {
        let (y0, y1) = (y * sh / inner, ((y + 1) * sh / inner).max(y * sh / inner + 1));
        for x in 0..inner {
            let (x0, x1) = (x * sw / inner, ((x + 1) * sw / inner).max(x * sw / inner + 1));
            let mut sum = [0f32; 4];
            for sy in y0..y1 {
                for p in rgba[(sy * sw + x0) * 4..(sy * sw + x1) * 4].chunks_exact(4) {
                    let a = p[3] as f32 / 255.0;
                    for c in 0..3 {
                        sum[c] += p[c] as f32 / 255.0 * a;
                    }
                    sum[3] += a;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as f32;
            logo[(y + border) * size + x + border] = sum.map(|v| v / n);
        }
    }

    let color = [r, g, b].map(|c| c as f32 / 255.0);
    let reach = border as isize;
    let mut out = Vec::with_capacity(size * size * 4);
    for y in 0..size as isize {
        for x in 0..size as isize {
            // Outline: the strongest logo alpha within `border` px.
            let mut outline = 0f32;
            for dy in -reach..=reach {
                for dx in -reach..=reach {
                    let (nx, ny) = (x + dx, y + dy);
                    if nx < 0 || ny < 0 || nx >= size as isize || ny >= size as isize {
                        continue;
                    }
                    let dist = ((dx * dx + dy * dy) as f32).sqrt();
                    let cover = (border as f32 + 1.0 - dist).clamp(0.0, 1.0);
                    outline = outline.max(logo[ny as usize * size + nx as usize][3] * cover);
                }
            }
            // Logo over outline, back to straight alpha.
            let p = logo[y as usize * size + x as usize];
            let under = outline * (1.0 - p[3]);
            let alpha = p[3] + under;
            for c in 0..3 {
                let v = if alpha > 0.0 { (p[c] + color[c] * under) / alpha } else { 0.0 };
                out.push((v * 255.0).round() as u8);
            }
            out.push((alpha * 255.0).round() as u8);
        }
    }
    Image::new_owned(out, size as u32, size as u32)
}

/// Shows the icon for `muted`, outlined in the configured color.
pub(crate) fn refresh_tray_icon(app: &tauri::AppHandle<tauri::Wry>, muted: bool) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        log::warn!("Tray icon '{TRAY_ID}' was not found while updating its icon");
        return;
    };
    let tray_state = app.state::<crate::TrayState>();
    let logo = if muted { &tray_state.audio_tray_icon_muted } else { &tray_state.audio_tray_icon };
    let border = if SAFE_COUNT.load(Ordering::Relaxed) > 0 {
        Some(SAFE_MODE_BORDER)
    } else {
        app.state::<crate::AppState>().config_manager.get_tray_border_color().as_deref().and_then(parse_hex_color)
    };
    let icon = match border {
        Some(color) => with_border(logo, color, tray_icon_size()),
        None => logo.clone(),
    };
    if let Err(error) = tray.set_icon(Some(icon)) {
        log::warn!("Failed to update tray icon: {error}");
    }
}

/// A left press that hasn't been released yet, and isn't the second half of
/// a double click (Windows reports that press as DoubleClick, not Down).
static PRESSED: AtomicBool = AtomicBool::new(false);
/// Bumped by every click, so a waiting single click can tell it was superseded.
static CLICK_ID: AtomicU32 = AtomicU32::new(0);

/// Toggles mute once the click can no longer become a double click. Waiting
/// matters: toggling right away would open a muted mic for a moment whenever
/// the user double-clicks to open the window.
fn toggle_mute_unless_double_click(app: tauri::AppHandle<tauri::Wry>) {
    let id = CLICK_ID.fetch_add(1, Ordering::SeqCst) + 1;
    #[cfg(target_os = "windows")]
    // SAFETY: no preconditions.
    let wait = unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() };
    #[cfg(not(target_os = "windows"))]
    let wait = 500;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(wait as u64));
        if CLICK_ID.load(Ordering::SeqCst) == id {
            crate::control::run_action(&app, crate::control::Action::ToggleMute);
        }
    });
}

pub(crate) fn sync_audio_tray_state(
    app: &tauri::AppHandle<tauri::Wry>,
    tray_state: &crate::TrayState,
    muted: bool,
) {
    let menu_text = if muted { TRAY_MENU_UNMUTE } else { TRAY_MENU_MUTE };
    if let Err(error) = tray_state.mute_item.set_text(menu_text) {
        log::warn!("Failed to update tray mute label: {error}");
    }
    let mute_icon = if muted {
        include_image!("icons/tray/menu-mute-off.png")
    } else {
        include_image!("icons/tray/menu-mute-on.png")
    };
    if let Err(error) = tray_state.mute_item.set_icon(Some(mute_icon)) {
        log::warn!("Failed to update tray mute icon: {error}");
    }

    refresh_tray_icon(app, muted);
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        if let Err(error) = tray.set_tooltip(Some(tooltip(muted))) {
            log::warn!("Failed to update tray tooltip: {error}");
        }
    }

    if let Err(error) = app.emit("tray-mute-changed", muted) {
        log::warn!("Failed to emit tray mute state change: {error}");
    }
}

/// Sync the "Monitor Output" menu item's label and icon to the actual
/// loopback state. Must be called both after every toggle AND once at
/// startup — the item is otherwise left at its built time default
/// ("Enable...") even when a restored session already has loopback on.
pub(crate) fn sync_loopback_tray_state(tray_state: &crate::TrayState, enabled: bool) {
    let text = if enabled { TRAY_MENU_LOOPBACK_DISABLE } else { TRAY_MENU_LOOPBACK_ENABLE };
    if let Err(error) = tray_state.loopback_item.set_text(text) {
        log::warn!("Failed to update tray loopback label: {error}");
    }
    let icon = if enabled {
        include_image!("icons/tray/menu-loopback-on.png")
    } else {
        include_image!("icons/tray/menu-loopback-off.png")
    };
    if let Err(error) = tray_state.loopback_item.set_icon(Some(icon)) {
        log::warn!("Failed to update tray loopback icon: {error}");
    }
}

pub fn setup_tray(app: &mut tauri::App<tauri::Wry>) -> tauri::Result<()> {
    use tauri::menu::{IconMenuItem, Menu, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let initial_muted = app.state::<crate::AppState>().audio_manager.is_muted();
    let initial_loopback = app.state::<crate::AppState>().audio_manager.is_loopback_enabled();

    let show_item = IconMenuItem::with_id(
        app, "show", "Show ReLightHost", true,
        Some(include_image!("icons/tray/menu-show.png")), None::<&str>,
    )?;
    let mute_item = IconMenuItem::with_id(
        app, "toggle_mute",
        if initial_muted { TRAY_MENU_UNMUTE } else { TRAY_MENU_MUTE }, true,
        Some(if initial_muted {
            include_image!("icons/tray/menu-mute-off.png")
        } else {
            include_image!("icons/tray/menu-mute-on.png")
        }),
        None::<&str>,
    )?;
    let loopback_item = IconMenuItem::with_id(
        app, "toggle_loopback",
        if initial_loopback { TRAY_MENU_LOOPBACK_DISABLE } else { TRAY_MENU_LOOPBACK_ENABLE }, true,
        Some(if initial_loopback {
            include_image!("icons/tray/menu-loopback-on.png")
        } else {
            include_image!("icons/tray/menu-loopback-off.png")
        }),
        None::<&str>,
    )?;
    let reload_item = IconMenuItem::with_id(
        app, "reload_audio", "Reload Audio", true,
        Some(include_image!("icons/tray/menu-reload.png")), None::<&str>,
    )?;
    let audio_item = IconMenuItem::with_id(
        app, "audio_settings", "Audio Settings…", true,
        Some(include_image!("icons/tray/menu-audio-settings.png")), None::<&str>,
    )?;
    let app_item = IconMenuItem::with_id(
        app, "app_settings", "Application Settings…", true,
        Some(include_image!("icons/tray/menu-app-settings.png")), None::<&str>,
    )?;
    let safe_item = IconMenuItem::with_id(
        app, "reenable_plugins", "Re-enable Bypassed Plugins", true,
        Some(include_image!("icons/tray/menu-reload.png")), None::<&str>,
    )?;
    let quit_item = IconMenuItem::with_id(
        app, "quit", "Exit", true,
        Some(include_image!("icons/tray/menu-exit.png")), None::<&str>,
    )?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let sep3 = PredefinedMenuItem::separator(app)?;

    let audio_tray_icon = include_image!("../public/logo.png");
    let audio_tray_icon_muted = include_image!("../public/logo_muted.png");

    let menu = Menu::with_items(
        app,
        &[
            &show_item,
            &sep1,
            &mute_item,
            &loopback_item,
            &reload_item,
            &sep2,
            &audio_item,
            &app_item,
            &sep3,
            &quit_item,
        ],
    )?;

    let tray = TrayIconBuilder::with_id("main")
        .tooltip(TRAY_TOOLTIP_ACTIVE)
        .icon(audio_tray_icon.clone())
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(
            |app: &tauri::AppHandle<tauri::Wry>, event: tauri::menu::MenuEvent| {
                match event.id.as_ref() {
                    "show" => {
                        show_main_window(app, None);
                    }
                    "toggle_mute" => {
                        let state = app.state::<crate::AppState>();
                        let new_muted = !state.audio_manager.is_muted();
                        state.audio_manager.set_muted(new_muted);

                        let tray_state = app.state::<crate::TrayState>();
                        sync_audio_tray_state(app, &tray_state, new_muted);

                        crate::save_audio_session_to_disk(&state);
                    }
                    "toggle_loopback" => {
                        let state = app.state::<crate::AppState>();
                        let manager = &state.audio_manager;
                        let new_enabled = !manager.is_loopback_enabled();
                        let _ = manager.set_loopback(new_enabled);
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.emit("tray-loopback-changed", new_enabled);
                        }
                        let tray_state = app.state::<crate::TrayState>();
                        sync_loopback_tray_state(&tray_state, new_enabled);
                        crate::save_audio_session_to_disk(&state);
                    }
                    "reload_audio" => {
                        // Off the UI thread: restarting an ASIO stream can take a while.
                        let state = app.state::<crate::AppState>().inner().clone();
                        let app = app.clone();
                        crate::core::host_thread::post(move || {
                            let result = crate::commands::audio::reload_audio_on_host(&state);
                            if let Err(e) = &result {
                                log::warn!("Tray audio reload failed: {e}");
                            }
                            let _ = app.emit("tray-audio-reloaded", result.is_ok());
                        });
                    }
                    "reenable_plugins" => {
                        // Un-bypassing is a plugin host thread job.
                        let state = app.state::<crate::AppState>().inner().clone();
                        crate::core::host_thread::post(move || crate::core::session::reenable_safe_bypassed(&state));
                    }
                    "audio_settings" => {
                        show_main_window(app, Some("audio-settings"));
                    }
                    "app_settings" => {
                        show_main_window(app, Some("app-settings"));
                    }
                    "quit" => {
                        crate::commands::system::shutdown_for_exit(app);
                        app.exit(0);
                    }
                    _ => {}
                }
            },
        )
        .on_tray_icon_event(|tray: &tauri::tray::TrayIcon, event: TrayIconEvent| {
            match event {
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Down, .. } => {
                    PRESSED.store(true, Ordering::SeqCst);
                }
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => {
                    if PRESSED.swap(false, Ordering::SeqCst) {
                        toggle_mute_unless_double_click(tray.app_handle().clone());
                    }
                }
                TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
                    PRESSED.store(false, Ordering::SeqCst);
                    CLICK_ID.fetch_add(1, Ordering::SeqCst);
                    show_main_window(tray.app_handle(), None);
                }
                _ => {}
            }
        })
        .build(app)?;
    let _ = tray;

    app.manage(crate::TrayState {
        mute_item,
        loopback_item,
        safe_item,
        menu,
        audio_tray_icon,
        audio_tray_icon_muted,
    });

    // Sync both toggle items to their actual current state — matters when a
    // restored session already has mute/loopback on, not just on manual toggle.
    let tray_state = app.state::<crate::TrayState>();
    sync_audio_tray_state(app.handle(), &tray_state, initial_muted);
    sync_loopback_tray_state(&tray_state, initial_loopback);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colors_parse_strictly() {
        assert_eq!(parse_hex_color("#ff8000"), Some([255, 128, 0]));
        for bad in ["ff8000", "#fff", "#+12345", "#gg0000", ""] {
            assert_eq!(parse_hex_color(bad), None, "{bad}");
        }
    }

    #[test]
    fn border_surrounds_the_logo_and_leaves_the_rest_alone() {
        // 64×64, transparent but for an opaque blue square in the middle.
        let rgba = (0..64 * 64)
            .flat_map(|i| {
                let inside = (16..48).contains(&(i % 64)) && (16..48).contains(&(i / 64));
                if inside { [0, 0, 255, 255] } else { [0; 4] }
            })
            .collect();
        let icon = with_border(&Image::new_owned(rgba, 64, 64), [255, 0, 0], 34);
        let px = |x: usize, y: usize| icon.rgba()[(y * 34 + x) * 4..][..4].to_vec();
        assert_eq!((icon.width(), icon.height()), (34, 34));
        // border 2, inner 30: the square covers 9.5..24.5
        assert_eq!(px(17, 17), [0, 0, 255, 255], "logo keeps its color");
        assert_eq!(px(8, 17), [255, 0, 0, 255], "outline next to the logo");
        assert_eq!(px(0, 0)[3], 0, "far corner stays transparent");
    }

    #[test]
    fn a_logo_touching_the_edge_still_gets_a_full_border() {
        let icon = with_border(&Image::new_owned([0, 0, 255, 255].repeat(64), 8, 8), [255, 0, 0], 16);
        assert_eq!(icon.rgba()[8 * 4..][..4], [255, 0, 0, 255]);
    }
}
