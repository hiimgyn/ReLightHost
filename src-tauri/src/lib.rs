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
use tauri::{Emitter, Manager};
use audio::AudioManager;
use plugins::{PluginScanner, PluginInstanceManager};

pub(crate) use core::{app_events, session, timing};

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
    session_restored: Arc<AtomicBool>,
    vst3_restore_ready: Arc<AtomicBool>,
}

/// Holds dynamic tray state so commands and tray events stay in sync.
pub(crate) struct TrayState {
    mute_item:             tauri::menu::IconMenuItem<tauri::Wry>,
    loopback_item:         tauri::menu::IconMenuItem<tauri::Wry>,
    audio_tray_icon:       tauri::image::Image<'static>,
    audio_tray_icon_muted: tauri::image::Image<'static>,
}

pub(crate) use crate::session::restore_session_impl;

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

/// Summary returned to the frontend so it can show a restore notification.
#[derive(serde::Serialize)]
pub struct SessionRestoreResult {
    audio_restored: bool,
    plugins_restored: usize,
    /// True when the output device is a Voicemeeter ASIO Insert driver.
    /// Voicemeeter needs to finish its own startup before our ASIO stream
    /// connects — the frontend schedules `toggle_monitoring(true)` after a
    /// delay rather than doing it here; that command runs on the
    /// COM-initialized plugin host thread (raw std::thread::spawn threads
    /// crash on ASIO).
    needs_deferred_start: bool,
    /// How long the frontend should still wait before that deferred
    /// `toggle_monitoring(true)` (0 when the safe-start window has already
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
            session_restored: Arc::new(AtomicBool::new(false)),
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
            // Second instance launched — focus the existing window instead
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
                let _ = window.emit("rh:window-visibility", true);
            }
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
            commands::config::get_parallel_vst3_loading,
            commands::config::set_parallel_vst3_loading,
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
            commands::system::quit_app,
            commands::session::restore_session,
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
            app.run(|app, event| {
                if let tauri::RunEvent::Exit = event {
                    commands::system::shutdown_for_exit(app);
                }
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

