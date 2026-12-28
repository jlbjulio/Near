//! Binds the Bluetooth adapter to WinUSB, serves it and the Near mic to usbip-win2, and restarts when the radio is
//! lost. Guard: 3 failed takeovers within 10 minutes give the adapter back to its native driver until the app asks to
//! retry.
use std::{
    collections::VecDeque,
    fmt::Display,
    net::{Shutdown, TcpStream},
    os::windows::io::AsRawSocket,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash},
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_QWORD, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_QWORD,
                RRF_RT_REG_SZ, RegCloseKey, RegDeleteKeyValueW, RegDeleteTreeW, RegEnumKeyExW, RegGetValueW,
                RegOpenKeyExW, RegSetKeyValueW,
            },
            SystemInformation::GetTickCount64,
            Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject},
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

use crate::{
    bluetooth_registry,
    hci_proxy::HciProxy,
    log,
    mic_device::MicDevice,
    pipes::{AapPipeServer, MicPipeServer, StatusPipeServer},
    protocol::ServiceState,
    radio_driver::{self, STATE_KEY},
    radio_link::RadioLink,
    usb_ip::{self, Readiness, UsbIpServer},
    win_usb::WinUsbDevice,
};

const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
const HEALTHY_SESSION: Duration = Duration::from_secs(60);
// After a wake: how long the adapter is watched for lost state, and how long a command may wait for its answer.
const RESUME_WATCH: Duration = Duration::from_secs(20);
const UNANSWERED_LIMIT_MS: i64 = 3000;
// Bluetooth company ID of Realtek Semiconductor.
const REALTEK_MANUFACTURER: u16 = 0x005D;
// Real adapter resets requested by the vendor driver, oldest first.
const MAX_ADAPTER_RESETS: usize = 3;
const ADAPTER_RESET_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
// How often a session checks that Windows still runs the virtual adapter's driver.
const DRIVER_CHECK: Duration = Duration::from_secs(5);
/// State detail: usbip-win2 is installed but its driver loads only after Windows restarts.
const USBIP_RESTART: &str = "usbip-restart";
// While WinUSB waits for the adapter to be free: the first wait before re-plugging it again, doubled up to the last.
const FIRST_REPLUG_WAIT: Duration = Duration::from_secs(5);
const MAX_REPLUG_WAIT: Duration = Duration::from_secs(60);
// After the bind, how long the WinUSB interface may take, and how long a devnode may look not started before that
// counts (it settles right after the install).
const INTERFACE_WAIT: Duration = Duration::from_secs(2);
const START_GRACE: Duration = Duration::from_millis(500);
const REPLUG_WAIT: Duration = Duration::from_secs(15);

// usbip.exe's attach error while usbip-win2's driver is not loaded.
fn usbip_not_loaded(error: &str) -> bool {
    error.to_ascii_lowercase().contains("vhci device not found")
}

// The problem code once Windows has given up on the driver, None when `ended` first. Two checks in a row, as a driver
// update or an adapter reset shows one briefly. A problem that a user, an install or a restart ends (turned off, no
// driver yet, 14 and 38) is no failure.
fn watch_driver(mut problem: impl FnMut() -> u32, mut ended: impl FnMut() -> bool) -> Option<u32> {
    // CM_PROB_FAILED_START, FAILED_ADD, FAILED_DRIVER_ENTRY, DRIVER_FAILED_LOAD, FAILED_POST_START, DRIVER_BLOCKED and
    // UNSIGNED_DRIVER.
    const GAVE_UP: [u32; 7] = [10, 31, 37, 39, 43, 48, 52];
    let mut failing = false;
    while !ended() {
        let code = problem();
        let failed = GAVE_UP.contains(&code);
        if failed && failing {
            return Some(code);
        }
        failing = failed;
    }
    None
}

/// What a failed takeover step reports; the supervisor only logs it.
type SessionError = Box<dyn std::error::Error + Send + Sync>;

fn err(e: impl Display) -> SessionError {
    e.to_string().into()
}

fn win32(code: u32) -> SessionError {
    Box::new(std::io::Error::from_raw_os_error(code as i32))
}

/// The pair the mic is for. `hd`: the mic carries HD voice (a model without the stereo mic), named "HD" instead of
/// "A2DP".
#[derive(Clone, PartialEq)]
struct MicWanted {
    address: u64,
    name: String,
    hd: bool,
}

struct Inner {
    state: ServiceState,
    detail: String,
    mic_wanted: Option<MicWanted>,
    mic_client: Option<TcpStream>,
    mic_port: i32,
}

// RunSession's state shared with the removal watch.
struct Gate {
    link: Option<Arc<RadioLink>>,
    removing: bool,
}

pub struct Engine {
    me: Weak<Engine>,
    hci: Arc<HciProxy>,
    stop: Arc<Cancel>,
    retry: Event,
    running: Event,
    lock: Mutex<Inner>,
    // Serializes the driver switches of a takeover and of restore_unused.
    bind_lock: Mutex<()>,
    status: Arc<StatusPipeServer>,
    mic_pipe: Arc<MicPipeServer>,
    aap_pipe: Arc<AapPipeServer>,
    mic_changed: Event,
    server: Mutex<Option<Arc<UsbIpServer>>>,
    supervisor: Mutex<Option<Arc<Event>>>,
    mic_thread: Mutex<Option<Arc<Event>>>,
    mic: Mutex<Option<Arc<MicDevice>>>,
    bus_ids: AtomicU64,
    suspended: AtomicBool,
    resume_restart: AtomicBool,
    link: Mutex<Option<Arc<RadioLink>>>,
    removed_watch: Mutex<Option<radio_driver::Watch>>,
    // The resume watches listening to the proxy's controller trouble, one entry per watch.
    trouble_watches: Mutex<Vec<Arc<Mutex<Option<String>>>>>,
    adapter_resets: Mutex<VecDeque<SystemTime>>,
}

impl Engine {
    pub fn new() -> Arc<Self> {
        let hci = HciProxy::new();
        hci.set_hd_voice_on(Box::new(Engine::hd_voice_on));
        let mic_wanted = match (reg_qword(STATE_KEY, "MicAddress"), reg_string(STATE_KEY, "MicName")) {
            (Some(address), Some(name)) => {
                Some(MicWanted { address, name, hd: reg_dword(STATE_KEY, "MicHd") == Some(1) })
            }
            _ => None,
        };
        let engine = Arc::new_cyclic(|me| Engine {
            me: me.clone(),
            status: StatusPipeServer::new(me.clone()),
            mic_pipe: MicPipeServer::new(me.clone()),
            aap_pipe: AapPipeServer::new(hci.clone()),
            hci,
            stop: Cancel::new(),
            retry: Event::new(true),
            running: Event::new(true),
            lock: Mutex::new(Inner {
                state: ServiceState::Starting,
                detail: String::new(),
                mic_wanted,
                mic_client: None,
                mic_port: 0,
            }),
            bind_lock: Mutex::new(()),
            mic_changed: Event::new(false),
            server: Mutex::new(None),
            supervisor: Mutex::new(None),
            mic_thread: Mutex::new(None),
            mic: Mutex::new(None),
            bus_ids: AtomicU64::new(unsafe { GetTickCount64() }),
            suspended: AtomicBool::new(false),
            resume_restart: AtomicBool::new(false),
            link: Mutex::new(None),
            removed_watch: Mutex::new(None),
            trouble_watches: Mutex::new(Vec::new()),
            adapter_resets: Mutex::new(VecDeque::new()),
        });
        let me = Arc::downgrade(&engine);
        engine.hci.set_controller_trouble(Some(Box::new(move |reason: &str| {
            if let Some(me) = me.upgrade() {
                for watch in lock(&me.trouble_watches).iter() {
                    *lock(watch) = Some(reason.to_string());
                }
            }
        })));
        engine
    }

    pub fn state(&self) -> (ServiceState, String) {
        let inner = lock(&self.lock);
        (inner.state, inner.detail.clone())
    }

    pub fn mic_capturing(&self) -> bool {
        lock(&self.mic).as_ref().is_some_and(|m| m.capturing())
    }

    pub fn guard_tripped() -> bool {
        reg_dword(STATE_KEY, "GuardTripped") == Some(1)
    }

    pub fn set_guard_tripped(value: bool) {
        reg_set_dword(STATE_KEY, "GuardTripped", value as u32);
    }

    /// Set by uninstall before it stops the service: the stop then also forgets the virtual devices.
    pub fn uninstalling() -> bool {
        reg_dword(STATE_KEY, "Uninstalling") == Some(1)
    }

    pub fn set_uninstalling(value: bool) {
        reg_set_dword(STATE_KEY, "Uninstalling", value as u32);
    }

    /// Set by Setup after installing usbip-win2, which needs a restart; cleared when the service starts. Only the app
    /// reads it.
    pub fn set_waits_for_restart(value: bool) {
        reg_set_dword(STATE_KEY, "WaitsForRestart", value as u32);
    }

    /// Set by "--stop" before Setup replaces the files, so an update keeps the adapter on WinUSB.
    pub fn keep_adapter_on_stop() -> bool {
        reg_dword(STATE_KEY, "KeepAdapterOnStop") == Some(1)
    }

    pub fn set_keep_adapter_on_stop(value: bool) {
        reg_set_dword(STATE_KEY, "KeepAdapterOnStop", value as u32);
    }

    /// Gives every adapter Near bound back to its native driver. Done when all are restored, or on uninstall unplugged
    /// and marked to get it when plugged in again; AfterRestart when one gets it only once Windows restarts.
    pub fn restore_native() -> Restore {
        let stored = radio_driver::stored_instance();
        let others = restore_others(stored.as_deref());
        let Some(id) = stored else {
            return others;
        };
        others.and(Engine::restore_stored(&id))
    }

    fn restore_stored(id: &str) -> Restore {
        if !radio_driver::is_present(id) {
            return give_back_unplugged(id);
        }
        if Engine::uninstalling() {
            let mut forgotten = 0;
            for other in radio_driver::other_instances(id) {
                // The detach is not instant: wait until Windows has unplugged the virtual adapter.
                for _ in 0..50 {
                    if !radio_driver::is_present(&other) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                // Audio nodes only, so native audio devices get their plain names back; removing the adapter, input
                // or LE nodes can remove pairings the native adapter shares.
                forgotten += radio_driver::forget_hidden_subtree(&other, false, true);
            }
            MicDevice::forget_all_devnodes();
            log::info("radio", format!("forgot {forgotten} hidden audio device nodes of the virtual adapter"));
        }
        if !radio_driver::is_on_win_usb(id) {
            return Restore::Done;
        }
        match radio_driver::carry_le_device_ids() {
            Ok(carried) if carried > 0 => {
                log::info("radio", format!("stored the Device ID of {carried} LE devices paired on the virtual adapter"))
            }
            Ok(_) => {}
            Err(e) => log::warn("radio", format!("Device IDs of LE devices not stored: {e}")),
        }
        match radio_driver::restore_native(id) {
            Ok(restart) => {
                // A re-plug starts the native driver when Windows asks for a restart (the adapter is still held), and
                // on uninstall makes Windows set the adapter's devices up fresh from the pairing data.
                if (restart || Engine::uninstalling()) && !radio_driver::cycle_port(id) && restart {
                    log::warn("radio", format!("{id} gets its native driver back only after Windows restarts"));
                    return Restore::AfterRestart;
                }
                Restore::Done
            }
            Err(e) => {
                log::error("radio", "restoring the native driver failed", &e);
                Restore::Failed
            }
        }
    }

    // Gives unused adapters on WinUSB (all of them while the Guard tripped or usbip-win2 is missing or not loaded) their
    // native driver back. Skipped while the stored adapter is unplugged, as find then picks the next adapter.
    fn restore_unused(&self) {
        let _bind = lock(&self.bind_lock);
        if self.stop.is_cancelled() {
            return;
        }
        let keep = if Engine::guard_tripped() || UsbIpServer::readiness() != Readiness::Ready {
            None
        } else {
            radio_driver::stored_instance()
        };
        if keep.as_deref().is_some_and(|k| !radio_driver::is_present(k)) {
            return;
        }
        // run_session records the stored adapter as bound too.
        restore_others(keep.as_deref());
    }

    pub fn start(self: &Arc<Self>) {
        Engine::set_keep_adapter_on_stop(false);
        Engine::set_waits_for_restart(false);
        self.status.run(&self.stop);
        self.start_running();
    }

    fn start_running(self: &Arc<Self>) {
        // A device removed in Settings must also lose its hidden twin on the other adapter.
        let watch = radio_driver::watch_removed_bluetooth_devices(|id: &str| {
            let forgotten = radio_driver::forget_twins_of_removed(id);
            if forgotten > 0 {
                log::info("radio", format!("{id} was removed: forgot {forgotten} hidden nodes of the same device"));
            }
        });
        *lock(&self.removed_watch) = Some(watch);
        self.mic_pipe.run(&self.stop);
        self.aap_pipe.run(&self.stop);
        let me = self.clone();
        *lock(&self.supervisor) = Some(spawn_tracked("supervisor", move || me.supervise()));
        let me = self.clone();
        *lock(&self.mic_thread) = Some(spawn_tracked("mic", move || me.serve_mic()));
        // Every 30 s, first after 30 s.
        let me = self.clone();
        spawn_tracked("restore unused", move || {
            while wait_any(&[me.stop.event()], Some(Duration::from_secs(30))).is_none() {
                me.restore_unused();
            }
        });
    }

    pub fn stop(&self, restore_native: bool) {
        lock(&self.removed_watch).take();
        // Also ends the restore-unused timer.
        self.stop.cancel();
        self.detach_mic();
        self.mic_changed.set();
        if let Some(done) = lock(&self.supervisor).take() {
            wait_any(&[&done], Some(Duration::from_millis(10000)));
        }
        if let Some(done) = lock(&self.mic_thread).take() {
            wait_any(&[&done], Some(Duration::from_millis(5000)));
        }
        if let Some(server) = lock(&self.server).as_ref() {
            server.dispose();
        }
        if restore_native {
            // Waits for a WinUSB install still running; none starts after the cancel.
            let _bind = lock(&self.bind_lock);
            Engine::restore_native();
        }
    }

    pub fn on_suspend(&self) {
        log::info("engine", "going to sleep");
        self.suspended.store(true, Ordering::SeqCst);
        if let Some(link) = lock(&self.link).as_ref() {
            link.set_asleep(true);
        }
    }

    /// After a wake, re-plugs the virtual adapter: always for a Realtek one, else only if the adapter lost its
    /// firmware: commands go unanswered, or it reports a hardware error or another firmware version.
    pub fn on_resume(self: &Arc<Self>) {
        if !self.suspended.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(watched) = lock(&self.link).clone() else {
            log::info("engine", "resumed from sleep: no session running");
            return;
        };
        watched.set_asleep(false);
        if self.hci.manufacturer() == Some(REALTEK_MANUFACTURER) {
            // Realtek controllers drop their firmware in sleep unless armed for remote wake, which WinUSB does not
            // do, and still answer from ROM: Realtek's driver loads it again on a fresh virtual adapter.
            log::info("engine", "resumed from sleep: Realtek adapter, plugging the virtual adapter in again");
            self.resume_restart.store(true, Ordering::SeqCst);
            watched.dispose();
            return;
        }
        log::info("engine", format!("resumed from sleep: watching the adapter for {} s", RESUME_WATCH.as_secs()));
        let until = Instant::now() + RESUME_WATCH;
        let trouble = Arc::new(Mutex::new(None::<String>));
        lock(&self.trouble_watches).push(trouble.clone());
        let me = self.clone();
        thread::spawn(move || {
            let _unsubscribe = Defer::new(|| lock(&me.trouble_watches).retain(|t| !Arc::ptr_eq(t, &trouble)));
            while Instant::now() < until && !me.stop.is_cancelled() && me.link_is(&watched) {
                let reason = lock(&trouble).clone().or_else(|| {
                    let ms = me.hci.unanswered_ms();
                    (ms > UNANSWERED_LIMIT_MS).then(|| format!("a command unanswered for {ms} ms"))
                });
                if let Some(reason) = reason {
                    log::info("engine", format!("after the wake: {reason}: plugging the virtual adapter in again"));
                    me.resume_restart.store(true, Ordering::SeqCst);
                    watched.dispose();
                    return;
                }
                thread::sleep(Duration::from_millis(250));
            }
            log::info(
                "engine",
                if me.link_is(&watched) {
                    "after the wake: the adapter kept its state"
                } else {
                    "after the wake: the session ended"
                },
            );
        });
    }

    fn link_is(&self, link: &Arc<RadioLink>) -> bool {
        lock(&self.link).as_ref().is_some_and(|l| Arc::ptr_eq(l, link))
    }

    /// The app asks to take the adapter over again (after the Guard or when no adapter was found).
    pub fn retry(&self) {
        log::info("engine", "retry requested");
        self.retry.set();
    }

    /// Sets the pair the mic is for. A Windows name (not `reported` by the AirPods) is used only for a pair without a
    /// known name, so the mic's name and its Windows endpoint do not flip on every connect.
    pub fn set_mic(&self, address: u64, name: String, reported: bool, hd: bool) {
        if address == 0 {
            self.clear_mic();
            return;
        }
        // Each new address is stored and plugged in as a USB device: only paired devices are.
        if !bluetooth_registry::is_paired(address) {
            log::warn("mic", format!("{address:012X} is not a paired device: ignored"));
            return;
        }
        let name = clean_name(&name);
        let name = if reported { name } else { known_mic_name(address).unwrap_or(name) };
        let same_mic;
        {
            let mut inner = lock(&self.lock);
            let wanted = MicWanted { address, name, hd };
            if inner.mic_wanted.as_ref() == Some(&wanted) {
                return;
            }
            same_mic = inner.mic_wanted.as_ref().is_some_and(|old| old.address == address);
            log::info(
                "mic",
                format!(
                    "pair {address:012X} \"{}\"{}{}",
                    wanted.name,
                    if reported { "" } else { " (Windows name)" },
                    if hd { ", HD voice" } else { "" }
                ),
            );
            reg_set_qword(STATE_KEY, "MicAddress", address);
            reg_set_string(STATE_KEY, "MicName", &wanted.name);
            if hd {
                reg_set_dword(STATE_KEY, "MicHd", 1);
            } else {
                reg_delete_value(STATE_KEY, "MicHd");
            }
            inner.mic_wanted = Some(wanted);
        }
        if same_mic && self.mic_capturing() {
            // A rename re-plugs the mic, so it waits until no app records from it.
            log::info("mic", "rename waits until the recording stops");
            return;
        }
        // The mic thread attaches the new mic after the detach.
        self.detach_mic();
        self.mic_changed.set();
    }

    /// HD voice (experimental) is on for the pair: the service runs Hands-Free with it itself.
    pub fn hd_voice_on(address: u64) -> bool {
        reg_dword(&hd_voice_key(), &format!("{address:012X}")) == Some(1)
    }

    pub fn set_hd_voice(&self, address: u64, on: bool) {
        if Engine::hd_voice_on(address) == on {
            return;
        }
        // Each address is a value in HKLM: only paired devices get one.
        if on && !bluetooth_registry::is_paired(address) {
            log::warn("hfp", format!("{address:012X} is not a paired device: HD voice not turned on"));
            return;
        }
        if on {
            reg_set_dword(&hd_voice_key(), &format!("{address:012X}"), 1);
        } else {
            reg_delete_value(&hd_voice_key(), &format!("{address:012X}"));
        }
        log::info("hfp", format!("{address:012X}: HD voice {}", if on { "on" } else { "off" }));
        self.hci.hd_voice_changed(address);
    }

    // The attached pair has no Near mic (AirPods without the stereo mic stream): unplug it and forget the pair.
    fn clear_mic(&self) {
        {
            let mut inner = lock(&self.lock);
            if inner.mic_wanted.is_none() {
                return;
            }
            log::info("mic", "no mic for the attached pair");
            inner.mic_wanted = None;
            reg_delete_value(STATE_KEY, "MicAddress");
            reg_delete_value(STATE_KEY, "MicName");
            reg_delete_value(STATE_KEY, "MicHd");
        }
        self.detach_mic();
        self.mic_changed.set();
    }

    // Tells the app the capture state and applies a rename that waited for the recording to stop.
    fn on_capture(&self, mic: &MicDevice, capturing: bool) {
        self.mic_pipe.notify_capture(capturing);
        let renamed = !capturing && {
            let inner = lock(&self.lock);
            inner
                .mic_wanted
                .as_ref()
                .is_some_and(|w| w.address != mic.address() || w.name != mic.name() || w.hd != mic.hd())
        };
        if renamed {
            // Not on the mic's own URB thread, which the detach ends.
            let me = self.me.clone();
            thread::spawn(move || {
                if let Some(me) = me.upgrade() {
                    me.detach_mic();
                    me.mic_changed.set();
                }
            });
        }
    }

    fn detach_mic(&self) {
        let (client, port) = {
            let mut inner = lock(&self.lock);
            let port = inner.mic_port;
            inner.mic_port = 0;
            (inner.mic_client.take(), port)
        };
        if port != 0 {
            UsbIpServer::detach(port);
        }
        if let Some(client) = client {
            // The mic's own clone of the connection stays open until shut down.
            let _ = client.shutdown(Shutdown::Both);
        }
    }

    pub fn mic_push(&self, position: i64, pcm: &[u8]) {
        let mic = lock(&self.mic).clone();
        if let Some(mic) = mic {
            mic.push(position, pcm);
        }
    }

    fn set_state(&self, state: ServiceState, detail: &str) {
        {
            let mut inner = lock(&self.lock);
            if inner.state == state && inner.detail == detail {
                return;
            }
            inner.state = state;
            inner.detail = detail.to_string();
        }
        log::info("engine", format!("state {state:?} {detail}"));
        if state == ServiceState::Running {
            self.running.set();
        } else {
            self.running.reset();
        }
        self.status.broadcast(state, detail);
    }

    // True when a retry was requested, false on timeout or stop.
    fn wait_retry(&self, timeout: Option<Duration>) -> bool {
        let signaled = wait_any(&[&self.retry, self.stop.event()], timeout);
        self.retry.reset();
        signaled == Some(0)
    }

    fn supervise(self: &Arc<Self>) {
        let mut failures = VecDeque::<SystemTime>::new();
        // Installing usbip-win2 turns its shutdown task back on, and needs a restart, which starts the service again.
        UsbIpServer::set_shutdown_task(false);
        if UsbIpServer::readiness() == Readiness::Ready {
            UsbIpServer::detach_stale();
        }
        while !self.stop.is_cancelled() {
            if Engine::guard_tripped() {
                self.set_state(ServiceState::Native, "");
                if !self.wait_retry(None) {
                    continue;
                }
                {
                    let _bind = lock(&self.bind_lock);
                    Engine::set_guard_tripped(false);
                }
                failures.clear();
            }
            match UsbIpServer::readiness() {
                Readiness::Ready => {}
                Readiness::Missing => {
                    // Without usbip-win2 the adapter cannot work through Near: give it back to Windows.
                    self.set_state(ServiceState::Unsupported, "usbip-missing");
                    self.restore_unused();
                    self.wait_retry(Some(Duration::from_secs(30)));
                    continue;
                }
                Readiness::NeedsRestart => {
                    // Its driver loads only after Windows restarts: Windows keeps the adapter meanwhile, and the
                    // takeover resumes as soon as the driver's interface arrives.
                    self.set_state(ServiceState::Unsupported, USBIP_RESTART);
                    self.restore_unused();
                    self.wait_usbip_ready(Duration::from_secs(30));
                    continue;
                }
            }
            let (found, reason) = radio_driver::find();
            let Some(id) = found else {
                self.set_state(ServiceState::Unsupported, reason);
                self.wait_retry(Some(Duration::from_secs(10)));
                continue;
            };
            if radio_driver::is_disabled(&id) {
                // Never re-enable an adapter turned off in Device Manager.
                self.set_state(ServiceState::Starting, "the Bluetooth adapter is disabled in Device Manager");
                self.wait_retry(Some(Duration::from_secs(10)));
                continue;
            }
            self.set_state(ServiceState::Starting, "");
            let started = SystemTime::now();
            let result = self.run_session(&id);
            // A replug after resume is no failure, however short the session was.
            let resumed = self.resume_restart.swap(false, Ordering::SeqCst);
            let failed = match result {
                Ok(ended) => {
                    log::info("engine", format!("session ended: {ended}"));
                    since(started) < HEALTHY_SESSION && !resumed
                }
                Err(e) if usbip_not_loaded(&e.to_string()) || UsbIpServer::readiness() != Readiness::Ready => {
                    // usbip-win2's driver is gone (an update waiting for a restart): not the adapter's failure, so
                    // never the Guard's; the next round reports it.
                    log::warn("engine", format!("takeover stopped: usbip-win2 is not ready ({e})"));
                    self.wait_retry(Some(Duration::from_secs(2)));
                    false
                }
                Err(e) => {
                    log::error("engine", "takeover failed", &e);
                    !resumed
                }
            };
            if self.stop.is_cancelled() {
                break;
            }
            if failed {
                failures.push_back(SystemTime::now());
                while failures.front().is_some_and(|&f| since(f) > FAILURE_WINDOW) {
                    failures.pop_front();
                }
                if failures.len() >= 3 {
                    log::warn("engine", "3 failed takeovers within 10 minutes: giving the adapter back to Windows");
                    self.running.reset();
                    let _bind = lock(&self.bind_lock);
                    Engine::restore_native();
                    Engine::set_guard_tripped(true);
                    continue;
                }
                // A pause before trying again; a session that ended without failing starts the next one at once.
                self.set_state(ServiceState::Starting, "");
                self.wait_retry(Some(Duration::from_secs(2)));
            }
        }
    }

    // Until usbip-win2's virtual host controller interface arrives, a retry, a stop or `timeout`.
    fn wait_usbip_ready(&self, timeout: Duration) {
        let arrived = Arc::new(Event::new(false));
        let signal = arrived.clone();
        let _watch = radio_driver::watch_interface_arrival(usb_ip::VHCI_INTERFACE, move || signal.set());
        if UsbIpServer::readiness() == Readiness::NeedsRestart
            && wait_any(&[&self.retry, self.stop.event(), &arrived], Some(timeout)) == Some(2)
        {
            log::info("engine", "usbip-win2's driver is loaded: taking the adapter over");
        }
        self.retry.reset();
    }

    // Runs one takeover until the radio or its USB/IP connection goes away; returns why it ended.
    fn run_session(self: &Arc<Self>, id: &str) -> Result<String, SessionError> {
        {
            let _bind = lock(&self.bind_lock);
            radio_driver::set_stored_instance(Some(id)).map_err(win32)?;
            radio_driver::remember_bound(id).map_err(win32)?;
        }
        // Windows cannot restart an adapter onto WinUSB while it is open (e.g. audio playing): re-plug it in
        // software, then again less and less often; WinUSB, once installed, is not installed again. Waiting never trips
        // the Guard, and a stop ends it before any further driver switch.
        let mut replug_wait = None::<Duration>;
        while !radio_driver::is_on_win_usb(id) || radio_driver::needs_restart(id) {
            if !radio_driver::is_on_win_usb(id) {
                let bound = {
                    // Under the lock with the stop check, so a stop's restore never runs while WinUSB is being
                    // installed.
                    let _bind = lock(&self.bind_lock);
                    if self.stop.is_cancelled() {
                        return Ok("service stopping".into());
                    }
                    radio_driver::bind_win_usb(id).map_err(err)?
                };
                if !bound && !radio_driver::needs_restart(id) {
                    break;
                }
            }
            if let Some(wait) = replug_wait {
                self.set_state(ServiceState::Starting, "waiting for the Bluetooth adapter to be free");
                self.wait_retry(Some(wait));
                replug_wait = Some((wait * 2).min(MAX_REPLUG_WAIT));
            } else {
                replug_wait = Some(FIRST_REPLUG_WAIT);
            }
            if self.stop.is_cancelled() {
                return Ok("service stopping".into());
            }
            if radio_driver::cycle_port(id) {
                self.wait_replugged(id);
            }
        }
        // Forget the native adapter's now hidden audio nodes, or Windows numbers the virtual adapter's twins
        // ("Headphones (2- AirPods Pro)"). The Enum tree is read once for this and the older virtual adapters below.
        let enum_index = radio_driver::EnumIndex::read();
        let forget = |instance: &str| enum_index.as_ref().map_or(0, |i| i.forget_hidden_subtree(instance, false, true));
        let forgotten = forget(id);
        if forgotten > 0 {
            log::info("radio", format!("forgot {forgotten} hidden audio device nodes of the adapter's native driver"));
        }
        let device = self.open_radio_or_replug(id)?;
        // An open handle would block Windows removing the adapter (driver update, Device Manager, restart): release
        // it and answer only once it is closed.
        let gate = Arc::new(Mutex::new(Gate { link: None, removing: false }));
        let released = Arc::new(Event::new(true));
        let watch = {
            let (gate, dev, released) = (gate.clone(), device.clone(), released.clone());
            radio_driver::watch_removal(device.file(), move || {
                log::info("radio", "Windows is removing the adapter: letting it go");
                {
                    let mut g = lock(&gate);
                    g.removing = true;
                    match &g.link {
                        None => dev.dispose(),
                        Some(link) => link.dispose(),
                    }
                }
                wait_any(&[&released], Some(Duration::from_secs(10)));
            })
        };
        let finally = Defer::new(|| {
            // Keeps a running resume watch from acting on this session.
            *lock(&self.link) = None;
            // Order matters: closing the handle releases a waiting removal; only then may the watch end, as dropping
            // it waits for the callback.
            {
                let g = lock(&gate);
                if let Some(link) = &g.link {
                    link.dispose();
                }
                device.dispose();
            }
            released.set();
            drop(watch);
        });
        let mut bus = String::new();
        let mut port = 0;
        let mut server_used = None;
        let mut driver_problem = None;
        let body = (|| -> Result<(), SessionError> {
            // Forget hidden audio nodes of virtual adapters with another serial; this one's carry the audio
            // endpoints and their settings.
            let mut stale = 0;
            let own = format!("\\{}", device.serial()).to_ascii_uppercase();
            for other in radio_driver::other_instances(id) {
                if !other.to_ascii_uppercase().ends_with(&own) {
                    stale += forget(&other);
                }
            }
            if stale > 0 {
                log::info("radio", format!("forgot {stale} hidden audio device nodes of older virtual adapters"));
            }
            let server = {
                let mut server = lock(&self.server);
                if server.is_none() {
                    *server = Some(UsbIpServer::new().map_err(err)?);
                }
                server.clone().unwrap()
            };
            server_used = Some(server.clone());
            bus = self.next_bus_id();
            let info =
                usb_ip::device_info(&bus, device.device_descriptor(), device.config_descriptor(), device.speed());
            let (client, attached_port) = server.attach(&bus, &info, self.stop.flag()).map_err(err)?;
            port = attached_port;
            {
                let mut g = lock(&gate);
                if !g.removing {
                    g.link = Some(RadioLink::new(client, device.clone(), self.hci.clone()));
                }
                // else: Windows took the adapter while it was being attached; dropping the client closes it.
            }
            let Some(current) = lock(&gate).link.clone() else {
                return Ok(());
            };
            *lock(&self.link) = Some(current.clone());
            let (me, adapter, weak_link) = (self.me.clone(), id.to_string(), Arc::downgrade(&current));
            current.add_reset_requested(Arc::new(move || {
                if let Some(me) = me.upgrade() {
                    me.on_reset_requested(&adapter, &weak_link);
                }
            }));
            // As on stop: usbip-win2 takes long to unplug a device whose connection was only closed, and attaches no
            // other meanwhile.
            current.set_on_stall(Box::new(move || UsbIpServer::detach(attached_port)));
            // On stop, a clean detach first, which also ends the connection.
            let _on_stop = {
                let current = current.clone();
                self.stop.register(Box::new(move || {
                    UsbIpServer::detach(attached_port);
                    current.dispose();
                }))
            };
            self.set_state(ServiceState::Running, "");
            let ended = Event::new(true);
            thread::scope(|scope| {
                scope.spawn(|| {
                    let problem = || radio_driver::virtual_problem(id, device.serial());
                    driver_problem = watch_driver(problem, || wait_any(&[&ended], Some(DRIVER_CHECK)).is_some());
                    if driver_problem.is_some() {
                        current.dispose();
                    }
                });
                current.run();
                ended.set();
            });
            Ok(())
        })();
        drop(finally);
        body?;
        self.running.reset();
        self.detach_mic();
        if !self.stop.is_cancelled() {
            // usbip-win2 would otherwise keep reconnecting the broken device on its own.
            if port != 0 {
                UsbIpServer::detach(port);
            }
            if let Some(server) = server_used {
                server.stop_reconnect(&bus);
            }
        }
        if let Some(code) = driver_problem
            && !self.stop.is_cancelled()
        {
            // Counts as a failed takeover, so the Guard gives the adapter back to Windows if it keeps failing. The next
            // one starts on a re-plugged adapter, as the chip itself may be what the driver could not start.
            if radio_driver::cycle_port(id) {
                self.wait_replugged(id);
            }
            return Err(format!("Windows could not start the virtual adapter's driver (Code {code})").into());
        }
        let link = lock(&gate).link.clone();
        Ok(if self.stop.is_cancelled() {
            "service stopping"
        } else {
            match link {
                None => "adapter removed by Windows",
                Some(l) if l.device_lost() => "radio lost",
                Some(l) if l.stalled() => "USB/IP connection stalled",
                Some(_) => "USB/IP connection closed",
            }
        }
        .into())
    }

    // Capped per day: a driver that keeps resetting the adapter has a problem a reset does not cure.
    fn on_reset_requested(&self, id: &str, link: &Weak<RadioLink>) {
        {
            let mut resets = lock(&self.adapter_resets);
            while resets.front().is_some_and(|&r| since(r) > ADAPTER_RESET_WINDOW) {
                resets.pop_front();
            }
            if resets.len() >= MAX_ADAPTER_RESETS {
                log::warn(
                    "radio",
                    format!(
                        "the driver reset the adapter {MAX_ADAPTER_RESETS} times within 24 h: not resetting the real \
                         adapter again"
                    ),
                );
                return;
            }
            resets.push_back(SystemTime::now());
        }
        let (id, link) = (id.to_string(), link.clone());
        thread::spawn(move || {
            // After the reply went out, reset the real USB port as the driver's reset would natively; the session
            // then restarts on the reset chip.
            thread::sleep(Duration::from_millis(300));
            if !radio_driver::cycle_port(&id) {
                log::warn("radio", "the adapter's USB port could not be reset; plugging the virtual adapter in again");
                if let Some(link) = link.upgrade() {
                    link.dispose();
                }
            }
        });
    }

    // A fresh bus id per attach: usbip-win2 keeps retrying a broken import for a while, which must never match a new
    // one, also one of an earlier service process in this boot (the ids start at the milliseconds since boot).
    fn next_bus_id(&self) -> String {
        format!("1-{}", self.bus_ids.fetch_add(1, Ordering::SeqCst) + 1)
    }

    // Windows may leave the native driver's stack half removed after the switch (seen on Intel AX211: opens fail
    // with 433 for minutes, and giving the adapter back then needs a restart). A re-plug starts the adapter fresh on
    // WinUSB.
    // After a boot on the native driver the switched adapter often never starts on WinUSB until it is re-plugged (its
    // devnode stays unstarted or waits for a restart, and no interface appears): that re-plug comes as soon as it shows.
    fn open_radio_or_replug(&self, id: &str) -> Result<Arc<WinUsbDevice>, SessionError> {
        let problem = if self.wait_for_interface(id, INTERFACE_WAIT, true) {
            match open_radio(id, &self.stop) {
                Err(e) if !self.stop.is_cancelled() => format!("WinUSB did not open (Win32 error {e}, "),
                result => return result,
            }
        } else if self.stop.is_cancelled() {
            return Err(err("service stopping"));
        } else {
            "the WinUSB interface did not appear (".to_string()
        };
        let problem = format!("{problem}{})", radio_driver::describe_state(id));
        log::warn("radio", format!("{problem}: re-plugging the adapter"));
        if !radio_driver::cycle_port(id) {
            return Err(err(problem));
        }
        // The adapter stays present until the re-plug takes it away, so that comes first (up to 3 s).
        for _ in 0..30 {
            if self.stop.is_cancelled() || !radio_driver::is_present(id) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.wait_replugged(id);
        open_radio(id, &self.stop)
    }

    // Up to 15 s for the re-plugged adapter to come back on WinUSB with its interface.
    fn wait_replugged(&self, id: &str) {
        self.wait_for_interface(id, REPLUG_WAIT, false);
    }

    // Until the adapter's WinUSB interface exists (true), woken by its arrival and checked every 100 ms; false on
    // timeout or stop, and with `early` as soon as the devnode shows it will not start on its own.
    fn wait_for_interface(&self, id: &str, timeout: Duration, early: bool) -> bool {
        let arrived = Arc::new(Event::new(false));
        let signal = arrived.clone();
        let _watch =
            radio_driver::watch_interface_arrival(radio_driver::win_usb_interface_class(id), move || signal.set());
        let start = Instant::now();
        loop {
            if radio_driver::is_on_win_usb(id) && !radio_driver::needs_restart(id) && radio_driver::has_win_usb_interface(id)
            {
                return true;
            }
            let elapsed = start.elapsed();
            if self.stop.is_cancelled() || elapsed >= timeout {
                return false;
            }
            if early && elapsed >= START_GRACE && radio_driver::not_started(id) {
                return false;
            }
            wait_any(&[&arrived, self.stop.event()], Some((timeout - elapsed).min(Duration::from_millis(100))));
        }
    }

    // Keeps the mic of the wanted pair attached while the radio runs.
    fn serve_mic(self: &Arc<Self>) {
        while !self.stop.is_cancelled() {
            if !self.running.is_set() {
                wait_any(&[&self.running, self.stop.event()], None);
                continue;
            }
            let wanted = lock(&self.lock).mic_wanted.clone();
            let server = lock(&self.server).clone();
            let (Some(w), Some(server)) = (wanted, server) else {
                wait_any(&[&self.mic_changed, self.stop.event()], Some(Duration::from_millis(5000)));
                continue;
            };
            if let Err(e) = self.attach_mic(&server, w.address, &w.name, w.hd) {
                log::error("mic", "attach failed", &e);
            }
            // Gives Windows a moment to remove a detached device.
            wait_any(&[&self.mic_changed, self.stop.event()], Some(Duration::from_millis(2000)));
        }
    }

    fn attach_mic(&self, server: &Arc<UsbIpServer>, address: u64, name: &str, hd: bool) -> Result<(), SessionError> {
        let mic = MicDevice::new(address, name, hd);
        let names = format!("{STATE_KEY}\\MicNames");
        // Windows keeps the name it saw first for a device; a renamed pair needs its old device nodes removed.
        if reg_string(&names, mic.serial()).is_some_and(|old| old != name) {
            MicDevice::forget_devnodes(mic.serial());
        }
        reg_set_string(&names, mic.serial(), name);
        let bus = self.next_bus_id();
        let info = usb_ip::device_info(&bus, mic.device(), mic.config(), 2);
        let (client, port) = server.attach(&bus, &info, self.stop.flag()).map_err(err)?;
        // The engine's handle to the connection, shut down by detach_mic; the mic serves the original.
        let own = client.try_clone().map_err(err)?;
        let own_socket = own.as_raw_socket();
        let current = {
            let mut inner = lock(&self.lock);
            let current = inner.mic_wanted.as_ref().is_some_and(|w| w.address == address && w.name == name && w.hd == hd)
                && self.running.is_set();
            if current {
                inner.mic_client = Some(own);
                inner.mic_port = port;
            }
            current
        };
        if !current {
            // The wanted mic changed while attaching.
            UsbIpServer::detach(port);
            return Ok(());
        }
        let (me, weak_mic) = (self.me.clone(), Arc::downgrade(&mic));
        mic.set_capture_changed(Box::new(move |capturing| {
            if let (Some(me), Some(mic)) = (me.upgrade(), weak_mic.upgrade()) {
                me.on_capture(&mic, capturing);
            }
        }));
        *lock(&self.mic) = Some(mic.clone());
        log::info("mic", format!("attached \"Headset ({})\" ({})", mic.product(), mic.serial()));
        let _finally = Defer::new(|| {
            *lock(&self.mic) = None;
            let stale_port = {
                let mut inner = lock(&self.lock);
                if inner.mic_client.as_ref().is_some_and(|c| c.as_raw_socket() == own_socket) {
                    // Ended on its own (not detached by us): still unplug it so usbip-win2 does not retry.
                    inner.mic_client = None;
                    std::mem::take(&mut inner.mic_port)
                } else {
                    0
                }
            };
            if stale_port != 0 {
                UsbIpServer::detach(stale_port);
                server.stop_reconnect(&bus);
            }
        });
        mic.serve(client);
        Ok(())
    }
}

/// How giving the adapters back to their native driver went, from best to worst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Restore {
    Done,
    /// Done, but an adapter gets its native driver only after Windows restarts.
    AfterRestart,
    /// An adapter stays on WinUSB.
    Failed,
}

impl Restore {
    /// The outcome of two steps: the worse one.
    pub fn and(self, other: Restore) -> Restore {
        self.max(other)
    }
}

/// Restores every bound adapter except `keep` still on WinUSB.
fn restore_others(keep: Option<&str>) -> Restore {
    let mut outcome = Restore::Done;
    for bound in radio_driver::bound_instances() {
        if keep.is_some_and(|k| bound.eq_ignore_ascii_case(k)) || !radio_driver::bound_to_win_usb(&bound) {
            continue;
        }
        if !radio_driver::is_present(&bound) {
            outcome = outcome.and(give_back_unplugged(&bound));
            continue;
        }
        match radio_driver::restore_native(&bound) {
            Ok(restart) => {
                if restart && !radio_driver::cycle_port(&bound) {
                    log::warn("radio", format!("{bound} gets its native driver back only after Windows restarts"));
                    outcome = outcome.and(Restore::AfterRestart);
                }
            }
            Err(e) => {
                log::error("radio", format!("restoring the native driver on {bound} failed"), &e);
                outcome = Restore::Failed;
            }
        }
    }
    outcome
}

// An unplugged adapter's driver cannot be changed. On uninstall Windows is told to reinstall the native driver on
// re-plug; otherwise restore_unused gives it back once it is plugged in.
fn give_back_unplugged(id: &str) -> Restore {
    if !radio_driver::bound_to_win_usb(id) {
        return Restore::Done;
    }
    if !Engine::uninstalling() {
        return Restore::Failed;
    }
    if radio_driver::mark_for_reinstall(id) {
        log::info("radio", format!("{id} is unplugged: Windows installs its native driver again when it is plugged in"));
        return Restore::Done;
    }
    log::warn("radio", format!("{id} is unplugged and still on WinUSB, and could not be marked for its native driver"));
    Restore::Failed
}

fn hd_voice_key() -> String {
    format!("{STATE_KEY}\\HdVoice")
}

// The app's mic name without control characters, which would forge lines in the log.
fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).collect()
}

fn known_mic_name(address: u64) -> Option<String> {
    reg_string(&format!("{STATE_KEY}\\MicNames"), &MicDevice::serial_of(address))
}

// Opens the adapter once its interface exists; an open that still fails (another holder letting go) is retried for 2 s.
fn open_radio(id: &str, stop: &Cancel) -> Result<Arc<WinUsbDevice>, SessionError> {
    let path = radio_driver::device_path(id);
    // A serial number from the real adapter's instance ID: stable for this adapter in this USB port.
    let mut hash = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, id.to_uppercase().as_bytes(), &mut hash) }.ok().map_err(err)?;
    let serial = format!("NEAR{}", hash[..8].iter().map(|b| format!("{b:02X}")).collect::<String>());
    let mut i = 0;
    loop {
        match WinUsbDevice::open(&path, radio_driver::is_function(id), &serial) {
            Ok(device) => return Ok(device),
            Err(e) if i < 10 && !stop.is_cancelled() => {
                if i == 0 {
                    log::info("radio", format!("waiting for WinUSB ({e})"));
                }
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(err(e)),
        }
        i += 1;
    }
}

fn since(t: SystemTime) -> Duration {
    // A clock set back reads as no time passed.
    SystemTime::now().duration_since(t).unwrap_or_default()
}

/// Locks, ignoring poisoning, which only builds that unwind on panic (tests) can cause.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The Win32 error code of a windows-crate error (HRESULT_FROM_WIN32 unwrapped).
pub(crate) fn win32_code(e: &windows::core::Error) -> u32 {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 { hr & 0xFFFF } else { hr }
}

/// Runs the closure when dropped, as a `finally` block.
pub(crate) struct Defer<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Defer<F> {
    pub fn new(f: F) -> Self {
        Self(Some(f))
    }
}

impl<F: FnOnce()> Drop for Defer<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// A Win32 event, so a thread can wait on several at once (`wait_any`).
pub(crate) struct Event(HANDLE);

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub fn new(manual_reset: bool) -> Self {
        Self(unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.expect("CreateEventW failed"))
    }

    pub fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    pub fn reset(&self) {
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }

    /// For manual-reset events only: checking an auto-reset one consumes the signal.
    pub fn is_set(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }

    pub fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Index of the first signaled event, or None on timeout (None = wait forever).
pub(crate) fn wait_any(events: &[&Event], timeout: Option<Duration>) -> Option<usize> {
    let handles: Vec<HANDLE> = events.iter().map(|e| e.0).collect();
    let ms = timeout.map_or(INFINITE, |t| t.as_millis().min(INFINITE as u128 - 1) as u32);
    let r = unsafe { WaitForMultipleObjects(&handles, false, ms) }.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
    (r < handles.len()).then_some(r)
}

type OnCancel = Box<dyn FnOnce() + Send>;

/// A cancellation token: the flag other modules poll, an event to wait on, and callbacks run on cancel.
pub(crate) struct Cancel {
    flag: Arc<AtomicBool>,
    event: Event,
    callbacks: Mutex<Vec<(u64, OnCancel)>>,
    next_id: AtomicU64,
}

impl Cancel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            flag: Arc::new(AtomicBool::new(false)),
            event: Event::new(true),
            callbacks: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
        })
    }

    pub fn cancel(&self) {
        if self.flag.swap(true, Ordering::SeqCst) {
            return;
        }
        self.event.set();
        let callbacks = std::mem::take(&mut *lock(&self.callbacks));
        for (_, f) in callbacks {
            f();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn flag(&self) -> &Arc<AtomicBool> {
        &self.flag
    }

    pub fn event(&self) -> &Event {
        &self.event
    }

    /// Runs `f` on cancel (at once if already cancelled) unless the returned registration was dropped first.
    pub fn register(self: &Arc<Self>, f: Box<dyn FnOnce() + Send>) -> Registration {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let mut callbacks = lock(&self.callbacks);
            if !self.is_cancelled() {
                callbacks.push((id, f));
                return Registration { cancel: self.clone(), id };
            }
        }
        f();
        Registration { cancel: self.clone(), id }
    }
}

pub(crate) struct Registration {
    cancel: Arc<Cancel>,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.cancel.callbacks).retain(|(id, _)| *id != self.id);
    }
}

/// Starts a named thread; the returned event is set when it ends, for a join with a timeout.
fn spawn_tracked(name: &str, f: impl FnOnce() + Send + 'static) -> Arc<Event> {
    let done = Arc::new(Event::new(true));
    let set = done.clone();
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _done = Defer::new(move || set.set());
            f();
        })
        .expect("thread start failed");
    done
}

fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

pub(crate) fn reg_dword(key: &str, name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &wide(key),
            &wide(name),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    r.is_ok().then_some(value)
}

pub(crate) fn reg_qword(key: &str, name: &str) -> Option<u64> {
    let mut value = 0u64;
    let mut size = 8u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &wide(key),
            &wide(name),
            RRF_RT_REG_QWORD,
            None,
            Some(&mut value as *mut u64 as *mut _),
            Some(&mut size),
        )
    };
    r.is_ok().then_some(value)
}

pub(crate) fn reg_string(key: &str, name: &str) -> Option<String> {
    let (key, name) = (wide(key), wide(name));
    let mut size = 0u32;
    if unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, &key, &name, RRF_RT_REG_SZ, None, None, Some(&mut size)) }.is_err() {
        return None;
    }
    let mut buffer = vec![0u16; size as usize / 2 + 1];
    size = (buffer.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if r.is_err() {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

// Writes fail only without access to HKLM, which the service (LocalSystem) and Setup (elevated) have.
fn reg_set(key: &str, name: &str, kind: u32, data: &[u8]) {
    unsafe {
        let _ = RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            &wide(key),
            &wide(name),
            kind,
            Some(data.as_ptr() as *const _),
            data.len() as u32,
        );
    }
}

pub(crate) fn reg_set_dword(key: &str, name: &str, value: u32) {
    reg_set(key, name, REG_DWORD.0, &value.to_le_bytes());
}

pub(crate) fn reg_set_qword(key: &str, name: &str, value: u64) {
    reg_set(key, name, REG_QWORD.0, &value.to_le_bytes());
}

pub(crate) fn reg_set_string(key: &str, name: &str, value: &str) {
    let data: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    reg_set(key, name, REG_SZ.0, &data);
}

/// Deletes a value; a missing one is fine.
pub(crate) fn reg_delete_value(key: &str, name: &str) {
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, &wide(key), &wide(name));
    }
}

/// Deletes a key with all it holds; a missing one is fine.
pub(crate) fn reg_delete_tree(key: &str) {
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &wide(key));
    }
}

/// Names of the subkeys of an HKLM key; empty when it does not exist.
pub(crate) fn reg_subkeys(key: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut hkey = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &wide(key), Some(0), KEY_READ, &mut hkey) }.is_err() {
        return names;
    }
    let mut buffer = [0u16; 256];
    for index in 0.. {
        let mut len = buffer.len() as u32;
        let r = unsafe {
            RegEnumKeyExW(hkey, index, Some(PWSTR(buffer.as_mut_ptr())), &mut len, None, None, None, None)
        };
        if r.is_err() {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..len as usize]));
    }
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    // What the watch returns for these problem codes, one per check, before the session ends.
    fn watched(codes: &[u32]) -> Option<u32> {
        let left = std::cell::Cell::new(codes);
        watch_driver(
            || {
                let (&code, rest) = left.get().split_first().unwrap();
                left.set(rest);
                code
            },
            || left.get().is_empty(),
        )
    }

    #[test]
    fn a_driver_windows_gave_up_on_ends_the_session() {
        assert_eq!(watched(&[43, 43]), Some(43));
        assert_eq!(watched(&[0, 0, 10, 10, 0]), Some(10));
        assert_eq!(watched(&[37, 37]), Some(37));
    }

    #[test]
    fn a_brief_or_harmless_problem_keeps_the_session() {
        assert_eq!(watched(&[]), None);
        assert_eq!(watched(&[0, 43, 0, 43, 0]), None);
        // Turned off in Device Manager (22), its driver still being installed (28), or waiting for a restart (14, 38).
        assert_eq!(watched(&[22, 22, 22, 28, 28, 14, 14, 38, 38]), None);
    }

    #[test]
    fn mic_name_cannot_forge_log_lines() {
        assert_eq!(clean_name("AirPods\r\n2026-01-01 INFO  [service] fake\t\u{7}"), "AirPods2026-01-01 INFO  [service] fake");
        assert_eq!(clean_name("Ana’s AirPods Pro 🎧"), "Ana’s AirPods Pro 🎧");
    }

    #[test]
    fn restore_reports_the_worst_outcome() {
        assert_eq!(Restore::Done.and(Restore::Done), Restore::Done);
        assert_eq!(Restore::Done.and(Restore::AfterRestart), Restore::AfterRestart);
        assert_eq!(Restore::AfterRestart.and(Restore::Failed), Restore::Failed);
        assert_eq!(Restore::Failed.and(Restore::Done), Restore::Failed);
    }

    #[test]
    fn a_missing_usbip_driver_is_recognized() {
        assert!(usbip_not_loaded("usbip attach 1-1 failed (1): usbip: error: VHCI device not found, driver not loaded?"));
        assert!(!usbip_not_loaded("usbip attach 1-1 failed (1): cannot connect to 127.0.0.1"));
    }
}
