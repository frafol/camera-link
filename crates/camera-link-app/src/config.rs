//! Persisted user settings (language, keep-in-tray, startup mode,
//! auto-connect, recent Wi-Fi hosts) in one JSON file.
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

pub fn get_value(key: &str) -> Option<serde_json::Value> {
    settings().get(key).cloned()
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

/// One remembered Wi-Fi connection: host and port ONLY. The pairing
/// code changes every session and is never persisted, by design.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RecentWifi {
    pub host: String,
    pub port: u16,
}

/// Newest first, at most this many entries.
pub const MAX_RECENT_WIFI: usize = 8;

/// Adds (or moves to the front) an entry: deduplicated on host+port
/// (hostnames compared case-insensitively), capped at
/// [`MAX_RECENT_WIFI`]. Invalid hosts/ports are ignored.
pub fn push_recent_wifi(list: &mut Vec<RecentWifi>, host: &str, port: u16) {
    let host = host.trim();
    if host.is_empty() || port < 1024 {
        return;
    }
    list.retain(|entry| !(entry.port == port && entry.host.eq_ignore_ascii_case(host)));
    list.insert(
        0,
        RecentWifi {
            host: host.to_string(),
            port,
        },
    );
    list.truncate(MAX_RECENT_WIFI);
}

/// Parses the persisted list, skipping malformed entries. Extra fields
/// in an entry (for example a pairing code written by something else)
/// are dropped, never carried through.
pub fn parse_recent_wifi(value: Option<&serde_json::Value>) -> Vec<RecentWifi> {
    let mut list: Vec<RecentWifi> = Vec::new();
    let Some(entries) = value.and_then(|v| v.as_array()) else {
        return list;
    };
    // Stored newest-first; replay oldest-first through push so the
    // result keeps that order while dedupe/cap rules still apply.
    for entry in entries.iter().rev() {
        let (Some(host), Some(port)) = (
            entry.get("host").and_then(|h| h.as_str()),
            entry
                .get("port")
                .and_then(|p| p.as_u64())
                .and_then(|p| u16::try_from(p).ok()),
        ) else {
            continue;
        };
        push_recent_wifi(&mut list, host, port);
    }
    list
}

/// Serializes host+port only: there is deliberately no code field.
pub fn recent_wifi_to_value(list: &[RecentWifi]) -> serde_json::Value {
    serde_json::Value::Array(
        list.iter()
            .map(|entry| {
                serde_json::json!({
                    "host": entry.host,
                    "port": entry.port,
                })
            })
            .collect(),
    )
}

pub fn recent_wifi() -> Vec<RecentWifi> {
    parse_recent_wifi(get_value("recent_wifi").as_ref())
}

pub fn save_recent_wifi(list: &[RecentWifi]) {
    set("recent_wifi", recent_wifi_to_value(list));
}

/// Remembers a connection and returns the updated list.
pub fn remember_wifi(host: &str, port: u16) -> Vec<RecentWifi> {
    let mut list = recent_wifi();
    push_recent_wifi(&mut list, host, port);
    save_recent_wifi(&list);
    list
}

/// Forgets one connection and returns the updated list.
pub fn forget_wifi(host: &str, port: u16) -> Vec<RecentWifi> {
    let mut list = recent_wifi();
    list.retain(|entry| !(entry.port == port && entry.host.eq_ignore_ascii_case(host.trim())));
    save_recent_wifi(&list);
    list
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

    #[test]
    fn recent_wifi_dedupes_caps_and_orders_newest_first() {
        let mut list = Vec::new();
        push_recent_wifi(&mut list, "192.168.1.20", 8765);
        push_recent_wifi(&mut list, "192.168.1.21", 8765);
        // Same host+port again: moves to the front, no duplicate.
        push_recent_wifi(&mut list, "192.168.1.20", 8765);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].host, "192.168.1.20");
        // Same host, other port: a different entry.
        push_recent_wifi(&mut list, "192.168.1.20", 9000);
        assert_eq!(list.len(), 3);
        // Hostnames dedupe case-insensitively.
        push_recent_wifi(&mut list, "Phone.local", 8765);
        push_recent_wifi(&mut list, "phone.LOCAL", 8765);
        assert_eq!(
            list.iter()
                .filter(|e| e.host.eq_ignore_ascii_case("phone.local"))
                .count(),
            1
        );
        // Invalid entries are ignored.
        push_recent_wifi(&mut list, "  ", 8765);
        push_recent_wifi(&mut list, "192.168.1.99", 80);
        assert!(list.iter().all(|e| e.host != "192.168.1.99"));
        // Cap keeps the newest entries.
        for i in 0..20 {
            push_recent_wifi(&mut list, &format!("10.0.0.{i}"), 8765);
        }
        assert_eq!(list.len(), MAX_RECENT_WIFI);
        assert_eq!(list[0].host, "10.0.0.19");
    }

    #[test]
    fn recent_wifi_persistence_never_contains_a_pairing_code() {
        let mut list = Vec::new();
        push_recent_wifi(&mut list, "192.168.1.20", 8765);
        let value = recent_wifi_to_value(&list);
        let text = value.to_string();
        assert!(
            !text.contains("code"),
            "serialized list leaks a code field: {text}"
        );
        assert_eq!(parse_recent_wifi(Some(&value)), list);
        // Even if a stored entry somehow carries a code, parsing drops
        // it and re-serializing cannot bring it back.
        let poisoned = serde_json::json!([
            {"host": "192.168.1.20", "port": 8765, "code": "123456", "pairing_code": "123456"},
            {"host": "", "port": 8765},
            {"host": "192.168.1.21", "port": "8765"},
            {"host": "192.168.1.22", "port": 70000},
            "garbage"
        ]);
        let parsed = parse_recent_wifi(Some(&poisoned));
        assert_eq!(parsed, list);
        assert!(!recent_wifi_to_value(&parsed).to_string().contains("123456"));
        assert!(parse_recent_wifi(None).is_empty());
    }
}
