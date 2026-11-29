//! Near's mic stages: the mic mode models and the voice enhancements, on 480-sample 48 kHz mono frames.
//! The native DLLs (onnxruntime, webrtc_apm, deepfilter, rnnoise, near_native), DeepFilterNet3_onnx.tar.gz and the
//! `models\` folder are loaded from the exe's directory.

mod deep_filter;
mod denoiser;
pub mod dsp;
pub mod enhance;
pub mod modes;
mod native;
pub mod onnx;
mod soft_limiter;
mod webrtc_apm;

pub use native::{native_dir, set_ftz_daz};
pub use soft_limiter::to_pcm16;
pub use webrtc_apm::WebRtcApm;

use modes::{DfnStage, ResidualFilterStage};
use onnx::{DpdfNetStage, FastEnhancerStage, HighBand, NsNet2Stage, Spectrum16kStage};

/// Samples per frame: 10 ms at 48 kHz.
pub const FRAME: usize = 480;

/// One processing step of a mic mode model or a voice enhancement: `FRAME`-sample 48 kHz mono float frames (-1..1 full
/// scale), processed in place, one caller at a time (the session read loop), no allocation per frame. Created when
/// selected; creation fails when a DLL or model cannot load and the caller falls back. Dropping it frees it.
pub trait MicStage: Send {
    fn process(&mut self, frame: &mut [f32]);

    /// Why the stage stopped (a model run failed inside `process`), or None while it works. Once set, the frame of
    /// that call passed through as it was and the caller should drop the stage.
    fn failure(&self) -> Option<&str> {
        None
    }
}

/// Runs stages in order on each frame; stops at a stage that fails (the frame passes on as it is).
pub struct MicChain(pub Vec<Box<dyn MicStage>>);

impl MicStage for MicChain {
    fn process(&mut self, frame: &mut [f32]) {
        for stage in &mut self.0 {
            stage.process(frame);
            if stage.failure().is_some() {
                return;
            }
        }
    }

    fn failure(&self) -> Option<&str> {
        self.0.iter().find_map(|stage| stage.failure())
    }
}

/// One entry of a mic picker. `mmacs` is the model's compute in MMAC/s (millions of multiply-adds per second of
/// audio), 0 for DSP-only stages; `weight` follows from it: "light", "medium", "heavy" or "veryHeavy" (<500,
/// 500-2500, 2500-10000, >10000 MMAC/s; DSP-only stages are "light"). `latency_ms` is the added delay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MicOption {
    pub id: &'static str,
    pub name: &'static str,
    pub weight: &'static str,
    pub threads: u32,
    pub mmacs: u32,
    pub latency_ms: f32,
}

const fn option(id: &'static str, name: &'static str, weight: &'static str, threads: u32, mmacs: u32, latency_ms: f32) -> MicOption {
    MicOption { id, name, weight, threads, mmacs, latency_ms }
}

const LIGHT: &str = "light";
const MEDIUM: &str = "medium";
const HEAVY: &str = "heavy";
const VERY_HEAVY: &str = "veryHeavy";

// The models of each mic mode and the voice enhancements, in picker order (the user's preference order). Ids are stored
// in settings and sent to the UI; names are technical English (not localized). MMAC/s is counted from each ONNX graph
// (in-model FFTs excluded) times the model's calls per second; DFN3 is its three graphs together.

pub const STANDARD: &[MicOption] = &[
    option("gtcrn-vd", "GTCRN-vd 16k + HB gain", LIGHT, 1, 55, 35.6),
    option("gtcrn-hbpass", "GTCRN 16k + HB passthrough", LIGHT, 1, 62, 35.6),
];

pub const VOICE_ISOLATION: &[MicOption] = &[
    option("dpdfnet8-t4", "DPDFNet-8 48k, 4 threads", HEAVY, 4, 8224, 50.0),
    option("dpdfnet8", "DPDFNet-8 48k", HEAVY, 1, 8224, 50.0),
    option("dpdfnet2", "DPDFNet-2 48k", HEAVY, 1, 2689, 50.0),
    option("nsnet2", "NSNet2 48k", MEDIUM, 1, 592, 19.3),
    option("fastenhancer-l", "FastEnhancer-L 48k", VERY_HEAVY, 1, 37549, 20.5),
    option("fastenhancer-m", "FastEnhancer-M 48k", HEAVY, 1, 9628, 18.0),
    option("fastenhancer-s", "FastEnhancer-S 48k", MEDIUM, 1, 2302, 20.7),
    option("fastenhancer-b", "FastEnhancer-B 48k", MEDIUM, 1, 1016, 20.7),
    option("fastenhancer-t", "FastEnhancer-T 48k", LIGHT, 1, 289, 20.7),
    option("dfn3-residual", "DFN3 + residual filter", LIGHT, 1, 359, 40.0),
];

pub const WIDE_SPECTRUM: &[MicOption] = &[
    option("webrtc-ns", "WebRTC HPF + NS very high", LIGHT, 1, 0, 7.0),
    option("wiener", "Residual filter (Wiener)", LIGHT, 1, 0, 10.0),
    option("raw", "Raw", LIGHT, 1, 0, 0.0),
];

pub const ENHANCEMENTS: &[MicOption] = &[
    option("appleInspired", "Apple-inspired", LIGHT, 1, 0, 0.0),
    option("clearAuto", "Clear voice, auto level", LIGHT, 1, 0, 0.0),
    option("clearFull", "Clear voice, full-range level", LIGHT, 1, 0, 0.0),
];

/// The model each mode uses until the user picks another: Standard, Voice Isolation, Wide Spectrum.
pub const DEFAULT_STANDARD: &str = "gtcrn-vd";
pub const DEFAULT_VOICE_ISOLATION: &str = "dpdfnet8";
pub const DEFAULT_WIDE_SPECTRUM: &str = "webrtc-ns";

/// Creates the stage of a mic catalog id (a mode model or a voice enhancement). `Ok(None)` for "raw" (no stage);
/// `Err` when the id is unknown or its DLL or model cannot load.
pub fn create(id: &str) -> Result<Option<Box<dyn MicStage>>, String> {
    fn boxed<S: MicStage + 'static>(stage: Result<S, String>) -> Result<Option<Box<dyn MicStage>>, String> {
        stage.map(|s| Some(Box::new(s) as Box<dyn MicStage>))
    }
    match id {
        "gtcrn-vd" => boxed(Spectrum16kStage::new(&Spectrum16kStage::vd_spec_file("gtcrn"), HighBand::GainTransfer)),
        "gtcrn-hbpass" => boxed(Spectrum16kStage::new(Spectrum16kStage::GTCRN_FILE, HighBand::Pass)),
        "dpdfnet8-t4" => boxed(DpdfNetStage::new(DpdfNetStage::DPDF8_FILE, 4)),
        "dpdfnet8" => boxed(DpdfNetStage::new(DpdfNetStage::DPDF8_FILE, 1)),
        "dpdfnet2" => boxed(DpdfNetStage::new(DpdfNetStage::DPDF2_FILE, 1)),
        "nsnet2" => boxed(NsNet2Stage::new()),
        "fastenhancer-l" => boxed(FastEnhancerStage::new(FastEnhancerStage::L48K_FILE)),
        "fastenhancer-m" => boxed(FastEnhancerStage::new(FastEnhancerStage::M48K_FILE)),
        "fastenhancer-s" => boxed(FastEnhancerStage::new(FastEnhancerStage::S48K_FILE)),
        "fastenhancer-b" => boxed(FastEnhancerStage::new(FastEnhancerStage::B48K_FILE)),
        "fastenhancer-t" => boxed(FastEnhancerStage::new(FastEnhancerStage::T48K_FILE)),
        "dfn3-residual" => boxed(DfnStage::new(0.02).map(|dfn| {
            ResidualFilterStage::new(Some(Box::new(dfn)), DfnStage::STANDARD_LATENCY_SAMPLES)
        })),
        "webrtc-ns" => boxed(WebRtcApm::noise_suppressor()),
        "wiener" => boxed(Ok(ResidualFilterStage::new(None, 0))),
        "raw" => Ok(None),
        "appleInspired" => boxed(enhance::apple_inspired()),
        "clearAuto" => boxed(enhance::agc2_clean_eq()),
        "clearFull" => boxed(enhance::agc2_full_clean_eq()),
        _ => Err(format!("unknown mic stage {id}")),
    }
}

#[cfg(test)]
mod tests;
