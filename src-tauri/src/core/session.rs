use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tauri::Manager;

use crate::timing::{VST3_STATE_REPLAY_DELAY, VST3_STARTUP_DELAY_MS, VOICEMEETER_STARTUP_DELAY_MS, VST3_POST_START_SETTLE_MS};

type StartupResult = Result<crate::SessionRestoreResult, String>;

/// This run's restore result, set once its audio is up (see `run_startup`).
static STARTUP: (Mutex<Option<StartupResult>>, Condvar) = (Mutex::new(None), Condvar::new());

/// (total, loaded so far) of the startup restore, for a page that loads
/// after the `restore_total` / `restore_progress` events went out.
pub(crate) static RESTORE_COUNTS: (AtomicUsize, AtomicUsize) = (AtomicUsize::new(0), AtomicUsize::new(0));

/// Instances restored bypassed because they were active when the previous
/// run ended uncleanly (safe mode), until they are re-enabled or removed.
static SAFE_BYPASSED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Restores the session and starts audio, once the event loop runs
/// (`RunEvent::Ready`). Driven from here, not by the page: the app can start
/// in the tray without a webview, and audio neither waits for nor depends
/// on WebView2.
pub(crate) fn run_startup(app: &tauri::AppHandle<tauri::Wry>) {
    let app = app.clone();
    let state = app.state::<crate::AppState>().inner().clone();
    let spawned = std::thread::Builder::new().name("startup".into()).spawn(move || {
        let prefix = crate::core::threading::thread_prefix("startup");
        // ASIO COM rule: a stream is opened on the plugin host thread only.
        let start_monitoring = || {
            let state = state.clone();
            crate::core::host_thread::run_blocking(move || crate::commands::audio::toggle_monitoring_on_host(&state, true))
        };
        let restored: StartupResult = {
            let (state, app) = (state.clone(), app.clone());
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::core::host_thread::run_blocking(move || restore_session_impl(&state, &app))
            }))
            .unwrap_or_else(|_| Err("Session restore panicked".into()))
        };
        match &restored {
            Ok(r) if r.needs_deferred_start => {
                // The rest of the safe-start window (Voicemeeter / VST3 warm-up).
                std::thread::sleep(Duration::from_millis(r.deferred_start_ms));
                if let Err(e) = start_monitoring() {
                    log::warn!("{prefix} Deferred monitoring start failed: {e}");
                }
            }
            // Nothing saved yet: try the configured device, if there is one.
            Ok(r) if !r.audio_restored && r.plugins_restored == 0 => {
                let _ = start_monitoring();
            }
            Ok(_) => {}
            Err(e) => log::error!("{prefix} Session restore failed: {e}"),
        }
        // The saved session's start failed (a driver not up yet at login —
        // Voicemeeter, ASIO): keep retrying until the device opens.
        if restored.as_ref().is_ok_and(|r| r.audio_restored) {
            state.audio_manager.await_device();
        }
        *STARTUP.0.lock() = Some(restored);
        STARTUP.1.notify_all();

        // Started in the tray with plugins held bypassed by safe mode: open
        // the window, or nobody sees the warning and the mic runs without them.
        if safe_bypassed_count(&state) > 0 && app.get_webview_window("main").is_none() {
            crate::bootstrap::window::show_main_window(&app, None);
        }
    });
    if let Err(e) = spawned {
        log::error!("Failed to spawn the startup thread: {e}");
        *STARTUP.0.lock() = Some(Err(e.to_string()));
        STARTUP.1.notify_all();
    }
}

/// Blocks until startup has restored the session and started audio.
/// `already_restored`: that was over before this call — a window opened
/// later from the tray, not one that watched the app start.
pub(crate) fn wait_for_startup() -> StartupResult {
    let mut slot = STARTUP.0.lock();
    let already_restored = slot.is_some();
    while slot.is_none() {
        STARTUP.1.wait(&mut slot);
    }
    slot.clone().expect("checked above").map(|r| crate::SessionRestoreResult { already_restored, ..r })
}

/// How many plugins safe mode still holds bypassed.
pub(crate) fn safe_bypassed_count(state: &crate::AppState) -> usize {
    let mut ids = SAFE_BYPASSED.lock();
    ids.retain(|id| state.plugin_manager.get_instance(id).is_some_and(|instance| instance.is_bypassed()));
    ids.len()
}

/// Keeps the tray's safe-mode notice in step with the chain. Called on every
/// chain change; a no-op unless safe mode bypassed something this run.
pub(crate) fn sync_safe_mode_tray(app: &tauri::AppHandle<tauri::Wry>) {
    if SAFE_BYPASSED.lock().is_empty() {
        return;
    }
    let count = safe_bypassed_count(app.state::<crate::AppState>().inner());
    let app = app.clone();
    crate::app_events::run_on_main_thread(move || crate::bootstrap::tray::sync_safe_mode_tray_state(&app, count));
}

/// Un-bypasses what safe mode bypassed (tray menu, the startup warning's
/// button). On the plugin host thread, like every un-bypass.
pub(crate) fn reenable_safe_bypassed(state: &crate::AppState) {
    let ids = SAFE_BYPASSED.lock().clone();
    for id in &ids {
        if let Some(instance) = state.plugin_manager.get_instance(id) {
            instance.set_bypassed(false);
        }
    }
    log::info!("Re-enabled {} plugin(s) bypassed by safe mode", ids.len());
    // Also clears the tray notice (see `sync_safe_mode_tray`).
    crate::app_events::emit_plugin_chain_changed("bypass", None);
}

/// Runs once per process, from `run_startup`.
pub(crate) fn restore_session_impl(
    state: &crate::AppState,
    app: &tauri::AppHandle<tauri::Wry>,
) -> Result<crate::SessionRestoreResult, String> {
    use crate::plugins::PluginInfo;
    let restore_t0 = Instant::now();

    log::info!("{} Session restore started", crate::core::threading::thread_prefix("restore/main"));
    // Cleared once the chain is complete — at the end of this function, or
    // by the vst3-replay thread (which takes the guard) when state replay
    // is deferred. A guard, so a panic mid-restore can't leave autosave off.
    let mut restoring = Some(crate::core::autosave::RestoreInProgress::begin());

    let mut audio_restored: bool = false;
    let mut plugins_restored: usize = 0;
    let mut safe_delay_ms: u64 = 0;
    let mut safe_start_deadline: Option<Instant> = None;
    let mut monitoring_started_early = false;
    // ── 1. Audio config (stop stream only — do NOT restart yet) ───────────
    if let Some(session) = state.config_manager.load_session() {
        // Ensure any pre-opened stream is stopped before we swap device config.
        let _ = state.audio_manager.toggle_monitoring(false);
        state.audio_manager.restore_config(session.audio);
        state.audio_manager.set_muted(session.muted);
        // Tray menu updates run on the UI thread. Hand it over without waiting:
        // this runs on the plugin host thread, and the UI thread may itself be
        // waiting on this thread (e.g. shutdown_for_exit) — blocking here could
        // deadlock.
        let (tray_app, muted, loopback) = (app.clone(), session.muted, session.loopback_enabled);
        crate::app_events::run_on_main_thread(move || {
            let tray_state = tray_app.state::<crate::TrayState>();
            crate::bootstrap::tray::sync_audio_tray_state(&tray_app, &tray_state, muted);
            crate::bootstrap::tray::sync_loopback_tray_state(&tray_state, loopback);
        });
        let _ = state.audio_manager.set_loopback(session.loopback_enabled);
        audio_restored = true;
        log::info!("{} ✅ Audio session restored", crate::core::threading::thread_prefix("restore/main"));
    }
    if !state.config_manager.get_input_choice_settled() {
        let mut audio = state.audio_manager.get_config();
        if pin_never_set_input(&mut audio, crate::audio::AudioDevice::default_input_device_id) {
            if audio.input_device_id != state.audio_manager.get_config().input_device_id {
                let _ = state.audio_manager.set_input_device(audio.input_device_id);
                crate::save_audio_session_to_disk(state);
            }
            let _ = state.config_manager.set_input_choice_settled();
        }
    }

    // buffer handed to Voicemeeter Insert already has the full chain active.
    let chain_empty = state.plugin_manager.get_instances().is_empty();
    if chain_empty {
        if let Ok(preset) = state.preset_manager.restore_auto_save() {
            let plugin_restore_t0 = Instant::now();
            let config = state.audio_manager.get_config();
            let restored_has_vst3 = preset
                .plugin_chain
                .iter()
                .any(|plugin| plugin.plugin_format == Some(crate::plugins::PluginFormat::VST3));
            let is_voicemeeter = config
                .output_device_id
                .as_deref()
                .map(|id| id.to_lowercase().contains("voicemeeter"))
                .unwrap_or(false);

            state.plugin_manager.clear();

            if restored_has_vst3 {
                safe_delay_ms = safe_delay_ms.max(VST3_STARTUP_DELAY_MS);
            }
            if is_voicemeeter {
                safe_delay_ms = safe_delay_ms.max(VOICEMEETER_STARTUP_DELAY_MS);
            }

            if audio_restored && safe_delay_ms > 0 {
                safe_start_deadline = Some(Instant::now() + Duration::from_millis(safe_delay_ms));
                // Extra guard after stream start: skip VST3 process() during fragile warmup.
                // total guard = delayed-start wait + additional post-start settling window.
                let extra_post_start_ms = if restored_has_vst3 { VST3_POST_START_SETTLE_MS } else { 0 };
                crate::plugins::processor::vst3::set_global_process_block_ms(
                    safe_delay_ms.saturating_add(extra_post_start_ms)
                );
                log::info!(
                    "{} Scheduled backend safe delayed start: {} ms (vst3={}, voicemeeter={})",
                    crate::core::threading::thread_prefix("restore/main"),
                    safe_delay_ms,
                    restored_has_vst3,
                    is_voicemeeter
                );

                if restored_has_vst3 && !is_voicemeeter {
                    if let Err(e) = state.audio_manager.toggle_monitoring(true) {
                        log::warn!("{} Failed to early-start monitoring before VST3 restore: {e}", crate::core::threading::thread_prefix("restore/main"));
                    } else {
                        monitoring_started_early = true;
                        log::info!("{} Started monitoring early before VST3 restore load phase", crate::core::threading::thread_prefix("restore/main"));
                    }
                } else {
                    log::info!("{} Automatic monitoring will remain deferred until restore completion", crate::core::threading::thread_prefix("restore/main"));
                }
            } else {
                crate::plugins::processor::vst3::set_global_process_block_ms(0);
            }

            // Collect VST3 state blobs to replay after load phase completes.
            // (Saved parameter values are not replayed for VST3/VST2/CLAP: the
            // binary state is the source of truth — see
            // PluginInstance::refresh_parameters.)
            let mut vst3_replays: Vec<(String, Option<Vec<u8>>)> = Vec::new();

            // The stream may already be running (early start) at a rate an
            // ASIO driver chose over the configured one.
            let sample_rate = state.audio_manager.processing_rate();
            let buffer_size = config.buffer_size;

            let plan = preset_load_plan(&preset);
            let infos: Vec<(PluginInfo, bool)> = plan.iter().map(|(info, saved)| (info.clone(), saved.isolated)).collect();

            // The frontend needs the total *before* the (potentially
            // multi-second, e.g. a plugin loading its own ML model)  load
            // phase below, not after — restore_session doesn't return until
            // that phase is done, so waiting for its result to learn the
            // target would only ever show it once there's nothing left to
            // show progress for. `restore_progress` events (emitted per
            // plugin inside load_plugins_parallel_results) carry the running
            // count; this carries the denominator.
            RESTORE_COUNTS.0.store(infos.len(), Ordering::Relaxed);
            crate::app_events::emit_plugin_chain_changed("restore_total", Some(&infos.len().to_string()));

            // Safe mode: plugins active when the previous run crashed come
            // back bypassed (saved state kept) so the app can start; the
            // startup warning and the tray tell the user, and un-bypassing
            // re-enables.
            let crashed_last_run = crate::core::crash_marker::startup_warning();

            let results = state
                .plugin_manager
                .load_plugins_parallel_results(infos, sample_rate, buffer_size as usize);

            log::info!(
                "{} Session restore load phase completed in {} ms",
                crate::core::threading::thread_prefix("restore/load"),
                plugin_restore_t0.elapsed().as_millis()
            );

            for ((info, saved), res) in plan.iter().zip(results) {
                let instance_id = match res {
                    Ok(id) => id,
                    Err(e) => {
                        log::warn!("{} Session restore — skipped plugin '{}': {e}", crate::core::threading::thread_prefix("restore/load"), info.name);
                        continue;
                    }
                };

                plugins_restored += 1;
                if let Some(instance) = state.plugin_manager.get_instance(&instance_id) {
                    let safe_mode = crashed_last_run.contains(&info.path);
                    if safe_mode && !saved.bypassed {
                        SAFE_BYPASSED.lock().push(instance_id.clone());
                    }
                    if safe_mode {
                        log::warn!("{} '{}' was active when the last run crashed — restored bypassed", crate::core::threading::thread_prefix("restore/load"), info.name);
                    }
                    instance.set_bypassed(saved.bypassed || safe_mode);
                    instance.set_output(saved.mix, saved.gain_db);
                    if info.format == crate::plugins::PluginFormat::VST3 {
                        vst3_replays.push((instance_id.clone(), saved.vst3_state.clone()));
                        log::debug!("{} Deferred VST3 state for '{}', will replay after load", crate::core::threading::thread_prefix("restore/load"), info.name);
                    } else {
                        apply_saved_settings(&instance, saved);
                    }
                }
            }

            sync_safe_mode_tray(app);
            if plugins_restored > 0 {
                log::info!("{} ✅ Plugin chain restored: {} plugins", crate::core::threading::thread_prefix("restore/load"), plugins_restored);
            }

            // Replay VST3 binary state on a background thread
            if !vst3_replays.is_empty() {
                state.startup.vst3_restore_ready.store(false, Ordering::Release);
                let plugin_manager = Arc::clone(&state.plugin_manager);
                let vst3_restore_ready = Arc::clone(&state.startup.vst3_restore_ready);
                let vst3_restore_ready_fallback = Arc::clone(&state.startup.vst3_restore_ready);
                let restoring_until_replayed = restoring.take();
                match std::thread::Builder::new()
                    .name("vst3-replay".to_string())
                    .spawn(move || {
                    let _restoring = restoring_until_replayed;
                    let finished = crate::core::autosave::RestoreFinishGuard::new(vst3_restore_ready);
                    log::info!(
                        "{} VST3 replay thread started ({} item(s))",
                        crate::core::threading::thread_prefix("restore/replay"),
                        vst3_replays.len()
                    );
                    // Wait a short time to let plugin load/initialization stabilise.
                    std::thread::sleep(VST3_STATE_REPLAY_DELAY);
                    for (inst_id, opt_blob) in vst3_replays.into_iter() {
                        if let Some(inst) = plugin_manager.get_instance(&inst_id) {
                            if let Some(blob) = opt_blob {
                                // set_state_binary handles COM init where required.
                                inst.set_state_binary(&blob);
                            }
                        }
                    }

                    // Only emit the startup chain-changed event after VST3 replay
                    // completes so autosave cannot capture a partially restored state.
                    drop(finished);
                    log::info!("{} VST3 replay thread finished", crate::core::threading::thread_prefix("restore/replay"));
                    crate::app_events::emit_plugin_chain_changed("restore_session_vst3_replay_done", None);
                }) {
                    Ok(_) => {}
                    Err(e) => {
                        log::error!(
                            "{} Failed to spawn VST3 replay thread: {e}; continuing without deferred replay",
                            crate::core::threading::thread_prefix("restore/replay")
                        );
                        vst3_restore_ready_fallback.store(true, Ordering::Release);
                        crate::app_events::emit_plugin_chain_changed("restore_session_vst3_replay_failed", None);
                    }
                }
            } else if plugins_restored > 0 {
                state.startup.vst3_restore_ready.store(true, Ordering::Release);
                crate::app_events::emit_plugin_chain_changed("restore_session", None);
            }
        }
    }

    // ── 3. Start stream after restore (or earlier for VST3 sessions) ─────
    //
    // ASIO COM rule: toggle_monitoring must always be called from a thread
    // that has COM initialized — the plugin host thread this restore runs
    // on (see core::host_thread). Raw std::thread::spawn threads are NOT
    // COM-initialized and will crash with STATUS_ACCESS_VIOLATION on ASIO
    // drivers.
    //
    // For VST3 restores, we now try to bring monitoring up before the plugin
    // load/replay phase so the startup order matches the manual add path more
    // closely. Voicemeeter still stays deferred because it needs its own warmup.
    let needs_deferred_start = audio_restored && safe_delay_ms > 0 && !monitoring_started_early;

    if audio_restored {
        if monitoring_started_early {
            log::info!("{} Monitoring already started early during VST3 restore", crate::core::threading::thread_prefix("restore/main"));
        } else if !needs_deferred_start {
            if let Err(e) = state.audio_manager.toggle_monitoring(true) {
                log::warn!("{} Failed to auto-start monitoring on session restore: {e}", crate::core::threading::thread_prefix("restore/main"));
            }
        } else {
            log::info!("{} Automatic monitoring deferred until the safe-start window is over", crate::core::threading::thread_prefix("restore/main"));
        }
    }

    // If VST3 replay was deferred, the background thread emits the chain event
    // after the replay completes. Otherwise, emit it immediately here.

    // No deferred VST3 replay pending (none needed, or its thread failed to
    // spawn) → the chain is complete now; save it once.
    if state.startup.vst3_restore_ready.load(Ordering::Acquire) {
        // Monitoring may have started after the plugins loaded, at a rate
        // an ASIO driver chose — bring the chain in line before saving it.
        crate::commands::audio::sync_chain_to_audio_rate(state);
        drop(restoring);
        crate::core::autosave::request_plugin_chain_autosave();
    }

    let total_ms = restore_t0.elapsed().as_millis();
    log::info!(
        "{} Session restore finished in {} ms (audio_restored={}, plugins_restored={})",
        crate::core::threading::thread_prefix("restore/main"),
        total_ms,
        audio_restored,
        plugins_restored
    );
    if total_ms > 5000 {
        log::warn!("{} Session restore is slow ({} ms). Check per-plugin load timings above to identify bottlenecks.", crate::core::threading::thread_prefix("restore/main"), total_ms);
    }

    let deferred_start_ms = match (needs_deferred_start, safe_start_deadline) {
        (true, Some(deadline)) => deadline.saturating_duration_since(Instant::now()).as_millis() as u64,
        _ => 0,
    };
    Ok(crate::SessionRestoreResult { already_restored: false, audio_restored, plugins_restored, needs_deferred_start, deferred_start_ms })
}

/// The plugins a preset can load (entries without a path/format are
/// skipped), each paired with its saved settings.
fn preset_load_plan(preset: &crate::domain::preset::Preset) -> Vec<(crate::plugins::PluginInfo, &crate::domain::preset::PresetPlugin)> {
    preset
        .plugin_chain
        .iter()
        .filter_map(|p| {
            let (Some(path), Some(format)) = (p.plugin_path.as_ref(), p.plugin_format) else {
                return None;
            };
            // Still loaded (pass-through, saved state kept for the next
            // autosave) so the chain survives a reinstall to the same path.
            if format != crate::plugins::PluginFormat::Builtin && !std::path::Path::new(path).exists() {
                log::warn!("Plugin '{}' not found at '{}' — uninstalled or moved; kept in the chain as pass-through", p.plugin_name, path);
            }
            let info = crate::plugins::PluginInfo {
                id:       p.plugin_id.clone(),
                name:     p.plugin_name.clone(),
                vendor:   p.plugin_vendor.clone().unwrap_or_default(),
                version:  p.plugin_version.clone().unwrap_or_default(),
                path:     path.clone(),
                format,
                category: p.plugin_category.clone().unwrap_or_default(),
                sub_index: p.plugin_index,
            };
            // Built-ins: the registry is the source of truth for display metadata.
            let info = match crate::plugins::addons::find(path).filter(|_| format == crate::plugins::PluginFormat::Builtin) {
                Some(d) => crate::plugins::PluginInfo { id: info.id, path: info.path, sub_index: info.sub_index, ..crate::plugins::addons::plugin_info(d) },
                None => info,
            };
            Some((info, p))
        })
        .collect()
}

/// Binary state, then parameters (parameters win where both set a value).
pub(crate) fn apply_saved_settings(instance: &crate::plugins::core::instance::PluginInstance, saved: &crate::domain::preset::PresetPlugin) {
    if let Some(ref blob) = saved.vst3_state {
        instance.set_state_binary(blob);
    }
    instance.restore_parameters(saved.plugin_version.as_deref(), &saved.parameters);
}

/// Replaces the whole chain with `preset`'s plugins and applies their
/// saved bypass, state and parameters right away (user-initiated preset
/// load; session restore defers VST3 state instead). Returns how many
/// plugins loaded.
// ponytail: clears first, so audio passes through dry while the preset
// loads; build-then-swap if that gap turns out to matter.
pub(crate) fn load_preset_into_chain(
    plugin_manager: &crate::plugins::PluginInstanceManager,
    preset: &crate::domain::preset::Preset,
    sample_rate: f64,
    block_size: usize,
) -> usize {
    // Each plugin load requests an autosave (restore_progress); without this
    // one could snapshot the cleared, half-loaded chain over autosave.json.
    // The caller's `preset_load` event saves once the chain is complete.
    let _restoring = crate::core::autosave::RestoreInProgress::begin();
    let plan = preset_load_plan(preset);
    let infos = plan.iter().map(|(info, saved)| (info.clone(), saved.isolated)).collect();
    plugin_manager.clear();
    let results = plugin_manager.load_plugins_parallel_results(infos, sample_rate, block_size);
    let mut loaded = 0;
    for ((info, saved), res) in plan.iter().zip(results) {
        match res.ok().and_then(|id| plugin_manager.get_instance(&id)) {
            Some(instance) => {
                instance.set_bypassed(saved.bypassed);
                instance.set_output(saved.mix, saved.gain_db);
                apply_saved_settings(&instance, saved);
                loaded += 1;
            }
            None => log::warn!("Preset load skipped plugin '{}'", info.name),
        }
    }
    loaded
}

/// Before this version a never-chosen input (None) meant the system default
/// mic; None now means "None (No Input)". Once per install a None input is
/// pinned to the current default mic, so upgraded and fresh installs keep
/// monitoring. Returns false when there is no default mic yet (try again
/// next launch).
fn pin_never_set_input(audio: &mut crate::audio::AudioConfig, default_input: impl FnOnce() -> Option<String>) -> bool {
    let asio_output = audio.output_device_id.as_deref().is_some_and(|id| id.starts_with("asio_"));
    if audio.input_device_id.is_some() || asio_output {
        return true;
    }
    match default_input() {
        Some(id) => {
            audio.input_device_id = Some(id);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{PluginFormat, PluginInfo, PluginInstanceManager};

    fn compressor() -> PluginInfo {
        PluginInfo {
            id: "builtin::compressor".into(),
            name: "Compressor".into(),
            vendor: String::new(),
            version: String::new(),
            path: relight_addon_compressor::ID.into(),
            format: PluginFormat::Builtin,
            category: String::new(),
            sub_index: 0,
        }
    }

    #[test]
    fn a_never_chosen_input_is_pinned_to_the_default_mic_once() {
        let pin = |input: Option<&str>, output: Option<&str>, default: Option<&str>| {
            let mut audio = crate::audio::AudioConfig {
                input_device_id: input.map(Into::into),
                output_device_id: output.map(Into::into),
                ..Default::default()
            };
            let settled = pin_never_set_input(&mut audio, || default.map(Into::into));
            (audio.input_device_id, settled)
        };
        assert_eq!(pin(None, Some("out_spk"), Some("in_mic")), (Some("in_mic".into()), true), "never chosen: default mic");
        assert_eq!(pin(Some("in_usb"), None, Some("in_mic")), (Some("in_usb".into()), true), "a chosen mic is kept");
        assert_eq!(pin(None, None, None), (None, false), "no mic yet: retry next launch");
        assert_eq!(pin(None, Some("asio_X"), Some("in_mic")), (None, true), "ASIO setups are left alone");
    }

    #[test]
    fn loading_a_preset_replaces_the_chain_and_applies_its_settings() {
        let _flag = crate::core::autosave::tests::FLAG_LOCK.lock();
        let source = Arc::new(PluginInstanceManager::new());
        let id = source.load_plugin(compressor(), 48_000.0, 512).unwrap();
        let inst = source.get_instance(&id).unwrap();
        inst.set_parameter(4, 12.0);
        inst.set_bypassed(true);
        inst.set_output(40.0, -3.0);
        let preset = crate::core::snapshot::build_chain_preset_from_manager(&source, "p");

        let target = PluginInstanceManager::new();
        target.load_plugin(compressor(), 48_000.0, 512).unwrap();
        target.load_plugin(compressor(), 48_000.0, 512).unwrap();

        assert_eq!(load_preset_into_chain(&target, &preset, 48_000.0, 512), 1);
        let chain = target.get_instances();
        assert_eq!(chain.len(), 1);
        assert!(chain[0].bypassed);
        assert_eq!(chain[0].parameters.iter().find(|p| p.id == 4).unwrap().value, 12.0);
        assert_eq!((chain[0].mix, chain[0].gain_db), (40.0, -3.0));
    }

    #[test]
    fn old_builtin_preset_round_trips_identically() {
        let _flag = crate::core::autosave::tests::FLAG_LOCK.lock();
        let preset: crate::domain::preset::Preset = serde_json::from_str(r#"{
            "name": "old", "description": "", "created_at": "2025-01-01T00:00:00Z",
            "plugin_chain": [{
                "plugin_id": "builtin::compressor", "plugin_name": "Compressor",
                "plugin_path": "builtin::compressor", "plugin_format": "builtin",
                "plugin_version": "2.8.0", "bypassed": false,
                "parameters": [{"id":0,"name":"Threshold","value":-24.0},{"id":1,"name":"Ratio","value":6.0}]
            }]
        }"#).unwrap();
        let target = Arc::new(PluginInstanceManager::new());
        assert_eq!(load_preset_into_chain(&target, &preset, 48_000.0, 512), 1);
        let chain = target.get_instances();
        let val = |id| chain[0].parameters.iter().find(|p| p.id == id).unwrap().value;
        assert_eq!((val(0), val(1)), (-24.0, 6.0));
        assert_eq!((chain[0].mix, chain[0].gain_db), (100.0, 0.0), "saved before mix/trim existed");

        let again = crate::core::snapshot::build_chain_preset_from_manager(&target, "old");
        let got: Vec<(u32, f64)> = again.plugin_chain[0].parameters.iter().map(|p| (p.id, p.value)).collect();
        let want: Vec<(u32, f64)> = chain[0].parameters.iter().map(|p| (p.id, p.value)).collect();
        assert_eq!(got, want);
        assert_eq!(again.plugin_chain[0].plugin_path.as_deref(), Some("builtin::compressor"));
    }

    #[test]
    fn old_deep_filter_preset_migrates_post_filter() {
        let _flag = crate::core::autosave::tests::FLAG_LOCK.lock();
        let preset: crate::domain::preset::Preset = serde_json::from_str(r#"{
            "name": "old", "description": "", "created_at": "2025-01-01T00:00:00Z",
            "plugin_chain": [{
                "plugin_id": "builtin::deep_filter", "plugin_name": "AI Noise Suppressor (DeepFilterNet)",
                "plugin_path": "builtin::deep_filter", "plugin_format": "builtin",
                "plugin_version": "2.8.0", "bypassed": false,
                "parameters": [{"id":0,"name":"Max Attenuation","value":30.0},{"id":1,"name":"Post-filter Threshold","value":0.2}]
            }]
        }"#).unwrap();
        let target = Arc::new(PluginInstanceManager::new());
        assert_eq!(load_preset_into_chain(&target, &preset, 48_000.0, 512), 1);
        let chain = target.get_instances();
        let val = |id| chain[0].parameters.iter().find(|p| p.id == id).unwrap().value;
        assert_eq!((val(0), val(1)), (30.0, 0.02));
        let again = crate::core::snapshot::build_chain_preset_from_manager(&target, "old");
        assert_eq!(again.plugin_chain[0].plugin_version.as_deref(), Some("2"));
    }

    #[test]
    fn unknown_addon_keeps_saved_params() {
        let _flag = crate::core::autosave::tests::FLAG_LOCK.lock();
        let preset: crate::domain::preset::Preset = serde_json::from_str(r#"{
            "name": "gone", "description": "", "created_at": "2025-01-01T00:00:00Z",
            "plugin_chain": [{
                "plugin_id": "builtin::gone", "plugin_name": "Gone",
                "plugin_path": "builtin::gone", "plugin_format": "builtin",
                "plugin_version": "7", "bypassed": false,
                "parameters": [{"id":0,"name":"X","value":3.0}]
            }]
        }"#).unwrap();
        let target = Arc::new(PluginInstanceManager::new());
        let mut cur = preset;
        for _ in 0..2 {
            assert_eq!(load_preset_into_chain(&target, &cur, 48_000.0, 512), 1);
            let inst = target.get_instances_arc();
            match inst[0].get_crash_status() {
                crate::plugins::core::crash_protection::PluginStatus::Error(m) => {
                    assert_eq!(m, "add-on 'builtin::gone' is not available in this version")
                }
                s => panic!("status {s:?}"),
            }
            cur = crate::core::snapshot::build_chain_preset_from_manager(&target, "gone");
            let e = &cur.plugin_chain[0];
            assert_eq!(e.plugin_version.as_deref(), Some("7"));
            assert_eq!(e.parameters.len(), 1);
            assert_eq!((e.parameters[0].id, e.parameters[0].name.as_str(), e.parameters[0].value), (0, "X", 3.0));
        }
    }

    #[test]
    fn resave_writes_current_addon_version() {
        let _flag = crate::core::autosave::tests::FLAG_LOCK.lock();
        let preset: crate::domain::preset::Preset = serde_json::from_str(r#"{
            "name": "old", "description": "", "created_at": "2025-01-01T00:00:00Z",
            "plugin_chain": [{
                "plugin_id": "builtin::compressor", "plugin_name": "Compressor",
                "plugin_path": "builtin::compressor", "plugin_format": "builtin",
                "plugin_version": "2.8.0", "bypassed": false, "parameters": []
            }]
        }"#).unwrap();
        let target = Arc::new(PluginInstanceManager::new());
        load_preset_into_chain(&target, &preset, 48_000.0, 512);
        let again = crate::core::snapshot::build_chain_preset_from_manager(&target, "old");
        assert_eq!(again.plugin_chain[0].plugin_version.as_deref(), Some("1"));
    }
}
