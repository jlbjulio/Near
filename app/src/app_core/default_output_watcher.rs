//! Default-output follow: with several AirPods pairs linked, the session goes to the pair that is the default Windows
//! playback device (`audio_routes::is_default_output`, which sees through SteelSeries Sonar) and switches when Windows
//! switches. A default output that is not a linked
//! pair keeps the current session; a pair the user disconnected is never attached
//! (`ConnectionManager::follow_default_output_async`). Never pages. The IMMNotificationClient callback only flags the
//! change and starts one worker thread, which waits `COALESCE_DELAY` (Windows raises one callback per role for each
//! change) and then decides once. Endpoint changes, a new session and an audio service restart also run the lost-output
//! heal. Attaching also schedules a delayed stereo check, including for links already up at startup.
//! Create before `ConnectionManager::start`; dispose on exit (same thread).
use crate::app_core::{
    aap_session::AapSession,
    audio_routes,
    connection_manager::{ConnectionManager, IdleReason},
    log, mac,
    native::{self, Agile},
    service_status::watch_service_running,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        Media::Audio::{
            DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator,
            IMMNotificationClient, IMMNotificationClient_Impl, eConsole, eMultimedia, eRender,
        },
        System::Com::CLSCTX_ALL,
    },
    core::{HRESULT, PCWSTR, implement},
};

const COALESCE_DELAY: Duration = Duration::from_millis(250);
// A lost output must still be lost after this, so endpoints Windows is still rebuilding are not mistaken for it.
const LOST_RECHECK: Duration = Duration::from_secs(3);
// At most one audio reconnect per this period, so a device that stays broken never loops.
const HEAL_INTERVAL: Duration = Duration::from_secs(60);
// Windows connects a pair's stereo audio about a second after a link it made itself.
const STEREO_GRACE: Duration = Duration::from_secs(12);
// A pair without a connected stereo output is checked again every this often.
const STEREO_RECHECK: Duration = Duration::from_secs(5);
// How long a connect request is given before the next one. On a link the AirPods made, Windows rejects their stream
// configuration (AirPods Max send an AAC one with two object types set), opens its own stream 6 to 10 s after the link
// came up, and shows the output as connected up to 21 s after that when the pair's Hands-Free is not connected.
const STEREO_CONNECT_WAIT: Duration = Duration::from_secs(40);
// Connect requests per link-up.
const STEREO_CONNECTS: u32 = 3;
#[derive(Default)]
struct State {
    // The default output changed: follow it.
    follow: bool,
    // Check the attached pair's output.
    heal: bool,
    running: bool,
    disposed: bool,
}

#[derive(Default)]
struct StereoCheck {
    revision: u64,
    completed: bool,
}

impl StereoCheck {
    fn link_changed(&mut self) {
        self.revision += 1;
        self.completed = false;
    }

    fn schedule(&mut self) -> Option<u64> {
        if self.completed {
            return None;
        }
        self.revision += 1;
        Some(self.revision)
    }

    fn pending(&self, revision: u64) -> bool {
        self.revision == revision && !self.completed
    }

    fn complete(&mut self, revision: u64) -> bool {
        if !self.pending(revision) {
            return false;
        }
        self.completed = true;
        true
    }
}

pub struct DefaultOutputWatcher {
    me: Weak<DefaultOutputWatcher>,
    connections: Arc<ConnectionManager>,
    lock: Mutex<State>,
    // Replaced after an audio service restart. Both objects are agile.
    registration: Mutex<Option<(Agile<IMMDeviceEnumerator>, Agile<IMMNotificationClient>)>>,
    // The audio service watch reported once (its first report is the service already running at start).
    audio_service_seen: AtomicBool,
    last_heal: Mutex<Option<Instant>>,
    stereo_checks: Mutex<HashMap<u64, StereoCheck>>,
}

impl DefaultOutputWatcher {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let watcher = Arc::new_cyclic(|me: &Weak<DefaultOutputWatcher>| Self {
            me: me.clone(),
            connections: connections.clone(),
            lock: Mutex::new(State::default()),
            registration: Mutex::new(None),
            audio_service_seen: AtomicBool::new(false),
            last_heal: Mutex::new(None),
            stereo_checks: Mutex::new(HashMap::new()),
        });
        let owner = Arc::downgrade(&watcher);
        connections.add_link_changed(move |address, up| {
            if let Some(watcher) = owner.upgrade() {
                watcher.on_link_changed(address, up);
            }
        });
        let owner = Arc::downgrade(&watcher);
        connections.add_attached(move |session| {
            if let Some(watcher) = owner.upgrade() {
                watcher.request(false);
                watcher.schedule_stereo(session);
            }
        });
        match watcher.register() {
            Ok(()) => log::info("follow", "following the default output"),
            Err(e) => log::warn("follow", format!("default output not followed: error 0x{:08X}", e.code().0)),
        }
        let owner = Arc::downgrade(&watcher);
        watch_service_running("Audiosrv", move || {
            if let Some(watcher) = owner.upgrade() {
                watcher.on_audio_service_running();
            }
        });
        watcher
    }

    // Registers a new notification client and drops the previous one, if any.
    fn register(&self) -> windows::core::Result<()> {
        let enumerator = native::create_enumerator()?;
        let client: IMMNotificationClient = NotificationClient { owner: self.me.clone() }.into();
        let mut registration = self.registration.lock().unwrap();
        // Dispose takes the registration after setting this, so a client registered here is always dropped.
        if self.lock.lock().unwrap().disposed {
            return Ok(());
        }
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        if let Some((old_enumerator, old_client)) = registration.replace((Agile(enumerator), Agile(client))) {
            let _ = unsafe { old_enumerator.0.UnregisterEndpointNotificationCallback(&old_client.0) };
        }
        Ok(())
    }

    // On the watch thread. A restarted audio service may not call the clients registered with the old one, and the
    // pair's output may be the lost kind the heal repairs.
    fn on_audio_service_running(&self) {
        if !self.audio_service_seen.swap(true, Ordering::SeqCst) && self.registration.lock().unwrap().is_some() {
            return;
        }
        log::info("follow", "audio service started: registering again");
        if let Err(e) = native::ensure_mta().and_then(|_| self.register()) {
            log::warn("follow", format!("default output not followed: error 0x{:08X}", e.code().0));
        }
        self.request(true);
    }

    pub fn dispose(&self) {
        {
            let mut state = self.lock.lock().unwrap();
            if state.disposed {
                return;
            }
            state.disposed = true;
        }
        let Some((enumerator, client)) = self.registration.lock().unwrap().take() else {
            return;
        };
        let hr = match unsafe { enumerator.0.UnregisterEndpointNotificationCallback(&client.0) } {
            Ok(()) => HRESULT(0),
            Err(e) => e.code(),
        };
        log::info("follow", format!("stopped, unregister 0x{:08X}", hr.0));
    }

    // On an audio service thread: flag and return at once.
    fn on_default_device_changed(&self, flow: EDataFlow, role: ERole) {
        if flow == eRender && (role == eConsole || role == eMultimedia) {
            self.request(true);
        }
    }

    // A heal always, and a follow when `follow`; returns at once.
    fn request(&self, follow: bool) {
        {
            let mut state = self.lock.lock().unwrap();
            if state.disposed {
                return;
            }
            state.follow |= follow;
            state.heal = true;
            if state.running {
                return;
            }
            state.running = true;
        }
        self.spawn_run();
    }

    fn spawn_run(&self) {
        let me = self.me.clone();
        std::thread::spawn(move || {
            if let Some(me) = me.upgrade() {
                me.run();
            }
        });
    }

    fn run(&self) {
        std::thread::sleep(COALESCE_DELAY);
        // A panic in a pass ends the series; the check below still runs.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            while let Some(follow) = self.take_pending() {
                if follow {
                    self.follow();
                }
                self.heal();
            }
        }));
        // A change that came after the last pass (or after a failed one) starts a new worker.
        let again;
        {
            let mut state = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            again = (state.follow || state.heal) && !state.disposed;
            state.running = again;
        }
        if again {
            self.spawn_run();
        }
    }

    // Some(whether to follow too) when a pass is due.
    fn take_pending(&self) -> Option<bool> {
        let mut state = self.lock.lock().unwrap();
        if !(state.follow || state.heal) || state.disposed {
            return None;
        }
        let follow = state.follow;
        state.follow = false;
        state.heal = false;
        Some(follow)
    }

    fn follow(&self) {
        let attached = self.connections.session().map_or(0, |s| s.address());
        let attached_text = if attached == 0 { "none".to_string() } else { mac::format(attached) };
        for device in self.connections.get_devices() {
            if !device.link_up {
                continue;
            }
            let result = audio_routes::is_default_output(device.address);
            if result < 0 {
                log::warn(
                    "follow",
                    format!("{}: default output check error 0x{:08X}", mac::format(device.address), result),
                );
                continue;
            }
            if result == 0 {
                continue;
            }
            if device.address == attached {
                log::info("follow", format!("default output is the attached pair {attached_text}, nothing to do"));
                return;
            }
            log::info(
                "follow",
                format!("default output is {}, session={attached_text}: following", mac::format(device.address)),
            );
            self.connections.follow_default_output_async(device.address);
            return;
        }
        log::info("follow", format!("default output is not a linked pair, keeping session={attached_text}"));
    }

    // When Windows' audio service hangs and restarts, the attached pair's output can stay listed but unusable (no sound,
    // volume unreadable) until the pair reconnects. Cycling the pair's audio service in Windows rebuilds that output
    // while the link and the session stay up.
    fn heal(&self) {
        let Some(address) = self.connections.session().map(|s| s.address()) else {
            return;
        };
        if !pair_output_lost(address) {
            return;
        }
        std::thread::sleep(LOST_RECHECK);
        if self.lock.lock().unwrap().disposed
            || self.connections.session().map(|s| s.address()) != Some(address)
            || !pair_output_lost(address)
        {
            return;
        }
        if self.last_heal.lock().unwrap().is_some_and(|t| t.elapsed() < HEAL_INTERVAL) {
            log::warn("follow", format!("{}: output still lost, already reconnected within a minute", mac::format(address)));
            return;
        }
        log::warn("follow", format!("{}: Windows lost the pair's audio output; reconnecting its audio", mac::format(address)));
        let Some((off, on)) = native::reconnect_a2dp(address) else {
            log::info("follow", "audio reconnect not done: pair not found or just reconnected");
            return;
        };
        // Counted only once a reconnect really ran, so a skipped one does not hold the next back for a minute.
        *self.last_heal.lock().unwrap() = Some(Instant::now());
        log::info("follow", format!("audio reconnect: off={off} on={on}, output lost now={}", pair_output_lost(address)));
    }

    // Invalidate delayed checks when the underlying Bluetooth link changes.
    fn on_link_changed(&self, address: u64, up: bool) {
        self.stereo_checks.lock().unwrap().entry(address).or_default().link_changed();
        if up && let Some(session) = self.connections.session().filter(|session| session.address() == address) {
            self.schedule_stereo(&session);
        }
    }

    fn schedule_stereo(&self, session: &Arc<AapSession>) {
        let Some(revision) = self.stereo_checks.lock().unwrap().entry(session.address()).or_default().schedule() else {
            return;
        };
        let me = self.me.clone();
        let session = Arc::downgrade(session);
        std::thread::spawn(move || {
            std::thread::sleep(STEREO_GRACE);
            if let (Some(me), Some(session)) = (me.upgrade(), session.upgrade()) {
                me.check_stereo(&session, revision);
            }
        });
    }

    fn stereo_check_pending(&self, session: &Arc<AapSession>, revision: u64) -> bool {
        let address = session.address();
        !self.lock.lock().unwrap().disposed
            && self.stereo_checks.lock().unwrap().get(&address).is_some_and(|check| check.pending(revision))
            && self.connections.session().is_some_and(|current| Arc::ptr_eq(&current, session))
            && self.connections.get_devices().iter().any(|d| d.address == address && d.link_up && d.idle == IdleReason::None)
    }

    fn complete_stereo_check(&self, address: u64, revision: u64) -> bool {
        self.stereo_checks.lock().unwrap().get_mut(&address).is_some_and(|check| check.complete(revision))
    }

    // A pair can be linked without stereo audio in Windows, silent until the next reconnect: Windows rejected the stream
    // the AirPods set up and opened none of its own. Windows is asked to connect the stereo audio, which opens the stream
    // from its side and does nothing when it is open already; the request is repeated while the output stays missing.
    // The pair's audio service is not cycled for this: that closes a stream Windows may just have opened, Windows opens
    // no other afterwards, and the output it creates again can come up with a format the stream does not take. It is
    // cycled only when the pair has no stereo output to send the request to.
    fn check_stereo(&self, session: &Arc<AapSession>, revision: u64) {
        let address = session.address();
        let name = mac::format(address);
        for attempt in 0..=STEREO_CONNECTS {
            let patience = if attempt == 0 { STEREO_RECHECK } else { STEREO_CONNECT_WAIT };
            if !self.stereo_missing(session, revision, patience) {
                return;
            }
            if attempt == STEREO_CONNECTS {
                break;
            }
            log::warn(
                "follow",
                format!(
                    "{name}: linked but Windows has no stereo audio for it; asking Windows to connect it ({}/{STEREO_CONNECTS})",
                    attempt + 1
                ),
            );
            let mut hr = native::connect_stereo_audio(address);
            if hr == native::NO_AUDIO_FILTER {
                // No output to ask through: the cycle creates it again.
                match native::reconnect_a2dp_if(address, || self.stereo_check_pending(session, revision)) {
                    Some((off, on)) => log::info("follow", format!("no stereo output: audio service cycled, off={off} on={on}")),
                    None => log::info("follow", "no stereo output: cycle skipped (stale check, pair not found, or just reconnected)"),
                }
                if !self.stereo_check_pending(session, revision) {
                    return;
                }
                std::thread::sleep(STEREO_RECHECK);
                hr = native::connect_stereo_audio(address);
            }
            log::info("follow", format!("stereo audio connect request: 0x{hr:08X}"));
        }
        if self.complete_stereo_check(address, revision) {
            log::warn("follow", format!("{name}: still no stereo audio; giving up until the next link-up"));
        }
    }

    // True when the pair is still linked without stereo audio after `patience`; looks every STEREO_RECHECK meanwhile. A
    // check that found the audio connected, or the pair's stereo service turned off, is completed here.
    fn stereo_missing(&self, session: &Arc<AapSession>, revision: u64, patience: Duration) -> bool {
        let address = session.address();
        let started = Instant::now();
        loop {
            if !self.stereo_check_pending(session, revision) {
                return false;
            }
            let connected = audio_routes::stereo_output_connected(address);
            if connected == Some(true) {
                self.complete_stereo_check(address, revision);
                return false;
            }
            if started.elapsed() < patience {
                std::thread::sleep(STEREO_RECHECK);
                continue;
            }
            // No output at all is as silent as a disconnected one, unless the user turned the pair's stereo service off
            // (its entry is then gone), which a reconnect would undo.
            if connected.is_none() && !native::has_present_service_entry(address, &native::A2DP_SINK) {
                self.complete_stereo_check(address, revision);
                return false;
            }
            return true;
        }
    }
}

/// The pair has an active playback endpoint that Windows cannot open because the device behind it is gone.
fn pair_output_lost(address: u64) -> bool {
    let run = || -> windows::core::Result<bool> {
        native::ensure_mta()?;
        let Some(container) = native::find_container_id(address)? else {
            return Ok(false);
        };
        let enumerator = native::create_enumerator()?;
        let endpoints = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        for i in 0..unsafe { endpoints.GetCount()? } {
            let Ok(endpoint) = (unsafe { endpoints.Item(i) }) else {
                continue;
            };
            if !matches!(native::endpoint_container(&endpoint), Ok(Some(c)) if c == container) {
                continue;
            }
            if let Err(e) = unsafe { endpoint.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) } {
                if is_device_gone(e.code()) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    run().unwrap_or(false)
}

/// SPAPI_E_NO_SUCH_DEVINST, raw or as an HRESULT: what Windows returns for an endpoint whose device is gone.
fn is_device_gone(code: HRESULT) -> bool {
    matches!(code.0 as u32, 0xE000_0225 | 0x800F_0225)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_check_can_start_without_a_link_notification() {
        let mut check = StereoCheck::default();
        let revision = check.schedule().unwrap();
        assert!(check.pending(revision));
        assert!(check.complete(revision));
        assert_eq!(check.schedule(), None);
    }

    #[test]
    fn a_new_attachment_or_link_invalidates_an_older_stereo_check() {
        let mut check = StereoCheck::default();
        check.link_changed();
        let first = check.schedule().unwrap();
        let reattached = check.schedule().unwrap();
        assert!(!check.complete(first));
        assert!(check.pending(reattached));

        check.link_changed();
        assert!(!check.complete(reattached));
        let reconnected = check.schedule().unwrap();
        assert!(check.complete(reconnected));
        assert!(!check.complete(reconnected));
        check.link_changed();
        assert!(check.schedule().is_some());
    }

    #[test]
    fn device_gone_codes() {
        assert!(is_device_gone(HRESULT(0xE000_0225u32 as i32)));
        assert!(is_device_gone(HRESULT(0x800F_0225u32 as i32)));
        assert!(!is_device_gone(HRESULT(0x8889_0004u32 as i32))); // AUDCLNT_E_DEVICE_INVALIDATED: a normal unplug
        assert!(!is_device_gone(HRESULT(0)));
    }
}

impl Drop for DefaultOutputWatcher {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[implement(IMMNotificationClient)]
struct NotificationClient {
    owner: Weak<DefaultOutputWatcher>,
}

impl IMMNotificationClient_Impl for NotificationClient_Impl {
    // Any endpoint: the heal itself looks only at the attached pair's.
    fn OnDeviceStateChanged(&self, _device_id: &PCWSTR, _new_state: DEVICE_STATE) -> windows::core::Result<()> {
        if let Some(owner) = self.owner.upgrade() {
            owner.request(false);
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        if let Some(owner) = self.owner.upgrade() {
            owner.request(false);
        }
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _default_device_id: &PCWSTR) -> windows::core::Result<()> {
        if let Some(owner) = self.owner.upgrade() {
            owner.on_default_device_changed(flow, role);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device_id: &PCWSTR, _key: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}
