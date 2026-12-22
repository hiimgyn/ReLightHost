//! MIDI control input: Control Change / Note / Program Change messages mapped
//! to app actions. Control only — nothing is routed into plugins.
//!
//! midir calls back on its own thread; that callback only parses and queues.
//! One worker thread ("midi-control") applies the mappings, so neither the
//! driver callback nor the audio thread ever waits on a plugin.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use midir::{Ignore, MidiInput, MidiInputConnection};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Wry};

use super::{Action, PluginSlot};
use crate::AppState;

/// `ControlConfig::midi_input` value meaning "every input device".
pub const ALL_INPUTS: &str = "*";

/// Parameter moves are applied at most this often per (plugin, parameter).
const PARAM_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MidiKind {
    Cc,
    Note,
    Program,
}

/// What a mapping listens for. `channel` is 0-based; `number` is the
/// controller, note or program number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiTrigger {
    pub kind: MidiKind,
    pub channel: u8,
    pub number: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MidiEvent {
    pub trigger: MidiTrigger,
    /// CC: its value. Note: 127 on, 0 off. Program Change: 127.
    pub value: u8,
}

impl MidiEvent {
    /// A button going down (CC at or above the midpoint, note on, program change).
    fn pressed(&self) -> bool {
        self.value >= 64
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MidiTarget {
    Mute,
    ChainBypass,
    /// `toggle`: flip on each press. Otherwise follow the control:
    /// bypassed while it is at or above the midpoint / the note is held.
    PluginBypass { slot: PluginSlot, toggle: bool },
    /// 0..=127 scaled onto the parameter's own range.
    PluginParam {
        slot: PluginSlot,
        param_id: u32,
        /// For display only.
        #[serde(default)]
        param_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MidiMapping {
    pub trigger: MidiTrigger,
    pub target: MidiTarget,
}

/// One channel-voice message; None for everything this module ignores
/// (pitch bend, aftertouch, system messages, channel-mode CCs 120-127).
pub fn parse(bytes: &[u8]) -> Option<MidiEvent> {
    let (&status, data) = bytes.split_first()?;
    let data1 = *data.first()? & 0x7F;
    let data2 = data.get(1).map(|b| b & 0x7F);
    let (kind, value) = match status & 0xF0 {
        0xB0 if data1 < 120 => (MidiKind::Cc, data2?),
        0x90 => (MidiKind::Note, if data2? > 0 { 127 } else { 0 }),
        0x80 => (MidiKind::Note, 0),
        0xC0 => (MidiKind::Program, 127),
        _ => return None,
    };
    Some(MidiEvent { trigger: MidiTrigger { kind, channel: status & 0x0F, number: data1 }, value })
}

/// A 7-bit controller value on a parameter's `min..=max` range.
pub fn scale(value: u8, min: f64, max: f64) -> f64 {
    min + (max - min) * f64::from(value.min(127)) / 127.0
}

pub fn targets_for(mappings: &[MidiMapping], trigger: MidiTrigger) -> impl Iterator<Item = &MidiTarget> {
    mappings.iter().filter(move |m| m.trigger == trigger).map(|m| &m.target)
}

/// Adds a learned mapping; a target has one trigger, so its old one goes.
pub fn learn_into(mappings: &mut Vec<MidiMapping>, trigger: MidiTrigger, target: MidiTarget) {
    mappings.retain(|m| m.target != target);
    mappings.push(MidiMapping { trigger, target });
}

/// Last-value-wins buffer for parameter moves: a fast knob sends hundreds
/// of messages a second, the plugin gets one per `PARAM_INTERVAL`.
struct Coalescer {
    pending: HashMap<(PluginSlot, u32), u8>,
    last_flush: Instant,
}

impl Coalescer {
    fn push(&mut self, slot: PluginSlot, param_id: u32, value: u8) {
        self.pending.insert((slot, param_id), value);
    }

    /// How long until the pending values are due (None: nothing pending).
    fn wait(&self, now: Instant) -> Option<Duration> {
        (!self.pending.is_empty()).then(|| (self.last_flush + PARAM_INTERVAL).saturating_duration_since(now))
    }

    fn take_due(&mut self, now: Instant) -> Option<HashMap<(PluginSlot, u32), u8>> {
        (self.wait(now)? == Duration::ZERO).then(|| {
            self.last_flush = now;
            std::mem::take(&mut self.pending)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MidiState {
    Off,
    Connected,
    /// The saved device (or, for "all", any device) is not plugged in.
    Missing,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct MidiStatus {
    pub state: MidiState,
    pub connected: Vec<String>,
    pub error: Option<String>,
}

static EVENTS: OnceLock<Sender<MidiEvent>> = OnceLock::new();
static CONNECTIONS: Mutex<Vec<MidiInputConnection<()>>> = Mutex::new(Vec::new());
static STATUS: Mutex<MidiStatus> = Mutex::new(MidiStatus { state: MidiState::Off, connected: Vec::new(), error: None });
/// The target waiting for the next control the user moves.
static LEARN: Mutex<Option<MidiTarget>> = Mutex::new(None);

pub fn status() -> MidiStatus {
    STATUS.lock().clone()
}

pub fn learning() -> bool {
    LEARN.lock().is_some()
}

pub fn set_learn(target: Option<MidiTarget>) {
    *LEARN.lock() = target;
}

/// Names of the MIDI inputs present right now.
pub fn list_inputs() -> Result<Vec<String>, String> {
    let input = MidiInput::new("ReLightHost").map_err(|e| e.to_string())?;
    Ok(input.ports().iter().filter_map(|p| input.port_name(p).ok()).collect())
}

/// Closes every open input and opens `wanted` (see `ControlConfig::midi_input`)
/// afresh — also how a re-plugged device is picked up again.
pub fn reconnect(wanted: Option<&str>) -> MidiStatus {
    let mut connections = CONNECTIONS.lock();
    connections.clear();
    let mut status = MidiStatus { state: MidiState::Off, connected: Vec::new(), error: None };
    if let (Some(wanted), Some(events)) = (wanted, EVENTS.get()) {
        // midir's connect() consumes the MidiInput: one per port.
        let count = MidiInput::new("ReLightHost").map(|i| i.port_count()).unwrap_or(0);
        for index in 0..count {
            let Ok(mut input) = MidiInput::new("ReLightHost") else { continue };
            let ports = input.ports();
            let Some(port) = ports.get(index) else { continue };
            let Ok(name) = input.port_name(port) else { continue };
            if wanted != ALL_INPUTS && wanted != name {
                continue;
            }
            input.ignore(Ignore::All); // no sysex / clock / active sensing
            let events = events.clone();
            let opened = input.connect(
                port,
                "relighthost-control",
                move |_time, bytes, _| {
                    if let Some(event) = parse(bytes) {
                        let _ = events.send(event);
                    }
                },
                (),
            );
            match opened {
                Ok(connection) => {
                    connections.push(connection);
                    status.connected.push(name);
                }
                Err(e) => status.error = Some(format!("{name}: {e}")),
            }
        }
        status.state = match (status.connected.is_empty(), &status.error) {
            (false, _) => MidiState::Connected,
            (true, Some(_)) => MidiState::Error,
            (true, None) => MidiState::Missing,
        };
    }
    log::info!("MIDI control input: {:?} {:?}", status.state, status.connected);
    *STATUS.lock() = status.clone();
    status
}

/// Starts the worker thread and opens the saved input, if any.
pub fn init(app: AppHandle<Wry>, wanted: Option<&str>) {
    let (tx, rx) = mpsc::channel::<MidiEvent>();
    if EVENTS.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("midi-control".into()).spawn(move || {
        let state = app.state::<AppState>().inner().clone();
        let mut params = Coalescer { pending: HashMap::new(), last_flush: Instant::now() };
        let mut ranges = HashMap::new();
        loop {
            let event = match params.wait(Instant::now()) {
                None => match rx.recv() {
                    Ok(event) => Some(event),
                    Err(_) => return,
                },
                Some(wait) => match rx.recv_timeout(wait) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
            };
            if let Some(event) = event {
                handle_event(&app, &state, event, &mut params);
            }
            if let Some(batch) = params.take_due(Instant::now()) {
                apply_params(&state, batch, &mut ranges);
            }
        }
    });
    if let Err(e) = spawned {
        log::error!("Failed to start the MIDI control thread: {e}");
        return;
    }
    if wanted.is_some() {
        reconnect(wanted);
    }
}

fn handle_event(app: &AppHandle<Wry>, state: &AppState, event: MidiEvent, params: &mut Coalescer) {
    // Learn takes the first control that goes down (not a button release).
    if event.value > 0 {
        let armed = LEARN.lock().take(); // lock released before saving
        if let Some(target) = armed {
            if let Err(e) = state.config_manager.update_control(|c| learn_into(&mut c.midi_mappings, event.trigger, target)) {
                log::warn!("Failed to save MIDI mapping: {e}");
            }
            let _ = app.emit("midi-mapping-learned", ());
            return;
        }
    }
    let mappings = state.config_manager.get_control().midi_mappings;
    for target in targets_for(&mappings, event.trigger) {
        match target {
            MidiTarget::Mute if event.pressed() => super::run_action(app, Action::ToggleMute),
            MidiTarget::ChainBypass if event.pressed() => super::run_action(app, Action::ToggleChainBypass),
            MidiTarget::Mute | MidiTarget::ChainBypass => {}
            MidiTarget::PluginBypass { slot, toggle } => {
                if *toggle && !event.pressed() {
                    continue;
                }
                let (state, slot, toggle, on) = (state.clone(), slot.clone(), *toggle, event.pressed());
                // Un-bypassing flushes VST3/VST2 buffers: a host-thread call.
                crate::core::host_thread::post(move || {
                    let (instances, keys) = super::chain_with_keys(&state);
                    let Some(instance) = super::resolve_slot(&keys, &slot).map(|i| &instances[i]) else { return };
                    instance.set_bypassed(if toggle { !instance.is_bypassed() } else { on });
                    crate::app_events::emit_plugin_chain_changed("bypass", Some(instance.instance_id()));
                });
            }
            MidiTarget::PluginParam { slot, param_id, .. } => params.push(slot.clone(), *param_id, event.value),
        }
    }
}

/// On the worker thread: `set_parameter` hops to the plugin host thread
/// itself where the format needs it, and waiting for that here is what
/// keeps a busy host from being flooded (newer values pile up in the
/// coalescer meanwhile).
fn apply_params(state: &AppState, batch: HashMap<(PluginSlot, u32), u8>, ranges: &mut HashMap<(String, u32), Option<(f64, f64)>>) {
    let (instances, keys) = super::chain_with_keys(state);
    for ((slot, param_id), value) in batch {
        let Some(instance) = super::resolve_slot(&keys, &slot).map(|i| &instances[i]) else { continue };
        // Instance ids are never reused within a run, so a range read once stays valid.
        let range = *ranges.entry((instance.instance_id().to_string(), param_id)).or_insert_with(|| {
            instance.refresh_parameters().iter().find(|p| p.param.id == param_id).map(|p| (p.param.min, p.param.max))
        });
        if let Some((min, max)) = range {
            instance.set_parameter(param_id, scale(value, min, max));
            crate::app_events::emit_plugin_chain_changed("parameter_update", Some(instance.instance_id()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(kind: MidiKind, channel: u8, number: u8) -> MidiTrigger {
        MidiTrigger { kind, channel, number }
    }

    #[test]
    fn parses_cc_note_and_program_change() {
        assert_eq!(parse(&[0xB2, 7, 100]), Some(MidiEvent { trigger: trigger(MidiKind::Cc, 2, 7), value: 100 }));
        assert_eq!(parse(&[0x90, 60, 1]), Some(MidiEvent { trigger: trigger(MidiKind::Note, 0, 60), value: 127 }));
        assert_eq!(parse(&[0x9F, 60, 0]).unwrap().value, 0, "note on with velocity 0 is a note off");
        assert_eq!(parse(&[0x80, 60, 64]), Some(MidiEvent { trigger: trigger(MidiKind::Note, 0, 60), value: 0 }));
        assert_eq!(parse(&[0xC5, 12]), Some(MidiEvent { trigger: trigger(MidiKind::Program, 5, 12), value: 127 }));
    }

    #[test]
    fn ignores_everything_else_and_truncated_messages() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[0xB0, 7]), None, "CC without its value");
        assert_eq!(parse(&[0x90]), None);
        assert_eq!(parse(&[0xB0, 123, 0]), None, "channel-mode message (all notes off)");
        assert_eq!(parse(&[0xE0, 0, 64]), None, "pitch bend");
        assert_eq!(parse(&[0xF8]), None, "clock");
        assert_eq!(parse(&[0xF0, 1, 2, 0xF7]), None, "sysex");
    }

    #[test]
    fn scales_the_7_bit_value_onto_the_parameter_range() {
        assert_eq!(scale(0, -24.0, 24.0), -24.0);
        assert_eq!(scale(127, -24.0, 24.0), 24.0);
        assert_eq!(scale(127, 0.0, 1.0), 1.0);
        assert!((scale(64, 0.0, 1.0) - 64.0 / 127.0).abs() < 1e-12);
        assert_eq!(scale(200, 0.0, 1.0), 1.0, "out-of-range input is clamped");
        assert_eq!(scale(50, 3.0, 3.0), 3.0);
    }

    #[test]
    fn lookup_matches_kind_channel_and_number() {
        let cc7 = trigger(MidiKind::Cc, 0, 7);
        let mappings = vec![
            MidiMapping { trigger: cc7, target: MidiTarget::Mute },
            MidiMapping { trigger: trigger(MidiKind::Note, 0, 7), target: MidiTarget::ChainBypass },
            MidiMapping { trigger: cc7, target: MidiTarget::ChainBypass },
        ];
        assert_eq!(targets_for(&mappings, cc7).collect::<Vec<_>>(), [&MidiTarget::Mute, &MidiTarget::ChainBypass]);
        assert_eq!(targets_for(&mappings, trigger(MidiKind::Cc, 1, 7)).count(), 0, "other channel");
        assert_eq!(targets_for(&mappings, trigger(MidiKind::Cc, 0, 8)).count(), 0);
    }

    #[test]
    fn learning_a_target_again_replaces_its_trigger() {
        let mut mappings = Vec::new();
        learn_into(&mut mappings, trigger(MidiKind::Cc, 0, 1), MidiTarget::Mute);
        learn_into(&mut mappings, trigger(MidiKind::Cc, 0, 2), MidiTarget::ChainBypass);
        learn_into(&mut mappings, trigger(MidiKind::Note, 3, 40), MidiTarget::Mute);
        assert_eq!(mappings.len(), 2);
        assert_eq!(targets_for(&mappings, trigger(MidiKind::Note, 3, 40)).next(), Some(&MidiTarget::Mute));
        assert_eq!(targets_for(&mappings, trigger(MidiKind::Cc, 0, 1)).count(), 0);
    }

    #[test]
    fn coalescer_keeps_the_last_value_and_flushes_at_most_every_interval() {
        let slot = PluginSlot { path: "eq.vst3".into(), sub_index: 0, occurrence: 0 };
        let start = Instant::now();
        let mut c = Coalescer { pending: HashMap::new(), last_flush: start };
        assert_eq!(c.wait(start), None, "idle: the worker blocks until a message arrives");
        assert!(c.take_due(start + PARAM_INTERVAL).is_none());

        c.push(slot.clone(), 1, 10);
        c.push(slot.clone(), 1, 90);
        c.push(slot.clone(), 2, 5);
        assert_eq!(c.wait(start + Duration::from_millis(4)), Some(Duration::from_millis(6)));
        assert!(c.take_due(start + Duration::from_millis(4)).is_none(), "too soon after the last flush");

        let due = start + PARAM_INTERVAL;
        let batch = c.take_due(due).expect("due");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[&(slot.clone(), 1)], 90, "last value wins");

        c.push(slot, 1, 91);
        assert!(c.take_due(due + Duration::from_millis(9)).is_none());
        assert!(c.take_due(due + PARAM_INTERVAL).is_some());
    }

    #[test]
    fn old_mappings_without_optional_fields_load() {
        let m: MidiMapping = serde_json::from_str(
            r#"{"trigger":{"kind":"cc","channel":0,"number":7},"target":{"type":"plugin_param","slot":{"path":"eq.vst3"},"param_id":3}}"#,
        )
        .unwrap();
        assert_eq!(
            m.target,
            MidiTarget::PluginParam { slot: PluginSlot { path: "eq.vst3".into(), sub_index: 0, occurrence: 0 }, param_id: 3, param_name: String::new() }
        );
    }
}
