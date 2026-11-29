//! Default-output follow: with several AirPods pairs linked, the session goes to the pair that is the default Windows
//! playback device (`audio_routes::is_default_output`, which sees through SteelSeries Sonar) and switches when Windows
//! switches. A default output that is not a linked
//! pair keeps the current session; a pair the user disconnected is never attached
//! (`ConnectionManager::follow_default_output_async`). Never pages. The IMMNotificationClient callback only flags the
//! change and starts one worker thread, which waits `COALESCE_DELAY` (Windows raises one callback per role for each
//! change) and then decides once. Create before `ConnectionManager::start`; dispose on exit (same thread).
use crate::app_core::{
    audio_routes,
    connection_manager::{ConnectionManager, IdleReason},
    log, mac,
    native::{self, Agile},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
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
// Windows connects a pair's stereo audio about a second after the link comes up.
const STEREO_GRACE: Duration = Duration::from_secs(12);

#[derive(Default)]
struct State {
    pending: bool,
    running: bool,
    disposed: bool,
}

pub struct DefaultOutputWatcher {
    me: Weak<DefaultOutputWatcher>,
    connections: Arc<ConnectionManager>,
    lock: Mutex<State>,
    // Set by the constructor; both used only on the creating thread.
    registration: Mutex<Option<(Agile<IMMDeviceEnumerator>, Agile<IMMNotificationClient>)>>,
    last_heal: Mutex<Option<Instant>>,
    // Link changes per pair, so a stereo check only acts on the link-up that started it.
    link_changes: Mutex<HashMap<u64, u64>>,
}

impl DefaultOutputWatcher {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let watcher = Arc::new_cyclic(|me: &Weak<DefaultOutputWatcher>| Self {
            me: me.clone(),
            connections: connections.clone(),
            lock: Mutex::new(State::default()),
            registration: Mutex::new(None),
            last_heal: Mutex::new(None),
            link_changes: Mutex::new(HashMap::new()),
        });
        let owner = Arc::downgrade(&watcher);
        connections.add_link_changed(move |address, up| {
            if let Some(watcher) = owner.upgrade() {
                watcher.on_link_changed(address, up);
            }
        });
        let enumerator = match native::create_enumerator() {
            Ok(enumerator) => enumerator,
            Err(e) => {
                log::warn("follow", format!("default output not followed: MMDeviceEnumerator error 0x{:08X}", e.code().0));
                return watcher;
            }
        };
        let client: IMMNotificationClient = NotificationClient { owner: Arc::downgrade(&watcher) }.into();
        if let Err(e) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
            log::warn("follow", format!("default output not followed: register error 0x{:08X}", e.code().0));
            return watcher;
        }
        *watcher.registration.lock().unwrap() = Some((Agile(enumerator), Agile(client)));
        log::info("follow", "following the default output");
        watcher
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
        if flow != eRender || (role != eConsole && role != eMultimedia) {
            return;
        }
        {
            let mut state = self.lock.lock().unwrap();
            if state.disposed {
                return;
            }
            state.pending = true;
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
            while self.take_pending() {
                self.follow();
                self.heal();
            }
        }));
        // A change that came after the last pass (or after a failed one) starts a new worker.
        let again;
        {
            let mut state = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            again = state.pending && !state.disposed;
            state.running = again;
        }
        if again {
            self.spawn_run();
        }
    }

    fn take_pending(&self) -> bool {
        let mut state = self.lock.lock().unwrap();
        if !state.pending || state.disposed {
            return false;
        }
        state.pending = false;
        true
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

    // On a CM notification thread: count the change and return at once.
    fn on_link_changed(&self, address: u64, up: bool) {
        let change = {
            let mut changes = self.link_changes.lock().unwrap();
            let count = changes.entry(address).or_default();
            *count += 1;
            *count
        };
        if !up {
            return;
        }
        let me = self.me.clone();
        std::thread::spawn(move || {
            std::thread::sleep(STEREO_GRACE);
            if let Some(me) = me.upgrade() {
                me.check_stereo(address, change);
            }
        });
    }

    // Back in range after the link dropped, a pair can come up with only the audio control channel open: linked but
    // silent until the next reconnect. Cycling its audio service in Windows opens the stereo audio again; once per
    // link-up, since the cycle keeps the link up.
    fn check_stereo(&self, address: u64, change: u64) {
        if self.lock.lock().unwrap().disposed || self.link_changes.lock().unwrap().get(&address) != Some(&change) {
            return;
        }
        // Attached to Near, not only linked: a pair kept by the phone over a link that stayed up is left alone.
        let attached = self.connections.session().is_some_and(|s| s.address() == address)
            && self.connections.get_devices().iter().any(|d| d.address == address && d.link_up && d.idle == IdleReason::None);
        if !attached || audio_routes::stereo_output_connected(address) != Some(false) {
            return;
        }
        log::warn("follow", format!("{}: linked but Windows has no stereo audio for it; reconnecting it", mac::format(address)));
        match native::reconnect_a2dp(address) {
            Some((off, on)) => log::info(
                "follow",
                format!("stereo audio reconnect: off={off} on={on}, connected now={:?}", audio_routes::stereo_output_connected(address)),
            ),
            None => log::info("follow", "stereo audio reconnect not done: pair not found or just reconnected"),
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
    fn OnDeviceStateChanged(&self, _device_id: &PCWSTR, _new_state: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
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
