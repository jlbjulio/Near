//! Owns the single AAP session. Never pages: attaches only pairs whose ACL link Windows reports up (last-used first)
//! and retries while it stays up. Events fire on worker or CM notification threads; handlers must not block.
//! The `*_async` methods are blocking: call them off the UI thread.
//!
//! Also holds `Signal` (a one-shot signal) and `ThreadTimer`, shared by the other modules.
use crate::app_core::{
    aap_session::{AapSession, SessionEnd},
    bluetooth_link::{BluetoothLink, LinkDevice},
    device_state::{DeviceCapabilities, DeviceChange, SessionStatus, StemModes},
    hands_free::{self, HandsFreeError},
    log, mac, models, native, service_pipes,
    service_status::ServiceStatus,
    settings_store::{DeviceModel, HostSettings, MicMode, SettingsStore},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Why a pair is not attached although Near is not trying to attach it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum IdleReason {
    /// Attached, link down, or Near is attaching / retrying.
    #[default]
    None,
    /// The user pressed Disconnect: no auto-attach until the link drops or the user connects the pair.
    UserDisconnected,
    /// Every fast retry failed with the link up (slow retries continue), or 3 sessions in a row got no initial report.
    /// Tried again at once on the next link-up, case opening or user Connect.
    AttachGaveUp,
}

/// A paired AirPods device for the device list. capabilities is the live set while attached, else every capability
/// any attach reported plus the model baseline.
#[derive(Clone, PartialEq, Debug)]
pub struct KnownDevice {
    pub address: u64,
    pub name: String,
    pub model_number: Option<String>,
    pub link_up: bool,
    pub has_keys: bool,
    pub attached: bool,
    pub capabilities: DeviceCapabilities,
    pub idle: IdleReason,
    pub stem_modes: StemModes,
}

// Windows may keep the ACL up after a disconnect request (e.g. buds in a closed case); a second request follows.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// The AACP channel may refuse for 1-3 s after the ACL comes up while A2DP/AVRCP/HFP are set up, or longer with
// the buds in an open case; these retries cover about 15.5 s.
const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
// After the fast retries, one attempt per 30 s for as long as the link stays up.
const SLOW_RETRY_DELAY: Duration = Duration::from_secs(30);
// Sessions in a row without an initial settings report before the pair is marked AttachGaveUp.
const NO_REPORT_SESSIONS: i32 = 3;

/// An event: handlers in subscription order; `add` returns an id for `remove` .
pub struct Event<F: ?Sized> {
    handlers: Mutex<Vec<(usize, Arc<F>)>>,
    next: Mutex<usize>,
}

impl<F: ?Sized> Default for Event<F> {
    fn default() -> Self {
        Self { handlers: Mutex::new(Vec::new()), next: Mutex::new(0) }
    }
}

impl<F: ?Sized> Event<F> {
    pub fn add(&self, handler: Arc<F>) -> usize {
        let mut next = self.next.lock().unwrap();
        *next += 1;
        self.handlers.lock().unwrap().push((*next, handler));
        *next
    }

    pub fn remove(&self, id: usize) {
        self.handlers.lock().unwrap().retain(|(i, _)| *i != id);
    }

    /// The handlers now subscribed, to call outside the lock.
    pub fn handlers(&self) -> Vec<Arc<F>> {
        self.handlers.lock().unwrap().iter().map(|(_, h)| h.clone()).collect()
    }
}

// Attach retry series of one pair; guarded by the gate.
#[derive(Default)]
struct AttachRetry {
    attempts: usize,
    // Sessions in a row that ended without an initial report (reattach_after_no_report_locked).
    no_reports: i32,
    // Identifies the pending delay; a newer schedule or a reset makes older delays no-ops.
    serial: i64,
}

// Guarded by the gate: every attach/detach decision.
#[derive(Default)]
struct Gate {
    retries: HashMap<u64, AttachRetry>,
    retry_serial: i64,
    disposed: bool,
    // An AAP channel is being opened with the gate released (try_attach_locked); other attaches wait for it.
    opening: bool,
    // Bumped by every detach: an open that started before one is not installed.
    detaches: u64,
}

// The gate, held. `unlocked` runs slow work without it, so a user Connect, Disconnect or a link event does not wait
// behind an AAP open.
struct GateGuard<'a> {
    owner: &'a ConnectionManager,
    guard: Option<MutexGuard<'a, Gate>>,
}

impl std::ops::Deref for GateGuard<'_> {
    type Target = Gate;

    fn deref(&self) -> &Gate {
        self.guard.as_ref().expect("gate held")
    }
}

impl std::ops::DerefMut for GateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Gate {
        self.guard.as_mut().expect("gate held")
    }
}

impl GateGuard<'_> {
    fn unlocked<R>(&mut self, work: impl FnOnce() -> R) -> R {
        self.guard = None;
        let result = work();
        self.guard = Some(self.owner.lock_gate());
        result
    }

    // Waits until no AAP open runs without the gate.
    fn wait_open(&mut self) {
        while self.opening {
            let guard = self.guard.take().expect("gate held");
            self.guard = Some(self.owner.gate_opened.wait(guard).unwrap_or_else(|e| e.into_inner()));
        }
    }
}

#[derive(Default)]
struct Idle {
    idle: HashMap<u64, IdleReason>,
    link_down_waits: HashMap<u64, Signal>,
}

struct PendingDisconnect {
    address: u64,
    done: Signal,
}

pub struct ConnectionManager {
    me: Weak<ConnectionManager>,
    settings: Arc<SettingsStore>,
    link: Arc<BluetoothLink>,
    gate: Mutex<Gate>,
    // Signalled when an open without the gate ends (`Gate::opening`).
    gate_opened: Condvar,
    // The pairs with a pending retry, for readers without the gate (the UI): changed only with the retries.
    retrying: Mutex<HashSet<u64>>,
    // Guards idle and link-down waits (read by get_devices and the CM notification thread without the gate).
    idle: Mutex<Idle>,
    // Written under the gate, read anywhere.
    session: Mutex<Option<Arc<AapSession>>>,
    // Closed session still shown during an automatic re-attach after no initial report; set only under the gate.
    reattaching: Mutex<Option<Arc<AapSession>>>,
    pending_disconnect: Mutex<Option<PendingDisconnect>>,
    attached: Event<dyn Fn(&Arc<AapSession>) + Send + Sync>,
    detached: Event<dyn Fn(&Arc<AapSession>) + Send + Sync>,
    link_changed: Event<dyn Fn(u64, bool) + Send + Sync>,
    devices_changed: Event<dyn Fn() + Send + Sync>,
    hands_free_failed: Event<dyn Fn(u64, &HandsFreeError) + Send + Sync>,
    hands_free_changing: Event<dyn Fn(u64, bool) + Send + Sync>,
    hd_voice_changed: Event<dyn Fn(u64, bool) + Send + Sync>,
}

fn describe(session: Option<&Arc<AapSession>>) -> String {
    session.map_or_else(|| "none".to_string(), |s| mac::format(s.address()))
}

fn has(change: DeviceChange, flag: DeviceChange) -> bool {
    change.intersects(flag)
}

fn spawn(work: impl FnOnce() + Send + 'static) {
    thread::spawn(work);
}

fn tick_count_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl ConnectionManager {
    pub fn new(settings: &Arc<SettingsStore>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            settings: settings.clone(),
            link: BluetoothLink::new(),
            gate: Mutex::new(Gate::default()),
            gate_opened: Condvar::new(),
            retrying: Mutex::new(HashSet::new()),
            idle: Mutex::new(Idle::default()),
            session: Mutex::new(None),
            reattaching: Mutex::new(None),
            pending_disconnect: Mutex::new(None),
            attached: Event::default(),
            detached: Event::default(),
            link_changed: Event::default(),
            devices_changed: Event::default(),
            hands_free_failed: Event::default(),
            hands_free_changing: Event::default(),
            hd_voice_changed: Event::default(),
        })
    }

    fn arc(&self) -> Arc<Self> {
        self.me.upgrade().expect("ConnectionManager used after drop")
    }

    fn lock_gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gate(&self) -> GateGuard<'_> {
        GateGuard { owner: self, guard: Some(self.lock_gate()) }
    }

    pub fn settings(&self) -> &Arc<SettingsStore> {
        &self.settings
    }

    pub fn session(&self) -> Option<Arc<AapSession>> {
        self.session.lock().unwrap().clone()
    }

    fn set_session(&self, session: Option<Arc<AapSession>>) {
        *self.session.lock().unwrap() = session;
    }

    /// UI display only: also the closed session during an automatic re-attach, so the pair keeps its connected look.
    pub fn shown_session(&self) -> Option<Arc<AapSession>> {
        self.session().or_else(|| self.reattaching.lock().unwrap().clone())
    }

    pub fn last_used(&self) -> u64 {
        self.settings.last_used()
    }

    /// Bluetooth audio at `address` is AirPods Near handles: listed by the service, remembered in settings, or with
    /// Apple's company ID. Stays true while the service's list is briefly empty (re-plug, restart, usbip-missing).
    #[allow(dead_code)] // For main.rs (OtherHeadphones' is_airpods).
    pub fn is_airpods(&self, address: u64) -> bool {
        self.link.snapshot().iter().any(|d| d.address == address)
            || self.settings.is_known(address)
            || native::bluetooth_vendor_id(address) == Some(0x004C)
    }

    /// A session was opened; raised before it reads its first packet, so subscribers miss nothing.
    pub fn add_attached(&self, handler: impl Fn(&Arc<AapSession>) + Send + Sync + 'static) -> usize {
        self.attached.add(Arc::new(handler))
    }

    pub fn remove_attached(&self, id: usize) {
        self.attached.remove(id);
    }

    /// The session was closed (link down, user disconnect, switch or failure).
    pub fn add_detached(&self, handler: impl Fn(&Arc<AapSession>) + Send + Sync + 'static) -> usize {
        self.detached.add(Arc::new(handler))
    }

    /// ACL link of a paired AirPods went up (true) or down (false).
    pub fn add_link_changed(&self, handler: impl Fn(u64, bool) + Send + Sync + 'static) -> usize {
        self.link_changed.add(Arc::new(handler))
    }

    pub fn remove_link_changed(&self, id: usize) {
        self.link_changed.remove(id);
    }

    /// The result of `get_devices` changed.
    pub fn add_devices_changed(&self, handler: impl Fn() + Send + Sync + 'static) -> usize {
        self.devices_changed.add(Arc::new(handler))
    }

    pub fn remove_devices_changed(&self, id: usize) {
        self.devices_changed.remove(id);
    }

    /// Applying the Hands-Free policy on attach failed.
    pub fn add_hands_free_failed(&self, handler: impl Fn(u64, &HandsFreeError) + Send + Sync + 'static) -> usize {
        self.hands_free_failed.add(Arc::new(handler))
    }

    /// True when the attach-time Hands-Free policy starts a real change in Windows, false when it ends.
    pub fn add_hands_free_changing(&self, handler: impl Fn(u64, bool) + Send + Sync + 'static) -> usize {
        self.hands_free_changing.add(Arc::new(handler))
    }

    /// HD voice of a pair for the service (`hd_voice_on`): raised on attach and on a change of the setting, before
    /// Windows' Hands-Free changes.
    pub fn add_hd_voice_changed(&self, handler: impl Fn(u64, bool) + Send + Sync + 'static) -> usize {
        self.hd_voice_changed.add(Arc::new(handler))
    }

    fn raise_devices_changed(&self) {
        for handler in self.devices_changed.handlers() {
            handler();
        }
    }

    fn raise_hd_voice_changed(&self, address: u64, on: bool) {
        for handler in self.hd_voice_changed.handlers() {
            handler(address, on);
        }
    }

    fn raise_hands_free_changing(&self, address: u64, on: bool) {
        for handler in self.hands_free_changing.handlers() {
            handler(address, on);
        }
    }

    pub fn start(&self) {
        log::info("conn", format!("start, lastUsed={}", mac::format(self.settings.last_used())));
        let me = self.me.clone();
        self.link.set_link_changed(move |address, up| {
            if let Some(me) = me.upgrade() {
                me.on_link_changed(address, up);
            }
        });
        let me = self.me.clone();
        self.link.set_devices_changed(move || {
            if let Some(me) = me.upgrade() {
                me.on_link_devices_changed();
            }
        });
        self.link.start();
        self.check_pairings();
        self.seed_host_settings_all();
        // The initial enumeration raises no events; subscribers created before start need the first list.
        self.raise_devices_changed();
        let me = self.arc();
        spawn(move || me.on_link_async(0));
    }

    pub fn get_devices(&self) -> Vec<KnownDevice> {
        let session = self.shown_session();
        self.link
            .snapshot()
            .into_iter()
            .map(|device| {
                let attached_session = session.as_ref().filter(|s| s.address() == device.address);
                let attached = attached_session.is_some();
                let model_number = attached_session
                    .and_then(|s| s.state().model_number())
                    .or_else(|| self.settings.get_model(device.address).map(|m| m.number))
                    .or_else(|| models::model_number_of(device.product_id).map(String::from));
                let name = attached_session.and_then(|s| s.state().name()).unwrap_or_else(|| device.name.clone());
                let capabilities = match attached_session {
                    Some(s) => s.state().capabilities(),
                    None => {
                        self.settings.get_capabilities(device.address)
                            | models::from_model_number(model_number.as_deref())
                                .map_or(DeviceCapabilities::NONE, |m| m.capabilities)
                    }
                };
                KnownDevice {
                    address: device.address,
                    name,
                    model_number,
                    link_up: device.up,
                    has_keys: self.settings.has_keys(device.address),
                    attached,
                    capabilities,
                    idle: if attached { IdleReason::None } else { self.get_idle(device.address) },
                    stem_modes: self.settings.get_stem_modes(device.address),
                }
            })
            .collect()
    }

    /// Switches the session to a pair whose link is already up. Never pages. On failure a fresh retry series runs,
    /// so the pair may still attach shortly after (attached event). Blocking.
    pub fn connect_async(&self, address: u64) -> bool {
        log::info("conn", format!("ConnectAsync {}: waiting for gate", mac::format(address)));
        let wait_start = tick_count_ms();
        let mut gate = self.gate();
        // An attach already opening (maybe this pair) ends first.
        gate.wait_open();
        log::info(
            "conn",
            format!(
                "ConnectAsync {}: gate after {} ms, session={}, linkUp={}",
                mac::format(address),
                tick_count_ms() - wait_start,
                describe(self.session().as_ref()),
                self.link.is_up(address)
            ),
        );
        if gate.disposed {
            return false;
        }
        self.set_idle(address, IdleReason::None, "user connect");
        if self.session().is_some_and(|s| s.address() == address) {
            log::info("conn", "ConnectAsync -> true (already attached)");
            return true;
        }
        if !self.link.is_up(address) {
            log::info("conn", "ConnectAsync -> false (link not up)");
            return false;
        }
        if self.session().is_some() {
            self.detach_locked(&mut gate, "switch");
        }
        let attached = self.attach_locked(&mut gate, address, "user", true);
        log::info("conn", if attached { "ConnectAsync -> true" } else { "ConnectAsync -> false (retries continue)" });
        attached
    }

    /// Switches the session to the new default output pair unless the user disconnected it. Never pages. Blocking.
    pub fn follow_default_output_async(&self, address: u64) {
        let mut gate = self.gate();
        if !gate.disposed {
            self.follow_locked(&mut gate, address, "default output changed");
        }
    }

    /// Mac-like full disconnect of whatever pair is attached; see `disconnect_pair_async`. Blocking.
    pub fn disconnect_async(&self) -> bool {
        let done = Signal::new();
        let result = self.disconnect_core(&done, None);
        done.try_set_result();
        result
    }

    /// Mac-like full disconnect of `address`: detaches at once, then asks Windows to drop the audio link, again if it
    /// is still up 3 s later. False when `address` is not the attached pair (checked under the gate, so a switch
    /// meanwhile never disconnects another pair) or both requests failed (the pair is then attached again). Blocking.
    #[allow(dead_code)] // For tray_app_commands.rs (Disconnect).
    pub fn disconnect_pair_async(&self, address: u64) -> bool {
        let done = Signal::new();
        let result = self.disconnect_core(&done, Some(address));
        done.try_set_result();
        result
    }

    /// Completes when a pending Disconnect of the pair is over; Windows may still drop the link for it.
    pub fn disconnect_finished(&self, address: u64) -> Signal {
        match &*self.pending_disconnect.lock().unwrap() {
            Some(p) if p.address == address => p.done.clone(),
            _ => Signal::completed(),
        }
    }

    fn disconnect_core(&self, done: &Signal, target: Option<u64>) -> bool {
        let address;
        let link_down;
        {
            let mut gate = self.gate();
            // An attach being opened ends first: it may be the pair to disconnect.
            gate.wait_open();
            let Some(session) = self.session() else {
                log::info("conn", "DisconnectAsync -> false (no session)");
                return false;
            };
            if let Some(target) = target.filter(|&t| t != session.address()) {
                log::info(
                    "conn",
                    format!(
                        "DisconnectAsync {} -> false (session is {})",
                        mac::format(target),
                        mac::format(session.address())
                    ),
                );
                return false;
            }
            address = session.address();
            log::info("conn", format!("DisconnectAsync {}", mac::format(address)));
            *self.pending_disconnect.lock().unwrap() = Some(PendingDisconnect { address, done: done.clone() });
            self.remove_retry_locked(&mut gate, address);
            link_down = self.wait_for_link_down(address);
            self.set_idle(address, IdleReason::UserDisconnected, "user disconnect");
            self.detach_locked(&mut gate, "user disconnect");
            self.attach_other_up_locked(&mut gate, address);
        }
        let mut accepted = false;
        // Checked again before attempt 2: a lid open or Connect within the wait clears the flag, and a second
        // request would drop the link the user just reconnected.
        let mut attempt = 1;
        while attempt <= 2 && self.link.is_up(address) && self.get_idle(address) == IdleReason::UserDisconnected {
            let hr = native::wpn_bt_disconnect_audio(address);
            log::info(
                "conn",
                format!("DisconnectAsync {}: disconnect audio attempt {attempt}/2 hr=0x{:08X}", mac::format(address), hr),
            );
            if hr >= 0 {
                accepted = true;
                if link_down.wait(Some(DISCONNECT_TIMEOUT)).is_ok() {
                    break;
                }
                log::info(
                    "conn",
                    format!(
                        "DisconnectAsync {}: link still up {} s after attempt {attempt}",
                        mac::format(address),
                        DISCONNECT_TIMEOUT.as_secs()
                    ),
                );
            }
            attempt += 1;
        }
        self.idle.lock().unwrap().link_down_waits.remove(&address);
        let link_up = self.link.is_up(address);
        log::info(
            "conn",
            format!(
                "DisconnectAsync {}: final link {}, accepted by Windows={}, idle={:?}",
                mac::format(address),
                if link_up { "up" } else { "down" },
                csharp_bool(accepted),
                self.get_idle(address)
            ),
        );
        if accepted || !link_up {
            return true;
        }
        // Both requests rejected: the pair is still connected; show its real state.
        {
            let mut gate = self.gate();
            if self.get_idle(address) == IdleReason::UserDisconnected {
                self.set_idle(address, IdleReason::None, "disconnect failed");
                if self.session().is_none() && self.link.is_up(address) {
                    self.attach_locked(&mut gate, address, "disconnect failed", true);
                }
            }
        }
        log::warn("conn", format!("DisconnectAsync {} -> false (both requests failed)", mac::format(address)));
        false
    }

    /// A Hands-Free change applies at once to the attached device; fails if Windows rejects it (still saved).
    /// Windows' Hands-Free is off while disable_hands_free or HD voice is on. Blocking.
    pub fn set_host_settings_async(&self, address: u64, settings: HostSettings) -> Result<(), HandsFreeError> {
        let previous = self.settings.get(address);
        let hd_voice = self.hd_voice_on(address, &settings);
        let hands_free_off = settings.disable_hands_free || hd_voice;
        let hands_free_changed = (previous.disable_hands_free || self.hd_voice_on(address, &previous)) != hands_free_off;
        log::info(
            "conn",
            format!(
                "host settings {}: disableHandsFree={} hdVoice={} (runs {}) lowLatency={} lowLatencyMic={} micMode={} duckPercent={}",
                mac::format(address),
                csharp_bool(settings.disable_hands_free),
                csharp_bool(settings.hd_voice),
                csharp_bool(hd_voice),
                csharp_bool(settings.low_latency),
                csharp_bool(settings.low_latency_mic),
                mic_mode_name(settings.mic_mode),
                settings.duck_percent
            ),
        );
        // The service learns the HD voice choice before the mic pipeline starts or stops the voice link (host
        // settings changed).
        if previous.hd_voice != settings.hd_voice {
            self.raise_hd_voice_changed(address, hd_voice);
        }
        if let Err(e) = self.settings.set(address, settings) {
            // The save failed after the in-memory change and the event, so Windows' Hands-Free is left alone; the
            // caller only handles Hands-Free failures, so the error is logged instead of returned.
            log::warn("conn", format!("host settings of {} not saved: {e}", mac::format(address)));
            return Ok(());
        }
        if hands_free_changed && self.session().is_some_and(|s| s.address() == address) {
            if hands_free_off {
                apply_hands_free(address, true, None, 1, 750)?;
            } else {
                apply_hands_free(address, false, None, 3, 1000)?;
            }
        }
        Ok(())
    }

    /// HD voice runs for the pair: on in its settings and offered for its model.
    pub fn hd_voice_on(&self, address: u64, settings: &HostSettings) -> bool {
        settings.hd_voice
            && ServiceStatus::hd_voice_allowed(
                match self.session().filter(|s| s.address() == address) {
                    Some(session) => session.state().model_number(),
                    None => self.settings.get_model(address).map(|m| m.number),
                }
                .as_deref(),
            )
    }

    /// Blocking.
    pub fn dispose_async(&self) {
        log::info("conn", "dispose");
        self.link.dispose();
        let mut gate = self.gate();
        gate.disposed = true;
        gate.retries.clear();
        self.retrying.lock().unwrap().clear();
        if self.session().is_some() {
            self.detach_locked(&mut gate, "exit");
        }
    }

    // A pair was added or removed (CM notification thread): relay, then check for re-pairs off that thread.
    fn on_link_devices_changed(&self) {
        self.raise_devices_changed();
        let me = self.arc();
        spawn(move || {
            me.seed_host_settings_all();
            if me.check_pairings() {
                me.raise_devices_changed();
            }
        });
    }

    fn seed_host_settings_all(&self) {
        for device in self.link.snapshot() {
            let number = self
                .settings
                .get_model(device.address)
                .map(|m| m.number)
                .or_else(|| models::model_number_of(device.product_id).map(String::from));
            self.seed_host_settings(device.address, number.as_deref());
        }
    }

    // A pair without the stereo mic stream keeps Hands-Free by default (its only mic without HD voice), and its HD
    // voice mic starts in Wide Spectrum.
    fn seed_host_settings(&self, address: u64, model_number: Option<&str>) {
        if models::has_stereo_mic(model_number) {
            return;
        }
        let settings = HostSettings { disable_hands_free: false, mic_mode: MicMode::WideSpectrum, ..HostSettings::DEFAULT };
        if let Err(e) = self.settings.set_if_missing(address, settings) {
            // Kept in memory and written with the next settings change.
            log::warn("conn", format!("host settings of {} not saved: {e}", mac::format(address)));
        }
    }

    // True when a re-paired pair's remembered data was cleared.
    fn check_pairings(&self) -> bool {
        let mut cleared = false;
        for device in self.link.snapshot() {
            cleared |= self.check_pairing(device.address);
        }
        cleared
    }

    // A newer oldest install date of the pair's Windows device entries means it was removed and paired again: its
    // remembered capabilities and pod settings are cleared (true). No readable date changes nothing.
    fn check_pairing(&self, address: u64) -> bool {
        let dates = native::get_device_entry_dates(address);
        let Some(&date) = dates.iter().min() else {
            log::info("conn", format!("pairing date of {}: not readable, unchanged", mac::format(address)));
            return false;
        };
        match self.settings.set_pairing_date(address, date, |stored| dates.contains(&stored)) {
            Ok(cleared) => cleared,
            Err(e) => {
                // Checked again on the next enumeration or attach.
                log::warn("conn", format!("pairing date not saved: {e}"));
                false
            }
        }
    }

    // Called on the CM notification thread: relay, then decide off that thread.
    fn on_link_changed(&self, address: u64, up: bool) {
        log::info("conn", format!("link {} {}", mac::format(address), if up { "up" } else { "down" }));
        if !up && let Some(wait) = self.idle.lock().unwrap().link_down_waits.remove(&address) {
            wait.try_set_result();
        }
        for handler in self.link_changed.handlers() {
            handler(address, up);
        }
        self.raise_devices_changed();
        let me = self.arc();
        spawn(move || me.on_link_async(address));
    }

    // Re-reads the current link state rather than trusting event order. address 0 = startup.
    fn on_link_async(&self, address: u64) {
        let wait_start = tick_count_ms();
        let mut gate = self.gate();
        if gate.disposed {
            return;
        }
        let up = address != 0 && self.link.is_up(address);
        log::info(
            "conn",
            format!(
                "link decision for {}: gate after {} ms, linkUp now={}, session={}",
                if address == 0 { "startup".to_string() } else { mac::format(address) },
                tick_count_ms() - wait_start,
                if address == 0 { "n/a".to_string() } else { csharp_bool(up).to_string() },
                describe(self.session().as_ref())
            ),
        );
        if address != 0 && !up {
            self.remove_retry_locked(&mut gate, address);
            self.set_idle(address, IdleReason::None, "link down");
            if self.session().is_some_and(|s| s.address() == address) {
                self.detach_locked(&mut gate, "link down");
            }
            self.attach_other_up_locked(&mut gate, address);
            return;
        }
        // Decide with the outcome of an attach being opened.
        gate.wait_open();
        if address != 0 {
            // Every link-up event starts a new attach series for that pair.
            self.remove_retry_locked(&mut gate, address);
            if self.get_idle(address) == IdleReason::AttachGaveUp {
                self.set_idle(address, IdleReason::None, "link up again");
            }
        }
        if let Some(current) = self.session() {
            if address != 0 && current.address() != address {
                // Audio endpoints and maybe Sonar's local server: read without the gate.
                let output = gate.unlocked(|| crate::app_core::audio_routes::is_default_output(address));
                if gate.disposed || !self.session().is_some_and(|s| Arc::ptr_eq(&s, &current)) {
                    log::info("conn", "link decision: the session changed meanwhile, nothing to do");
                    return;
                }
                if output == 1 {
                    self.follow_locked(&mut gate, address, "link up as the default output");
                    return;
                }
                log::info(
                    "follow",
                    format!(
                        "link up {}: not the default output (result {output}), keeping session={}",
                        mac::format(address),
                        describe(Some(&current))
                    ),
                );
            }
            log::info("conn", "link decision: a session is attached, nothing to do");
            return;
        }
        let last = self.settings.last_used();
        if self.can_auto_attach(last)
            && self.attach_locked(
                &mut gate,
                last,
                if address == 0 { "startup last-used" } else { "link-up last-used" },
                false,
            )
        {
            return;
        }
        let candidate = if address != 0 { address } else { self.link.first_up() };
        if candidate != last && self.can_auto_attach(candidate) {
            self.attach_locked(&mut gate, candidate, if address == 0 { "startup first-up" } else { "link-up" }, false);
        } else {
            log::info(
                "conn",
                format!(
                    "link decision: nothing more to attach (candidate={} idle={:?}, lastUsed={} idle={:?}, retry pending={})",
                    mac::format(candidate),
                    self.get_idle(candidate),
                    mac::format(last),
                    self.get_idle(last),
                    csharp_bool(gate.retries.contains_key(&candidate) || gate.retries.contains_key(&last))
                ),
            );
        }
    }

    // Never pages.
    fn follow_locked(&self, gate: &mut GateGuard<'_>, address: u64, why: &str) {
        gate.wait_open();
        if self.session().is_some_and(|s| s.address() == address) {
            log::info("follow", format!("{} ({why}): already attached", mac::format(address)));
            return;
        }
        if !self.link.is_up(address) {
            log::info(
                "follow",
                format!("{} ({why}): link not up, keeping session={}", mac::format(address), describe(self.session().as_ref())),
            );
            return;
        }
        if self.get_idle(address) == IdleReason::UserDisconnected {
            log::info(
                "follow",
                format!(
                    "{} ({why}): user disconnected, keeping session={}",
                    mac::format(address),
                    describe(self.session().as_ref())
                ),
            );
            return;
        }
        log::info(
            "follow",
            format!("{} ({why}): switching from session={}", mac::format(address), describe(self.session().as_ref())),
        );
        if self.session().is_some() {
            self.detach_locked(gate, "follow default output");
        }
        self.attach_locked(gate, address, "follow default output", true);
    }

    fn can_auto_attach(&self, address: u64) -> bool {
        address != 0 && self.link.is_up(address) && self.get_idle(address) == IdleReason::None
    }

    fn can_retry(&self, address: u64) -> bool {
        self.link.is_up(address) && self.get_idle(address) != IdleReason::UserDisconnected
    }

    /// Case lid opened or a bud left the case: as on iPhone and Mac, a held-back pair whose link is up is attached.
    /// Called on the BLE thread; returns at once.
    pub fn on_case_opened(&self, address: u64) {
        if self.get_idle(address) != IdleReason::None && self.link.is_up(address) {
            let me = self.arc();
            spawn(move || me.release_on_case_opened(address));
        }
    }

    fn release_on_case_opened(&self, address: u64) {
        {
            let gate = self.gate();
            if gate.disposed || self.get_idle(address) == IdleReason::None || !self.link.is_up(address) {
                return;
            }
            self.set_idle(address, IdleReason::None, "lid opened or bud out of case");
        }
        self.on_link_async(address);
    }

    // One attempt now; on failure the next retry is scheduled. new_series restarts the retry count.
    fn attach_locked(&self, gate: &mut GateGuard<'_>, address: u64, reason: &str, new_series: bool) -> bool {
        if new_series {
            self.remove_retry_locked(gate, address);
        }
        if self.try_attach_locked(gate, address, reason) {
            return true;
        }
        self.schedule_retry_locked(gate, address);
        false
    }

    /// A retry is pending, as opposed to waiting for a first attach.
    pub fn is_retrying(&self, address: u64) -> bool {
        self.retrying.lock().unwrap().contains(&address)
    }

    fn set_retry_locked(&self, gate: &mut Gate, address: u64, retry: AttachRetry) {
        gate.retries.insert(address, retry);
        self.retrying.lock().unwrap().insert(address);
    }

    fn remove_retry_locked(&self, gate: &mut Gate, address: u64) {
        gate.retries.remove(&address);
        self.retrying.lock().unwrap().remove(&address);
    }

    // Replaces any pending retry; after the fast series the pair is marked AttachGaveUp and retried slowly.
    fn schedule_retry_locked(&self, gate: &mut GateGuard<'_>, address: u64) {
        if gate.disposed || !self.can_retry(address) {
            self.remove_retry_locked(gate, address);
            log::info(
                "conn",
                format!(
                    "attach {}: no retry (linkUp={}, idle={:?})",
                    mac::format(address),
                    csharp_bool(self.link.is_up(address)),
                    self.get_idle(address)
                ),
            );
            return;
        }
        if !gate.retries.contains_key(&address) {
            self.set_retry_locked(gate, address, AttachRetry::default());
        }
        // A successful attach keeps the entry (its no-report count) but not the "retrying" mark.
        self.retrying.lock().unwrap().insert(address);
        let delay;
        if gate.retries[&address].attempts >= RETRY_DELAYS.len() {
            if self.get_idle(address) != IdleReason::AttachGaveUp {
                log::warn(
                    "conn",
                    format!(
                        "attach {}: all {} fast retries failed with the link up; retrying every {} s",
                        mac::format(address),
                        RETRY_DELAYS.len(),
                        SLOW_RETRY_DELAY.as_secs()
                    ),
                );
                self.set_idle(address, IdleReason::AttachGaveUp, "retries exhausted");
                self.attach_other_up_locked(gate, address);
            }
            delay = SLOW_RETRY_DELAY;
        } else {
            let retry = gate.retries.get_mut(&address).unwrap();
            delay = RETRY_DELAYS[retry.attempts];
            retry.attempts += 1;
        }
        gate.retry_serial += 1;
        let serial = gate.retry_serial;
        // attach_other_up_locked may have replaced the series (a fallback attach of this pair is excluded, so it
        // stays; the entry exists).
        let Some(retry) = gate.retries.get_mut(&address) else {
            return;
        };
        retry.serial = serial;
        log::info(
            "conn",
            format!(
                "attach {}: retry {}/{} in {} ms",
                mac::format(address),
                retry.attempts,
                RETRY_DELAYS.len(),
                delay.as_millis()
            ),
        );
        let me = self.arc();
        spawn(move || me.retry_async(address, serial, delay));
    }

    fn retry_async(&self, address: u64, serial: i64, delay: Duration) {
        thread::sleep(delay);
        let mut gate = self.gate();
        let Some(retry) = gate.retries.get(&address).filter(|r| r.serial == serial) else {
            log::info("conn", format!("attach {}: retry superseded", mac::format(address)));
            return;
        };
        let reason = format!("retry {}/{}", retry.attempts, RETRY_DELAYS.len());
        if let Some(session) = self.session() {
            log::info(
                "conn",
                format!("attach {}: {reason} skipped, session={}", mac::format(address), describe(Some(&session))),
            );
            // Its next link-up or a user Connect starts a new series; until then it is not "reconnecting".
            self.remove_retry_locked(&mut gate, address);
            return;
        }
        if gate.disposed || !self.can_retry(address) {
            log::info(
                "conn",
                format!(
                    "attach {}: {reason} stopped (linkUp={}, idle={:?})",
                    mac::format(address),
                    csharp_bool(self.link.is_up(address)),
                    self.get_idle(address)
                ),
            );
            self.remove_retry_locked(&mut gate, address);
            return;
        }
        if !self.try_attach_locked(&mut gate, address, &reason) {
            self.schedule_retry_locked(&mut gate, address);
        }
    }

    fn try_attach_locked(&self, gate: &mut GateGuard<'_>, address: u64, reason: &str) -> bool {
        gate.wait_open();
        if gate.disposed {
            return false;
        }
        if let Some(session) = self.session() {
            // Another attach finished while this one waited.
            log::info("conn", format!("attach {} ({reason}): session={} already", mac::format(address), describe(Some(&session))));
            return session.address() == address;
        }
        if !self.link.is_listed(address) {
            log::warn("conn", format!("attach {} ({reason}): no AAP service device", mac::format(address)));
            return false;
        }
        // The open takes up to 17 s (busy pipe, hello, the AirPods' reply): done without the gate.
        gate.opening = true;
        let detaches = gate.detaches;
        let (stream, error) = gate.unlocked(|| service_pipes::open_aap(address));
        gate.opening = false;
        self.gate_opened.notify_all();
        // Decisions made meanwhile win: exit, another session, a detach (switch or Disconnect), or the link gone.
        let superseded = if gate.disposed {
            Some("exiting".to_string())
        } else if let Some(session) = self.session() {
            Some(format!("session={} meanwhile", mac::format(session.address())))
        } else if gate.detaches != detaches {
            Some("detached meanwhile".to_string())
        } else if self.get_idle(address) == IdleReason::UserDisconnected {
            Some("disconnected by the user meanwhile".to_string())
        } else {
            None
        };
        if let Some(why) = superseded {
            log::info("conn", format!("attach {} ({reason}): not installed, {why}", mac::format(address)));
            if let Some(stream) = stream {
                stream.dispose();
            }
            return false;
        }
        let Some(stream) = stream else {
            log::warn(
                "conn",
                format!(
                    "attach {} ({reason}): open failed, Win32 error {error}, linkUp={}",
                    mac::format(address),
                    csharp_bool(self.link.is_up(address))
                ),
            );
            if error == native::ERROR_DEVICE_NOT_CONNECTED as i32 {
                // The service sees no ACL: correct a stale "up" so the next real link-up raises an event again.
                self.link.recheck(address);
            }
            return false;
        };
        log::info("conn", format!("attach {} ({reason}): opened", mac::format(address)));
        // Before the session reads the remembered capabilities and pod-saved settings.
        self.check_pairing(address);
        let session = AapSession::new(address, stream, self.settings.clone(),self.link.product_id(address));
        self.seed_host_settings(address, session.state().model_number().as_deref());
        if let Some(previous) = self.reattaching.lock().unwrap().clone().filter(|p| p.address() == address) {
            session.carry_over(&previous);
        }
        let me = self.me.clone();
        let weak_session = Arc::downgrade(&session);
        session.add_changed(Box::new(move |change| {
            let (Some(me), Some(session)) = (me.upgrade(), weak_session.upgrade()) else {
                return;
            };
            if has(change, DeviceChange::IDENTITY) {
                me.save_model(&session);
            }
            if has(change, DeviceChange::IDENTITY | DeviceChange::KEYS | DeviceChange::CAPABILITIES) {
                me.raise_devices_changed();
            }
        }));
        self.set_session(Some(session.clone()));
        // Attached: a pending retry is moot and the pair no longer shows as reconnecting. The entry stays: its counts
        // bound open-then-fail loops until the session is Ready (watch_async).
        if let Some(retry) = gate.retries.get_mut(&address) {
            retry.serial = 0;
        }
        self.retrying.lock().unwrap().remove(&address);
        if let Err(e) = self.settings.set_last_used(address) {
            // Kept in memory and written with the next settings change; the attach goes on.
            log::warn("conn", format!("lastUsed not saved: {e}"));
        }
        self.set_idle(address, IdleReason::None, "attached");
        for handler in self.attached.handlers() {
            handler(&session);
        }
        session.start();
        let me = self.arc();
        let watched = session.clone();
        spawn(move || me.watch_async(watched));
        let me = self.arc();
        spawn(move || me.apply_hands_free_on_attach(address));
        self.raise_devices_changed();
        true
    }

    fn detach_locked(&self, gate: &mut Gate, reason: &str) {
        let Some(session) = self.session() else {
            return;
        };
        log::info(
            "conn",
            format!("detach {} ({reason}), status={:?}", mac::format(session.address()), session.state().status()),
        );
        self.set_session(None);
        gate.detaches += 1;
        // A completed initial report ends a run of sessions without one (reattach_after_no_report_locked).
        if session.state().initial_report_done()
            && let Some(retry) = gate.retries.get_mut(&session.address())
        {
            retry.no_reports = 0;
        }
        session.dispose_async();
        for handler in self.detached.handlers() {
            handler(&session);
        }
        self.raise_devices_changed();
    }

    // Session ended on its own: with the link still up the same pair is retried (the count restarts only after
    // Ready, so open-then-fail loops stay bounded); otherwise another pair is tried.
    fn watch_async(&self, session: Arc<AapSession>) {
        let end = session.completion();
        let address = session.address();
        log::info(
            "conn",
            format!("session {} ended: {end:?}, status={:?}", mac::format(address), session.state().status()),
        );
        if end == SessionEnd::Closed {
            return;
        }
        let mut gate = self.gate();
        if !self.session().is_some_and(|s| Arc::ptr_eq(&s, &session)) {
            log::info("conn", "session end: already detached");
            return;
        }
        let ready = session.state().status() == SessionStatus::Ready;
        let reattach = end == SessionEnd::NoInitialReport && self.can_auto_attach(address);
        if reattach {
            // Shown (shown_session) until the re-attach ends, so the UI never sees the pair detached in between.
            *self.reattaching.lock().unwrap() = Some(session.clone());
        }
        self.detach_locked(
            &mut gate,
            match end {
                SessionEnd::LinkLost => "read error 1167",
                SessionEnd::NoInitialReport => "no initial report",
                _ => "read error",
            },
        );
        if reattach {
            self.reattach_after_no_report_locked(&mut gate, address);
            return;
        }
        if self.can_auto_attach(address) {
            log::info(
                "conn",
                format!(
                    "session end with the link still up (end={end:?}, wasReady={}): retrying attach",
                    csharp_bool(ready)
                ),
            );
            if ready {
                self.remove_retry_locked(&mut gate, address);
            }
            self.schedule_retry_locked(&mut gate, address);
            return;
        }
        log::info(
            "conn",
            format!(
                "session end: no retry (linkUp={}, idle={:?}), trying other pairs",
                csharp_bool(self.link.is_up(address)),
                self.get_idle(address)
            ),
        );
        self.attach_other_up_locked(&mut gate, address);
    }

    // Reopens only the AAP session (the audio link stays up), at most NO_REPORT_SESSIONS in a row, then marks the pair
    // AttachGaveUp without slow retries. Counted in AttachRetry, so every new retry series restarts the count.
    fn reattach_after_no_report_locked(&self, gate: &mut GateGuard<'_>, address: u64) {
        if !gate.retries.contains_key(&address) {
            self.set_retry_locked(gate, address, AttachRetry::default());
        }
        let no_reports = {
            let retry = gate.retries.get_mut(&address).unwrap();
            retry.no_reports += 1;
            retry.no_reports
        };
        if no_reports >= NO_REPORT_SESSIONS {
            log::warn(
                "conn",
                format!(
                    "attach {}: no initial report in {NO_REPORT_SESSIONS} sessions in a row; giving up",
                    mac::format(address)
                ),
            );
            *self.reattaching.lock().unwrap() = None;
            self.remove_retry_locked(gate, address);
            self.set_idle(address, IdleReason::AttachGaveUp, "no initial report");
            self.attach_other_up_locked(gate, address);
            return;
        }
        let attached = self.attach_locked(
            gate,
            address,
            &format!("no initial report, session {}/{NO_REPORT_SESSIONS}", no_reports + 1),
            false,
        );
        *self.reattaching.lock().unwrap() = None;
        if !attached {
            // Opening failed: the pair now shows as detached while the fast retries run.
            self.raise_devices_changed();
        }
    }

    // Attaches another pair whose link is already up (last-used first), skipping held-back pairs. Never pages.
    fn attach_other_up_locked(&self, gate: &mut GateGuard<'_>, excluded: u64) {
        if self.session().is_some() || gate.disposed {
            return;
        }
        let last = self.settings.last_used();
        if last != excluded && self.can_auto_attach(last) && self.attach_locked(gate, last, "fallback last-used", true) {
            return;
        }
        for device in self.link.snapshot() {
            let LinkDevice { address, .. } = device;
            if address != excluded
                && address != last
                && self.can_auto_attach(address)
                && self.attach_locked(gate, address, "fallback", true)
            {
                return;
            }
        }
        log::info("conn", format!("fallback: no other pair to attach (excluded {})", mac::format(excluded)));
    }

    // Persists the 0x1D model so the device list shows it while the pair is not attached.
    fn save_model(&self, session: &AapSession) {
        let (Some(number), Some(name)) = (session.state().model_number(), session.state().model_name()) else {
            return;
        };
        if let Err(e) = self.settings.set_model(session.address(), DeviceModel { number, name }) {
            // Cosmetic data only; retried on the next attach.
            log::warn("conn", format!("model not saved: {e}"));
        }
    }

    fn apply_hands_free_on_attach(&self, address: u64) {
        // Set on the set_enabled thread before Windows changes the service.
        let changing = AtomicBool::new(false);
        let settings = self.settings.get(address);
        let hd_voice = self.hd_voice_on(address, &settings);
        self.raise_hd_voice_changed(address, hd_voice);
        let on_changing = || {
            if !changing.swap(true, Ordering::SeqCst) {
                self.raise_hands_free_changing(address, true);
            }
        };
        if let Err(e) = apply_hands_free(address, settings.disable_hands_free || hd_voice, Some(&on_changing), 1, 750) {
            log::warn("conn", format!("hands-free on attach failed: {e}"));
            for handler in self.hands_free_failed.handlers() {
                handler(address, &e);
            }
        }
        if changing.load(Ordering::SeqCst) {
            self.raise_hands_free_changing(address, false);
        }
    }

    fn get_idle(&self, address: u64) -> IdleReason {
        self.idle.lock().unwrap().idle.get(&address).copied().unwrap_or_default()
    }

    fn set_idle(&self, address: u64, reason: IdleReason, why: &str) {
        let previous;
        {
            let mut idle = self.idle.lock().unwrap();
            previous = idle.idle.get(&address).copied().unwrap_or_default();
            if previous == reason {
                return;
            }
            if reason == IdleReason::None {
                idle.idle.remove(&address);
            } else {
                idle.idle.insert(address, reason);
            }
        }
        log::info("conn", format!("{}: idle {previous:?} -> {reason:?} ({why})", mac::format(address)));
        self.raise_devices_changed();
    }

    // Completed by on_link_changed when the pair's link goes down; registered before the disconnect request.
    fn wait_for_link_down(&self, address: u64) -> Signal {
        self.idle.lock().unwrap().link_down_waits.entry(address).or_default().clone()
    }
}

// Retries the transient errors Windows reports right after a connect, or for a second or two after a disable.
fn apply_hands_free(
    address: u64,
    disable: bool,
    changing: Option<&dyn Fn()>,
    retries: i32,
    retry_delay_ms: u64,
) -> Result<(), HandsFreeError> {
    log::info("conn", format!("hands-free {}: {}", mac::format(address), if disable { "disable" } else { "enable" }));
    let mut attempt = 1;
    loop {
        match hands_free::set_enabled(address, !disable, changing) {
            Ok(()) => break,
            Err(HandsFreeError::Win32 { native_error_code, .. })
                if attempt <= retries
                    && [native::ERROR_SERVICE_DOES_NOT_EXIST, native::ERROR_NOT_FOUND, native::ERROR_INVALID_PARAMETER]
                        .contains(&(native_error_code as u32)) =>
            {
                log::info(
                    "conn",
                    format!("hands-free: error {native_error_code}, retry {attempt}/{retries} in {retry_delay_ms} ms"),
                );
                thread::sleep(Duration::from_millis(retry_delay_ms));
            }
            Err(e) => return Err(e),
        }
        attempt += 1;
    }
    log::info("conn", "hands-free applied");
    Ok(())
}

fn csharp_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

fn mic_mode_name(mode: MicMode) -> &'static str {
    mode.name()
}

// ---- One-shot signal and timer ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SignalState {
    Pending,
    Set,
    Cancelled,
}

/// Why `Signal::wait` returned without the signal being set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SignalError {
    Timeout,
    Cancelled,
}

/// A one-shot completion: set or cancelled once, waited by any thread.
#[derive(Clone)]
pub struct Signal(Arc<(Mutex<SignalState>, Condvar)>);

impl Default for Signal {
    fn default() -> Self {
        Self::new()
    }
}

impl Signal {
    pub fn new() -> Self {
        Self(Arc::new((Mutex::new(SignalState::Pending), Condvar::new())))
    }

    /// Task.CompletedTask.
    pub fn completed() -> Self {
        let signal = Self::new();
        signal.try_set_result();
        signal
    }

    fn finish(&self, state: SignalState) -> bool {
        let mut current = self.0.0.lock().unwrap();
        if *current != SignalState::Pending {
            return false;
        }
        *current = state;
        self.0.1.notify_all();
        true
    }

    pub fn try_set_result(&self) -> bool {
        self.finish(SignalState::Set)
    }

    pub fn try_set_canceled(&self) -> bool {
        self.finish(SignalState::Cancelled)
    }

    /// Set or cancelled.
    pub fn is_completed(&self) -> bool {
        *self.0.0.lock().unwrap() != SignalState::Pending
    }

    pub fn ptr_eq(&self, other: &Signal) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Waits until set (Ok), cancelled, or `timeout` (None = no limit) passed.
    pub fn wait(&self, timeout: Option<Duration>) -> Result<(), SignalError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut state = self.0.0.lock().unwrap();
        loop {
            match *state {
                SignalState::Set => return Ok(()),
                SignalState::Cancelled => return Err(SignalError::Cancelled),
                SignalState::Pending => {}
            }
            match deadline {
                None => state = self.0.1.wait(state).unwrap(),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(SignalError::Timeout);
                    }
                    state = self.0.1.wait_timeout(state, deadline - now).unwrap().0;
                }
            }
        }
    }
}

struct TimerState {
    due: Option<Instant>,
    disposed: bool,
}

/// A one-shot System.Threading.Timer: `change(Some(delay))` arms it, `change(None)` disarms it; the callback runs on
/// the timer's own thread, without the timer's lock, so it may call `change`.
pub struct ThreadTimer {
    shared: Arc<(Mutex<TimerState>, Condvar)>,
}

impl ThreadTimer {
    pub fn new(callback: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new((Mutex::new(TimerState { due: None, disposed: false }), Condvar::new()));
        let worker = shared.clone();
        thread::spawn(move || {
            let (lock, wake) = &*worker;
            let mut state = lock.lock().unwrap();
            loop {
                if state.disposed {
                    return;
                }
                match state.due {
                    None => state = wake.wait(state).unwrap(),
                    Some(due) => {
                        let now = Instant::now();
                        if now < due {
                            state = wake.wait_timeout(state, due - now).unwrap().0;
                            continue;
                        }
                        state.due = None;
                        drop(state);
                        callback();
                        state = lock.lock().unwrap();
                    }
                }
            }
        });
        Self { shared }
    }

    pub fn change(&self, due: Option<Duration>) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap();
        if state.disposed {
            return;
        }
        state.due = due.map(|d| Instant::now() + d);
        wake.notify_all();
    }

    /// No callback starts after this returns (one already running may finish).
    pub fn dispose(&self) {
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap().disposed = true;
        wake.notify_all();
    }
}

impl Drop for ThreadTimer {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_without_the_gate_lets_other_decisions_in_and_holds_back_attaches() {
        let dir = std::env::temp_dir().join(format!("near-gate-test-{}", std::process::id()));
        let manager = ConnectionManager::new(&Arc::new(SettingsStore::with_directory(dir.clone())));
        let (opened, open) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let opener = manager.clone();
        let opening = thread::spawn(move || {
            let mut gate = opener.gate();
            gate.opening = true;
            gate.unlocked(|| {
                opened.send(()).unwrap();
                finished.recv().unwrap();
            });
            gate.opening = false;
            opener.gate_opened.notify_all();
        });
        open.recv().unwrap();
        // A detach or link decision gets the gate while the open runs.
        manager.gate().detaches += 1;
        let waiter = manager.clone();
        let attach = thread::spawn(move || {
            let mut gate = waiter.gate();
            gate.wait_open();
            gate.detaches
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!attach.is_finished());
        done.send(()).unwrap();
        opening.join().unwrap();
        assert_eq!(attach.join().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
