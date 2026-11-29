//! Automatic pause: taking a bud out pauses every app that is playing, and putting one back within 15 s resumes what
//! Near paused, while the pair plays Windows' default output (directly or through SteelSeries Sonar). The media
//! functions below (media_pause_all, media_resume_paused, media_forget) work on every Windows media session and watch
//! them while paused ones are remembered.
use crate::app_core::{
    aap_session::AapSession,
    audio_routes,
    connection_manager::{ConnectionManager, ThreadTimer},
    device_state::{DeviceChange, EarStatus},
    log, native,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};
use windows::{
    Foundation::TypedEventHandler,
    Media::Control::{
        GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    },
    Win32::Foundation::{E_FAIL, ERROR_TIMEOUT, S_OK},
    core::{Error, HRESULT, HSTRING},
};

const UNKNOWN: i32 = -1;
const RESUME_WINDOW: Duration = Duration::from_secs(15);

struct Inner {
    session: Option<Arc<AapSession>>,
    latest: i32,
    ear_detection_on: bool,
    running: bool,
    reset: bool,
    forget: Option<String>,
    timer: Option<ThreadTimer>,
    timer_generation: i32,
}

// Worker only (at most one worker runs, guarded by `running`).
struct Worker {
    applied: i32,
    // The media watch remembers paused sessions (media_pause_all paused at least one since the last resume/forget).
    pending: bool,
}

pub struct EarPause {
    me: Weak<EarPause>,
    lock: Mutex<Inner>,
    worker: Mutex<Worker>,
    // Changed subscription per attached session, removed on detach.
    subscriptions: Mutex<HashMap<usize, usize>>,
}

impl EarPause {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let pause = Arc::new_cyclic(|me: &Weak<EarPause>| Self {
            me: me.clone(),
            lock: Mutex::new(Inner {
                session: None,
                latest: UNKNOWN,
                ear_detection_on: false,
                running: false,
                reset: false,
                forget: None,
                timer: None,
                timer_generation: 0,
            }),
            worker: Mutex::new(Worker { applied: UNKNOWN, pending: false }),
            subscriptions: Mutex::new(HashMap::new()),
        });
        let me = pause.me.clone();
        connections.add_attached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_attached(session);
            }
        });
        let me = pause.me.clone();
        connections.add_detached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_detached(session);
            }
        });
        pause
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn on_attached(&self, session: &Arc<AapSession>) {
        {
            let mut inner = self.inner();
            inner.session = Some(session.clone());
            inner.latest = UNKNOWN;
            inner.ear_detection_on = session.state().ear_detection() == Some(true);
            inner.reset = true;
            inner.forget = Some("session changed".into());
            self.kick(&mut inner);
        }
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
        let mut inner = self.inner();
        if inner.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, session)) {
            inner.session = None;
            inner.latest = UNKNOWN;
            inner.reset = true;
            inner.forget = Some("AirPods detached".into());
            self.kick(&mut inner);
        }
    }

    fn on_changed(&self, change: DeviceChange) {
        if change.0 & (DeviceChange::EAR.0 | DeviceChange::SETTINGS.0) == 0 {
            return;
        }
        let mut inner = self.inner();
        let Some(session) = inner.session.clone() else {
            return;
        };
        let state = session.state();
        let on = state.ear_detection() == Some(true);
        if inner.ear_detection_on && !on {
            inner.forget = Some("ear detection turned off".into());
            self.kick(&mut inner);
        }
        inner.ear_detection_on = on;
        if change.0 & DeviceChange::EAR.0 != 0 {
            inner.latest = (state.primary_ear() == Some(EarStatus::InEar)) as i32
                + (state.secondary_ear() == Some(EarStatus::InEar)) as i32;
            self.kick(&mut inner);
        }
    }

    // Under the lock.
    fn kick(&self, inner: &mut Inner) {
        if !inner.running {
            inner.running = true;
            let me = self.me.clone();
            std::thread::spawn(move || {
                if let Some(me) = me.upgrade() {
                    me.run();
                }
            });
        }
    }

    fn run(&self) {
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let session;
            let count;
            let reset;
            let forget;
            {
                let mut inner = self.inner();
                reset = std::mem::take(&mut inner.reset);
                forget = inner.forget.take();
                session = inner.session.clone();
                count = inner.latest;
                if count > 0 {
                    // A bud is in ear: the 15 s window is over either way.
                    stop_timer(&mut inner);
                }
                if !reset && forget.is_none() && (session.is_none() || count == worker.applied) {
                    inner.running = false;
                    return;
                }
            }
            if reset {
                worker.applied = UNKNOWN;
            }
            if let Some(forget) = forget {
                self.forget(&mut worker, &forget);
            }
            if let Some(session) = session
                && count != worker.applied
            {
                let previous = worker.applied;
                self.apply(&mut worker, &session, previous, count);
                worker.applied = count;
            }
        }
    }

    fn apply(&self, worker: &mut Worker, session: &AapSession, previous: i32, count: i32) {
        let what = format!(
            "in ear {} -> {count}",
            if previous == UNKNOWN { "?".to_string() } else { previous.to_string() }
        );
        if previous == UNKNOWN {
            log::info("earpause", format!("{what}: first report, no action"));
            return;
        }
        if count < previous {
            self.on_removed(worker, session, &what, count);
            return;
        }
        if !worker.pending {
            log::info("earpause", format!("{what}: no resume (nothing paused by Near)"));
            return;
        }
        worker.pending = false;
        if !can_act(session, &what) {
            media_forget();
            log::info("earpause", format!("{what}: resume skipped, paused sessions forgotten"));
            return;
        }
        let resumed = media_resume_paused();
        log::info("earpause", format!("{what}: resume -> {}", describe(resumed)));
    }

    // Never plays: pauses whatever is playing, and at 0 in ear starts the resume window.
    fn on_removed(&self, worker: &mut Worker, session: &AapSession, what: &str, count: i32) {
        if can_act(session, what) {
            let paused = media_pause_all();
            worker.pending |= paused > 0;
            log::info(
                "earpause",
                format!(
                    "{what}: pause all -> {}",
                    if paused >= 0 { format!("{paused} session(s) paused") } else { format!("error 0x{paused:08X}") }
                ),
            );
        }
        if count != 0 {
            return;
        }
        if !worker.pending {
            log::info("earpause", format!("{what}: no bud in ear, nothing to resume"));
            return;
        }
        {
            let mut inner = self.inner();
            self.start_timer(&mut inner);
        }
        log::info(
            "earpause",
            format!("{what}: no bud in ear; resume if one is back within {} s", RESUME_WINDOW.as_secs()),
        );
    }

    fn forget(&self, worker: &mut Worker, reason: &str) {
        {
            let mut inner = self.inner();
            stop_timer(&mut inner);
        }
        if !worker.pending {
            return;
        }
        worker.pending = false;
        media_forget();
        log::info("earpause", format!("{reason}: paused sessions forgotten (no resume)"));
    }

    // Under the lock.
    fn start_timer(&self, inner: &mut Inner) {
        stop_timer(inner);
        let generation = inner.timer_generation;
        let me = self.me.clone();
        let timer = ThreadTimer::new(move || {
            if let Some(me) = me.upgrade() {
                me.on_window_expired(generation);
            }
        });
        timer.change(Some(RESUME_WINDOW));
        inner.timer = Some(timer);
    }

    fn on_window_expired(&self, generation: i32) {
        let mut inner = self.inner();
        if generation != inner.timer_generation {
            return;
        }
        stop_timer(&mut inner);
        inner.forget = Some(format!("no bud back in ear within {} s", RESUME_WINDOW.as_secs()));
        self.kick(&mut inner);
    }
}

// Under the lock. A callback already queued sees a newer generation and does nothing.
fn stop_timer(inner: &mut Inner) {
    let Some(timer) = inner.timer.take() else {
        return;
    };
    timer.dispose();
    inner.timer_generation += 1;
}

fn can_act(session: &AapSession, what: &str) -> bool {
    let ear_detection = session.state().ear_detection();
    if ear_detection != Some(true) {
        log::info(
            "earpause",
            format!("{what}: skipped, ear detection is {}", if ear_detection.is_none() { "unknown" } else { "off" }),
        );
        return false;
    }
    let output = audio_routes::is_default_output(session.address());
    if output != 1 {
        log::info(
            "earpause",
            format!(
                "{what}: skipped, AirPods are not the default output{}",
                if output < 0 { format!(" (error 0x{output:08X})") } else { String::new() }
            ),
        );
        return false;
    }
    true
}

fn describe(resumed: i32) -> String {
    match resumed {
        1.. => format!("{resumed} session(s) resumed"),
        0 => "nothing resumed (forgotten after other playback, something is playing, or no session still paused)".into(),
        _ => format!("error 0x{resumed:08X}"),
    }
}

// ---- Media functions ----
//
// Synchronous (each WinRT call waits at most 3 s), call off the UI thread; they never initialize COM on the caller's
// thread (implicit MTA, see native::ensure_mta). They are serialized.

const MEDIA_TIMEOUT: Duration = Duration::from_secs(3);

struct Subscription {
    session: GlobalSystemMediaTransportControlsSession,
    token: i64,
}

// Event subscriptions (SessionsChanged + PlaybackInfoChanged of every session) that notice playback started by the
// user or another app while sessions are remembered. Created and destroyed only by the media functions.
struct MediaWatch {
    manager: GlobalSystemMediaTransportControlsSessionManager,
    sessions_changed: i64,
    sessions: Vec<Subscription>,
}

#[derive(Default)]
struct WatchState {
    // SourceAppUserModelIds of the sessions media_pause_all paused.
    paused_apps: Vec<HSTRING>,
    watch: Option<MediaWatch>,
    // Handlers of an older watch see a different value and do nothing.
    generation: u32,
    // Fewest Playing sessions seen since the last pause; more = someone played.
    fewest_playing: i32,
    // An event arrived since the evaluator last read the sessions.
    dirty: bool,
    // SessionsChanged arrived: subscribe the new session list.
    resubscribe: bool,
    // An event thread runs evaluate_watch.
    evaluating: bool,
}

// Serializes the media functions; the only writers of `watch` / `generation`.
static MEDIA_LOCK: Mutex<()> = Mutex::new(());
// Guards the watch state; never held across a WinRT call.
static WATCH_LOCK: Mutex<Option<WatchState>> = Mutex::new(None);

fn watch_state() -> MutexGuard<'static, Option<WatchState>> {
    WATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_watch<R>(f: impl FnOnce(&mut WatchState) -> R) -> R {
    f(watch_state().get_or_insert_with(WatchState::default))
}

// Waits for a WinRT async operation for at most MEDIA_TIMEOUT; Err on timeout (after cancelling it) or failure.
macro_rules! wait_result {
    ($operation:expr) => {{
        let operation = $operation;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        operation.when(move |result| {
            let _ = sender.send(result);
        })?;
        match receiver.recv_timeout(MEDIA_TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                let _ = operation.Cancel();
                Err(Error::from_hresult(HRESULT::from_win32(ERROR_TIMEOUT.0)))
            }
        }
    }};
}

fn media_manager() -> windows::core::Result<GlobalSystemMediaTransportControlsSessionManager> {
    native::ensure_mta()?;
    wait_result!(GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?)
}

// GetSessions as a list (the IVectorView is read once).
fn get_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
) -> windows::core::Result<Vec<GlobalSystemMediaTransportControlsSession>> {
    Ok(manager.GetSessions()?.into_iter().collect())
}

fn is_playing(session: &GlobalSystemMediaTransportControlsSession) -> windows::core::Result<bool> {
    Ok(session.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing)
}

// Sessions that cannot be read (closing) count as not playing.
fn count_playing(sessions: &[GlobalSystemMediaTransportControlsSession]) -> i32 {
    sessions.iter().filter(|session| is_playing(session).unwrap_or(false)).count() as i32
}

fn revoke(subscriptions: Vec<Subscription>) {
    for subscription in subscriptions {
        // Session already gone: nothing to do.
        let _ = subscription.session.RemovePlaybackInfoChanged(subscription.token);
    }
}

fn release_watch(watch: Option<MediaWatch>) {
    let Some(watch) = watch else {
        return;
    };
    // Manager already gone: nothing to do.
    let _ = watch.manager.RemoveSessionsChanged(watch.sessions_changed);
    revoke(watch.sessions);
}

// Under the watch lock: forgets the remembered sessions and detaches the watch (release it after unlocking).
fn take_watch(state: &mut WatchState) -> Option<MediaWatch> {
    let watch = state.watch.take();
    state.paused_apps.clear();
    state.generation = state.generation.wrapping_add(1);
    state.dirty = false;
    state.resubscribe = false;
    watch
}

fn subscribe_sessions(sessions: &[GlobalSystemMediaTransportControlsSession], generation: u32) -> Vec<Subscription> {
    let mut subscriptions = Vec::new();
    for session in sessions.iter().cloned() {
        let handler = TypedEventHandler::new(move |_, _| {
            on_media_event(generation, false);
            Ok(())
        });
        // Closing session: not watched, as in count_playing.
        if let Ok(token) = session.PlaybackInfoChanged(&handler) {
            subscriptions.push(Subscription { session, token });
        }
    }
    subscriptions
}

// One event thread at a time: re-reads the sessions after every event (a later event repeats the loop, so reads are
// in order). A rise of the Playing count above the fewest seen since the pause means the user played a remembered
// session or another app started playback: the remembered sessions are forgotten (the watch stays until the next
// media function replaces or releases it).
fn evaluate_watch() {
    loop {
        let resubscribe;
        let generation;
        let manager;
        {
            let mut guard = watch_state();
            let state = guard.get_or_insert_with(WatchState::default);
            let Some(watch) = state.watch.as_ref().filter(|_| state.dirty && !state.paused_apps.is_empty()) else {
                state.evaluating = false;
                return;
            };
            manager = watch.manager.clone();
            state.dirty = false;
            resubscribe = std::mem::take(&mut state.resubscribe);
            generation = state.generation;
        }

        let mut subscriptions = Vec::new();
        let mut subscribed = false;
        let mut playing = -1;
        // Unreadable now; the next event reads again.
        if let Ok(sessions) = get_sessions(&manager) {
            if resubscribe {
                subscriptions = subscribe_sessions(&sessions, generation);
                subscribed = true;
            }
            playing = count_playing(&sessions);
        }

        with_watch(|state| {
            if state.generation != generation {
                return;
            }
            let Some(watch) = state.watch.as_mut() else {
                return;
            };
            if subscribed {
                // `subscriptions` now holds the replaced ones.
                std::mem::swap(&mut watch.sessions, &mut subscriptions);
            } else if resubscribe {
                // GetSessions failed: the next event subscribes again.
                state.resubscribe = true;
            }
            if playing > state.fewest_playing {
                state.paused_apps.clear();
            } else if playing >= 0 {
                state.fewest_playing = playing;
            }
        });
        revoke(subscriptions);
    }
}

fn on_media_event(generation: u32, sessions_changed: bool) {
    let start = with_watch(|state| {
        let current = state.watch.is_some() && state.generation == generation && !state.paused_apps.is_empty();
        if current {
            state.dirty = true;
            state.resubscribe |= sessions_changed;
        }
        let start = current && !state.evaluating;
        if start {
            state.evaluating = true;
        }
        start
    });
    if start {
        evaluate_watch();
    }
}

/// Pauses EVERY Windows media session (GlobalSystemMediaTransportControlsSessionManager::GetSessions) whose
/// PlaybackStatus is Playing and adds their SourceAppUserModelIds to the remembered set (earlier entries stay).
/// While the set is not empty the watch follows SessionsChanged and every session's PlaybackInfoChanged: when the
/// number of Playing sessions rises above the fewest seen since this call (the user played a remembered session, or
/// any app started playback), the set is forgotten. Returns the number of sessions paused (0 = nothing was playing),
/// negative HRESULT when nothing was paused because of an error (E_FAIL = an app refused the pause,
/// HRESULT_FROM_WIN32(ERROR_TIMEOUT) = no answer within 3 s).
pub fn media_pause_all() -> i32 {
    let _media = MEDIA_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut replaced = None;
    let run = |replaced: &mut Option<MediaWatch>| -> windows::core::Result<i32> {
        let manager = media_manager()?;
        let mut paused: Vec<HSTRING> = Vec::new();
        let mut failure = S_OK;
        for session in get_sessions(&manager)? {
            let mut attempt = || -> windows::core::Result<()> {
                if !is_playing(&session)? {
                    return Ok(());
                }
                if wait_result!(session.TryPauseAsync()?)? {
                    paused.push(session.SourceAppUserModelId()?);
                } else {
                    failure = E_FAIL;
                }
                Ok(())
            };
            if let Err(e) = attempt() {
                failure = e.code();
            }
        }
        if !paused.is_empty() {
            // A fresh watch with a fresh baseline; its handlers stay inert until the generation reaches theirs.
            let generation = with_watch(|state| state.generation.wrapping_add(1));
            let mut playing = 0;
            let watch = (|| -> windows::core::Result<MediaWatch> {
                let mut watch = MediaWatch { manager: manager.clone(), sessions_changed: 0, sessions: Vec::new() };
                let handler = TypedEventHandler::new(move |_, _| {
                    on_media_event(generation, true);
                    Ok(())
                });
                match manager.SessionsChanged(&handler) {
                    Ok(token) => watch.sessions_changed = token,
                    Err(e) => {
                        release_watch(Some(watch));
                        return Err(e);
                    }
                }
                match get_sessions(&manager) {
                    Ok(sessions) => {
                        watch.sessions = subscribe_sessions(&sessions, generation);
                        playing = count_playing(&sessions);
                    }
                    Err(e) => {
                        release_watch(Some(watch));
                        return Err(e);
                    }
                }
                Ok(watch)
            })()
            // No watch: the paused sessions are still remembered for resume, only never forgotten early.
            .ok();
            let watched = watch.is_some();
            with_watch(|state| {
                *replaced = std::mem::replace(&mut state.watch, watch);
                state.generation = generation;
                state.paused_apps.extend(paused.iter().cloned());
                state.fewest_playing = playing;
                state.dirty = false;
                state.resubscribe = false;
            });
            if watched {
                // Replays an event dropped before the commit (e.g. a paused session leaving Playing after the
                // baseline read). After unlocking: on_media_event takes the watch lock. The media lock stays held, so
                // the watch cannot change before it runs.
                on_media_event(generation, false);
            }
        }
        Ok(if paused.is_empty() && failure.is_err() { failure.0 } else { paused.len() as i32 })
    };
    let result = run(&mut replaced).unwrap_or_else(|e| e.code().0);
    release_watch(replaced);
    result
}

/// If no session is Playing, resumes the remembered sessions that still exist and are still Paused (each remembered
/// entry resumes at most one session of that app); always forgets the set and stops watching. Returns the number of
/// sessions resumed (0 = nothing remembered, set forgotten by the watch, a session is playing, or none still paused),
/// negative HRESULT when nothing was resumed because of an error (same codes).
pub fn media_resume_paused() -> i32 {
    let _media = MEDIA_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut apps, watch) = with_watch(|state| (std::mem::take(&mut state.paused_apps), take_watch(state)));
    release_watch(watch);
    let mut run = || -> windows::core::Result<i32> {
        let mut result = 0;
        if apps.is_empty() {
            return Ok(result);
        }
        let sessions = get_sessions(&media_manager()?)?;
        if count_playing(&sessions) != 0 {
            return Ok(result);
        }
        let mut failure = S_OK;
        for session in &sessions {
            let mut attempt = || -> windows::core::Result<()> {
                if session.GetPlaybackInfo()?.PlaybackStatus()? != PlaybackStatus::Paused {
                    return Ok(());
                }
                // Each remembered entry resumes at most one session of that app.
                let id = session.SourceAppUserModelId()?;
                let Some(app) = apps.iter().position(|a| *a == id) else {
                    return Ok(());
                };
                apps.remove(app);
                if wait_result!(session.TryPlayAsync()?)? {
                    result += 1;
                } else {
                    failure = E_FAIL;
                }
                Ok(())
            };
            if let Err(e) = attempt() {
                failure = e.code();
            }
        }
        if result == 0 && failure.is_err() {
            result = failure.0;
        }
        Ok(result)
    };
    run().unwrap_or_else(|e| e.code().0)
}

/// Forgets the remembered sessions without resuming them and stops watching.
pub fn media_forget() {
    let _media = MEDIA_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let watch = with_watch(take_watch);
    release_watch(watch);
}
