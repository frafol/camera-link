//! Persisted user settings (language, keep-in-tray, startup mode,
//! auto-connect, recent Wi-Fi hosts, USB pairing device id + trusted
//! token) in one JSON file. Reads and writes merge with the existing
//! file so saving one setting never wipes the others. Because the
//! pairing token lives here, the file is written owner-only (0600,
//! parent directory 0700) where the platform allows; on Windows it
//! sits in the per-user profile directory. The pairing code itself
//! is never persisted, and neither code nor token is ever logged.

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
/// Owner-only permissions where the platform allows: the file holds
/// the USB pairing token, so on Unix the temporary file is created
/// 0600 (and tightened if it already existed wider) and the parent
/// directory 0700, both before the rename publishes it.
fn save_to(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let temporary = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(&serde_json::to_vec(settings)?)?;
    }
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

fn persist(map: &Settings) {
    if let Some(path) = config_path() {
        if let Err(error) = save_to(&path, map) {
            link_core::log(&format!("could not save settings: {error}"));
        }
    }
}

pub fn set(key: &str, value: serde_json::Value) {
    let mut map = settings();
    map.insert(key.to_string(), value);
    persist(&map);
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

/// Config keys for USB pairing (see `link_core::pairing`).
const PAIRING_DEVICE_ID_KEY: &str = "pairing_device_id";
const PAIRING_TOKEN_KEY: &str = "pairing_token";

fn pairing_token_from(map: &Settings) -> Option<String> {
    map.get(PAIRING_TOKEN_KEY)
        .and_then(|v| v.as_str())
        .filter(|token| link_core::pairing::is_valid_token(token))
        .map(str::to_string)
}

fn pairing_device_id_from(map: &Settings) -> Option<String> {
    map.get(PAIRING_DEVICE_ID_KEY)
        .and_then(|v| v.as_str())
        .filter(|id| link_core::pairing::is_valid_device_id(id))
        .map(str::to_string)
}

/// Returns the persisted device id, generating and storing one when
/// missing/invalid. A stored token is bound to the device id it was
/// issued for, so regenerating the id drops the token with it.
/// Returns the id and whether the map changed.
fn ensure_device_id_in(map: &mut Settings, generate: impl FnOnce() -> String) -> (String, bool) {
    if let Some(id) = pairing_device_id_from(map) {
        return (id, false);
    }
    let id = generate();
    map.insert(
        PAIRING_DEVICE_ID_KEY.to_string(),
        serde_json::Value::String(id.clone()),
    );
    map.remove(PAIRING_TOKEN_KEY);
    (id, true)
}

fn store_pairing_token_in(map: &mut Settings, token: &str) -> bool {
    if !link_core::pairing::is_valid_token(token) {
        return false;
    }
    map.insert(
        PAIRING_TOKEN_KEY.to_string(),
        serde_json::Value::String(token.to_string()),
    );
    true
}

fn forget_pairing_in(map: &mut Settings) {
    map.remove(PAIRING_TOKEN_KEY);
    map.remove(PAIRING_DEVICE_ID_KEY);
}

/// True when a trusted token (and its device id) is stored, so the
/// USB code field is optional. Read-only: rendering the UI must not
/// generate a device id as a side effect.
pub fn is_paired() -> bool {
    let map = settings();
    pairing_device_id_from(&map).is_some() && pairing_token_from(&map).is_some()
}

/// The stable device id for the pairing handshake, persisted on
/// first use.
pub fn pairing_device_id() -> String {
    let mut map = settings();
    let (id, changed) = ensure_device_id_in(&mut map, link_core::pairing::new_device_id);
    if changed {
        persist(&map);
    }
    id
}

/// Stores the trusted token issued by the phone after code auth.
/// Returns false (storing nothing) for a malformed token.
pub fn store_pairing_token(token: &str) -> bool {
    let mut map = settings();
    if !store_pairing_token_in(&mut map, token) {
        return false;
    }
    persist(&map);
    true
}

/// Forget pairing: deletes the trusted token and the device id, so
/// the next pairing uses a fresh device id and needs the code shown
/// on the phone again.
pub fn forget_pairing() {
    let mut map = settings();
    forget_pairing_in(&mut map);
    persist(&map);
}

/// Builds the handshake identity for one connect attempt: a typed
/// code wins, otherwise the stored trusted token, otherwise no auth
/// (older phone). See `link_core::pairing::select_auth`.
pub fn pairing_identity(
    typed_code: Option<&str>,
) -> Result<link_core::pairing::PairingIdentity, String> {
    let device_id = pairing_device_id();
    let token = {
        let map = settings();
        pairing_token_from(&map)
    };
    let auth = link_core::pairing::select_auth(typed_code, token.as_deref())?;
    Ok(link_core::pairing::PairingIdentity::new(device_id, auth))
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
    fn pairing_token_store_and_forget() {
        let mut map = Settings::new();
        let (id, changed) = ensure_device_id_in(&mut map, link_core::pairing::new_device_id);
        assert!(changed);
        assert!(link_core::pairing::is_valid_device_id(&id));
        // Stable across calls: no regeneration while stored.
        let (again, changed) = ensure_device_id_in(&mut map, || {
            panic!("must not regenerate a stored device id")
        });
        assert_eq!(again, id);
        assert!(!changed);

        let token = "AbC-123_xYzAbC-123_xYz";
        assert!(store_pairing_token_in(&mut map, token));
        assert_eq!(pairing_token_from(&map).as_deref(), Some(token));
        // Malformed tokens are never stored.
        assert!(!store_pairing_token_in(&mut map, "short"));
        assert!(!store_pairing_token_in(&mut map, "has spaces in it!!"));
        assert_eq!(pairing_token_from(&map).as_deref(), Some(token));

        // Forget deletes token AND device id; the next pairing gets
        // a fresh device id.
        forget_pairing_in(&mut map);
        assert!(pairing_token_from(&map).is_none());
        assert!(pairing_device_id_from(&map).is_none());
        let (new_id, changed) = ensure_device_id_in(&mut map, link_core::pairing::new_device_id);
        assert!(changed);
        assert_ne!(new_id, id);
        // Regenerating an id (corrupt/missing) drops a stale token:
        // it was issued for the old device id.
        assert!(store_pairing_token_in(&mut map, token));
        map.insert(
            PAIRING_DEVICE_ID_KEY.to_string(),
            serde_json::Value::String("corrupt".into()),
        );
        let (_, changed) = ensure_device_id_in(&mut map, link_core::pairing::new_device_id);
        assert!(changed);
        assert!(pairing_token_from(&map).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("camera-link-cfg-perm-{}", std::process::id()));
        let path = dir.join("config.json");
        let mut map = Settings::new();
        assert!(store_pairing_token_in(&mut map, "AbC-123_xYzAbC-123_xYz"));
        save_to(&path, &map).unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "config file must be owner-only");
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "config directory must be owner-only");
        // A pre-existing wider file is tightened on the next save.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_to(&path, &map).unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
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
