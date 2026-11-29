//! The locale files are embedded in the exe (build.rs `LOCALES` table) instead of read from a locales folder next to
//! it.
use crate::app_core::log;
use crate::ui::native_ui;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/locale_assets.rs"));
}

/// One locales\<iso>.json file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocaleFile {
    pub original_name: String,
    pub eng_name: String,
    pub labels: HashMap<String, String>,
}

/// The locale in use: code, labels (en-US underneath for missing keys) and direction.
#[derive(Clone, Debug)]
pub struct ResolvedLocale {
    pub code: String,
    pub labels: HashMap<String, String>,
    pub rtl: bool,
}

impl ResolvedLocale {
    pub fn text(&self, key: &str) -> String {
        self.labels.get(key).cloned().unwrap_or_else(|| key.to_owned())
    }
}

const FALLBACK: &str = "en-US";

/// Locale files installed as locales\<iso>.json (filename = ISO code). Resolution: chosen code (or the Windows UI
/// language for "system") -> a file with the same language subtag -> en-US -> another en-* -> any file.
pub struct Localization {
    // Keyed by the upper-cased code, so order and lookup ignore case.
    files: BTreeMap<String, (String, LocaleFile)>,
}

impl Localization {
    /// All installed locales by code (sorted).
    pub fn files(&self) -> impl Iterator<Item = (&str, &LocaleFile)> {
        self.files.values().map(|(code, file)| (code.as_str(), file))
    }

    /// `Files.ContainsKey(code)`: case-insensitive.
    pub fn has_file(&self, code: &str) -> bool {
        self.files.contains_key(&code.to_ascii_uppercase())
    }

    /// Loads every readable locale file; None when there is none.
    pub fn load() -> Option<Localization> {
        let mut files = BTreeMap::new();
        for (name, bytes) in embedded::LOCALES {
            let Some(code) = name.strip_suffix(".json") else { continue };
            match serde_json::from_slice::<Option<LocaleFile>>(bytes) {
                Ok(Some(file)) => {
                    files.insert(code.to_ascii_uppercase(), (code.to_owned(), file));
                }
                Ok(None) => {}
                // Skip a broken file; the others still work.
                Err(e) => log::warn("ui", &format!("locale file skipped: {name}: {e}")),
            }
        }
        if files.is_empty() { None } else { Some(Localization { files }) }
    }

    /// `choice` = "system" or an ISO code.
    pub fn resolve(&self, choice: &str) -> ResolvedLocale {
        let wanted = if choice == "system" { native_ui::user_ui_language() } else { choice.to_owned() };
        let code = self.pick(&wanted);
        let file = &self.files[&code.to_ascii_uppercase()].1;
        let mut labels = file.labels.clone();
        if !code.eq_ignore_ascii_case(FALLBACK) {
            if let Some((_, english)) = self.files.get(&FALLBACK.to_ascii_uppercase()) {
                for (key, text) in &english.labels {
                    labels.entry(key.clone()).or_insert_with(|| text.clone());
                }
            }
        }
        let language = subtag(&code);
        let rtl = ["ar", "he", "fa", "ur"].iter().any(|l| language.eq_ignore_ascii_case(l));
        ResolvedLocale { code, labels, rtl }
    }

    // Returns `wanted` as written when a file matches it (case-insensitively).
    fn pick(&self, wanted: &str) -> String {
        if !wanted.is_empty() {
            if self.has_file(wanted) {
                return wanted.to_owned();
            }
            if let Some(same_language) = self.first_with_language(subtag(wanted)) {
                return same_language;
            }
        }
        if self.has_file(FALLBACK) {
            return FALLBACK.to_owned();
        }
        if let Some(english) = self.first_with_language("en") {
            return english;
        }
        self.files.values().next().map(|(code, _)| code.clone()).unwrap_or_default()
    }

    fn first_with_language(&self, language: &str) -> Option<String> {
        self.files().find(|(code, _)| subtag(code).eq_ignore_ascii_case(language)).map(|(code, _)| code.to_owned())
    }
}

fn subtag(code: &str) -> &str {
    code.split_once('-').map_or(code, |(language, _)| language)
}
