//! `Near.exe --quit` (setup and uninstaller): every Near of the Windows session closes cleanly, through a named event
//! the running instances wait on.
use std::{
    mem::size_of,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Security::*,
        System::{RemoteDesktop::*, Threading::*},
    },
    core::{PCWSTR, w},
};

/// Per session (Local\), not per user: an uninstaller elevated with another admin account in the same session must
/// reach it too.
const NAME: PCWSTR = w!("Local\\Near.App.Quit");
const WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);
const SYNCHRONIZE: u32 = 0x0010_0000;
const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
const MAX_SID_SIZE: usize = 68;

/// The running instance's manual-reset event. Its user, Administrators and SYSTEM may set and wait on it; nobody else.
pub fn create() -> windows::core::Result<HANDLE> {
    let access = EVENT_MODIFY_STATE.0 | SYNCHRONIZE;
    unsafe {
        let user = token_user()?;
        let user_sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut admins = [0u8; MAX_SID_SIZE];
        let mut system = [0u8; MAX_SID_SIZE];
        for (kind, sid) in [(WinBuiltinAdministratorsSid, &mut admins), (WinLocalSystemSid, &mut system)] {
            let mut size = MAX_SID_SIZE as u32;
            CreateWellKnownSid(kind, None, Some(PSID(sid.as_mut_ptr().cast())), &mut size)?;
        }
        let sids = [user_sid, PSID(admins.as_mut_ptr().cast()), PSID(system.as_mut_ptr().cast())];
        let ace = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
        let size = size_of::<ACL>() + sids.iter().map(|&sid| ace + GetLengthSid(sid) as usize).sum::<usize>();
        // u32s: an ACL must be DWORD aligned.
        let mut acl = vec![0u32; size.div_ceil(4)];
        let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
        InitializeAcl(acl_ptr, (acl.len() * 4) as u32, ACL_REVISION)?;
        for sid in sids {
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, access, sid)?;
        }
        let mut descriptor: SECURITY_DESCRIPTOR = std::mem::zeroed();
        let descriptor_ptr = PSECURITY_DESCRIPTOR((&raw mut descriptor).cast());
        InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION)?;
        SetSecurityDescriptorDacl(descriptor_ptr, true, Some(acl_ptr), false)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor_ptr.0,
            bInheritHandle: false.into(),
        };
        CreateEventExW(Some(&attributes), NAME, CREATE_EVENT_MANUAL_RESET, access)
    }
}

/// The caller's TOKEN_USER, in u64s for its alignment.
fn token_user() -> windows::core::Result<Vec<u64>> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut length = 0u32;
        // Fails with ERROR_INSUFFICIENT_BUFFER and gives the size.
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut length);
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        let result =
            GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), (buffer.len() * 8) as u32, &mut length);
        let _ = CloseHandle(token);
        result.map(|()| buffer)
    }
}

/// Sets the event and waits up to WAIT for every other Near.exe of this session to end: 0 when none is left, else 1.
/// Never starts the app.
pub fn quit_running() -> i32 {
    unsafe {
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, NAME) {
            let _ = SetEvent(event);
            let deadline = Instant::now() + WAIT;
            while others_running() && Instant::now() < deadline {
                std::thread::sleep(POLL);
            }
            // A Near started later must not quit at once.
            let _ = ResetEvent(event);
            let _ = CloseHandle(event);
        }
    }
    i32::from(others_running())
}

/// Another process of this session runs this exe's name (an older Near without the event counts too). True when
/// that cannot be told.
fn others_running() -> bool {
    let Some(name) = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    else {
        return true;
    };
    let me = std::process::id();
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(me, &mut session).is_err() {
            return true;
        }
        let mut info: *mut WTS_PROCESS_INFOW = std::ptr::null_mut();
        let mut count = 0;
        if WTSEnumerateProcessesW(None, 0, 1, &mut info, &mut count).is_err() {
            return true;
        }
        let found = std::slice::from_raw_parts(info, count as usize).iter().any(|p| {
            p.SessionId == session
                && p.ProcessId != me
                && p.pProcessName.to_string().is_ok_and(|n| n.eq_ignore_ascii_case(&name))
        });
        WTSFreeMemory(info.cast());
        found
    }
}
