use crate::plugins::{PluginInfo, PluginInstanceInfo};
use crate::AppState;
use crate::timing::GUI_CLOSE_TIMEOUT;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(serde::Serialize)]
pub struct LaunchPluginsResult {
    ok_count: usize,
    skipped_count: usize,
    errors: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct PluginCrashStatusItem {
    instance_id: String,
    status: crate::plugins::PluginStatus,
}

fn wait_for_vst3_restore_ready(state: &AppState) {
    if state.startup.vst3_restore_ready.load(Ordering::Acquire) {
        return;
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if state.startup.vst3_restore_ready.load(Ordering::Acquire) {
            return;
        }
        crate::core::host_thread::wait_a_moment();
    }

    log::warn!("VST3 restore replay did not finish within the wait timeout; opening GUI anyway");
}

/// `async`: a scan walks the disk and briefly loads plugin DLLs (already on
/// Rayon worker threads), so it must not hold the main thread.
///
/// `force` (a user-requested rescan): also retry plugins whose metadata
/// probe crashed or hung last time; otherwise those stay cached as failed
/// until their file changes.
#[tauri::command(async)]
pub fn scan_plugins(state: tauri::State<'_, AppState>, force: Option<bool>) -> Result<Vec<PluginInfo>, String> {
    let custom_paths = state.config_manager.get_custom_paths();
    state
        .plugin_scanner
        .scan(&custom_paths, force.unwrap_or(false))
        .map_err(|e| format!("Failed to scan plugins: {}", e))
}

#[tauri::command]
pub async fn load_plugin(state: tauri::State<'_, AppState>, info: PluginInfo) -> Result<String, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || load_plugin_on_host(&state, info)).await
}

fn load_plugin_on_host(state: &AppState, info: PluginInfo) -> Result<String, String> {
    let (rate, block) = {
        let am = &state.audio_manager;
        (am.processing_rate(), am.get_config().buffer_size as usize)
    };
    let id = state
        .plugin_manager
        .load_plugin(info, rate, block)
        .map_err(|e| format!("Failed to load plugin: {}", e))?;
    crate::app_events::emit_plugin_chain_changed("load", Some(&id));
    Ok(id)
}

#[tauri::command]
pub async fn remove_plugin(state: tauri::State<'_, AppState>, instance_id: String) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || remove_plugin_on_host(&state, instance_id)).await
}

fn remove_plugin_on_host(state: &AppState, instance_id: String) -> Result<(), String> {
    state
        .plugin_manager
        .remove_instance(&instance_id)
        .map_err(|e| format!("Failed to remove plugin: {}", e))?;
    crate::app_events::emit_plugin_chain_changed("remove", Some(&instance_id));
    Ok(())
}

#[tauri::command]
pub fn get_plugin_chain(state: tauri::State<AppState>) -> Result<Vec<PluginInstanceInfo>, String> {
    Ok(state.plugin_manager.get_instances())
}

/// On the plugin host thread: un-bypassing tells a VST3/VST2 plugin to
/// flush its stale buffers, a UI-thread call.
#[tauri::command]
pub async fn set_plugin_bypass(state: tauri::State<'_, AppState>, instance_id: String, bypass: bool) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_plugin_bypass_on_host(&state, instance_id, bypass)).await
}

fn set_plugin_bypass_on_host(state: &AppState, instance_id: String, bypass: bool) -> Result<(), String> {
    if let Some(inst) = state.plugin_manager.get_instance(&instance_id) {
        inst.set_bypassed(bypass);
        crate::app_events::emit_plugin_chain_changed("bypass", Some(&instance_id));
        Ok(())
    } else {
        Err(format!("Plugin instance not found: {}", instance_id))
    }
}

/// On the plugin host thread: VST3 setParamNormalized is a UI-thread call
/// into the edit controller.
#[tauri::command]
pub async fn set_plugin_parameter(
    state: tauri::State<'_, AppState>,
    instance_id: String,
    param_id: u32,
    value: f64,
) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || set_plugin_parameter_on_host(&state, instance_id, param_id, value)).await
}

fn set_plugin_parameter_on_host(
    state: &AppState,
    instance_id: String,
    param_id: u32,
    value: f64,
) -> Result<(), String> {
    if let Some(inst) = state.plugin_manager.get_instance(&instance_id) {
        inst.set_parameter(param_id, value);
        crate::app_events::emit_plugin_chain_changed("parameter_update", Some(&instance_id));
        Ok(())
    } else {
        Err(format!("Plugin instance not found: {}", instance_id))
    }
}

/// `set_plugin_parameter` for the generic parameter panel: also returns the
/// plugin's own text for the new value, so a slider move is one round trip.
#[tauri::command]
pub async fn set_plugin_parameter_text(
    state: tauri::State<'_, AppState>,
    instance_id: String,
    param_id: u32,
    value: f64,
) -> Result<String, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        let inst = instance(&state, &instance_id)?;
        let text = inst.set_parameter_with_text(param_id, value);
        crate::app_events::emit_plugin_chain_changed("parameter_update", Some(&instance_id));
        Ok(text)
    })
    .await
}

fn instance(state: &AppState, instance_id: &str) -> Result<std::sync::Arc<crate::plugins::core::instance::PluginInstance>, String> {
    state
        .plugin_manager
        .get_instance(instance_id)
        .ok_or_else(|| format!("Plugin instance not found: {}", instance_id))
}

/// Wet/dry mix (percent) and output trim (dB) of one plugin slot. Atomics
/// only — no plugin call, so no host thread.
#[tauri::command]
pub fn set_plugin_output(state: tauri::State<AppState>, instance_id: String, mix: f32, gain_db: f32) -> Result<(), String> {
    instance(&state, &instance_id)?.set_output(mix, gain_db);
    // "parameter…": saved by the autosave, but the chain view does not refetch mid-drag.
    crate::app_events::emit_plugin_chain_changed("parameter_output", Some(&instance_id));
    Ok(())
}

// ── Per-plugin presets, A/B, .vstpreset ─────────────────────────────────────
// Everything that reads or writes plugin state runs on the plugin host thread.

#[tauri::command]
pub fn list_plugin_presets(state: tauri::State<AppState>, instance_id: String) -> Result<Vec<String>, String> {
    Ok(state.preset_manager.list_plugin_presets(&instance(&state, &instance_id)?.get_info()))
}

/// Saves the plugin's current state under `name` (overwriting a preset of that name).
#[tauri::command]
pub async fn save_plugin_preset(state: tauri::State<'_, AppState>, instance_id: String, name: String) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        // Until the deferred VST3 replay finishes, plugins still hold default state.
        if !state.startup.vst3_restore_ready.load(Ordering::Acquire) {
            return Err("Session restore is still finishing — try again in a moment".into());
        }
        let inst = instance(&state, &instance_id)?;
        let info = inst.get_info();
        let mut preset = crate::domain::preset::Preset::new(name.trim().to_string(), vec![info.clone()]);
        let blob = inst.get_state_binary();
        if !blob.is_empty() {
            preset.plugin_chain[0].vst3_state = Some(blob);
        }
        state.preset_manager.save_plugin_preset(&info, &name, &preset).map_err(|e| format!("Failed to save preset: {e}"))
    })
    .await
}

/// Applies a saved preset of the same plugin: its state and parameters
/// (not the slot's bypass, mix or trim).
#[tauri::command]
pub async fn load_plugin_preset(state: tauri::State<'_, AppState>, instance_id: String, name: String) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        let inst = instance(&state, &instance_id)?;
        let saved = state.preset_manager.load_plugin_preset(&inst.get_info(), &name).map_err(|e| e.to_string())?;
        crate::core::session::apply_saved_settings(&inst, &saved);
        crate::app_events::emit_plugin_chain_changed("plugin_preset", Some(&instance_id));
        Ok(())
    })
    .await
}

#[tauri::command]
pub fn rename_plugin_preset(state: tauri::State<AppState>, instance_id: String, name: String, new_name: String) -> Result<(), String> {
    let info = instance(&state, &instance_id)?.get_info();
    state.preset_manager.rename_plugin_preset(&info, &name, &new_name).map_err(|e| format!("Failed to rename preset: {e}"))
}

#[tauri::command]
pub fn delete_plugin_preset(state: tauri::State<AppState>, instance_id: String, name: String) -> Result<(), String> {
    let info = instance(&state, &instance_id)?.get_info();
    state.preset_manager.delete_plugin_preset(&info, &name).map_err(|e| format!("Failed to delete preset: {e}"))
}

/// A/B comparison: `copy` = copy the live slot to the other one, otherwise
/// switch slots. Returns whether B is live.
#[tauri::command]
pub async fn plugin_ab(state: tauri::State<'_, AppState>, instance_id: String, copy: bool) -> Result<bool, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        let inst = instance(&state, &instance_id)?;
        if copy {
            inst.ab_copy().map_err(|e| e.to_string())?;
            return Ok(inst.get_info().ab_b);
        }
        let b_live = inst.ab_toggle().map_err(|e| e.to_string())?;
        crate::app_events::emit_plugin_chain_changed("plugin_ab", Some(&instance_id));
        Ok(b_live)
    })
    .await
}

/// "Isolate": re-creates the plugin in its own process (or back in the
/// app's), keeping its slot, settings and state. Called with the value it
/// already has, it restarts the plugin — which is how an isolated plugin
/// whose process crashed is brought back. Returns the new instance id.
#[tauri::command]
pub async fn set_plugin_isolated(state: tauri::State<'_, AppState>, instance_id: String, isolated: bool) -> Result<String, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        // Until the deferred VST3 replay finishes, plugins still hold default state.
        if !state.startup.vst3_restore_ready.load(Ordering::Acquire) {
            return Err("Session restore is still finishing — try again in a moment".into());
        }
        let am = &state.audio_manager;
        let (rate, block) = (am.processing_rate(), am.get_config().buffer_size as usize);
        let id = state
            .plugin_manager
            .set_isolated(&instance_id, isolated, rate, block)
            .map_err(|e| format!("Failed to restart the plugin: {e}"))?;
        crate::app_events::emit_plugin_chain_changed("isolate", Some(&id));
        Ok(id)
    })
    .await
}

/// Applies a Steinberg `.vstpreset` file to a VST3 plugin.
#[tauri::command]
pub async fn import_vstpreset(state: tauri::State<'_, AppState>, instance_id: String, path: String) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        let inst = instance(&state, &instance_id)?;
        // A preset is a state blob plus a few bytes of header; anything
        // bigger than this is not one.
        const MAX_BYTES: u64 = 256 << 20;
        let size = std::fs::metadata(&path).map_err(|e| format!("Cannot read '{path}': {e}"))?.len();
        if size > MAX_BYTES {
            return Err(format!("'{path}' is too large to be a preset ({size} bytes)"));
        }
        let file = std::fs::read(&path).map_err(|e| format!("Cannot read '{path}': {e}"))?;
        inst.import_vstpreset(&file).map_err(|e| e.to_string())?;
        crate::app_events::emit_plugin_chain_changed("plugin_preset", Some(&instance_id));
        Ok(())
    })
    .await
}

#[tauri::command]
pub fn rename_plugin(state: tauri::State<AppState>, instance_id: String, new_name: String) -> Result<(), String> {
    if let Some(inst) = state.plugin_manager.get_instance(&instance_id) {
        inst.rename(new_name);
        crate::app_events::emit_plugin_chain_changed("rename", Some(&instance_id));
        Ok(())
    } else {
        Err(format!("Plugin instance not found: {}", instance_id))
    }
}

/// A plugin's parameters with their current values, read from the plugin
/// (VST3/VST2/CLAP: UI-thread calls, so on the plugin host thread).
#[tauri::command]
pub async fn get_plugin_parameters(
    state: tauri::State<'_, AppState>,
    instance_id: String,
) -> Result<Vec<crate::plugins::types::ParameterView>, String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || {
        state
            .plugin_manager
            .get_instance(&instance_id)
            .map(|inst| inst.refresh_parameters())
            .ok_or_else(|| format!("Plugin instance not found: {}", instance_id))
    })
    .await
}

/// Chain mutations all run on the plugin host thread, so they never wait on
/// the chain lock from the UI thread while a reload holds it there.
#[tauri::command]
pub async fn reorder_plugin_chain(state: tauri::State<'_, AppState>, instance_id: String, to_index: usize) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || reorder_plugin_chain_on_host(&state, &instance_id, to_index)).await
}

fn reorder_plugin_chain_on_host(state: &AppState, instance_id: &str, to_index: usize) -> Result<(), String> {
    state
        .plugin_manager
        .reorder(instance_id, to_index)
        .map_err(|e| format!("Failed to reorder plugin chain: {}", e))?;
    crate::app_events::emit_plugin_chain_changed("reorder", None);
    Ok(())
}

#[tauri::command]
pub async fn swap_plugin_chain(state: tauri::State<'_, AppState>, first_id: String, second_id: String) -> Result<(), String> {
    let state = state.inner().clone();
    crate::core::host_thread::run(move || swap_plugin_chain_on_host(&state, &first_id, &second_id)).await
}

fn swap_plugin_chain_on_host(state: &AppState, first_id: &str, second_id: &str) -> Result<(), String> {
    state
        .plugin_manager
        .swap(first_id, second_id)
        .map_err(|e| format!("Failed to swap plugin chain: {}", e))?;
    crate::app_events::emit_plugin_chain_changed("swap", None);
    Ok(())
}

#[tauri::command]
pub async fn launch_plugin(state: tauri::State<'_, AppState>, instance_id: String) -> Result<(), String> {
    let state = state.inner().clone();
    // Waited for off the host thread: the VST3 replay applies its state
    // through jobs on that thread, which a wait there would hold up.
    let waiter = state.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || wait_for_vst3_restore_ready(&waiter)).await;
    crate::core::host_thread::run(move || launch_plugin_on_host(&state, instance_id)).await
}

fn launch_plugin_on_host(state: &AppState, instance_id: String) -> Result<(), String> {
    let instance_opt = {
        let manager = &state.plugin_manager;
        manager.get_instance(&instance_id)
    };
    if let Some(instance) = instance_opt {
        let info = instance.get_info();
        log::info!(
            "launch_plugin requested: id={}, name='{}', gui_open={} format={:?}",
            instance_id,
            info.name,
            info.gui_open,
            info.format
        );
        instance.open_gui().map_err(|e| {
            log::warn!("launch_plugin '{}' failed: {}", info.name, e);
            format!("Failed to open plugin GUI: {}", e)
        })?;
        crate::app_events::emit_plugin_chain_changed("gui_open", Some(&instance_id));
        Ok(())
    } else {
        Err(format!("Plugin instance not found: {}", instance_id))
    }
}

/// `async`: waits up to GUI_CLOSE_TIMEOUT per plugin for its GUI thread to
/// exit — only posts WM_CLOSE and polls, no thread affinity.
#[tauri::command(async)]
pub fn close_plugins(
    state: tauri::State<'_, AppState>,
    instance_ids: Option<Vec<String>>,
) -> Result<LaunchPluginsResult, String> {
    let ids: Vec<String> = match instance_ids {
        Some(v) if !v.is_empty() => v,
        _ => state
            .plugin_manager
            .get_instances()
            .into_iter()
            .filter(|p| p.gui_open)
            .map(|p| p.instance_id)
            .collect(),
    };

    if ids.is_empty() {
        return Ok(LaunchPluginsResult {
            ok_count: 0,
            skipped_count: 0,
            errors: vec![],
        });
    }

    let mut ok_count = 0usize;
    let mut skipped_count = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for id in ids {
        let instance_opt = {
            let manager = &state.plugin_manager;
            manager.get_instance(&id)
        };
        let Some(instance) = instance_opt else {
            errors.push(format!("Unknown instance: {}", id));
            continue;
        };
        let info = instance.get_info();
        if !info.gui_open {
            skipped_count += 1;
            continue;
        }

        if instance.request_close_gui(GUI_CLOSE_TIMEOUT) {
            ok_count += 1;
            crate::app_events::emit_plugin_chain_changed("gui_open", Some(&id));
        } else {
            errors.push(format!("Failed to close GUI for {}", info.name));
        }
    }

    Ok(LaunchPluginsResult {
        ok_count,
        skipped_count,
        errors,
    })
}

#[tauri::command]
pub fn get_plugin_crash_statuses(state: tauri::State<AppState>) -> Result<Vec<PluginCrashStatusItem>, String> {
    let manager = &state.plugin_manager;
    Ok(manager
        .get_crash_statuses()
        .into_iter()
        .map(|(instance_id, status)| PluginCrashStatusItem { instance_id, status })
        .collect())
}

/// Live meter values of add-on instances; unknown ids are skipped.
#[tauri::command(async)]
pub fn get_addon_meters(state: tauri::State<AppState>, instance_ids: Vec<String>) -> Vec<(String, Vec<f32>)> {
    instance_ids
        .into_iter()
        .filter_map(|id| state.plugin_manager.get_instance(&id).map(|i| (id, i.addon_meters())))
        .collect()
}

#[tauri::command]
pub fn reset_plugin_crash_protection(state: tauri::State<AppState>, instance_id: String) -> Result<(), String> {
    let manager = &state.plugin_manager;
    if let Some(instance) = manager.get_instance(&instance_id) {
        instance.reset_crash_protection();
        Ok(())
    } else {
        Err(format!("Plugin instance not found: {}", instance_id))
    }
}


/// (input, output) peak per 10 ms window for the plugin GUI's waveform.
#[tauri::command]
pub fn get_plugin_scope(state: tauri::State<AppState>, instance_id: String) -> Result<Vec<(f32, f32)>, String> {
    state
        .plugin_manager
        .get_instance(&instance_id)
        .map(|inst| inst.scope_snapshot())
        .ok_or_else(|| format!("Plugin instance not found: {}", instance_id))
}
