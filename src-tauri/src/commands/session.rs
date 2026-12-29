use crate::{AppState, SessionRestoreResult};

/// VST3 plugin paths (file system paths, not instance ids — instances don't
/// exist yet) that were still active when the previous run ended uncleanly.
/// Empty on a clean start. The frontend calls this once after mount to show
/// a one-time "this plugin may have crashed the app last time" warning.
#[tauri::command]
pub fn get_startup_crash_warning() -> Vec<String> {
    crate::core::crash_marker::startup_warning()
}

/// Un-bypasses the plugins safe mode bypassed after an unclean exit.
#[tauri::command]
pub async fn reenable_safe_bypassed(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || crate::core::session::reenable_safe_bypassed(&state)).await;
    Ok(())
}

/// (total, loaded so far) of the startup restore: a page that loads while
/// it runs has missed the events that count it.
#[tauri::command]
pub fn get_restore_progress() -> (usize, usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let (total, done) = &crate::core::session::RESTORE_COUNTS;
    (total.load(Relaxed), done.load(Relaxed))
}

/// True for the first caller in this process only: the startup notices
/// (update, unclean exit, unreadable files) are shown once, not every time
/// the window is reopened from the tray.
#[tauri::command]
pub fn claim_startup_notices() -> bool {
    static CLAIMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    !CLAIMED.swap(true, std::sync::atomic::Ordering::SeqCst)
}

/// Settings/session/autosave files that existed but didn't parse this run,
/// as the paths they were moved aside to (defaults were used instead).
#[tauri::command]
pub fn get_unreadable_file_backups() -> Vec<String> {
    crate::domain::preset::unreadable_backups()
}

/// Waits for the backend's startup (session restore, audio start — see
/// core::session::run_startup) and returns its result; the page calls this
/// on every load to know when the chain is ready to show.
#[tauri::command]
pub async fn restore_session() -> Result<SessionRestoreResult, String> {
    tauri::async_runtime::spawn_blocking(crate::core::session::wait_for_startup)
        .await
        .map_err(|e| e.to_string())?
}

// ── Named presets ────────────────────────────────────────────────────────────

#[tauri::command]
pub fn list_presets(state: tauri::State<'_, AppState>) -> Vec<String> {
    state.preset_manager.list_user_presets()
}

/// Saves the current chain (plugins, bypass, parameters, state) under `name`,
/// overwriting a preset of the same name.
#[tauri::command]
pub async fn save_preset(state: tauri::State<'_, AppState>, name: String) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || save_preset_on_host(&state, name)).await
}

fn save_preset_on_host(state: &AppState, name: String) -> Result<(), String> {
    crate::domain::preset::PresetManager::validate_name(&name).map_err(|e| e.to_string())?;
    // Until the deferred VST3 replay finishes, plugins still hold default state.
    if !state.startup.vst3_restore_ready.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Session restore is still finishing — try again in a moment".into());
    }
    let preset = crate::core::snapshot::build_chain_preset_from_manager(&state.plugin_manager, name.trim());
    let json = preset.to_json().map_err(|e| e.to_string())?;
    state
        .preset_manager
        .save_preset_json(name.trim(), &json)
        .map_err(|e| format!("Failed to save preset: {e}"))?;
    Ok(())
}

/// Replaces the chain with the preset's plugins. Returns how many loaded.
/// Runs on the plugin host thread like `load_plugin`, so plugins are always
/// created on the same thread.
#[tauri::command]
pub async fn load_preset(state: tauri::State<'_, AppState>, name: String) -> Result<usize, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || load_preset_on_host(&state, name)).await
}

fn load_preset_on_host(state: &AppState, name: String) -> Result<usize, String> {
    crate::domain::preset::PresetManager::validate_name(&name).map_err(|e| e.to_string())?;
    if !state.startup.vst3_restore_ready.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Session restore is still finishing — try again in a moment".into());
    }
    let preset = state.preset_manager.load_preset(name.trim()).map_err(|e| e.to_string())?;
    let rate = state.audio_manager.processing_rate();
    let block = state.audio_manager.get_config().buffer_size as usize;
    let loaded = crate::core::session::load_preset_into_chain(&state.plugin_manager, &preset, rate, block);
    crate::app_events::emit_plugin_chain_changed("preset_load", None);
    Ok(loaded)
}

#[tauri::command]
pub fn delete_preset(state: tauri::State<'_, AppState>, name: String) -> Result<(), String> {
    state
        .preset_manager
        .delete_preset(&name)
        .map_err(|e| format!("Failed to delete preset: {e}"))
}
