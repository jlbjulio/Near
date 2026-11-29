//! Starts a program as the user signed in to a session (the service runs as LocalSystem in session 0).
// Not called yet: it reopens the app after an update, and Near's service has no updater.
#![allow(dead_code)]
use std::{ffi::c_void, path::Path};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::WTSQueryUserToken,
            Threading::{CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW},
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

use crate::{engine::win32_code, log};

pub fn start(session: u32, exe: &str) {
    let mut token = HANDLE::default();
    if let Err(e) = unsafe { WTSQueryUserToken(session, &mut token) } {
        log::warn(
            "update",
            format!("no signed-in user in session {session} (Win32 error {}); app not reopened", win32_code(&e)),
        );
        return;
    }
    let mut env: *mut c_void = std::ptr::null_mut();
    unsafe {
        let _ = CreateEnvironmentBlock(&mut env, Some(token), false);
    }
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain([0]).collect();
    let mut cmd: Vec<u16> = format!("\"{exe}\"").encode_utf16().chain([0]).collect();
    let dir = Path::new(exe).parent().map(|d| HSTRING::from(d.as_os_str()));
    let si = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessAsUserW(
            Some(token),
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            (!env.is_null()).then_some(env as *const c_void),
            dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            &si,
            &mut pi,
        )
    };
    match created {
        Ok(()) => {
            unsafe {
                let _ = CloseHandle(pi.hProcess);
                let _ = CloseHandle(pi.hThread);
            }
            log::info("update", format!("app reopened in session {session}"));
        }
        Err(e) => log::warn("update", format!("app not reopened in session {session}: Win32 error {}", win32_code(&e))),
    }
    unsafe {
        if !env.is_null() {
            let _ = DestroyEnvironmentBlock(env);
        }
        let _ = CloseHandle(token);
    }
}
