use tauri::Manager;

use crate::audio::{AudioConfig, AudioDevice, AudioDeviceInfo, AudioStatus, VUData};
use crate::AppState;

/// Reloads the plugin chain if the running stream's sample rate differs
/// from the one the plugins were created at (config change, or an ASIO
/// driver that refused the configured rate). Skipped while a session
/// restore is still replaying VST3 state onto the current instances.
pub(crate) fn sync_chain_to_audio_rate(state: &AppState) {
    if !state.startup.vst3_restore_ready.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    // Only against a running stream: while stopped the rate that will
    // actually run isn't known yet (an ASIO driver may override it), and
    // reloading now would just mean reloading again on start.
    let Some(rate) = state.audio_manager.running_rate() else { return };
    let block = state.audio_manager.get_config().buffer_size as usize;
    if state.plugin_manager.reprepare_if_rate_changed(rate, block) {
        crate::app_events::emit_plugin_chain_changed("reload", None);
    }
}

/// Starts, once, the backend timer that runs device-loss, reconnect and
/// ASIO-reset handling about once a second on the plugin host thread —
/// independent of the UI's status polling, which stops while the window is
/// hidden. Started from `bootstrap::setup`; idempotent.
pub(crate) fn ensure_housekeeping(state: &AppState) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        // Settings the engine reads from atomics, loaded before anything runs.
        let (follow_input, follow_output) = state.config_manager.get_follow_default();
        state.audio_manager.set_follow_default(follow_input, follow_output);
        crate::plugins::core::transport::set_tempo_bpm(state.config_manager.get_tempo_bpm());

        let state = state.clone();
        let spawned = std::thread::Builder::new().name("audio-housekeeping".into()).spawn(move || {
            // Windows unparks this thread when an endpoint is plugged,
            // unplugged or the default changes, so that tick runs at once.
            // If the registration fails the 1 s tick is all there is, as before.
            let _watch = crate::audio::backend::wasapi::watch_devices(state.audio_manager.device_events(), std::thread::current());
            loop {
                std::thread::park_timeout(std::time::Duration::from_secs(1));
                let state = state.clone();
                // Blocking: never queues a second tick behind a busy host thread.
                crate::core::host_thread::run_blocking(move || {
                    if state.audio_manager.housekeeping() {
                        // The restart may have landed on a different ASIO rate.
                        sync_chain_to_audio_rate(&state);
                    }
                });
            }
        });
        if let Err(e) = spawned {
            log::error!("Failed to start the audio housekeeping thread: {e}");
        }
    });
}

#[tauri::command]
pub async fn start_audio(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || start_audio_on_host(&state)).await
}

fn start_audio_on_host(state: &AppState) -> Result<(), String> {
    ensure_housekeeping(state);
    state
        .audio_manager
        .start()
        .map_err(|e| format!("Failed to start audio: {}", e))
}

#[tauri::command]
pub async fn stop_audio(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || stop_audio_on_host(&state)).await
}

fn stop_audio_on_host(state: &AppState) -> Result<(), String> {
    state
        .audio_manager
        .stop()
        .map_err(|e| format!("Failed to stop audio: {}", e))
}

#[tauri::command]
pub async fn get_audio_status(state: tauri::State<'_, AppState>) -> Result<AudioStatus, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || get_audio_status_on_host(&state)).await
}

fn get_audio_status_on_host(state: &AppState) -> Result<AudioStatus, String> {
    ensure_housekeeping(state);
    let mut status = state.audio_manager.get_status();
    let rate = state.audio_manager.processing_rate();
    status.plugin_latency_ms = state.plugin_manager.chain_latency_samples() as f32 / rate as f32 * 1000.0;
    Ok(status)
}

/// On the plugin host thread: listing loads every ASIO driver briefly, and
/// ASIO lifecycle calls stay on the thread that runs the streams.
#[tauri::command]
pub async fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    crate::core::host_thread::run(|| {
        AudioDevice::list_devices().map_err(|e| format!("Failed to list audio devices: {}", e))
    })
    .await
}

#[tauri::command]
pub fn get_audio_config(state: tauri::State<AppState>) -> Result<AudioConfig, String> {
    Ok(state.audio_manager.get_config())
}

#[tauri::command]
pub async fn set_output_device(state: tauri::State<'_, AppState>, device_id: Option<String>) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_output_device_on_host(&state, device_id)).await
}

fn set_output_device_on_host(state: &AppState, device_id: Option<String>) -> Result<(), String> {
    state
        .audio_manager
        .set_output_device(device_id)
        .map_err(|e| format!("Failed to set output device: {}", e))?;
    sync_chain_to_audio_rate(state);
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn set_input_device(state: tauri::State<'_, AppState>, device_id: Option<String>) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_input_device_on_host(&state, device_id)).await
}

fn set_input_device_on_host(state: &AppState, device_id: Option<String>) -> Result<(), String> {
    state
        .audio_manager
        .set_input_device(device_id)
        .map_err(|e| format!("Failed to set input device: {}", e))?;
    // A choice made in the UI, "None (No Input)" included, is never migrated.
    let _ = state.config_manager.set_input_choice_settled();
    sync_chain_to_audio_rate(state);
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn set_virtual_output_device(state: tauri::State<'_, AppState>, device_id: Option<String>) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_virtual_output_device_on_host(&state, device_id)).await
}

fn set_virtual_output_device_on_host(state: &AppState, device_id: Option<String>) -> Result<(), String> {
    state
        .audio_manager
        .set_virtual_output_device(device_id)
        .map_err(|e| format!("Failed to set virtual output device: {}", e))?;
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn set_input_channel_offset(state: tauri::State<'_, AppState>, offset: usize) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_input_channel_offset_on_host(&state, offset)).await
}

fn set_input_channel_offset_on_host(state: &AppState, offset: usize) -> Result<(), String> {
    state
        .audio_manager
        .set_input_channel_offset(offset)
        .map_err(|e| format!("Failed to set input channel: {}", e))?;
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn set_output_channel_offset(state: tauri::State<'_, AppState>, offset: usize) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_output_channel_offset_on_host(&state, offset)).await
}

fn set_output_channel_offset_on_host(state: &AppState, offset: usize) -> Result<(), String> {
    state
        .audio_manager
        .set_output_channel_offset(offset)
        .map_err(|e| format!("Failed to set output channel: {}", e))?;
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn set_sample_rate(state: tauri::State<'_, AppState>, rate: u32) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_sample_rate_on_host(&state, rate)).await
}

fn set_sample_rate_on_host(state: &AppState, rate: u32) -> Result<(), String> {
    state
        .audio_manager
        .set_sample_rate(rate)
        .map_err(|e| format!("Failed to set sample rate: {}", e))?;
    sync_chain_to_audio_rate(state);
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn set_buffer_size(state: tauri::State<'_, AppState>, size: u32) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_buffer_size_on_host(&state, size)).await
}

fn set_buffer_size_on_host(state: &AppState, size: u32) -> Result<(), String> {
    state
        .audio_manager
        .set_buffer_size(size)
        .map_err(|e| format!("Failed to set buffer size: {}", e))?;
    crate::save_audio_session_to_disk(state);
    Ok(())
}

#[tauri::command]
pub async fn toggle_monitoring(state: tauri::State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || toggle_monitoring_on_host(&state, enabled)).await
}

pub(crate) fn toggle_monitoring_on_host(state: &AppState, enabled: bool) -> Result<(), String> {
    ensure_housekeeping(state);
    state
        .audio_manager
        .toggle_monitoring(enabled)
        .map_err(|e| format!("Failed to toggle monitoring: {}", e))?;
    if enabled {
        sync_chain_to_audio_rate(state);
    }
    Ok(())
}

/// Restarts the stream with the current config (tray "Reload Audio") —
/// recovers from a device that changed under us without opening settings.
pub(crate) fn reload_audio_on_host(state: &AppState) -> Result<(), String> {
    toggle_monitoring_on_host(state, false)?;
    toggle_monitoring_on_host(state, true)
}

#[tauri::command]
pub fn set_muted(
    app: tauri::AppHandle<tauri::Wry>,
    state: tauri::State<AppState>,
    muted: bool,
) -> Result<(), String> {
    state.audio_manager.set_muted(muted);
    let tray_state = app.state::<crate::TrayState>();
    crate::bootstrap::tray::sync_audio_tray_state(&app, &tray_state, muted);
    crate::save_audio_session_to_disk(&state);
    Ok(())
}

#[tauri::command]
pub fn set_loopback(
    app: tauri::AppHandle<tauri::Wry>,
    state: tauri::State<AppState>,
    enabled: bool,
) -> Result<(), String> {
    state
        .audio_manager
        .set_loopback(enabled)
        .map_err(|e| format!("Failed to set loopback: {}", e))?;
    let tray_state = app.state::<crate::TrayState>();
    crate::bootstrap::tray::sync_loopback_tray_state(&tray_state, enabled);
    crate::save_audio_session_to_disk(&state);
    Ok(())
}

/// Host tempo handed to plugins, in BPM.
#[tauri::command]
pub fn get_tempo() -> f64 {
    crate::plugins::core::transport::tempo_bpm()
}

/// Sets the host tempo (clamped to 20–999 BPM) and returns what is in effect.
#[tauri::command]
pub fn set_tempo(state: tauri::State<AppState>, bpm: f64) -> Result<f64, String> {
    let bpm = crate::plugins::core::transport::set_tempo_bpm(bpm);
    state.config_manager.set_tempo_bpm(bpm).map_err(|e| format!("Failed to save tempo: {}", e))?;
    Ok(bpm)
}

#[tauri::command]
pub fn get_vu_data(state: tauri::State<AppState>) -> Result<VUData, String> {
    Ok(state.vu_meter.get_data())
}

