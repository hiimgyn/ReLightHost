use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use anyhow::Result;

use crate::plugins::types::{PluginInstanceInfo, PluginFormat};

const AUTO_SAVE_PRESET_NAME: &str = "autosave";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub description: String,
    pub created_at: String,
    pub plugin_chain: Vec<PresetPlugin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetPlugin {
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_vendor: Option<String>,
    pub plugin_version: Option<String>,
    pub plugin_path: Option<String>,
    pub plugin_format: Option<PluginFormat>,
    pub plugin_category: Option<String>,
    /// Which plugin inside a multi-plugin CLAP/VST3 file.
    #[serde(default)]
    pub plugin_index: u32,
    pub bypassed: bool,
    pub parameters: Vec<PresetParameter>,
    /// VST3 binary state blob (from IComponent::getState)
    /// This includes internal plugin data like sample banks, custom presets, etc.
    /// Serialized as base64 (older versions wrote a JSON number array —
    /// still accepted on load).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "state_blob")]
    pub vst3_state: Option<Vec<u8>>,
    /// Wet share of the slot's output in percent (files from before it existed: 100).
    #[serde(default = "crate::plugins::types::full_mix")]
    pub mix: f32,
    /// Output trim in dB.
    #[serde(default)]
    pub gain_db: f32,
    /// Hosted in its own process (plugins::sandbox), so its crashes cannot
    /// take the app down. Files from before the option existed: false.
    #[serde(default)]
    pub isolated: bool,
}

/// Plugin state blobs as base64 strings: a JSON number array costs up to
/// 4 bytes of text per byte (8+ pretty-printed, one number per line).
mod state_blob {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(bytes) => s.serialize_str(&STANDARD.encode(bytes)),
            None => s.serialize_none(),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Blob {
        Base64(String),
        Legacy(Vec<u8>),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        match Option::<Blob>::deserialize(d)? {
            None => Ok(None),
            Some(Blob::Legacy(bytes)) => Ok(Some(bytes)),
            Some(Blob::Base64(text)) => STANDARD.decode(text).map(Some).map_err(serde::de::Error::custom),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetParameter {
    pub id: u32,
    pub name: String,
    pub value: f64,
}

impl Preset {
    pub fn new(name: String, plugin_chain: Vec<PluginInstanceInfo>) -> Self {
        let created_at = chrono::Local::now().to_rfc3339();
        
        let preset_plugins = plugin_chain
            .into_iter()
            .map(|instance| PresetPlugin {
                plugin_id: instance.plugin_id,
                plugin_name: instance.name,
                plugin_vendor: Some(instance.vendor),
                plugin_version: Some(instance.version),
                plugin_path: Some(instance.path),
                plugin_format: Some(instance.format),
                plugin_category: Some(instance.category),
                plugin_index: instance.sub_index,
                bypassed: instance.bypassed,
                parameters: instance
                    .parameters
                    .into_iter()
                    .map(|p| PresetParameter {
                        id: p.id,
                        name: p.name,
                        value: p.value,
                    })
                    .collect(),
                vst3_state: None, // Will be populated by save_preset command
                mix: instance.mix,
                gain_db: instance.gain_db,
                isolated: instance.isolated,
            })
            .collect();

        Self {
            name,
            description: String::new(),
            created_at,
            plugin_chain: preset_plugins,
        }
    }

    /// Compact JSON — what gets written to disk (and hashed by autosave).
    pub fn to_json(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn load_from_file(path: &Path) -> Result<Self> {
        let json = fs::read_to_string(path)?;
        let preset: Preset = serde_json::from_str(&json)?;
        Ok(preset)
    }
}

/// Write to a temp file, flush it to disk, then rename over the target —
/// rename is atomic on the same volume, so a crash mid-write can never leave
/// a truncated/corrupt file behind. Without the `sync_all` a power cut can
/// keep the rename but lose the data (an empty file).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp_path = path.with_extension("json.tmp");
    let mut tmp = fs::File::create(&tmp_path)?;
    tmp.write_all(bytes)?;
    tmp.sync_all()?;
    drop(tmp);
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Files that existed but didn't parse, moved aside this run — for the
/// frontend's startup warning.
static UNREADABLE_BACKUPS: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

pub fn unreadable_backups() -> Vec<String> {
    UNREADABLE_BACKUPS.lock().clone()
}

/// Parses `bytes` read from `path`. On a parse error the file is renamed to
/// `<name>.bad-<timestamp>.json` before the caller falls back to defaults,
/// so the next save can't overwrite the only copy.
pub(crate) fn parse_or_back_up<T: serde::de::DeserializeOwned>(path: &Path, bytes: &[u8]) -> Option<T> {
    let err = match serde_json::from_slice(bytes) {
        Ok(v) => return Some(v),
        Err(e) => e,
    };
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let backup = path.with_file_name(format!("{stem}.bad-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    match fs::rename(path, &backup) {
        Ok(()) => {
            log::warn!("{} is unreadable ({err}); moved it to {} and using defaults", path.display(), backup.display());
            UNREADABLE_BACKUPS.lock().push(backup.display().to_string());
        }
        Err(e) => log::error!("{} is unreadable ({err}) and could not be moved aside: {e}", path.display()),
    }
    None
}

pub struct PresetManager {
    presets_dir: PathBuf,
}

impl PresetManager {
    pub fn new() -> Result<Self> {
        let presets_dir = Self::get_presets_directory()?;
        fs::create_dir_all(&presets_dir)?;
        
        Ok(Self { presets_dir })
    }

    /// Manager rooted at an explicit directory (tests).
    #[cfg(test)]
    pub(crate) fn with_dir(presets_dir: PathBuf) -> Self {
        Self { presets_dir }
    }

    fn get_presets_directory() -> Result<PathBuf> {
        let mut path = dirs::data_local_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not locate local data directory"))?;
        
        path.push("ReLightHost");
        path.push("presets");
        
        Ok(path)
    }

    /// User preset names become file names: allow Unicode letters/digits,
    /// space and `-_().` only (no separators, no `..` traversal), at most 64
    /// chars, and not the reserved autosave name.
    pub fn validate_name(name: &str) -> Result<()> {
        let trimmed = name.trim();
        let ok = !trimmed.is_empty()
            && trimmed.chars().count() <= 64
            && !trimmed.contains("..")
            && trimmed.chars().all(|c| c.is_alphanumeric() || " -_().".contains(c))
            && !trimmed.eq_ignore_ascii_case(AUTO_SAVE_PRESET_NAME);
        if ok { Ok(()) } else { Err(anyhow::anyhow!("Invalid preset name: {name:?}")) }
    }

    /// Names of saved user presets (the autosave excluded), sorted.
    pub fn list_user_presets(&self) -> Vec<String> {
        Self::list_names(&self.presets_dir)
    }

    fn list_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let path = e.path();
                (path.extension()? == "json").then_some(())?;
                let stem = path.file_stem()?.to_str()?.to_string();
                let autosave = stem.eq_ignore_ascii_case(AUTO_SAVE_PRESET_NAME)
                    || stem.starts_with(&format!("{AUTO_SAVE_PRESET_NAME}.bad-"));
                (!autosave).then(|| stem.replace('_', " "))
            })
            .collect();
        names.sort();
        names
    }

    pub fn delete_preset(&self, name: &str) -> Result<()> {
        Self::validate_name(name)?;
        fs::remove_file(self.path_for(name))?;
        Ok(())
    }

    fn path_for(&self, name: &str) -> PathBuf {
        self.presets_dir.join(format!("{}.json", name.trim().replace(' ', "_")))
    }

    /// Writes an already-serialized preset (see `Preset::to_json`).
    pub fn save_preset_json(&self, name: &str, json: &[u8]) -> Result<PathBuf> {
        let path = self.path_for(name);
        write_atomic(&path, json)?;
        Ok(path)
    }

    pub fn load_preset(&self, name: &str) -> Result<Preset> {
        let path = self.path_for(name);
        if !path.exists() {
            return Err(anyhow::anyhow!("Preset not found: {}", name));
        }

        let preset = Preset::load_from_file(&path)?;
        log::info!("{} Preset loaded: {}", crate::core::threading::thread_prefix("preset/load"), name);
        
        Ok(preset)
    }

}

impl Default for PresetManager {
    fn default() -> Self {
        match Self::new() {
            Ok(m) => m,
            Err(e) => {
                log::error!("Failed to create PresetManager: {}. Falling back to current directory.", e);
                let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                Self { presets_dir: dir }
            }
        }
    }
}
/// Presets of one plugin (its state, not a chain): a `Preset` whose chain is
/// that one plugin, in `presets/plugins/<plugin key>/`.
impl PresetManager {
    /// Directory name for a plugin, identified as chain presets identify it
    /// (format, path, index in the file): the file's name for the reader and
    /// a hash of the identity (FNV-1a — fixed, unlike std's hasher) to keep
    /// plugins apart.
    fn plugin_key(plugin: &PluginInstanceInfo) -> String {
        let identity = format!("{:?}|{}|{}", plugin.format, plugin.path.to_lowercase(), plugin.sub_index);
        let hash = identity.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
        let stem: String = Path::new(&plugin.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .chars()
            .filter(|c| c.is_alphanumeric() || "-_".contains(*c))
            .take(32)
            .collect();
        format!("{stem}-{hash:016x}")
    }

    fn plugin_preset_path(&self, plugin: &PluginInstanceInfo, name: &str) -> Result<PathBuf> {
        Self::validate_name(name)?;
        let dir = self.presets_dir.join("plugins").join(Self::plugin_key(plugin));
        Ok(dir.join(format!("{}.json", name.trim().replace(' ', "_"))))
    }

    pub fn list_plugin_presets(&self, plugin: &PluginInstanceInfo) -> Vec<String> {
        Self::list_names(&self.presets_dir.join("plugins").join(Self::plugin_key(plugin)))
    }

    /// Saves `preset` (a one-plugin chain) as a preset of that plugin,
    /// overwriting one of the same name.
    pub fn save_plugin_preset(&self, plugin: &PluginInstanceInfo, name: &str, preset: &Preset) -> Result<()> {
        let path = self.plugin_preset_path(plugin, name)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        write_atomic(&path, &preset.to_json()?)
    }

    /// The saved settings of `plugin`'s preset `name`. Refuses a file that
    /// was saved for another plugin (copied into the folder by hand).
    pub fn load_plugin_preset(&self, plugin: &PluginInstanceInfo, name: &str) -> Result<PresetPlugin> {
        let path = self.plugin_preset_path(plugin, name)?;
        if !path.exists() {
            return Err(anyhow::anyhow!("Preset not found: {}", name));
        }
        let saved = Preset::load_from_file(&path)?
            .plugin_chain
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Preset '{name}' is empty"))?;
        let same_plugin = saved.plugin_format == Some(plugin.format)
            && saved.plugin_path.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&plugin.path))
            && saved.plugin_index == plugin.sub_index;
        if !same_plugin {
            return Err(anyhow::anyhow!("Preset '{name}' was saved for another plugin ({})", saved.plugin_name));
        }
        Ok(saved)
    }

    /// Renames a preset of `plugin`; refuses to replace an existing one.
    pub fn rename_plugin_preset(&self, plugin: &PluginInstanceInfo, from: &str, to: &str) -> Result<()> {
        let (from_path, to_path) = (self.plugin_preset_path(plugin, from)?, self.plugin_preset_path(plugin, to)?);
        // NTFS compares names without case: "a" -> "A" is the same file, and allowed.
        if to_path.exists() && !from_path.as_os_str().eq_ignore_ascii_case(to_path.as_os_str()) {
            return Err(anyhow::anyhow!("A preset named '{}' already exists", to.trim()));
        }
        fs::rename(from_path, to_path)?;
        Ok(())
    }

    pub fn delete_plugin_preset(&self, plugin: &PluginInstanceInfo, name: &str) -> Result<()> {
        fs::remove_file(self.plugin_preset_path(plugin, name)?)?;
        Ok(())
    }
}

impl PresetManager {
    /// Restore the last auto-saved session
    pub fn restore_auto_save(&self) -> Result<Preset> {
        let path = self.path_for(AUTO_SAVE_PRESET_NAME);
        let bytes = fs::read(&path)?;
        parse_or_back_up(&path, &bytes).ok_or_else(|| anyhow::anyhow!("autosave.json is unreadable"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin_with_state(state: Option<Vec<u8>>) -> PresetPlugin {
        PresetPlugin {
            plugin_id: "vst3::x".into(),
            plugin_name: "X".into(),
            plugin_vendor: None,
            plugin_version: None,
            plugin_path: None,
            plugin_format: None,
            plugin_category: None,
            plugin_index: 0,
            bypassed: false,
            parameters: vec![],
            vst3_state: state,
            mix: 100.0,
            gain_db: 0.0,
            isolated: false,
        }
    }

    #[test]
    fn preset_names_are_validated() {
        assert!(PresetManager::validate_name("Giọng nói - Stream (2)").is_ok());
        for bad in ["", "   ", "../evil", "a/b", r"a", "autosave", "AutoSave", "x:y", &"n".repeat(65)] {
            assert!(PresetManager::validate_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn user_presets_are_listed_and_deleted_by_name() {
        let dir = std::env::temp_dir().join(format!("rh-preset-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pm = PresetManager::with_dir(dir.clone());
        for name in ["autosave", "Vocal Chain", "Game"] {
            pm.save_preset_json(name, b"{}").unwrap();
        }
        std::fs::write(dir.join("junk.json.tmp"), b"").unwrap();
        assert_eq!(pm.list_user_presets(), vec!["Game".to_string(), "Vocal Chain".to_string()]);
        pm.delete_preset("Vocal Chain").unwrap();
        assert_eq!(pm.list_user_presets(), vec!["Game".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_autosave_is_moved_aside_not_lost() {
        let dir = std::env::temp_dir().join(format!("rh-preset-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pm = PresetManager::with_dir(dir.clone());
        std::fs::write(dir.join("autosave.json"), b"{\"plugin_chain\": [tr").unwrap();
        assert!(pm.restore_auto_save().is_err());
        assert!(!dir.join("autosave.json").exists());
        let backups: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("autosave.bad-")).collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), b"{\"plugin_chain\": [tr");
        assert!(pm.list_user_presets().is_empty(), "backup listed as a preset");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plugin_saved_before_mix_and_trim_existed_loads_at_full_mix_and_unity() {
        let p: PresetPlugin = serde_json::from_str(
            r#"{"plugin_id":"vst3::x","plugin_name":"X","plugin_vendor":null,"plugin_version":null,"plugin_path":null,
                "plugin_format":null,"plugin_category":null,"plugin_index":0,"bypassed":false,"parameters":[]}"#,
        ).unwrap();
        assert_eq!((p.mix, p.gain_db), (100.0, 0.0));
        let mut saved = plugin_with_state(None);
        (saved.mix, saved.gain_db) = (35.0, -4.5);
        let back: PresetPlugin = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!((back.mix, back.gain_db), (35.0, -4.5));
    }

    #[test]
    fn a_plugin_saved_before_isolation_existed_loads_in_process_and_the_flag_round_trips() {
        let old: PresetPlugin = serde_json::from_str(
            r#"{"plugin_id":"vst3::X","plugin_name":"X","plugin_vendor":null,"plugin_version":null,"plugin_path":"C:/X.vst3","plugin_format":"vst3","plugin_category":null,"bypassed":false,"parameters":[]}"#,
        )
        .unwrap();
        assert!(!old.isolated);
        // A whole autosave document written by an older version.
        let doc: Preset = serde_json::from_str(
            r#"{"name":"autosave","description":"","created_at":"2025-01-01T00:00:00+00:00","plugin_chain":[{"plugin_id":"vst3::X","plugin_name":"X","plugin_vendor":null,"plugin_version":null,"plugin_path":"C:/X.vst3","plugin_format":"vst3","plugin_category":null,"plugin_index":0,"bypassed":true,"parameters":[],"mix":50.0,"gain_db":1.0}]}"#,
        )
        .unwrap();
        assert!(!doc.plugin_chain[0].isolated);

        let mut info = instance_info("C:/X.vst3", 0);
        info.isolated = true;
        let saved = Preset::new("p".into(), vec![info]);
        assert!(saved.plugin_chain[0].isolated, "taken from the live chain");
        let back: Preset = serde_json::from_slice(&saved.to_json().unwrap()).unwrap();
        assert!(back.plugin_chain[0].isolated);
    }

    fn instance_info(path: &str, sub_index: u32) -> PluginInstanceInfo {
        PluginInstanceInfo {
            instance_id: "instance_1".into(),
            plugin_id: "vst3::x".into(),
            name: "X".into(),
            vendor: String::new(),
            version: "1.0".into(),
            path: path.into(),
            format: PluginFormat::VST3,
            category: String::new(),
            bypassed: false,
            parameters: vec![],
            gui_open: false,
            sub_index,
            mix: 100.0,
            gain_db: 0.0,
            ab_b: false,
            isolated: false,
        }
    }

    #[test]
    fn plugin_presets_are_kept_per_plugin_and_listed_renamed_deleted() {
        let dir = std::env::temp_dir().join(format!("rh-plugin-presets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pm = PresetManager::with_dir(dir.clone());
        let (x, other, second_class) = (instance_info("C:/VST3/X.vst3", 0), instance_info("C:/VST3/Other.vst3", 0), instance_info("C:/VST3/X.vst3", 1));
        let save = |plugin: &PluginInstanceInfo, name: &str, state: &[u8]| {
            let mut preset = Preset::new(name.into(), vec![plugin.clone()]);
            preset.plugin_chain[0].vst3_state = Some(state.to_vec());
            pm.save_plugin_preset(plugin, name, &preset)
        };
        save(&x, "Warm Hall", b"warm").unwrap();
        save(&x, "Dry", b"dry").unwrap();
        save(&other, "Theirs", b"t").unwrap();
        assert!(save(&x, "../evil", b"").is_err(), "names are validated like chain presets");

        assert_eq!(pm.list_plugin_presets(&x), ["Dry", "Warm Hall"]);
        assert_eq!(pm.list_plugin_presets(&instance_info("c:/vst3/x.VST3", 0)), ["Dry", "Warm Hall"], "same file, other spelling");
        assert_eq!(pm.list_plugin_presets(&other), ["Theirs"]);
        assert!(pm.list_plugin_presets(&second_class).is_empty(), "another plugin in the same file");
        assert!(pm.list_user_presets().is_empty(), "not chain presets");
        assert_eq!(pm.load_plugin_preset(&x, "Warm Hall").unwrap().vst3_state.as_deref(), Some(&b"warm"[..]));

        assert!(pm.rename_plugin_preset(&x, "Warm Hall", "Dry").is_err(), "would replace another preset");
        pm.rename_plugin_preset(&x, "Warm Hall", "Big Hall").unwrap();
        pm.delete_plugin_preset(&x, "Dry").unwrap();
        assert_eq!(pm.list_plugin_presets(&x), ["Big Hall"]);
        assert!(pm.load_plugin_preset(&x, "Dry").is_err());

        // A file of another plugin dropped into this plugin's folder is refused.
        let foreign = pm.plugin_preset_path(&other, "Theirs").unwrap();
        std::fs::copy(foreign, pm.plugin_preset_path(&x, "Theirs").unwrap()).unwrap();
        assert!(pm.load_plugin_preset(&x, "Theirs").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn created_at_is_an_rfc3339_timestamp() {
        let preset = Preset::new("t".into(), vec![]);
        assert!(chrono::DateTime::parse_from_rfc3339(&preset.created_at).is_ok(), "{}", preset.created_at);
    }

    #[test]
    fn preset_files_are_written_compact() {
        let dir = std::env::temp_dir().join(format!("rh-preset-compact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut preset = Preset::new("compact".into(), vec![]);
        preset.plugin_chain.push(plugin_with_state(Some(vec![1; 64])));
        let path = PresetManager::with_dir(dir.clone()).save_preset_json(&preset.name, &preset.to_json().unwrap()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains('\n'), "pretty-printed preset: {} bytes", text.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_is_stored_as_a_compact_base64_string() {
        let json = serde_json::to_string(&plugin_with_state(Some(vec![0, 1, 2, 255]))).unwrap();
        assert!(json.contains(r#""vst3_state":"AAEC/w==""#), "{json}");
    }

    #[test]
    fn state_saved_by_older_versions_as_a_number_array_still_loads() {
        let mut json = serde_json::to_value(plugin_with_state(None)).unwrap();
        json["vst3_state"] = serde_json::json!([0, 1, 2, 255]);
        let p: PresetPlugin = serde_json::from_value(json).unwrap();
        assert_eq!(p.vst3_state, Some(vec![0, 1, 2, 255]));
    }

    #[test]
    fn base64_state_round_trips_and_absent_state_stays_absent() {
        let p = plugin_with_state(Some(vec![9; 1000]));
        let back: PresetPlugin = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.vst3_state, p.vst3_state);
        let none: PresetPlugin = serde_json::from_str(&serde_json::to_string(&plugin_with_state(None)).unwrap()).unwrap();
        assert_eq!(none.vst3_state, None);
    }
}
