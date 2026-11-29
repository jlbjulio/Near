//! One ONNX Runtime session through onnxruntime.dll's C API (OrtGetApiBase -> OrtApi function table).

use crate::native::{library, native_dir};
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

const MODEL_FOLDER: &str = "models";

const API_VERSION: u32 = 20;
const LOGGING_LEVEL_WARNING: i32 = 2;
const GRAPH_OPTIMIZATION_ALL: i32 = 99;
const ARENA_ALLOCATOR: i32 = 1;
const MEM_TYPE_DEFAULT: i32 = 0;
const ELEMENT_FLOAT: i32 = 1;

// Slots in the OrtApi function table (append-only ABI), checked against include/onnxruntime_c_api.h of the
// onnxruntime-win-x64-1.31.0 release archive, whose lib/onnxruntime.dll is byte-identical to the one shipped
// (file version 1.31.0.20261008.6.402979a). A wrong slot is silent memory corruption: change none without
// re-checking against the header of the DLL actually shipped.
const GET_ERROR_MESSAGE: usize = 2;
const CREATE_ENV: usize = 3;
const CREATE_SESSION: usize = 7;
const RUN: usize = 9;
const CREATE_SESSION_OPTIONS: usize = 10;
const SET_GRAPH_OPTIMIZATION_LEVEL: usize = 23;
const SET_INTRA_OP_NUM_THREADS: usize = 24;
const SET_INTER_OP_NUM_THREADS: usize = 25;
const SESSION_GET_INPUT_COUNT: usize = 30;
const SESSION_GET_OUTPUT_COUNT: usize = 31;
const SESSION_GET_INPUT_TYPE_INFO: usize = 33;
const SESSION_GET_OUTPUT_TYPE_INFO: usize = 34;
const SESSION_GET_INPUT_NAME: usize = 36;
const SESSION_GET_OUTPUT_NAME: usize = 37;
const CREATE_TENSOR_WITH_DATA: usize = 49;
const CAST_TYPE_INFO_TO_TENSOR_INFO: usize = 55;
const GET_TENSOR_ELEMENT_TYPE: usize = 60;
const GET_DIMENSIONS_COUNT: usize = 61;
const GET_DIMENSIONS: usize = 62;
const CREATE_CPU_MEMORY_INFO: usize = 69;
const ALLOCATOR_FREE: usize = 76;
const GET_ALLOCATOR_WITH_DEFAULT_OPTIONS: usize = 78;
const RELEASE_STATUS: usize = 93;
const RELEASE_MEMORY_INFO: usize = 94;
const RELEASE_SESSION: usize = 95;
const RELEASE_VALUE: usize = 96;
const RELEASE_TYPE_INFO: usize = 98;
const RELEASE_SESSION_OPTIONS: usize = 100;
const SESSION_GET_MODEL_METADATA: usize = 111;
const LOOKUP_CUSTOM_METADATA_MAP: usize = 116;
const RELEASE_MODEL_METADATA: usize = 118;
const ADD_SESSION_CONFIG_ENTRY: usize = 130;

type Ptr = *mut c_void;
type Status = *mut c_void;

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const Ptr,
    get_version_string: unsafe extern "system" fn() -> *const c_char,
}

/// The process-wide OrtApi table, environment and default allocator.
struct Ort {
    api: *const Ptr,
    env: Ptr,
    allocator: Ptr,
}

// SAFETY: the table is immutable, and the environment and default allocator are thread-safe in ONNX Runtime.
unsafe impl Send for Ort {}
unsafe impl Sync for Ort {}

impl Ort {
    /// Function `slot` of the table as `F`.
    ///
    /// # Safety
    /// `F` must be the `extern "system"` signature of that slot in onnxruntime_c_api.h.
    unsafe fn f<F: Copy>(&self, slot: usize) -> F {
        const { assert!(size_of::<F>() == size_of::<Ptr>()) };
        unsafe { std::mem::transmute_copy::<Ptr, F>(&*self.api.add(slot)) }
    }

    fn check(&self, status: Status) -> Result<(), String> {
        check(self.api, status)
    }
}

fn check(api: *const Ptr, status: Status) -> Result<(), String> {
    if status.is_null() {
        return Ok(());
    }
    // SAFETY: slots 2 and 93 are GetErrorMessage(const OrtStatus*) -> const char* and ReleaseStatus(OrtStatus*).
    unsafe {
        let message: unsafe extern "system" fn(Status) -> *const c_char = std::mem::transmute(*api.add(GET_ERROR_MESSAGE));
        let release: unsafe extern "system" fn(Status) = std::mem::transmute(*api.add(RELEASE_STATUS));
        let text = message(status);
        let text = if text.is_null() { "unknown error".into() } else { CStr::from_ptr(text).to_string_lossy().into_owned() };
        release(status);
        Err(format!("ONNX Runtime: {text}"))
    }
}

/// Loads onnxruntime.dll and creates the environment once per process (a failure is retried on the next creation).
fn ort() -> Result<&'static Ort, String> {
    static ORT: OnceLock<Ort> = OnceLock::new();
    static CREATE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ort) = ORT.get() {
        return Ok(ort);
    }
    let lib = library("onnxruntime.dll")?;
    // SAFETY: OrtGetApiBase is `const OrtApiBase* ORT_API_CALL OrtGetApiBase(void)`; OrtApiBase is two function
    // pointers (GetApi, GetVersionString) in that order.
    unsafe {
        let get_base: unsafe extern "system" fn() -> *const OrtApiBase = lib.get("OrtGetApiBase")?;
        let base = &*get_base();
        let api = (base.get_api)(API_VERSION);
        if api.is_null() {
            let version = CStr::from_ptr((base.get_version_string)()).to_string_lossy();
            return Err(format!("onnxruntime.dll {version} lacks API {API_VERSION}."));
        }
        let mut ort = Ort { api, env: null_mut(), allocator: null_mut() };
        let create_env: unsafe extern "system" fn(i32, *const c_char, *mut Ptr) -> Status = ort.f(CREATE_ENV);
        let mut env = null_mut();
        ort.check(create_env(LOGGING_LEVEL_WARNING, c"near".as_ptr(), &mut env))?;
        let get_allocator: unsafe extern "system" fn(*mut Ptr) -> Status = ort.f(GET_ALLOCATOR_WITH_DEFAULT_OPTIONS);
        let mut allocator = null_mut();
        ort.check(get_allocator(&mut allocator))?;
        ort.env = env;
        ort.allocator = allocator;
        Ok(ORT.get_or_init(|| ort))
    }
}

/// One ONNX Runtime session (CPU execution provider) of a streaming model whose tensors are all float with static
/// shapes (a dynamic dimension counts as 1). Every input and output gets a fixed buffer at creation (`input`,
/// `output`). Convention of every model used here: tensor 0 is the signal, inputs 1..n are recurrent states that the
/// next `run` takes from outputs 1..n (same index, same shape; the buffers are swapped, not copied). States start at
/// zero; `state` exposes them for other initial values. Models load from the models folder next to the exe. No
/// allocation per `run`; one caller at a time.
pub struct OnnxModel {
    ort: &'static Ort,
    names: Vec<*mut c_char>,
    buffers: Vec<Vec<f32>>,
    values: Vec<Ptr>,
    input_count: usize,
    output_count: usize,
    session: Ptr,
}

// SAFETY: the session and values are only used through &mut self (one caller at a time); an ONNX Runtime session may
// be used from any thread.
unsafe impl Send for OnnxModel {}

impl OnnxModel {
    /// `file_name`: model file in the models folder next to the exe. `intra_op_threads`: threads per operator
    /// (1 = run on the caller's thread only).
    pub fn new(file_name: &str, intra_op_threads: i32) -> Result<Self, String> {
        let path = native_dir()?.join(MODEL_FOLDER).join(file_name);
        if !path.is_file() {
            return Err(format!("ONNX model not found: {}", path.display()));
        }
        let ort = ort()?;
        let mut model = Self {
            ort,
            names: Vec::new(),
            buffers: Vec::new(),
            values: Vec::new(),
            input_count: 0,
            output_count: 0,
            session: null_mut(),
        };
        // SAFETY: every slot is called with its onnxruntime_c_api.h signature; out pointers are live locals.
        unsafe {
            let create_options: unsafe extern "system" fn(*mut Ptr) -> Status = ort.f(CREATE_SESSION_OPTIONS);
            let release_options: unsafe extern "system" fn(Ptr) = ort.f(RELEASE_SESSION_OPTIONS);
            let mut options = null_mut();
            ort.check(create_options(&mut options))?;
            let session = (|| {
                let set_level: unsafe extern "system" fn(Ptr, i32) -> Status = ort.f(SET_GRAPH_OPTIMIZATION_LEVEL);
                let set_intra: unsafe extern "system" fn(Ptr, i32) -> Status = ort.f(SET_INTRA_OP_NUM_THREADS);
                let set_inter: unsafe extern "system" fn(Ptr, i32) -> Status = ort.f(SET_INTER_OP_NUM_THREADS);
                let add_entry: unsafe extern "system" fn(Ptr, *const c_char, *const c_char) -> Status =
                    ort.f(ADD_SESSION_CONFIG_ENTRY);
                let create_session: unsafe extern "system" fn(Ptr, *const u16, Ptr, *mut Ptr) -> Status =
                    ort.f(CREATE_SESSION);
                ort.check(set_level(options, GRAPH_OPTIMIZATION_ALL))?;
                ort.check(set_intra(options, intra_op_threads))?;
                ort.check(set_inter(options, 1))?;
                // Worker threads sleep between the 10 ms frames instead of spinning on a core.
                ort.check(add_entry(options, c"session.intra_op.allow_spinning".as_ptr(), c"0".as_ptr()))?;
                // Denormals as zero: some models run several times slower on subnormal floats.
                ort.check(add_entry(options, c"session.set_denormal_as_zero".as_ptr(), c"1".as_ptr()))?;
                let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                let mut session = null_mut();
                ort.check(create_session(ort.env, wide.as_ptr(), options, &mut session))?;
                Ok::<Ptr, String>(session)
            })();
            release_options(options);
            model.session = session?;

            let input_count: unsafe extern "system" fn(Ptr, *mut usize) -> Status = ort.f(SESSION_GET_INPUT_COUNT);
            let output_count: unsafe extern "system" fn(Ptr, *mut usize) -> Status = ort.f(SESSION_GET_OUTPUT_COUNT);
            ort.check(input_count(model.session, &mut model.input_count))?;
            ort.check(output_count(model.session, &mut model.output_count))?;
            let count = model.input_count + model.output_count;

            let create_memory_info: unsafe extern "system" fn(i32, i32, *mut Ptr) -> Status =
                ort.f(CREATE_CPU_MEMORY_INFO);
            let release_memory_info: unsafe extern "system" fn(Ptr) = ort.f(RELEASE_MEMORY_INFO);
            let mut memory_info = null_mut();
            ort.check(create_memory_info(ARENA_ALLOCATOR, MEM_TYPE_DEFAULT, &mut memory_info))?;
            let bound = (|| {
                for i in 0..count {
                    let input = i < model.input_count;
                    let index = if input { i } else { i - model.input_count };
                    let get_name: unsafe extern "system" fn(Ptr, usize, Ptr, *mut *mut c_char) -> Status =
                        ort.f(if input { SESSION_GET_INPUT_NAME } else { SESSION_GET_OUTPUT_NAME });
                    let mut name = null_mut();
                    ort.check(get_name(model.session, index, ort.allocator, &mut name))?;
                    model.names.push(name);
                    model.bind_tensor(i, index, input, memory_info)?;
                }
                Ok::<(), String>(())
            })();
            release_memory_info(memory_info);
            bound?;
        }

        if model.input_count != model.output_count {
            return Err(format!("{file_name}: {} inputs but {} outputs.", model.input_count, model.output_count));
        }
        for i in 1..model.input_count {
            if model.buffers[i].len() != model.buffers[model.input_count + i].len() {
                return Err(format!("{file_name}: state {i} input and output sizes differ."));
            }
        }
        Ok(model)
    }

    /// Buffer bound to input tensor 0 (the signal); fill it before `run`.
    pub fn input(&mut self) -> &mut [f32] {
        &mut self.buffers[0]
    }

    /// Buffer bound to output tensor 0 (the signal); read it after `run`.
    pub fn output(&self) -> &[f32] {
        &self.buffers[self.input_count]
    }

    /// Current buffer of recurrent state input `index` (1..n); valid until the next `run`.
    pub fn state(&mut self, index: usize) -> &mut [f32] {
        &mut self.buffers[index]
    }

    /// Runs the model once, then makes the state outputs the next run's state inputs.
    pub fn run(&mut self) -> Result<(), String> {
        let n = self.input_count;
        // SAFETY: Run(session, run_options, input_names, inputs, input_len, output_names, output_names_len, outputs);
        // names and values hold input_count + output_count live entries, outputs preallocated on our buffers.
        unsafe {
            let run: unsafe extern "system" fn(Ptr, Ptr, *const *mut c_char, *const Ptr, usize, *const *mut c_char, usize, *mut Ptr) -> Status =
                self.ort.f(RUN);
            let names = self.names.as_ptr();
            let values = self.values.as_mut_ptr();
            self.ort.check(run(self.session, null_mut(), names, values, n, names.add(n), self.output_count, values.add(n)))?;
        }
        for i in 1..n {
            self.values.swap(i, n + i);
            self.buffers.swap(i, n + i);
        }
        Ok(())
    }

    /// Custom metadata value of the model, or None when the key is absent.
    pub fn metadata(&self, key: &str) -> Result<Option<String>, String> {
        let ort = self.ort;
        let key = CString::new(key).map_err(|_| "metadata key contains NUL".to_string())?;
        // SAFETY: slots called with their header signatures; the metadata is released and the value freed with the
        // allocator that made it.
        unsafe {
            let get_metadata: unsafe extern "system" fn(Ptr, *mut Ptr) -> Status = ort.f(SESSION_GET_MODEL_METADATA);
            let lookup: unsafe extern "system" fn(Ptr, Ptr, *const c_char, *mut *mut c_char) -> Status =
                ort.f(LOOKUP_CUSTOM_METADATA_MAP);
            let release_metadata: unsafe extern "system" fn(Ptr) = ort.f(RELEASE_MODEL_METADATA);
            let free: unsafe extern "system" fn(Ptr, *mut c_void) -> Status = ort.f(ALLOCATOR_FREE);
            let mut metadata = null_mut();
            ort.check(get_metadata(self.session, &mut metadata))?;
            let mut value = null_mut();
            let result = ort.check(lookup(metadata, ort.allocator, key.as_ptr(), &mut value)).map(|()| {
                if value.is_null() {
                    return None;
                }
                let text = CStr::from_ptr(value).to_string_lossy().into_owned();
                let _ = free(ort.allocator, value.cast());
                Some(text)
            });
            release_metadata(metadata);
            result
        }
    }

    /// Reads the tensor shape of slot i and creates its buffer and OrtValue.
    ///
    /// # Safety
    /// memory_info is a live CPU OrtMemoryInfo; the session is live.
    unsafe fn bind_tensor(&mut self, i: usize, index: usize, input: bool, memory_info: Ptr) -> Result<(), String> {
        let ort = self.ort;
        unsafe {
            let get_type_info: unsafe extern "system" fn(Ptr, usize, *mut Ptr) -> Status =
                ort.f(if input { SESSION_GET_INPUT_TYPE_INFO } else { SESSION_GET_OUTPUT_TYPE_INFO });
            let release_type_info: unsafe extern "system" fn(Ptr) = ort.f(RELEASE_TYPE_INFO);
            let mut type_info = null_mut();
            ort.check(get_type_info(self.session, index, &mut type_info))?;
            let result = (|| {
                let cast: unsafe extern "system" fn(Ptr, *mut Ptr) -> Status = ort.f(CAST_TYPE_INFO_TO_TENSOR_INFO);
                let element_type: unsafe extern "system" fn(Ptr, *mut i32) -> Status = ort.f(GET_TENSOR_ELEMENT_TYPE);
                let dimensions_count: unsafe extern "system" fn(Ptr, *mut usize) -> Status = ort.f(GET_DIMENSIONS_COUNT);
                let dimensions: unsafe extern "system" fn(Ptr, *mut i64, usize) -> Status = ort.f(GET_DIMENSIONS);
                let create_tensor: unsafe extern "system" fn(Ptr, *mut c_void, usize, *const i64, usize, i32, *mut Ptr) -> Status =
                    ort.f(CREATE_TENSOR_WITH_DATA);
                let mut tensor_info = null_mut();
                ort.check(cast(type_info, &mut tensor_info))?;
                if tensor_info.is_null() {
                    return Err(format!("ONNX tensor {i} is not a tensor."));
                }
                let mut kind = 0;
                ort.check(element_type(tensor_info, &mut kind))?;
                if kind != ELEMENT_FLOAT {
                    return Err(format!("ONNX tensor {i} is not float."));
                }
                let mut rank = 0;
                ort.check(dimensions_count(tensor_info, &mut rank))?;
                let mut shape = vec![0i64; rank];
                ort.check(dimensions(tensor_info, shape.as_mut_ptr(), rank))?;
                let mut length = 1usize;
                for d in shape.iter_mut().rev() {
                    if *d < 1 {
                        *d = 1;
                    }
                    length *= *d as usize;
                }
                let mut buffer = vec![0f32; length];
                let mut value = null_mut();
                ort.check(create_tensor(
                    memory_info,
                    buffer.as_mut_ptr().cast(),
                    length * size_of::<f32>(),
                    shape.as_ptr(),
                    rank,
                    ELEMENT_FLOAT,
                    &mut value,
                ))?;
                // The OrtValue points into buffer's heap block, which moving or swapping the Vec never relocates.
                self.buffers.push(buffer);
                self.values.push(value);
                Ok(())
            })();
            release_type_info(type_info);
            result
        }
    }
}

impl Drop for OnnxModel {
    fn drop(&mut self) {
        let ort = self.ort;
        // SAFETY: each value, name and the session were created by ONNX Runtime and are released once.
        unsafe {
            let release_value: unsafe extern "system" fn(Ptr) = ort.f(RELEASE_VALUE);
            let free: unsafe extern "system" fn(Ptr, *mut c_void) -> Status = ort.f(ALLOCATOR_FREE);
            let release_session: unsafe extern "system" fn(Ptr) = ort.f(RELEASE_SESSION);
            for &value in &self.values {
                if !value.is_null() {
                    release_value(value);
                }
            }
            for &name in &self.names {
                if !name.is_null() {
                    let _ = free(ort.allocator, name.cast());
                }
            }
            if !self.session.is_null() {
                release_session(self.session);
            }
        }
    }
}
