//! AAP packet bytes and the inbound parser.
use crate::app_core::{
    device_state::{
        Battery, BatteryStatus, DeviceCapabilities, DeviceChange, DeviceState, EarStatus, HeartRateStatus,
        ListeningMode, StemModes,
    },
    models,
};

/// Learned per device over AAP opcode 0x31; used to resolve and decrypt proximity adverts.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProximityKeys {
    pub irk: Vec<u8>,
    pub enc_key: Vec<u8>,
}

// Control-setting ids (opcode 0x09).
pub const MIC_SIDE_ID: u8 = 0x01;
pub const EAR_DETECTION_ID: u8 = 0x0A;
pub const LISTENING_MODE_ID: u8 = 0x0D;
pub const PRESS_SPEED_ID: u8 = 0x17;
pub const HOLD_DURATION_ID: u8 = 0x18;
/// Stem press-and-hold cycle bitmask (`StemModes`).
pub const STEM_MODES_ID: u8 = 0x1A;
pub const ONE_BUD_ANC_ID: u8 = 0x1B;
pub const TONE_VOLUME_ID: u8 = 0x1F;
pub const PERSONALIZED_VOLUME_ID: u8 = 0x26;
pub const CONVERSATION_AWARENESS_ID: u8 = 0x28;
pub const HEARING_AID_ID: u8 = 0x2C;
pub const ADAPTIVE_STRENGTH_ID: u8 = 0x2E;
pub const HEART_RATE_STATE_ID: u8 = 0x30;
pub const HEARING_ASSIST_ID: u8 = 0x33;
pub const ALLOW_OFF_ID: u8 = 0x34;

// Battery components (0x04 packet); 0x08 = case.
pub const HEADPHONE_COMPONENT: u8 = 0x01;
pub const RIGHT_COMPONENT: u8 = 0x02;
pub const LEFT_COMPONENT: u8 = 0x04;

// Media Assist record (opcode 0x53, "PME record"):
// 04 00 04 00 53 00, length 84 00, version 02, voice enrolled, calls flag, media flag (01 on, 02 off), then four
// eight-float32 curves. Writes send the reported record back with only the two flags changed, as Apple hosts do.
pub const MEDIA_ASSIST_LENGTH: usize = 140;
pub const MEDIA_ASSIST_CALLS_OFFSET: usize = 10;
pub const MEDIA_ASSIST_MEDIA_OFFSET: usize = 11;

pub const HEART_RATE_SERVICE: u8 = 0x54;
pub const HEART_RATE_LEGACY_SERVICE: u8 = 0x13;

const HEADER: [u8; 4] = [0x04, 0x00, 0x04, 0x00];
const KEYS_OPCODE: u16 = 0x31;

pub const HANDSHAKE: &[u8] =
    &[0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
pub const FEATURE_FLAGS: &[u8] = &[0x04, 0x00, 0x04, 0x00, 0x4D, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

/// 0x0F notification filter. Byte 3 (packet byte 8) tells the buds the host's Ear detection setting like Apple hosts
/// do: FF = on, FD = off.
pub fn request_notifications(ear_detection: bool) -> Vec<u8> {
    vec![0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, if ear_detection { 0xFF } else { 0xFD }, 0xFF]
}

/// Key mask 0x0005 = IRK | ENC_KEY; reply opcode 0x31.
pub const REQUEST_KEYS: &[u8] = &[0x04, 0x00, 0x04, 0x00, 0x30, 0x00, 0x05, 0x00];

pub const HEART_RATE_CONNECT_SERVICE0: &[u8] =
    &[0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
pub const HEART_RATE_CAPABILITIES_SERVICE0: &[u8] = &[0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
pub const HEART_RATE_CONNECT_SERVICE4: &[u8] =
    &[0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
pub const HEART_RATE_CAPABILITIES_SERVICE4: &[u8] = &[0x04, 0x00, 0x04, 0x00, 0x01, 0x00, 0x00];
pub const HEART_RATE_POWER_ON: &[u8] = &[0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x30, 0x01, 0x00, 0x00, 0x00];

pub fn bool(on: bool) -> u8 {
    if on { 0x01 } else { 0x02 }
}

/// Only Off / NC / Transparency / Adaptive bits, at least two of them.
pub fn is_valid_stem_modes(modes: StemModes) -> bool {
    let known = StemModes::OFF | StemModes::NOISE_CANCELLATION | StemModes::TRANSPARENCY | StemModes::ADAPTIVE;
    (modes & !known).is_empty() && modes.0.count_ones() >= 2
}

pub fn setting(id: u8, value: u8) -> Vec<u8> {
    setting_extra(id, value, 0x00)
}

fn setting_extra(id: u8, value: u8, extra: u8) -> Vec<u8> {
    vec![0x04, 0x00, 0x04, 0x00, 0x09, 0x00, id, value, extra, 0x00, 0x00]
}

/// 0x1F: byte 8 = 0x50 (live: 09 00 1F 50 50 00 00).
pub fn tone_volume(volume: u8) -> Vec<u8> {
    setting_extra(TONE_VOLUME_ID, volume, 0x50)
}

/// 0x2E: byte 7 = Adaptive Audio strength 0..100 (more noise let through as it rises). Unconfirmed on a device: the
/// echo decides whether the write took.
pub fn adaptive_strength(strength: u8) -> Vec<u8> {
    setting(ADAPTIVE_STRENGTH_ID, strength)
}

/// 0x2C: byte 7 = enrolled (always 01 when sent), byte 8 = enabled.
pub fn hearing_aid(on: bool) -> Vec<u8> {
    setting_extra(HEARING_AID_ID, 0x01, bool(on))
}

/// A reported 0x53 record with the calls and media flags set; every other byte unchanged.
pub fn media_assist(record: &[u8], calls: bool, media: bool) -> Vec<u8> {
    let mut packet = record.to_vec();
    packet[MEDIA_ASSIST_CALLS_OFFSET] = bool(calls);
    packet[MEDIA_ASSIST_MEDIA_OFFSET] = bool(media);
    packet
}

pub fn heart_rate_stream(sequence: u8, service: u8, period_us: u32) -> Vec<u8> {
    let p = period_us.to_le_bytes();
    vec![
        0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, 0x11, 0x00, //
        0x08, sequence & 0x7F, 0x10, 0x02, 0x42, 0x0B, 0x08, service, 0x10, 0x02, 0x1A, 0x05, 0x01, //
        p[0], p[1], p[2], p[3],
    ]
}

/// True for a 0x09 control-setting packet.
pub fn is_setting(p: &[u8]) -> bool {
    p.len() >= 8 && p[..4] == HEADER && p[4] == 0x09 && p[5] == 0x00
}

/// Applies one inbound packet to `state`; returns what changed.
pub fn apply(p: &[u8], state: &DeviceState) -> DeviceChange {
    if p.len() < 6 || p[..4] != HEADER {
        return DeviceChange::NONE;
    }
    match u16::from_le_bytes([p[4], p[5]]) {
        0x04 => {
            if p.len() >= 7 {
                apply_battery(p, state)
            } else {
                DeviceChange::NONE
            }
        }
        0x06 => {
            if p.len() >= 8 {
                apply_ear(p, state)
            } else {
                DeviceChange::NONE
            }
        }
        // Bud role (apple-wireshark AACP dissector): 01 = left is primary, 02 = right is primary.
        0x08 => {
            if p.len() >= 7 && matches!(p[6], 0x01 | 0x02) {
                state.set_primary_pod(if p[6] == 0x01 { LEFT_COMPONENT } else { RIGHT_COMPONENT }, true)
            } else {
                DeviceChange::NONE
            }
        }
        0x09 => {
            if p.len() < 8 {
                return DeviceChange::NONE;
            }
            let setting = if p[6] == LISTENING_MODE_ID {
                if state.report_listening_mode(p[7]) { DeviceChange::LISTENING_MODE } else { DeviceChange::NONE }
            } else {
                apply_setting(p, state)
            };
            setting | state.observe(capability_of(p[6], p[7]))
        }
        0x17 => apply_heart_rate(p, state),
        0x1D => {
            if p.len() >= 12 {
                apply_device_info(p, state)
            } else {
                DeviceChange::NONE
            }
        }
        0x4B => {
            if p.len() < 10 || state.conversation_level() == Some(p[9]) {
                return DeviceChange::NONE;
            }
            state.set_conversation_level(Some(p[9]));
            DeviceChange::CONVERSATION_LEVEL
        }
        0x53 => {
            if !is_media_assist_record(p) {
                return DeviceChange::NONE;
            }
            (if state.set_media_assist(p) { DeviceChange::SETTINGS } else { DeviceChange::NONE })
                | state.observe(DeviceCapabilities::MEDIA_ASSIST)
        }
        _ => DeviceChange::NONE,
    }
}

/// Parses the 0x31 reply: count, then {type u16, length u16, key} entries. Returns (is a keys reply, keys): keys is
/// None when the reply lacks a 16-byte IRK or ENC_KEY.
pub fn try_parse_keys(p: &[u8]) -> (bool, Option<ProximityKeys>) {
    if p.len() < 7 || p[..4] != HEADER || u16::from_le_bytes([p[4], p[5]]) != KEYS_OPCODE {
        return (false, None);
    }
    let mut irk: &[u8] = &[];
    let mut enc_key: &[u8] = &[];
    let mut offset = 7;
    let mut i = 0;
    while i < p[6] && offset + 4 <= p.len() {
        i += 1;
        let kind = u16::from_le_bytes([p[offset], p[offset + 1]]);
        let length = u16::from_le_bytes([p[offset + 2], p[offset + 3]]) as usize;
        offset += 4;
        if length > p.len() - offset {
            break;
        }
        let key = &p[offset..offset + length];
        offset += length;
        if length != 16 {
            continue;
        }
        if kind == 0x0001 {
            irk = key;
        } else if kind == 0x0004 {
            enc_key = key;
        }
    }
    let keys = (!irk.is_empty() && !enc_key.is_empty())
        .then(|| ProximityKeys { irk: irk.to_vec(), enc_key: enc_key.to_vec() });
    (true, keys)
}

fn apply_battery(p: &[u8], state: &DeviceState) -> DeviceChange {
    let mut changed = false;
    // The first pod component in the packet is the primary bud.
    let mut first_pod = 0;
    let count = p[6] as usize;
    for i in 0..count {
        let offset = 7 + i * 5;
        if offset + 4 >= p.len() {
            break;
        }
        let level = p[offset + 2];
        // Level FF = component absent; status 04 = disconnected (level meaningless); 01/05 = charging.
        let battery = if level == 0xFF {
            Battery::default()
        } else {
            match p[offset + 3] {
                0x04 => Battery { percent: None, status: BatteryStatus::Disconnected },
                0x01 | 0x05 => Battery { percent: Some(level.min(100)), status: BatteryStatus::Charging },
                0x02 => Battery { percent: Some(level.min(100)), status: BatteryStatus::Discharging },
                _ => Battery { percent: Some(level.min(100)), status: BatteryStatus::Unknown },
            }
        };
        changed |= state.set_battery(p[offset], battery);
        if first_pod == 0 && matches!(p[offset], LEFT_COMPONENT | RIGHT_COMPONENT | HEADPHONE_COMPONENT) {
            first_pod = p[offset];
        }
    }
    let change = if changed { DeviceChange::BATTERY } else { DeviceChange::NONE };
    if first_pod == 0 { change } else { change | state.set_primary_pod(first_pod, false) }
}

// Length 0x84, version 02 and enrolled/calls/media bytes 00..02; other 0x53 messages are ignored.
fn is_media_assist_record(p: &[u8]) -> bool {
    p.len() == MEDIA_ASSIST_LENGTH
        && p[6] == 0x84
        && p[7] == 0x00
        && p[8] == 0x02
        && p[9] <= 2
        && p[MEDIA_ASSIST_CALLS_OFFSET] <= 2
        && p[MEDIA_ASSIST_MEDIA_OFFSET] <= 2
}

fn apply_ear(p: &[u8], state: &DeviceState) -> DeviceChange {
    let primary = ear(p[6], state.primary_ear());
    let secondary = ear(p[7], state.secondary_ear());
    if primary == state.primary_ear() && secondary == state.secondary_ear() {
        return DeviceChange::NONE;
    }
    state.set_primary_ear(primary);
    state.set_secondary_ear(secondary);
    DeviceChange::EAR
}

// 04 = bud in motion (transitional): keep the previous state.
fn ear(value: u8, previous: Option<EarStatus>) -> Option<EarStatus> {
    match value {
        0x00 => Some(EarStatus::InEar),
        0x01 => Some(EarStatus::OutOfEar),
        0x02 => Some(EarStatus::InCase),
        0x03 => Some(EarStatus::Disconnected),
        0x04 => previous,
        _ => Some(EarStatus::Unknown),
    }
}

/// Applies a 0x09 setting packet (inbound, or one Near wrote) without recording capabilities.
pub fn apply_setting(p: &[u8], state: &DeviceState) -> DeviceChange {
    let id = p[6];
    let value = p[7];
    match id {
        LISTENING_MODE_ID => {
            if state.set_setting(id, value) { DeviceChange::LISTENING_MODE } else { DeviceChange::NONE }
        }
        HEARING_AID_ID => {
            if p.len() < 9 {
                return DeviceChange::NONE;
            }
            // Both always run (non-short-circuit `|`).
            if state.set_setting(id, value) | state.set_hearing_aid_enabled(p[8]) {
                DeviceChange::SETTINGS
            } else {
                DeviceChange::NONE
            }
        }
        MIC_SIDE_ID | EAR_DETECTION_ID | PRESS_SPEED_ID | HOLD_DURATION_ID | ONE_BUD_ANC_ID | TONE_VOLUME_ID
        | PERSONALIZED_VOLUME_ID | CONVERSATION_AWARENESS_ID | HEARING_ASSIST_ID | ALLOW_OFF_ID | STEM_MODES_ID
        | ADAPTIVE_STRENGTH_ID => {
            if state.set_setting(id, value) { DeviceChange::SETTINGS } else { DeviceChange::NONE }
        }
        _ => DeviceChange::NONE,
    }
}

// Setting ids: 0x2E AUTO_ANC_STRENGTH, 0x30 HRM_STATE.
fn capability_of(id: u8, value: u8) -> DeviceCapabilities {
    match id {
        LISTENING_MODE_ID if value == ListeningMode::Adaptive as u8 => {
            DeviceCapabilities::LISTENING_MODE | DeviceCapabilities::ADAPTIVE
        }
        LISTENING_MODE_ID => DeviceCapabilities::LISTENING_MODE,
        ADAPTIVE_STRENGTH_ID => DeviceCapabilities::ADAPTIVE,
        EAR_DETECTION_ID => DeviceCapabilities::EAR_DETECTION,
        CONVERSATION_AWARENESS_ID => DeviceCapabilities::CONVERSATION_AWARENESS,
        ONE_BUD_ANC_ID => DeviceCapabilities::ONE_BUD_ANC,
        PERSONALIZED_VOLUME_ID => DeviceCapabilities::PERSONALIZED_VOLUME,
        ALLOW_OFF_ID => DeviceCapabilities::ALLOW_OFF,
        MIC_SIDE_ID => DeviceCapabilities::MIC_SIDE,
        PRESS_SPEED_ID => DeviceCapabilities::PRESS_SPEED,
        HOLD_DURATION_ID => DeviceCapabilities::HOLD_DURATION,
        TONE_VOLUME_ID => DeviceCapabilities::TONE_VOLUME,
        HEARING_AID_ID => DeviceCapabilities::HEARING_AID,
        HEART_RATE_STATE_ID => DeviceCapabilities::HEART_RATE,
        _ => DeviceCapabilities::NONE,
    }
}

fn apply_device_info(p: &[u8], state: &DeviceState) -> DeviceChange {
    // Strings start at offset 11 (bytes 6..10 undecoded): name, model number, manufacturer, serial, ...
    let mut rest = &p[11..];
    let name = next_string(&mut rest);
    let model_number = next_string(&mut rest);
    if state.name().as_deref() == Some(name.as_str()) && state.model_number().as_deref() == Some(model_number.as_str())
    {
        return DeviceChange::NONE;
    }
    let model = models::from_model_number(Some(&model_number)).unwrap_or(&models::UNKNOWN);
    state.set_name(Some(name));
    state.set_model_number(Some(model_number));
    state.set_model_name(Some(model.name.to_string()));
    DeviceChange::IDENTITY | state.set_baseline(model.capabilities)
}

fn next_string(rest: &mut &[u8]) -> String {
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let value = String::from_utf8_lossy(&rest[..end]).trim().to_string();
    *rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
    value
}

// ---- Heart rate (0x17 RTBuddy frame with a protobuf payload) ----

const MAX_PROTO_LENGTH: usize = 16 * 1024;
const MAX_PROTO_FIELDS: usize = 96;
const MAX_PROTO_FIELD_NUMBER: u64 = 4096;
const MAX_DEPTH: usize = 3;

fn apply_heart_rate(p: &[u8], state: &DeviceState) -> DeviceChange {
    let Some((bpm, confidence)) = try_parse_heart_rate(p) else {
        return DeviceChange::NONE;
    };
    state.set_heart_rate_bpm(Some(bpm));
    state.set_heart_rate_confidence(confidence);
    state.set_heart_rate_available(true);
    if state.heart_rate() != HeartRateStatus::Off {
        state.set_heart_rate(HeartRateStatus::Streaming);
    }
    DeviceChange::HEART_RATE | state.observe(DeviceCapabilities::HEART_RATE)
}

/// (bpm, confidence).
fn try_parse_heart_rate(p: &[u8]) -> Option<(u8, u8)> {
    if p.len() < 12 || p[8] != 0x10 || p[9] != 0x00 {
        return None;
    }
    let length = u16::from_le_bytes([p[10], p[11]]) as usize;
    if length > p.len() - 12 {
        return None;
    }
    let message = &p[12..12 + length];
    if !is_message(message) {
        return None;
    }
    let mut log_type = 0;
    let mut pos = 0;
    while let Some(field) = read_field(message, &mut pos) {
        if field.number == 2 && field.wire == 0 {
            log_type = field.scalar;
            break;
        }
    }
    if !matches!(log_type, 1 | 3) {
        return None;
    }
    pos = 0;
    while let Some(field) = read_field(message, &mut pos) {
        if field.wire == 2
            && let Some(reading) = find_command(field.bytes, 0)
        {
            return Some(reading);
        }
    }
    None
}

// A message whose field 1 is a heart-rate service (19, 20, 84) carrying the reading in field 3.
fn find_command(data: &[u8], depth: usize) -> Option<(u8, u8)> {
    if depth > MAX_DEPTH || !is_message(data) {
        return None;
    }
    let mut pos = 0;
    while let Some(field) = read_field(data, &mut pos) {
        if field.number == 1 && field.wire == 0 {
            if matches!(field.scalar, 19 | 20 | 84) {
                let mut inner = 0;
                while let Some(payload) = read_field(data, &mut inner) {
                    if payload.number == 3
                        && payload.wire == 2
                        && let Some(reading) = find_payload(payload.bytes, 0)
                    {
                        return Some(reading);
                    }
                }
            }
            break;
        }
    }
    pos = 0;
    while let Some(field) = read_field(data, &mut pos) {
        if field.wire == 2
            && let Some(reading) = find_command(field.bytes, depth + 1)
        {
            return Some(reading);
        }
    }
    None
}

fn find_payload(data: &[u8], depth: usize) -> Option<(u8, u8)> {
    if data.len() == 18
        && let Some(reading) = is_reading(data)
    {
        return Some(reading);
    }
    if depth >= MAX_DEPTH || !is_message(data) {
        return None;
    }
    let mut pos = 0;
    while let Some(field) = read_field(data, &mut pos) {
        if field.wire == 2
            && let Some(reading) = find_payload(field.bytes, depth + 1)
        {
            return Some(reading);
        }
    }
    None
}

fn is_reading(data: &[u8]) -> Option<(u8, u8)> {
    let bpm = data[1];
    let confidence = data[2];
    if !(30..=220).contains(&bpm) || confidence < 0x80 {
        return None;
    }
    let (a, b, c) = (data[15], data[16], data[17]);
    let valid = (a == 0x10 && b == 0x00 && matches!(c, 0x00 | 0x80))
        || (a == 0x20 && b == 0x00 && c == 0x00)
        || (a == 0x20 && b == 0x80 && c == 0x00)
        || (a == 0x20 && b == 0x02 && c == 0x80)
        || (a == 0x20 && b == 0x82 && c == 0x80);
    valid.then_some((bpm, confidence))
}

fn is_message(data: &[u8]) -> bool {
    if data.len() > MAX_PROTO_LENGTH {
        return false;
    }
    let mut pos = 0;
    let mut fields = 0;
    while pos < data.len() {
        if fields >= MAX_PROTO_FIELDS || read_field(data, &mut pos).is_none() {
            return false;
        }
        fields += 1;
    }
    true
}

struct Field<'a> {
    number: u64,
    wire: u64,
    scalar: u64,
    bytes: &'a [u8],
}

/// Reads one protobuf field at `pos`; None at the end or on malformed data.
fn read_field<'a>(data: &'a [u8], pos: &mut usize) -> Option<Field<'a>> {
    if *pos >= data.len() {
        return None;
    }
    let key = read_varint(data, pos)?;
    let number = key >> 3;
    let wire = key & 7;
    if number == 0 || number > MAX_PROTO_FIELD_NUMBER {
        return None;
    }
    let mut field = Field { number, wire, scalar: 0, bytes: &[] };
    match wire {
        0 => field.scalar = read_varint(data, pos)?,
        2 => {
            let length = read_varint(data, pos)?;
            if length > (data.len() - *pos) as u64 {
                return None;
            }
            field.bytes = &data[*pos..*pos + length as usize];
            *pos += length as usize;
        }
        1 | 5 => {
            let size = if wire == 1 { 8 } else { 4 };
            if data.len() - *pos < size {
                return None;
            }
            field.bytes = &data[*pos..*pos + size];
            *pos += size;
        }
        _ => return None,
    }
    Some(field)
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    while *pos < data.len() && shift < 64 {
        let current = data[*pos];
        *pos += 1;
        if shift == 63 && current > 1 {
            return None;
        }
        value |= ((current & 0x7F) as u64) << shift;
        if current & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_core::device_state::PodSettings;

    fn state() -> std::sync::Arc<DeviceState> {
        DeviceState::new(DeviceCapabilities::NONE, DeviceCapabilities::NONE, PodSettings::NONE)
    }

    // AirPods 4 (ANC), live: Transparency reported.
    #[test]
    fn listening_mode_report() {
        let s = state();
        let change = apply(&[0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x03, 0x00, 0x00, 0x00], &s);
        assert_eq!(change, DeviceChange::LISTENING_MODE | DeviceChange::CAPABILITIES);
        assert_eq!(s.listening_mode(), Some(ListeningMode::Transparency));
        assert!(s.capabilities().contains(DeviceCapabilities::LISTENING_MODE));
    }

    // The written strength is also how a reported one is read: the setting and the Adaptive capability.
    #[test]
    fn adaptive_strength_round_trip() {
        let packet = adaptive_strength(40);
        assert_eq!(packet, [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 40, 0x00, 0x00, 0x00]);
        let s = state();
        assert!(apply(&packet, &s).contains(DeviceChange::SETTINGS));
        assert!(s.capabilities().contains(DeviceCapabilities::ADAPTIVE));
        assert_eq!(s.get_pod_settings(&PodSettings::NONE).adaptive_strength, Some(40));
    }

    // AirPods 4 (ANC), live: right 100 %, left 91 %, both discharging; case disconnected; right listed first.
    #[test]
    fn battery_report() {
        let s = state();
        let packet = [
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x02, 0x01, 0x64, 0x02, 0x01, 0x04, 0x01, 0x5B, 0x02, 0x01, 0x08,
            0x01, 0x00, 0x04, 0x01,
        ];
        assert_eq!(apply(&packet, &s), DeviceChange::BATTERY);
        assert_eq!(s.right_battery(), Battery { percent: Some(100), status: BatteryStatus::Discharging });
        assert_eq!(s.left_battery(), Battery { percent: Some(91), status: BatteryStatus::Discharging });
        assert_eq!(s.case_battery(), Battery { percent: None, status: BatteryStatus::Disconnected });
        // Same packet again: nothing changed.
        assert_eq!(apply(&packet, &s), DeviceChange::NONE);
    }

    // 0x17 frame: log type 1, then a service-84 command whose field 3 is an 18-byte reading (72 BPM, confidence 0x90).
    fn heart_rate_packet(confidence: u8) -> Vec<u8> {
        let mut reading = [0u8; 18];
        (reading[1], reading[2], reading[15]) = (72, confidence, 0x10);
        let mut command = vec![0x08, 84, 0x1A, 18];
        command.extend_from_slice(&reading);
        let mut message = vec![0x10, 0x01, 0x22, command.len() as u8];
        message.extend_from_slice(&command);
        let mut packet = vec![0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, message.len() as u8, 0x00];
        packet.extend_from_slice(&message);
        packet
    }

    #[test]
    fn heart_rate_reading() {
        let s = state();
        s.set_heart_rate(HeartRateStatus::Starting);
        assert_eq!(apply(&heart_rate_packet(0x90), &s), DeviceChange::HEART_RATE | DeviceChange::CAPABILITIES);
        assert_eq!(s.heart_rate_bpm(), Some(72));
        assert_eq!(s.heart_rate(), HeartRateStatus::Streaming);
        assert!(s.heart_rate_supported());
        // Low confidence: not a reading.
        let s = state();
        assert_eq!(apply(&heart_rate_packet(0x40), &s), DeviceChange::NONE);
        assert_eq!(s.heart_rate_bpm(), None);
    }
}
