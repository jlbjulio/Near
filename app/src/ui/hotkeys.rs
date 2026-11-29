use crate::{
    app_core::{
        log,
        settings_store::{HotkeyConfig, Shortcut},
    },
    ui::{host_window::HostWindow, native_ui},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

/// Why a bound hotkey may not run as set.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum HotkeyStatus {
    #[default]
    Ok,
    /// Turn on and Turn off of one setting share it: it switches between them.
    Toggle,
    /// Shared with another action on the same setting: neither runs.
    Conflict,
    /// Windows or another app registered it first.
    Taken,
    /// Near's own Win+Shift+A for the nearby popup.
    Reserved,
}

// Groups of a shortcut run in this order, and the first one's sound plays: noise, mic, then on/off settings.
const ACTIONS: [&str; 28] = [
    "noise.cycle", "noise.off", "noise.transparency", "noise.adaptive", "noise.noiseCancellation",
    "mic.cycle", "mic.standard", "mic.voiceIsolation", "mic.wideSpectrum", "micMute.on", "micMute.off",
    "mixer.on", "mixer.off", "lowLatency.on", "lowLatency.off", "lowLatencyMic.on", "lowLatencyMic.off",
    "handsFree.on", "handsFree.off", "conversation.on", "conversation.off", "hearingAid.on", "hearingAid.off",
    "mediaAssist.on", "mediaAssist.off", "connection.on", "connection.off",
    "window.toggle",
];

const FIRST_ID: i32 = 100;
const WIN_ALT: i32 = (native_ui::MOD_WIN | native_ui::MOD_ALT) as i32;
const POPUP_SHORTCUT: Shortcut = Shortcut { vk: 0x41, mods: (native_ui::MOD_WIN | native_ui::MOD_SHIFT) as i32 };

// Win+Alt combinations are rarely used by apps, so they seldom take over an app's own keys. Low mic latency and the
// mic mute get one key for both Turn on and Turn off, so it toggles.
fn defaults() -> HashMap<String, Shortcut> {
    HashMap::from([
        ("noise.cycle".to_string(), Shortcut { vk: 0x4E, mods: WIN_ALT }),
        ("mic.cycle".to_string(), Shortcut { vk: 0x56, mods: WIN_ALT }),
        ("lowLatencyMic.on".to_string(), Shortcut { vk: 0x4C, mods: WIN_ALT }),
        ("lowLatencyMic.off".to_string(), Shortcut { vk: 0x4C, mods: WIN_ALT }),
        ("micMute.on".to_string(), Shortcut { vk: 0x4D, mods: WIN_ALT }),
        ("micMute.off".to_string(), Shortcut { vk: 0x4D, mods: WIN_ALT }),
    ])
}

/// The hotkey actions and the registration of their shortcuts on the host window. An action id is "setting.verb";
/// actions on different settings may share a shortcut and all run, except noise control with a mic mode.
pub struct Hotkeys {
    host: Rc<HostWindow>,
    shortcut_by_id: RefCell<HashMap<i32, Shortcut>>,
    actions_by_shortcut: RefCell<HashMap<Shortcut, Vec<String>>>,
    status: RefCell<HashMap<String, HotkeyStatus>>,
    bindings: RefCell<HashMap<String, Shortcut>>,
    paused: Cell<bool>,
}

impl Hotkeys {
    /// "noise" for "noise.cycle".
    pub fn setting_of(action: &str) -> &str {
        setting_of(action)
    }

    pub fn new(host: Rc<HostWindow>) -> Self {
        Self {
            host,
            shortcut_by_id: RefCell::default(),
            actions_by_shortcut: RefCell::default(),
            status: RefCell::default(),
            bindings: RefCell::default(),
            paused: Cell::new(false),
        }
    }

    /// The bound actions and their shortcuts, as last applied.
    pub fn bindings(&self) -> HashMap<String, Shortcut> {
        self.bindings.borrow().clone()
    }

    pub fn is_action(name: Option<&str>) -> bool {
        name.is_some_and(|n| ACTIONS.contains(&n))
    }

    /// The stored bindings, or the defaults while the user never changed one; unknown actions are left out.
    pub fn effective(config: &HotkeyConfig) -> HashMap<String, Shortcut> {
        let source = config.bindings.clone().unwrap_or_else(defaults);
        source.into_iter().filter(|(action, _)| ACTIONS.contains(&action.as_str())).collect()
    }

    pub fn status_of(&self, action: &str) -> HotkeyStatus {
        self.status.borrow().get(action).copied().unwrap_or_default()
    }

    /// The other actions bound to `action`'s shortcut.
    pub fn shared_with(&self, action: &str) -> Vec<String> {
        let Some(shortcut) = self.bindings.borrow().get(action).copied() else {
            return Vec::new();
        };
        self.actions_by_shortcut.borrow()[&shortcut].iter().filter(|other| *other != action).cloned().collect()
    }

    pub fn apply(&self, bindings: HashMap<String, Shortcut>) {
        self.unregister_all();
        {
            let mut by_shortcut = self.actions_by_shortcut.borrow_mut();
            let mut status = self.status.borrow_mut();
            by_shortcut.clear();
            status.clear();
            for (action, shortcut) in &bindings {
                by_shortcut.entry(*shortcut).or_default().push(action.clone());
            }
            for actions in by_shortcut.values() {
                let groups = group_by_setting(actions);
                // Noise control and a mic mode on one shortcut clash too: the AirPods' chime would hide the mic mode's
                // sound.
                let noise_and_mic = groups.iter().any(|g| setting_of(&g[0]) == "noise")
                    && groups.iter().any(|g| setting_of(&g[0]) == "mic");
                for group in &groups {
                    let value = if noise_and_mic && matches!(setting_of(&group[0]), "noise" | "mic") {
                        HotkeyStatus::Conflict
                    } else if group.len() == 1 {
                        HotkeyStatus::Ok
                    } else if is_toggle_pair(group) {
                        HotkeyStatus::Toggle
                    } else {
                        HotkeyStatus::Conflict
                    };
                    for action in group {
                        status.insert(action.clone(), value);
                    }
                }
            }
        }
        *self.bindings.borrow_mut() = bindings;
        if !self.paused.get() {
            self.register_all();
        }
    }

    /// While the user records a shortcut, none is registered, so the keys reach the page.
    pub fn pause(&self, paused: bool) {
        if paused == self.paused.get() {
            return;
        }
        self.paused.set(paused);
        if paused {
            self.unregister_all();
        } else {
            self.apply(self.bindings());
        }
    }

    /// The actions a WM_HOTKEY id runs, one group per setting (a toggle pair is one group), and whether a group was
    /// left out because its actions conflict.
    pub fn resolve(&self, id: i32) -> (Vec<Vec<String>>, bool) {
        let mut conflicted = false;
        let mut runnable = Vec::new();
        let Some(shortcut) = self.shortcut_by_id.borrow().get(&id).copied() else {
            return (runnable, conflicted);
        };
        let status = self.status.borrow();
        for group in group_by_setting(&self.actions_by_shortcut.borrow()[&shortcut]) {
            if status.get(&group[0]) == Some(&HotkeyStatus::Conflict) {
                conflicted = true;
            } else {
                runnable.push(group);
            }
        }
        (runnable, conflicted)
    }

    fn register_all(&self) {
        let mut id = FIRST_ID;
        let by_shortcut = self.actions_by_shortcut.borrow();
        for (shortcut, actions) in by_shortcut.iter() {
            let mut failure = HotkeyStatus::Ok;
            if *shortcut == POPUP_SHORTCUT {
                failure = HotkeyStatus::Reserved;
            } else if self.host.register(id, shortcut.mods as u32, shortcut.vk as u32) {
                self.shortcut_by_id.borrow_mut().insert(id, *shortcut);
            } else {
                failure = HotkeyStatus::Taken;
            }
            id += 1;
            if failure != HotkeyStatus::Ok {
                log::info("hotkeys", &format!("vk 0x{:02X} mods {} not registered: {failure:?}", shortcut.vk, shortcut.mods));
                let mut status = self.status.borrow_mut();
                for action in actions {
                    status.insert(action.clone(), failure);
                }
            }
        }
    }

    fn unregister_all(&self) {
        for id in self.shortcut_by_id.borrow_mut().drain().map(|(id, _)| id) {
            self.host.unregister(id);
        }
    }
}

fn setting_of(action: &str) -> &str {
    action.split_once('.').map_or(action, |(setting, _)| setting)
}

fn is_toggle_pair(group: &[String]) -> bool {
    let setting = setting_of(&group[0]);
    group.len() == 2
        && group.iter().any(|a| *a == format!("{setting}.on"))
        && group.iter().any(|a| *a == format!("{setting}.off"))
}

// In ACTIONS order, so a group lists its actions the same way every time.
fn group_by_setting(actions: &[String]) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    for action in ACTIONS {
        if !actions.iter().any(|a| a == action) {
            continue;
        }
        let setting = setting_of(action);
        match groups.iter_mut().find(|g| setting_of(&g[0]) == setting) {
            Some(group) => group.push(action.to_string()),
            None => groups.push(vec![action.to_string()]),
        }
    }
    groups
}
