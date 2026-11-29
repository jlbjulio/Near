//! Native DLL loading and the near_native.dll entry point the mic stages use.
//! Every DLL is loaded by full path from the native folder (the exe's directory; its own dependencies resolve from
//! there and the system directories, never a bare name search) and stays loaded for the life of the process.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
};
use windows::core::{PCSTR, PCWSTR};

/// Folder holding the native DLLs, DeepFilterNet3_onnx.tar.gz and `models\`: the exe's directory.
#[cfg(not(test))]
pub fn native_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("exe path: {e}"))?;
    exe.parent().map(PathBuf::from).ok_or_else(|| format!("exe path has no folder: {}", exe.display()))
}

/// Tests run from target\release\deps: the DLLs and models are in target\release.
#[cfg(test)]
pub fn native_dir() -> Result<PathBuf, String> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    Ok(manifest.parent().ok_or("voice crate has no parent folder")?.join("target").join("release"))
}

/// A loaded DLL (its HMODULE as an integer, so the handle can be shared across threads).
#[derive(Clone, Copy)]
pub struct Library(usize);

/// Loads `file` from the native folder once per process (later calls return the same module). A failed load is not
/// cached, so the next stage creation tries again.
pub fn library(file: &'static str) -> Result<Library, String> {
    static LOADED: OnceLock<Mutex<HashMap<&'static str, usize>>> = OnceLock::new();
    let mut loaded = LOADED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&module) = loaded.get(file) {
        return Ok(Library(module));
    }
    let path = native_dir()?.join(file);
    let wide: Vec<u16> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();
    // SAFETY: wide is a NUL-terminated absolute path that outlives the call.
    let module = unsafe {
        LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)
    }
    .map_err(|e| format!("{} could not be loaded: {e}", path.display()))?;
    loaded.insert(file, module.0 as usize);
    Ok(Library(module.0 as usize))
}

impl Library {
    /// Address of export `name`, cast to the function pointer type `F` (which must match the export's signature).
    ///
    /// # Safety
    /// `F` must be an `extern "C"`/`extern "system"` function pointer type with the export's exact signature.
    pub unsafe fn get<F: Copy>(self, name: &str) -> Result<F, String> {
        const { assert!(size_of::<F>() == size_of::<usize>()) };
        let symbol = CString::new(name).map_err(|_| format!("bad export name {name}"))?;
        // SAFETY: the module stays loaded for the process; symbol is NUL-terminated.
        let address = unsafe {
            GetProcAddress(windows::Win32::Foundation::HMODULE(self.0 as *mut _), PCSTR(symbol.as_ptr().cast()))
        };
        match address {
            // SAFETY: the caller guarantees F is the export's function pointer type.
            Some(f) => Ok(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, F>(&f) }),
            None => Err(format!("entry point {name} not found")),
        }
    }
}

/// Resolves every export of a DLL's binding table once per process (success only is cached).
pub fn bind<T: 'static>(cell: &'static OnceLock<T>, load: impl FnOnce() -> Result<T, String>) -> Result<&'static T, String> {
    if let Some(api) = cell.get() {
        return Ok(api);
    }
    let api = load()?;
    Ok(cell.get_or_init(|| api))
}

/// Turns on flush-to-zero and denormals-are-zero (MXCSR | 0x8040) on the calling thread: subnormals in the models'
/// states take the slow path. Call it once on the thread that runs the stages (a thread of the mic's alone, so
/// FTZ/DAZ can stay on).
pub fn set_ftz_daz() -> Result<(), String> {
    type SetFtzDaz = unsafe extern "system" fn();
    static API: OnceLock<SetFtzDaz> = OnceLock::new();
    // SAFETY: the export is `void __stdcall wpn_fp_set_ftz_daz(void)`.
    let f = bind(&API, || unsafe { library("near_native.dll")?.get::<SetFtzDaz>("wpn_fp_set_ftz_daz") })?;
    // SAFETY: no arguments; only changes this thread's MXCSR.
    unsafe { f() };
    Ok(())
}
