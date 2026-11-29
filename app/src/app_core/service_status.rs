//! Tracks the Near service state over its pipe: connects, reads state messages and reconnects.
use crate::app_core::{
    log, mac, models,
    service_pipes::{self, NamedPipeClientStream},
};
use std::{
    ffi::c_void,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_UNSUPPORTED_TYPE},
        System::{
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
            Services::{
                CloseServiceHandle, NotifyServiceStatusChangeW, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
                SERVICE_NOTIFY, SERVICE_NOTIFY_2W, SERVICE_NOTIFY_DELETE_PENDING, SERVICE_NOTIFY_RUNNING,
                SERVICE_NOTIFY_STATUS_CHANGE, SERVICE_NOTIFY_STOP_PENDING, SERVICE_NOTIFY_STOPPED, SERVICE_QUERY_STATUS,
            },
            Threading::{INFINITE, SleepEx},
        },
    },
    core::{HSTRING, PCWSTR},
};

/// Near service state; values 0 to 4 match the service's.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ServiceState {
    Starting = 0,
    Running = 1,
    /// The Guard gave the adapter back to the Windows driver after repeated failures.
    Native = 2,
    /// No adapter to take over (`ServiceStatus::detail` says why).
    Unsupported = 3,
    /// An update is installing: the app closes and the new service reopens it.
    Updating = 4,
    /// App side only: the pipe cannot be opened and the Guard did not trip.
    NotRunning = 5,
}

impl ServiceState {
    pub fn from_repr(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Starting,
            1 => Self::Running,
            2 => Self::Native,
            3 => Self::Unsupported,
            4 => Self::Updating,
            5 => Self::NotRunning,
            _ => return None,
        })
    }
}

// 1 s up to 8 s: a failed open of a missing pipe costs nothing, and the service-start watch reconnects at once.
const MAX_BACKOFF_SHIFT: u32 = 3;
// Before opening a service again when it is not installed, or after a failed watch.
const WATCH_REOPEN: Duration = Duration::from_secs(30);
pub const SERVICE_NAME: &str = "NearService";
const GUARD_KEY: &str = r"SOFTWARE\Near\Service";
const GUARD_VALUE: &str = "GuardTripped";

type ChangedHandler = Box<dyn Fn(ServiceState) + Send + Sync>;

/// Tracks the Near service state over its pipe and reconnects with capped backoff.
/// Handlers run on a worker or timer thread under the internal lock: they must not block or call back in.
pub struct ServiceStatus {
    me: Weak<ServiceStatus>,
    inner: Mutex<Inner>,
    // Wakes the reconnect timer when it is replaced or the status is disposed.
    timer: Condvar,
    // Connect thread only.
    announced: AtomicBool,
}

struct Inner {
    // HD voice per pair as last set; sent again after every connect, as the pipe may have been closed meanwhile.
    hd_voice: Vec<(u64, bool)>,
    pipe: Option<Arc<NamedPipeClientStream>>,
    // A connect is running (connect never runs twice at once).
    connecting: bool,
    state: Option<ServiceState>,
    failures: u32,
    disposed: bool,
    // Bumped by every schedule: a waiting timer whose generation is gone does nothing.
    timer_generation: u64,
    detail: String,
    changed: Option<ChangedHandler>,
}

impl ServiceStatus {
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            inner: Mutex::new(Inner {
                hd_voice: Vec::new(),
                pipe: None,
                connecting: false,
                state: None,
                failures: 0,
                disposed: false,
                timer_generation: 0,
                detail: String::new(),
                changed: None,
            }),
            timer: Condvar::new(),
            announced: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The Changed event (one subscriber: TrayApp).
    pub fn set_changed(&self, handler: impl Fn(ServiceState) + Send + Sync + 'static) {
        self.lock().changed = Some(Box::new(handler));
    }

    /// Service reason code for the state, e.g. "not-usb", "none", "usbip-missing" when Unsupported.
    pub fn detail(&self) -> String {
        self.lock().detail.clone()
    }

    /// HD voice is offered for models without the stereo mic stream.
    pub fn hd_voice_allowed(model_number: Option<&str>) -> bool {
        !models::has_stereo_mic(model_number)
    }

    /// Tells the service to run Hands-Free itself for the pair (on) or not; it keeps the choice.
    pub fn set_hd_voice(&self, address: u64, on: bool) {
        // Under the lock, so a reconnect's replay never sends an older choice after this one.
        let mut inner = self.lock();
        match inner.hd_voice.iter_mut().find(|(a, _)| *a == address) {
            Some(entry) => entry.1 = on,
            None => inner.hd_voice.push((address, on)),
        }
        send_hd_voice_locked(&inner, address, on);
    }

    fn send(&self, message: &[u8], what: &str) {
        send_locked(&self.lock(), message, what);
    }

    pub fn start(&self) {
        let me = self.arc();
        std::thread::spawn(move || me.connect());
        let me = self.me.clone();
        watch_service_running(SERVICE_NAME, move || {
            if let Some(me) = me.upgrade() {
                me.on_service_running();
            }
        });
    }

    // The service (re)started: reconnect now instead of at the end of the backoff.
    fn on_service_running(&self) {
        let mut inner = self.lock();
        if inner.disposed || inner.pipe.is_some() || inner.connecting {
            return;
        }
        log::info("service", "service running: reconnecting now");
        inner.failures = 0;
        // A waiting reconnect timer gives up.
        inner.timer_generation += 1;
        self.timer.notify_all();
        let me = self.arc();
        std::thread::spawn(move || me.connect());
    }

    /// The state detail says usbip-win2 is installed but its driver needs a Windows restart (contract 3): shown like
    /// `waits_for_restart`.
    #[allow(dead_code)] // For tray_app.rs (the Restart page).
    pub fn needs_restart(&self) -> bool {
        let inner = self.lock();
        is_restart_detail(inner.state, &inner.detail)
    }

    /// Asks the service to take over the adapter again; dropped while the pipe is closed.
    pub fn retry(&self) {
        self.send(&[service_pipes::SERVICE_RETRY_MESSAGE], "retry adapter takeover");
    }

    pub fn dispose(&self) {
        let mut inner = self.lock();
        if inner.disposed {
            return;
        }
        inner.disposed = true;
        self.timer.notify_all();
        if let Some(pipe) = inner.pipe.take() {
            pipe.dispose();
        }
    }

    fn arc(&self) -> Arc<Self> {
        self.me.upgrade().expect("ServiceStatus is used through its Arc")
    }

    // Runs on a worker or the reconnect timer, never concurrently: a reconnect is scheduled only while the pipe is
    // closed.
    fn connect(&self) {
        {
            let mut inner = self.lock();
            if inner.connecting || inner.pipe.is_some() {
                return;
            }
            inner.connecting = true;
        }
        let (pipe, error) = service_pipes::connect(service_pipes::SERVICE_PIPE);
        let pipe = {
            let mut inner = self.lock();
            inner.connecting = false;
            if inner.disposed {
                if let Some(pipe) = pipe {
                    pipe.dispose();
                }
                return;
            }
            let Some(pipe) = pipe else {
                log::warn("service", format!("pipe open failed, Win32 error {error}"));
                self.schedule_locked(&mut inner);
                let state = if guard_tripped() { ServiceState::Native } else { ServiceState::NotRunning };
                set_state_locked(&mut inner, state, &format!("pipe not open, Win32 error {error}"), "");
                return;
            };
            log::info("service", "pipe opened");
            inner.pipe = Some(pipe.clone());
            pipe
        };
        // Once per app run, on the first connection: tells the service the app has started.
        if !self.announced.swap(true, Ordering::SeqCst) {
            self.send(&[service_pipes::APP_STARTED_MESSAGE], "app started");
        }
        {
            let inner = self.lock();
            for &(address, on) in &inner.hd_voice {
                send_hd_voice_locked(&inner, address, on);
            }
        }
        let me = self.arc();
        std::thread::spawn(move || me.read_loop(pipe));
    }

    fn read_loop(&self, pipe: Arc<NamedPipeClientStream>) {
        let mut buffer = vec![0u8; 4096];
        let reason = loop {
            let count = match pipe.read(&mut buffer) {
                Ok(0) => break "pipe closed by the service".to_string(),
                Ok(count) => count,
                Err(e) => break format!("read failed: 0x{:08X} {e}", service_pipes::hresult(&e)),
            };
            if buffer[0] != service_pipes::SERVICE_STATE_MESSAGE
                || count < 2
                || buffer[1] > ServiceState::Updating as u8
            {
                log::warn("service", format!("unknown message 0x{:02X} ({count} bytes), ignored", buffer[0]));
                continue;
            }
            let detail = String::from_utf8_lossy(&buffer[2..count]).into_owned();
            let mut inner = self.lock();
            if !is_current(&inner, &pipe) {
                return;
            }
            inner.failures = 0;
            let state = ServiceState::from_repr(buffer[1]).expect("checked above");
            set_state_locked(&mut inner, state, &format!("service: \"{detail}\""), &detail);
        };
        let mut inner = self.lock();
        if is_current(&inner, &pipe) {
            // The last state is kept until the reconnect result replaces it.
            log::warn("service", format!("{reason}; reconnecting"));
            pipe.dispose();
            inner.pipe = None;
            self.schedule_locked(&mut inner);
        }
    }

    fn schedule_locked(&self, inner: &mut Inner) {
        let delay = 1000u64 << inner.failures;
        log::info("service", format!("reconnect in {delay} ms"));
        inner.timer_generation += 1;
        let generation = inner.timer_generation;
        self.timer.notify_all();
        let me = self.me.clone();
        std::thread::spawn(move || {
            let Some(status) = me.upgrade() else {
                return;
            };
            {
                let inner = status.lock();
                let (inner, _) = status
                    .timer
                    .wait_timeout_while(inner, Duration::from_millis(delay), |i| {
                        !i.disposed && i.timer_generation == generation
                    })
                    .unwrap_or_else(|e| e.into_inner());
                if inner.disposed || inner.timer_generation != generation {
                    return;
                }
            }
            status.connect();
        });
        inner.failures = (inner.failures + 1).min(MAX_BACKOFF_SHIFT);
    }

    /// Setup installed usbip-win2, so the service starts only after the next Windows restart.
    pub fn waits_for_restart() -> bool {
        flag("WaitsForRestart")
    }
}

impl Drop for ServiceStatus {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn is_current(inner: &Inner, pipe: &Arc<NamedPipeClientStream>) -> bool {
    inner.pipe.as_ref().is_some_and(|p| Arc::ptr_eq(p, pipe))
}

fn send_hd_voice_locked(inner: &Inner, address: u64, on: bool) {
    let mut message = [0u8; 10];
    message[0] = service_pipes::SET_HD_VOICE_MESSAGE;
    message[1..9].copy_from_slice(&address.to_le_bytes());
    message[9] = on as u8;
    send_locked(inner, &message, &format!("HD voice {} for {}", if on { "on" } else { "off" }, mac::format(address)));
}

fn send_locked(inner: &Inner, message: &[u8], what: &str) {
    let Some(pipe) = &inner.pipe else {
        log::warn("service", format!("{what}: service pipe not open"));
        return;
    };
    log::info("service", what);
    if let Err(e) = pipe.write(message) {
        // The read loop detects the broken pipe and reconnects.
        log::warn("service", format!("{what}: write failed: 0x{:08X} {e}", service_pipes::hresult(&e)));
    }
}

fn set_state_locked(inner: &mut Inner, state: ServiceState, reason: &str, detail: &str) {
    if inner.state == Some(state) && inner.detail == detail {
        return;
    }
    let previous = inner.state.map_or("unknown".to_string(), |s| format!("{s:?}"));
    log::info("service", format!("state {previous} -> {state:?} ({reason})"));
    inner.state = Some(state);
    inner.detail = detail.to_string();
    if let Some(handler) = &inner.changed {
        handler(state);
    }
}

/// Service detail (state Unsupported): usbip-win2 is installed but its driver loads only after a Windows restart.
const USBIP_RESTART_DETAIL: &str = "usbip-restart";

// `state` and `detail` mean "restart Windows" (contract 3).
fn is_restart_detail(state: Option<ServiceState>, detail: &str) -> bool {
    state == Some(ServiceState::Unsupported) && detail == USBIP_RESTART_DETAIL
}

/// Calls `running` on a thread of its own each time the Windows service `name` enters the running state, and once at
/// start when it already runs. Lasts for the app's life; a service that is not installed (or not readable) is opened
/// again every 30 s.
pub fn watch_service_running(name: &'static str, running: impl Fn() + Send + Sync + 'static) {
    let spawned = std::thread::Builder::new().name(format!("Near watch {name}")).spawn(move || {
        loop {
            watch_service(name, &running);
            std::thread::sleep(WATCH_REOPEN);
        }
    });
    if let Err(e) = spawned {
        log::warn("service", format!("{name} not watched: {e}"));
    }
}

// Follows the service until it is deleted or a call fails.
fn watch_service(name: &str, running: &dyn Fn()) {
    let Ok(scm) = (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }) else {
        return;
    };
    if let Ok(service) = unsafe { OpenServiceW(scm, &HSTRING::from(name), SERVICE_QUERY_STATUS) } {
        let mut mask = SERVICE_NOTIFY_RUNNING;
        loop {
            let fired = AtomicBool::new(false);
            // Written by the service control manager until the callback ran.
            let notify = std::cell::UnsafeCell::new(SERVICE_NOTIFY_2W {
                dwVersion: SERVICE_NOTIFY_STATUS_CHANGE,
                pfnNotifyCallback: Some(on_service_notify),
                pContext: &fired as *const AtomicBool as *mut c_void,
                ..Default::default()
            });
            let error = unsafe { NotifyServiceStatusChangeW(service, mask | SERVICE_NOTIFY_DELETE_PENDING, notify.get()) };
            if error != 0 {
                log::warn("service", format!("{name} not watched: Win32 error {error}"));
                break;
            }
            // The callback runs as an APC of this thread, during an alertable wait.
            while !fired.load(Ordering::SeqCst) {
                unsafe { SleepEx(INFINITE, true) };
            }
            let notify = unsafe { &*notify.get() };
            if notify.dwNotificationStatus != 0 || notify.dwNotificationTriggered & SERVICE_NOTIFY_DELETE_PENDING.0 != 0 {
                break;
            }
            if notify.dwNotificationTriggered & SERVICE_NOTIFY_RUNNING.0 != 0 {
                running();
            }
            mask = next_watch(notify.dwNotificationTriggered);
        }
        unsafe {
            let _ = CloseServiceHandle(service);
        }
    }
    unsafe {
        let _ = CloseServiceHandle(scm);
    }
}

// Windows reports a state the service is already in at once, so the watch alternates: after running, wait for a stop;
// after anything else, wait for running.
fn next_watch(triggered: u32) -> SERVICE_NOTIFY {
    if triggered & SERVICE_NOTIFY_RUNNING.0 != 0 {
        SERVICE_NOTIFY_STOPPED | SERVICE_NOTIFY_STOP_PENDING
    } else {
        SERVICE_NOTIFY_RUNNING
    }
}

unsafe extern "system" fn on_service_notify(parameter: *const c_void) {
    let notify = unsafe { &*(parameter as *const SERVICE_NOTIFY_2W) };
    unsafe { &*(notify.pContext as *const AtomicBool) }.store(true, Ordering::SeqCst);
}

fn guard_tripped() -> bool {
    flag(GUARD_VALUE)
}

fn flag(name: &str) -> bool {
    let mut value = 0u32;
    let mut size = 4u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(GUARD_KEY),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    if result.is_ok() {
        return value == 1;
    }
    // A missing key or value, or a value that is not a DWORD, reads as off; anything else is worth a line.
    if result != ERROR_FILE_NOT_FOUND && result != ERROR_UNSUPPORTED_TYPE {
        log::warn("service", format!("{name} not readable: Win32 error {}", result.0));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watch_waits_for_the_opposite_of_what_it_saw() {
        assert_eq!(next_watch(SERVICE_NOTIFY_RUNNING.0), SERVICE_NOTIFY_STOPPED | SERVICE_NOTIFY_STOP_PENDING);
        assert_eq!(next_watch(SERVICE_NOTIFY_STOPPED.0), SERVICE_NOTIFY_RUNNING);
        assert_eq!(next_watch(SERVICE_NOTIFY_STOP_PENDING.0), SERVICE_NOTIFY_RUNNING);
    }

    #[test]
    fn only_the_usbip_restart_detail_asks_for_a_restart() {
        assert!(is_restart_detail(Some(ServiceState::Unsupported), "usbip-restart"));
        assert!(!is_restart_detail(Some(ServiceState::Unsupported), "usbip-missing"));
        assert!(!is_restart_detail(Some(ServiceState::Unsupported), "not-usb"));
        assert!(!is_restart_detail(None, "usbip-restart"));
    }
}
