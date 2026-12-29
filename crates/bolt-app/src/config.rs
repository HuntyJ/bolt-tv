//! Settings kept between runs.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub address: String,
    /// Login for the receiver, if it needs one.
    pub user: String,
    /// Whether there is a password as well. It is in the system's password
    /// store, never here.
    pub has_password: bool,
    pub stream_port: u16,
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
            user: String::new(),
            has_password: false,
            stream_port: bolt_enigma2::STREAM_PORT,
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

static FOLDER: OnceLock<PathBuf> = OnceLock::new();

/// Keeps the settings in this folder, instead of where the system has them.
pub fn set_folder(folder: PathBuf) {
    // Only the first call counts.
    let _ = FOLDER.set(folder);
}

fn path() -> Option<PathBuf> {
    let folder = match FOLDER.get() {
        Some(folder) => folder.clone(),
        None => dirs::config_dir()?.join("bolt-tv"),
    };
    Some(folder.join("config.json"))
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
        write_private(&path, &serde_json::to_string_pretty(self)?)
    }
}

/// Writes a file that other users of the computer cannot read.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        // The file may be from an older version.
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    options.open(path)?.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_writes_a_password() {
        let old = r#"{"address":"box","user":"root","password":"secret"}"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert_eq!(config.user, "root");
        assert!(!serde_json::to_string(&config).unwrap().contains("secret"));
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_file_from_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("bolt-tv-test-{}", std::process::id()));
        std::fs::write(&path, "an older and longer file").unwrap();
        write_private(&path, "new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn missing_settings_take_their_defaults() {
        let config: Config = serde_json::from_str(r#"{"address":"192.0.2.1"}"#).unwrap();
        assert_eq!(config.address, "192.0.2.1");
        assert_eq!(config.stream_port, 8001);
        assert_eq!(config.volume, 1.0);
        assert!(config.free_tuner);
        assert!(config.graphics_card);
    }
}
