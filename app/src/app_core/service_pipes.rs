//! Client side of the Near service pipes: local, message mode, integers little-endian.
use crate::app_core::log;
use std::{
    io,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_OPERATION_ABORTED,
            ERROR_PIPE_NOT_CONNECTED, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, OPEN_EXISTING, ReadFile, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{GetNamedPipeServerProcessId, PIPE_READMODE_MESSAGE, SetNamedPipeHandleState, WaitNamedPipeW},
            Services::{
                CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
                SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
            },
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject},
        },
    },
    core::{HSTRING, PCWSTR, w},
};

pub const AAP_PIPE: &str = "Near.Aap";
pub const MIC_PIPE: &str = "Near.Mic";
pub const SERVICE_PIPE: &str = "Near.Service";

// Message kinds (first byte).
pub const AAP_PACKET: u8 = 0x00;
pub const AAP_ENDED: u8 = 0x01;
const AAP_OPEN_REPLY: u8 = 0x02;
pub const AAP_CALL_AUDIO: u8 = 0x03;
// HD voice on the AAP pipe: link state and uplink data in; link start/stop, downlink data and silence out.
pub const VOICE_STATE: u8 = 0x04;
pub const VOICE_DATA: u8 = 0x05;
pub const VOICE_CONTROL: u8 = 0xF1;
pub const VOICE_DOWNLINK: u8 = 0xF2;
pub const VOICE_SILENCE: u8 = 0xF3;
pub const MIC_DEVICE: u8 = 0x10;
// Flags of 0x10: the name came from the AirPods; the mic carries HD voice (named "HD" instead of "A2DP").
pub const MIC_NAME_REPORTED: u8 = 1;
pub const MIC_HD_VOICE: u8 = 2;
pub const MIC_PCM: u8 = 0x11;
pub const MIC_CAPTURE: u8 = 0x12;
pub const SERVICE_STATE_MESSAGE: u8 = 0x20;
pub const SERVICE_RETRY_MESSAGE: u8 = 0x21;
// 0x22-0x25 are reserved (an updater in the service; the app checks for updates itself).
pub const APP_STARTED_MESSAGE: u8 = 0x26;
pub const SET_HD_VOICE_MESSAGE: u8 = 0x27;

const ERROR_SUCCESS: i32 = 0;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_INVALID_DATA: i32 = 13;
const ERROR_BROKEN_PIPE_CODE: i32 = 109;
const ERROR_SEM_TIMEOUT: i32 = 121;
const ERROR_PIPE_BUSY: i32 = 231;
// Read/write data and attributes plus SYNCHRONIZE: exactly what the pipe ACL grants interactive users.
// GENERIC_WRITE would also request FILE_APPEND_DATA (create pipe instances) and be denied.
const PIPE_ACCESS: u32 = 0x00100183;
// The pipe server may only identify this user, never impersonate them, in case another process owns the name.
const FILE_FLAG_OVERLAPPED: u32 = 0x40000000 | 0x00100000 /* SECURITY_SQOS_PRESENT */ | 0x00010000 /* SECURITY_IDENTIFICATION */;
const BUSY_WAIT_MS: u32 = 2000;
// The service replies within 10 s; this only guards against a stuck service.
const AAP_REPLY_TIMEOUT: Duration = Duration::from_secs(15);
// The service reads the hello at once; a service that stops reading must not hold the attach.
const AAP_HELLO_TIMEOUT: Duration = Duration::from_secs(2);
// How often a pending operation checks a caller's cancel flag.
const CANCEL_POLL_MS: u32 = 20;

/// An open service pipe: overlapped, message mode, shared by a read loop
/// and writers. `abort` ends every pending and later operation; `dispose` also closes the handle.
pub struct NamedPipeClientStream {
    // Raw HANDLE, 0 once disposed. Operations hold the read lock; dispose takes the write lock to close it.
    handle: RwLock<isize>,
    // Manual-reset event set by abort and dispose.
    abort: isize,
}

impl NamedPipeClientStream {
    fn new(handle: HANDLE) -> windows::core::Result<Self> {
        let abort = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?;
        Ok(Self { handle: RwLock::new(handle.0 as isize), abort: abort.0 as isize })
    }

    /// One message (or the first `buf.len()` bytes of it); Ok(0) when the service closed the pipe.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.io(Op::Read(buf), None, None)
    }

    /// `read` that fails with `ErrorKind::TimedOut` after `timeout`.
    pub fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        self.io(Op::Read(buf), Some(timeout), None)
    }

    /// Writes one message.
    pub fn write(&self, message: &[u8]) -> io::Result<()> {
        self.io(Op::Write(message), None, None).map(|_| ())
    }

    /// `write` that is cancelled (CancelIoEx, then its completion awaited, so no buffer outlives it) after `timeout`
    /// (`ErrorKind::TimedOut`) or once `cancelled` returns true (`ErrorKind::Interrupted`).
    pub fn write_cancellable(&self, message: &[u8], timeout: Duration, cancelled: &dyn Fn() -> bool) -> io::Result<()> {
        self.io(Op::Write(message), Some(timeout), Some(cancelled)).map(|_| ())
    }

    /// Ends every pending and later read and write with ERROR_OPERATION_ABORTED; the handle stays open.
    pub fn abort(&self) {
        unsafe {
            let _ = SetEvent(HANDLE(self.abort as *mut _));
        }
    }

    /// Aborts, waits for pending operations to return, then closes the pipe. Idempotent.
    pub fn dispose(&self) {
        self.abort();
        let mut handle = self.handle.write().unwrap_or_else(|e| e.into_inner());
        if *handle != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(*handle as *mut _));
            }
            *handle = 0;
        }
    }

    fn io(&self, op: Op<'_>, timeout: Option<Duration>, cancelled: Option<&dyn Fn() -> bool>) -> io::Result<usize> {
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let abort = HANDLE(self.abort as *mut _);
        if *guard == 0 || unsafe { WaitForSingleObject(abort, 0) } == WAIT_OBJECT_0 {
            return Err(aborted());
        }
        let handle = HANDLE(*guard as *mut _);
        // One completion event per thread, reused: each thread runs one operation at a time, and ReadFile and
        // WriteFile reset it when they start.
        let event = IO_EVENT.with(|event| match event.get() {
            Some(event) => Ok(event.0),
            None => {
                let created = OwnedHandle(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(to_io)?);
                let handle = created.0;
                let _ = event.set(created);
                Ok::<_, io::Error>(handle)
            }
        })?;
        let event = BorrowedEvent(event);
        let mut ov = OVERLAPPED { hEvent: event.0, ..Default::default() };
        let reading = matches!(op, Op::Read(_));
        let started = unsafe {
            match op {
                Op::Read(buf) => ReadFile(handle, Some(buf), None, Some(&mut ov)),
                Op::Write(data) => WriteFile(handle, Some(data), None, Some(&mut ov)),
            }
        };
        if let Err(e) = started {
            let code = code(&e);
            if code != ERROR_IO_PENDING.0 && code != ERROR_MORE_DATA.0 {
                return finish(code, reading);
            }
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut stop = None;
        loop {
            let mut wait = deadline.map_or(INFINITE, |d| {
                (d.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128 - 1) as u32).max(1)
            });
            if cancelled.is_some() {
                wait = wait.min(CANCEL_POLL_MS);
            }
            let result = unsafe { WaitForMultipleObjects(&[event.0, abort], false, wait) };
            if result == WAIT_OBJECT_0 {
                break;
            }
            if result.0 == WAIT_OBJECT_0.0 + 1 {
                stop = Some(aborted());
                break;
            }
            if result == WAIT_FAILED {
                stop = Some(io::Error::last_os_error());
                break;
            }
            if cancelled.is_some_and(|c| c()) {
                stop = Some(io::Error::new(io::ErrorKind::Interrupted, "operation cancelled"));
                break;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                stop = Some(io::Error::new(io::ErrorKind::TimedOut, "operation timed out"));
                break;
            }
        }
        if stop.is_some() {
            unsafe {
                let _ = CancelIoEx(handle, Some(&ov));
            }
        }
        let mut count = 0u32;
        match unsafe { GetOverlappedResult(handle, &ov, &mut count, true) } {
            // Completed before the cancel took effect.
            Ok(()) => Ok(count as usize),
            Err(e) if reading && code(&e) == ERROR_MORE_DATA.0 => Ok(count as usize),
            Err(e) => match stop {
                Some(stop) => Err(stop),
                None => finish(code(&e), reading),
            },
        }
    }
}

impl Drop for NamedPipeClientStream {
    fn drop(&mut self) {
        self.dispose();
        unsafe {
            let _ = CloseHandle(HANDLE(self.abort as *mut _));
        }
    }
}

enum Op<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

thread_local! {
    static IO_EVENT: std::cell::OnceCell<OwnedHandle> = const { std::cell::OnceCell::new() };
}

#[derive(Clone, Copy)]
struct BorrowedEvent(HANDLE);

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// A read on a pipe the service closed returns 0 (end of stream).
fn finish(code: u32, reading: bool) -> io::Result<usize> {
    if reading && (code == ERROR_BROKEN_PIPE.0 || code == ERROR_PIPE_NOT_CONNECTED.0) {
        return Ok(0);
    }
    Err(io::Error::from_raw_os_error(code as i32))
}

fn aborted() -> io::Error {
    io::Error::from_raw_os_error(ERROR_OPERATION_ABORTED.0 as i32)
}

fn code(e: &windows::core::Error) -> u32 {
    e.code().0 as u32 & 0xFFFF
}

fn to_io(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(code(&e) as i32)
}

/// The HRESULT form of an I/O error, for logs ("0x800700E8").
pub fn hresult(e: &io::Error) -> u32 {
    match e.raw_os_error() {
        Some(code) if code != 0 => 0x8007_0000 | (code as u32 & 0xFFFF),
        // COR_E_IO.
        _ => 0x8013_1620,
    }
}

/// Opens the pipe in message mode; None with the Win32 error (2 = no such pipe, 231 = busy after 2 s).
pub fn connect(name: &str) -> (Option<Arc<NamedPipeClientStream>>, i32) {
    let path = HSTRING::from(format!(r"\\.\pipe\{name}"));
    let open = || unsafe {
        CreateFileW(
            &path,
            PIPE_ACCESS,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED),
            None,
        )
    };
    let mut handle = open();
    let mut error = handle.as_ref().map_or_else(|e| code(e) as i32, |_| ERROR_SUCCESS);
    if error == ERROR_PIPE_BUSY && unsafe { WaitNamedPipeW(&path, BUSY_WAIT_MS) }.as_bool() {
        handle = open();
        error = handle.as_ref().map_or_else(|e| code(e) as i32, |_| ERROR_SUCCESS);
    }
    let Ok(handle) = handle else {
        return (None, error);
    };
    if !from_service(handle) {
        log::warn("pipe", format!("{name}: the pipe is not the Near service's"));
        error = ERROR_ACCESS_DENIED;
    } else if let Err(e) = unsafe { SetNamedPipeHandleState(handle, Some(&PIPE_READMODE_MESSAGE), None, None) } {
        error = code(&e) as i32;
    }
    let pipe = match error {
        ERROR_SUCCESS => NamedPipeClientStream::new(handle).map_err(|e| code(&e) as i32),
        _ => Err(error),
    };
    match pipe {
        Ok(pipe) => (Some(Arc::new(pipe)), ERROR_SUCCESS),
        Err(error) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            (None, error)
        }
    }
}

/// Opens an AAP channel to `address` without paging. None with the error: 1167 no ACL link, 170 open by another
/// client, 1225 refused by the AirPods, 121 no answer, else a pipe error.
pub fn open_aap(address: u64) -> (Option<Arc<NamedPipeClientStream>>, i32) {
    let (pipe, error) = connect(AAP_PIPE);
    let Some(pipe) = pipe else {
        return (None, error);
    };
    let mut hello = [0u8; 10];
    hello[0] = b'A';
    hello[1] = b'P';
    hello[2..].copy_from_slice(&address.to_le_bytes());
    let mut reply = [0u8; 16];
    let sent = pipe.io(Op::Write(&hello), Some(AAP_HELLO_TIMEOUT), None);
    let error = match sent.and_then(|_| pipe.read_timeout(&mut reply, AAP_REPLY_TIMEOUT)) {
        Ok(0) => ERROR_BROKEN_PIPE_CODE,
        Ok(5) if reply[0] == AAP_OPEN_REPLY => i32::from_le_bytes([reply[1], reply[2], reply[3], reply[4]]),
        Ok(_) => ERROR_INVALID_DATA,
        Err(e) if e.kind() == io::ErrorKind::TimedOut => ERROR_SEM_TIMEOUT,
        Err(e) => (hresult(&e) & 0xFFFF) as i32,
    };
    if error == ERROR_SUCCESS {
        return (Some(pipe), ERROR_SUCCESS);
    }
    pipe.dispose();
    (None, error)
}

// Rejects pipes squatted by another process under the service's name.
fn from_service(pipe: HANDLE) -> bool {
    let mut server = 0u32;
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut server) }.is_err() {
        return false;
    }
    let Ok(scm) = (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }) else {
        return false;
    };
    let result = match unsafe { OpenServiceW(scm, w!("NearService"), SERVICE_QUERY_STATUS) } {
        Ok(service) => {
            let mut status = SERVICE_STATUS_PROCESS::default();
            let mut needed = 0u32;
            let buffer = unsafe {
                std::slice::from_raw_parts_mut(
                    &mut status as *mut SERVICE_STATUS_PROCESS as *mut u8,
                    size_of::<SERVICE_STATUS_PROCESS>(),
                )
            };
            let ok = unsafe { QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(buffer), &mut needed) }.is_ok()
                && status.dwProcessId == server;
            unsafe {
                let _ = CloseServiceHandle(service);
            }
            ok
        }
        Err(_) => false,
    };
    unsafe {
        let _ = CloseServiceHandle(scm);
    }
    result
}
