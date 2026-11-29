//! Update check: the latest GitHub release of Near against this build's version. Near is installed by hand from the
//! release's zip (the service needs an administrator), so an update is shown with its release page and never
//! installed silently.
use crate::app_core::http::{self, Url};
use serde_json::Value;

pub const RELEASES_URL: &str = "https://github.com/jlbjulio/Near/releases/";
const LATEST_PATH: &str = "/repos/jlbjulio/Near/releases/latest";
const TIMEOUT_MS: i32 = 15_000;

/// Updater state as the UI shows it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
}

/// Empty strings when not set.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct UpdateInfo {
    pub status: UpdateStatus,
    /// A check finished since the app started.
    pub checked: bool,
    /// The newer version, if any.
    pub available: String,
    /// Its release page.
    pub notes_url: String,
    pub error: String,
}

/// A release newer than this build.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Release {
    pub version: String,
    pub url: String,
}

/// Blocking; call off the UI thread. Ok(None) when this build is the latest (or nothing is released yet).
pub fn check() -> Result<Option<Release>, String> {
    let url = Url { https: true, host: "api.github.com", port: 443, path: LATEST_PATH };
    let headers = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28";
    let (status, body) = http::get(&url, headers, TIMEOUT_MS)?;
    match status {
        200 => newer(&parse_latest(&body)?, env!("CARGO_PKG_VERSION")),
        404 => Ok(None),
        _ => Err(format!("GitHub answered HTTP {status}")),
    }
}

fn parse_latest(body: &[u8]) -> Result<Release, String> {
    let release: Value = serde_json::from_slice(body).map_err(|e| format!("release: {e}"))?;
    let field = |name: &str| release.get(name).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let version = field("tag_name");
    let url = field("html_url");
    // Only Near's own release pages are ever opened.
    if !is_release_page(&url) {
        return Err(format!("unexpected release page {url:?}"));
    }
    Ok(Release { version: version.trim_start_matches(['v', 'V']).to_string(), url })
}

/// One of Near's release pages: the only links the update note opens.
pub fn is_release_page(url: &str) -> bool {
    url.to_ascii_lowercase().starts_with(&RELEASES_URL.to_ascii_lowercase())
}

fn newer(release: &Release, current: &str) -> Result<Option<Release>, String> {
    let latest = parse_version(&release.version).ok_or_else(|| format!("unreadable version {:?}", release.version))?;
    let current = parse_version(current).ok_or_else(|| format!("unreadable version {current:?}"))?;
    Ok((latest > current).then(|| release.clone()))
}

/// "1.2.3", "v1.2" or "1.2.3-beta" -> [1, 2, 3]; missing parts are 0, a suffix after '-' or '+' is ignored.
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let core = text.trim().trim_start_matches(['v', 'V']).split(['-', '+']).next()?;
    let mut parts = [0u64; 3];
    let mut count = 0;
    for part in core.split('.') {
        if count == 3 {
            return None;
        }
        parts[count] = part.parse().ok()?;
        count += 1;
    }
    Some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> Release {
        Release { version: version.into(), url: format!("{RELEASES_URL}tag/v{version}") }
    }

    #[test]
    fn versions_compare_by_number_not_text() {
        assert_eq!(parse_version("1.0.13"), Some([1, 0, 13]));
        assert_eq!(parse_version("v2.1"), Some([2, 1, 0]));
        assert_eq!(parse_version("1.0.14-beta.1"), Some([1, 0, 14]));
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("one"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(newer(&release("1.0.14"), "1.0.13"), Ok(Some(release("1.0.14"))));
        assert_eq!(newer(&release("1.0.10"), "1.0.9"), Ok(Some(release("1.0.10"))));
        assert_eq!(newer(&release("1.0.13"), "1.0.13"), Ok(None));
        assert_eq!(newer(&release("1.0.9"), "1.0.13"), Ok(None));
        assert_eq!(newer(&release("2.0"), "1.9.9"), Ok(Some(release("2.0"))));
        assert!(newer(&release("latest"), "1.0.13").is_err());
    }

    #[test]
    fn the_latest_release_is_read_from_githubs_answer() {
        let body = br#"{"tag_name": "v1.1.0", "name": "Near 1.1.0", "html_url": "https://github.com/jlbjulio/Near/releases/tag/v1.1.0", "draft": false}"#;
        let latest = parse_latest(body).unwrap();
        assert_eq!(latest, Release { version: "1.1.0".into(), url: "https://github.com/jlbjulio/Near/releases/tag/v1.1.0".into() });
        assert!(parse_latest(br#"{"tag_name": "v1.1.0", "html_url": "https://example.com/near"}"#).is_err());
        assert!(parse_latest(br#"{"message": "Not Found"}"#).is_err());
        assert!(parse_latest(b"<html>").is_err());
    }
}
