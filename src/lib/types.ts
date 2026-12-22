// Audio Types
export interface AudioStatus {
  is_monitoring: boolean;
  is_muted: boolean;
  loopback_enabled: boolean;
  sample_rate: number;
  buffer_size: number;
  cpu_usage: number;
  latency_ms: number;
  /** Glitch counters, in frames, since monitoring last started. */
  underrun_count?: number;
  overrun_count?: number;
  trimmed_frames?: number;
  /** Set when the running device failed and monitoring was stopped. */
  stream_error?: string | null;
  /** Delay the plugin chain adds on top of latency_ms. */
  plugin_latency_ms?: number;
  /** Output loudness over the last 400 ms / 3 s, in LUFS; -70 = silence. */
  momentary_lufs?: number;
  short_term_lufs?: number;
}

export interface AudioConfig {
  sample_rate: number;
  buffer_size: number;
  output_device_id: string | null;
  input_device_id: string | null;
  virtual_output_device_id: string | null;
  /** 0-based index of the first channel of the input stereo pair (e.g. 2 = channels 3-4). */
  input_channel_offset: number;
  /** 0-based index of the first channel of the output stereo pair. */
  output_channel_offset: number;
}

export interface AudioDeviceInfo {
  id: string;
  name: string;
  is_default: boolean;
  input_channels: number;
  output_channels: number;
  host_type: string; // ASIO, WASAPI, DirectSound, CoreAudio, ALSA, JACK
}

// Plugin Types
export type PluginFormat = 'clap' | 'vst3' | 'vst' | 'builtin';

export interface PluginInfo {
  id: string;
  name: string;
  manufacture: string;
  version: string;
  path: string;
  format: PluginFormat;
  category: string;
  /** Which plugin inside a multi-plugin CLAP/VST3 file. */
  sub_index?: number;
}

export interface PluginParameter {
  id: number;
  name: string;
  value: number;
  min: number;
  max: number;
  default: number;
  /** Generic parameter panel only: the plugin's own text for the value, its unit, and its step count (0 = continuous). */
  text?: string;
  unit?: string;
  steps?: number;
}

/** Result of closing several plugin GUIs at once (see `close_plugins`). */
export interface LaunchPluginsResult {
  ok_count: number;
  skipped_count: number;
  errors: string[];
}

export interface PluginInstanceInfo {
  instance_id: string;
  plugin_id: string;
  name: string;
  manufacture: string;
  version: string;
  path: string;
  format: PluginFormat;
  category: string;
  bypassed: boolean;
  parameters: PluginParameter[];
  /** True while the native GUI window is open */
  gui_open: boolean;
  sub_index?: number;
  /** Wet share of the slot's output in percent (100 = plugin only). */
  mix?: number;
  /** Output trim in dB. */
  gain_db?: number;
  /** A/B: the B slot is the live one. */
  ab_b?: boolean;
  /** Hosted in its own process: its crashes cannot take the app down. */
  isolated?: boolean;
}

export interface SystemStats {
  cpu_percent: number;
  ram_percent: number;
  ram_used_mb: number;
  ram_total_mb: number;
}

// Crash Protection Types
export type PluginStatus = 
  | { type: 'Ok' }
  | { type: 'Crashed'; data: string }
  | { type: 'Timeout'; data: { secs: number; nanos: number } }
  | { type: 'Error'; data: string };

export interface PluginCrashStatusItem {
  instance_id: string;
  status: PluginStatus;
}

export interface PluginChainChangedEvent {
  reason: string;
  instance_id: string | null;
}

// VU Meter Types
export interface VUChannel {
  peak: number;       // 0.0 - 1.0
  peak_hold: number;  // 0.0 - 1.0
  rms: number;        // 0.0 - 1.0
}

export interface VUData {
  left: VUChannel;
  right: VUChannel;
  /** Output loudness over the last 400 ms / 3 s, in LUFS; -70 = silence. */
  momentary_lufs?: number;
  short_term_lufs?: number;
}

// Control Types (global hotkeys + MIDI control input)
export type ControlAction = 'toggle_mute' | 'toggle_loopback' | 'toggle_chain_bypass' | 'reload_audio' | 'toggle_window';

/** A chain slot that survives restarts: plugin file + which copy of it (0 = first in chain order). */
export interface PluginSlot {
  path: string;
  sub_index: number;
  occurrence: number;
}

export interface MidiTrigger {
  kind: 'cc' | 'note' | 'program';
  /** 0-based. */
  channel: number;
  number: number;
}

export type MidiTarget =
  | { type: 'mute' }
  | { type: 'chain_bypass' }
  | { type: 'plugin_bypass'; slot: PluginSlot; toggle: boolean }
  | { type: 'plugin_param'; slot: PluginSlot; param_id: number; param_name: string };

export interface MidiMapping {
  trigger: MidiTrigger;
  target: MidiTarget;
}

export interface MidiStatus {
  state: 'off' | 'connected' | 'missing' | 'error';
  connected: string[];
  error: string | null;
}

export interface ControlSettings {
  hotkeys: Partial<Record<ControlAction, string>>;
  /** Saved hotkeys that could not be registered, with the reason. */
  hotkey_errors: Partial<Record<ControlAction, string>>;
  /** null = off, '*' = every device, else a device name. */
  midi_input: string | null;
  midi_status: MidiStatus;
  midi_mappings: MidiMapping[];
  midi_learning: boolean;
}
