mod audio;
// `pub`: examples/test_inprocess_gui.rs reuses the VST3 processor/GUI code
// in here via `app_lib::plugins::...`.
pub mod plugins;
mod domain;
pub mod core;
mod commands;
mod bootstrap;
mod control;

use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use crate::domain::config::ConfigManager;
use crate::domain::preset::PresetManager;
use tauri::Manager;
use audio::AudioManager;
use plugins::{PluginScanner, PluginInstanceManager};

pub(crate) use core::{app_events, timing};

// Global audio manager
#[derive(Clone)]
pub(crate) struct AppState {
    audio_manager: Arc<AudioManager>,
    vu_meter: Arc<audio::VUMeter>,
    plugin_scanner: Arc<PluginScanner>,
    plugin_manager: Arc<PluginInstanceManager>,
    preset_manager: Arc<PresetManager>,
    config_manager: Arc<ConfigManager>,
    sys_info: Arc<RwLock<sysinfo::System>>,
    /// Autosave-related state.
    autosave: AutosaveState,
    /// Startup/restore-related state (guard, deadlines, etc.).
    startup: StartupState,
}

/// State related to autosave behavior.
#[derive(Clone)]
struct AutosaveState {
    last_hash: Arc<AtomicU64>,
}

/// State related to startup/session restore.
#[derive(Clone)]
struct StartupState {
    vst3_restore_ready: Arc<AtomicBool>,
}

/// Holds dynamic tray state so commands and tray events stay in sync.
pub(crate) struct TrayState {
    mute_item:             tauri::menu::IconMenuItem<tauri::Wry>,
    loopback_item:         tauri::menu::IconMenuItem<tauri::Wry>,
    /// "Re-enable bypassed plugins": in `menu` only while safe mode holds some.
    safe_item:             tauri::menu::IconMenuItem<tauri::Wry>,
    menu:                  tauri::menu::Menu<tauri::Wry>,
    audio_tray_icon:       tauri::image::Image<'static>,
    audio_tray_icon_muted: tauri::image::Image<'static>,
}


// ── Session persistence helpers ─────────────────────────────────────────────

/// Persist current audio config + mute state to session.json.
/// Called after any audio setting change so the next app launch can restore it.
pub(crate) fn save_audio_session_to_disk(state: &AppState) {
    let config = state.audio_manager.get_config();
    let muted  = state.audio_manager.is_muted();
    let loopback_enabled = state.audio_manager.is_loopback_enabled();
    if let Err(e) = state.config_manager.save_session(&config, muted, loopback_enabled) {
        log::warn!("Failed to save audio session: {e}");
    }
}

/// Summary of the startup restore; also returned to the frontend so it can
/// show a restore notification.
#[derive(Clone, serde::Serialize)]
pub struct SessionRestoreResult {
    /// Startup was already over when the page asked: it was reopened from
    /// the tray (or reloaded) rather than watching the app start.
    already_restored: bool,
    audio_restored: bool,
    plugins_restored: usize,
    /// The stream must not be opened yet: a Voicemeeter ASIO Insert driver
    /// needs to finish its own startup first, and VST3 plugins their
    /// warm-up. `core::session::run_startup` opens it after the delay.
    needs_deferred_start: bool,
    /// How long that wait still is (0 when the safe-start window already
    /// passed during plugin loading).
    deferred_start_ms: u64,
}

 

/// `main` calls this first: when the process was started as a plugin-scan
/// helper (`--scan-one <kind> <path>`) it does that one probe and returns
/// true, and the app must exit without starting.
pub fn run_scan_helper_if_requested() -> bool {
    plugins::core::scanner::scan_one_cli(&std::env::args().collect::<Vec<_>>())
}

/// Sandboxed-plugin child (see plugins::sandbox): hosts one plugin and
/// never returns. `false` for a normal app start.
pub fn run_sandbox_child_if_requested() -> bool {
    plugins::sandbox::run_child_if_requested(&std::env::args().collect::<Vec<_>>())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "windows")]
    unsafe {
        // Request 1ms system timer resolution for low-jitter audio & worker threads
        windows_sys::Win32::Media::timeBeginPeriod(1);
    }

    let audio_mgr      = AudioManager::new();
    let vu_meter       = audio_mgr.vu_meter();
    let audio_manager  = Arc::new(audio_mgr);
    let plugin_scanner = Arc::new(PluginScanner::new());
    let plugin_manager = Arc::new(PluginInstanceManager::new());
    let preset_manager = Arc::new(PresetManager::default());
    let config_manager = Arc::new(match ConfigManager::new() {
        Ok(cm) => cm,
        Err(e) => {
            log::error!("Failed to initialize config manager: {}. Using in-memory default.", e);
            ConfigManager::default()
        }
    });
    let sys_info = Arc::new(RwLock::new({
        use sysinfo::{System, RefreshKind, CpuRefreshKind, MemoryRefreshKind};
        let mut s = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything()),
        );
        s.refresh_all();
        s
    }));

    let app_state = AppState {
        audio_manager: Arc::clone(&audio_manager),
        vu_meter: Arc::clone(&vu_meter),
        plugin_scanner: Arc::clone(&plugin_scanner),
        plugin_manager: Arc::clone(&plugin_manager),
        preset_manager: Arc::clone(&preset_manager),
        config_manager: Arc::clone(&config_manager),
        sys_info: Arc::clone(&sys_info),
        autosave: AutosaveState {
            last_hash: Arc::new(AtomicU64::new(0)),
        },
        startup: StartupState {
            vst3_restore_ready: Arc::new(AtomicBool::new(true)),
        },
    };

    audio_manager.set_wasapi_exclusive(config_manager.get_wasapi_exclusive());

    crate::core::autosave::init_autosave_worker(&app_state);

    // Wire the plugin chain into the audio manager.
    // When monitoring is active, the CPAL output callback calls this closure
    // once per block — exactly like LightHost's AudioProcessorGraph routing:
    //   INPUT node → plugin1 → plugin2 → ... → OUTPUT node
    {
        let pm = Arc::clone(&plugin_manager);
        audio_manager.set_process_callback(move |left, right| {
            // Lock-free RCU plugin chain execution: zero lock contention, zero audio dropouts.
            pm.process_chain_stereo(left, right);
        });
    }

    let res = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Second instance launched — bring up the window instead
            bootstrap::window::show_main_window(app, None);
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(app_state)
        .setup(|app| {
            bootstrap::setup(app)?;
            // Isolated plugins' child processes log next to the app's own log.
            if let Ok(dir) = app.path().app_log_dir() {
                plugins::sandbox::set_log_dir(dir);
            }
            control::init(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::audio::start_audio,
            commands::audio::stop_audio,
            commands::audio::get_audio_status,
            commands::audio::list_audio_devices,
            commands::audio::get_audio_config,
            commands::audio::set_output_device,
            commands::audio::set_input_device,
            commands::audio::set_virtual_output_device,
            commands::audio::set_input_channel_offset,
            commands::audio::set_output_channel_offset,
            commands::audio::set_sample_rate,
            commands::audio::set_buffer_size,
            commands::audio::toggle_monitoring,
            commands::audio::set_muted,
            commands::audio::set_loopback,
            commands::audio::get_vu_data,
            commands::audio::get_tempo,
            commands::audio::set_tempo,
            commands::plugin::scan_plugins,
            commands::plugin::load_plugin,
            commands::plugin::remove_plugin,
            commands::plugin::get_plugin_chain,
            commands::plugin::set_plugin_bypass,
            commands::plugin::set_plugin_parameter,
            commands::plugin::reorder_plugin_chain,
            commands::plugin::swap_plugin_chain,
            commands::plugin::rename_plugin,
            commands::config::get_custom_scan_paths,
            commands::config::add_custom_scan_path,
            commands::config::remove_custom_scan_path,
            commands::config::get_minimize_to_tray,
            commands::config::set_minimize_to_tray,
            commands::config::get_tray_border_color,
            commands::config::set_tray_border_color,
            commands::config::get_show_app_on_startup,
            commands::config::set_show_app_on_startup,
            commands::startup::is_startup_enabled,
            commands::startup::toggle_startup,
            commands::plugin::launch_plugin,
            commands::plugin::close_plugins,
            commands::system::get_system_stats,
            commands::plugin::get_plugin_crash_statuses,
            commands::plugin::reset_plugin_crash_protection,
            commands::plugin::get_addon_meters,
            commands::plugin::get_plugin_scope,
            commands::config::get_wasapi_exclusive,
            commands::config::set_wasapi_exclusive,
            commands::config::get_follow_default_device,
            commands::config::set_follow_default_device,
            commands::plugin::get_plugin_parameters,
            commands::plugin::set_plugin_parameter_text,
            commands::plugin::set_plugin_output,
            commands::plugin::list_plugin_presets,
            commands::plugin::save_plugin_preset,
            commands::plugin::load_plugin_preset,
            commands::plugin::rename_plugin_preset,
            commands::plugin::delete_plugin_preset,
            commands::plugin::plugin_ab,
            commands::plugin::import_vstpreset,
            commands::plugin::set_plugin_isolated,
            commands::system::open_external_url,
            commands::session::restore_session,
            commands::session::reenable_safe_bypassed,
            commands::session::get_restore_progress,
            commands::session::claim_startup_notices,
            commands::session::get_startup_crash_warning,
            commands::session::get_unreadable_file_backups,
            commands::session::list_presets,
            commands::session::save_preset,
            commands::session::load_preset,
            commands::session::delete_preset,
            commands::system::check_for_update,
            commands::system::install_update,
            commands::control::get_control_settings,
            commands::control::set_hotkey,
            commands::control::list_midi_inputs,
            commands::control::set_midi_input,
            commands::control::midi_learn,
            commands::control::remove_midi_mapping,
        ])
        .build(tauri::generate_context!())
        .map(|app| {
            // Every exit, including Windows shutdown/logoff (tao answers
            // WM_ENDSESSION by ending the loop, then process::exit) — the
            // tray/window/command quit paths have already run this, and
            // shutdown_for_exit only runs once.
            app.run(|app, event| match event {
                // No code = the last window was destroyed (closed to the
                // tray), not a request to quit: keep running without a UI.
                tauri::RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
                tauri::RunEvent::Ready => core::session::run_startup(app),
                tauri::RunEvent::Exit => commands::system::shutdown_for_exit(app),
                _ => {}
            })
        });

    #[cfg(target_os = "windows")]
    unsafe {
        windows_sys::Win32::Media::timeEndPeriod(1);
    }

    if let Err(e) = res {
        log::error!("Tauri application error: {}", e);
        std::process::exit(1);
    }
}

