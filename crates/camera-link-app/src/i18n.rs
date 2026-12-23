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

impl I18n {
    pub fn new() -> Self {
        Self {
            code: "en".into(),
            strings: HashMap::new(),
            rx: None,
            downloading: false,
        }
    }

    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        self.strings.get(key).map(String::as_str).unwrap_or(key)
    }

    pub fn select(&mut self, code: &str) {
        if code == self.code {
            return;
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
            if let Ok(result) = rx.try_recv() {
                self.downloading = false;
                self.rx = None;
                if let Ok(map) = result {
                    self.strings = map;
                }
            }
        }
    }
}
