//! RNNoise (rnnoise.dll, default model compiled in).

use crate::native::{bind, library};
use std::ffi::c_void;
use std::sync::OnceLock;

pub const FRAME_SIZE: usize = 480;

struct Api {
    create: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    process_frame: unsafe extern "C" fn(*mut c_void, *mut f32, *const f32) -> f32,
    destroy: unsafe extern "C" fn(*mut c_void),
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Api> = OnceLock::new();
    bind(&API, || {
        let lib = library("rnnoise.dll")?;
        // SAFETY: the types match rnnoise.h (DenoiseState *rnnoise_create(RNNModel *), float
        // rnnoise_process_frame(DenoiseState *, float *out, const float *in), void rnnoise_destroy(DenoiseState *)).
        unsafe {
            Ok(Api {
                create: lib.get("rnnoise_create")?,
                process_frame: lib.get("rnnoise_process_frame")?,
                destroy: lib.get("rnnoise_destroy")?,
            })
        }
    })
}

/// RNNoise state: 480-sample 48 kHz frames, floats in 16-bit scale. One caller at a time.
pub struct Denoiser {
    api: &'static Api,
    state: *mut c_void,
}

// SAFETY: the state is only touched through &mut self (one caller at a time); RNNoise keeps no thread affinity.
unsafe impl Send for Denoiser {}

impl Denoiser {
    pub fn new() -> Result<Self, String> {
        let api = api()?;
        // SAFETY: null selects the built-in model.
        let state = unsafe { (api.create)(std::ptr::null_mut()) };
        if state.is_null() {
            return Err("RNNoise could not be initialized.".into());
        }
        Ok(Self { api, state })
    }

    /// Denoises one frame and returns RNNoise's voice probability (0..1) for this input frame. The output lags the
    /// input by one frame (RNNoise's analysis window).
    pub fn process(&mut self, output: &mut [f32; FRAME_SIZE], input: &[f32; FRAME_SIZE]) -> f32 {
        // SAFETY: both buffers hold the 480 samples RNNoise reads and writes.
        unsafe { (self.api.process_frame)(self.state, output.as_mut_ptr(), input.as_ptr()) }
    }
}

impl Drop for Denoiser {
    fn drop(&mut self) {
        // SAFETY: state came from rnnoise_create and is freed once.
        unsafe { (self.api.destroy)(self.state) };
    }
}
