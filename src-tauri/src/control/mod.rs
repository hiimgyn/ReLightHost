//! App-level control input: global hotkeys (this file) and MIDI (`midi`).
//! Nothing here runs on the audio thread; actions go through the same
//! thread-safe manager calls the tray menu uses.

pub mod midi;

use std::collections::BTreeMap;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Wry};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    ToggleMute,
    ToggleLoopback,
    ToggleChainBypass,
    ReloadAudio,
    ToggleWindow,
}

/// A chain slot that survives restarts: instance ids are a per-run counter,
/// so a plugin is named by its file (+ index inside it) and which copy of
/// that plugin it is in chain order (0 = first).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PluginSlot {
    pub path: String,
    #[serde(default)]
    pub sub_index: u32,
    #[serde(default)]
    pub occurrence: usize,
}

/// Everything this module persists (inside config.json, all off by default).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ControlConfig {
    /// Action -> accelerator such as "Ctrl+Alt+KeyM".
    #[serde(default)]
    pub hotkeys: BTreeMap<Action, String>,
    /// None = MIDI off, `midi::ALL_INPUTS` = every device, else a device name.
    #[serde(default)]
    pub midi_input: Option<String>,
    #[serde(default)]
    pub midi_mappings: Vec<midi::MidiMapping>,
    /// Some while the whole chain is bypassed: the plugins that were active
    /// before, to un-bypass on the next toggle.
    #[serde(default)]
    pub chain_bypass_restore: Option<Vec<PluginSlot>>,
}

/// `(path, sub_index)` of every plugin, in chain order.
pub(crate) type ChainKeys = Vec<(String, u32)>;

pub(crate) fn slot_of(chain: &[(String, u32)], index: usize) -> Option<PluginSlot> {
    let key = chain.get(index)?;
    Some(PluginSlot {
        path: key.0.clone(),
        sub_index: key.1,
        occurrence: chain[..index].iter().filter(|k| *k == key).count(),
    })
}

/// Chain index of `slot`, or None when that plugin is no longer in the chain.
pub(crate) fn resolve_slot(chain: &[(String, u32)], slot: &PluginSlot) -> Option<usize> {
    chain
        .iter()
        .enumerate()
        .filter(|(_, k)| k.0 == slot.path && k.1 == slot.sub_index)
        .nth(slot.occurrence)
        .map(|(i, _)| i)
}

/// The live chain as instances plus their slot keys (same order).
pub(crate) fn chain_with_keys(state: &AppState) -> (Vec<std::sync::Arc<crate::plugins::instance::PluginInstance>>, ChainKeys) {
    let instances = state.plugin_manager.get_instances_arc();
    let keys = instances
        .iter()
        .map(|i| {
            let info = i.get_info();
            (info.path, info.sub_index)
        })
        .collect();
    (instances, keys)
}

/// A usable global hotkey: parses, and has a modifier unless it is a
/// function key (a bare letter would be taken away from every other app).
pub fn validate_hotkey(accelerator: &str) -> Result<Shortcut, String> {
    let shortcut: Shortcut = accelerator.parse().map_err(|e| format!("Invalid shortcut '{accelerator}': {e}"))?;
    let key = shortcut.key.to_string();
    let is_function_key = key.strip_prefix('F').is_some_and(|n| n.parse::<u8>().is_ok());
    if shortcut.mods.is_empty() && !is_function_key {
        return Err(format!("'{accelerator}' needs Ctrl, Alt, Shift or Win (only F-keys work alone)"));
    }
    Ok(shortcut)
}

/// Why each configured hotkey is not active (parse error, taken by another app).
static HOTKEY_ERRORS: Mutex<BTreeMap<Action, String>> = Mutex::new(BTreeMap::new());

pub(crate) fn hotkey_errors() -> BTreeMap<Action, String> {
    HOTKEY_ERRORS.lock().clone()
}

fn register_hotkey(app: &AppHandle<Wry>, action: Action, accelerator: &str) -> Result<(), String> {
    let shortcut = validate_hotkey(accelerator)?;
    app.global_shortcut()
        .on_shortcut(shortcut, move |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                run_action(app, action);
            }
        })
        .map_err(|e| format!("Could not register '{accelerator}' (in use by another app?): {e}"))
}

/// Assigns (or, with an empty string, clears) the hotkey of `action`. On
/// failure the previous hotkey stays in place and the reason is returned.
pub(crate) fn set_hotkey(app: &AppHandle<Wry>, action: Action, accelerator: &str) -> Result<(), String> {
    let state = app.state::<AppState>();
    let old = state.config_manager.get_control().hotkeys.get(&action).cloned();
    if let Some(shortcut) = old.as_deref().and_then(|o| o.parse::<Shortcut>().ok()) {
        let _ = app.global_shortcut().unregister(shortcut); // was never registered if it had failed
    }
    if !accelerator.is_empty() {
        if let Err(e) = register_hotkey(app, action, accelerator) {
            if let Some(old) = &old {
                let _ = register_hotkey(app, action, old);
            }
            return Err(e);
        }
    }
    HOTKEY_ERRORS.lock().remove(&action);
    state
        .config_manager
        .update_control(|c| {
            if accelerator.is_empty() {
                c.hotkeys.remove(&action);
            } else {
                c.hotkeys.insert(action, accelerator.to_string());
            }
        })
        .map_err(|e| format!("Failed to save hotkey: {e}"))
}

/// Startup: registers the saved hotkeys and opens the saved MIDI input.
/// Failures are kept for the Settings page, never raised.
pub fn init(app: &AppHandle<Wry>) {
    let control = app.state::<AppState>().config_manager.get_control();
    for (action, accelerator) in &control.hotkeys {
        if let Err(e) = register_hotkey(app, *action, accelerator) {
            log::warn!("Hotkey for {action:?} not active: {e}");
            HOTKEY_ERRORS.lock().insert(*action, e);
        }
    }
    midi::init(app.clone(), control.midi_input.as_deref());
}

/// Runs `action` — from a hotkey or a MIDI mapping, on any thread.
pub(crate) fn run_action(app: &AppHandle<Wry>, action: Action) {
    let app = app.clone();
    // Tray menu items and the window are main-thread objects.
    crate::app_events::run_on_main_thread(move || {
        let state = app.state::<AppState>();
        match action {
            Action::ToggleMute => {
                let muted = !state.audio_manager.is_muted();
                state.audio_manager.set_muted(muted);
                if let Some(tray) = app.try_state::<crate::TrayState>() {
                    crate::bootstrap::tray::sync_audio_tray_state(&app, &tray, muted);
                }
                crate::save_audio_session_to_disk(&state);
            }
            Action::ToggleLoopback => {
                let enabled = !state.audio_manager.is_loopback_enabled();
                if let Err(e) = state.audio_manager.set_loopback(enabled) {
                    log::warn!("Monitor output toggle failed: {e}");
                    return;
                }
                let _ = app.emit("tray-loopback-changed", enabled);
                if let Some(tray) = app.try_state::<crate::TrayState>() {
                    crate::bootstrap::tray::sync_loopback_tray_state(&tray, enabled);
                }
                crate::save_audio_session_to_disk(&state);
            }
            Action::ReloadAudio => {
                // Off the UI thread: restarting an ASIO stream can take a while.
                let state = state.inner().clone();
                let app = app.clone();
                crate::core::host_thread::post(move || {
                    let result = crate::commands::audio::reload_audio_on_host(&state);
                    if let Err(e) = &result {
                        log::warn!("Audio reload failed: {e}");
                    }
                    let _ = app.emit("tray-audio-reloaded", result.is_ok());
                });
            }
            Action::ToggleChainBypass => {
                // Un-bypassing flushes VST3/VST2 buffers: a host-thread call.
                let state = state.inner().clone();
                crate::core::host_thread::post(move || toggle_chain_bypass(&state));
            }
            Action::ToggleWindow => {
                if let Some(win) = app.get_webview_window("main") {
                    let shown = win.is_visible().unwrap_or(false) && !win.is_minimized().unwrap_or(false);
                    if shown {
                        let _ = win.emit("rh:window-visibility", false);
                        let _ = win.hide();
                    } else {
                        let _ = win.show();
                        let _ = win.unminimize();
                        let _ = win.set_focus();
                        let _ = win.emit("rh:window-visibility", true);
                    }
                }
            }
        }
    });
}

/// There is no chain-level bypass: the first call bypasses every active
/// plugin and remembers which ones; the next un-bypasses exactly those.
/// The remembered set is saved, so it also works across a restart.
fn toggle_chain_bypass(state: &AppState) {
    let (instances, keys) = chain_with_keys(state);
    let restore = match state.config_manager.get_control().chain_bypass_restore {
        Some(slots) => {
            for slot in &slots {
                if let Some(i) = resolve_slot(&keys, slot) {
                    instances[i].set_bypassed(false);
                }
            }
            None
        }
        None => {
            let active: Vec<usize> = (0..instances.len()).filter(|&i| !instances[i].is_bypassed()).collect();
            if active.is_empty() {
                return; // nothing to bypass, so nothing to restore later
            }
            for &i in &active {
                instances[i].set_bypassed(true);
            }
            Some(active.into_iter().filter_map(|i| slot_of(&keys, i)).collect())
        }
    };
    if let Err(e) = state.config_manager.update_control(|c| c.chain_bypass_restore = restore) {
        log::warn!("Failed to save chain bypass state: {e}");
    }
    crate::app_events::emit_plugin_chain_changed("bypass", None);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(paths: &[&str]) -> ChainKeys {
        paths.iter().map(|p| (p.to_string(), 0)).collect()
    }

    #[test]
    fn hotkeys_need_a_modifier_unless_they_are_function_keys() {
        assert!(validate_hotkey("Ctrl+Alt+KeyM").is_ok());
        assert!(validate_hotkey("Shift+F5").is_ok());
        assert!(validate_hotkey("F13").is_ok());
        assert!(validate_hotkey("KeyM").is_err(), "a bare letter would be stolen from every app");
        assert!(validate_hotkey("KeyF").is_err());
        assert!(validate_hotkey("Ctrl+NotAKey").is_err());
        assert!(validate_hotkey("Ctrl+KeyA+KeyB").is_err());
        assert!(validate_hotkey("").is_err());
    }

    #[test]
    fn a_slot_follows_its_plugin_through_reorders_of_other_plugins() {
        let before = chain(&["a.vst3", "eq.vst3", "b.vst3", "eq.vst3"]);
        let second_eq = slot_of(&before, 3).unwrap();
        assert_eq!(second_eq, PluginSlot { path: "eq.vst3".into(), sub_index: 0, occurrence: 1 });
        assert_eq!(resolve_slot(&before, &second_eq), Some(3));
        let reordered = chain(&["eq.vst3", "b.vst3", "eq.vst3", "a.vst3"]);
        assert_eq!(resolve_slot(&reordered, &second_eq), Some(2));
        let removed = chain(&["a.vst3", "eq.vst3"]);
        assert_eq!(resolve_slot(&removed, &second_eq), None, "the second copy is gone");
        assert_eq!(slot_of(&before, 9), None);
    }

    #[test]
    fn sub_index_tells_plugins_in_one_file_apart() {
        let keys: ChainKeys = vec![("multi.clap".into(), 0), ("multi.clap".into(), 1)];
        let slot = slot_of(&keys, 1).unwrap();
        assert_eq!((slot.sub_index, slot.occurrence), (1, 0));
        assert_eq!(resolve_slot(&keys, &slot), Some(1));
    }

    #[test]
    fn control_config_defaults_to_everything_off() {
        let c: ControlConfig = serde_json::from_str("{}").unwrap();
        assert!(c.hotkeys.is_empty() && c.midi_input.is_none() && c.midi_mappings.is_empty());
        assert!(c.chain_bypass_restore.is_none());
    }

    #[test]
    fn control_config_round_trips() {
        let mut c = ControlConfig::default();
        c.hotkeys.insert(Action::ToggleMute, "Ctrl+Alt+KeyM".into());
        c.midi_input = Some(midi::ALL_INPUTS.into());
        c.midi_mappings.push(midi::MidiMapping {
            trigger: midi::MidiTrigger { kind: midi::MidiKind::Cc, channel: 0, number: 7 },
            target: midi::MidiTarget::PluginParam {
                slot: PluginSlot { path: "eq.vst3".into(), sub_index: 0, occurrence: 1 },
                param_id: 3,
                param_name: "Gain".into(),
            },
        });
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains(r#""toggle_mute":"Ctrl+Alt+KeyM""#), "{json}");
        let back: ControlConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.hotkeys, c.hotkeys);
        assert_eq!(back.midi_mappings, c.midi_mappings);
    }
}
