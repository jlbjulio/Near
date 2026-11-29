//! The models of each mic mode and the voice enhancements, in picker order (the user's preference order). Ids are
//! stored in settings.json and sent to the UI; names are technical English (not localized). Each option's stage comes
//! from `near_voice::create(id)`.
use crate::app_core::settings_store::MicMode;

/// One entry of a mic picker. `mmacs` is the model's compute in MMAC/s, 0 for DSP-only stages; `weight` follows from
/// it: "light", "medium", "heavy" or "veryHeavy". `latency_ms` the added delay.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct MicOption {
    pub id: &'static str,
    pub name: &'static str,
    pub weight: &'static str,
    pub threads: i32,
    pub mmacs: i32,
    pub latency_ms: f32,
}

impl MicOption {
    /// "raw" runs no stage; every other option creates one (which fails when a DLL or model is missing).
    pub fn has_stage(&self) -> bool {
        self.id != "raw"
    }
}

const LIGHT: &str = "light";
const MEDIUM: &str = "medium";
const HEAVY: &str = "heavy";
const VERY_HEAVY: &str = "veryHeavy";

const fn option(id: &'static str, name: &'static str, weight: &'static str, threads: i32, mmacs: i32, latency_ms: f32) -> MicOption {
    MicOption { id, name, weight, threads, mmacs, latency_ms }
}

pub const STANDARD: &[MicOption] = &[
    option("gtcrn-vd", "GTCRN-vd 16k + HB gain", LIGHT, 1, 55, 35.6),
    option("gtcrn-hbpass", "GTCRN 16k + HB passthrough", LIGHT, 1, 62, 35.6),
];

pub const VOICE_ISOLATION: &[MicOption] = &[
    option("dpdfnet8-t4", "DPDFNet-8 48k, 4 threads", HEAVY, 4, 8224, 50.),
    option("dpdfnet8", "DPDFNet-8 48k", HEAVY, 1, 8224, 50.),
    option("dpdfnet2", "DPDFNet-2 48k", HEAVY, 1, 2689, 50.),
    option("nsnet2", "NSNet2 48k", MEDIUM, 1, 592, 19.3),
    option("fastenhancer-l", "FastEnhancer-L 48k", VERY_HEAVY, 1, 37549, 20.5),
    option("fastenhancer-m", "FastEnhancer-M 48k", HEAVY, 1, 9628, 18.),
    option("fastenhancer-s", "FastEnhancer-S 48k", MEDIUM, 1, 2302, 20.7),
    option("fastenhancer-b", "FastEnhancer-B 48k", MEDIUM, 1, 1016, 20.7),
    option("fastenhancer-t", "FastEnhancer-T 48k", LIGHT, 1, 289, 20.7),
    option("dfn3-residual", "DFN3 + residual filter", LIGHT, 1, 359, 40.),
];

pub const WIDE_SPECTRUM: &[MicOption] = &[
    option("webrtc-ns", "WebRTC HPF + NS very high", LIGHT, 1, 0, 7.),
    option("wiener", "Residual filter (Wiener)", LIGHT, 1, 0, 10.),
    option("raw", "Raw", LIGHT, 1, 0, 0.),
];

pub const ENHANCEMENTS: &[MicOption] = &[
    option("appleInspired", "Apple-inspired", LIGHT, 1, 0, 0.),
    option("clearAuto", "Clear voice, auto level", LIGHT, 1, 0, 0.),
    option("clearFull", "Clear voice, full-range level", LIGHT, 1, 0, 0.),
];

/// The model a mode uses until the user picks another.
pub fn default_model(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Standard => "gtcrn-vd",
        MicMode::VoiceIsolation => "dpdfnet8",
        _ => "webrtc-ns",
    }
}

/// The model `id` of `mode`'s list, or None.
pub fn find_model(mode: MicMode, id: &str) -> Option<&'static MicOption> {
    let list = match mode {
        MicMode::Standard => STANDARD,
        MicMode::VoiceIsolation => VOICE_ISOLATION,
        _ => WIDE_SPECTRUM,
    };
    list.iter().find(|o| o.id == id)
}

pub fn find_enhancement(id: &str) -> Option<&'static MicOption> {
    ENHANCEMENTS.iter().find(|o| o.id == id)
}

/// The mode model nearest below `id` in compute (the heaviest of the lighter ones), or None when none is lighter.
pub fn lighter_model(mode: MicMode, id: &str) -> Option<&'static MicOption> {
    let current = find_model(mode, id)?;
    let list = match mode {
        MicMode::Standard => STANDARD,
        MicMode::VoiceIsolation => VOICE_ISOLATION,
        _ => WIDE_SPECTRUM,
    };
    list.iter().filter(|o| o.mmacs < current.mmacs).max_by_key(|o| o.mmacs)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every listed id must be one near-voice can create, with the same metadata.
    #[test]
    fn matches_near_voice_catalog() {
        let ours = [STANDARD, VOICE_ISOLATION, WIDE_SPECTRUM, ENHANCEMENTS];
        let theirs = [near_voice::STANDARD, near_voice::VOICE_ISOLATION, near_voice::WIDE_SPECTRUM, near_voice::ENHANCEMENTS];
        for (a, b) in ours.iter().zip(theirs) {
            assert_eq!(a.len(), b.len());
            for (a, b) in a.iter().zip(b) {
                assert_eq!((a.id, a.name, a.weight, a.threads as u32, a.mmacs as u32, a.latency_ms), (b.id, b.name, b.weight, b.threads, b.mmacs, b.latency_ms));
            }
        }
        assert_eq!(default_model(MicMode::Standard), near_voice::DEFAULT_STANDARD);
        assert_eq!(default_model(MicMode::VoiceIsolation), near_voice::DEFAULT_VOICE_ISOLATION);
        assert_eq!(default_model(MicMode::WideSpectrum), near_voice::DEFAULT_WIDE_SPECTRUM);
    }

    #[test]
    fn lighter_model_steps_down_one_level() {
        let step = |mode, id| lighter_model(mode, id).map(|o| o.id);
        assert_eq!(step(MicMode::VoiceIsolation, "dpdfnet8"), Some("dpdfnet2"));
        assert_eq!(step(MicMode::VoiceIsolation, "fastenhancer-l"), Some("fastenhancer-m"));
        assert_eq!(step(MicMode::VoiceIsolation, "fastenhancer-t"), None);
        assert_eq!(step(MicMode::Standard, "gtcrn-hbpass"), Some("gtcrn-vd"));
        assert_eq!(step(MicMode::WideSpectrum, "webrtc-ns"), None);
        assert_eq!(step(MicMode::VoiceIsolation, "unknown"), None);
    }
}
