use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use parking_lot::RwLock;
use crate::audio::types::AudioConfig;

fn default_true() -> bool { true }
fn default_tray_border() -> Option<String> { Some("#ffffff".into()) }
fn default_tempo() -> f64 { crate::plugins::core::transport::TEMPO_BPM }

/// Outer position and inner size in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub custom_scan_paths: Vec<String>,
    #[serde(default)]
    pub minimize_to_tray: bool,
    /// Outline drawn around the tray icon, as `#rrggbb`. None: no outline.
    #[serde(default = "default_tray_border")]
    pub tray_border_color: Option<String>,
    #[serde(default = "default_true")]
    pub show_app_on_startup: bool,
    /// Where the main window was when it was last closed (see bootstrap::window).
    #[serde(default)]
    pub window_placement: Option<WindowPlacement>,
    /// Try WASAPI exclusive mode (lower latency) before shared mode. Off by
    /// default: exclusive mode takes the device away from every other app
    /// (no system/Discord/browser audio on that output, mic unavailable to
    /// others).
    #[serde(default)]
    pub wasapi_exclusive: bool,
    /// The input device is a real choice: None means "None (No Input)".
    /// False for configs from before that, where None meant the default
    /// mic — see core::session::pin_never_set_input.
    #[serde(default)]
    pub input_choice_settled: bool,
    /// Use the Windows default input/output device in place of the selected
    /// WASAPI one, and restart on the new default when it changes. Off by
    /// default: the selected device is used.
    #[serde(default)]
    pub follow_default_input: bool,
    #[serde(default)]
    pub follow_default_output: bool,
    /// Host tempo handed to plugins (20–999 BPM).
    #[serde(default = "default_tempo")]
    pub tempo_bpm: f64,
    /// Global hotkeys and MIDI control mappings (see `crate::control`).
    #[serde(default)]
    pub control: crate::control::ControlConfig,
}

/// Persisted per-session state: audio device config + mute + loopback.
/// Saved to session.json alongside config.json whenever audio settings change.
/// Plugin chain is persisted separately via the autosave preset.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionState {
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub loopback_enabled: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            custom_scan_paths: Vec::new(),
            minimize_to_tray: false,
            tray_border_color: default_tray_border(),
            show_app_on_startup: true,
            window_placement: None,
            wasapi_exclusive: false,
            input_choice_settled: false,
            follow_default_input: false,
            follow_default_output: false,
            tempo_bpm: default_tempo(),
            control: Default::default(),
        }
    }
}

pub struct ConfigManager {
    config: Arc<RwLock<AppConfig>>,
    config_path: PathBuf,
}

impl ConfigManager {
    pub fn new() -> Result<Self> {
        let config_dir = dirs::config_local_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not find config directory"))?
            .join("ReLightHost");

        fs::create_dir_all(&config_dir)?;
        let config_path = config_dir.join("config.json");

        let config = if config_path.exists() {
            let content = fs::read(&config_path)?;
            crate::domain::preset::parse_or_back_up(&config_path, &content).unwrap_or_default()
        } else {
            AppConfig::default()
        };

        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            config_path,
        })
    }

    pub fn get_custom_paths(&self) -> Vec<String> {
        let config = self.config.read();
        config.custom_scan_paths.clone()
    }

    pub fn add_custom_path(&self, path: String) -> Result<()> {
        let mut config = self.config.write();
        if !config.custom_scan_paths.contains(&path) {
            config.custom_scan_paths.push(path);
            self.save_config(&config)?;
        }
        Ok(())
    }

    pub fn remove_custom_path(&self, path: &str) -> Result<()> {
        let mut config = self.config.write();
        config.custom_scan_paths.retain(|p| p != path);
        self.save_config(&config)?;
        Ok(())
    }

    pub fn get_minimize_to_tray(&self) -> bool {
        self.config.read().minimize_to_tray
    }

    pub fn set_minimize_to_tray(&self, enabled: bool) -> Result<()> {
        let mut config = self.config.write();
        config.minimize_to_tray = enabled;
        self.save_config(&config)?;
        Ok(())
    }

    pub fn get_tray_border_color(&self) -> Option<String> {
        self.config.read().tray_border_color.clone()
    }

    pub fn set_tray_border_color(&self, color: Option<String>) -> Result<()> {
        let mut config = self.config.write();
        config.tray_border_color = color;
        self.save_config(&config)?;
        Ok(())
    }

    pub fn get_show_app_on_startup(&self) -> bool {
        self.config.read().show_app_on_startup
    }

    pub fn set_show_app_on_startup(&self, enabled: bool) -> Result<()> {
        let mut config = self.config.write();
        config.show_app_on_startup = enabled;
        self.save_config(&config)?;
        Ok(())
    }

    pub fn get_input_choice_settled(&self) -> bool {
        self.config.read().input_choice_settled
    }

    pub fn set_input_choice_settled(&self) -> Result<()> {
        let mut config = self.config.write();
        if !config.input_choice_settled {
            config.input_choice_settled = true;
            self.save_config(&config)?;
        }
        Ok(())
    }

    pub fn get_window_placement(&self) -> Option<WindowPlacement> {
        self.config.read().window_placement
    }

    /// Writes the file only when the placement changed.
    pub fn set_window_placement(&self, placement: WindowPlacement) -> Result<()> {
        let mut config = self.config.write();
        if config.window_placement != Some(placement) {
            config.window_placement = Some(placement);
            self.save_config(&config)?;
        }
        Ok(())
    }

    pub fn get_wasapi_exclusive(&self) -> bool {
        self.config.read().wasapi_exclusive
    }

    pub fn set_wasapi_exclusive(&self, enabled: bool) -> Result<()> {
        let mut config = self.config.write();
        config.wasapi_exclusive = enabled;
        self.save_config(&config)?;
        Ok(())
    }

    pub fn get_control(&self) -> crate::control::ControlConfig {
        self.config.read().control.clone()
    }

    pub fn update_control(&self, change: impl FnOnce(&mut crate::control::ControlConfig)) -> Result<()> {
        let mut config = self.config.write();
        change(&mut config.control);
        self.save_config(&config)
    }

    /// `(input, output)`.
    pub fn get_follow_default(&self) -> (bool, bool) {
        let config = self.config.read();
        (config.follow_default_input, config.follow_default_output)
    }

    pub fn set_follow_default(&self, input: bool, output: bool) -> Result<()> {
        let mut config = self.config.write();
        config.follow_default_input = input;
        config.follow_default_output = output;
        self.save_config(&config)?;
        Ok(())
    }

    pub fn get_tempo_bpm(&self) -> f64 {
        self.config.read().tempo_bpm
    }

    pub fn set_tempo_bpm(&self, bpm: f64) -> Result<()> {
        let mut config = self.config.write();
        config.tempo_bpm = bpm;
        self.save_config(&config)?;
        Ok(())
    }

    fn save_config(&self, config: &AppConfig) -> Result<()> {
        let content = serde_json::to_string_pretty(config)?;
        crate::domain::preset::write_atomic(&self.config_path, content.as_bytes())?;
        Ok(())
    }

    // ── Session persistence (audio config + mute) ──────────────────────────

    fn session_path(&self) -> PathBuf {
        self.config_path
            .parent()
            .map(|p| p.join("session.json"))
            .unwrap_or_else(|| std::env::temp_dir().join("session.json"))
    }

}

impl Default for ConfigManager {
    fn default() -> Self {
        let config = AppConfig::default();
        let config_path = std::env::temp_dir().join("relighthost_config.json");

        if let Some(parent) = config_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        Self {
            config: Arc::new(RwLock::new(config)),
            config_path,
        }
    }
}

impl ConfigManager {
    /// Persist the current audio configuration to session.json.
    /// Called after every audio setting change so the state survives restarts.
    pub fn save_session(&self, audio: &AudioConfig, muted: bool, loopback_enabled: bool) -> Result<()> {
        let state = SessionState { audio: audio.clone(), muted, loopback_enabled };
        let content = serde_json::to_string_pretty(&state)?;
        crate::domain::preset::write_atomic(&self.session_path(), content.as_bytes())?;
        Ok(())
    }

    /// Load the last saved session state, or None if none exists yet.
    pub fn load_session(&self) -> Option<SessionState> {
        let path = self.session_path();
        if !path.exists() {
            return None;
        }
        let content = fs::read(&path).ok()?;
        crate::domain::preset::parse_or_back_up(&path, &content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A scratch config path under the OS temp dir, unique per test run, so
    /// tests never collide with the real config.json or with each other.
    struct ScratchConfig(PathBuf);
    impl Drop for ScratchConfig {
        fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
    }
    fn scratch_manager() -> (ScratchConfig, ConfigManager) {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("relighthost_config_test_{n}.json"));
        let manager = ConfigManager {
            config: Arc::new(RwLock::new(AppConfig::default())),
            config_path: path.clone(),
        };
        (ScratchConfig(path), manager)
    }

    #[test]
    fn window_placement_round_trips_and_old_configs_still_load() {
        let (scratch, manager) = scratch_manager();
        assert_eq!(manager.get_window_placement(), None);
        let placement = WindowPlacement { x: -1200, y: 40, width: 1300, height: 800, maximized: true };
        manager.set_window_placement(placement).expect("save should succeed");

        let content = fs::read_to_string(&scratch.0).expect("config file should exist");
        let reloaded: AppConfig = serde_json::from_str(&content).expect("should parse");
        assert_eq!(reloaded.window_placement, Some(placement));

        // A config from before: no placement, and the removed
        // parallel_vst3_loading switch still in it.
        let old: AppConfig = serde_json::from_str(r#"{"parallel_vst3_loading":true}"#).expect("should parse");
        assert_eq!(old.window_placement, None);
    }

    #[test]
    fn wasapi_exclusive_defaults_to_shared_and_round_trips() {
        let (scratch, manager) = scratch_manager();
        assert!(!manager.get_wasapi_exclusive());
        manager.set_wasapi_exclusive(true).expect("save should succeed");
        let content = fs::read_to_string(&scratch.0).expect("config file should exist");
        let reloaded: AppConfig = serde_json::from_str(&content).expect("should parse");
        assert!(reloaded.wasapi_exclusive);
        let old: AppConfig = serde_json::from_str(r#"{"custom_scan_paths":[]}"#).unwrap();
        assert!(!old.wasapi_exclusive, "configs saved before this setting existed stay shared");
    }

    #[test]
    fn tray_border_is_white_in_old_configs_and_stays_off_once_disabled() {
        let old: AppConfig = serde_json::from_str(r#"{"custom_scan_paths":[]}"#).unwrap();
        assert_eq!(old.tray_border_color.as_deref(), Some("#ffffff"));
        let (scratch, manager) = scratch_manager();
        manager.set_tray_border_color(None).unwrap();
        let reloaded: AppConfig = serde_json::from_str(&fs::read_to_string(&scratch.0).unwrap()).unwrap();
        assert_eq!(reloaded.tray_border_color, None);
    }

    #[test]
    fn control_settings_are_empty_in_old_configs_and_round_trip() {
        let old: AppConfig = serde_json::from_str(r#"{"custom_scan_paths":[]}"#).unwrap();
        assert!(old.control.hotkeys.is_empty() && old.control.midi_input.is_none() && old.control.midi_mappings.is_empty());
        let (scratch, manager) = scratch_manager();
        manager
            .update_control(|c| {
                c.hotkeys.insert(crate::control::Action::ToggleMute, "Ctrl+Alt+KeyM".into());
                c.midi_input = Some("nanoKONTROL2".into());
            })
            .unwrap();
        let reloaded: AppConfig = serde_json::from_str(&fs::read_to_string(&scratch.0).unwrap()).unwrap();
        assert_eq!(reloaded.control.hotkeys[&crate::control::Action::ToggleMute], "Ctrl+Alt+KeyM");
        assert_eq!(reloaded.control.midi_input.as_deref(), Some("nanoKONTROL2"));
    }

    #[test]
    fn follow_default_and_tempo_default_to_the_old_behaviour_and_round_trip() {
        let old: AppConfig = serde_json::from_str(r#"{"custom_scan_paths":[]}"#).unwrap();
        assert!(!old.follow_default_input && !old.follow_default_output, "old configs keep the selected device");
        assert_eq!(old.tempo_bpm, 120.0, "old configs keep the fixed tempo plugins always saw");
        let (scratch, manager) = scratch_manager();
        assert_eq!((manager.get_follow_default(), manager.get_tempo_bpm()), ((false, false), 120.0));
        manager.set_follow_default(true, false).unwrap();
        manager.set_tempo_bpm(97.5).unwrap();
        let reloaded: AppConfig = serde_json::from_str(&fs::read_to_string(&scratch.0).unwrap()).unwrap();
        assert_eq!((reloaded.follow_default_input, reloaded.follow_default_output, reloaded.tempo_bpm), (true, false, 97.5));
    }

    #[test]
    fn input_choice_is_unsettled_in_old_configs_and_settles_once() {
        let old: AppConfig = serde_json::from_str(r#"{"custom_scan_paths":[]}"#).unwrap();
        assert!(!old.input_choice_settled, "old configs: a None input meant the default mic");
        let (scratch, manager) = scratch_manager();
        manager.set_input_choice_settled().unwrap();
        let reloaded: AppConfig = serde_json::from_str(&fs::read_to_string(&scratch.0).unwrap()).unwrap();
        assert!(reloaded.input_choice_settled);
    }
}
