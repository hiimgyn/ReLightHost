use std::collections::BTreeMap;

use crate::control::midi::{self, MidiMapping, MidiStatus, MidiTarget};
use crate::control::Action;
use crate::AppState;

#[derive(serde::Serialize)]
pub struct ControlSettings {
    hotkeys: BTreeMap<Action, String>,
    /// Saved hotkeys that are not active, with the reason.
    hotkey_errors: BTreeMap<Action, String>,
    midi_input: Option<String>,
    midi_status: MidiStatus,
    midi_mappings: Vec<MidiMapping>,
    midi_learning: bool,
}

#[tauri::command]
pub fn get_control_settings(state: tauri::State<AppState>) -> ControlSettings {
    let control = state.config_manager.get_control();
    ControlSettings {
        hotkeys: control.hotkeys,
        hotkey_errors: crate::control::hotkey_errors(),
        midi_input: control.midi_input,
        midi_status: midi::status(),
        midi_mappings: control.midi_mappings,
        midi_learning: midi::learning(),
    }
}

/// An empty `accelerator` clears the hotkey. Fails (and keeps the previous
/// one) when the shortcut is invalid or another app already holds it.
#[tauri::command(async)]
pub fn set_hotkey(app: tauri::AppHandle, action: Action, accelerator: String) -> Result<(), String> {
    crate::control::set_hotkey(&app, action, accelerator.trim())
}

#[derive(serde::Serialize)]
pub struct MidiInputs {
    inputs: Vec<String>,
    status: MidiStatus,
}

/// Re-scans the MIDI inputs (called when the device list opens) and
/// re-opens the configured one, so a re-plugged device works again.
#[tauri::command(async)]
pub fn list_midi_inputs(state: tauri::State<AppState>) -> Result<MidiInputs, String> {
    let inputs = midi::list_inputs()?;
    let status = midi::reconnect(state.config_manager.get_control().midi_input.as_deref());
    Ok(MidiInputs { inputs, status })
}

/// `None` turns MIDI control off; `"*"` listens on every input.
#[tauri::command(async)]
pub fn set_midi_input(state: tauri::State<AppState>, device: Option<String>) -> Result<MidiStatus, String> {
    state
        .config_manager
        .update_control(|c| c.midi_input = device.clone())
        .map_err(|e| format!("Failed to save MIDI input: {e}"))?;
    midi::set_learn(None);
    Ok(midi::reconnect(device.as_deref()))
}

/// Arms learn mode: the next control moved is mapped to `target` and
/// "midi-mapping-learned" is emitted. `None` cancels.
#[tauri::command]
pub fn midi_learn(target: Option<MidiTarget>) {
    midi::set_learn(target);
}

#[tauri::command]
pub fn remove_midi_mapping(state: tauri::State<AppState>, index: usize) -> Result<(), String> {
    state
        .config_manager
        .update_control(|c| {
            if index < c.midi_mappings.len() {
                c.midi_mappings.remove(index);
            }
        })
        .map_err(|e| format!("Failed to save MIDI mappings: {e}"))
}
