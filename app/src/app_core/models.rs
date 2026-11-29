//! AirPods model table: model numbers, names and capabilities.
use crate::app_core::device_state::DeviceCapabilities;

/// Art is the illustration key; single_battery means one battery (AirPods Max) instead of left, right and case.
/// stereo_mic: the AAP 0x58 mic stream (Apple's studio-quality recording, H2 chip), which keeps audio in stereo.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AirPodsModel {
    pub name: &'static str,
    pub art: &'static str,
    pub capabilities: DeviceCapabilities,
    pub single_battery: bool,
    pub stereo_mic: bool,
}

/// Model not in the table: plain AirPods illustration, no baseline features; the stereo mic is tried.
pub static UNKNOWN: AirPodsModel = model("AirPods", "airpods", DeviceCapabilities::NONE, false, true);

// Baselines per Apple's AirPods User Guide and Apple support 104979; EarDetection covers Max head detection.
const AIR_PODS_12: DeviceCapabilities = DeviceCapabilities::EAR_DETECTION.union(DeviceCapabilities::MIC_SIDE);
const CONTROLS: DeviceCapabilities =
    DeviceCapabilities::PRESS_SPEED.union(DeviceCapabilities::HOLD_DURATION).union(DeviceCapabilities::TONE_VOLUME);
const AIR_PODS_3: DeviceCapabilities = AIR_PODS_12.union(CONTROLS);
const AIR_PODS_4: DeviceCapabilities = AIR_PODS_3.union(DeviceCapabilities::PERSONALIZED_VOLUME);
const AIR_PODS_4_ANC: DeviceCapabilities = AIR_PODS_4
    .union(DeviceCapabilities::LISTENING_MODE)
    .union(DeviceCapabilities::ADAPTIVE)
    .union(DeviceCapabilities::CONVERSATION_AWARENESS)
    .union(DeviceCapabilities::ONE_BUD_ANC);
const PRO_1: DeviceCapabilities =
    AIR_PODS_3.union(DeviceCapabilities::LISTENING_MODE).union(DeviceCapabilities::ONE_BUD_ANC);
const PRO_2: DeviceCapabilities = AIR_PODS_4_ANC
    .union(DeviceCapabilities::ALLOW_OFF)
    .union(DeviceCapabilities::HEARING_AID)
    .union(DeviceCapabilities::MEDIA_ASSIST);
const MAX_1: DeviceCapabilities =
    DeviceCapabilities::EAR_DETECTION.union(CONTROLS).union(DeviceCapabilities::LISTENING_MODE);
const MAX_2: DeviceCapabilities = MAX_1
    .union(DeviceCapabilities::ADAPTIVE)
    .union(DeviceCapabilities::CONVERSATION_AWARENESS)
    .union(DeviceCapabilities::PERSONALIZED_VOLUME);

const fn model(
    name: &'static str,
    art: &'static str,
    capabilities: DeviceCapabilities,
    single_battery: bool,
    stereo_mic: bool,
) -> AirPodsModel {
    AirPodsModel { name, art, capabilities, single_battery, stereo_mic }
}

/// Model table keyed by AAP 0x1D model number (per Apple support 109525) and by Bluetooth product ID (proximity
/// advert bytes 3-4, little-endian). Capabilities here are baselines merged into `DeviceState::capabilities`.
static TABLE: [(AirPodsModel, &[u16], &[&str]); 11] = [
    // stereo_mic: H2 models only (Apple's studio-quality recording); W1/H1 models never answer the stream's START.
    (model("AirPods 1", "airpods", AIR_PODS_12, false, false), &[0x2002], &["A1523", "A1722"]),
    (model("AirPods 2", "airpods", AIR_PODS_12, false, false), &[0x200F], &["A2032", "A2031"]),
    (model("AirPods 3", "airpods", AIR_PODS_3, false, false), &[0x2013], &["A2565", "A2564"]),
    (model("AirPods 4", "airpods4", AIR_PODS_4, false, true), &[0x2019], &["A3053", "A3050", "A3054"]),
    (model("AirPods 4 (ANC)", "airpods4", AIR_PODS_4_ANC, false, true), &[0x201B], &["A3056", "A3055", "A3057"]),
    (
        model("AirPods 5", "airpods4", AIR_PODS_4_ANC, false, true),
        &[0x2030, 0x2036],
        &["A3531", "A3532", "A3533", "A3439", "A3440", "A3441"],
    ),
    (model("AirPods Pro 1", "pro", PRO_1, false, false), &[0x200E], &["A2084", "A2083"]),
    (
        model("AirPods Pro 2", "pro", PRO_2, false, true),
        &[0x2014, 0x2024],
        &["A2931", "A2699", "A2698", "A3047", "A3048", "A3049"],
    ),
    (
        model("AirPods Pro 3", "pro", PRO_2.union(DeviceCapabilities::HEART_RATE), false, true),
        &[0x2027],
        &["A3063", "A3064", "A3065"],
    ),
    (model("AirPods Max 1", "max", MAX_1, true, false), &[0x200A, 0x201F], &["A2096", "A3184"]),
    (model("AirPods Max 2", "max", MAX_2, true, true), &[], &["A3454"]),
];

pub fn from_proximity_id(id: u16) -> Option<&'static AirPodsModel> {
    TABLE.iter().find(|(_, ids, _)| ids.contains(&id)).map(|(model, _, _)| model)
}

/// A model number for this product ID, standing in for 0x1D until the AirPods send it.
pub fn model_number_of(product_id: u16) -> Option<&'static str> {
    TABLE.iter().find(|(_, ids, _)| ids.contains(&product_id)).map(|(_, _, numbers)| numbers[0])
}

/// Case-insensitive lookup.
pub fn from_model_number(number: Option<&str>) -> Option<&'static AirPodsModel> {
    let number = number?;
    TABLE
        .iter()
        .find(|(_, _, numbers)| numbers.iter().any(|n| n.eq_ignore_ascii_case(number)))
        .map(|(model, _, _)| model)
}

/// False only for a known model without the stereo mic stream; unknown models are tried.
pub fn has_stereo_mic(number: Option<&str>) -> bool {
    from_model_number(number).unwrap_or(&UNKNOWN).stereo_mic
}
