//! Commands from the main page and the nearby popup. Waits are `off_ui` hops: the blocking part runs on a
//! worker thread and the rest continues on the UI thread.
use crate::{
    app_core::{
        aap_session::{AapSession, SessionError},
        connection_manager::{ConnectionManager, KnownDevice, SignalError},
        log, mac, native,
        settings_store::{HostSettings, MicConfig, MicMode},
        startup_registration,
    },
    audio::{
        mic_catalog,
        mic_pipeline::{MicPipeline, MicSlot, StageLoad},
    },
    nearby::{nearby_native, nearby_service::OfferState},
    ui::{
        hotkeys::Hotkeys,
        native_ui::FormWindowState,
        protocol::{JsonWriter, MessageWriter, PageMessage},
        tray_app::{Dirty, TrayApp, off_ui},
        tray_app_hotkeys::try_parse_shortcut,
        web_pane::WebPane,
    },
};
use serde_json::Value;
use std::{
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{System::SystemInformation::GetSystemDirectoryW, UI::Shell::ShellExecuteW, UI::WindowsAndMessaging::SW_SHOWNORMAL},
    core::{HSTRING, w},
};

const LINK_WAIT: Duration = Duration::from_secs(10);
const PAGE_RETRY_AFTER: Duration = Duration::from_secs(6);
pub(super) const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const HANDS_FREE_DROP_TIMEOUT: Duration = Duration::from_secs(5);
// How long a connect waits for a Disconnect still under way.
const DISCONNECT_WAIT: Duration = Duration::from_secs(8);

/// A device command, run off the UI thread with a cancel flag set after COMMAND_TIMEOUT.
pub(super) type Command = Box<dyn FnOnce(&AapSession, Option<&AtomicBool>) -> Result<bool, SessionError> + Send>;

/// Runs `f` with a flag set once `timeout` passes.
pub(super) fn with_timeout<R>(timeout: Duration, f: impl FnOnce(Option<&AtomicBool>) -> R) -> R {
    let flag = Arc::new(AtomicBool::new(false));
    let (done, finished) = mpsc::channel::<()>();
    let watchdog = flag.clone();
    std::thread::spawn(move || {
        if finished.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
            watchdog.store(true, Ordering::SeqCst);
        }
    });
    let result = f(Some(&flag));
    drop(done);
    result
}

// The error's name, for the log.
fn error_name(e: &SessionError) -> &'static str {
    match e {
        SessionError::Cancelled => "cancelled",
        SessionError::InvalidOperation(_) => "not supported",
        SessionError::ArgumentOutOfRange(_) => "out of range",
    }
}

/// A host-settings change, applied to the settings current when it is written.
pub(super) type HostChange = Arc<dyn Fn(&HostSettings) -> HostSettings + Send + Sync>;

/// The link-up and attach waits of one user connect and their cancellation, including the link wait deadline.
pub(super) struct ConnectWait {
    state: Mutex<WaitState>,
    changed: Condvar,
}

struct WaitState {
    link: bool,
    attached: bool,
    cancelled: bool,
    deadline: Instant,
}

/// The wait was cancelled or its deadline passed.
struct Cancelled;

impl ConnectWait {
    fn new(deadline_after: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WaitState {
                link: false,
                attached: false,
                cancelled: false,
                deadline: Instant::now() + deadline_after,
            }),
            changed: Condvar::new(),
        })
    }

    /// Any thread; true the first time.
    pub(super) fn complete_link(&self) -> bool {
        self.set(|s| std::mem::replace(&mut s.link, true))
    }

    /// Any thread; true the first time.
    pub(super) fn complete_attach(&self) -> bool {
        self.set(|s| std::mem::replace(&mut s.attached, true))
    }

    fn cancel(&self) {
        self.set(|s| std::mem::replace(&mut s.cancelled, true));
    }

    fn cancel_after(&self, delay: Duration) {
        self.set(|s| {
            s.deadline = Instant::now() + delay;
            true
        });
    }

    // Returns whether the flag was unset before.
    fn set(&self, change: impl FnOnce(&mut WaitState) -> bool) -> bool {
        let was = change(&mut self.state.lock().unwrap());
        self.changed.notify_all();
        !was
    }

    fn check(&self) -> Result<(), Cancelled> {
        let s = self.state.lock().unwrap();
        if s.cancelled || Instant::now() >= s.deadline { Err(Cancelled) } else { Ok(()) }
    }

    /// Ok(true) once `done`, Ok(false) when `timeout` passed first, Err when cancelled or past the deadline first.
    fn wait(&self, done: fn(&WaitState) -> bool, timeout: Option<Duration>) -> Result<bool, Cancelled> {
        let until = timeout.map(|t| Instant::now() + t);
        let mut s = self.state.lock().unwrap();
        loop {
            if done(&s) {
                return Ok(true);
            }
            let now = Instant::now();
            if s.cancelled || now >= s.deadline {
                return Err(Cancelled);
            }
            if until.is_some_and(|until| now >= until) {
                return Ok(false);
            }
            let next = until.map_or(s.deadline, |until| until.min(s.deadline));
            s = self.changed.wait_timeout(s, next - now).unwrap().0;
        }
    }
}

fn find(connections: &ConnectionManager, address: u64) -> Option<KnownDevice> {
    connections.get_devices().into_iter().find(|d| d.address == address)
}

fn is_session(connections: &ConnectionManager, address: u64) -> bool {
    connections.session().is_some_and(|s| s.address() == address)
}

fn as_bool(value: &Value) -> Option<bool> {
    value.as_bool()
}

fn as_i32(value: &Value) -> Option<i32> {
    value.as_i64().and_then(|v| i32::try_from(v).ok())
}

impl TrayApp {
    pub(super) fn on_main_message(self: &Rc<Self>, pane: &Rc<WebPane>, m: PageMessage) {
        let Some(main) = self.main.borrow().clone() else {
            return;
        };
        if !Rc::ptr_eq(main.pane(), pane) {
            return;
        }
        // A volume drag sends one preview per step; only the release is logged.
        if m.r#type != "previewMixerVolume" {
            log::info("ui", format!("main command {}", describe(&m)));
        }
        let id = match m.id.as_deref().map(mac::try_parse) {
            Some((true, address)) => address,
            _ => 0,
        };
        let value = &m.value;
        match m.r#type.as_str() {
            "ready" => {
                if self.main_shown.get() {
                    self.send_main_init();
                }
            }
            "connect" if id != 0 => self.connect(id),
            "cancel" if id != 0 => self.cancel(id),
            "disconnect" if id != 0 => self.disconnect(id, false),
            "reconnect" if id != 0 => self.disconnect(id, true),
            "setListeningMode" => {
                if let Some(mode) = MessageWriter::try_parse(m.mode.as_deref()) {
                    self.run_command(Box::new(move |s, ct| s.set_listening_mode(mode, ct)), Dirty::LISTENING_MODE);
                }
            }
            "setToggle" => {
                if let Some(on) = as_bool(value) {
                    self.toggle(m.name.as_deref(), on);
                }
            }
            "setHeartRate" => {
                if let Some(on) = as_bool(value) {
                    self.run_command(Box::new(move |s, _| s.set_heart_rate(on)), Dirty::HEART_RATE);
                }
            }
            "setHearingAid" => {
                if let Some(on) = as_bool(value) {
                    self.run_command(Box::new(move |s, ct| s.set_hearing_aid(on, ct)), Dirty::SETTINGS);
                }
            }
            "setMediaAssist" if matches!(m.name.as_deref(), Some("calls" | "media")) => {
                if let Some(on) = as_bool(value) {
                    let calls = m.name.as_deref() == Some("calls");
                    self.run_command(
                        Box::new(move |s, ct| if calls { s.set_media_assist_calls(on, ct) } else { s.set_media_assist_media(on, ct) }),
                        Dirty::SETTINGS,
                    );
                }
            }
            "setMicSide" => {
                if let Some(side) = MessageWriter::try_parse(m.side.as_deref()) {
                    self.run_command(Box::new(move |s, ct| s.set_mic_side(side, ct)), Dirty::SETTINGS);
                }
            }
            "setPressSpeed" => {
                if let Some(speed) = MessageWriter::try_parse(value.as_str()) {
                    self.run_command(Box::new(move |s, ct| s.set_press_speed(speed, ct)), Dirty::SETTINGS);
                }
            }
            "setHoldDuration" => {
                if let Some(hold) = MessageWriter::try_parse(value.as_str()) {
                    self.run_command(Box::new(move |s, ct| s.set_hold_duration(hold, ct)), Dirty::SETTINGS);
                }
            }
            "setToneVolume" => {
                if let Some(v) = value.as_f64() {
                    // The AirPods reject tone volumes below 15%.
                    let volume = v.round_ties_even().clamp(15., 100.) as u8;
                    self.run_command(Box::new(move |s, ct| s.set_tone_volume(volume, ct)), Dirty::SETTINGS);
                }
            }
            "setAdaptiveStrength" => {
                if let Some(v) = value.as_f64() {
                    let strength = v.round_ties_even().clamp(0., 100.) as u8;
                    self.run_command(Box::new(move |s, ct| s.set_adaptive_strength(strength, ct)), Dirty::SETTINGS);
                }
            }
            "micTest" => self.mic_test(),
            "setHostSetting" if id != 0 => self.set_host_setting(id, m.name.as_deref(), value),
            "setStemModes" if id != 0 && m.modes.is_some() => self.set_stem_modes(id, m.modes.as_deref().unwrap_or_default()),
            "setMicModes" => {
                if let Some(modes) = MicConfig::try_parse_modes(m.modes.as_deref()) {
                    self.save_mic_config(MicConfig { modes, ..self.settings.mic() });
                }
            }
            "setMicModel" => {
                let mode: Option<MicMode> = MessageWriter::try_parse(m.mode.as_deref());
                if let (Some(mode), Some(name)) = (mode, m.name.as_deref())
                    && mic_catalog::find_model(mode, name).is_some()
                {
                    let mut config = self.settings.mic();
                    config.models.insert(mode, name.to_string());
                    self.save_mic_config(config);
                }
            }
            "setEnhancement" => {
                let valid = value.is_null() || value.as_str().is_some_and(|id| mic_catalog::find_enhancement(id).is_some());
                if valid {
                    self.save_mic_config(MicConfig { enhancement: value.as_str().map(str::to_string), ..self.settings.mic() });
                }
            }
            "setMixerSource" if m.id.is_some() => {
                if let Some(on) = as_bool(value) {
                    self.mixer.set_picked(m.id.as_deref().unwrap_or_default(), on);
                    self.send_mixer();
                }
            }
            "setMixerVolume" | "previewMixerVolume" if m.id.is_some() => {
                if let Some(percent) = as_i32(value).filter(|p| (0..=100).contains(p)) {
                    self.mixer.set_volume(m.id.as_deref().unwrap_or_default(), percent, m.r#type == "setMixerVolume");
                }
            }
            "setMixerEnabled" => {
                if let Some(on) = as_bool(value) {
                    self.mixer.set_enabled(on);
                    self.send_mixer();
                }
            }
            "setHotkey" if Hotkeys::is_action(m.name.as_deref()) => {
                if let Some(shortcut) = try_parse_shortcut(value) {
                    self.set_hotkey(m.name.as_deref().unwrap_or_default(), shortcut);
                }
            }
            "recordHotkey" => {
                if let Some(recording) = as_bool(value) {
                    self.hotkeys.pause(recording);
                    if !recording {
                        // Registering again tells which hotkeys another app took meanwhile.
                        self.send_hotkeys();
                    }
                }
            }
            "setHotkeySounds" => {
                if let Some(sounds) = as_bool(value) {
                    self.save_hotkeys(crate::app_core::settings_store::HotkeyConfig { sounds, ..self.settings.hotkeys() });
                    self.send_hotkeys();
                }
            }
            "setMixerFilter" if matches!(m.name.as_deref(), Some("disconnected" | "disabled")) => {
                if let Some(show) = as_bool(value) {
                    // The page sends "show"; the prefs store "hide" so a missing value shows everything.
                    let hide = !show;
                    let mut prefs = self.prefs.borrow().clone();
                    if m.name.as_deref() == Some("disconnected") {
                        prefs.mixer_hide_disconnected = hide;
                    } else {
                        prefs.mixer_hide_disabled = hide;
                    }
                    self.save_prefs(prefs);
                    self.send_mixer();
                }
            }
            "setTheme" if matches!(m.theme.as_deref(), Some("light" | "dark" | "auto")) => {
                let mut prefs = self.prefs.borrow().clone();
                prefs.theme = m.theme.clone().unwrap_or_default();
                self.save_prefs(prefs);
                self.apply_theme();
                self.send_prefs_to_popup();
            }
            "setAccent" => {
                if let Some(on) = as_bool(value) {
                    let mut prefs = self.prefs.borrow().clone();
                    prefs.use_accent = on;
                    self.save_prefs(prefs);
                    self.send_prefs_to_popup();
                }
            }
            "setStartup" => {
                if let Some(on) = as_bool(value) {
                    self.set_startup(on);
                }
            }
            "setLanguage" => {
                if let Some(code) = m.code.as_deref() {
                    self.set_language(code);
                }
            }
            "openBluetoothSettings" => launch("ms-settings:bluetooth"),
            "retryBluetooth" => self.service.retry(),
            "setSpeakerSwitch" | "setSpeakerResume" | "setLowBatteryAlert" | "setCasePopup" => {
                if let Some(on) = as_bool(value) {
                    let mut prefs = self.prefs.borrow().clone();
                    match m.r#type.as_str() {
                        "setSpeakerSwitch" => prefs.speaker_switch = on,
                        "setSpeakerResume" => prefs.speaker_resume = on,
                        "setLowBatteryAlert" => prefs.low_battery_alert = on,
                        _ => prefs.case_popup = on,
                    }
                    self.save_prefs(prefs);
                    self.routing.settings_changed();
                    if !on && m.r#type == "setCasePopup" {
                        self.update_popup();
                    }
                }
            }
            "checkUpdate" => self.check_update(true),
            "updateNow" => self.start_update(),
            "cancelUpdate" => self.cancel_update(),
            "openReleaseNotes" => self.open_release_page(),
            "dismissUpdate" => {
                let available = self.update.borrow().available.clone();
                if !available.is_empty() {
                    // Hidden for this version only; a newer version shows the note again.
                    let mut prefs = self.prefs.borrow().clone();
                    prefs.dismissed_update = Some(available);
                    self.save_prefs(prefs);
                    self.send_update();
                }
            }
            // Windows 11 "Add a device" dialog.
            "openAddDevice" => launch("ms-settings-connectabledevices:devicediscovery"),
            "openLegal" if matches!(m.name.as_deref(), Some("license" | "notices")) => {
                open_legal(m.name.as_deref() == Some("license"))
            }
            "getStarted" => {
                let mut prefs = self.prefs.borrow().clone();
                prefs.first_run_done = true;
                self.save_prefs(prefs);
                // The welcome page fitted the window to itself; the app goes back to the user's height.
                main.set_height_dip(self.prefs.borrow().window_height);
            }
            "restartWindows" => restart_windows(),
            "minimize" => main.set_window_state(FormWindowState::Minimized),
            "close" => self.hide_main(),
            "beginDrag" => main.begin_drag(),
            "fitHeight" if !self.prefs.borrow().first_run_done && m.height > 0. => main.fit_content_height(m.height),
            _ => {}
        }
    }

    pub(super) fn on_popup_message(self: &Rc<Self>, pane: &Rc<WebPane>, m: PageMessage) {
        if !self.popup.borrow().as_ref().is_some_and(|p| Rc::ptr_eq(p.pane(), pane)) {
            return;
        }
        log::info("ui", format!("popup command {}", describe(&m)));
        match m.r#type.as_str() {
            "ready" => self.send_popup_init(),
            "popupConnect" => {
                if let Some((true, address)) = m.id.as_deref().map(mac::try_parse) {
                    let nearby = self.nearby.clone();
                    std::thread::spawn(move || nearby.connect_async(address));
                }
            }
            "popupCancel" => self.nearby.cancel_connect(),
            "popupDismiss" => {
                for id in m.ids.iter().flatten() {
                    if let (true, address) = mac::try_parse(id) {
                        self.nearby.dismiss(address);
                    }
                }
            }
            "popupSize" => self.on_popup_size(m.height),
            "announce" => {
                if let (Some(popup), Some(text)) = (self.popup.borrow().as_ref(), m.value.as_str()) {
                    crate::ui::uia::announce(popup.handle(), text);
                }
            }
            _ => {}
        }
    }

    // ---- Connect / disconnect (only user clicks may page the AirPods) ----

    pub(super) fn connect(self: &Rc<Self>, address: u64) {
        let app = self.clone();
        self.connect_core_async(
            address,
            Box::new(move |failure| {
                if let Some(failure) = failure {
                    app.send_toast(failure, address, None);
                }
            }),
        );
    }

    /// `then` gets the toast id of the failure, or None (connected, cancelled or already connecting).
    pub(super) fn connect_core_async(self: &Rc<Self>, address: u64, then: Box<dyn FnOnce(Option<&'static str>)>) {
        let a = mac::format(address);
        if !self.connecting.borrow_mut().insert(address) {
            log::info("ui", format!("connect {a}: already connecting"));
            then(None);
            return;
        }
        self.cancelled.borrow_mut().remove(&address);
        self.send_devices(false);
        self.log_conn();
        let connections = self.connections.clone();
        let app = self.clone();
        off_ui(
            move || {
                // Right after a Disconnect, Windows may still be dropping the link; joining that link would end
                // disconnected, so wait for the disconnect to finish first.
                let pending = connections.disconnect_finished(address);
                if !pending.is_completed() {
                    log::info("ui", format!("connect {a}: waiting for the disconnect still under way"));
                    if pending.wait(Some(DISCONNECT_WAIT)) == Err(SignalError::Timeout) {
                        log::info("ui", format!("connect {a}: the disconnect did not end within 8 s; connecting anyway"));
                    }
                }
            },
            move |()| app.connect_core_step(address, then),
        );
    }

    fn connect_core_step(self: &Rc<Self>, address: u64, then: Box<dyn FnOnce(Option<&'static str>)>) {
        // Cancel pressed while a Disconnect was still being waited for.
        if self.cancelled.borrow().contains(&address) {
            self.connect_core_done(address, None, then);
            return;
        }
        let a = mac::format(address);
        let offer_state = self.offer_by_address.borrow().get(&address).map(|o| o.state);
        let app = self.clone();
        if let Some(state @ (OfferState::Offer | OfferState::Failed)) = offer_state {
            log::info("ui", format!("connect {a}: through the nearby offer ({state:?})"));
            let nearby = self.nearby.clone();
            let connections = self.connections.clone();
            off_ui(
                move || {
                    nearby.connect_async(address);
                    is_session(&connections, address)
                },
                move |connected| app.connect_core_done(address, (!connected).then_some("connectFailed"), then),
            );
        } else if !find(&self.connections, address).is_some_and(|d| d.link_up)
            && native::get_interfaces(&native::RADIO_INTERFACE).is_empty()
        {
            self.connect_core_done(address, Some("bluetoothOff"), then);
        } else {
            self.connect_audio_async(
                address,
                Box::new(move |ok| app.connect_core_done(address, (!ok).then_some("connectFailed"), then)),
            );
        }
    }

    fn connect_core_done(&self, address: u64, failure: Option<&'static str>, then: Box<dyn FnOnce(Option<&'static str>)>) {
        self.connecting.borrow_mut().remove(&address);
        self.send_devices(false);
        let cancelled = self.cancelled.borrow_mut().remove(&address);
        let session = self.connections.session().map_or("none".to_string(), |s| mac::format(s.address()));
        log::info(
            "ui",
            format!(
                "connect {}: done, failure={}, cancelled={cancelled}, session={session}",
                mac::format(address),
                failure.unwrap_or("none")
            ),
        );
        self.log_conn();
        then(if cancelled { None } else { failure });
    }

    /// Brings the link up if needed, then attaches, within LINK_WAIT. An attach by the connection manager itself also
    /// counts; false on timeout, attach failure or Cancel.
    fn connect_audio_async(self: &Rc<Self>, address: u64, then: Box<dyn FnOnce(bool)>) {
        let wait = ConnectWait::new(LINK_WAIT);
        self.connect_cancels.borrow_mut().insert(address, wait.clone());
        self.shared.link_waits.lock().unwrap().insert(address, wait.clone());
        let connections = self.connections.clone();
        let shared = self.shared.clone();
        let app = self.clone();
        off_ui(
            move || {
                let ok = connect_audio(address, &wait, &connections);
                shared.link_waits.lock().unwrap().remove(&address);
                ok
            },
            move |ok| {
                app.connect_cancels.borrow_mut().remove(&address);
                then(ok);
            },
        );
    }

    pub(super) fn cancel(&self, address: u64) {
        if !self.connecting.borrow().contains(&address) {
            return;
        }
        log::info("ui", format!("connect {}: cancel requested", mac::format(address)));
        self.cancelled.borrow_mut().insert(address);
        let wait = self.connect_cancels.borrow().get(&address).cloned();
        match wait {
            Some(wait) => wait.cancel(),
            None => self.nearby.cancel_connect(),
        }
    }

    // The core detaches at once, so "notConnected" shows immediately. A failed disconnect means the pair is attached
    // again: toast and resend the real devices and state.
    pub(super) fn disconnect(self: &Rc<Self>, address: u64, reconnect: bool) {
        if !is_session(&self.connections, address) {
            if reconnect {
                self.connect(address);
            }
            return;
        }
        let mic = self.mic.clone();
        let connections = self.connections.clone();
        let app = self.clone();
        off_ui(
            move || {
                mic.stop_stream_async();
                // Checked again under the core's gate: a switch meanwhile never disconnects another pair.
                connections.disconnect_pair_async(address)
            },
            move |ok| {
                log::info("ui", format!("disconnect {}: {ok}, reconnect={reconnect}", mac::format(address)));
                if !ok {
                    app.send_toast("disconnectFailed", address, None);
                    app.send_real_state();
                }
                if reconnect {
                    app.connect(address);
                }
            },
        );
    }

    pub(super) fn find(&self, address: u64) -> Option<KnownDevice> {
        find(&self.connections, address)
    }

    // ---- Device commands: success shows through the core's Changed event; failure sends the current value back ----

    // The core stores the cycle and writes it on every attach. Always answers with the stored value; a failed write
    // also toasts noResponse.
    fn set_stem_modes(self: &Rc<Self>, address: u64, names: &[String]) {
        let app = self.clone();
        let finish = move |app: &Rc<TrayApp>| {
            *app.devices.borrow_mut() = app.connections.get_devices();
            app.send_devices(true);
        };
        let session = self.connections.session().filter(|s| s.address() == address);
        let (Some(session), Some(modes)) = (session, MessageWriter::try_parse_stem_modes(names)) else {
            finish(self);
            return;
        };
        let joined = names.join(",");
        off_ui(
            move || match with_timeout(COMMAND_TIMEOUT, |ct| session.set_stem_modes(modes, ct)) {
                Ok(ok) => ok,
                // No reply in time.
                Err(SessionError::Cancelled) => false,
                Err(e) => {
                    log::warn("ui", format!("setStemModes {} [{joined}] rejected: {e}", mac::format(address)));
                    true
                }
            },
            move |ok| {
                if !ok {
                    app.send_toast("noResponse", address, None);
                }
                finish(&app);
            },
        );
    }

    fn toggle(self: &Rc<Self>, name: Option<&str>, on: bool) {
        let command: Option<Command> = match name {
            Some("earDetection") => Some(Box::new(move |s, ct| s.set_ear_detection(on, ct))),
            Some("conversationAwareness") => Some(Box::new(move |s, ct| s.set_conversation_awareness(on, ct))),
            Some("personalizedVolume") => Some(Box::new(move |s, ct| s.set_personalized_volume(on, ct))),
            Some("oneBudAnc") => Some(Box::new(move |s, ct| s.set_one_bud_anc(on, ct))),
            Some("allowOff") => Some(Box::new(move |s, ct| s.set_allow_off(on, ct))),
            _ => None,
        };
        if let Some(command) = command {
            self.run_command(command, Dirty::SETTINGS);
        }
    }

    pub(super) fn run_command(self: &Rc<Self>, command: Command, field: Dirty) {
        self.run_command_async(command, field, true, Box::new(|_| {}));
    }

    /// `then` gets false when not applied; the page then gets the current value back, and the noResponse toast when
    /// `toast`.
    pub(super) fn run_command_async(self: &Rc<Self>, command: Command, field: Dirty, toast: bool, then: Box<dyn FnOnce(bool)>) {
        let session = self.connections.session();
        let app = self.clone();
        let worker_session = session.clone();
        off_ui(
            move || match &worker_session {
                Some(session) => with_timeout(COMMAND_TIMEOUT, |ct| command(session, ct)).unwrap_or_else(|e| {
                    // No reply in time, or unsupported by the device (not enrolled, no heart-rate sensor).
                    log::warn("ui", format!("device command failed: {} {e}", error_name(&e)));
                    false
                }),
                None => false,
            },
            move |ok| {
                if ok {
                    then(true);
                    return;
                }
                let address = session.as_ref().map_or(0, |s| s.address());
                log::warn(
                    "ui",
                    format!("device command not applied (session={})", if address == 0 { "none".to_string() } else { mac::format(address) }),
                );
                if let Some(current) = app.connections.session()
                    && app.main_live()
                {
                    app.send_state_deltas(field, &current.state(), true);
                }
                if toast {
                    app.send_toast("noResponse", address, None);
                }
                then(false);
            },
        );
    }

    // ---- Host settings and app prefs ----

    fn set_host_setting(self: &Rc<Self>, address: u64, name: Option<&str>, value: &Value) {
        let change: Option<HostChange> = match name {
            Some("disableHandsFree") if value.is_boolean() => {
                let off = value.as_bool() == Some(true);
                Some(Arc::new(move |s| HostSettings { disable_hands_free: off, ..s.clone() }))
            }
            Some("lowLatency") if value.is_boolean() => {
                let on = value.as_bool() == Some(true);
                Some(Arc::new(move |s| HostSettings { low_latency: on, ..s.clone() }))
            }
            Some("lowLatencyMic") if value.is_boolean() => {
                let on = value.as_bool() == Some(true);
                Some(Arc::new(move |s| HostSettings { low_latency_mic: on, ..s.clone() }))
            }
            Some("hdVoice") if value.is_boolean() => {
                let hd = value.as_bool() == Some(true);
                Some(Arc::new(move |s| HostSettings { hd_voice: hd, ..s.clone() }))
            }
            // The pipeline loads the new effective mode's model (HostSettingsChanged).
            Some("micMode") => MessageWriter::try_parse::<MicMode>(value.as_str())
                .map(|mode| Arc::new(move |s: &HostSettings| HostSettings { mic_mode: mode, ..s.clone() }) as HostChange),
            Some("duckPercent") => as_i32(value)
                .filter(|duck| (10..=90).contains(duck))
                .map(|duck| Arc::new(move |s: &HostSettings| HostSettings { duck_percent: duck, ..s.clone() }) as HostChange),
            _ => None,
        };
        match change {
            Some(change) => {
                let app = self.clone();
                self.apply_host_settings_async(address, change, true, Box::new(move |_| app.send_host_settings(address)));
            }
            None => self.send_host_settings(address),
        }
    }

    /// Only the attached pair is editable, and Hands-Free one change at a time; `then` gets false otherwise, or when
    /// Windows refused the change (the saved value goes back). `change` applies to the settings current at the time
    /// of writing, so a change made meanwhile is kept. The caller sends the host settings to the page.
    pub(super) fn apply_host_settings_async(
        self: &Rc<Self>,
        address: u64,
        change: HostChange,
        toast: bool,
        then: Box<dyn FnOnce(bool)>,
    ) {
        let current = self.settings.get(address);
        let next = change(&current);
        // Windows' Hands-Free changes (HD voice turns it off too).
        let hands_free = hands_free_off(&self.connections, address, &next) != hands_free_off(&self.connections, address, &current);
        if !is_session(&self.connections, address)
            || (hands_free && self.hands_free_applying.borrow().contains_key(&address))
        {
            then(false);
            return;
        }
        if hands_free {
            self.set_hands_free_applying(address, true);
        }
        let low_latency_failures = self.shared.low_latency_failures.load(Ordering::SeqCst);
        let connections = self.connections.clone();
        let settings = self.settings.clone();
        let mic = self.mic.clone();
        let shared = self.shared.clone();
        let app = self.clone();
        let ticket = HOST_WRITE_TICKETS.fetch_add(1, Ordering::SeqCst);
        off_ui(
            move || {
                let _turn = HostWriteTurn::wait(ticket);
                let mut current = settings.get(address);
                let mut next = change(&current);
                // Disabling Hands-Free while it is in use leaves the A2DP stream paused for good: drop it first.
                if hands_free_off(&connections, address, &next)
                    && !hands_free_off(&connections, address, &current)
                    && mic.hands_free_in_use()
                {
                    drop_hands_free(&mic, address);
                    current = settings.get(address);
                    next = change(&current);
                }
                if let Err(e) = connections.set_host_settings_async(address, next.clone()) {
                    // Inside this turn, so a write queued meanwhile isn't overwritten by the revert.
                    revert_hands_free(&connections, address, current);
                    return Err(e.to_string());
                }
                // The keep-alive raises Failed synchronously inside the call when Windows refuses the stream.
                if next.low_latency
                    && !current.low_latency
                    && shared.low_latency_failures.load(Ordering::SeqCst) != low_latency_failures
                {
                    return connections.set_host_settings_async(address, current).map(|_| false).map_err(|e| e.to_string());
                }
                Ok(true)
            },
            move |result| {
                if hands_free {
                    app.set_hands_free_applying(address, false);
                }
                match result {
                    Ok(ok) => then(ok),
                    Err(e) => {
                        log::warn("ui", format!("host setting change failed: {e}"));
                        if toast {
                            app.send_toast("handsFreeFailed", address, None);
                        }
                        then(false);
                    }
                }
            },
        );
    }

    // Counts Hands-Free changes in flight; the page shows a loader while any runs.
    pub(super) fn set_hands_free_applying(&self, address: u64, applying: bool) {
        let count = {
            let mut applying_by = self.hands_free_applying.borrow_mut();
            let count = applying_by.get(&address).copied().unwrap_or(0) + if applying { 1 } else { -1 };
            if count > 0 {
                applying_by.insert(address, count);
            } else {
                applying_by.remove(&address);
            }
            count
        };
        if count == if applying { 1 } else { 0 } {
            self.send_host_settings(address);
        }
    }

    // A failed load keeps the previous stage running and toasts its code, except when dropped by a detach (address 0).
    /// The mode model `id` can't keep up on this PC: every mode set to it moves to the next lighter model, saved like a
    /// pick on the Mic page. Nothing changes when it is already the lightest or no longer chosen.
    pub(super) fn step_down_mic_model(&self, id: &str) {
        let mut config = self.settings.mic();
        let mut changed = false;
        for (&mode, model) in config.models.iter_mut() {
            if model == id
                && let Some(lighter) = mic_catalog::lighter_model(mode, id)
            {
                log::warn("mic", format!("{id} is too slow on this PC: {mode:?} now uses {}", lighter.id));
                *model = lighter.id.to_string();
                changed = true;
            }
        }
        if changed {
            self.save_mic_config(config);
        }
    }

    pub(super) fn apply_mic_stage(&self, address: u64, slot: MicSlot, id: Option<String>, load: StageLoad, code: Option<String>) {
        let json = self.message("micStage", |w| {
            w.write_string("slot", MessageWriter::camel(slot));
            w.write_string_or_null("id", id.as_deref());
            w.write_string("state", MessageWriter::camel(load));
        });
        self.mic_stages.borrow_mut()[slot as usize] = Some(json.clone());
        self.post_main(json);
        if load == StageLoad::Failed && address != 0 {
            self.send_toast("micModelFailed", address, code.as_deref());
        }
    }

    // The pipeline follows through MicConfigChanged.
    fn save_mic_config(&self, config: MicConfig) {
        if let Err(e) = self.settings.set_mic(config) {
            // Kept for this session; the next successful save writes it.
            log::warn("ui", format!("mic config not saved: {e}"));
        }
        let json = self.message("micConfig", |w| MessageWriter::write_mic_config(w, "config", &self.settings.mic()));
        self.post_main(json);
    }

    pub(super) fn write_update(&self, w: &mut JsonWriter) {
        let u = self.update.borrow();
        w.write_start_object("update");
        w.write_string("version", env!("CARGO_PKG_VERSION"));
        w.write_string_or_null("available", Some(u.available.as_str()).filter(|a| !a.is_empty()));
        w.write_string("status", MessageWriter::camel(u.status));
        w.write_number("progress", u.progress);
        // Without a signed setup "Update now" opens the release page instead.
        w.write_boolean("oneClick", u.release.as_ref().is_some_and(|r| r.setup.is_some()));
        w.write_boolean("checked", u.checked);
        w.write_string_or_null("dismissed", self.prefs.borrow().dismissed_update.as_deref());
        w.write_end_object();
    }

    pub(super) fn send_adapter(&self) {
        if self.exiting.get() {
            return;
        }
        self.post_main(self.message("adapter", |w| w.write_boolean("unsupported", self.adapter_unsupported.get())));
    }

    pub(super) fn send_restart(&self) {
        if self.exiting.get() {
            return;
        }
        self.post_main(self.message("restart", |w| w.write_boolean("pending", self.restart_pending.get())));
    }

    pub(super) fn send_update(&self) {
        if self.exiting.get() {
            return;
        }
        self.post_main(self.message("update", |w| self.write_update(w)));
    }

    pub(super) fn send_startup_pref(&self) {
        self.post_main(self.message("prefs", |w| w.write_boolean("startup", startup_registration::is_enabled())));
    }

    // Tray "Start with Windows": the window's switch gets the new value.
    pub(super) fn toggle_startup_from_tray(self: &Rc<Self>) {
        self.set_startup(!startup_registration::is_enabled());
    }

    // schtasks takes a moment, so off the UI thread; the window's switch then gets the real state either way.
    fn set_startup(self: &Rc<Self>, enabled: bool) {
        let app = self.clone();
        off_ui(
            move || startup_registration::set_enabled(enabled),
            move |result| {
                if let Err(e) = result {
                    log::warn("ui", format!("startup registration not changed: {e}"));
                }
                app.send_startup_pref();
            },
        );
    }

    // "" = Same as Windows. Both pages relabel in place; the tray and notifications read labels on use.
    fn set_language(&self, code: &str) {
        let choice = if code.is_empty() { "system" } else { code };
        if choice != "system" && !self.locales.has_file(choice) {
            return;
        }
        let mut prefs = self.prefs.borrow().clone();
        prefs.language = choice.to_string();
        self.save_prefs(prefs);
        *self.locale.borrow_mut() = self.locales.resolve(choice);
        log::info("ui", format!("language {choice} -> {}", self.locale.borrow().code));
        self.update_tray();
        let json = self.message("labels", |w| MessageWriter::write_locale(w, &self.locale.borrow()));
        self.post_main(json.clone());
        self.post_popups(&json);
    }
}

// Command type plus its set fields, for the log (none are secret).
fn describe(m: &PageMessage) -> String {
    let mut text = m.r#type.clone();
    let mut field = |name: &str, value: Option<&str>| {
        if let Some(value) = value {
            text.push_str(&format!(" {name}={value}"));
        }
    };
    field("id", m.id.as_deref());
    field("mode", m.mode.as_deref());
    field("name", m.name.as_deref());
    field("side", m.side.as_deref());
    field("theme", m.theme.as_deref());
    field("code", m.code.as_deref());
    // PageMessage reads an absent value as null, so null is left out.
    if !m.value.is_null() {
        field("value", Some(&m.value.to_string()));
    }
    if let Some(ids) = &m.ids {
        field("ids", Some(&ids.join(",")));
    }
    if m.height != 0. {
        field("height", Some(&m.height.to_string()));
    }
    text
}

/// Blocking body of the audio connect, on a worker thread.
fn connect_audio(address: u64, wait: &ConnectWait, connections: &ConnectionManager) -> bool {
    let a = mac::format(address);
    let attempt = || -> Result<bool, Cancelled> {
        if !find(connections, address).is_some_and(|d| d.link_up) {
            log::info("ui", format!("connect {a}: link down, asking Windows to connect audio"));
            wait.check()?;
            let hr = nearby_native::wpn_bt_connect_audio(address);
            log::info("ui", format!("connect {a}: connect audio hr=0x{hr:08X}, waiting for link"));
            if !wait.wait(|s| s.link, Some(PAGE_RETRY_AFTER))? {
                wait.cancel_after(LINK_WAIT);
                wait.check()?;
                let hr = nearby_native::wpn_bt_connect_audio(address);
                log::info(
                    "ui",
                    format!("connect {a}: no link after {} s, connect audio again hr=0x{hr:08X}", PAGE_RETRY_AFTER.as_secs()),
                );
            }
            wait.wait(|s| s.link, None)?;
            log::info("ui", format!("connect {a}: link up"));
        } else {
            log::info("ui", format!("connect {a}: link already up"));
        }
        // Off the UI thread: the attach waits up to 10 s for the service's answer.
        if is_session(connections, address) || connections.connect_async(address) {
            log::info("ui", format!("connect {a}: attached"));
            return Ok(true);
        }
        // The connection manager may still be attaching this pair on its own after the link-up event.
        log::info("ui", format!("connect {a}: ConnectAsync false, waiting for an attach until the deadline"));
        wait.wait(|s| s.attached, None)?;
        log::info("ui", format!("connect {a}: attached by the connection manager"));
        Ok(true)
    };
    match attempt() {
        Ok(attached) => attached,
        Err(Cancelled) => {
            let attached_now = is_session(connections, address);
            let link_up = find(connections, address).map_or(String::new(), |d| d.link_up.to_string());
            log::info("ui", format!("connect {a}: timed out or cancelled, attached={attached_now}, linkUp={link_up}"));
            attached_now
        }
    }
}

// Host setting writes run one at a time in call order, so two quick changes can't both start from the same snapshot.
static HOST_WRITE_TICKETS: AtomicU64 = AtomicU64::new(0);
static HOST_WRITE_TURN: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

struct HostWriteTurn;

impl HostWriteTurn {
    // Worker thread: blocks until every earlier ticket has finished.
    fn wait(ticket: u64) -> Self {
        let (serving, turn) = &HOST_WRITE_TURN;
        drop(turn.wait_while(serving.lock().unwrap(), |serving| *serving != ticket).unwrap());
        Self
    }
}

impl Drop for HostWriteTurn {
    fn drop(&mut self) {
        let (serving, turn) = &HOST_WRITE_TURN;
        *serving.lock().unwrap() += 1;
        turn.notify_all();
    }
}

fn hands_free_off(connections: &ConnectionManager, address: u64, settings: &HostSettings) -> bool {
    settings.disable_hands_free || connections.hd_voice_on(address, settings)
}

// Disconnects only Hands-Free (A2DP stays) and waits until it is no longer in use. Worker thread.
fn drop_hands_free(mic: &MicPipeline, address: u64) {
    let hr = native::wpn_bt_disconnect_handsfree(address);
    log::info("ui", format!("hands-free {}: in use, disconnect hands-free hr=0x{hr:08X}", mac::format(address)));
    if hr < 0 {
        return;
    }
    if mic.hands_free_ended_async(HANDS_FREE_DROP_TIMEOUT) {
        log::info("ui", "hands-free: no longer in use");
    } else {
        log::warn("ui", format!("hands-free: still in use after {} s", HANDS_FREE_DROP_TIMEOUT.as_secs()));
    }
}

// Worker thread.
fn revert_hands_free(connections: &ConnectionManager, address: u64, previous: HostSettings) {
    if let Err(e) = connections.set_host_settings_async(address, previous) {
        // Windows keeps its current state; the saved setting is already reverted.
        log::warn("ui", format!("hands-free revert failed: {e}"));
    }
}

// Embedded like the web UI, so the texts open from any folder the exe runs in, not only the release bundle.
fn open_legal(license: bool) {
    let (file, text): (&str, &[u8]) = if license {
        ("LICENSE.txt", include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../LICENSE")))
    } else {
        ("THIRD-PARTY-NOTICES.txt", include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../THIRD-PARTY-NOTICES.md")))
    };
    let dir = std::env::temp_dir().join("Near");
    let path = dir.join(file);
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, text)) {
        log::warn("ui", format!("{} not written: {e}", path.display()));
        return;
    }
    launch(&path.to_string_lossy());
}

pub(super) fn launch(target: &str) {
    let result = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(target), None, None, SW_SHOWNORMAL) };
    // Values up to 32 are errors (no handler registered for the target, among others).
    if result.0 as usize <= 32 {
        log::warn("ui", format!("launch {target} failed: {}", windows::core::Error::from_thread()));
    }
}

// Confirmed on the restart page; a standard user may restart Windows without elevation.
fn restart_windows() {
    log::info("ui", "restarting Windows: shutdown.exe /r /t 0");
    let mut system = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    let shutdown = std::path::Path::new(&String::from_utf16_lossy(&system[..length])).join("shutdown.exe");
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if let Err(e) = std::process::Command::new(shutdown).args(["/r", "/t", "0"]).creation_flags(CREATE_NO_WINDOW).spawn() {
        log::warn("ui", format!("restart failed: {e}"));
    }
}
