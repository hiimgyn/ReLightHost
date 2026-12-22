use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    #[serde(rename = "manufacture")]
    pub vendor: String,
    pub version: String,
    pub path: String,
    pub format: PluginFormat,
    pub category: String,
    /// Which plugin inside the file (CLAP / VST3 files can hold several).
    #[serde(default)]
    pub sub_index: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
pub enum PluginFormat {
    #[serde(rename = "clap")]
    CLAP,
    #[serde(rename = "vst3")]
    VST3,
    #[serde(rename = "vst")]
    VST,
    /// Built-in processors compiled into the app (e.g. noise suppression).
    #[serde(rename = "builtin")]
    Builtin,
}

impl PluginFormat {
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_lowercase().as_str() {
            "clap" => Some(Self::CLAP),
            "vst3" => Some(Self::VST3),
            "dll" | "vst" => Some(Self::VST), // VST2 plugins (Windows .dll)
            "dylib" => Some(Self::VST),       // VST2 plugins (macOS)
            "so" => Some(Self::VST),          // VST2 plugins (Linux)
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginParameter {
    pub id: u32,
    pub name: String,
    pub value: f64,
    pub min: f64,
    pub max: f64,
    pub default: f64,
}

/// A parameter as the generic parameter panel shows it.
#[derive(Debug, Clone, Serialize)]
pub struct ParameterView {
    #[serde(flatten)]
    pub param: PluginParameter,
    /// The plugin's own text for the current value ("-12.0"); empty if it gives none.
    pub text: String,
    /// Unit the plugin declares ("dB"); empty if none, or if `text` already carries it (CLAP).
    pub unit: String,
    /// Steps between min and max (1 = a switch); 0 = continuous.
    pub steps: u32,
}

impl From<PluginParameter> for ParameterView {
    fn from(param: PluginParameter) -> Self {
        Self { param, text: String::new(), unit: String::new(), steps: 0 }
    }
}

pub fn full_mix() -> f32 {
    100.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInstanceInfo {
    pub instance_id: String,
    pub plugin_id: String,
    /// Display name — may differ from plugin_info.name if the user renamed it.
    pub name: String,
    #[serde(rename = "manufacture")]
    pub vendor: String,
    pub version: String,
    pub path: String,
    pub format: PluginFormat,
    pub category: String,
    pub bypassed: bool,
    pub parameters: Vec<PluginParameter>,
    /// True while the native GUI window is open.
    pub gui_open: bool,
    #[serde(default)]
    pub sub_index: u32,
    /// Wet share of the slot's output in percent (100 = plugin only).
    #[serde(default = "full_mix")]
    pub mix: f32,
    /// Output trim in dB.
    #[serde(default)]
    pub gain_db: f32,
    /// A/B: the B slot is the live one.
    #[serde(default)]
    pub ab_b: bool,
    /// Hosted in its own process (plugins::sandbox).
    #[serde(default)]
    pub isolated: bool,
}
