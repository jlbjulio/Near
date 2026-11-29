//! DeepFilterNet 3 (deepfilter.dll = unmodified libDF v0.5.6 C API).

use crate::denoiser::FRAME_SIZE;
use crate::native::{bind, library, native_dir};
use std::ffi::{CString, c_char, c_void};
use std::sync::OnceLock;

pub const MODEL_FILE: &str = "DeepFilterNet3_onnx.tar.gz";

// >= 100 dB = no limit in libDF (full suppression).
const ATTENUATION_LIMIT_DB: f32 = 100.0;

// Length of models/DeepFilterNet3_onnx.tar.gz in the libDF v0.5.6 source tarball. No SHA-256 is pinned for the model
// alone (only for the whole tarball), so the length is checked instead.
const MODEL_LENGTH: u64 = 7983136;

struct Api {
    create: unsafe extern "C" fn(*const c_char, f32) -> *mut c_void,
    get_frame_length: unsafe extern "C" fn(*mut c_void) -> usize,
    set_post_filter_beta: unsafe extern "C" fn(*mut c_void, f32),
    process_frame: unsafe extern "C" fn(*mut c_void, *mut f32, *mut f32) -> f32,
    free: unsafe extern "C" fn(*mut c_void),
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Api> = OnceLock::new();
    bind(&API, || {
        let lib = library("deepfilter.dll")?;
        // SAFETY: the types match libDF v0.5.6 capi.rs (df_create(path, atten_lim), df_get_frame_length(st) -> usize,
        // df_set_post_filter_beta(st, beta), df_process_frame(st, input, output) -> f32, df_free(st)).
        unsafe {
            Ok(Api {
                create: lib.get("df_create")?,
                get_frame_length: lib.get("df_get_frame_length")?,
                set_post_filter_beta: lib.get("df_set_post_filter_beta")?,
                process_frame: lib.get("df_process_frame")?,
                free: lib.get("df_free")?,
            })
        }
    })
}

/// DeepFilterNet 3 with the model DeepFilterNet3_onnx.tar.gz next to the exe: 480-sample 48 kHz frames (hop size
/// checked at creation), floats in -1..1. No attenuation limit, post filter off until set, libDF stage thresholds
/// (-10 / 30 / 20 dB). The output lags the input by the STFT window plus the model lookahead. One caller at a time.
pub struct DeepFilter {
    api: &'static Api,
    state: *mut c_void,
}

// SAFETY: the state is only touched through &mut self (one caller at a time); libDF keeps no thread affinity.
unsafe impl Send for DeepFilter {}

impl DeepFilter {
    pub fn new() -> Result<Self, String> {
        let path = native_dir()?.join(MODEL_FILE);
        // df_create aborts the process (Rust panic in the DLL) when the model cannot be loaded, so a missing,
        // unreadable or truncated file is caught here.
        let length = std::fs::File::open(&path)
            .and_then(|f| f.metadata())
            .map_err(|e| format!("DeepFilterNet model {}: {e}", path.display()))?
            .len();
        if length != MODEL_LENGTH {
            return Err(format!("DeepFilterNet model is {length} bytes, expected {MODEL_LENGTH}: {}", path.display()));
        }
        // libDF unwraps the path as UTF-8 (a panic, so an abort, otherwise).
        let utf8 = path.to_str().ok_or_else(|| format!("DeepFilterNet model path is not UTF-8: {}", path.display()))?;
        let c_path = CString::new(utf8).map_err(|_| "DeepFilterNet model path contains NUL.".to_string())?;
        let api = api()?;
        // SAFETY: c_path is a NUL-terminated UTF-8 path to a model of the expected length.
        let state = unsafe { (api.create)(c_path.as_ptr(), ATTENUATION_LIMIT_DB) };
        if state.is_null() {
            return Err("DeepFilterNet could not be initialized.".into());
        }
        let filter = Self { api, state };
        // SAFETY: state is a live libDF state.
        let hop = unsafe { (api.get_frame_length)(state) };
        if hop != FRAME_SIZE {
            return Err(format!("DeepFilterNet hop size {hop}, expected {FRAME_SIZE}."));
        }
        Ok(filter)
    }

    /// Enhances one frame; returns the local SNR estimate in dB.
    pub fn process(&mut self, output: &mut [f32; FRAME_SIZE], input: &mut [f32; FRAME_SIZE]) -> f32 {
        // SAFETY: both buffers hold one hop (480 samples, checked at creation).
        unsafe { (self.api.process_frame)(self.state, input.as_mut_ptr(), output.as_mut_ptr()) }
    }

    /// Post filter strength (libDF suggests 0..0.05); 0 turns it off.
    pub fn set_post_filter_beta(&mut self, beta: f32) {
        // SAFETY: state is a live libDF state.
        unsafe { (self.api.set_post_filter_beta)(self.state, beta) };
    }
}

impl Drop for DeepFilter {
    fn drop(&mut self) {
        // SAFETY: state came from df_create and is freed once.
        unsafe { (self.api.free)(self.state) };
    }
}
