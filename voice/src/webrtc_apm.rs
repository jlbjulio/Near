//! WebRTC AudioProcessing capture path (webrtc_apm.dll = webrtc-audio-processing 2.1 + a small C wrapper).

use crate::MicStage;
use crate::native::{bind, library};
use std::ffi::c_void;
use std::sync::OnceLock;

struct Api {
    create: unsafe extern "C" fn(i32, i32) -> *mut c_void,
    create_agc2: unsafe extern "C" fn(i32, i32, f32, f32, f32, f32, f32, f32) -> *mut c_void,
    process: unsafe extern "C" fn(*mut c_void, *mut f32) -> i32,
    destroy: unsafe extern "C" fn(*mut c_void),
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Api> = OnceLock::new();
    bind(&API, || {
        let lib = library("webrtc_apm.dll")?;
        // SAFETY: the types match the wrapper's exports: void* wapm_create(int noise_level, int high_pass);
        // void* wapm_create_agc2(int high_pass, int adaptive, float headroom_db, float max_gain_db, float
        // initial_gain_db, float max_gain_change_db_per_second, float max_output_noise_level_dbfs, float
        // fixed_gain_db); int wapm_process(void*, float* frame); void wapm_destroy(void*).
        unsafe {
            Ok(Api {
                create: lib.get("wapm_create")?,
                create_agc2: lib.get("wapm_create_agc2")?,
                process: lib.get("wapm_process")?,
                destroy: lib.get("wapm_destroy")?,
            })
        }
    })
}

/// WebRTC AudioProcessing in one of two setups, see `noise_suppressor` and `agc2`. 480-sample 48 kHz frames, floats
/// in -1..1, in place, no latency. The factories fail when webrtc_apm.dll is missing or the config is invalid. One
/// caller at a time.
pub struct WebRtcApm {
    api: &'static Api,
    state: *mut c_void,
}

// SAFETY: the state is only touched through &mut self (one caller at a time); the APM keeps no thread affinity.
unsafe impl Send for WebRtcApm {}

impl WebRtcApm {
    fn new(api: &'static Api, state: *mut c_void, what: &str) -> Result<Self, String> {
        if state.is_null() {
            return Err(format!("{what} could not be initialized."));
        }
        Ok(Self { api, state })
    }

    /// WebRTC's high-pass filter, then the stationary noise suppressor at kVeryHigh (Wiener-type gain from a quantile
    /// noise estimate and a speech/noise likelihood model, computed on the 0-8 kHz band and applied to the upper
    /// bands too). No AEC, no AGC.
    pub fn noise_suppressor() -> Result<Self, String> {
        let api = api()?;
        // Level: AudioProcessing::Config::NoiseSuppression::Level (kLow 0, kModerate 1, kHigh 2, kVeryHigh 3).
        // SAFETY: plain integer arguments.
        Self::new(api, unsafe { (api.create)(3, 1) }, "WebRTC audio processing")
    }

    /// WebRTC AGC2 (AudioProcessing GainController2): the adaptive digital controller (RNN voice activity detector,
    /// speech level estimator, saturation protector, noise level guard; gain only raises speech, 0 to max gain,
    /// towards -(headroom + saturation margin) dBFS), then the AGC2 limiter. No noise suppression.
    /// `headroom_db`: target margin below 0 dBFS on top of the saturation margin (WebRTC 5).
    /// `initial_gain_db`: gain before the first speech (WebRTC 15).
    pub fn agc2(headroom_db: f32, initial_gain_db: f32) -> Result<Self, String> {
        let api = api()?;
        // No high-pass, adaptive on; max gain 50 dB, gain slew 6 dB/s, max output noise -50 dBFS (the WebRTC
        // defaults); no fixed digital gain.
        // SAFETY: plain numeric arguments.
        let state = unsafe { (api.create_agc2)(0, 1, headroom_db, 50.0, initial_gain_db, 6.0, -50.0, 0.0) };
        Self::new(api, state, "WebRTC AGC2")
    }
}

impl MicStage for WebRtcApm {
    fn process(&mut self, frame: &mut [f32]) {
        assert_eq!(frame.len(), crate::FRAME);
        // SAFETY: frame holds the 480 samples the APM processes in place. Its status is ignored: a failed frame
        // passes through.
        let _ = unsafe { (self.api.process)(self.state, frame.as_mut_ptr()) };
    }
}

impl Drop for WebRtcApm {
    fn drop(&mut self) {
        // SAFETY: state came from wapm_create(_agc2) and is released once.
        unsafe { (self.api.destroy)(self.state) };
    }
}
