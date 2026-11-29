//! The locale files are embedded in the exe (build.rs `LOCALES` table) instead of read from a locales folder next to
//! it.
use crate::app_core::log;
use crate::ui::native_ui;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/locale_assets.rs"));
}

/// The names of one locales\<iso>.json file; its labels are parsed only when that locale is resolved, so a start
/// does not build 54 label maps to use one.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocaleFile {
    pub original_name: String,
    pub eng_name: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LocaleLabels {
    labels: HashMap<String, String>,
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
    files: BTreeMap<String, (String, LocaleFile, &'static [u8])>,
}

impl Localization {
    /// All installed locales by code (sorted).
    pub fn files(&self) -> impl Iterator<Item = (&str, &LocaleFile)> {
        self.files.values().map(|(code, file, _)| (code.as_str(), file))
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
                    files.insert(code.to_ascii_uppercase(), (code.to_owned(), file, *bytes));
                }
                Ok(None) => {}
                // Skip a broken file; the others still work.
                Err(e) => log::warn("ui", format!("locale file skipped: {name}: {e}")),
            }
        }
        if files.is_empty() { None } else { Some(Localization { files }) }
    }

    /// `choice` = "system" or an ISO code.
    pub fn resolve(&self, choice: &str) -> ResolvedLocale {
        let wanted = if choice == "system" { native_ui::user_ui_language() } else { choice.to_owned() };
        let code = self.pick(&wanted);
        let mut labels = self.labels(&code);
        if !code.eq_ignore_ascii_case(FALLBACK) && self.has_file(FALLBACK) {
            for (key, text) in self.labels(FALLBACK) {
                labels.entry(key).or_insert(text);
            }
        }
        let language = subtag(&code);
        let rtl = ["ar", "he", "fa", "ur"].iter().any(|l| language.eq_ignore_ascii_case(l));
        ResolvedLocale { code, labels, rtl }
    }

    fn labels(&self, code: &str) -> HashMap<String, String> {
        let Some((_, _, bytes)) = self.files.get(&code.to_ascii_uppercase()) else { return HashMap::new() };
        match serde_json::from_slice::<LocaleLabels>(bytes) {
            Ok(file) => file.labels,
            Err(e) => {
                log::warn("ui", format!("locale labels skipped: {code}: {e}"));
                HashMap::new()
            }
        }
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
        self.files.values().next().map(|(code, _, _)| code.clone()).unwrap_or_default()
    }

    fn first_with_language(&self, language: &str) -> Option<String> {
        self.files().find(|(code, _)| subtag(code).eq_ignore_ascii_case(language)).map(|(code, _)| code.to_owned())
    }
}

fn subtag(code: &str) -> &str {
    code.split_once('-').map_or(code, |(language, _)| language)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_labels_lazily_with_english_underneath() {
        let locales = Localization::load().expect("embedded locales");
        assert!(locales.files().count() > 1);
        let spanish = locales.resolve("es-ES");
        assert_eq!(spanish.code, "es-ES");
        assert_eq!(spanish.text("common.back"), "Atrás");
        let english = locales.resolve("en-US");
        // Every English key is present in any resolved locale.
        assert!(english.labels.keys().all(|key| spanish.labels.contains_key(key)));
        assert_eq!(locales.resolve("xx-YY").code, "en-US");
        assert!(locales.resolve("ar").rtl);
    }

    // The `{name}` placeholders of a label, sorted and de-duplicated.
    fn placeholders(text: &str) -> Vec<&str> {
        let mut names: Vec<&str> = text
            .split('{')
            .skip(1)
            .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
            .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    #[test]
    fn every_locale_has_every_english_key_and_placeholder() {
        let locales = Localization::load().expect("embedded locales");
        let english = locales.labels("en-US");
        assert!(!english.is_empty());
        let mut problems = Vec::new();
        for (code, _) in locales.files() {
            let labels = locales.labels(code);
            for (key, text) in &english {
                match labels.get(key) {
                    None => problems.push(format!("{code}: missing {key}")),
                    Some(translated) if placeholders(translated) != placeholders(text) => {
                        problems.push(format!("{code}: placeholders of {key}"))
                    }
                    Some(_) => {}
                }
            }
        }
        assert!(problems.is_empty(), "{} locale problems:\n{}", problems.len(), problems.join("\n"));
    }
}
