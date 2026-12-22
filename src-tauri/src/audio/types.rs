use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioStatus {
    pub is_monitoring: bool,
    pub is_muted: bool,
    pub loopback_enabled: bool,
    pub sample_rate: u32,
    pub buffer_size: u32,
    pub cpu_usage: f32,
    pub latency_ms: f32,
    /// Cumulative count of ring-buffer underruns (input starved output).
    /// Resets to 0 when monitoring restarts.
    pub underrun_count: u64,
    /// Frames dropped because a ring between two legs was full (the reading
    /// side fell behind). Resets when monitoring restarts.
    pub overrun_count: u64,
    /// Frames dropped to cut a backlog too large to resample away (clock
    /// drift is otherwise absorbed without dropping). Resets when monitoring
    /// restarts.
    pub trimmed_frames: u64,
    /// True while VST3 plugins are in their post-start settling window.
    /// Parameter changes during this period are ignored by the VST3 processor.
    pub vst3_settling: bool,
    /// True when the active WASAPI leg (input or output — output takes
    /// priority when both are WASAPI) negotiated exclusive mode. Always
    /// `false` when no WASAPI leg is active (e.g. full-duplex ASIO).
    pub exclusive_mode_active: bool,
    /// Set when a WASAPI leg fell back from exclusive to shared mode,
    /// explaining why. `None` when exclusive mode was granted, or when no
    /// WASAPI leg is active.
    pub wasapi_fallback_reason: Option<String>,
    /// Set when a running stream died (device unplugged / lost); monitoring
    /// was stopped because of it. Cleared when monitoring starts again.
    pub stream_error: Option<String>,
    /// Delay the plugin chain adds on top of `latency_ms` (filled in by the
    /// status command, which can see the chain).
    pub plugin_latency_ms: f32,
    /// Output loudness over the last 400 ms / 3 s, in LUFS (BS.1770
    /// K-weighted, ungated); -70 for silence or when nothing runs.
    pub momentary_lufs: f32,
    pub short_term_lufs: f32,
}

impl Default for AudioStatus {
    fn default() -> Self {
        let sample_rate = 48000u32;
        let buffer_size = 1024u32;
        Self {
            is_monitoring: false,
            is_muted: false,
            loopback_enabled: false,
            sample_rate,
            buffer_size,
            cpu_usage: 0.0,
            latency_ms: (buffer_size as f32 / sample_rate as f32) * 1000.0,
            underrun_count: 0,
            overrun_count: 0,
            trimmed_frames: 0,
            vst3_settling: false,
            exclusive_mode_active: false,
            wasapi_fallback_reason: None,
            stream_error: None,
            plugin_latency_ms: 0.0,
            momentary_lufs: crate::audio::loudness::LUFS_FLOOR,
            short_term_lufs: crate::audio::loudness::LUFS_FLOOR,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub input_channels: usize,
    pub output_channels: usize,
    pub host_type: String, // ASIO, WASAPI, DirectSound, CoreAudio, ALSA, JACK
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub buffer_size: u32,
    pub output_device_id: Option<String>,
    pub input_device_id: Option<String>,
    /// Optional second output device (e.g. VB-Audio Virtual Cable / VAIO).
    /// When set, processed audio is mirrored to this device simultaneously
    /// with the primary output — useful for routing to OBS / Discord while
    /// also monitoring through speakers.
    pub virtual_output_device_id: Option<String>,
    /// 0-based index of the first channel of the stereo pair to capture from
    /// the input device (e.g. 2 = channels 3-4). Only meaningful for
    /// multi-channel (typically ASIO) devices; WASAPI devices are usually
    /// stereo so this stays 0. `#[serde(default)]` so old saved sessions
    /// without this field still load.
    #[serde(default)]
    pub input_channel_offset: usize,
    /// 0-based index of the first channel of the stereo pair to send output
    /// to on the output device. Same multi-channel caveat as above.
    #[serde(default)]
    pub output_channel_offset: usize,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48000,
            buffer_size: 1024,
            output_device_id: None,
            input_device_id: None,
            virtual_output_device_id: None,
            input_channel_offset: 0,
            output_channel_offset: 0,
        }
    }
}
