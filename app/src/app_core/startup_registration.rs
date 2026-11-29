//! "Start with Windows": a logon task of the user, "Near startup (<user SID>)" in the Task Scheduler root folder, runs
//! "<exe>" --startup as soon as the user signs in; Windows holds Run-key apps back for about a minute after the desktop.
//! It runs on battery, has no time limit and normal priority. Earlier versions used the HKCU Run value Near
//! ("<exe>" --startup, or the previous Near app's "<its exe>" --background): it is moved to the task at start, and an
//! entry turned off in Task Manager stays off.
use crate::app_core::log;
use std::{
    ffi::OsStr,
    io,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    sync::Mutex,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE},
        Security::{
            GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        System::{
            Registry::{
                HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_ANY, RegDeleteKeyValueW,
                RegGetValueW,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, w},
};

const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
// Task Manager's on/off for Run entries.
const APPROVED_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const VALUE_NAME: PCWSTR = w!("Near");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// One change at a time: the move at start and the user's switch can overlap.
static CHANGE: Mutex<()> = Mutex::new(());

fn process_path() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

/// The calling user's logon task, in the Task Scheduler root folder (a folder made by one user cannot take another
/// user's tasks). The uninstaller removes every "Near startup (*" task.
pub fn task_name() -> Option<String> {
    user_sid().map(|sid| format!("Near startup ({sid})"))
}

/// The user's logon task exists and starts this executable. Reads the task's file (about a millisecond), so it can
/// run on the UI thread; Windows lets a user read the tasks they registered.
pub fn is_enabled() -> bool {
    let path = process_path();
    !path.is_empty()
        && task_name()
            .and_then(|name| std::fs::read(tasks_folder().join(name)).ok())
            .and_then(|bytes| exec_command(&utf16_text(&bytes)))
            .is_some_and(|command| command.eq_ignore_ascii_case(&path))
}

/// Moves a Run value left by an earlier version, or by the previous Near app, to the logon task (pointed at this
/// executable; off when Task Manager had turned the entry off). A Run value of another copy is left alone. The move
/// runs on a thread of its own: schtasks takes about 0.1 s.
pub fn take_over_previous() {
    let Some(command) = read_value(RUN_KEY, VALUE_NAME).and_then(|(kind, data)| text_value(kind, &data)) else {
        return;
    };
    let path = process_path();
    let this_exe = !path.is_empty() && command.to_lowercase().contains(&path.to_lowercase());
    if !this_exe && !is_previous_app(&command) {
        return;
    }
    let spawned = std::thread::Builder::new().name("Near startup".into()).spawn(|| {
        let enabled =
            !read_value(APPROVED_KEY, VALUE_NAME).is_some_and(|(_, data)| turned_off_in_task_manager(&data));
        match set_enabled(enabled) {
            Ok(()) => log::info("startup", format!("Run entry moved to the logon task (start with Windows: {enabled})")),
            Err(e) => log::warn("startup", format!("Run entry not moved to the logon task: {e}")),
        }
    });
    if let Err(e) = spawned {
        log::warn("startup", format!("Run entry not moved: {e}"));
    }
}

fn is_previous_app(command: &str) -> bool {
    command.trim_end().ends_with(" --background")
}

/// Registers (or replaces) or deletes the calling user's logon task, then removes Near's Run value, which would start
/// a second copy a minute later. Blocking (schtasks).
pub fn set_enabled(enabled: bool) -> io::Result<()> {
    let _change = CHANGE.lock().unwrap_or_else(|e| e.into_inner());
    let sid = user_sid().ok_or_else(|| io::Error::other("the user's SID is unknown"))?;
    let name = format!("Near startup ({sid})");
    if enabled {
        let path = process_path();
        if path.is_empty() {
            return Err(io::Error::other("this app's path is unknown"));
        }
        register_task(&name, &task_xml(&path, &sid))?;
    } else if let Err(e) = schtasks(&["/Delete".as_ref(), "/TN".as_ref(), name.as_ref(), "/F".as_ref()]) {
        // schtasks fails on a task that is not there; only a task still there is a failure.
        if tasks_folder().join(&name).exists() {
            return Err(e);
        }
    }
    delete_value(RUN_KEY)?;
    delete_value(APPROVED_KEY)
}

fn register_task(name: &str, xml: &str) -> io::Result<()> {
    let file = std::env::temp_dir().join(format!("Near-startup-{}.xml", std::process::id()));
    // UTF-16 with a byte order mark, as the XML declares, so any path survives.
    let bytes: Vec<u8> = std::iter::once(0xFEFF).chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    std::fs::write(&file, bytes)?;
    let result = schtasks(&["/Create".as_ref(), "/XML".as_ref(), file.as_os_str(), "/TN".as_ref(), name.as_ref(), "/F".as_ref()]);
    let _ = std::fs::remove_file(&file);
    result
}

fn task_xml(path: &str, sid: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts Near when you sign in.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{}</Command><Arguments>--startup</Arguments></Exec></Actions>
</Task>
"#,
        escape_xml(path)
    )
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

// The program of the task's action, unescaped and without quotes.
fn exec_command(xml: &str) -> Option<String> {
    let start = xml.find("<Command>")? + "<Command>".len();
    let end = start + xml[start..].find("</Command>")?;
    let command = xml[start..end]
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    Some(command.trim().trim_matches('"').to_string())
}

fn utf16_text(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    String::from_utf16_lossy(units.strip_prefix(&[0xFEFF]).unwrap_or(&units))
}

fn system_folder() -> PathBuf {
    let mut system = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    PathBuf::from(String::from_utf16_lossy(&system[..length.min(system.len())]))
}

fn tasks_folder() -> PathBuf {
    system_folder().join("Tasks")
}

fn schtasks(args: &[&OsStr]) -> io::Result<()> {
    let output =
        Command::new(system_folder().join("schtasks.exe")).args(args).creation_flags(CREATE_NO_WINDOW).output()?;
    if output.status.success() {
        return Ok(());
    }
    // The message is in the console code page; good enough for the log.
    let message = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!("schtasks {}: {}", output.status, message.trim())))
}

// Task Manager writes 12 bytes: the first is even while the entry is on.
fn turned_off_in_task_manager(data: &[u8]) -> bool {
    data.first().is_some_and(|b| b & 1 != 0)
}

fn read_value(key: PCWSTR, name: PCWSTR) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    let flags = RRF_RT_ANY | RRF_NOEXPAND;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, key, name, flags, Some(&mut kind), None, Some(&mut size)) }.ok().ok()?;
    let mut data = vec![0u8; size as usize];
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key, name, flags, Some(&mut kind), Some(data.as_mut_ptr().cast()), Some(&mut size))
    }
    .ok()
    .ok()?;
    data.truncate(size as usize);
    Some((kind, data))
}

// A REG_SZ or REG_EXPAND_SZ (not expanded).
fn text_value(kind: REG_VALUE_TYPE, data: &[u8]) -> Option<String> {
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return None;
    }
    let text = utf16_text(data);
    Some(text.split('\0').next().unwrap_or_default().to_string())
}

fn delete_value(key: PCWSTR) -> io::Result<()> {
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, VALUE_NAME) } {
        e if e.is_ok() || e == ERROR_FILE_NOT_FOUND => Ok(()),
        e => Err(io::Error::from_raw_os_error(e.0 as i32)),
    }
}

fn user_sid() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        // u64 elements keep TOKEN_USER aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let read = GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), size, &mut size);
        let _ = CloseHandle(token);
        read.ok()?;
        let sid = (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid;
        let authority = (*GetSidIdentifierAuthority(sid)).Value;
        let count = *GetSidSubAuthorityCount(sid);
        let subs: Vec<u32> = (0..count as u32).map(|i| *GetSidSubAuthority(sid, i)).collect();
        Some(sid_text(authority, &subs))
    }
}

fn sid_text(authority: [u8; 6], subs: &[u32]) -> String {
    let value = authority.iter().fold(0u64, |v, &b| v << 8 | b as u64);
    let mut text = if value >> 32 == 0 { format!("S-1-{value}") } else { format!("S-1-0x{value:012X}") };
    for sub in subs {
        text.push_str(&format!("-{sub}"));
    }
    text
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

    #[test]
    fn the_task_starts_this_path_at_once_on_battery_with_no_time_limit() {
        let xml = task_xml(r"C:\Users\Ana & Bo\Near\Near.exe", "S-1-5-21-1-2-3-1001");
        assert!(xml.contains("<LogonTrigger><Enabled>true</Enabled><UserId>S-1-5-21-1-2-3-1001</UserId></LogonTrigger>"));
        assert!(!xml.contains("<Delay>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Priority>4</Priority>"));
        assert!(xml.contains("<Arguments>--startup</Arguments>"));
        assert_eq!(exec_command(&xml).as_deref(), Some(r"C:\Users\Ana & Bo\Near\Near.exe"));
        assert_eq!(exec_command(r#"<Exec><Command>"C:\Near\Near.exe"</Command>"#).as_deref(), Some(r"C:\Near\Near.exe"));
        assert_eq!(exec_command("<Task/>"), None);
    }

    #[test]
    fn task_files_and_run_values_are_read_as_utf16() {
        let xml = "<Command>C:\\A\u{f1}o\\Near.exe</Command>";
        let bytes: Vec<u8> = [0xFEFF].into_iter().chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
        assert_eq!(exec_command(&utf16_text(&bytes)).as_deref(), Some("C:\\A\u{f1}o\\Near.exe"));
        let value: Vec<u8> = "\"C:\\Near\\Near.exe\" --startup\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(text_value(REG_SZ, &value).as_deref(), Some("\"C:\\Near\\Near.exe\" --startup"));
        assert_eq!(text_value(REG_VALUE_TYPE(3), &value), None);
    }

    #[test]
    fn task_manager_off_is_an_odd_first_byte() {
        assert!(!turned_off_in_task_manager(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!turned_off_in_task_manager(&[6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(turned_off_in_task_manager(&[3, 0, 0, 0, 0x10, 0x20, 0, 0, 0, 0, 0, 0]));
        assert!(!turned_off_in_task_manager(&[]));
    }

    #[test]
    fn sids_are_written_like_windows_does() {
        assert_eq!(sid_text([0, 0, 0, 0, 0, 5], &[21, 512745920, 3705146297, 2290677700, 1001]), "S-1-5-21-512745920-3705146297-2290677700-1001");
        assert_eq!(sid_text([1, 0, 0, 0, 0, 0], &[1]), "S-1-0x010000000000-1");
        // This process's user, as `whoami /user` shows it.
        assert!(user_sid().is_some_and(|s| s.starts_with("S-1-5-")));
    }
}
