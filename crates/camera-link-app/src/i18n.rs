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

    /// Owned copy of the current strings (no download channel), so
    /// background threads can translate their user-visible result messages.
    pub fn snapshot(&self) -> Self {
        Self {
            code: self.code.clone(),
            strings: self.strings.clone(),
            rx: None,
            downloading: false,
        }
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

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    const LOCALES: &[(&str, &str)] = &[
        ("en", include_str!("../../../locales/en.json")),
        ("it", include_str!("../../../locales/it.json")),
        ("es", include_str!("../../../locales/es.json")),
        ("fr", include_str!("../../../locales/fr.json")),
        ("de", include_str!("../../../locales/de.json")),
        ("pt", include_str!("../../../locales/pt.json")),
    ];

    fn parse(text: &str) -> BTreeMap<String, String> {
        serde_json::from_str(text).expect("locale file must be a JSON string map")
    }

    fn placeholders(text: &str) -> (usize, usize) {
        (text.matches("{}").count(), text.matches("{:.0}").count())
    }

    #[test]
    fn locales_have_exact_key_parity() {
        let english = parse(LOCALES[0].1);
        let english_keys: BTreeSet<&String> = english.keys().collect();
        assert!(!english.is_empty());
        for (code, text) in LOCALES {
            let locale = parse(text);
            let keys: BTreeSet<&String> = locale.keys().collect();
            assert_eq!(
                keys, english_keys,
                "key set of {code}.json differs from en.json"
            );
            for (key, value) in &locale {
                assert!(
                    !value.trim().is_empty(),
                    "{code}.json: empty value for {key:?}"
                );
                assert_eq!(
                    placeholders(value),
                    placeholders(key),
                    "{code}.json: placeholders of {key:?} must match the English template"
                );
                // Glyphs the bundled font lacks (rendered as boxes): keys and
                // translations must use the ASCII spellings instead.
                for glyph in [
                    '\u{2192}', '\u{25cf}', '\u{2026}', '\u{2014}', '\u{b7}', '\u{d7}',
                ] {
                    assert!(
                        !key.contains(glyph) && !value.contains(glyph),
                        "{code}.json: {key:?} contains unsupported glyph {glyph:?}"
                    );
                }
            }
        }
        // English is the source language: every value is its own key.
        for (key, value) in &english {
            assert_eq!(key, value, "en.json value must equal its key");
        }
    }

    #[test]
    fn every_literal_t_key_exists_in_english() {
        let english = parse(LOCALES[0].1);
        let main = include_str!("main.rs");
        let mut rest = main;
        let mut checked = 0;
        while let Some(start) = rest.find(".t(") {
            rest = rest[start + 3..].trim_start();
            // Skip variable keys: t(status_label), t(if narrow { .. }), ...
            let Some(quoted) = rest.strip_prefix('"') else {
                continue;
            };
            rest = quoted;
            let mut key = String::new();
            let mut chars = rest.chars();
            loop {
                match chars.next() {
                    Some('\\') => {
                        if let Some(escaped) = chars.next() {
                            key.push(escaped);
                        }
                    }
                    Some('"') | None => break,
                    Some(c) => key.push(c),
                }
            }
            assert!(
                english.contains_key(&key),
                "main.rs uses i18n key missing from en.json: {key:?}"
            );
            checked += 1;
        }
        assert!(
            checked > 50,
            "expected many literal t() keys, found {checked}"
        );
    }
}
