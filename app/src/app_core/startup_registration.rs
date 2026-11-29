//! "Start with Windows": HKCU Run value Near = "<exe>" --startup. The previous Near app used the same value with
//! "<its exe>" --background; that entry is taken over at start, so the choice to start with Windows carries over.
use std::io;
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
            REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
            RegSetValueExW,
        },
    },
    core::w,
};

const RUN_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const VALUE_NAME: windows::core::PCWSTR = w!("Near");

fn process_path() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

fn to_io(error: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(error.0 as i32)
}

pub fn is_enabled() -> bool {
    let mut key = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_READ, &mut key) }.is_err() {
        return false;
    }
    let command = read_string(key);
    unsafe {
        let _ = RegCloseKey(key);
    }
    // A REG_SZ or REG_EXPAND_SZ (not expanded) value naming this executable.
    let path = process_path();
    !path.is_empty() && command.is_some_and(|command| command.to_lowercase().contains(&path.to_lowercase()))
}

/// Points the previous app's startup entry at this executable, also when the new app replaced it in the same folder
/// (its "--background" would open the window at sign-in). Its absence or this app's own entry is left alone.
pub fn take_over_previous() {
    let mut key = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_READ, &mut key) }.is_err() {
        return;
    }
    let command = read_string(key);
    unsafe {
        let _ = RegCloseKey(key);
    }
    if command.is_some_and(|c| is_previous_app(&c)) {
        match set_enabled(true) {
            Ok(()) => crate::app_core::log::info("startup", "the previous app's startup entry now starts this app"),
            Err(e) => crate::app_core::log::warn("startup", format!("previous startup entry not taken over: {e}")),
        }
    }
}

fn is_previous_app(command: &str) -> bool {
    command.trim_end().ends_with(" --background")
}

fn read_string(key: HKEY) -> Option<String> {
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    if unsafe { RegQueryValueExW(key, VALUE_NAME, None, Some(&mut kind), None, Some(&mut size)) }.is_err() {
        return None;
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return None;
    }
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
    if unsafe {
        RegQueryValueExW(key, VALUE_NAME, None, Some(&mut kind), Some(buffer.as_mut_ptr().cast()), Some(&mut size))
    }
    .is_err()
    {
        return None;
    }
    buffer.truncate(size as usize / 2);
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    if enabled && process_path().is_empty() {
        return Err(io::Error::other("this app's path is unknown"));
    }
    let mut key = HKEY::default();
    let result = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if result.is_err() {
        return Err(to_io(result));
    }
    let result = if enabled {
        let command: Vec<u16> =
            format!("\"{}\" --startup", process_path()).encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = unsafe { std::slice::from_raw_parts(command.as_ptr().cast::<u8>(), command.len() * 2) };
        unsafe { RegSetValueExW(key, VALUE_NAME, None, REG_SZ, Some(bytes)) }
    } else {
        match unsafe { RegDeleteValueW(key, VALUE_NAME) } {
            ERROR_FILE_NOT_FOUND => WIN32_ERROR(0),
            other => other,
        }
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if result.is_err() { Err(to_io(result)) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_previous_apps_entry_is_taken_over() {
        assert!(is_previous_app(r#""C:\Users\me\Downloads\Near\Near.exe" --background"#));
        // The new app replaced the old one in the same folder: still the old entry.
        assert!(is_previous_app(r#""C:\Program Files\Near\Near.exe" --background"#));
        assert!(!is_previous_app(r#""C:\Program Files\Near\Near.exe" --startup"#));
        assert!(!is_previous_app(r#""C:\Tools\Other.exe""#));
    }
}
