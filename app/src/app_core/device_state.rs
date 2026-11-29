//! Flag enums (DeviceChange, DeviceCapabilities, StemModes) are newtypes over their integer with associated consts,
//! bit operators, `contains`/`intersects`, Display as comma-separated names ("A, B", "None") and serde as
//! settings.json stores them (string names, or the number when a bit has no name).
use crate::app_core::{aap, log};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

macro_rules! flags {
    ($(#[$meta:meta])* $name:ident($repr:ty) { $($(#[$flag_meta:meta])* $flag:ident = $value:expr, $text:literal;)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
        pub struct $name(pub $repr);

        #[allow(dead_code)] // One API for every flag type; each uses a different subset.
        impl $name {
            pub const NONE: Self = Self(0);
            $($(#[$flag_meta])* pub const $flag: Self = Self($value);)*
            const NAMES: &[(&str, $repr)] = &[$(($text, $value)),*];

            pub const fn bits(self) -> $repr {
                self.0
            }

            /// Keeps every bit, named or not.
            pub const fn from_bits(bits: $repr) -> Self {
                Self(bits)
            }

            pub const fn union(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }

            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }

            /// Every bit of `other` is set.
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }

            /// Any bit of `other` is set.
            pub const fn intersects(self, other: Self) -> bool {
                self.0 & other.0 != 0
            }

            fn parse(text: &str) -> Option<Self> {
                let mut value: $repr = 0;
                for part in text.split(',') {
                    let part = part.trim();
                    if part.eq_ignore_ascii_case("None") {
                        continue;
                    }
                    value |= match Self::NAMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(part)) {
                        Some((_, v)) => *v,
                        None => part.parse::<$repr>().ok()?,
                    };
                }
                Some(Self(value))
            }
        }

        impl std::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, rhs: Self) -> Self {
                Self(self.0 | rhs.0)
            }
        }

        impl std::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: Self) {
                self.0 |= rhs.0;
            }
        }

        impl std::ops::BitAnd for $name {
            type Output = Self;
            fn bitand(self, rhs: Self) -> Self {
                Self(self.0 & rhs.0)
            }
        }

        impl std::ops::BitAndAssign for $name {
            fn bitand_assign(&mut self, rhs: Self) {
                self.0 &= rhs.0;
            }
        }

        impl std::ops::Not for $name {
            type Output = Self;
            fn not(self) -> Self {
                Self(!self.0)
            }
        }

        // "None" for 0, names in ascending order, or the number when a bit has no name.
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                if self.0 == 0 {
                    return f.write_str("None");
                }
                let mut rest = self.0;
                let names: Vec<&str> =
                    Self::NAMES.iter().filter(|(_, v)| self.0 & v == *v).map(|(n, v)| { rest &= !v; *n }).collect();
                if rest != 0 { write!(f, "{}", self.0) } else { f.write_str(&names.join(", ")) }
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let text = self.to_string();
                if text.starts_with(|c: char| c.is_ascii_digit()) { s.serialize_u64(self.0 as u64) } else { s.serialize_str(&text) }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Visitor;
                impl serde::de::Visitor<'_> for Visitor {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str(concat!("a ", stringify!($name), " name list or number"))
                    }
                    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<$name, E> {
                        $name::parse(v).ok_or_else(|| E::custom(format!("unknown {} {v:?}", stringify!($name))))
                    }
                    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<$name, E> {
                        <$repr>::try_from(v).map($name).map_err(E::custom)
                    }
                    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<$name, E> {
                        <$repr>::try_from(v).map($name).map_err(E::custom)
                    }
                }
                d.deserialize_any(Visitor)
            }
        }
    };
}

flags! {
    /// What a single `AapSession` changed notification changed.
    DeviceChange(u32) {
        /// `DeviceState::status` changed.
        CONNECTION = 1 << 0, "Connection";
        /// Name / model (AAP 0x1D).
        IDENTITY = 1 << 1, "Identity";
        BATTERY = 1 << 2, "Battery";
        /// Primary/secondary ear status or the left/right bud mapping.
        EAR = 1 << 3, "Ear";
        LISTENING_MODE = 1 << 4, "ListeningMode";
        /// Any device-side setting other than the listening mode.
        SETTINGS = 1 << 5, "Settings";
        CONVERSATION_LEVEL = 1 << 6, "ConversationLevel";
        HEART_RATE = 1 << 7, "HeartRate";
        /// Proximity keys were received and differed from the stored ones.
        KEYS = 1 << 8, "Keys";
        /// `DeviceState::capabilities` changed.
        CAPABILITIES = 1 << 9, "Capabilities";
        /// The initial report window after attach ended.
        INITIAL_REPORT = 1 << 10, "InitialReport";
        /// The stored stem press-and-hold cycle of the pair changed (written by the session itself).
        STEM_MODES = 1 << 11, "StemModes";
    }
}

flags! {
    /// Features reported over AAP or in the model baseline; features in neither are hidden.
    DeviceCapabilities(u32) {
        /// Listening mode 0x0D: Off, Noise Cancellation, Transparency.
        LISTENING_MODE = 1 << 0, "ListeningMode";
        /// Adaptive listening mode: adaptive strength 0x2E reported, or listening mode 4 seen.
        ADAPTIVE = 1 << 1, "Adaptive";
        EAR_DETECTION = 1 << 2, "EarDetection";
        CONVERSATION_AWARENESS = 1 << 3, "ConversationAwareness";
        ONE_BUD_ANC = 1 << 4, "OneBudAnc";
        PERSONALIZED_VOLUME = 1 << 5, "PersonalizedVolume";
        ALLOW_OFF = 1 << 6, "AllowOff";
        MIC_SIDE = 1 << 7, "MicSide";
        PRESS_SPEED = 1 << 8, "PressSpeed";
        HOLD_DURATION = 1 << 9, "HoldDuration";
        TONE_VOLUME = 1 << 10, "ToneVolume";
        /// Hearing aid 0x2C reported (enrollment is `DeviceState::hearing_aid_enrolled`).
        HEARING_AID = 1 << 11, "HearingAid";
        /// Heart-rate state 0x30 reported, or a heart-rate reading arrived.
        HEART_RATE = 1 << 12, "HeartRate";
        /// Media Assist record (AAP 0x53) reported.
        MEDIA_ASSIST = 1 << 13, "MediaAssist";
    }
}

flags! {
    /// Listening modes the stem press-and-hold cycles through (setting 0x1A bitmask; at least two).
    StemModes(u8) {
        OFF = 0x01, "Off";
        NOISE_CANCELLATION = 0x02, "NoiseCancellation";
        TRANSPARENCY = 0x04, "Transparency";
        ADAPTIVE = 0x08, "Adaptive";
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SessionStatus {
    #[default]
    Initializing,
    Ready,
    /// The device did not answer the handshake within 10 s.
    NoResponse,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum ListeningMode {
    Off = 1,
    NoiseCancellation = 2,
    Transparency = 3,
    Adaptive = 4,
}

impl ListeningMode {
    pub fn from_repr(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Off,
            2 => Self::NoiseCancellation,
            3 => Self::Transparency,
            4 => Self::Adaptive,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub enum MicSide {
    #[default]
    Automatic = 0,
    Right = 1,
    Left = 2,
}

impl MicSide {
    pub fn from_repr(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Automatic,
            1 => Self::Right,
            2 => Self::Left,
            _ => return None,
        })
    }
}

/// Press speed (setting 0x17).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub enum PressSpeed {
    #[default]
    Default = 0,
    Slower = 1,
    Slowest = 2,
}

impl PressSpeed {
    pub fn from_repr(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Default,
            1 => Self::Slower,
            2 => Self::Slowest,
            _ => return None,
        })
    }
}

/// Press-and-hold duration (setting 0x18).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub enum HoldDuration {
    #[default]
    Default = 0,
    Shorter = 1,
    Shortest = 2,
}

impl HoldDuration {
    pub fn from_repr(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Default,
            1 => Self::Shorter,
            2 => Self::Shortest,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum EarStatus {
    InEar,
    OutOfEar,
    InCase,
    Disconnected,
    Unknown,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum BatteryStatus {
    #[default]
    Unknown,
    Charging,
    Discharging,
    Disconnected,
}

/// One battery component; `Battery::default()` = not reported / absent.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Battery {
    pub percent: Option<u8>,
    pub status: BatteryStatus,
}

/// Settings stored on the AirPods themselves (ear detection, mic side, allow off and stem modes are per host);
/// None = never seen. Remembered per pair for display only.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PodSettings {
    pub listening_mode: Option<ListeningMode>,
    pub conversation_awareness: Option<bool>,
    pub personalized_volume: Option<bool>,
    pub one_bud_anc: Option<bool>,
    pub press_speed: Option<PressSpeed>,
    pub hold_duration: Option<HoldDuration>,
    pub tone_volume: Option<u8>,
    pub adaptive_strength: Option<u8>,
    pub hearing_aid_enrolled: Option<bool>,
    pub hearing_aid_enabled: bool,
    pub media_assist_calls: Option<bool>,
    pub media_assist_media: Option<bool>,
}

impl PodSettings {
    #[cfg(test)]
    pub const NONE: PodSettings = PodSettings {
        listening_mode: None,
        conversation_awareness: None,
        personalized_volume: None,
        one_bud_anc: None,
        press_speed: None,
        hold_duration: None,
        tone_volume: None,
        adaptive_strength: None,
        hearing_aid_enrolled: None,
        hearing_aid_enabled: false,
        media_assist_calls: None,
        media_assist_media: None,
    };
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum HeartRateStatus {
    #[default]
    Off,
    Starting,
    Streaming,
    /// No sensor reading after every start attempt.
    NoReading,
    /// A start packet could not be written.
    Failed,
}

const NOT_REPORTED: u8 = 0xFF;
const LEFT: usize = 0;
const RIGHT: usize = 1;
const CASE: usize = 2;
const HEADPHONE: usize = 3;

/// How long sent listening modes wait for their reports, counted from the last request or report.
pub const LISTENING_MODE_QUIET_MS: u64 = 3000;

/// Device-reported state of one attached session. Written only under the session's lock (read loop or command
/// completion); every read takes the state's own short lock, so consumers may read it from any thread, including
/// from a session's changed handler.
pub struct DeviceState {
    inner: Mutex<Inner>,
    /// Pod settings seen on an earlier attach, shown only until the initial report; never merged into this state.
    remembered_settings: PodSettings,
    // UI display only: the battery and ear sources of the session this one replaced in an automatic re-attach
    // (carry_over). Cleared once this session reports both, so earlier sessions are never chained.
    previous: Mutex<Option<Sources>>,
}

#[derive(Clone)]
struct Sources {
    battery: Arc<DeviceState>,
    ear: Arc<DeviceState>,
}

/// A `DeviceState` to read from: the session's own, or a replaced session's carried over.
pub enum Source<'a> {
    Own(&'a DeviceState),
    Carried(Arc<DeviceState>),
}

impl std::ops::Deref for Source<'_> {
    type Target = DeviceState;

    fn deref(&self) -> &DeviceState {
        match self {
            Source::Own(state) => state,
            Source::Carried(state) => state,
        }
    }
}

struct Inner {
    // Indexed by AAP control-setting id (0x09 packets); NOT_REPORTED until the device reports it.
    settings: [u8; 0x40],
    batteries: [Battery; 4],
    hearing_aid_enabled: u8,
    // Latest valid 0x53 record, replaced whole and never changed in place.
    media_assist: Option<Vec<u8>>,
    baseline: DeviceCapabilities,
    // AAP battery component of the primary bud (aap::LEFT_COMPONENT / RIGHT_COMPONENT / HEADPHONE_COMPONENT); 0 = unknown.
    primary_pod: u8,
    bud_role_seen: bool,
    // Sent listening modes not yet reported back, oldest first. The newest is shown to avoid flicker until
    // LISTENING_MODE_QUIET_MS after the last request or report, then the device's latest report wins.
    sent_modes: Vec<(i32, u8)>,
    sent_mode_id: i32,
    sent_modes_until: Instant,
    // Latest listening mode the device reported (applied or not); 0 = none yet.
    device_mode: u8,
    // A battery packet arrived in this session.
    battery_reported: bool,
    status: SessionStatus,
    capabilities: DeviceCapabilities,
    reported: DeviceCapabilities,
    initial_report_done: bool,
    name: Option<String>,
    model_number: Option<String>,
    model_name: Option<String>,
    primary_ear: Option<EarStatus>,
    secondary_ear: Option<EarStatus>,
    conversation_level: Option<u8>,
    heart_rate: HeartRateStatus,
    heart_rate_bpm: Option<u8>,
    heart_rate_confidence: u8,
    heart_rate_available: bool,
}

impl DeviceState {
    /// `remembered`: reported on any earlier attach. `baseline`: baseline of the last known model.
    /// `remembered_settings`: see `remembered_settings`.
    pub fn new(
        remembered: DeviceCapabilities,
        baseline: DeviceCapabilities,
        remembered_settings: PodSettings,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                settings: [NOT_REPORTED; 0x40],
                batteries: [Battery::default(); 4],
                hearing_aid_enabled: NOT_REPORTED,
                media_assist: None,
                baseline,
                primary_pod: 0,
                bud_role_seen: false,
                sent_modes: Vec::new(),
                sent_mode_id: 0,
                sent_modes_until: Instant::now(),
                device_mode: 0,
                battery_reported: false,
                status: SessionStatus::Initializing,
                capabilities: remembered | baseline,
                reported: remembered,
                initial_report_done: false,
                name: None,
                model_number: None,
                model_name: None,
                primary_ear: None,
                secondary_ear: None,
                conversation_level: None,
                heart_rate: HeartRateStatus::Off,
                heart_rate_bpm: None,
                heart_rate_confidence: 0,
                heart_rate_available: false,
            }),
            remembered_settings,
            previous: Mutex::new(None),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> SessionStatus {
        self.lock().status
    }

    pub fn set_status(&self, status: SessionStatus) {
        self.lock().status = status;
    }

    /// `reported` plus the baseline of the model.
    pub fn capabilities(&self) -> DeviceCapabilities {
        self.lock().capabilities
    }

    /// Persisted: capabilities reported on any attach. Only grows.
    pub fn reported(&self) -> DeviceCapabilities {
        self.lock().reported
    }

    /// The initial report has ended: 1 s after the device's first 0x09 setting.
    pub fn initial_report_done(&self) -> bool {
        self.lock().initial_report_done
    }

    /// Pod settings seen on an earlier attach, shown only until the initial report; never merged into this state.
    pub fn remembered_settings(&self) -> &PodSettings {
        &self.remembered_settings
    }

    pub fn name(&self) -> Option<String> {
        self.lock().name.clone()
    }

    pub fn set_name(&self, name: Option<String>) {
        self.lock().name = name;
    }

    pub fn model_number(&self) -> Option<String> {
        self.lock().model_number.clone()
    }

    pub fn set_model_number(&self, number: Option<String>) {
        self.lock().model_number = number;
    }

    pub fn model_name(&self) -> Option<String> {
        self.lock().model_name.clone()
    }

    pub fn set_model_name(&self, name: Option<String>) {
        self.lock().model_name = name;
    }

    pub fn left_battery(&self) -> Battery {
        self.lock().batteries[LEFT]
    }

    pub fn right_battery(&self) -> Battery {
        self.lock().batteries[RIGHT]
    }

    pub fn case_battery(&self) -> Battery {
        self.lock().batteries[CASE]
    }

    /// Over-ear models (AirPods Max).
    pub fn headphone_battery(&self) -> Battery {
        self.lock().batteries[HEADPHONE]
    }

    pub fn primary_ear(&self) -> Option<EarStatus> {
        self.lock().primary_ear
    }

    pub fn set_primary_ear(&self, ear: Option<EarStatus>) {
        self.lock().primary_ear = ear;
    }

    pub fn secondary_ear(&self) -> Option<EarStatus> {
        self.lock().secondary_ear
    }

    pub fn set_secondary_ear(&self, ear: Option<EarStatus>) {
        self.lock().secondary_ear = ear;
    }

    /// None while the primary bud is unknown, and for over-ear models.
    pub fn left_ear(&self) -> Option<EarStatus> {
        self.lock().left_ear()
    }

    /// Ear status of the right bud; see `left_ear`.
    pub fn right_ear(&self) -> Option<EarStatus> {
        self.lock().right_ear()
    }

    pub fn listening_mode(&self) -> Option<ListeningMode> {
        match self.lock().settings[aap::LISTENING_MODE_ID as usize] {
            v @ 1..=4 => ListeningMode::from_repr(v),
            _ => None,
        }
    }

    pub fn ear_detection(&self) -> Option<bool> {
        self.lock().flag(aap::EAR_DETECTION_ID)
    }

    pub fn conversation_awareness(&self) -> Option<bool> {
        self.lock().flag(aap::CONVERSATION_AWARENESS_ID)
    }

    pub fn allow_off(&self) -> Option<bool> {
        self.lock().flag(aap::ALLOW_OFF_ID)
    }

    pub fn one_bud_anc(&self) -> Option<bool> {
        self.lock().flag(aap::ONE_BUD_ANC_ID)
    }

    pub fn mic_side(&self) -> Option<MicSide> {
        MicSide::from_repr(self.lock().settings[aap::MIC_SIDE_ID as usize])
    }

    pub fn hearing_aid_enrolled(&self) -> Option<bool> {
        self.lock().flag(aap::HEARING_AID_ID)
    }

    /// Hearing aid (0x2C enabled byte) and Hearing Assist (0x33) both on.
    pub fn hearing_aid_enabled(&self) -> bool {
        self.lock().hearing_aid_enabled()
    }

    /// Media Assist for calls: the 0x53 calls flag and Hearing Assist (0x33) both on; None until 0x53 is reported.
    pub fn media_assist_calls(&self) -> Option<bool> {
        self.lock().media_assist_on(aap::MEDIA_ASSIST_CALLS_OFFSET)
    }

    /// Media Assist for music and video: the 0x53 media flag and Hearing Assist (0x33) both on; None until 0x53 is
    /// reported.
    pub fn media_assist_media(&self) -> Option<bool> {
        self.lock().media_assist_on(aap::MEDIA_ASSIST_MEDIA_OFFSET)
    }

    /// Raw 0x2C enabled byte (01 on, 02 off); FF until reported.
    pub fn hearing_aid_enabled_byte(&self) -> u8 {
        self.lock().hearing_aid_enabled
    }

    /// Raw Hearing Assist 0x33, shared by Hearing Aid and Media Assist.
    pub fn hearing_assist(&self) -> Option<bool> {
        self.lock().flag(aap::HEARING_ASSIST_ID)
    }

    pub fn media_assist_record(&self) -> Option<Vec<u8>> {
        self.lock().media_assist.clone()
    }

    /// Conversation-awareness level (0x4B byte 9).
    pub fn conversation_level(&self) -> Option<u8> {
        self.lock().conversation_level
    }

    pub fn set_conversation_level(&self, level: Option<u8>) {
        self.lock().conversation_level = level;
    }

    pub fn heart_rate(&self) -> HeartRateStatus {
        self.lock().heart_rate
    }

    pub fn set_heart_rate(&self, status: HeartRateStatus) {
        self.lock().heart_rate = status;
    }

    pub fn heart_rate_bpm(&self) -> Option<u8> {
        self.lock().heart_rate_bpm
    }

    pub fn set_heart_rate_bpm(&self, bpm: Option<u8>) {
        self.lock().heart_rate_bpm = bpm;
    }

    pub fn set_heart_rate_confidence(&self, confidence: u8) {
        self.lock().heart_rate_confidence = confidence;
    }

    pub fn set_heart_rate_available(&self, available: bool) {
        self.lock().heart_rate_available = available;
    }

    /// Heart rate may be started: reported by the device or in its model baseline.
    pub fn heart_rate_supported(&self) -> bool {
        self.capabilities().intersects(DeviceCapabilities::HEART_RATE)
    }

    pub fn observe(&self, capabilities: DeviceCapabilities) -> DeviceChange {
        let mut s = self.lock();
        s.reported |= capabilities;
        s.update_capabilities()
    }

    pub fn finish_initial_report(&self) {
        self.lock().initial_report_done = true;
    }

    /// Automatic re-attach: the UI keeps showing `previous`'s battery and ear until this session reports its own.
    pub fn carry_over(self: &Arc<Self>, previous: &Arc<DeviceState>) {
        let sources = previous.previous.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let own_battery = previous.lock().battery_reported;
        let own_ear = previous.ear_known();
        let battery = match &sources {
            Some(s) if !own_battery => s.battery.clone(),
            _ => previous.clone(),
        };
        let ear = match sources {
            Some(s) if !own_ear => s.ear,
            _ => previous.clone(),
        };
        *self.previous.lock().unwrap_or_else(|e| e.into_inner()) = Some(Sources { battery, ear });
    }

    /// This session replaced one of the same pair in an automatic re-attach (`carry_over`) and still shows some of
    /// the replaced session's values.
    pub fn is_carry_over(&self) -> bool {
        self.carried().is_some()
    }

    // The carried-over sources, dropped once this session reports its own battery and ear status.
    fn carried(&self) -> Option<Sources> {
        let mut previous = self.previous.lock().unwrap_or_else(|e| e.into_inner());
        previous.as_ref()?;
        if self.lock().battery_reported && self.ear_known() {
            *previous = None;
        }
        previous.clone()
    }

    // Some ear status is known: a bud's, or the primary one on over-ear models (which have no left or right).
    fn ear_known(&self) -> bool {
        let s = self.lock();
        if s.primary_pod == aap::HEADPHONE_COMPONENT {
            s.primary_ear.is_some()
        } else {
            s.left_ear().is_some() || s.right_ear().is_some()
        }
    }

    /// UI display only: this state, or the replaced session's until the first battery report.
    pub fn battery_source(&self) -> Source<'_> {
        match self.carried() {
            Some(previous) if !self.lock().battery_reported => Source::Carried(previous.battery),
            _ => Source::Own(self),
        }
    }

    /// UI display only: this state, or the replaced session's until an ear status is known.
    pub fn ear_source(&self) -> Source<'_> {
        match self.carried() {
            Some(previous) if !self.ear_known() => Source::Carried(previous.ear),
            _ => Source::Own(self),
        }
    }

    /// Over-ear models (AirPods Max): one ear status, the primary one.
    pub fn is_over_ear(&self) -> bool {
        self.lock().primary_pod == aap::HEADPHONE_COMPONENT
    }

    /// Pod settings this session reported or wrote, the rest from `fallback`.
    pub fn get_pod_settings(&self, fallback: &PodSettings) -> PodSettings {
        let s = self.lock();
        let hearing_aid_enrolled = s.flag(aap::HEARING_AID_ID);
        PodSettings {
            listening_mode: match s.settings[aap::LISTENING_MODE_ID as usize] {
                v @ 1..=4 => ListeningMode::from_repr(v),
                _ => None,
            }
            .or(fallback.listening_mode),
            conversation_awareness: s.flag(aap::CONVERSATION_AWARENESS_ID).or(fallback.conversation_awareness),
            personalized_volume: s.flag(aap::PERSONALIZED_VOLUME_ID).or(fallback.personalized_volume),
            one_bud_anc: s.flag(aap::ONE_BUD_ANC_ID).or(fallback.one_bud_anc),
            press_speed: PressSpeed::from_repr(s.settings[aap::PRESS_SPEED_ID as usize]).or(fallback.press_speed),
            hold_duration: HoldDuration::from_repr(s.settings[aap::HOLD_DURATION_ID as usize])
                .or(fallback.hold_duration),
            tone_volume: s.tone_volume().or(fallback.tone_volume),
            adaptive_strength: s.adaptive_strength().or(fallback.adaptive_strength),
            hearing_aid_enrolled: hearing_aid_enrolled.or(fallback.hearing_aid_enrolled),
            // The enabled byte comes with 0x2C (enrolment).
            hearing_aid_enabled: if hearing_aid_enrolled.is_none() {
                fallback.hearing_aid_enabled
            } else {
                s.hearing_aid_enabled()
            },
            media_assist_calls: s.media_assist_on(aap::MEDIA_ASSIST_CALLS_OFFSET).or(fallback.media_assist_calls),
            media_assist_media: s.media_assist_on(aap::MEDIA_ASSIST_MEDIA_OFFSET).or(fallback.media_assist_media),
        }
    }

    pub fn set_baseline(&self, baseline: DeviceCapabilities) -> DeviceChange {
        let mut s = self.lock();
        s.baseline = baseline;
        s.update_capabilities()
    }

    pub fn set_setting(&self, id: u8, value: u8) -> bool {
        self.lock().set_setting(id, value)
    }

    pub fn set_hearing_aid_enabled(&self, value: u8) -> bool {
        let mut s = self.lock();
        if s.hearing_aid_enabled == value {
            return false;
        }
        s.hearing_aid_enabled = value;
        true
    }

    pub fn set_media_assist(&self, record: &[u8]) -> bool {
        let mut s = self.lock();
        if s.media_assist.as_deref() == Some(record) {
            return false;
        }
        s.media_assist = Some(record.to_vec());
        true
    }

    /// Sets the primary bud; once seen, the 0x08 bud role wins over the 0x04 battery order.
    pub fn set_primary_pod(&self, component: u8, from_bud_role: bool) -> DeviceChange {
        let mut s = self.lock();
        if !from_bud_role && s.bud_role_seen {
            if component != s.primary_pod {
                log::warn(
                    "aap",
                    format!(
                        "0x04 battery order says primary={}, bud role 0x08 says {}; keeping the bud role",
                        pod_name(component),
                        pod_name(s.primary_pod)
                    ),
                );
            }
            return DeviceChange::NONE;
        }
        s.bud_role_seen |= from_bud_role;
        if component == s.primary_pod {
            return DeviceChange::NONE;
        }
        let left = s.left_ear();
        let right = s.right_ear();
        log::info(
            "aap",
            format!(
                "primary bud {} -> {} (source: {})",
                pod_name(s.primary_pod),
                pod_name(component),
                if from_bud_role { "0x08 bud role" } else { "first pod in 0x04 battery packet" }
            ),
        );
        s.primary_pod = component;
        if left == s.left_ear() && right == s.right_ear() { DeviceChange::NONE } else { DeviceChange::EAR }
    }

    /// Records a listening mode being sent; returns its id.
    pub fn push_listening_mode(&self, mode: u8) -> i32 {
        let mut s = self.lock();
        s.sent_mode_id += 1;
        let id = s.sent_mode_id;
        s.sent_modes.push((id, mode));
        s.sent_modes_until = Instant::now() + Duration::from_millis(LISTENING_MODE_QUIET_MS);
        id
    }

    pub fn is_newest_listening_mode(&self, id: i32) -> bool {
        self.lock().sent_modes.last().is_some_and(|e| e.0 == id)
    }

    /// Removes a sent mode that was not written; shows the newest one left or the device's latest report.
    pub fn drop_listening_mode(&self, id: i32) -> bool {
        let mut s = self.lock();
        let Some(index) = s.sent_modes.iter().position(|e| e.0 == id) else {
            return false;
        };
        s.sent_modes.remove(index);
        let shown = s.sent_modes.last().map_or(s.device_mode, |e| e.1);
        shown != 0 && s.set_setting(aap::LISTENING_MODE_ID, shown)
    }

    /// Clears the matching sent mode and all older ones. The report is shown only once no sent mode is left,
    /// otherwise it is remembered until the list times out.
    pub fn report_listening_mode(&self, value: u8) -> bool {
        let mut s = self.lock();
        s.device_mode = value;
        if !s.sent_modes.is_empty() {
            let index = s.sent_modes.iter().position(|e| e.1 == value);
            if let Some(index) = index {
                s.sent_modes.drain(..=index);
            }
            if !s.sent_modes.is_empty() {
                s.sent_modes_until = Instant::now() + Duration::from_millis(LISTENING_MODE_QUIET_MS);
                log::info(
                    "aap",
                    format!(
                        "listening mode report {value} {}, {} sent modes still waiting",
                        if index.is_some() { "matched" } else { "not requested" },
                        s.sent_modes.len()
                    ),
                );
                return false;
            }
            log::info("aap", format!("listening mode {value} reported, all sent modes confirmed"));
        }
        s.set_setting(aap::LISTENING_MODE_ID, value)
    }

    /// Drops timed-out sent modes for the device's latest report; the duration is the time to the next check, zero
    /// if none.
    pub fn expire_listening_modes(&self) -> (bool, Duration) {
        let mut s = self.lock();
        if s.sent_modes.is_empty() {
            return (false, Duration::ZERO);
        }
        let left = s.sent_modes_until.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            return (false, left);
        }
        log::info(
            "aap",
            format!(
                "{} sent listening modes not reported back, showing the device's {}",
                s.sent_modes.len(),
                if s.device_mode == 0 { "nothing".to_string() } else { s.device_mode.to_string() }
            ),
        );
        s.sent_modes.clear();
        let mode = s.device_mode;
        (mode != 0 && s.set_setting(aap::LISTENING_MODE_ID, mode), Duration::ZERO)
    }

    /// The session's first battery entry always counts as a change: it ends the `battery_source` carry-over.
    pub fn set_battery(&self, component: u8, battery: Battery) -> bool {
        let slot = match component {
            0x01 => HEADPHONE,
            0x02 => RIGHT,
            0x04 => LEFT,
            0x08 => CASE,
            _ => return false,
        };
        let mut s = self.lock();
        let first = !s.battery_reported;
        s.battery_reported = true;
        if s.batteries[slot] == battery && !first {
            return false;
        }
        s.batteries[slot] = battery;
        true
    }
}

impl Inner {
    fn left_ear(&self) -> Option<EarStatus> {
        match self.primary_pod {
            aap::LEFT_COMPONENT => self.primary_ear,
            aap::RIGHT_COMPONENT => self.secondary_ear,
            _ => None,
        }
    }

    fn right_ear(&self) -> Option<EarStatus> {
        match self.primary_pod {
            aap::LEFT_COMPONENT => self.secondary_ear,
            aap::RIGHT_COMPONENT => self.primary_ear,
            _ => None,
        }
    }

    fn tone_volume(&self) -> Option<u8> {
        match self.settings[aap::TONE_VOLUME_ID as usize] {
            NOT_REPORTED => None,
            v => Some(v.min(100)),
        }
    }

    fn adaptive_strength(&self) -> Option<u8> {
        match self.settings[aap::ADAPTIVE_STRENGTH_ID as usize] {
            NOT_REPORTED => None,
            v => Some(v.min(100)),
        }
    }

    fn hearing_aid_enabled(&self) -> bool {
        self.hearing_aid_enabled == 1 && self.settings[aap::HEARING_ASSIST_ID as usize] == 1
    }

    fn set_setting(&mut self, id: u8, value: u8) -> bool {
        if self.settings[id as usize] == value {
            return false;
        }
        self.settings[id as usize] = value;
        true
    }

    fn update_capabilities(&mut self) -> DeviceChange {
        let capabilities = self.reported | self.baseline;
        if self.capabilities == capabilities {
            return DeviceChange::NONE;
        }
        self.capabilities = capabilities;
        DeviceChange::CAPABILITIES
    }

    fn media_assist_on(&self, offset: usize) -> Option<bool> {
        self.media_assist
            .as_ref()
            .map(|record| record[offset] == 1 && self.settings[aap::HEARING_ASSIST_ID as usize] == 1)
    }

    fn flag(&self, id: u8) -> Option<bool> {
        match self.settings[id as usize] {
            NOT_REPORTED => None,
            1 => Some(true),
            _ => Some(false),
        }
    }
}

fn pod_name(component: u8) -> &'static str {
    match component {
        aap::LEFT_COMPONENT => "left",
        aap::RIGHT_COMPONENT => "right",
        aap::HEADPHONE_COMPONENT => "headphone",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Arc<DeviceState> {
        DeviceState::new(DeviceCapabilities::NONE, DeviceCapabilities::NONE, PodSettings::default())
    }

    fn report(state: &DeviceState, ear: EarStatus) {
        state.set_battery(aap::HEADPHONE_COMPONENT, Battery { percent: Some(50), ..Battery::default() });
        state.set_primary_pod(aap::HEADPHONE_COMPONENT, false);
        state.set_primary_ear(Some(ear));
    }

    #[test]
    fn carry_over_holds_only_the_sources_and_ends_on_this_sessions_report() {
        let first = state();
        report(&first, EarStatus::InEar);
        assert!(first.is_over_ear());
        let second = state();
        second.carry_over(&first);
        let third = state();
        third.carry_over(&second);
        // The third session reads the first one's values directly, not through the second.
        assert!(std::ptr::eq(&*third.battery_source(), &*first));
        assert!(std::ptr::eq(&*third.ear_source(), &*first));
        drop(second);
        // `first` plus the third session's battery and ear sources.
        assert_eq!(Arc::strong_count(&first), 3);
        report(&third, EarStatus::OutOfEar);
        assert!(!third.is_carry_over());
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(third.ear_source().primary_ear(), Some(EarStatus::OutOfEar));
    }
}
