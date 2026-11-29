//! SteelSeries Sonar: its virtual outputs ("SteelSeries Sonar - Gaming", "- Chat", ...) mix into one physical device
//! the user picks in Sonar. Sonar's local web API says which one: GG's core server (address in coreProps.json) lists
//! Sonar's own server, whose redirections map each channel to a Windows endpoint ID. Only loopback addresses are used.
use crate::app_core::{
    http::{self, Url},
    log,
};
use serde_json::Value;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

// The whole lookup (three local requests): Sonar answers in milliseconds, so a hung server costs at most this.
const BUDGET: Duration = Duration::from_millis(1000);
// One audio change asks several times (each linked pair, the router): answers are reused this long, and a failed
// lookup is not retried for longer.
const REUSE: Duration = Duration::from_secs(2);
const REUSE_FAILED: Duration = Duration::from_secs(15);

struct Cached {
    at: Instant,
    channel: &'static str,
    result: Result<Option<String>, ()>,
}

static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// Sonar's channel for one of its virtual render endpoints, from the endpoint's friendly name; None for any other
/// endpoint (and for Sonar's microphone).
pub fn channel(friendly_name: &str) -> Option<&'static str> {
    let lower = friendly_name.to_ascii_lowercase();
    let tail = lower.split_once("steelseries sonar - ")?.1;
    [("gam", "game"), ("chat", "chat"), ("media", "media"), ("aux", "aux")]
        .into_iter()
        .find(|(prefix, _)| tail.starts_with(prefix))
        .map(|(_, channel)| channel)
}

/// The Windows endpoint ID Sonar plays `channel` on, or None when Sonar is not running or the channel has no device.
pub fn routed_endpoint(channel: &'static str) -> Option<String> {
    let now = Instant::now();
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cache.as_ref().filter(|c| c.channel == channel && reusable(c, now)) {
            return c.result.clone().ok().flatten();
        }
    }
    let result = resolve(channel, now + BUDGET).map_err(|e| log::warn("sonar", format!("routing not readable: {e}")));
    let routed = result.clone().ok().flatten();
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached { at: Instant::now(), channel, result });
    routed
}

fn reusable(cached: &Cached, now: Instant) -> bool {
    now.saturating_duration_since(cached.at) < if cached.result.is_ok() { REUSE } else { REUSE_FAILED }
}

fn resolve(channel: &str, deadline: Instant) -> Result<Option<String>, String> {
    let props = std::env::var_os("ProgramData").map(std::path::PathBuf::from).ok_or("no ProgramData")?;
    let props = std::fs::read(props.join(r"SteelSeries\GG\coreProps.json")).map_err(|e| format!("coreProps: {e}"))?;
    let props: Value = serde_json::from_slice(&props).map_err(|e| format!("coreProps: {e}"))?;
    let (host, port) =
        props.get("ggEncryptedAddress").and_then(Value::as_str).and_then(loopback_address).ok_or("no GG address")?;
    let sub_apps = get_json(true, host, port, "/subApps", deadline)?;
    let Some((host, port)) = sonar_server(&sub_apps) else {
        return Ok(None);
    };
    let mode = get_json(false, host, port, "/mode", deadline)?;
    let mode = mode.as_str().unwrap_or("classic");
    let path = if mode == "stream" { "/streamRedirections" } else { "/classicRedirections" };
    Ok(route(mode, &get_json(false, host, port, path, deadline)?, channel))
}

fn get_json(https: bool, host: &str, port: u16, path: &str, deadline: Instant) -> Result<Value, String> {
    // WinHTTP applies the timeout to each phase (connect, send, receive), so one request gets a share of the budget.
    let left = deadline.saturating_duration_since(Instant::now()).as_millis().min(500) as i32;
    if left <= 0 {
        return Err(format!("{path}: no answer within {} ms", BUDGET.as_millis()));
    }
    let (status, body) = http::get(&Url { https, host, port, path }, "", left)?;
    if status != 200 {
        return Err(format!("{path}: HTTP {status}"));
    }
    serde_json::from_slice(&body).map_err(|e| format!("{path}: {e}"))
}

/// "127.0.0.1:6327" or "http://127.0.0.1:54672" -> host and port, only for a loopback host.
fn loopback_address(text: &str) -> Option<(&str, u16)> {
    let rest = text.split_once("://").map_or(text, |(_, rest)| rest).trim_end_matches('/');
    let (host, port) = rest.rsplit_once(':')?;
    (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")).then_some(())?;
    Some((host, port.parse().ok()?))
}

/// Sonar's web server from GG's /subApps, when Sonar runs.
fn sonar_server(sub_apps: &Value) -> Option<(&str, u16)> {
    let sonar = sub_apps.get("subApps")?.get("sonar")?;
    if sonar.get("isRunning").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    loopback_address(sonar.get("metadata")?.get("webServerAddress")?.as_str()?)
}

/// In classic mode every channel has its own redirection; in streamer mode what the user hears is "monitoring".
fn route(mode: &str, redirections: &Value, channel: &str) -> Option<String> {
    let (key, wanted) = if mode == "stream" { ("streamRedirectionId", "monitoring") } else { ("id", channel) };
    redirections
        .as_array()?
        .iter()
        .find(|r| r.get(key).and_then(Value::as_str) == Some(wanted))?
        .get("deviceId")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SPEAKERS: &str = "{0.0.0.00000000}.{6cb487f1-844a-4051-82b5-964e77f1158c}";

    #[test]
    fn answers_are_reused_briefly_and_failures_longer() {
        let at = Instant::now();
        let ok = Cached { at, channel: "game", result: Ok(None) };
        let failed = Cached { at, channel: "game", result: Err(()) };
        assert!(reusable(&ok, at + Duration::from_secs(1)));
        assert!(!reusable(&ok, at + REUSE));
        assert!(reusable(&failed, at + REUSE));
        assert!(!reusable(&failed, at + REUSE_FAILED));
        // A spent budget fails at once, without a request.
        assert!(get_json(false, "127.0.0.1", 1, "/mode", at).is_err());
    }

    #[test]
    fn sonar_channels_come_from_the_endpoint_name() {
        assert_eq!(channel("SteelSeries Sonar - Gaming (SteelSeries Sonar Virtual Audio Device)"), Some("game"));
        assert_eq!(channel("SteelSeries Sonar - Chat"), Some("chat"));
        assert_eq!(channel("SteelSeries Sonar - Media (SteelSeries Sonar Virtual Audio Device)"), Some("media"));
        assert_eq!(channel("SteelSeries Sonar - Aux"), Some("aux"));
        assert_eq!(channel("SteelSeries Sonar - Microphone"), None);
        assert_eq!(channel("Headphones (AirPods Pro)"), None);
        assert_eq!(channel("Speakers (Realtek(R) Audio)"), None);
    }

    #[test]
    fn classic_mode_follows_the_channel_and_stream_mode_the_monitoring_mix() {
        let classic = json!([
            {"id": "aux", "deviceId": "other", "isRunning": true},
            {"id": "game", "deviceId": SPEAKERS, "isRunning": true},
            {"id": "mic", "deviceId": "{0.0.1.00000000}.{ffcac635}", "isRunning": true}
        ]);
        assert_eq!(route("classic", &classic, "game").as_deref(), Some(SPEAKERS));
        assert_eq!(route("classic", &classic, "aux").as_deref(), Some("other"));
        assert_eq!(route("classic", &classic, "chat"), None);
        let stream = json!([
            {"streamRedirectionId": "streaming", "deviceId": "stream-out"},
            {"streamRedirectionId": "monitoring", "deviceId": SPEAKERS},
            {"streamRedirectionId": "mic", "deviceId": ""}
        ]);
        assert_eq!(route("stream", &stream, "game").as_deref(), Some(SPEAKERS));
        let idle = json!([{"streamRedirectionId": "monitoring", "deviceId": ""}]);
        assert_eq!(route("stream", &idle, "game"), None);
        assert_eq!(route("classic", &json!({"error": 1}), "game"), None);
    }

    #[test]
    fn only_loopback_servers_are_used() {
        assert_eq!(loopback_address("127.0.0.1:6327"), Some(("127.0.0.1", 6327)));
        assert_eq!(loopback_address("http://127.0.0.1:54672"), Some(("127.0.0.1", 54672)));
        assert_eq!(loopback_address("http://localhost:80/"), Some(("localhost", 80)));
        assert_eq!(loopback_address("http://192.168.1.5:54672"), None);
        assert_eq!(loopback_address("http://127.0.0.1.evil.com:80"), None);
        assert_eq!(loopback_address("127.0.0.1"), None);
        assert_eq!(loopback_address(""), None);
    }

    #[test]
    fn sonar_server_comes_from_gg_sub_apps_while_it_runs() {
        let running = json!({"subApps": {"sonar": {"isRunning": true,
            "metadata": {"encryptedWebServerAddress": "", "webServerAddress": "http://127.0.0.1:54672"}}}});
        assert_eq!(sonar_server(&running), Some(("127.0.0.1", 54672)));
        let stopped = json!({"subApps": {"sonar": {"isRunning": false,
            "metadata": {"webServerAddress": "http://127.0.0.1:54672"}}}});
        assert_eq!(sonar_server(&stopped), None);
        assert_eq!(sonar_server(&json!({"subApps": {"engine": {}}})), None);
    }
}
