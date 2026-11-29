//! The native DLL loader the audio modules share, and near_native.dll's LC3 codec, loopback capture and mixer engine.
//! Every DLL is loaded by full path from the exe's folder (its own dependencies resolve from there and the system
//! folders, never by a bare-name search) and stays loaded for the life of the process.
use std::{
    ffi::{CString, c_void},
    os::windows::ffi::OsStrExt,
    ptr,
    sync::OnceLock,
};
use windows::{
    Win32::{
        Foundation::HMODULE,
        System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
        },
    },
    core::{PCSTR, PCWSTR},
};

/// A loaded DLL (its HMODULE as an integer, so it can be shared across threads).
#[derive(Clone, Copy)]
pub struct Library(usize);

/// Loads `file` from the exe's folder.
pub fn load(file: &str) -> Result<Library, String> {
    let path = near_voice::native_dir()?.join(file);
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: wide is a NUL-terminated absolute path that outlives the call.
    let module = unsafe {
        LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)
    }
    .map_err(|e| format!("{} could not be loaded: {e}", path.display()))?;
    Ok(Library(module.0 as usize))
}

impl Library {
    /// Export `name` as the function pointer type `F`.
    ///
    /// # Safety
    /// `F` must be an `extern "C"`/`extern "system"` function pointer type with the export's exact signature.
    pub unsafe fn get<F: Copy>(self, name: &str) -> Result<F, String> {
        const { assert!(size_of::<F>() == size_of::<usize>()) };
        let symbol = CString::new(name).map_err(|_| format!("bad export name {name}"))?;
        // SAFETY: the module stays loaded for the process; symbol is NUL-terminated.
        match unsafe { GetProcAddress(HMODULE(self.0 as *mut c_void), PCSTR(symbol.as_ptr().cast())) } {
            // SAFETY: the caller guarantees F is the export's function pointer type.
            Some(f) => Ok(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, F>(&f) }),
            None => Err(format!("entry point {name} not found")),
        }
    }
}

/// Resolves a DLL's binding table once per process; only success is cached, so a later call retries a failed load.
pub fn bind<T: 'static>(cell: &'static OnceLock<T>, load: impl FnOnce() -> Result<T, String>) -> Result<&'static T, String> {
    if let Some(api) = cell.get() {
        return Ok(api);
    }
    let api = load()?;
    Ok(cell.get_or_init(|| api))
}

/// Mixer event: (context, kind, endpoint ID or log line). Kinds: 0 devices changed, 1 a source is gone, 2 a log line.
pub type MixerEventCallback = unsafe extern "system" fn(*mut c_void, i32, *const u16);
/// Mixer endpoint: (context, id, name, flow, DEVICE_STATE_*, pair, flags); the strings live only during the call.
pub type MixerDeviceCallback = unsafe extern "system" fn(*mut c_void, *const u16, *const u16, i32, u32, u64, u32);

/// near_native.dll's exports. The LC3 functions are cdecl, the others stdcall (the same on x64).
pub struct NearNative {
    lc3_decoder_create: unsafe extern "C" fn(i32, i32, i32) -> *mut c_void,
    lc3_decode: unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut f32) -> i32,
    lc3_decoder_free: unsafe extern "C" fn(*mut c_void),
    lc3_encoder_create: unsafe extern "C" fn(i32, i32, i32) -> *mut c_void,
    lc3_encode: unsafe extern "C" fn(*mut c_void, *const f32, i32, *mut u8) -> i32,
    lc3_encoder_free: unsafe extern "C" fn(*mut c_void),
    loopback_open: unsafe extern "system" fn(u64, *mut *mut c_void, *mut u32) -> i32,
    loopback_read: unsafe extern "system" fn(*mut c_void, *mut f32, u32, u32) -> i32,
    loopback_close: unsafe extern "system" fn(*mut c_void),
    pub mixer_init: unsafe extern "system" fn(MixerEventCallback, *mut c_void) -> i32,
    pub mixer_shutdown: unsafe extern "system" fn(),
    pub mixer_enum_devices: unsafe extern "system" fn(*const u64, u32, MixerDeviceCallback, *mut c_void) -> i32,
    pub mixer_push_mic: unsafe extern "system" fn(*const i16, u32, i64),
    pub mixer_set_target: unsafe extern "system" fn(u64) -> i32,
    pub mixer_set_source: unsafe extern "system" fn(*const u16, f32) -> i32,
    pub mixer_remove_source: unsafe extern "system" fn(*const u16) -> i32,
}

pub fn api() -> Result<&'static NearNative, String> {
    static API: OnceLock<NearNative> = OnceLock::new();
    bind(&API, || {
        let dll = load("near_native.dll")?;
        // SAFETY: the types match near_native.h.
        unsafe {
            Ok(NearNative {
                lc3_decoder_create: dll.get("wpn_lc3_decoder_create")?,
                lc3_decode: dll.get("wpn_lc3_decode")?,
                lc3_decoder_free: dll.get("wpn_lc3_decoder_free")?,
                lc3_encoder_create: dll.get("wpn_lc3_encoder_create")?,
                lc3_encode: dll.get("wpn_lc3_encode")?,
                lc3_encoder_free: dll.get("wpn_lc3_encoder_free")?,
                loopback_open: dll.get("wpn_loopback_open")?,
                loopback_read: dll.get("wpn_loopback_read")?,
                loopback_close: dll.get("wpn_loopback_close")?,
                mixer_init: dll.get("wpn_mixer_init")?,
                mixer_shutdown: dll.get("wpn_mixer_shutdown")?,
                mixer_enum_devices: dll.get("wpn_mixer_enum_devices")?,
                mixer_push_mic: dll.get("wpn_mixer_push_mic")?,
                mixer_set_target: dll.get("wpn_mixer_set_target")?,
                mixer_set_source: dll.get("wpn_mixer_set_source")?,
                mixer_remove_source: dll.get("wpn_mixer_remove_source")?,
            })
        }
    })
}

/// NUL-terminated UTF-16 for the mixer's endpoint IDs.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// LC3 decoder: mono float PCM in [-1, 1] at the PCM rate, one frame per call.
pub struct Lc3Decoder {
    api: &'static NearNative,
    handle: *mut c_void,
    frame_samples: usize,
}

// One caller at a time (the mic thread).
unsafe impl Send for Lc3Decoder {}

impl Lc3Decoder {
    pub fn new(frame_us: i32, sample_rate: i32, pcm_rate: i32) -> Result<Self, String> {
        let api = api()?;
        // SAFETY: plain values; NULL on bad parameters.
        let handle = unsafe { (api.lc3_decoder_create)(frame_us, sample_rate, pcm_rate) };
        if handle.is_null() {
            return Err("The LC3 decoder could not be created.".into());
        }
        Ok(Self { api, handle, frame_samples: (frame_us as i64 * pcm_rate as i64 / 1_000_000) as usize })
    }

    /// Decodes `frame`, or conceals a lost one with None; returns the sample count or < 0 on error.
    pub fn decode(&mut self, frame: Option<&[u8]>, pcm: &mut [f32]) -> i32 {
        assert!(pcm.len() >= self.frame_samples);
        let (data, length) = frame.map_or((ptr::null(), 0), |f| (f.as_ptr(), f.len() as i32));
        // SAFETY: pcm has room for one frame; data is valid for length bytes or NULL.
        unsafe { (self.api.lc3_decode)(self.handle, data, length, pcm.as_mut_ptr()) }
    }
}

impl Drop for Lc3Decoder {
    fn drop(&mut self) {
        // SAFETY: created by lc3_decoder_create, freed once.
        unsafe { (self.api.lc3_decoder_free)(self.handle) }
    }
}

pub struct Lc3Encoder {
    api: &'static NearNative,
    handle: *mut c_void,
    frame_samples: usize,
}

// One caller at a time (created on the mic thread, then used by the downlink thread only).
unsafe impl Send for Lc3Encoder {}

impl Lc3Encoder {
    pub fn new(frame_us: i32, sample_rate: i32, pcm_rate: i32) -> Result<Self, String> {
        let api = api()?;
        // SAFETY: plain values; NULL on bad parameters.
        let handle = unsafe { (api.lc3_encoder_create)(frame_us, sample_rate, pcm_rate) };
        if handle.is_null() {
            return Err("The LC3 encoder could not be created.".into());
        }
        Ok(Self { api, handle, frame_samples: (frame_us as i64 * pcm_rate as i64 / 1_000_000) as usize })
    }

    /// Encodes one frame of `pcm` into exactly `frame.len()` bytes; 0, or < 0 on error.
    pub fn encode(&mut self, pcm: &[f32], frame: &mut [u8]) -> i32 {
        assert!(pcm.len() >= self.frame_samples);
        // SAFETY: pcm holds one frame; frame has room for its length.
        unsafe { (self.api.lc3_encode)(self.handle, pcm.as_ptr(), frame.len() as i32, frame.as_mut_ptr()) }
    }
}

impl Drop for Lc3Encoder {
    fn drop(&mut self) {
        // SAFETY: created by lc3_encoder_create, freed once.
        unsafe { (self.api.lc3_encoder_free)(self.handle) }
    }
}

/// What Windows plays to a paired device (its A2DP output, else its Hands-Free one), mono float 48 kHz.
pub struct Loopback {
    api: &'static NearNative,
    handle: *mut c_void,
}

// One thread at a time per capture.
unsafe impl Send for Loopback {}

impl Loopback {
    /// The capture and its samples per packet, or the failure HRESULT.
    pub fn open(api: &'static NearNative, address: u64) -> Result<(Self, u32), i32> {
        let mut handle = ptr::null_mut();
        let mut period = 0u32;
        // SAFETY: both out pointers are valid.
        let hr = unsafe { (api.loopback_open)(address, &mut handle, &mut period) };
        if hr < 0 {
            return Err(hr);
        }
        Ok((Self { api, handle }, period))
    }

    /// Samples written to `out`, 0 when none came within `timeout_ms`, or a negative HRESULT (reopen).
    pub fn read(&mut self, out: &mut [f32], timeout_ms: u32) -> i32 {
        // SAFETY: out is valid for its length.
        unsafe { (self.api.loopback_read)(self.handle, out.as_mut_ptr(), out.len() as u32, timeout_ms) }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: opened by loopback_open, closed once.
        unsafe { (self.api.loopback_close)(self.handle) }
    }
}
