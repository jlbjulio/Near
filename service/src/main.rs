//! Near's Bluetooth service. The Windows service when run without arguments, otherwise a command for Setup or the
//! SCM's recovery (see `usage`).
#![allow(unsafe_op_in_unsafe_fn)]
mod bluetooth_registry;
mod engine;
mod hands_free_ag;
mod hci_proxy;
mod hci_proxy_avdtp;
mod hci_proxy_voice;
mod jitter;
mod log;
mod mic_device;
mod pipes;
mod protocol;
mod radio_driver;
mod radio_link;
mod rfcomm;
mod session_launcher;
mod urb;
mod usb_ip;
mod win_usb;

use std::{
    ffi::c_void,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicIsize, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Media::timeBeginPeriod,
        System::Services::{
            CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
            RegisterServiceCtrlHandlerExW, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_ACCEPT_POWEREVENT,
            SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_POWEREVENT,
            SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
            SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP,
            SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
            StartServiceCtrlDispatcherW, StartServiceW,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

use crate::{engine::Engine, radio_driver::STATE_KEY, usb_ip::UsbIpServer};

const SERVICE_NAME: &str = "NearService";
const PBT_APMSUSPEND: u32 = 4;
const PBT_APMRESUMESUSPEND: u32 = 7;
const PBT_APMRESUMEAUTOMATIC: u32 = 18;
const NO_ERROR: u32 = 0;
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    // Release builds abort on panic: the hook's log line is the only trace of it.
    std::panic::set_hook(Box::new(log::panic));
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let code = match args.first().map(String::as_str) {
        Some("--install") => install(!args.iter().any(|a| a == "--no-start")),
        Some("--stop") => stop(true),
        Some("--uninstall") => uninstall(),
        Some("--restore-native") => (!Engine::restore_native()) as i32,
        Some("--replug") => match radio_driver::find().0 {
            Some(radio) if radio_driver::cycle_port(&radio) => 0,
            _ => 1,
        },
        Some("--guard") => guard(),
        Some("--status") => status(),
        None => run_service(),
        Some(_) => usage(),
    };
    // The log writes in the background: let it finish before the process ends.
    log::flush();
    std::process::exit(code);
}

fn guard() -> i32 {
    log::warn("guard", "the service keeps failing: giving the adapter back to Windows");
    Engine::set_guard_tripped(true);
    let restored = Engine::restore_native();
    // Start the service again: it stays native and serves the app's status pipe, so the app can show it and retry.
    if let Err(e) = open_service(SERVICE_START).and_then(|s| start_service(&s)) {
        log::warn("guard", format!("service not started: {e}"));
    }
    if restored { 0 } else { 1 }
}

fn run_service() -> i32 {
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(w!("NearService").as_ptr() as *mut _), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    if let Err(e) = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        eprintln!("{SERVICE_NAME} runs as a Windows service; install it with --install ({e})");
    }
    0
}

fn usage() -> i32 {
    eprintln!("usage: NearService.exe [--install | --stop | --uninstall | --restore-native | --replug | --guard | --status]");
    2
}

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);

fn set_status(state: SERVICE_STATUS_CURRENT_STATE, wait_hint: u32) {
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if pending { 0 } else { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_POWEREVENT },
        dwWin32ExitCode: NO_ERROR,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: if pending { CHECKPOINT.fetch_add(1, Ordering::SeqCst) + 1 } else { 0 },
        dwWaitHint: wait_hint,
    };
    let handle = SERVICE_STATUS_HANDLE(STATUS_HANDLE.load(Ordering::SeqCst) as *mut c_void);
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let handle = match RegisterServiceCtrlHandlerExW(w!("NearService"), Some(control_handler), None) {
        Ok(handle) => handle,
        Err(e) => {
            log::error("service", "control handler not registered", &e);
            return;
        }
    };
    STATUS_HANDLE.store(handle.0 as isize, Ordering::SeqCst);
    set_status(SERVICE_START_PENDING, 0);
    // 1 ms timer resolution for the mic's 1 ms isochronous pacing.
    timeBeginPeriod(1);
    log::info("service", format!("start, version {}", env!("CARGO_PKG_VERSION")));
    let engine = Engine::new();
    let _ = ENGINE.set(engine.clone());
    engine.start();
    set_status(SERVICE_RUNNING, 0);
}

unsafe extern "system" fn control_handler(control: u32, event_type: u32, _data: *mut c_void, _context: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP => {
            // Off the handler thread, which must answer the SCM at once.
            thread::spawn(|| {
                log::info("service", "stop");
                set_status(SERVICE_STOP_PENDING, 30000);
                if let Some(engine) = ENGINE.get() {
                    engine.stop(!Engine::keep_adapter_on_stop());
                }
                set_status(SERVICE_STOPPED, 0);
            });
            NO_ERROR
        }
        SERVICE_CONTROL_SHUTDOWN => {
            log::info("service", "shutdown");
            if let Some(engine) = ENGINE.get() {
                engine.stop(false);
            }
            set_status(SERVICE_STOPPED, 0);
            NO_ERROR
        }
        SERVICE_CONTROL_POWEREVENT => {
            log::info("service", format!("power: {}", power_status_name(event_type)));
            match event_type {
                PBT_APMSUSPEND => {
                    if let Some(engine) = ENGINE.get() {
                        engine.on_suspend();
                    }
                }
                PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC => {
                    if let Some(engine) = ENGINE.get() {
                        engine.on_resume();
                    }
                }
                _ => {}
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

// The power events' names, as the log shows them.
fn power_status_name(event: u32) -> String {
    match event {
        0 => "QuerySuspend",
        2 => "QuerySuspendFailed",
        4 => "Suspend",
        6 => "ResumeCritical",
        7 => "ResumeSuspend",
        9 => "BatteryLow",
        10 => "PowerStatusChange",
        11 => "OemEvent",
        18 => "ResumeAutomatic",
        _ => return event.to_string(),
    }
    .to_string()
}

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

/// The service with `access`; Err when it is not installed or not accessible.
fn open_service(access: u32) -> windows::core::Result<ScHandle> {
    unsafe {
        let manager = ScHandle(OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)?);
        Ok(ScHandle(OpenServiceW(manager.0, &HSTRING::from(SERVICE_NAME), access)?))
    }
}

fn query(service: &ScHandle) -> windows::core::Result<SERVICE_STATUS_CURRENT_STATE> {
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service.0, &mut status)? };
    Ok(status.dwCurrentState)
}

fn start_service(service: &ScHandle) -> windows::core::Result<()> {
    unsafe { StartServiceW(service.0, None) }
}

enum WaitError {
    Timeout,
    Failed(windows::core::Error),
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitError::Timeout => f.write_str("Time out has expired and the operation has not been completed."),
            WaitError::Failed(e) => write!(f, "{e}"),
        }
    }
}

// Polls every 250 ms until the service reaches `want`.
fn wait_for_status(service: &ScHandle, want: SERVICE_STATUS_CURRENT_STATE, timeout: Duration) -> Result<(), WaitError> {
    let start = Instant::now();
    while query(service).map_err(WaitError::Failed)? != want {
        if start.elapsed() > timeout {
            return Err(WaitError::Timeout);
        }
        thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

fn service_exists() -> bool {
    open_service(SERVICE_QUERY_STATUS).is_ok()
}

fn install(start: bool) -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("the service's path is unknown");
        return 1;
    };
    let bin = format!("\"{}\"", exe.display());
    let r = sc(&[
        if service_exists() { "config" } else { "create" },
        SERVICE_NAME,
        "binPath=",
        &bin,
        "start=",
        "auto",
        "obj=",
        "LocalSystem",
        "DisplayName=",
        "Near Bluetooth Service",
    ]);
    if r != 0 {
        return r;
    }
    sc(&["description", SERVICE_NAME, "Runs the Bluetooth adapter for Near: the AirPods control channel and the Near microphone."]);
    // Restart after 1 s, then 5 s; the third failure within 10 minutes gives the adapter back (--guard).
    if sc(&["failure", SERVICE_NAME, "reset=", "600", "actions=", "restart/1000/restart/5000/run/0", "command=", &format!("{bin} --guard")]) != 0
        || sc(&["failureflag", SERVICE_NAME, "1"]) != 0
    {
        return 1;
    }
    Engine::set_guard_tripped(false);
    Engine::set_uninstalling(false);
    Engine::set_waits_for_restart(!start);
    // Off before the restart after Setup: the task may also run while Windows starts, next to the first attach.
    UsbIpServer::set_shutdown_task(false);
    if !start {
        return 0;
    }
    let started = (|| -> Result<(), String> {
        let service = open_service(SERVICE_QUERY_STATUS | SERVICE_START).map_err(|e| e.to_string())?;
        if query(&service).map_err(|e| e.to_string())? != SERVICE_RUNNING {
            start_service(&service).map_err(|e| e.to_string())?;
            wait_for_status(&service, SERVICE_RUNNING, Duration::from_secs(30)).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    match started {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("start failed: {e}");
            1
        }
    }
}

/// 0 once the service is stopped (or not installed); 1 when it could not be stopped or its state is unknown.
fn stop(keep_adapter: bool) -> i32 {
    match stop_service(keep_adapter) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("stop failed: {e}");
            1
        }
    }
}

fn stop_service(keep_adapter: bool) -> Result<(), String> {
    const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
    const ERROR_SERVICE_NOT_ACTIVE: u32 = 1062;
    let service = match open_service(SERVICE_QUERY_STATUS | SERVICE_STOP) {
        Ok(service) => service,
        Err(e) if engine::win32_code(&e) == ERROR_SERVICE_DOES_NOT_EXIST => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let state = query(&service).map_err(|e| e.to_string())?;
    if state != SERVICE_STOPPED && state != SERVICE_STOP_PENDING {
        Engine::set_keep_adapter_on_stop(keep_adapter);
        let mut status = SERVICE_STATUS::default();
        match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } {
            // Stopped on its own meanwhile.
            Err(e) if engine::win32_code(&e) != ERROR_SERVICE_NOT_ACTIVE => return Err(e.to_string()),
            _ => {}
        }
    }
    wait_for_status(&service, SERVICE_STOPPED, Duration::from_secs(60)).map_err(|e| e.to_string())
}

fn uninstall() -> i32 {
    Engine::set_uninstalling(true);
    // A service still running would take the adapter again: nothing is undone until it stopped.
    if stop(false) != 0 {
        return 1;
    }
    // usbip-win2 may stay installed for other devices.
    UsbIpServer::set_shutdown_task(true);
    // Before the delete: an uninstall cut short must not leave the adapter on WinUSB with no service.
    let restored = Engine::restore_native();
    if service_exists() && sc(&["delete", SERVICE_NAME]) != 0 {
        return 1;
    }
    // The state stays while an adapter could not be given back (or waits for a restart): --restore-native needs it.
    if !restored {
        eprintln!("the Bluetooth adapter is not back on its native driver yet; restart Windows or run --restore-native");
        return 1;
    }
    engine::reg_delete_tree(STATE_KEY);
    0
}

fn status() -> i32 {
    let service = match open_service(SERVICE_QUERY_STATUS).and_then(|s| query(&s)) {
        Ok(state) => match state.0 {
            1 => "Stopped",
            2 => "StartPending",
            3 => "StopPending",
            4 => "Running",
            5 => "ContinuePending",
            6 => "PausePending",
            7 => "Paused",
            _ => "Unknown",
        },
        Err(_) => "not installed",
    };
    let id = radio_driver::stored_instance();
    println!("service: {service}");
    let driver = match &id {
        Some(id) if radio_driver::is_present(id) => {
            if radio_driver::is_on_win_usb(id) { " (WinUSB)" } else { " (native driver)" }
        }
        _ => "",
    };
    println!("adapter: {}{driver}", id.as_deref().unwrap_or("none"));
    println!("guard tripped: {}", if Engine::guard_tripped() { "True" } else { "False" });
    0
}

fn sc(args: &[&str]) -> i32 {
    let child = Command::new("sc.exe").args(args).creation_flags(CREATE_NO_WINDOW).stdout(Stdio::piped()).spawn();
    let output = match child.and_then(|c| c.wait_with_output()) {
        Ok(output) => output,
        Err(e) => {
            eprintln!("sc {}: {e}", args[0]);
            return 1;
        }
    };
    let code = output.status.code().unwrap_or(1);
    if code != 0 {
        eprintln!("sc {}: {}", args[0], String::from_utf8_lossy(&output.stdout).trim());
    }
    code
}
