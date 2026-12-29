//! Settings kept between runs.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub address: String,
    /// Service reference of the last channel watched.
    pub channel: String,
    pub volume: f32,
    /// Put the receiver in standby when its picture keeps the tuner busy.
    pub free_tuner: bool,
    /// Decode on the graphics card where it can.
    pub graphics_card: bool,
    /// Stretch 4:3 pictures to fill a widescreen window.
    pub stretch: bool,
    /// Preferred sound languages, best first.
    pub audio_languages: Vec<String>,
    /// Language of subtitles to show on every channel, if any.
    pub subtitle_language: Option<String>,
    /// Favourite channels in order, by service reference.
    pub favourites: Vec<String>,
    /// Sound tracks chosen for single channels, by service reference.
    pub channel_sound: BTreeMap<String, SoundTrack>,
    /// Subtitles chosen for single channels, by service reference. Nothing
    /// means that they are off there.
    pub channel_subtitle: BTreeMap<String, Option<SubtitleTrack>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoundTrack {
    pub pid: u16,
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub pid: u16,
    pub page: u16,
    pub language: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            address: String::new(),
            channel: String::new(),
            volume: 1.0,
            free_tuner: true,
            graphics_card: true,
            stretch: false,
            audio_languages: Vec::new(),
            subtitle_language: None,
            favourites: Vec::new(),
            channel_sound: BTreeMap::new(),
            channel_subtitle: BTreeMap::new(),
        }
    }
}

fn path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("bolt-tv").join("config.json"))
}

impl Config {
    pub fn load() -> Self {
        let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) else {
            return Self::default(); // First run.
        };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            eprintln!("ignoring unreadable settings: {e}");
            Self::default()
        })
    }

    pub fn save(&self) {
        if let Err(e) = self.try_save() {
            eprintln!("could not save settings: {e}");
        }
    }

    fn try_save(&self) -> std::io::Result<()> {
        let path = path().ok_or_else(|| std::io::Error::other("no settings folder"))?;
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_settings_take_their_defaults() {
        let config: Config = serde_json::from_str(r#"{"address":"192.0.2.1"}"#).unwrap();
        assert_eq!(config.address, "192.0.2.1");
        assert_eq!(config.volume, 1.0);
        assert!(config.free_tuner);
        assert!(config.graphics_card);
    }
}
