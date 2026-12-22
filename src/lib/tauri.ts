import { invoke } from '@tauri-apps/api/core';
import type {
  AudioStatus,
  AudioDeviceInfo,
  AudioConfig,
  PluginInfo,
  PluginInstanceInfo,
  SystemStats,
  VUData,
  PluginCrashStatusItem,
  LaunchPluginsResult,
} from './types';

// Audio Commands
export async function startAudio(): Promise<void> {
  return invoke('start_audio');
}

export async function stopAudio(): Promise<void> {
  return invoke('stop_audio');
}

export async function getAudioStatus(): Promise<AudioStatus> {
  return invoke('get_audio_status');
}

export async function getAudioConfig(): Promise<AudioConfig> {
  return invoke('get_audio_config');
}

export async function listAudioDevices(): Promise<AudioDeviceInfo[]> {
  return invoke('list_audio_devices');
}

export async function setOutputDevice(deviceId: string | null): Promise<void> {
  return invoke('set_output_device', { deviceId });
}

export async function setInputDevice(deviceId: string | null): Promise<void> {
  return invoke('set_input_device', { deviceId });
}

export async function setVirtualOutputDevice(deviceId: string | null): Promise<void> {
  return invoke('set_virtual_output_device', { deviceId });
}

/** 0-based index of the first channel of the input stereo pair (e.g. 2 = channels 3-4). */
export async function setInputChannelOffset(offset: number): Promise<void> {
  return invoke('set_input_channel_offset', { offset });
}

/** 0-based index of the first channel of the output stereo pair. */
export async function setOutputChannelOffset(offset: number): Promise<void> {
  return invoke('set_output_channel_offset', { offset });
}

export async function setSampleRate(sampleRate: number): Promise<void> {
  return invoke('set_sample_rate', { rate: sampleRate });
}

export async function setBufferSize(bufferSize: number): Promise<void> {
  return invoke('set_buffer_size', { size: bufferSize });
}

export async function toggleMonitoring(enabled: boolean): Promise<void> {
  return invoke('toggle_monitoring', { enabled });
}

export async function setMuted(muted: boolean): Promise<void> {
  return invoke('set_muted', { muted });
}

export async function setLoopback(enabled: boolean): Promise<void> {
  return invoke('set_loopback', { enabled });
}

export async function getVUData(): Promise<VUData> {
  return invoke('get_vu_data');
}

/** Host tempo handed to plugins, in BPM. */
export async function getTempo(): Promise<number> {
  return invoke('get_tempo');
}

/** Sets the host tempo; resolves to the (clamped) tempo now in effect. */
export async function setTempo(bpm: number): Promise<number> {
  return invoke('set_tempo', { bpm });
}

/** `[input, output]`: whether each WASAPI leg follows the Windows default device. */
export async function getFollowDefaultDevice(): Promise<[boolean, boolean]> {
  return invoke('get_follow_default_device');
}

export async function setFollowDefaultDevice(input: boolean, output: boolean): Promise<void> {
  return invoke('set_follow_default_device', { input, output });
}

// Preset Commands
export async function listPresets(): Promise<string[]> {
  return invoke('list_presets');
}

export async function savePreset(name: string): Promise<void> {
  return invoke('save_preset', { name });
}

/** Replaces the chain with the preset; resolves to the number of plugins loaded. */
export async function loadPreset(name: string): Promise<number> {
  return invoke('load_preset', { name });
}

export async function deletePreset(name: string): Promise<void> {
  return invoke('delete_preset', { name });
}

// Plugin Commands
/** `force`: also retry plugins whose metadata probe failed on an earlier scan. */
export async function scanPlugins(force = false): Promise<PluginInfo[]> {
  return invoke('scan_plugins', { force });
}

export async function loadPlugin(pluginInfo: PluginInfo): Promise<string> {
  return invoke('load_plugin', { info: pluginInfo });
}

export async function removePlugin(instanceId: string): Promise<void> {
  return invoke('remove_plugin', { instanceId });
}

export async function getPluginChain(): Promise<PluginInstanceInfo[]> {
  return invoke('get_plugin_chain');
}

export async function setPluginBypass(instanceId: string, bypass: boolean): Promise<void> {
  return invoke('set_plugin_bypass', { instanceId, bypass });
}

export async function setPluginParameter(instanceId: string, paramId: number, value: number): Promise<void> {
  return invoke('set_plugin_parameter', { instanceId, paramId, value });
}

/** Moves the plugin `instanceId` to `toIndex` (resolved against the live chain). */
export async function reorderPluginChain(instanceId: string, toIndex: number): Promise<void> {
  return invoke('reorder_plugin_chain', { instanceId, toIndex });
}

export async function swapPluginChain(firstId: string, secondId: string): Promise<void> {
  return invoke('swap_plugin_chain', { firstId, secondId });
}

export async function renamePlugin(instanceId: string, newName: string): Promise<void> {
  return invoke('rename_plugin', { instanceId, newName });
}

export async function getSystemStats(): Promise<SystemStats> {
  return invoke('get_system_stats');
}

export async function getMinimizeToTray(): Promise<boolean> {
  return invoke('get_minimize_to_tray');
}

export async function openExternalUrl(url: string): Promise<void> {
  return invoke('open_external_url', { url });
}

export async function launchPlugin(instanceId: string): Promise<void> {
  return invoke('launch_plugin', { instanceId });
}

/** Request close of many native plugin GUIs. Omit IDs to close every open GUI. */
export async function closePlugins(instanceIds?: string[] | null): Promise<LaunchPluginsResult> {
  return invoke('close_plugins', { instanceIds: instanceIds ?? null });
}

// Crash Protection Commands
export async function getPluginCrashStatuses(): Promise<PluginCrashStatusItem[]> {
  return invoke('get_plugin_crash_statuses');
}

export async function resetPluginCrashProtection(instanceId: string): Promise<void> {
  return invoke('reset_plugin_crash_protection', { instanceId });
}

export async function getAddonMeters(instanceIds: string[]): Promise<[string, number[]][]> {
  return invoke('get_addon_meters', { instanceIds });
}

/** (input, output) peak per 10 ms window, oldest first (~2 s). */
export async function getPluginScope(instanceId: string): Promise<[number, number][]> {
  return invoke('get_plugin_scope', { instanceId });
}

export async function getPluginParameters(instanceId: string): Promise<import('./types').PluginParameter[]> {
  return invoke('get_plugin_parameters', { instanceId });
}

// Control Commands (global hotkeys + MIDI control input)
export async function getControlSettings(): Promise<import('./types').ControlSettings> {
  return invoke('get_control_settings');
}

/** An empty accelerator clears the hotkey. Rejects when it cannot be registered. */
export async function setHotkey(action: import('./types').ControlAction, accelerator: string): Promise<void> {
  return invoke('set_hotkey', { action, accelerator });
}

/** Re-scans MIDI inputs and re-opens the configured one. */
export async function listMidiInputs(): Promise<{ inputs: string[]; status: import('./types').MidiStatus }> {
  return invoke('list_midi_inputs');
}

export async function setMidiInput(device: string | null): Promise<import('./types').MidiStatus> {
  return invoke('set_midi_input', { device });
}

/** Maps the next MIDI control moved to `target`; null cancels. */
export async function midiLearn(target: import('./types').MidiTarget | null): Promise<void> {
  return invoke('midi_learn', { target });
}

export async function removeMidiMapping(index: number): Promise<void> {
  return invoke('remove_midi_mapping', { index });
}

/** `setPluginParameter` for the generic parameter panel: resolves to the plugin's own text for the new value. */
export async function setPluginParameterText(instanceId: string, paramId: number, value: number): Promise<string> {
  return invoke('set_plugin_parameter_text', { instanceId, paramId, value });
}

/** Wet/dry mix in percent and output trim in dB of one plugin slot. */
export async function setPluginOutput(instanceId: string, mix: number, gainDb: number): Promise<void> {
  return invoke('set_plugin_output', { instanceId, mix, gainDb });
}

// Per-plugin presets, A/B, .vstpreset
export async function listPluginPresets(instanceId: string): Promise<string[]> {
  return invoke('list_plugin_presets', { instanceId });
}

export async function savePluginPreset(instanceId: string, name: string): Promise<void> {
  return invoke('save_plugin_preset', { instanceId, name });
}

export async function loadPluginPreset(instanceId: string, name: string): Promise<void> {
  return invoke('load_plugin_preset', { instanceId, name });
}

export async function renamePluginPreset(instanceId: string, name: string, newName: string): Promise<void> {
  return invoke('rename_plugin_preset', { instanceId, name, newName });
}

export async function deletePluginPreset(instanceId: string, name: string): Promise<void> {
  return invoke('delete_plugin_preset', { instanceId, name });
}

/** A/B: `copy` copies the live slot to the other one, otherwise switches slots. Resolves to whether B is live. */
export async function pluginAb(instanceId: string, copy: boolean): Promise<boolean> {
  return invoke('plugin_ab', { instanceId, copy });
}

/** Re-creates the plugin in its own process (or back in the app's); with the
 *  value it already has, restarts it. Resolves to the new instance id. */
export async function setPluginIsolated(instanceId: string, isolated: boolean): Promise<string> {
  return invoke('set_plugin_isolated', { instanceId, isolated });
}

export async function importVstPreset(instanceId: string, path: string): Promise<void> {
  return invoke('import_vstpreset', { instanceId, path });
}
