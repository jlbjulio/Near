//! Global hotkeys: running their actions, the notification window that confirms them, and the Hotkeys page.
use crate::{
    app_core::{
        aap_session::AapSession,
        device_state::{DeviceCapabilities, DeviceState, EarStatus, ListeningMode, StemModes},
        log, models,
        settings_store::{HostSettings, HotkeyConfig, MicConfig, MicMode, Shortcut},
    },
    nearby::nearby_service::OfferState,
    ui::{
        host_window,
        hotkeys::Hotkeys,
        native_ui::{self, FormWindowState, MOD_ALT, MOD_CTRL, MOD_WIN, Point, Rectangle},
        popup_window::PopupWindow,
        protocol::{MessageWriter, PageMessage},
        sounds::{self, Cue},
        tray_app::{Dirty, TrayApp, same_session, with_app},
        tray_app_commands::HostChange,
        tray_app_windows::{DESTROY_AFTER_MS, SUSPEND_AFTER_MS},
        web_pane::WebPane,
    },
};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};
use windows::Win32::{Foundation::POINT, UI::Input::KeyboardAndMouse::GetActiveWindow, UI::WindowsAndMessaging::GetCursorPos};

const OSD_MARGIN_DIP: i32 = 24;
const VK_F13: i32 = 0x7C;
const VK_F24: i32 = 0x87;

// Stem order of the home page and the AirPods' own settings.
pub(super) const NOISE_ORDER: [ListeningMode; 4] =
    [ListeningMode::Off, ListeningMode::Transparency, ListeningMode::Adaptive, ListeningMode::NoiseCancellation];

#[derive(Clone)]
struct OsdItem {
    icon: &'static str,
    title: String,
    detail: String,
    tone: &'static str,
}

struct Outcome {
    item: OsdItem,
    cue: Option<Cue>,
}

// Shows a group's pending item; the continuation gets the group's outcome.
type Pending = Rc<dyn Fn(OsdItem)>;
type Then = Box<dyn FnOnce(Outcome)>;
// Ends a host setting change: success, else the failure text's key.
type Finish = Box<dyn FnOnce(bool, &str)>;

// One press: its groups still to run, the notification items so far and the sound of the first group.
struct HotkeyRun {
    groups: RefCell<std::vec::IntoIter<Vec<String>>>,
    items: RefCell<Vec<Option<OsdItem>>>,
    cue: Cell<Option<Cue>>,
}

fn fail(title: String, reason: String) -> Outcome {
    Outcome { item: OsdItem { icon: "warning", title, detail: reason, tone: "fail" }, cue: Some(Cue::Error) }
}

fn pending_of(item: &OsdItem) -> OsdItem {
    OsdItem { tone: "pending", ..item.clone() }
}

fn cursor_position() -> Point {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    Point { x: point.x, y: point.y }
}

fn as_i32(value: &Value) -> Option<i32> {
    value.as_i64().and_then(|v| i32::try_from(v).ok())
}

impl TrayApp {
    pub(super) fn start_hotkeys(&self) {
        self.hotkeys.apply(Hotkeys::effective(&self.settings.hotkeys()));
    }

    pub(super) fn on_hot_key(self: &Rc<Self>, id: i32) {
        if id == host_window::POPUP_HOT_KEY_ID {
            self.focus_popup();
        } else if !self.exiting.get() {
            self.run_hotkey(id);
        }
    }

    // Groups run one after another; the notification shows each as pending, then its result.
    fn run_hotkey(self: &Rc<Self>, id: i32) {
        let (groups, conflicted) = self.hotkeys.resolve(id);
        log::info(
            "hotkeys",
            format!(
                "pressed: [{}]{}",
                groups.iter().map(|g| g.join(",")).collect::<Vec<_>>().join("; "),
                if conflicted { " (conflicting actions skipped)" } else { "" }
            ),
        );
        let run = Rc::new(HotkeyRun { groups: RefCell::new(Vec::new().into_iter()), items: RefCell::default(), cue: Cell::new(None) });
        if groups.is_empty() && conflicted {
            let failed = fail(self.text("app.name"), self.text("osd.conflict"));
            run.items.borrow_mut().push(Some(failed.item));
            run.cue.set(failed.cue);
            self.show_osd(&run.items.borrow());
        }
        *run.groups.borrow_mut() = groups.into_iter();
        self.run_groups(run);
    }

    fn run_groups(self: &Rc<Self>, run: Rc<HotkeyRun>) {
        let next = run.groups.borrow_mut().next();
        let Some(group) = next else {
            if let Some(sound) = run.cue.get()
                && self.settings.hotkeys().sounds
            {
                sounds::play(sound);
            }
            return;
        };
        let setting = Hotkeys::setting_of(&group[0]).to_string();
        if setting == "window" {
            self.toggle_main_from_hotkey();
            self.run_groups(run);
            return;
        }
        let slot = {
            let mut items = run.items.borrow_mut();
            items.push(None);
            items.len() - 1
        };
        let pending: Pending = {
            let app = self.clone();
            let run = run.clone();
            Rc::new(move |item| {
                run.items.borrow_mut()[slot] = Some(item);
                app.show_osd(&run.items.borrow());
            })
        };
        let app = self.clone();
        let then: Then = Box::new(move |Outcome { item, cue }| {
            run.items.borrow_mut()[slot] = Some(item);
            // One sound per press, from the first group in Actions order: noise control (the AirPods' own chime when
            // it worked), then mic modes, then on/off settings.
            if slot == 0 {
                run.cue.set(cue);
            }
            app.show_osd(&run.items.borrow());
            app.run_groups(run);
        });
        match setting.as_str() {
            "noise" => self.noise_async(&group[0], pending, then),
            "mic" => self.mic_async(&group[0], pending, then),
            "micMute" => self.mic_mute_async(&group, pending, then),
            "connection" => self.connection_async(&group, pending, then),
            _ => self.toggle_async(&setting, &group, pending, then),
        }
    }

    // ---- Noise control ----

    fn noise_async(self: &Rc<Self>, action: &str, pending: Pending, then: Then) {
        let group = self.text("nc.title");
        let Some(session) = self.connections.session() else {
            return then(fail(group, self.text("osd.notConnected")));
        };
        let s = session.state();
        let caps = s.capabilities();
        if !caps.intersects(DeviceCapabilities::LISTENING_MODE) {
            return then(fail(group, self.text("osd.notSupported")));
        }
        let current = s.listening_mode();
        let mut target;
        if action == "noise.cycle" {
            target = self.next_noise(&session, current.unwrap_or(ListeningMode::NoiseCancellation));
        } else {
            target = match action {
                "noise.off" => ListeningMode::Off,
                "noise.transparency" => ListeningMode::Transparency,
                "noise.adaptive" => ListeningMode::Adaptive,
                _ => ListeningMode::NoiseCancellation,
            };
            if target == ListeningMode::Off && !off_allowed(&s) {
                return then(fail(self.noise_name(target), self.text("osd.offNotAllowed")));
            }
            if target == ListeningMode::Adaptive && !caps.intersects(DeviceCapabilities::ADAPTIVE) {
                return then(fail(self.noise_name(target), self.text("osd.notSupported")));
            }
            if current == Some(target) {
                target = match self.noise_previous.get() {
                    Some(previous) if previous != target && noise_allowed(&s, previous) => previous,
                    _ => self.next_noise(&session, target),
                };
            }
        }
        if let Some(reason) = noise_blocked(&s, target) {
            return then(fail(self.noise_name(target), self.text(reason)));
        }
        let done = OsdItem { icon: noise_icon(target), title: self.noise_name(target), detail: group, tone: "mode" };
        pending(pending_of(&done));
        let app = self.clone();
        self.run_command_async(
            Box::new(move |x, ct| x.set_listening_mode(target, ct)),
            Dirty::LISTENING_MODE,
            false,
            Box::new(move |ok| {
                // The AirPods play their own chime for a new listening mode.
                then(if ok { Outcome { item: done, cue: None } } else { fail(app.noise_name(target), app.text("toast.noResponse")) })
            }),
        );
    }

    // The next mode after `from` in the stored press-and-hold cycle, as a stem press would pick it.
    fn next_noise(&self, session: &AapSession, from: ListeningMode) -> ListeningMode {
        let cycle = self.settings.get_stem_modes(session.address());
        let state = session.state();
        let start = NOISE_ORDER.iter().position(|&m| m == from).map_or(-1, |i| i as i32);
        for i in 1..=NOISE_ORDER.len() as i32 {
            let mode = NOISE_ORDER[((start + i) % NOISE_ORDER.len() as i32) as usize];
            if cycle.intersects(stem_of(mode)) && noise_allowed(&state, mode) {
                return mode;
            }
        }
        from
    }

    pub(super) fn noise_name(&self, mode: ListeningMode) -> String {
        self.text(&format!("nc.{}", MessageWriter::camel(mode)))
    }

    // ---- Mic modes ----

    fn mic_async(self: &Rc<Self>, action: &str, pending: Pending, then: Then) {
        let group = self.text("mic.mode");
        let Some(session) = self.connections.session() else {
            return then(fail(group, self.text("osd.notConnected")));
        };
        let config = self.settings.mic();
        let host = self.settings.get(session.address());
        let current = config.effective_mode(host.mic_mode);
        let mut target;
        if action == "mic.cycle" {
            if config.modes.len() < 2 {
                return then(fail(group, self.text("osd.oneMicMode")));
            }
            target = next_mic(&config, current);
        } else {
            target = match action {
                "mic.standard" => MicMode::Standard,
                "mic.voiceIsolation" => MicMode::VoiceIsolation,
                _ => MicMode::WideSpectrum,
            };
            if !config.modes.contains(&target) {
                return then(fail(self.mic_name(target), self.text("osd.micModeOff").replace("{mode}", &self.mic_name(target))));
            }
            if current == target {
                target = match self.mic_previous.get() {
                    Some(previous) if previous != target && config.modes.contains(&previous) => previous,
                    _ => next_mic(&config, target),
                };
            }
        }
        let done = OsdItem { icon: mic_icon(target), title: self.mic_name(target), detail: group, tone: "mode" };
        pending(pending_of(&done));
        let address = session.address();
        let app = self.clone();
        self.apply_host_settings_async(
            address,
            Arc::new(move |h| HostSettings { mic_mode: target, ..h.clone() }),
            false,
            Box::new(move |ok| {
                app.send_host_settings(address);
                if !ok {
                    return then(fail(app.mic_name(target), app.text("osd.notConnected")));
                }
                let cue = match target {
                    MicMode::Standard => Cue::Standard,
                    MicMode::VoiceIsolation => Cue::VoiceIsolation,
                    _ => Cue::WideSpectrum,
                };
                then(Outcome { item: done, cue: Some(cue) });
            }),
        );
    }

    // Mute: Windows' mute of Near's mic endpoint, so it holds for every app and shows in the Sound settings. One
    // hotkey for both switches between them.
    fn mic_mute_async(self: &Rc<Self>, group: &[String], pending: Pending, then: Then) {
        let title = self.text("mic.title");
        let Some(actual) = self.mic_mute.muted() else {
            return then(fail(title, self.text("osd.noMic")));
        };
        // Toggle from the last requested mute while a set is in flight, before the worker publishes it.
        let was = self.mic_mute_target.get().unwrap_or(actual);
        let mute = if group.len() == 2 { !was } else { group[0] == "micMute.on" };
        let busy = self.mic_mute_target.replace(Some(mute)).is_some();
        let done = OsdItem {
            icon: if mute { "mic-off" } else { "mic-standard" },
            title: title.clone(),
            detail: self.text(if mute { "osd.muted" } else { "osd.unmuted" }),
            tone: if mute { "off" } else { "on" },
        };
        pending(pending_of(&done));
        if busy {
            let app = self.clone();
            self.mic_mute_queue.borrow_mut().push_back(Box::new(move || app.run_mic_mute(mute, title, done, then)));
        } else {
            self.run_mic_mute(mute, title, done, then);
        }
    }

    fn run_mic_mute(self: &Rc<Self>, mute: bool, title: String, done: OsdItem, then: Then) {
        let mic_mute = self.mic_mute.clone();
        let app = self.clone();
        super::tray_app::off_ui(
            move || mic_mute.set(Some(mute)),
            move |result| {
                match result {
                    Ok(Some(_)) => then(Outcome { item: done, cue: Some(if mute { Cue::Off } else { Cue::On }) }),
                    Ok(None) => then(fail(title, app.text("osd.noMic"))),
                    Err(e) => {
                        log::warn("hotkeys", format!("mic mute not set: error 0x{:08X}", e.code().0));
                        then(fail(title, app.text("osd.micMuteFailed")))
                    }
                }
                let next = app.mic_mute_queue.borrow_mut().pop_front();
                if let Some(next) = next {
                    next();
                } else {
                    app.mic_mute_target.set(None);
                }
            },
        );
    }

    fn mic_name(&self, mode: MicMode) -> String {
        self.text(&format!("mic.{}", MessageWriter::camel(mode)))
    }

    // ---- On/off settings ----

    // A group is "x.on", "x.off" or both (the same hotkey toggles).
    fn toggle_async(self: &Rc<Self>, setting: &str, group: &[String], pending: Pending, then: Then) {
        let (title, icon) = match setting {
            "mixer" => (self.text("mixer.title"), "mixer"),
            "lowLatency" => (self.text("windows.latency"), "latency"),
            "lowLatencyMic" => (self.text("windows.latencyMic"), "mic"),
            "handsFree" => (self.text("hotkeys.handsFree"), "hands-free"),
            "conversation" => (self.text("features.conversation"), "conversation"),
            "hearingAid" => (self.text("features.hearingAid"), "ear"),
            _ => (self.text("hearing.mediaAssist"), "media-assist"),
        };
        let session = self.connections.session();
        if setting != "mixer" && session.is_none() {
            return then(fail(title, self.text("osd.notConnected")));
        }
        let state = session.as_ref().map(|x| x.state());
        let s = state.as_deref();
        let caps = s.map_or(DeviceCapabilities::NONE, |s| s.capabilities());
        let hearing = match setting {
            "hearingAid" => DeviceCapabilities::HEARING_AID,
            "mediaAssist" => DeviceCapabilities::MEDIA_ASSIST,
            _ => DeviceCapabilities::NONE,
        };
        if hearing != DeviceCapabilities::NONE
            && caps.intersects(hearing)
            && s.and_then(|s| s.hearing_aid_enrolled()) != Some(true)
        {
            return then(fail(title, self.text("hearing.setup")));
        }
        // Every setting but the mixer has a session here.
        let address = session.as_ref().map_or(0, |x| x.address());
        let host = if session.is_none() { HostSettings::DEFAULT } else { self.settings.get(address) };
        let current = match setting {
            "mixer" => Some(self.settings.mixer().enabled),
            "lowLatency" => Some(host.low_latency),
            // Only for a pair whose mic comes through Near, as on the settings page.
            "lowLatencyMic"
                if models::has_stereo_mic(s.and_then(|s| s.model_number()).as_deref())
                    || self.connections.hd_voice_on(address, &host) =>
            {
                Some(host.low_latency_mic)
            }
            "handsFree" => Some(!host.disable_hands_free),
            "conversation" if caps.intersects(DeviceCapabilities::CONVERSATION_AWARENESS) => {
                Some(s.is_some_and(|s| s.conversation_awareness() == Some(true)))
            }
            "hearingAid" if caps.intersects(DeviceCapabilities::HEARING_AID) => s.map(|s| s.hearing_aid_enabled()),
            "mediaAssist" if caps.intersects(DeviceCapabilities::MEDIA_ASSIST) => s.and_then(|s| s.media_assist_media()),
            _ => None,
        };
        let Some(was) = current else {
            return then(fail(title, self.text("osd.notSupported")));
        };
        // HD voice keeps Windows' Hands-Free off, as on the settings page.
        if setting == "handsFree" && self.connections.hd_voice_on(address, &host) {
            return then(fail(title, self.text("osd.hdVoiceOn")));
        }
        let on = if group.len() == 2 { !was } else { group[0].ends_with(".on") };
        let done = OsdItem {
            icon,
            title: title.clone(),
            detail: self.text(if on { "osd.on" } else { "osd.off" }),
            tone: if on { "on" } else { "off" },
        };
        // A Hands-Free change still applying: this press only shows it; the running change reports its result.
        if setting == "handsFree" && self.hands_free_applying.borrow().contains_key(&address) {
            return then(Outcome { item: pending_of(&done), cue: None });
        }
        pending(pending_of(&done));
        let app = self.clone();
        let finish: Finish = Box::new(move |ok, failure| {
            then(if ok { Outcome { item: done, cue: Some(if on { Cue::On } else { Cue::Off }) } } else { fail(title, app.text(failure)) })
        });
        let host_change = |change: HostChange, failure: &'static str, finish: Finish| {
            let app = self.clone();
            self.apply_host_settings_async(
                address,
                change,
                false,
                Box::new(move |ok| {
                    app.send_host_settings(address);
                    finish(ok, failure);
                }),
            );
        };
        match setting {
            "mixer" => {
                self.mixer.set_enabled(on);
                self.send_mixer();
                finish(true, "toast.noResponse");
            }
            "lowLatency" => host_change(
                Arc::new(move |h| HostSettings { low_latency: on, ..h.clone() }),
                if on { "toast.lowLatencyFailed" } else { "toast.noResponse" },
                finish,
            ),
            "lowLatencyMic" => {
                host_change(Arc::new(move |h| HostSettings { low_latency_mic: on, ..h.clone() }), "toast.noResponse", finish)
            }
            "handsFree" => host_change(
                Arc::new(move |h| HostSettings { disable_hands_free: !on, ..h.clone() }),
                "toast.handsFreeFailed",
                finish,
            ),
            "conversation" => self.run_command_async(
                Box::new(move |x, ct| x.set_conversation_awareness(on, ct)),
                Dirty::SETTINGS,
                false,
                Box::new(move |ok| finish(ok, "toast.noResponse")),
            ),
            "hearingAid" => self.run_command_async(
                Box::new(move |x, ct| x.set_hearing_aid(on, ct)),
                Dirty::SETTINGS,
                false,
                Box::new(move |ok| finish(ok, "toast.noResponse")),
            ),
            _ => self.run_command_async(
                Box::new(move |x, ct| x.set_media_assist_media(on, ct)),
                Dirty::SETTINGS,
                false,
                Box::new(move |ok| finish(ok, "toast.noResponse")),
            ),
        }
    }

    // Connect: the last used pair; Disconnect: the attached one. One hotkey for both switches between them.
    fn connection_async(self: &Rc<Self>, group: &[String], pending: Pending, then: Then) {
        let session = self.connections.session();
        let connect = if group.len() == 2 { session.is_none() } else { group[0] == "connection.on" };
        let address = session.as_ref().map_or_else(|| self.settings.last_used(), |s| s.address());
        let title = self.find(address).map(|d| d.name).filter(|name| !name.is_empty()).unwrap_or_else(|| self.text("app.name"));
        let done = OsdItem {
            icon: "bluetooth",
            title: title.clone(),
            detail: self.text(if connect { "status.connected" } else { "status.notConnected" }),
            tone: if connect { "on" } else { "off" },
        };
        // Disconnect during a connect cancels it, like the home page's Cancel.
        if !connect && session.is_none() && self.connecting.borrow().contains(&address) {
            self.cancel(address);
            return then(Outcome { item: done, cue: Some(Cue::Off) });
        }
        if connect == session.is_some() {
            return then(Outcome { item: done, cue: None });
        }
        if address == 0 {
            return then(fail(title, self.text("toast.connectFailed")));
        }
        let connecting = OsdItem { icon: "bluetooth", title: title.clone(), detail: self.text("status.connecting"), tone: "pending" };
        // A connect still under way: this press only shows it; the running one reports its result.
        if connect
            && (self.connecting.borrow().contains(&address)
                || self.offer_by_address.borrow().get(&address).is_some_and(|o| o.state == OfferState::Connecting))
        {
            return then(Outcome { item: connecting, cue: None });
        }
        if !connect {
            self.disconnect(address, false);
            return then(Outcome { item: done, cue: Some(Cue::Off) });
        }
        pending(connecting);
        let app = self.clone();
        self.connect_core_async(
            address,
            Box::new(move |failure| {
                let outcome = match failure {
                    Some(failure) => fail(title, app.text(&format!("toast.{failure}"))),
                    None if app.connections.session().is_some_and(|s| s.address() == address) => {
                        Outcome { item: done, cue: Some(Cue::On) }
                    }
                    // Cancelled from the home page or by a Disconnect hotkey.
                    None => Outcome {
                        item: OsdItem { detail: app.text("status.notConnected"), tone: "off", ..done },
                        cue: None,
                    },
                };
                then(outcome);
            }),
        );
    }

    fn toggle_main_from_hotkey(self: &Rc<Self>) {
        // Form.ActiveForm: the active window of this (the UI) thread.
        let active = self.main.borrow().as_ref().is_some_and(|main| {
            main.window_state() != FormWindowState::Minimized && unsafe { GetActiveWindow() } == main.handle()
        });
        if self.main_shown.get() && active {
            self.hide_main();
        } else {
            self.show_main();
        }
    }

    // Called from Flush: remembers the attached pair's previous listening and mic mode.
    pub(super) fn track_modes(&self, session: Option<&Arc<AapSession>>) {
        let session = session.cloned();
        if !same_session(&self.modes_session.borrow(), &session) {
            self.noise_previous.set(None);
            self.mic_previous.set(None);
            self.noise_last.set(session.as_ref().and_then(|s| s.state().listening_mode()));
            self.mic_last.set(session.as_ref().map(|s| self.settings.mic().effective_mode(self.settings.get(s.address()).mic_mode)));
            *self.modes_session.borrow_mut() = session;
            return;
        }
        let Some(session) = session else {
            return;
        };
        let noise = session.state().listening_mode();
        if noise.is_some() && noise != self.noise_last.get() {
            self.noise_previous.set(self.noise_last.get().or(self.noise_previous.get()));
            self.noise_last.set(noise);
        }
        let mic = Some(self.settings.mic().effective_mode(self.settings.get(session.address()).mic_mode));
        if mic != self.mic_last.get() {
            self.mic_previous.set(self.mic_last.get());
            self.mic_last.set(mic);
        }
    }

    // ---- Hotkeys page ----

    pub(super) fn set_hotkey(&self, action: &str, shortcut: Option<Shortcut>) {
        let mut bindings = self.hotkeys.bindings();
        match shortcut {
            Some(s) => {
                bindings.insert(action.to_string(), s);
            }
            None => {
                bindings.remove(action);
            }
        }
        self.save_hotkeys(HotkeyConfig { bindings: Some(bindings.clone()), ..self.settings.hotkeys() });
        self.hotkeys.apply(bindings);
        self.send_hotkeys();
    }

    pub(super) fn save_hotkeys(&self, config: HotkeyConfig) {
        if let Err(e) = self.settings.set_hotkeys(config) {
            // Kept for this session; the next successful save writes it.
            log::warn("hotkeys", format!("settings not saved: {e}"));
        }
    }

    pub(super) fn send_hotkeys(&self) {
        let sounds = self.settings.hotkeys().sounds;
        let json = self.message("hotkeys", |w| MessageWriter::write_hotkeys(w, &self.hotkeys, sounds));
        self.post_main(json);
    }

    // ---- Notification window ----

    fn show_osd(self: &Rc<Self>, items: &[Option<OsdItem>]) {
        if self.exiting.get() {
            return;
        }
        self.osd_seq.set(self.osd_seq.get() + 1);
        let json = self.message("osd", |w| {
            w.write_number("seq", self.osd_seq.get());
            w.write_start_array("items");
            for item in items.iter().flatten() {
                w.write_start_object(None);
                w.write_string("icon", item.icon);
                w.write_string("title", &item.title);
                w.write_string("detail", &item.detail);
                w.write_string("tone", item.tone);
                w.write_end_object();
            }
            w.write_end_array();
        });
        *self.osd_message.borrow_mut() = Some(json.clone());
        let Some(window) = self.osd.borrow().clone() else {
            self.create_osd();
            return;
        };
        self.osd_timer.stop();
        self.osd_suspend_pending.set(false);
        arm_osd(&window);
        window.pane().post(&json);
    }

    fn create_osd(self: &Rc<Self>) {
        log::info("ui", "osd: create");
        let pane = WebPane::new(
            Box::new(|pane, m| with_app(|app| app.on_osd_message(pane, m))),
            Box::new(|pane, kind| with_app(|app| app.on_pane_failed(pane, kind))),
        );
        let window = match PopupWindow::new(self.popup_background(), self.dark(), pane.clone()) {
            Ok(window) => window,
            Err(e) => {
                log::error("ui", "osd: create failed", Some(&e));
                return;
            }
        };
        window.set_scale_changed(Box::new(|| with_app(|app| app.place_osd())));
        window.set_close_requested(Box::new(|| with_app(|app| app.hide_osd())));
        *self.osd.borrow_mut() = Some(window.clone());
        self.osd_shown.set(false);
        self.osd_size.set((0, 0));
        // A typical size until the page reports its own.
        let (area, dpi) = native_ui::primary_monitor();
        let scale = dpi as f32 / 96.;
        let width = (360. * scale).round_ties_even() as i32;
        let height = (72. * scale).round_ties_even() as i32;
        window.set_bounds(Rectangle::new(area.left(), area.bottom() - height, width, height));
        pane.set_bounds(Rectangle::new(0, 0, width, height));
        let handle = window.handle();
        arm_osd(&window);
        let background = self.popup_background();
        let app = self.clone();
        self.environment_async(Box::new(move |environment| {
            let failed = {
                let app = app.clone();
                let window = window.clone();
                move |e: windows::core::Error| {
                    log::error("ui", "osd: WebView2 init failed", Some(&e));
                    *app.environment.borrow_mut() = None;
                    if app.osd.borrow().as_ref().is_some_and(|o| Rc::ptr_eq(o, &window)) {
                        app.destroy_osd();
                    }
                }
            };
            match environment {
                Ok(environment) if !window.is_disposed() => pane.initialize_async(
                    &environment,
                    handle,
                    "osd.html",
                    background,
                    Box::new(move |result| {
                        if let Err(e) = result {
                            failed(e);
                        }
                    }),
                ),
                Ok(_) => {}
                Err(e) => failed(e),
            }
        }));
    }

    fn on_osd_message(&self, pane: &Rc<WebPane>, m: PageMessage) {
        if !self.osd.borrow().as_ref().is_some_and(|o| Rc::ptr_eq(o.pane(), pane)) {
            return;
        }
        match m.r#type.as_str() {
            "ready" => {
                let json = self.message("init", |w| {
                    MessageWriter::write_locale(w, &self.locale.borrow());
                    self.write_prefs(w);
                    w.write_boolean("visible", self.osd_shown.get());
                });
                pane.post(&json);
                if let Some(message) = self.osd_message.borrow().clone() {
                    pane.post(&message);
                }
            }
            "osdSize" => self.on_osd_size((m.width.ceil() as i32, m.height.ceil() as i32)),
            "osdReady" if !self.osd_shown.get() && self.osd_message.borrow().is_some() => {
                let (width, height) = self.osd_size.get();
                log::info("ui", format!("osd: show ({width}x{height} DIPs)"));
                self.osd_shown.set(true);
                if let Some(osd) = self.osd.borrow().as_ref() {
                    native_ui::set_window_int(osd.handle(), native_ui::DWMWA_CLOAK, 0);
                }
                self.post_visibility(pane, true);
            }
            "osdHidden" if as_i32(&m.value) == Some(self.osd_seq.get()) => self.hide_osd(),
            "announce" => {
                if let (Some(osd), Some(text)) = (self.osd.borrow().as_ref(), m.value.as_str()) {
                    crate::ui::uia::announce(osd.handle(), text);
                }
            }
            _ => {}
        }
    }

    fn on_osd_size(&self, dip: (i32, i32)) {
        self.osd_size.set(dip);
        let Some(window) = self.osd.borrow().clone() else {
            return;
        };
        if dip.0 <= 0 || dip.1 <= 0 {
            return;
        }
        if !self.osd_shown.get() {
            self.osd_anchor.set(Some(cursor_position()));
        }
        self.place_osd();
        // The page answers osdReady once it painted at this size.
        window.pane().post(&self.message("osdPlaced", |_| {}));
    }

    // Bottom centre of the work area of the monitor with the mouse pointer, above the taskbar.
    pub(super) fn place_osd(&self) {
        let Some(window) = self.osd.borrow().clone() else {
            return;
        };
        let (width_dip, height_dip) = self.osd_size.get();
        if width_dip == 0 && height_dip == 0 {
            return;
        }
        let (area, dpi) = native_ui::monitor_at(self.osd_anchor.get().unwrap_or_else(cursor_position));
        let scale = dpi as f32 / 96.;
        let width = (width_dip as f32 * scale).ceil() as i32;
        let height = (height_dip as f32 * scale).ceil() as i32;
        let margin = (OSD_MARGIN_DIP as f32 * scale).round_ties_even() as i32;
        native_ui::set_bounds(
            window.handle(),
            Rectangle::new(area.left() + (area.width - width) / 2, area.bottom() - margin - height, width, height),
        );
    }

    // The page faded out: cloak it but keep it painted, hide and suspend it after SUSPEND_AFTER, destroy it after
    // DESTROY_AFTER.
    fn hide_osd(&self) {
        let Some(window) = self.osd.borrow().clone() else {
            return;
        };
        if !self.osd_shown.get() {
            return;
        }
        self.osd_shown.set(false);
        self.osd_anchor.set(None);
        *self.osd_message.borrow_mut() = None;
        self.post_visibility(window.pane(), false);
        native_ui::set_window_int(window.handle(), native_ui::DWMWA_CLOAK, 1);
        self.osd_suspend_pending.set(true);
        self.osd_timer.start(SUSPEND_AFTER_MS, |app| app.on_osd_timer());
    }

    fn on_osd_timer(&self) {
        self.osd_timer.stop();
        let Some(window) = self.osd.borrow().clone() else {
            return;
        };
        if self.osd_shown.get() {
            return;
        }
        if self.osd_suspend_pending.get() {
            self.osd_suspend_pending.set(false);
            self.osd_timer.start(DESTROY_AFTER_MS - SUSPEND_AFTER_MS, |app| app.on_osd_timer());
            window.hide();
            window.pane().set_visible(false);
            window.pane().suspend_async();
            return;
        }
        self.destroy_osd();
    }

    pub(super) fn destroy_osd(&self) {
        let Some(window) = self.osd.borrow_mut().take() else {
            return;
        };
        log::info("ui", "osd: destroy");
        window.hide();
        self.osd_shown.set(false);
        self.osd_anchor.set(None);
        self.osd_timer.stop();
        window.destroy();
    }
}

// A WebView2 paints only in a shown window, so the window is shown cloaked until the page reports its first frame of
// the new content (osdReady); a cold page would otherwise flash an empty window.
fn arm_osd(window: &PopupWindow) {
    if !window.visible() {
        native_ui::set_window_int(window.handle(), native_ui::DWMWA_CLOAK, 1);
        window.show();
    }
    window.pane().set_visible(true);
}

fn off_allowed(s: &DeviceState) -> bool {
    !s.capabilities().intersects(DeviceCapabilities::ALLOW_OFF) || s.allow_off() != Some(false)
}

pub(super) fn noise_allowed(s: &DeviceState, mode: ListeningMode) -> bool {
    match mode {
        ListeningMode::Off => off_allowed(s),
        ListeningMode::Adaptive => s.capabilities().intersects(DeviceCapabilities::ADAPTIVE),
        _ => true,
    }
}

fn stem_of(mode: ListeningMode) -> StemModes {
    match mode {
        ListeningMode::Off => StemModes::OFF,
        ListeningMode::Transparency => StemModes::TRANSPARENCY,
        ListeningMode::Adaptive => StemModes::ADAPTIVE,
        _ => StemModes::NOISE_CANCELLATION,
    }
}

// The home page's rules: no change with both AirPods out of the ears, and Noise Cancellation or Adaptive need both in
// unless "Noise cancellation with one AirPod" is on. Returns the label key of the reason.
pub(super) fn noise_blocked(s: &DeviceState, target: ListeningMode) -> Option<&'static str> {
    if models::from_model_number(s.model_number().as_deref()).is_some_and(|m| m.single_battery) {
        return None;
    }
    let ears = s.ear_source();
    let batteries = s.battery_source();
    let left = ears.left_ear();
    let right = ears.right_ear();
    let out_of_ear = left != Some(EarStatus::InEar)
        && right != Some(EarStatus::InEar)
        && (matches!(left, Some(EarStatus::OutOfEar | EarStatus::InCase))
            || matches!(right, Some(EarStatus::OutOfEar | EarStatus::InCase)));
    if out_of_ear {
        return Some("nc.outOfEarNote");
    }
    if !matches!(target, ListeningMode::NoiseCancellation | ListeningMode::Adaptive) || s.one_bud_anc() == Some(true) {
        return None;
    }
    let present = (batteries.left_battery().percent.is_some() && left != Some(EarStatus::Disconnected)) as i32
        + (batteries.right_battery().percent.is_some() && right != Some(EarStatus::Disconnected)) as i32;
    let in_ear = (left == Some(EarStatus::InEar)) as i32 + (right == Some(EarStatus::InEar)) as i32;
    (present < 2 || in_ear == 1).then_some("nc.oneBudNote")
}

fn noise_icon(mode: ListeningMode) -> &'static str {
    match mode {
        ListeningMode::Off => "nc-off",
        ListeningMode::Transparency => "nc-transparency",
        ListeningMode::Adaptive => "nc-adaptive",
        _ => "nc-anc",
    }
}

// Home page order: Standard, Voice Isolation, Wide Spectrum.
fn next_mic(config: &MicConfig, from: MicMode) -> MicMode {
    let all = MicConfig::ALL_MODES;
    let start = all.iter().position(|&m| m == from).map_or(-1, |i| i as i32);
    for i in 1..=all.len() as i32 {
        let mode = all[((start + i) % all.len() as i32) as usize];
        if config.modes.contains(&mode) {
            return mode;
        }
    }
    from
}

fn mic_icon(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Standard => "mic-standard",
        MicMode::VoiceIsolation => "mic-voice",
        _ => "mic-wide",
    }
}

// A shortcut needs Ctrl, Alt or Win, so it never takes over typing; F13 to F24 may go alone. Some(None) unbinds.
pub(super) fn try_parse_shortcut(value: &Value) -> Option<Option<Shortcut>> {
    if value.is_null() {
        return Some(None);
    }
    let vk = value.get("vk").and_then(as_i32)?;
    let mods = value.get("mods").and_then(as_i32)?;
    if vk <= 0 || vk >= 0xFF || !(0..=0xF).contains(&mods) {
        return None;
    }
    if mods & (MOD_ALT | MOD_CTRL | MOD_WIN) as i32 == 0 && !(VK_F13..=VK_F24).contains(&vk) {
        return None;
    }
    Some(Some(Shortcut { vk, mods }))
}
