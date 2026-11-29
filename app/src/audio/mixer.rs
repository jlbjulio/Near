//! Plays the endpoints picked on the Mixer page in the attached pair, each at its own volume, on top of Windows audio,
//! and forgets the settings of endpoints Windows no longer knows. The engine is near_native.dll's mixer. Create before
//! `ConnectionManager::start`.
use super::{
    mic_pipeline::MicPipeline,
    near_native::{self, NearNative, wide},
};
use crate::app_core::{
    aap_session::AapSession,
    connection_manager::{ConnectionManager, Event},
    log, mac, native,
    settings_store::{MixerConfig, SettingsStore},
};
use std::{
    cmp::Ordering as CmpOrdering,
    collections::HashSet,
    ffi::c_void,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use windows::{
    Win32::Globalization::{CompareStringEx, NORM_IGNORECASE},
    core::PCWSTR,
};

// Mixer event kind: a log line from the direct source's jitter buffer.
const EVENT_LOG_LINE: i32 = 2;
const FLAG_OWN_MIC: u32 = 1;

/// near_native flow values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MixerFlow {
    Output = 0,
    Input = 1,
}

/// Windows DEVICE_STATE_* values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MixerState {
    Active = 1,
    Disabled = 2,
    NotPresent = 4,
    Unplugged = 8,
}

/// `pair`: the AirPods pair whose Hands-Free mic this is, else 0. `own_mic`: Near's virtual mic, which the mixer plays
/// directly from the mic pipeline instead of through Windows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MixerDevice {
    pub id: String,
    pub name: String,
    pub flow: MixerFlow,
    pub state: MixerState,
    pub pair: u64,
    pub own_mic: bool,
}

#[derive(Default)]
struct State {
    devices: Vec<MixerDevice>,
    ids: HashSet<String>,
    own_mic_ids: HashSet<String>,
    pairs: HashSet<u64>,
    target: u64,
    refresh_pending: bool,
    refreshing: bool,
    disposed: bool,
}

pub struct Mixer {
    me: Weak<Mixer>,
    connections: Arc<ConnectionManager>,
    settings: Arc<SettingsStore>,
    mic: Arc<MicPipeline>,
    // The loaded DLL (enumeration works without the engine), and whether the engine started.
    native: Option<&'static NearNative>,
    available: bool,
    // A leaked Box<Weak<Mixer>> handed to the engine's event callback; freed on dispose, after which no callback runs.
    context: usize,
    lock: Mutex<State>,
    // Read by the mic thread without the lock.
    disposed: AtomicBool,
    changed: Event<dyn Fn() + Send + Sync>,
}

impl Mixer {
    pub fn new(connections: &Arc<ConnectionManager>, mic: &Arc<MicPipeline>) -> Arc<Self> {
        let mixer = Arc::new_cyclic(|me: &Weak<Mixer>| {
            let context = Box::into_raw(Box::new(me.clone())) as usize;
            let (native, available) = match near_native::api() {
                Ok(api) => {
                    // SAFETY: on_event matches the engine's callback type; context lives until dispose.
                    let hr = unsafe { (api.mixer_init)(on_event, context as *mut c_void) };
                    if hr < 0 {
                        log::warn("mixer", format!("engine not available: init error 0x{hr:08X}"));
                    }
                    (Some(api), hr >= 0)
                }
                Err(e) => {
                    log::warn("mixer", format!("engine not available: {e}"));
                    (None, false)
                }
            };
            Mixer {
                me: me.clone(),
                connections: connections.clone(),
                settings: connections.settings().clone(),
                mic: mic.clone(),
                native,
                available,
                context,
                lock: Mutex::new(State::default()),
                disposed: AtomicBool::new(false),
                changed: Event::default(),
            }
        });
        let config = mixer.settings.mixer();
        if config.enabled {
            for id in &config.sources {
                mixer.set_source(id, config.volume(id));
            }
        }
        let me = mixer.me.clone();
        connections.add_attached(move |session| {
            if let Some(m) = me.upgrade() {
                m.on_attached(session);
            }
        });
        let me = mixer.me.clone();
        connections.add_detached(move |session| {
            if let Some(m) = me.upgrade() {
                m.on_detached(session);
            }
        });
        let me = mixer.me.clone();
        connections.add_devices_changed(move || {
            if let Some(m) = me.upgrade() {
                m.on_pairs_changed();
            }
        });
        if mixer.available {
            let me = mixer.me.clone();
            mic.add_written(Box::new(move |pcm, position| {
                if let Some(m) = me.upgrade() {
                    m.push_mic(pcm, position);
                }
            }));
        }
        mixer.refresh();
        mixer
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The device list or the settings changed; raised on a worker thread.
    pub fn add_changed(&self, handler: Box<dyn Fn() + Send + Sync>) {
        self.changed.add(Arc::from(handler));
    }

    /// Inputs first, then outputs; in each, active endpoints first, then by name.
    pub fn devices(&self) -> Vec<MixerDevice> {
        self.lock().devices.clone()
    }

    /// Picks or unpicks a listed endpoint; its volume is kept either way.
    pub fn set_picked(&self, id: &str, on: bool) {
        let state = self.lock();
        let mut config = self.settings.mixer();
        if state.disposed || !state.ids.contains(id) || config.sources.contains(id) == on {
            return;
        }
        if on {
            config.sources.insert(id.to_string());
            if config.enabled {
                self.set_source(id, config.volume(id));
            }
        } else {
            config.sources.remove(id);
            self.remove_source(id);
        }
        self.save(config);
        log::info("mixer", format!("{} {id}", if on { "picked" } else { "unpicked" }));
        self.update_direct_locked(&state);
    }

    /// Sets a listed endpoint's volume (0..100) at once; saved only when `save` (slider released).
    pub fn set_volume(&self, id: &str, percent: i32, save: bool) {
        let state = self.lock();
        let mut config = self.settings.mixer();
        if state.disposed || !state.ids.contains(id) {
            return;
        }
        if config.enabled && config.sources.contains(id) {
            self.set_source(id, percent);
        }
        if save {
            config.volumes.insert(id.to_string(), percent);
            self.save(config);
        }
    }

    /// Plays the picked endpoints or stops them all; the picks and volumes stay either way.
    pub fn set_enabled(&self, on: bool) {
        let state = self.lock();
        let mut config = self.settings.mixer();
        if state.disposed || config.enabled == on {
            return;
        }
        for id in &config.sources {
            if on {
                self.set_source(id, config.volume(id));
            } else {
                self.remove_source(id);
            }
        }
        config.enabled = on;
        self.save(config);
        log::info("mixer", if on { "turned on" } else { "turned off" });
        self.update_direct_locked(&state);
    }

    pub fn dispose(&self) {
        {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
        }
        // The connection handlers and the refresh worker see disposed; the mic thread stops pushing.
        self.disposed.store(true, Ordering::SeqCst);
        self.mic.set_direct_listener(false);
        if let Some(api) = self.native {
            // SAFETY: no callback runs after this returns, so the context can go.
            unsafe { (api.mixer_shutdown)() };
        }
        // SAFETY: created by Box::into_raw in new, freed once (disposed is set only here).
        drop(unsafe { Box::from_raw(self.context as *mut Weak<Mixer>) });
    }

    fn on_attached(&self, session: &Arc<AapSession>) {
        let mut state = self.lock();
        self.set_target_locked(&mut state, session.address());
    }

    fn on_detached(&self, session: &Arc<AapSession>) {
        let mut state = self.lock();
        if state.target == session.address() {
            self.set_target_locked(&mut state, 0);
        }
    }

    fn set_target_locked(&self, state: &mut State, address: u64) {
        let Some(api) = self.native.filter(|_| self.available) else {
            return;
        };
        if state.disposed || state.target == address {
            return;
        }
        state.target = address;
        // SAFETY: a plain value.
        let hr = unsafe { (api.mixer_set_target)(address) };
        log::info("mixer", format!("output {}, hr=0x{hr:08X}", if address == 0 { "none".to_string() } else { mac::format(address) }));
        self.update_direct_locked(state);
    }

    // The mic pipeline streams the AirPods mic while the mixer plays Near's mic (on, picked, with a pair attached).
    fn update_direct_locked(&self, state: &State) {
        let config = self.settings.mixer();
        self.mic.set_direct_listener(
            !state.disposed
                && state.target != 0
                && config.enabled
                && config.sources.iter().any(|id| state.own_mic_ids.contains(id)),
        );
    }

    // Mic thread: each processed block, for the direct source (ignored by the engine while it has none).
    fn push_mic(&self, pcm: &[i16], position: i64) {
        if let Some(api) = self.native.filter(|_| !self.disposed.load(Ordering::SeqCst)) {
            // SAFETY: pcm is valid for its length during the call.
            unsafe { (api.mixer_push_mic)(pcm.as_ptr(), pcm.len() as u32, position) };
        }
    }

    // A newly paired pair's outputs must leave the list and its Hands-Free mic be marked.
    fn on_pairs_changed(&self) {
        let devices = self.connections.get_devices();
        let known = {
            let state = self.lock();
            devices.iter().all(|d| state.pairs.contains(&d.address))
        };
        if !known {
            self.refresh();
        }
    }

    // Coalesced: one worker at a time, which runs again when asked meanwhile.
    fn refresh(&self) {
        {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            state.refresh_pending = true;
            if state.refreshing {
                return;
            }
            state.refreshing = true;
        }
        if let Some(me) = self.me.upgrade() {
            thread::spawn(move || me.run_refresh());
        }
    }

    fn run_refresh(&self) {
        loop {
            {
                let mut state = self.lock();
                if !state.refresh_pending || state.disposed {
                    state.refreshing = false;
                    return;
                }
                state.refresh_pending = false;
            }
            if self.enumerate() {
                for handler in self.changed.handlers() {
                    handler();
                }
            }
        }
    }

    // False when Windows could not list the endpoints: the previous list and the settings stay.
    fn enumerate(&self) -> bool {
        let pairs: HashSet<u64> = self.connections.get_devices().iter().map(|d| d.address).collect();
        let known: Vec<u64> = pairs.iter().copied().collect();
        let Some(api) = self.native else {
            log::warn("mixer", "endpoints not listed: near_native.dll not loaded");
            return false;
        };
        let mut found: Vec<MixerDevice> = Vec::new();
        // SAFETY: on_device matches the callback type and runs synchronously, while `found` lives.
        let hr = unsafe {
            (api.mixer_enum_devices)(known.as_ptr(), known.len() as u32, on_device, (&mut found as *mut Vec<MixerDevice>).cast())
        };
        if hr < 0 {
            log::warn("mixer", format!("endpoints not listed: error 0x{hr:08X}"));
            return false;
        }
        sort_devices(&mut found);
        let ids: HashSet<String> = found.iter().map(|d| d.id.clone()).collect();
        let own_mic_ids: HashSet<String> =
            found.iter().filter(|d| d.own_mic && d.state != MixerState::NotPresent).map(|d| d.id.clone()).collect();
        // Not-present endpoints (unplugged or removed hardware, old jacks) stay known, so a pick survives until the
        // device is back, but are listed only when picked: like the Sound control panel, which never shows them.
        let picked = self.settings.mixer().sources;
        found.retain(|d| d.state != MixerState::NotPresent || picked.contains(&d.id));
        let mut state = self.lock();
        if state.disposed {
            return false;
        }
        state.devices = found;
        state.ids = ids;
        state.own_mic_ids = own_mic_ids;
        state.pairs = pairs;
        self.forget_gone_locked(&state);
        self.update_direct_locked(&state);
        true
    }

    // Endpoints Windows no longer knows in any state are gone for good: drop their pick and volume.
    fn forget_gone_locked(&self, state: &State) {
        let config = self.settings.mixer();
        let mut updated = config.clone();
        for id in &config.sources {
            if !state.ids.contains(id) {
                updated.sources.remove(id);
                self.remove_source(id);
                log::info("mixer", format!("forgot {id}: no longer in Windows"));
            }
        }
        updated.volumes.retain(|id, _| state.ids.contains(id));
        if updated.sources.len() != config.sources.len() || updated.volumes.len() != config.volumes.len() {
            self.save(updated);
        }
    }

    fn set_source(&self, id: &str, percent: i32) {
        let Some(api) = self.native.filter(|_| self.available) else {
            return;
        };
        let id_wide = wide(id);
        // SAFETY: a NUL-terminated string valid during the call.
        let hr = unsafe { (api.mixer_set_source)(id_wide.as_ptr(), gain(percent)) };
        if hr < 0 {
            log::warn("mixer", format!("source {id} not set: error 0x{hr:08X}"));
        }
    }

    fn remove_source(&self, id: &str) {
        if let Some(api) = self.native.filter(|_| self.available) {
            let id = wide(id);
            // SAFETY: a NUL-terminated string valid during the call.
            unsafe { (api.mixer_remove_source)(id.as_ptr()) };
        }
    }

    fn save(&self, config: MixerConfig) {
        if let Err(e) = self.settings.set_mixer(config) {
            // Kept for this session; the next successful save writes it.
            log::warn("mixer", format!("settings not saved: {e}"));
        }
    }
}

// Squared: a roughly even loudness step across the slider (50% = -12 dB).
fn gain(percent: i32) -> f32 {
    let level = percent as f32 / 100.0;
    level * level
}

// Inputs first; in each flow, active endpoints first, then by name in the user's locale, ignoring case.
fn sort_devices(devices: &mut [MixerDevice]) {
    devices.sort_by(|a, b| {
        (b.flow as i32)
            .cmp(&(a.flow as i32))
            .then_with(|| (b.state == MixerState::Active).cmp(&(a.state == MixerState::Active)))
            .then_with(|| compare_names(&a.name, &b.name))
    });
}

fn compare_names(a: &str, b: &str) -> CmpOrdering {
    let (a16, b16): (Vec<u16>, Vec<u16>) = (a.encode_utf16().collect(), b.encode_utf16().collect());
    // SAFETY: both slices are valid; NULL locale = the user's default.
    match unsafe { CompareStringEx(PCWSTR::null(), NORM_IGNORECASE, &a16, &b16, None, None, None) }.0 {
        1 => CmpOrdering::Less,
        2 => CmpOrdering::Equal,
        3 => CmpOrdering::Greater,
        _ => a.to_lowercase().cmp(&b.to_lowercase()),
    }
}

// Endpoint notification thread: never blocks, so the lock is taken on a worker. A source gone for good shows as
// missing in the next list.
unsafe extern "system" fn on_event(context: *mut c_void, kind: i32, id: *const u16) {
    if kind == EVENT_LOG_LINE {
        if !id.is_null() {
            // SAFETY: a NUL-terminated string valid during the callback.
            log::info("mixer", unsafe { native::read_wide(id) });
        }
        return;
    }
    // SAFETY: context is the Box<Weak<Mixer>> from new, alive until dispose (after which no callback runs).
    let mixer = unsafe { &*(context as *const Weak<Mixer>) };
    if let Some(mixer) = mixer.upgrade() {
        thread::spawn(move || mixer.refresh());
    }
}

// Synchronous, inside mixer_enum_devices.
unsafe extern "system" fn on_device(context: *mut c_void, id: *const u16, name: *const u16, flow: i32, state: u32, pair: u64, flags: u32) {
    // SAFETY: context is the Vec enumerate passed; the strings are NUL-terminated and valid during the callback.
    let (list, id, name) = unsafe {
        (
            &mut *(context as *mut Vec<MixerDevice>),
            native::read_wide(id),
            if name.is_null() { String::new() } else { native::read_wide(name) },
        )
    };
    list.push(MixerDevice {
        id,
        name,
        flow: if flow == MixerFlow::Input as i32 { MixerFlow::Input } else { MixerFlow::Output },
        state: match state {
            1 => MixerState::Active,
            2 => MixerState::Disabled,
            4 => MixerState::NotPresent,
            _ => MixerState::Unplugged,
        },
        pair,
        own_mic: flags & FLAG_OWN_MIC != 0,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, flow: MixerFlow, state: MixerState) -> MixerDevice {
        MixerDevice { id: name.into(), name: name.into(), flow, state, pair: 0, own_mic: false }
    }

    #[test]
    fn inputs_first_then_active_then_name() {
        let mut devices = vec![
            device("speakers", MixerFlow::Output, MixerState::Active),
            device("b mic", MixerFlow::Input, MixerState::Active),
            device("A mic", MixerFlow::Input, MixerState::Active),
            device("old mic", MixerFlow::Input, MixerState::Unplugged),
            device("headphones", MixerFlow::Output, MixerState::Disabled),
        ];
        sort_devices(&mut devices);
        let names: Vec<_> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["A mic", "b mic", "old mic", "speakers", "headphones"]);
    }

    // Needs near_native.dll next to the test exe: cargo test -p near-app -- --ignored
    #[test]
    #[ignore]
    fn native_lists_endpoints() {
        let api = near_native::api().unwrap();
        let mut found: Vec<MixerDevice> = Vec::new();
        // SAFETY: as in Mixer::enumerate.
        let hr = unsafe { (api.mixer_enum_devices)(std::ptr::null(), 0, on_device, (&mut found as *mut Vec<MixerDevice>).cast()) };
        assert!(hr >= 0, "0x{hr:08X}");
        assert!(!found.is_empty() && found.iter().all(|d| !d.id.is_empty()));
    }

    #[test]
    fn volume_is_squared() {
        assert_eq!(gain(100), 1.0);
        assert_eq!(gain(50), 0.25);
        assert_eq!(gain(0), 0.0);
    }
}
