//! UI translations. English is embedded and is the default; other languages
//! are downloaded on demand from the repository's `locales/` folder (produced
//! by a translator, reviewed in git) and cached in the temp directory, so a
//! translation fix ships without an app update.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver};

pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("it", "Italiano"),
    ("es", "Español"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("pt", "Português"),
];

pub struct I18n {
    pub code: String,
    strings: HashMap<String, String>,
    rx: Option<Receiver<Result<HashMap<String, String>, String>>>,
    pub downloading: bool,
}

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

fn saved_language() -> Option<String> {
    let text = std::fs::read_to_string(config_path()?).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let code = value["language"].as_str()?;
    LANGUAGES
        .iter()
        .any(|(known, _)| *known == code)
        .then(|| code.to_string())
}

fn save_language(code: &str) {
    if let Some(path) = config_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, format!("{{\"language\":\"{code}\"}}"));
    }
}

impl I18n {
    pub fn new() -> Self {
        let mut i18n = Self {
            code: "en".into(),
            strings: HashMap::new(),
            rx: None,
            downloading: false,
        };
        if let Some(code) = saved_language() {
            if code != "en" {
                i18n.select_inner(&code, false);
            }
        }
        i18n
    }

    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        self.strings.get(key).map(String::as_str).unwrap_or(key)
    }

    pub fn select(&mut self, code: &str) {
        self.select_inner(code, true);
    }

    fn select_inner(&mut self, code: &str, save: bool) {
        if code == self.code {
            return;
        }
        if save {
            save_language(code);
        }
        self.code = code.to_string();
        self.strings.clear();
        if code == "en" {
            return;
        }
        // Cache first, then refresh from the repository in the background.
        let cache = std::env::temp_dir().join(format!("camera-link-locale-{code}.json"));
        if let Ok(text) = std::fs::read_to_string(&cache) {
            if let Ok(map) = serde_json::from_str(&text) {
                self.strings = map;
            }
        }
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.downloading = true;
        let code = code.to_string();
        std::thread::spawn(move || {
            let url = format!(
                "https://raw.githubusercontent.com/frafol/camera-link/main/locales/{code}.json"
            );
            let result = ureq::get(&url)
                .timeout(std::time::Duration::from_secs(15))
                .call()
                .map_err(|e| e.to_string())
                .and_then(|response| {
                    response
                        .into_string()
                        .map_err(|e| e.to_string())
                        .and_then(|text| {
                            let map: HashMap<String, String> =
                                serde_json::from_str(&text).map_err(|e| e.to_string())?;
                            let _ = std::fs::write(&cache, &text);
                            Ok(map)
                        })
                });
            let _ = tx.send(result);
        });
    }

    pub fn poll(&mut self) {
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.downloading = false;
                    self.rx = None;
                    if let Ok(map) = result {
                        self.strings = map;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.downloading = false;
                    self.rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}
