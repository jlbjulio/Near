//! Conversation awareness on the host, relative to the master volume of the device that plays Windows' default output
//! (for a SteelSeries Sonar output, the device Sonar plays on) at the start of the conversation (the "start" volume). The AirPods report a 0x4B level (Apple captures: 1/2 = person started
//! speaking, lowest volume; intermediate values = intermediate volume; 8/9 = normal): level 1 or 2 starts an episode
//! and sets start x duck_percent / 100 (the pair's "Lower media to" host setting); levels 3..7 step back up toward the
//! start volume (`RECOVERY`); 8/9 restore the start volume. The AirPods often stop at an intermediate level and rarely
//! send 8/9, so no new level for 2 s after a 3..7 step also restores; 1/2 cancel that wait. duck_percent is read on
//! every change, so moving its slider during an episode re-sets the current level at once. Every change after the
//! first, and the restore, happen only while the volume is still the one Near set; a volume the user changed ends the
//! episode and is kept. No episode starts while the AirPods are not the default output (directly or through Sonar) or
//! while an app captures from the virtual mic, and one running when capture
//! starts is restored. Also restores when the feature is turned off, the session detaches and on `dispose`. Create
//! before `ConnectionManager::start`.
use crate::{
    app_core::{
        aap_session::AapSession,
        audio_routes,
        connection_manager::{ConnectionManager, ThreadTimer},
        device_state::DeviceChange,
        log,
        native::{self, Agile},
        settings_store::{HostSettings, SettingsStore},
    },
    audio::mic_pipeline::MicPipeline,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::Duration,
};
use windows::Win32::{
    Media::Audio::{Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator},
    System::Com::CLSCTX_ALL,
};

const NO_REQUEST: i32 = 0;
const RESTORE_REQUEST: i32 = -1;
// No level for QUIET_MS after a 3..7 step.
const QUIET_REQUEST: i32 = -2;
const LOWEST_LEVEL: i32 = 2;
const LAST_STEP_LEVEL: u8 = 7;
const QUIET_MS: u64 = 2000;
const SAME_VOLUME_TOLERANCE: f32 = 0.005;

/// Share of the way from the ducked volume back to the start volume, indexed by level 0..7 (0 unused). Levels 1-2 are
/// the lowest; Apple's captures only say intermediate values are intermediate volumes, so the five values between the
/// floor (2) and normal (8) get equal steps of 1/6: every reported step is the same small rise, so the return sounds
/// gradual (paced by the AirPods' own level reports) and never jumps. Linear in the endpoint's scalar volume, which
/// already follows Windows' audio taper (the volume slider position).
const RECOVERY: [f32; 8] = [0.0, 0.0, 0.0, 1.0 / 6.0, 2.0 / 6.0, 3.0 / 6.0, 4.0 / 6.0, 5.0 / 6.0];

// Under the episode lock (COM work runs on worker threads, which are implicit MTA).
struct Episode {
    enumerator: Option<Agile<IMMDeviceEnumerator>>,
    volume: Option<Agile<IAudioEndpointVolume>>,
    start: f32,
    // Last level applied in this episode.
    level: i32,
    // Last volume Near set in this episode.
    set: f32,
}

pub struct ConversationDucker {
    me: Weak<ConversationDucker>,
    settings: Arc<SettingsStore>,
    lock: Mutex<Episode>,
    quiet: ThreadTimer,
    session: Mutex<Option<Arc<AapSession>>>,
    // A level 1..7, RESTORE_REQUEST, QUIET_REQUEST or NO_REQUEST.
    pending: AtomicI32,
    // duck_percent changed during an episode.
    reapply: AtomicBool,
    // An app captures from the virtual mic.
    capturing: AtomicBool,
    // duck_percent of the last volume set.
    percent: AtomicI32,
    active: AtomicBool,
    // Changed subscription per attached session, removed on detach.
    subscriptions: Mutex<HashMap<usize, usize>>,
}

impl ConversationDucker {
    pub fn new(connections: &Arc<ConnectionManager>, mic: &Arc<MicPipeline>) -> Arc<Self> {
        let ducker = Arc::new_cyclic(|me: &Weak<ConversationDucker>| {
            let quiet_owner = me.clone();
            Self {
                me: me.clone(),
                settings: connections.settings().clone(),
                lock: Mutex::new(Episode { enumerator: None, volume: None, start: 0.0, level: 0, set: f32::NAN }),
                quiet: ThreadTimer::new(move || {
                    if let Some(ducker) = quiet_owner.upgrade() {
                        ducker.on_quiet();
                    }
                }),
                session: Mutex::new(None),
                pending: AtomicI32::new(NO_REQUEST),
                reapply: AtomicBool::new(false),
                capturing: AtomicBool::new(false),
                percent: AtomicI32::new(0),
                active: AtomicBool::new(false),
                subscriptions: Mutex::new(HashMap::new()),
            }
        });
        let me = ducker.me.clone();
        connections.add_attached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_attached(session);
            }
        });
        let me = ducker.me.clone();
        connections.add_detached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_detached(session);
            }
        });
        let me = ducker.me.clone();
        ducker.settings.add_host_settings_changed(move |address, settings| {
            if let Some(me) = me.upgrade() {
                me.on_host_settings_changed(address, settings);
            }
        });
        let me = ducker.me.clone();
        mic.add_capture_changed(Box::new(move |capturing| {
            if let Some(me) = me.upgrade() {
                me.on_capture_changed(capturing);
            }
        }));
        // An app may already capture before this subscribed.
        ducker.capturing.store(mic.capturing(), Ordering::SeqCst);
        ducker
    }

    /// Restores the volume synchronously (call on exit).
    pub fn dispose(&self) {
        self.pending.store(RESTORE_REQUEST, Ordering::SeqCst);
        // Run on a worker thread, like the other passes (implicit MTA).
        if let Some(me) = self.me.upgrade() {
            let _ = std::thread::spawn(move || me.run()).join();
        }
        // Last: the restore ends the episode through `quiet`. A later on_quiet only queues a run that finds nothing
        // active.
        self.quiet.dispose();
    }

    fn current_session(&self) -> Option<Arc<AapSession>> {
        self.session.lock().unwrap().clone()
    }

    fn on_attached(&self, session: &Arc<AapSession>) {
        *self.session.lock().unwrap() = Some(session.clone());
        let me = self.me.clone();
        let id = session.add_changed(move |change| {
            if let Some(me) = me.upgrade() {
                me.on_changed(change);
            }
        });
        self.subscriptions.lock().unwrap().insert(Arc::as_ptr(session) as usize, id);
    }

    fn on_detached(&self, session: &Arc<AapSession>) {
        if let Some(id) = self.subscriptions.lock().unwrap().remove(&(Arc::as_ptr(session) as usize)) {
            session.remove_changed(id);
        }
        {
            let mut current = self.session.lock().unwrap();
            if current.as_ref().is_some_and(|s| Arc::ptr_eq(s, session)) {
                *current = None;
            }
        }
        self.post(RESTORE_REQUEST);
    }

    fn on_changed(&self, change: DeviceChange) {
        let Some(session) = self.current_session() else {
            return;
        };
        if change.0 & DeviceChange::CONVERSATION_LEVEL.0 != 0 {
            let level = session.state().conversation_level();
            log::info("ducker", format!("conversation level {}", level.map_or(String::new(), |l| l.to_string())));
            self.post(match level {
                Some(l @ 1..=LAST_STEP_LEVEL) => l as i32,
                Some(8 | 9) => RESTORE_REQUEST,
                _ => NO_REQUEST,
            });
        }
        if change.0 & DeviceChange::SETTINGS.0 != 0
            && self.active.load(Ordering::SeqCst)
            && session.state().conversation_awareness() == Some(false)
        {
            log::info("ducker", "conversation awareness turned off");
            self.post(RESTORE_REQUEST);
        }
    }

    // Raised on the UI thread. Kept apart from `pending` so it never replaces a level; a pending level reads the new
    // duck_percent anyway.
    fn on_host_settings_changed(&self, address: u64, settings: &HostSettings) {
        if self.active.load(Ordering::SeqCst)
            && settings.duck_percent != self.percent.load(Ordering::SeqCst)
            && self.current_session().is_some_and(|s| s.address() == address)
        {
            log::info("ducker", format!("lower to -> {} %", settings.duck_percent));
            self.reapply.store(true, Ordering::SeqCst);
            self.queue();
        }
    }

    // Raised on the capture-state wait thread under the mic's locks: only records and posts.
    fn on_capture_changed(&self, capturing: bool) {
        self.capturing.store(capturing, Ordering::SeqCst);
        log::info("ducker", format!("mic capture {}", if capturing { "started" } else { "stopped" }));
        if capturing {
            self.post(RESTORE_REQUEST);
        }
    }

    // Only when nothing is pending: a pending level means the conversation went on, a pending restore covers it.
    fn on_quiet(&self) {
        if self.pending.compare_exchange(NO_REQUEST, QUIET_REQUEST, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.queue();
        }
    }

    // Latest request wins; Changed may run on the caller's (UI) thread, so COM work is moved to a worker.
    fn post(&self, request: i32) {
        if request == NO_REQUEST {
            return;
        }
        self.pending.store(request, Ordering::SeqCst);
        self.queue();
    }

    fn queue(&self) {
        let me = self.me.clone();
        std::thread::spawn(move || {
            if let Some(me) = me.upgrade() {
                me.run();
            }
        });
    }

    fn run(&self) {
        let mut episode = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // Worker threads have no COM apartment; without the MTA the COM calls below fail and log as such.
        let _ = native::ensure_mta();
        let request = self.pending.swap(NO_REQUEST, Ordering::SeqCst);
        let reapply = self.reapply.swap(false, Ordering::SeqCst);
        if request == RESTORE_REQUEST {
            self.restore(&mut episode);
        } else if request > NO_REQUEST {
            // Reads the current duck_percent, so it covers a reapply.
            self.apply(&mut episode, request);
        } else {
            // A 1/2 applied after the timer fired cancels the quiet restore.
            if request == QUIET_REQUEST && self.active.load(Ordering::SeqCst) && episode.level > LOWEST_LEVEL {
                log::info("ducker", format!("no level for {QUIET_MS} ms after level {}", episode.level));
                self.restore(&mut episode);
            }
            if reapply {
                self.reapply(&mut episode);
            }
        }
    }

    fn restore(&self, episode: &mut Episode) {
        if !self.active.load(Ordering::SeqCst) {
            return;
        }
        if is_still_ours(episode) {
            let start = episode.start;
            set_volume(episode, start);
            log::info("ducker", format!("restore to {start:.2}"));
        } else {
            log::info("ducker", "restore skipped: volume changed by the user while ducked");
        }
        self.end_episode(episode);
    }

    // Level 1/2 starts an episode (saves the start volume, keeps the endpoint until the restore); 3..7 only step a
    // running episode and arm the quiet timer, 1/2 disarm it. Nothing starts while an app captures from the mic.
    fn apply(&self, episode: &mut Episode, level: i32) {
        // Detached: a restore is pending.
        let Some(session) = self.current_session() else {
            return;
        };
        if self.capturing.load(Ordering::SeqCst) {
            log::info("ducker", format!("level {level} ignored: mic in use"));
            self.restore(episode);
            return;
        }
        if !self.active.load(Ordering::SeqCst) {
            if level > LOWEST_LEVEL {
                return;
            }
            // The AirPods heard someone; the speakers (or another headset) playing the default output must not drop.
            let output = audio_routes::is_default_output(session.address());
            if output != 1 {
                log::info(
                    "ducker",
                    format!(
                        "duck skipped: AirPods are not the default output{}",
                        if output < 0 { format!(" (error 0x{output:08X})") } else { String::new() }
                    ),
                );
                return;
            }
            if !try_open_endpoint(episode) {
                log::warn("ducker", "duck skipped: default render endpoint not available");
                return;
            }
            let Some(start) = try_get_volume(episode) else {
                log::warn("ducker", "duck skipped: volume not readable");
                self.end_episode(episode);
                return;
            };
            episode.start = start;
            self.active.store(true, Ordering::SeqCst);
            log::info("ducker", format!("episode start: volume {start:.2}"));
        } else if !is_still_ours(episode) {
            log::info("ducker", format!("level {level}: volume changed by the user while ducked, kept; episode ended"));
            self.end_episode(episode);
            return;
        }
        episode.level = level;
        self.quiet.change((level > LOWEST_LEVEL).then_some(Duration::from_millis(QUIET_MS)));
        self.set_level_volume(episode, &session, &format!("level {level}"));
    }

    // duck_percent moved during an episode: the current level again with the new percent. Never starts an episode and
    // leaves the quiet timer alone (no new level arrived).
    fn reapply(&self, episode: &mut Episode) {
        if !self.active.load(Ordering::SeqCst) {
            return;
        }
        let Some(session) = self.current_session() else {
            return;
        };
        if !is_still_ours(episode) {
            log::info("ducker", "lower to changed: volume changed by the user while ducked, kept; episode ended");
            self.end_episode(episode);
            return;
        }
        let reason = format!("lower to changed, level {}", episode.level);
        self.set_level_volume(episode, &session, &reason);
    }

    // The ducked volume is start x duck_percent / 100, read from the settings on every change.
    fn set_level_volume(&self, episode: &mut Episode, session: &AapSession, reason: &str) {
        let percent = self.settings.get(session.address()).duck_percent;
        let start = episode.start;
        let ducked = start * percent as f32 / 100.0;
        let volume = ducked + (start - ducked) * RECOVERY[episode.level as usize];
        self.percent.store(percent, Ordering::SeqCst);
        set_volume(episode, volume);
        log::info(
            "ducker",
            format!("{reason}: lower to {percent} % = {ducked:.2}, volume {volume:.2} (start {start:.2})"),
        );
    }

    fn end_episode(&self, episode: &mut Episode) {
        self.quiet.change(None);
        episode.volume = None;
        episode.set = f32::NAN;
        self.active.store(false, Ordering::SeqCst);
    }
}

// The endpoint stores volume in dB steps, so a scalar read back can differ slightly from the one set.
fn is_still_ours(episode: &Episode) -> bool {
    !episode.set.is_nan() && try_get_volume(episode).is_some_and(|current| (current - episode.set).abs() <= SAME_VOLUME_TOLERANCE)
}

fn try_open_endpoint(episode: &mut Episode) -> bool {
    if episode.enumerator.is_none() {
        let Ok(enumerator) = native::create_enumerator() else {
            return false;
        };
        episode.enumerator = Some(Agile(enumerator));
    }
    let enumerator = &episode.enumerator.as_ref().unwrap().0;
    // Behind a Sonar output, its device's own volume: lowering Sonar's channel would leave its other channels loud.
    let Ok(Some(device)) = audio_routes::effective_default_output(enumerator) else {
        return false;
    };
    let Ok(volume) = (unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }) else {
        return false;
    };
    episode.volume = Some(Agile(volume));
    true
}

fn try_get_volume(episode: &Episode) -> Option<f32> {
    let volume = episode.volume.as_ref()?;
    unsafe { volume.0.GetMasterVolumeLevelScalar() }.ok()
}

fn set_volume(episode: &mut Episode, level: f32) {
    let Some(volume) = episode.volume.as_ref() else {
        return;
    };
    if unsafe { volume.0.SetMasterVolumeLevelScalar(level, std::ptr::null()) }.is_ok() {
        episode.set = level;
    }
}
