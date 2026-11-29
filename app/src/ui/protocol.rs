//! Messages between the app and its web pages: `JsonWriter` writes them, the `ProtocolEnum` tables below name the
//! enum values.
use crate::app_core::connection_manager::KnownDevice;
use crate::app_core::device_state::{
    Battery, BatteryStatus, DeviceCapabilities, DeviceState, EarStatus, HeartRateStatus, HoldDuration, ListeningMode,
    MicSide, PodSettings, PressSpeed, SessionStatus, StemModes,
};
use crate::app_core::mac;
use crate::app_core::models;
use crate::app_core::service_status::ServiceStatus;
use crate::app_core::updater::UpdateStatus;
use crate::app_core::settings_store::{HostSettings, MicConfig, MicMode, SettingsStore, UiPrefs};
use crate::audio::{
    mic_catalog::{self, MicOption},
    mic_pipeline::{MicSlot, MicStatus, StageLoad},
    mixer::{MixerDevice, MixerFlow, MixerState},
};
use crate::nearby::nearby_service::{NearbyOffer, OfferState};
use crate::nearby::proximity::PodBatteries;
use crate::ui::hotkeys::{HotkeyStatus, Hotkeys};
use crate::ui::localization::ResolvedLocale;
use crate::ui::native_ui;
use crate::ui::windows_theme::{self, AccentRamp};
use serde::Deserialize;
use std::fmt::Write;

/// A page -> host message (ui-protocol.md); one shape for every type, unused fields stay default.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PageMessage {
    pub r#type: String,
    pub id: Option<String>,
    pub mode: Option<String>,
    pub name: Option<String>,
    pub side: Option<String>,
    pub theme: Option<String>,
    pub code: Option<String>,
    /// JsonElement: Null when absent.
    pub value: serde_json::Value,
    pub ids: Option<Vec<String>>,
    pub modes: Option<Vec<String>>,
    pub width: f64,
    pub height: f64,
}

/// Utf8JsonWriter's calls the protocol uses, writing compact JSON into a reused buffer. Strings are escaped like
/// JavaScriptEncoder.UnsafeRelaxedJsonEscaping: quotes, backslashes and control characters only.
#[derive(Default)]
pub struct JsonWriter {
    buffer: String,
    comma: bool,
}

/// Numbers `JsonWriter::write_number` takes.
pub trait JsonNumber: std::fmt::Display {}
impl JsonNumber for u8 {}
impl JsonNumber for u16 {}
impl JsonNumber for u32 {}
impl JsonNumber for u64 {}
impl JsonNumber for i32 {}
impl JsonNumber for i64 {}
impl JsonNumber for usize {}
impl JsonNumber for f32 {}
impl JsonNumber for f64 {}

impl JsonWriter {
    fn property(&mut self, name: Option<&str>) {
        if self.comma {
            self.buffer.push(',');
        }
        if let Some(name) = name {
            self.quoted(name);
            self.buffer.push(':');
        }
        self.comma = true;
    }

    fn quoted(&mut self, text: &str) {
        self.buffer.push('"');
        for c in text.chars() {
            match c {
                '"' => self.buffer.push_str("\\\""),
                '\\' => self.buffer.push_str("\\\\"),
                '\n' => self.buffer.push_str("\\n"),
                '\r' => self.buffer.push_str("\\r"),
                '\t' => self.buffer.push_str("\\t"),
                '\u{8}' => self.buffer.push_str("\\b"),
                '\u{c}' => self.buffer.push_str("\\f"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(self.buffer, "\\u{:04X}", c as u32);
                }
                c => self.buffer.push(c),
            }
        }
        self.buffer.push('"');
    }

    /// `None` = an object inside an array.
    pub fn write_start_object<'a>(&mut self, name: impl Into<Option<&'a str>>) {
        self.property(name.into());
        self.buffer.push('{');
        self.comma = false;
    }

    pub fn write_end_object(&mut self) {
        self.buffer.push('}');
        self.comma = true;
    }

    /// `None` = an array inside an array.
    pub fn write_start_array<'a>(&mut self, name: impl Into<Option<&'a str>>) {
        self.property(name.into());
        self.buffer.push('[');
        self.comma = false;
    }

    pub fn write_end_array(&mut self) {
        self.buffer.push(']');
        self.comma = true;
    }

    pub fn write_string(&mut self, name: &str, value: &str) {
        self.property(Some(name));
        self.quoted(value);
    }

    /// Utf8JsonWriter.WriteString with a null string: writes null.
    pub fn write_string_or_null(&mut self, name: &str, value: Option<&str>) {
        match value {
            Some(value) => self.write_string(name, value),
            None => self.write_null(name),
        }
    }

    pub fn write_string_value(&mut self, value: &str) {
        self.property(None);
        self.quoted(value);
    }

    pub fn write_boolean(&mut self, name: &str, value: bool) {
        self.property(Some(name));
        self.buffer.push_str(if value { "true" } else { "false" });
    }

    pub fn write_number(&mut self, name: &str, value: impl JsonNumber) {
        self.property(Some(name));
        let _ = write!(self.buffer, "{value}");
    }

    pub fn write_null(&mut self, name: &str) {
        self.property(Some(name));
        self.buffer.push_str("null");
    }
}

/// Enums the protocol names in lower camel case: every defined member with its name.
pub trait ProtocolEnum: Copy + PartialEq + 'static {
    const NAMES: &'static [(Self, &'static str)];
}

macro_rules! protocol_enum {
    ($($type:ty { $($member:ident: $name:literal),+ $(,)? })+) => {
        $(impl ProtocolEnum for $type {
            const NAMES: &'static [(Self, &'static str)] = &[$((<$type>::$member, $name)),+];
        })+
    };
}

protocol_enum! {
    ListeningMode { Off: "off", NoiseCancellation: "noiseCancellation", Transparency: "transparency", Adaptive: "adaptive" }
    MicSide { Automatic: "automatic", Right: "right", Left: "left" }
    PressSpeed { Default: "default", Slower: "slower", Slowest: "slowest" }
    HoldDuration { Default: "default", Shorter: "shorter", Shortest: "shortest" }
    HeartRateStatus { Off: "off", Starting: "starting", Streaming: "streaming", NoReading: "noReading", Failed: "failed" }
    MicMode { Standard: "standard", VoiceIsolation: "voiceIsolation", WideSpectrum: "wideSpectrum" }
    MixerFlow { Output: "output", Input: "input" }
    MixerState { Active: "active", Disabled: "disabled", NotPresent: "notPresent", Unplugged: "unplugged" }
    OfferState { Offer: "offer", Connecting: "connecting", Connected: "connected", Failed: "failed" }
    HotkeyStatus { Ok: "ok", Toggle: "toggle", Conflict: "conflict", Taken: "taken", Reserved: "reserved" }
    MicStatus { NotActive: "notActive", Starting: "starting", Live: "live", Problem: "problem", Unsupported: "unsupported" }
    MicSlot { Mode: "mode", Enhancement: "enhancement" }
    StageLoad { Loading: "loading", Ready: "ready", Failed: "failed" }
    UpdateStatus { Idle: "idle", Checking: "checking", Downloading: "downloading" }
}

// DeviceCapabilities members in value order (Enum.GetValues), None left out.
const CAPABILITIES: &[(u32, &str)] = &[
    (1 << 0, "listeningMode"),
    (1 << 1, "adaptive"),
    (1 << 2, "earDetection"),
    (1 << 3, "conversationAwareness"),
    (1 << 4, "oneBudAnc"),
    (1 << 5, "personalizedVolume"),
    (1 << 6, "allowOff"),
    (1 << 7, "micSide"),
    (1 << 8, "pressSpeed"),
    (1 << 9, "holdDuration"),
    (1 << 10, "toneVolume"),
    (1 << 11, "hearingAid"),
    (1 << 12, "heartRate"),
    (1 << 13, "mediaAssist"),
];

// Protocol order of Device.stemModes.
const STEM_MODE_ORDER: &[(u8, &str)] = &[(0x01, "off"), (0x02, "noiseCancellation"), (0x04, "transparency"), (0x08, "adaptive")];

/// Writes host -> page messages (one JSON object with "type") with a reused buffer. UI thread only.
#[derive(Default)]
pub struct MessageWriter {
    json: JsonWriter,
}

impl MessageWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a message; write its fields to the returned writer, then call `end`.
    pub fn begin(&mut self, r#type: &str) -> &mut JsonWriter {
        self.json.buffer.clear();
        self.json.comma = false;
        self.json.write_start_object(None);
        self.json.write_string("type", r#type);
        &mut self.json
    }

    pub fn end(&mut self) -> String {
        self.json.write_end_object();
        self.json.buffer.clone()
    }

    /// Lower-camel name of an enum member, e.g. NoiseCancellation -> "noiseCancellation".
    pub fn camel<T: ProtocolEnum>(value: T) -> &'static str {
        T::NAMES.iter().find(|(member, _)| *member == value).map_or("", |(_, name)| name)
    }

    /// Parses a lower-camel enum name (any case); None for unknown or numeric text.
    pub fn try_parse<T: ProtocolEnum>(text: Option<&str>) -> Option<T> {
        let text = text?;
        if text.is_empty() || text.as_bytes()[0].is_ascii_digit() {
            return None;
        }
        // Enum.TryParse ignores surrounding whitespace.
        let trimmed = text.trim();
        T::NAMES.iter().find(|(_, name)| name.eq_ignore_ascii_case(trimmed)).map(|(member, _)| *member)
    }

    pub fn write_battery(w: &mut JsonWriter, name: &str, battery: Battery) {
        let Some(pct) = battery.percent else {
            w.write_null(name);
            return;
        };
        w.write_start_object(name);
        w.write_number("pct", pct);
        w.write_boolean("charging", battery.status == BatteryStatus::Charging);
        w.write_end_object();
    }

    /// Writes the left, right, case and headphone batteries as one object.
    pub fn write_battery_set(w: &mut JsonWriter, name: &str, left: Battery, right: Battery, case: Battery, headphone: Battery) {
        w.write_start_object(name);
        Self::write_battery(w, "left", left);
        Self::write_battery(w, "right", right);
        Self::write_battery(w, "case", case);
        Self::write_battery(w, "headphone", headphone);
        w.write_end_object();
    }

    /// "battery"; after an automatic re-attach the replaced session's until this one reports.
    pub fn write_batteries(w: &mut JsonWriter, s: &DeviceState) {
        let b = s.battery_source();
        Self::write_battery_set(w, "battery", b.left_battery(), b.right_battery(), b.case_battery(), b.headphone_battery());
    }

    /// "ear": per bud (null until the primary bud is known, always null for AirPods Max); after an automatic
    /// re-attach the replaced session's until this one knows a bud.
    pub fn write_ear(w: &mut JsonWriter, s: &DeviceState) {
        let e = s.ear_source();
        w.write_start_object("ear");
        Self::write_bud(w, "left", e.left_ear());
        Self::write_bud(w, "right", e.right_ear());
        w.write_end_object();
    }

    // Protocol names differ from the enum for OutOfEar ("out"); Unknown is sent as null.
    fn write_bud(w: &mut JsonWriter, name: &str, ear: Option<EarStatus>) {
        let value = match ear {
            Some(EarStatus::InEar) => Some("inEar"),
            Some(EarStatus::OutOfEar) => Some("out"),
            Some(EarStatus::InCase) => Some("inCase"),
            Some(EarStatus::Disconnected) => Some("disconnected"),
            _ => None,
        };
        w.write_string_or_null(name, value);
    }

    pub fn write_listening_mode(w: &mut JsonWriter, s: &DeviceState) {
        Self::write_enum(w, "listeningMode", Self::shown(s).listening_mode);
    }

    pub fn write_heart_rate(w: &mut JsonWriter, s: &DeviceState) {
        w.write_string("heartRate", Self::camel(s.heart_rate()));
        Self::write_byte(w, "heartRateBpm", s.heart_rate_bpm());
    }

    /// Every device-side setting except the listening mode (fields of the "settings" message). Ear detection, mic
    /// side and allow off are per-host values (stored, set from attach on); the others are pod-saved, see `shown`.
    pub fn write_setting_fields(w: &mut JsonWriter, s: &DeviceState) {
        Self::write_pod_setting_fields(w, &Self::shown(s), s.ear_detection(), s.allow_off(), s.mic_side());
    }

    fn write_pod_setting_fields(
        w: &mut JsonWriter,
        pod: &PodSettings,
        ear_detection: Option<bool>,
        allow_off: Option<bool>,
        mic_side: Option<MicSide>,
    ) {
        Self::write_bool(w, "earDetection", ear_detection);
        Self::write_bool(w, "conversationAwareness", pod.conversation_awareness);
        Self::write_bool(w, "personalizedVolume", pod.personalized_volume);
        Self::write_bool(w, "oneBudAnc", pod.one_bud_anc);
        Self::write_bool(w, "allowOff", allow_off);
        Self::write_enum(w, "micSide", mic_side);
        Self::write_enum(w, "pressSpeed", pod.press_speed);
        Self::write_enum(w, "holdDuration", pod.hold_duration);
        Self::write_byte(w, "toneVolume", pod.tone_volume);
        Self::write_byte(w, "adaptiveStrength", pod.adaptive_strength);
        Self::write_bool(w, "hearingAidEnrolled", pod.hearing_aid_enrolled);
        w.write_boolean("hearingAidEnabled", pod.hearing_aid_enabled);
        Self::write_bool(w, "mediaAssistCalls", pod.media_assist_calls);
        Self::write_bool(w, "mediaAssistMedia", pod.media_assist_media);
    }

    // Pod-saved settings to show: while checking, the remembered value for each one not reported yet (display only,
    // the session acts on DeviceState alone); afterwards only what the device reported.
    fn shown(s: &DeviceState) -> PodSettings {
        if Self::is_checking(s) { s.get_pod_settings(&s.remembered_settings()) } else { s.get_pod_settings(&PodSettings::default()) }
    }

    /// The "state" value: the attached session's DeviceState, or null.
    pub fn write_state(w: &mut JsonWriter, s: Option<&DeviceState>) {
        let Some(s) = s else {
            w.write_null("state");
            return;
        };
        w.write_start_object("state");
        Self::write_batteries(w, s);
        Self::write_ear(w, s);
        Self::write_listening_mode(w, s);
        Self::write_setting_fields(w, s);
        Self::write_heart_rate(w, s);
        Self::write_caps(w, s);
        Self::write_checking(w, s);
        w.write_end_object();
    }

    /// "caps" of the attached pair: its effective capabilities plus "singleBattery" for AirPods Max, "noStereoMic"
    /// for models without the stereo mic stream and "hdVoice" where HD voice is offered.
    pub fn write_caps(w: &mut JsonWriter, s: &DeviceState) {
        Self::write_caps_of(w, s.capabilities(), s.model_number().as_deref());
    }

    /// "checking": true from attach until the initial report window ends (or the handshake got no answer).
    /// "ready": true once the handshake answered.
    pub fn write_checking(w: &mut JsonWriter, s: &DeviceState) {
        w.write_boolean("checking", Self::is_checking(s));
        w.write_boolean("ready", s.status() == SessionStatus::Ready);
    }

    fn is_checking(s: &DeviceState) -> bool {
        !s.initial_report_done() && s.status() != SessionStatus::NoResponse
    }

    pub fn write_host(w: &mut JsonWriter, host: &HostSettings) {
        w.write_start_object("host");
        w.write_boolean("disableHandsFree", host.disable_hands_free);
        w.write_boolean("lowLatency", host.low_latency);
        w.write_boolean("lowLatencyMic", host.low_latency_mic);
        w.write_string("micMode", Self::camel(host.mic_mode));
        w.write_number("duckPercent", host.duck_percent);
        w.write_boolean("hdVoice", host.hd_voice);
        w.write_end_object();
    }

    /// "micCatalog": each mode's models and the voice enhancements, in picker order.
    pub fn write_mic_catalog(w: &mut JsonWriter) {
        w.write_start_object("micCatalog");
        Self::write_mic_options(w, "standard", mic_catalog::STANDARD);
        Self::write_mic_options(w, "voiceIsolation", mic_catalog::VOICE_ISOLATION);
        Self::write_mic_options(w, "wideSpectrum", mic_catalog::WIDE_SPECTRUM);
        Self::write_mic_options(w, "enhancement", mic_catalog::ENHANCEMENTS);
        w.write_end_object();
    }

    /// "micMuted" (null without Near's mic endpoint), "frameMs" (by id, each model's median frame time measured on
    /// this PC once it ran, to 0.1 ms) and "frameBudgetMs" (at or under it a model keeps up).
    pub fn write_mic_extras(w: &mut JsonWriter, muted: Option<bool>) {
        Self::write_bool(w, "micMuted", muted);
        w.write_start_object("frameMs");
        let mut seen: Vec<&str> = Vec::new();
        let lists = [mic_catalog::STANDARD, mic_catalog::VOICE_ISOLATION, mic_catalog::WIDE_SPECTRUM, mic_catalog::ENHANCEMENTS];
        for option in lists.into_iter().flatten() {
            if seen.contains(&option.id) {
                continue;
            }
            seen.push(option.id);
            if let Some(took) = mic_catalog::frame_time(option.id) {
                w.write_number(option.id, (took.as_secs_f64() * 10_000.).round() / 10.);
            }
        }
        w.write_end_object();
        w.write_number("frameBudgetMs", mic_catalog::REAL_TIME_FRAME.as_secs_f64() * 1000.);
    }

    fn write_mic_options(w: &mut JsonWriter, name: &str, options: &[MicOption]) {
        w.write_start_array(name);
        for option in options {
            w.write_start_object(None);
            w.write_string("id", &option.id);
            w.write_string("name", &option.name);
            w.write_string("weight", &option.weight);
            w.write_number("threads", option.threads);
            w.write_number("mmacs", option.mmacs);
            w.write_number("latencyMs", option.latency_ms);
            w.write_end_object();
        }
        w.write_end_array();
    }

    /// A MicConfig object: modes (Apple's order), models per mode, enhancement (null = Off).
    pub fn write_mic_config(w: &mut JsonWriter, name: &str, config: &MicConfig) {
        w.write_start_object(name);
        w.write_start_array("modes");
        for mode in MicConfig::ALL_MODES {
            if config.modes.contains(&mode) {
                w.write_string_value(Self::camel(mode));
            }
        }
        w.write_end_array();
        w.write_start_object("models");
        for mode in MicConfig::ALL_MODES {
            w.write_string_or_null(Self::camel(mode), config.models.get(&mode).map(|m| m.as_str()));
        }
        w.write_end_object();
        w.write_string_or_null("enhancement", config.enhancement.as_deref());
        w.write_end_object();
    }

    /// "mixer": the endpoint list in Mixer.Devices order with each one's pick and volume, and the page filters. A
    /// pair's Hands-Free mic is left out while that pair's Hands-Free is disabled, unless it is picked.
    pub fn write_mixer(w: &mut JsonWriter, devices: &[MixerDevice], settings: &SettingsStore, prefs: &UiPrefs) {
        let config = settings.mixer();
        w.write_start_object("mixer");
        w.write_start_array("devices");
        for device in devices {
            let on = config.sources.contains(&device.id);
            if device.pair != 0 && !on && settings.get(device.pair).disable_hands_free {
                continue;
            }
            w.write_start_object(None);
            w.write_string("id", &device.id);
            w.write_string("name", &device.name);
            w.write_string("flow", Self::camel(device.flow));
            w.write_string("state", Self::camel(device.state));
            w.write_boolean("on", on);
            w.write_number("volume", config.volume(&device.id));
            w.write_end_object();
        }
        w.write_end_array();
        w.write_boolean("enabled", config.enabled);
        w.write_boolean("hideDisconnected", prefs.mixer_hide_disconnected);
        w.write_boolean("hideDisabled", prefs.mixer_hide_disabled);
        w.write_end_object();
    }

    /// "hotkeys": each bound action with its shortcut, its status and the other actions on the same shortcut.
    /// "char" is the key's character in the current keyboard layout for punctuation keys, whose label depends on
    /// the layout.
    pub fn write_hotkeys(w: &mut JsonWriter, hotkeys: &Hotkeys, sounds: bool) {
        w.write_start_object("hotkeys");
        w.write_boolean("sounds", sounds);
        w.write_start_array("items");
        for (action, shortcut) in hotkeys.bindings() {
            w.write_start_object(None);
            w.write_string("action", &action);
            w.write_number("vk", shortcut.vk);
            w.write_number("mods", shortcut.mods);
            let ch = if matches!(shortcut.vk, 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2) {
                native_ui::map_virtual_key(shortcut.vk as u32, 2) & 0xFFFF
            } else {
                0
            };
            match char::from_u32(ch).filter(|_| ch != 0) {
                Some(c) => {
                    // char.ToUpper: one character in, one out.
                    let mut upper = c.to_uppercase();
                    let c = match (upper.next(), upper.next()) {
                        (Some(u), None) => u,
                        _ => c,
                    };
                    w.write_string("char", c.encode_utf8(&mut [0; 4]));
                }
                None => w.write_null("char"),
            }
            w.write_string("status", Self::camel(hotkeys.status_of(&action)));
            w.write_start_array("with");
            for other in hotkeys.shared_with(&action) {
                w.write_string_value(&other);
            }
            w.write_end_array();
            w.write_end_object();
        }
        w.write_end_array();
        w.write_end_object();
    }

    /// One Device object; `batteries` only for a pair offered nearby. "saved" = the settings remembered for the pair
    /// (display while not attached).
    #[allow(clippy::too_many_arguments)]
    pub fn write_device(
        w: &mut JsonWriter,
        d: &KnownDevice,
        conn: &str,
        batteries: Option<&PodBatteries>,
        host: &HostSettings,
        saved: &PodSettings,
        ear_detection: bool,
        allow_off: bool,
        mic_side: MicSide,
    ) {
        let model = models::from_model_number(d.model_number.as_deref()).unwrap_or(&models::UNKNOWN);
        w.write_start_object(None);
        w.write_string("id", &mac::format(d.address));
        w.write_string("name", &d.name);
        w.write_string("model", &model.name);
        w.write_string("art", &model.art);
        Self::write_caps_of(w, d.capabilities, d.model_number.as_deref());
        w.write_string("conn", conn);
        w.write_boolean("hasKeys", d.has_keys);
        match batteries {
            Some(b) => Self::write_battery_set(w, "batteries", b.left, b.right, b.case, b.headphone),
            None => w.write_null("batteries"),
        }
        Self::write_host(w, host);
        w.write_start_array("stemModes");
        for (bit, name) in STEM_MODE_ORDER {
            if d.stem_modes.0 & bit != 0 {
                w.write_string_value(name);
            }
        }
        w.write_end_array();
        w.write_start_object("saved");
        Self::write_enum(w, "listeningMode", saved.listening_mode);
        Self::write_pod_setting_fields(w, saved, Some(ear_detection), Some(allow_off), Some(mic_side));
        w.write_end_object();
        w.write_end_object();
    }

    /// Parses the page's stem mode names ("off", "noiseCancellation", "transparency", "adaptive"); None on an
    /// unknown name.
    pub fn try_parse_stem_modes(names: &[String]) -> Option<StemModes> {
        let mut modes = 0u8;
        for name in names {
            if name.is_empty() || name.as_bytes()[0].is_ascii_digit() {
                return None;
            }
            let trimmed = name.trim();
            let (bit, _) = STEM_MODE_ORDER.iter().find(|(_, n)| n.eq_ignore_ascii_case(trimmed))?;
            modes |= bit;
        }
        Some(StemModes(modes))
    }

    fn write_caps_of(w: &mut JsonWriter, capabilities: DeviceCapabilities, model_number: Option<&str>) {
        w.write_start_array("caps");
        for (bit, name) in CAPABILITIES {
            if capabilities.0 & bit != 0 {
                w.write_string_value(name);
            }
        }
        if models::from_model_number(model_number).is_some_and(|m| m.single_battery) {
            w.write_string_value("singleBattery");
        }
        if !models::has_stereo_mic(model_number) {
            w.write_string_value("noStereoMic");
        }
        if ServiceStatus::hd_voice_allowed(model_number) {
            w.write_string_value("hdVoice");
        }
        w.write_end_array();
    }

    pub fn write_offer(w: &mut JsonWriter, offer: &NearbyOffer) {
        w.write_start_object(None);
        w.write_string("id", &mac::format(offer.address));
        w.write_string("name", &offer.name);
        w.write_string("art", &offer.model.art);
        let b = &offer.batteries;
        Self::write_battery_set(w, "batteries", b.left, b.right, b.case, b.headphone);
        w.write_string("state", Self::camel(offer.state));
        w.write_end_object();
    }

    /// Also carries "Always show scrollbars", so a colour change or an init re-reads it.
    pub fn write_accent(w: &mut JsonWriter, ramp: Option<&AccentRamp>) {
        w.write_boolean("scrollbars", windows_theme::always_show_scrollbars());
        let Some(ramp) = ramp else {
            w.write_null("accent");
            return;
        };
        w.write_start_object("accent");
        w.write_string("accent", &ramp.accent);
        w.write_string("dark1", &ramp.dark1);
        w.write_string("dark2", &ramp.dark2);
        w.write_string("dark3", &ramp.dark3);
        w.write_string("light1", &ramp.light1);
        w.write_string("light2", &ramp.light2);
        w.write_string("light3", &ramp.light3);
        w.write_end_object();
    }

    /// labels, lang, rtl: the locale fields both inits share.
    pub fn write_locale(w: &mut JsonWriter, locale: &ResolvedLocale) {
        w.write_start_object("labels");
        for (key, text) in &locale.labels {
            w.write_string(key, text);
        }
        w.write_end_object();
        w.write_string("lang", &locale.code);
        w.write_boolean("rtl", locale.rtl);
    }

    fn write_enum<T: ProtocolEnum>(w: &mut JsonWriter, name: &str, value: Option<T>) {
        w.write_string_or_null(name, value.map(Self::camel));
    }

    fn write_bool(w: &mut JsonWriter, name: &str, value: Option<bool>) {
        match value {
            Some(v) => w.write_boolean(name, v),
            None => w.write_null(name),
        }
    }

    fn write_byte(w: &mut JsonWriter, name: &str, value: Option<u8>) {
        match value {
            Some(v) => w.write_number(name, v),
            None => w.write_null(name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_compact_escaped_json() {
        let mut writer = MessageWriter::new();
        let w = writer.begin("t");
        w.write_start_array("a");
        w.write_start_object(None);
        w.write_string("s", "q\"\\\n\u{1}é");
        w.write_end_object();
        w.write_string_value("x");
        w.write_end_array();
        w.write_number("n", 1.5f64);
        w.write_null("z");
        assert_eq!(writer.end(), r#"{"type":"t","a":[{"s":"q\"\\\n\u0001é"},"x"],"n":1.5,"z":null}"#);
        // The buffer is reused.
        writer.begin("u");
        assert_eq!(writer.end(), r#"{"type":"u"}"#);
    }

    #[test]
    fn parses_enum_names_like_enum_try_parse() {
        assert_eq!(MessageWriter::try_parse::<MicMode>(Some("voiceisolation")), Some(MicMode::VoiceIsolation));
        assert_eq!(MessageWriter::try_parse::<MicMode>(Some("1")), None);
        assert_eq!(MessageWriter::try_parse::<MicMode>(None), None);
        assert_eq!(MessageWriter::camel(MicMode::WideSpectrum), "wideSpectrum");
        assert_eq!(MessageWriter::try_parse_stem_modes(&["off".into(), "Adaptive".into()]).map(|m| m.0), Some(0x09));
        assert!(MessageWriter::try_parse_stem_modes(&["none".into()]).is_none());
    }
}
