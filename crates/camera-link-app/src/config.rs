//! Persisted user settings (language, keep-in-tray) in one JSON file.
//! Reads and writes merge with the existing file so saving one setting
//! never wipes the others.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

fn config_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|dir| {
            std::path::PathBuf::from(dir)
                .join("CameraLink")
                .join("config.json")
        })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            std::path::PathBuf::from(home)
                .join("Library/Application Support/CameraLink/config.json")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
            })
            .map(|dir| dir.join("camera-link").join("config.json"))
    }
}

type Settings = serde_json::Map<String, serde_json::Value>;

/// A missing or corrupt file means default settings, never a crash.
fn load_from(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// Atomic: a crash while saving leaves the previous file intact.
fn save_to(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(settings)?)?;
    std::fs::rename(&temporary, path)
}

/// Read from disk once, then served from memory.
fn settings() -> MutexGuard<'static, Settings> {
    static SETTINGS: OnceLock<Mutex<Settings>> = OnceLock::new();
    SETTINGS
        .get_or_init(|| Mutex::new(config_path().map(|p| load_from(&p)).unwrap_or_default()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

pub fn get_string(key: &str) -> Option<String> {
    settings().get(key)?.as_str().map(str::to_string)
}

pub fn get_bool(key: &str, default: bool) -> bool {
    settings()
        .get(key)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

pub fn set(key: &str, value: serde_json::Value) {
    let mut map = settings();
    map.insert(key.to_string(), value);
    if let Some(path) = config_path() {
        if let Err(error) = save_to(&path, &map) {
            link_core::log(&format!("could not save settings: {error}"));
        }
    }
}

/// Keep running in the system tray when the window is closed.
/// Default ON: Francesco asked for background mode; it can be turned off
/// in Settings, and if the tray is unavailable closing always quits.
pub fn keep_in_tray() -> bool {
    get_bool("keep_in_tray", true)
}

pub fn set_keep_in_tray(enabled: bool) {
    set("keep_in_tray", serde_json::Value::Bool(enabled));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_atomically_and_tolerates_corruption() {
        let dir = std::env::temp_dir().join(format!("camera-link-cfg-{}", std::process::id()));
        let path = dir.join("config.json");
        assert!(load_from(&path).is_empty());
        let mut settings = Settings::new();
        settings.insert("language".into(), "it".into());
        save_to(&path, &settings).unwrap();
        save_to(&path, &settings).unwrap(); // overwrite works on every OS
        assert_eq!(load_from(&path), settings);
        std::fs::write(&path, "{broken").unwrap();
        assert!(load_from(&path).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
