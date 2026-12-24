//! Persisted user settings (language, keep-in-tray) in one JSON file.
//! Reads and writes merge with the existing file so saving one setting
//! never wipes the others.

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

fn load() -> serde_json::Map<String, serde_json::Value> {
    config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

pub fn get_string(key: &str) -> Option<String> {
    load().get(key)?.as_str().map(str::to_string)
}

pub fn get_bool(key: &str, default: bool) -> bool {
    load().get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

pub fn set(key: &str, value: serde_json::Value) {
    let Some(path) = config_path() else {
        return;
    };
    let mut map = load();
    map.insert(key.to_string(), value);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(&serde_json::Value::Object(map)) {
        let _ = std::fs::write(&path, text);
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
