//! Persistent user configuration stored under `%APPDATA%\DualSenseBTAudio\config.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// WASAPI device ID (`None` follows the current Windows default output device).
    pub device_id: Option<String>,
    pub auto_start: bool,
    pub speaker_enabled: bool,
    /// Software gain multiplier (`0.0..=10.0`).
    pub speaker_volume: f32,
    /// DualSense hardware speaker volume register (`0..=255`).
    pub hw_speaker_volume: u8,
    /// DualSense hardware speaker preamp (`0..=7`).
    pub speaker_preamp: u8,
    /// 200 Hz high-pass filter to reduce distortion on the small controller speaker.
    pub speaker_highpass: bool,
    /// Mute the BT speaker when headphones are plugged into the controller's 3.5 mm jack.
    pub mute_on_controller_jack: bool,
    pub haptics_enabled: bool,
    /// Bass-to-haptics drive multiplier (`0.0..=10.0`).
    pub haptics_intensity: f32,
    /// Low-pass crossover cutoff in Hz (`60.0..=1000.0`).
    pub haptics_cutoff_hz: f32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            auto_start: true,
            speaker_enabled: true,
            speaker_volume: 1.0,
            hw_speaker_volume: 0x64,
            speaker_preamp: 2,
            speaker_highpass: true,
            mute_on_controller_jack: true,
            haptics_enabled: true,
            haptics_intensity: 0.8,
            haptics_cutoff_hz: 180.0,
        }
    }
}

impl AppConfig {
    fn config_path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")?;
        Some(PathBuf::from(base).join("DualSenseBTAudio").join("config.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}
