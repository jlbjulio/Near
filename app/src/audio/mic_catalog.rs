//! The models of each mic mode and the voice enhancements (near-voice's catalog, in picker order). Ids are stored in
//! settings.json and sent to the UI; names are technical English (not localized). Each option's stage comes from
//! `near_voice::create(id)`. Settings holding an id no longer listed fall back to the mode's default on load.
use crate::app_core::settings_store::MicMode;
use std::{collections::HashMap, sync::Mutex, time::Duration};

pub use near_voice::{ENHANCEMENTS, MicOption, STANDARD, VOICE_ISOLATION, WIDE_SPECTRUM};

/// The model a mode uses until the user picks another.
pub fn default_model(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Standard => near_voice::DEFAULT_STANDARD,
        MicMode::VoiceIsolation => near_voice::DEFAULT_VOICE_ISOLATION,
        _ => near_voice::DEFAULT_WIDE_SPECTRUM,
    }
}

fn list(mode: MicMode) -> &'static [MicOption] {
    match mode {
        MicMode::Standard => STANDARD,
        MicMode::VoiceIsolation => VOICE_ISOLATION,
        _ => WIDE_SPECTRUM,
    }
}

/// The model `id` of `mode`'s list, or None.
pub fn find_model(mode: MicMode, id: &str) -> Option<&'static MicOption> {
    list(mode).iter().find(|o| o.id == id)
}

pub fn find_enhancement(id: &str) -> Option<&'static MicOption> {
    ENHANCEMENTS.iter().find(|o| o.id == id)
}

/// A frame time at or under this keeps up with real time on this PC: the 10 ms frame also holds the decode, the
/// enhancement and the other app's work.
pub const REAL_TIME_FRAME: Duration = Duration::from_micros(7500);

// Median frame time of each model measured on this PC (this run of Near), by id.
static MEASURED: Mutex<Option<HashMap<&'static str, Duration>>> = Mutex::new(None);

/// Records a model's measured frame time (the loader's benchmark).
pub fn record_frame_time(id: &'static str, took: Duration) {
    MEASURED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, took);
}

pub fn frame_time(id: &str) -> Option<Duration> {
    MEASURED.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(id).copied()
}

/// The models to try, in order, when `id` is too slow on this PC: the lighter ones (by compute), heaviest first.
pub fn lighter_models(mode: MicMode, id: &str) -> Vec<&'static MicOption> {
    let Some(current) = find_model(mode, id) else {
        return Vec::new();
    };
    let mut lighter: Vec<_> = list(mode).iter().filter(|o| o.mmacs < current.mmacs).collect();
    lighter.sort_by_key(|o| std::cmp::Reverse(o.mmacs));
    lighter
}

/// The model to move to when `id` keeps falling behind real time, or None when nothing lighter is listed. By measured
/// frame time first: the heaviest lighter model measured to keep up, else the heaviest one not measured yet, else (all
/// measured, none keeps up) the fastest one. Compute alone misleads across architectures (FastEnhancer-M is barely
/// heavier than DPDFNet-8 by count, yet may run at a very different speed).
pub fn lighter_model(mode: MicMode, id: &str) -> Option<&'static MicOption> {
    choose_lighter(&lighter_models(mode, id), frame_time)
}

fn choose_lighter(
    candidates: &[&'static MicOption],
    measured: impl Fn(&str) -> Option<Duration>,
) -> Option<&'static MicOption> {
    let fast = candidates.iter().find(|o| measured(o.id).is_some_and(|t| t <= REAL_TIME_FRAME));
    let unmeasured = || candidates.iter().find(|o| measured(o.id).is_none());
    let fastest = || candidates.iter().min_by_key(|o| measured(o.id));
    fast.or_else(unmeasured).or_else(fastest).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_listed() {
        for mode in [MicMode::Standard, MicMode::VoiceIsolation, MicMode::WideSpectrum] {
            assert!(find_model(mode, default_model(mode)).is_some());
        }
        assert_eq!(default_model(MicMode::VoiceIsolation), "dpdfnet2");
    }

    #[test]
    fn lighter_models_are_heaviest_first() {
        let ids = |mode, id| lighter_models(mode, id).iter().map(|o| o.id).collect::<Vec<_>>();
        assert_eq!(
            ids(MicMode::VoiceIsolation, "fastenhancer-m"),
            ["dpdfnet8", "dpdfnet2", "fastenhancer-s", "fastenhancer-b", "dfn3-residual", "fastenhancer-t"]
        );
        assert!(ids(MicMode::VoiceIsolation, "fastenhancer-t").is_empty());
        assert_eq!(ids(MicMode::Standard, "gtcrn-hbpass"), ["gtcrn-vd"]);
        assert!(ids(MicMode::WideSpectrum, "webrtc-ns").is_empty());
        assert!(ids(MicMode::VoiceIsolation, "unknown").is_empty());
    }

    #[test]
    fn step_down_follows_measured_frame_time() {
        let ms = |v: u64| Some(Duration::from_millis(v));
        let candidates = lighter_models(MicMode::VoiceIsolation, "fastenhancer-m");
        let choose = |times: &dyn Fn(&str) -> Option<Duration>| choose_lighter(&candidates, times).map(|o| o.id);
        // Nothing measured: the next one by compute.
        assert_eq!(choose(&|_| None), Some("dpdfnet8"));
        // DPDFNet-8 and DPDFNet-2 measured too slow (DPDFNet-2 faster than the current model, still not real time):
        // the next unmeasured one.
        assert_eq!(
            choose(&|id| match id {
                "dpdfnet8" => ms(15),
                "dpdfnet2" => ms(9),
                _ => None,
            }),
            Some("fastenhancer-s")
        );
        // A lighter model measured to keep up wins over heavier unmeasured ones.
        assert_eq!(choose(&|id| if id == "fastenhancer-b" { ms(3) } else { None }), Some("fastenhancer-b"));
        // All measured, none keeps up: the fastest.
        assert_eq!(choose(&|id| if id == "fastenhancer-t" { ms(8) } else { ms(30) }), Some("fastenhancer-t"));
        assert_eq!(lighter_model(MicMode::VoiceIsolation, "fastenhancer-t"), None);
    }
}
