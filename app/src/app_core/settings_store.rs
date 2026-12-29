//! Near's settings.json (camelCase properties, enums as their names, flags as "A, B", dates as ISO 8601 UTC), read
//! field by field so a value of the wrong type fails the whole load.
use crate::app_core::{
    aap::{self, ProximityKeys},
    device_state::{DeviceCapabilities, HoldDuration, ListeningMode, MicSide, PodSettings, PressSpeed, StemModes},
    log, mac, native,
};
use crate::audio::mic_catalog;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Apple's mic modes, in Apple's order; `MicConfig::models` picks the model each runs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, PartialOrd, Ord)]
pub enum MicMode {
    #[default]
    Standard,
    VoiceIsolation,
    WideSpectrum,
}

impl MicMode {
    /// The name settings.json stores ("VoiceIsolation").
    pub fn name(self) -> &'static str {
        match self {
            MicMode::Standard => "Standard",
            MicMode::VoiceIsolation => "VoiceIsolation",
            MicMode::WideSpectrum => "WideSpectrum",
        }
    }
}

/// Host-side settings of one device; editable while it is disconnected.
#[derive(Clone, PartialEq, Debug)]
pub struct HostSettings {
    pub disable_hands_free: bool,
    /// Low audio latency: Windows' sound stream to the pair is kept running.
    pub low_latency: bool,
    /// Low mic latency: the AirPods mic (or HD voice link) streams all the time.
    pub low_latency_mic: bool,
    /// Saved mic mode; `MicConfig::effective_mode` gives the one that runs.
    pub mic_mode: MicMode,
    /// Media volume during a conversation, in percent of the previous volume; clamped to 10..90 on load.
    pub duck_percent: i32,
    /// HD voice (experimental): Near runs Hands-Free with the pair instead of Windows and carries its mic. Applies
    /// only where `service_status::hd_voice_allowed`.
    pub hd_voice: bool,
}

impl HostSettings {
    pub const DEFAULT: HostSettings = HostSettings {
        disable_hands_free: true,
        low_latency: false,
        low_latency_mic: false,
        mic_mode: MicMode::Standard,
        duck_percent: Self::DEFAULT_DUCK_PERCENT,
        hd_voice: false,
    };
    pub const DEFAULT_DUCK_PERCENT: i32 = 40;
    pub const MIN_DUCK_PERCENT: i32 = 10;
    pub const MAX_DUCK_PERCENT: i32 = 90;
}

impl Default for HostSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// App UI preferences (settings.json "ui"); every field is optional.
#[derive(Clone, PartialEq, Debug)]
pub struct UiPrefs {
    /// "light", "dark" or "auto".
    pub theme: String,
    pub use_accent: bool,
    /// "system" (Windows UI language) or a locale file's ISO code.
    pub language: String,
    /// Main window height in DIPs.
    pub window_height: f64,
    pub first_run_done: bool,
    /// Version whose "update available" note the user dismissed.
    pub dismissed_update: Option<String>,
    /// The Mixer page hides unplugged endpoints (picked ones always show).
    pub mixer_hide_disconnected: bool,
    /// The Mixer page hides endpoints disabled in Windows (picked ones always show).
    pub mixer_hide_disabled: bool,
    /// Both buds out moves a directly selected pair's sound to the speakers (`audio_routes`).
    pub speaker_switch: bool,
    /// Endpoint ID of the speakers for `speaker_switch`; None = the first speakers Windows lists.
    pub speakers_id: Option<String>,
    /// Playback paused by taking the pair off resumes when `speaker_switch` moves the sound to the speakers.
    pub speaker_resume: bool,
    /// Tray notification when a part's battery runs low.
    pub low_battery_alert: bool,
    /// The popup when the case opens nearby.
    pub case_popup: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: "auto".into(),
            use_accent: false,
            language: "system".into(),
            window_height: 640.0,
            first_run_done: false,
            dismissed_update: None,
            mixer_hide_disconnected: false,
            mixer_hide_disabled: false,
            speaker_switch: true,
            speakers_id: None,
            speaker_resume: false,
            low_battery_alert: true,
            case_popup: true,
        }
    }
}

/// App-wide Mixer settings (settings.json "mixer"): the picked Windows audio endpoint IDs and each endpoint's volume
/// in percent (0..100), kept while it is not picked.
#[derive(Clone, PartialEq, Debug)]
pub struct MixerConfig {
    pub sources: HashSet<String>,
    pub volumes: HashMap<String, i32>,
    /// Off: nothing plays, the picks and volumes stay.
    pub enabled: bool,
}

impl MixerConfig {
    pub const DEFAULT_VOLUME: i32 = 100;

    pub fn volume(&self, id: &str) -> i32 {
        self.volumes.get(id).copied().unwrap_or(Self::DEFAULT_VOLUME)
    }
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self { sources: HashSet::new(), volumes: HashMap::new(), enabled: true }
    }
}

/// A global shortcut: Win32 virtual-key code and MOD_* flags (Alt 1, Ctrl 2, Shift 4, Win 8).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Shortcut {
    pub vk: i32,
    pub mods: i32,
}

/// App-wide hotkeys (settings.json "hotkeys"): the shortcut per action id, None until the user first changes one (the
/// defaults apply), and whether a hotkey's change plays a sound.
#[derive(Clone, PartialEq, Debug)]
pub struct HotkeyConfig {
    pub bindings: Option<HashMap<String, Shortcut>>,
    pub sounds: bool,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self { bindings: None, sounds: true }
    }
}

/// App-wide mic settings (settings.json "mic"): enabled modes (at least one), mic_catalog model id per mode and
/// voice enhancement id (None = Off).
#[derive(Clone, PartialEq, Debug)]
pub struct MicConfig {
    pub modes: HashSet<MicMode>,
    pub models: HashMap<MicMode, String>,
    pub enhancement: Option<String>,
}

impl Default for MicConfig {
    fn default() -> Self {
        Self {
            modes: Self::ALL_MODES.into_iter().collect(),
            models: Self::ALL_MODES.into_iter().map(|m| (m, mic_catalog::default_model(m).to_string())).collect(),
            enhancement: None,
        }
    }
}

impl MicConfig {
    pub const ALL_MODES: [MicMode; 3] = [MicMode::Standard, MicMode::VoiceIsolation, MicMode::WideSpectrum];

    /// The mode that runs: `saved` when enabled, else the next enabled one in the cycle
    /// Voice Isolation, Standard, Wide Spectrum.
    pub fn effective_mode(&self, saved: MicMode) -> MicMode {
        let mut mode = saved;
        for _ in 0..Self::ALL_MODES.len() {
            if self.modes.contains(&mode) {
                return mode;
            }
            mode = match mode {
                MicMode::VoiceIsolation => MicMode::Standard,
                MicMode::Standard => MicMode::WideSpectrum,
                _ => MicMode::VoiceIsolation,
            };
        }
        // Unreachable: at least one mode is enabled.
        saved
    }

    /// Parses lower-camel mode names; None for none, or for an unknown or numeric name.
    pub fn try_parse_modes<S: AsRef<str>>(names: Option<&[S]>) -> Option<HashSet<MicMode>> {
        let names = names?;
        if names.is_empty() {
            return None;
        }
        let mut modes = HashSet::new();
        for name in names {
            modes.insert(Self::try_parse_mode(Some(name.as_ref()))?);
        }
        Some(modes)
    }

    /// Parses one mode name, any case; None for an unknown or numeric name.
    pub fn try_parse_mode(name: Option<&str>) -> Option<MicMode> {
        let name = name?;
        if name.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        Self::ALL_MODES.into_iter().find(|m| m.name().eq_ignore_ascii_case(name.trim()))
    }
}

/// Model reported over AAP 0x1D, remembered for pairs that are not attached.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DeviceModel {
    pub number: String,
    pub name: String,
}

type HostSettingsChangedHandler = Box<dyn Fn(u64, &HostSettings) + Send + Sync>;
type MicConfigChangedHandler = Box<dyn Fn(&MicConfig) + Send + Sync>;

/// Apple default: press and hold switches between Noise Cancellation and Transparency.
pub const DEFAULT_STEM_MODES: StemModes = StemModes::NOISE_CANCELLATION.union(StemModes::TRANSPARENCY);

const KEY_RECORD_SIZE: usize = 8 + 16 + 16;

struct Data {
    devices: HashMap<u64, HostSettings>,
    // Arc: readers (NearbyService) tell a replaced key set by identity.
    keys: HashMap<u64, Arc<ProximityKeys>>,
    models: HashMap<u64, DeviceModel>,
    capabilities: HashMap<u64, DeviceCapabilities>,
    stem_modes: HashMap<u64, StemModes>,
    ear_detection: HashMap<u64, bool>,
    allow_off: HashMap<u64, bool>,
    mic_side: HashMap<u64, MicSide>,
    pod_settings: HashMap<u64, PodSettings>,
    pairing_dates: HashMap<u64, SystemTime>,
    last_used: u64,
    ui: UiPrefs,
    mic: MicConfig,
    mixer: MixerConfig,
    hotkeys: HotkeyConfig,
}

impl Data {
    fn new() -> Self {
        Self {
            devices: HashMap::new(),
            keys: HashMap::new(),
            models: HashMap::new(),
            capabilities: HashMap::new(),
            stem_modes: HashMap::new(),
            ear_detection: HashMap::new(),
            allow_off: HashMap::new(),
            mic_side: HashMap::new(),
            pod_settings: HashMap::new(),
            pairing_dates: HashMap::new(),
            last_used: 0,
            ui: UiPrefs::default(),
            mic: MicConfig::default(),
            mixer: MixerConfig::default(),
            hotkeys: HotkeyConfig::default(),
        }
    }
}

/// Per-pair and app settings in %LOCALAPPDATA%\Near\settings.json, proximity keys DPAPI-protected in keys.bin.
/// Loaded once; every change is written atomically. Thread-safe.
pub struct SettingsStore {
    data: Mutex<Data>,
    directory: PathBuf,
    settings_path: PathBuf,
    keys_path: PathBuf,
    load_failed: bool,
    host_settings_changed: Mutex<Vec<Arc<HostSettingsChangedHandler>>>,
    mic_config_changed: Mutex<Vec<Arc<MicConfigChangedHandler>>>,
}

fn known_folder(variable: &str) -> PathBuf {
    std::env::var_os(variable).map(PathBuf::from).unwrap_or_default()
}

impl SettingsStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::with_directory(known_folder("LOCALAPPDATA").join("Near")))
    }

    pub(crate) fn with_directory(directory: PathBuf) -> Self {
        let mut store = Self {
            data: Mutex::new(Data::new()),
            settings_path: directory.join("settings.json"),
            keys_path: directory.join("keys.bin"),
            directory,
            load_failed: false,
            host_settings_changed: Mutex::new(Vec::new()),
            mic_config_changed: Mutex::new(Vec::new()),
        };
        {
            let mut data = Data::new();
            if let Some(previous) = previous_app_prefs(&store.settings_path) {
                migrate_previous_app(&previous, &mut data);
                if let Err(e) = store.save_settings(&data) {
                    log::warn("settings", format!("migrated settings not saved: {e}"));
                }
            } else if store.settings_path.exists() {
                store.load_failed = store.load_settings(&mut data);
            }
            if store.keys_path.exists() {
                store.load_keys(&mut data);
            }
            log::info(
                "settings",
                format!(
                    "loaded: lastUsed={} devices={} models={} capabilities={} keys={} language={} theme={}",
                    if data.last_used == 0 { "none".to_string() } else { mac::format(data.last_used) },
                    data.devices.len(),
                    data.models.len(),
                    data.capabilities.len(),
                    data.keys.len(),
                    data.ui.language,
                    data.ui.theme
                ),
            );
            store.data = Mutex::new(data);
        }
        store
    }

    fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Raised on the caller's thread of `ConnectionManager::set_host_settings_async` or of a per-model default.
    pub fn add_host_settings_changed(&self, handler: impl Fn(u64, &HostSettings) + Send + Sync + 'static) {
        self.host_settings_changed.lock().unwrap().push(Arc::new(Box::new(handler)));
    }

    /// Raised on the caller's thread of `set_mic`, outside the store's lock.
    pub fn add_mic_config_changed(&self, handler: impl Fn(&MicConfig) + Send + Sync + 'static) {
        self.mic_config_changed.lock().unwrap().push(Arc::new(Box::new(handler)));
    }

    fn raise_host_settings_changed(&self, address: u64, settings: &HostSettings) {
        let handlers = self.host_settings_changed.lock().unwrap().clone();
        for handler in handlers {
            handler(address, settings);
        }
    }

    /// settings.json exists but could not be loaded, so every setting is the default.
    pub fn load_failed(&self) -> bool {
        self.load_failed
    }

    /// Last successfully attached device; 0 = none.
    pub fn last_used(&self) -> u64 {
        self.lock().last_used
    }

    pub(crate) fn set_last_used(&self, value: u64) -> io::Result<()> {
        let mut data = self.lock();
        if data.last_used == value {
            return Ok(());
        }
        data.last_used = value;
        self.save_settings(&data)?;
        log::info("settings", format!("lastUsed = {}", mac::format(value)));
        Ok(())
    }

    pub fn ui(&self) -> UiPrefs {
        self.lock().ui.clone()
    }

    pub fn set_ui(&self, prefs: UiPrefs) -> io::Result<()> {
        let mut data = self.lock();
        if data.ui == prefs {
            return Ok(());
        }
        data.ui = prefs;
        self.save_settings(&data)
    }

    pub fn mic(&self) -> MicConfig {
        self.lock().mic.clone()
    }

    /// Stores a caller-validated config and raises the mic-config event even when saving fails.
    pub fn set_mic(&self, config: MicConfig) -> io::Result<()> {
        let result = {
            let mut data = self.lock();
            data.mic = config.clone();
            self.save_settings(&data)
        };
        let handlers = self.mic_config_changed.lock().unwrap().clone();
        for handler in handlers {
            handler(&config);
        }
        result
    }

    pub fn mixer(&self) -> MixerConfig {
        self.lock().mixer.clone()
    }

    /// Stores a caller-validated config; it is kept in memory even when saving fails.
    pub fn set_mixer(&self, config: MixerConfig) -> io::Result<()> {
        let mut data = self.lock();
        data.mixer = config;
        self.save_settings(&data)
    }

    pub fn hotkeys(&self) -> HotkeyConfig {
        self.lock().hotkeys.clone()
    }

    /// Stores a caller-validated config; it is kept in memory even when saving fails.
    pub fn set_hotkeys(&self, config: HotkeyConfig) -> io::Result<()> {
        let mut data = self.lock();
        data.hotkeys = config;
        self.save_settings(&data)
    }

    pub fn get(&self, address: u64) -> HostSettings {
        self.lock().devices.get(&address).cloned().unwrap_or_default()
    }

    pub fn get_model(&self, address: u64) -> Option<DeviceModel> {
        self.lock().models.get(&address).cloned()
    }

    pub fn get_stem_modes(&self, address: u64) -> StemModes {
        self.lock().stem_modes.get(&address).copied().unwrap_or(DEFAULT_STEM_MODES)
    }

    /// As last set by the user or reported by the device; on by default, as on Apple devices.
    pub fn get_ear_detection(&self, address: u64) -> bool {
        self.lock().ear_detection.get(&address).copied().unwrap_or(true)
    }

    pub fn get_allow_off(&self, address: u64) -> bool {
        self.lock().allow_off.get(&address).copied().unwrap_or(false)
    }

    /// As last set by the user or reported by the device.
    pub fn get_mic_side(&self, address: u64) -> MicSide {
        self.lock().mic_side.get(&address).copied().unwrap_or(MicSide::Automatic)
    }

    /// Every capability the pair reported on any attach.
    pub fn get_capabilities(&self, address: u64) -> DeviceCapabilities {
        self.lock().capabilities.get(&address).copied().unwrap_or(DeviceCapabilities::NONE)
    }

    pub fn get_pod_settings(&self, address: u64) -> PodSettings {
        self.lock().pod_settings.get(&address).cloned().unwrap_or_default()
    }

    /// Near attached or remembered this pair at some time (settings, model or proximity keys stored).
    pub fn is_known(&self, address: u64) -> bool {
        let data = self.lock();
        data.devices.contains_key(&address) || data.models.contains_key(&address) || data.keys.contains_key(&address)
    }

    pub fn has_keys(&self, address: u64) -> bool {
        self.lock().keys.contains_key(&address)
    }

    /// The stored keys; a change stores a new instance (`Arc::ptr_eq` tells them apart).
    pub fn get_keys(&self, address: u64) -> Option<Arc<ProximityKeys>> {
        self.lock().keys.get(&address).cloned()
    }

    /// Raises the host-settings event when the settings differ from the stored ones, even when saving fails.
    pub(crate) fn set(&self, address: u64, settings: HostSettings) -> io::Result<()> {
        let result = {
            let mut data = self.lock();
            if data.devices.get(&address) == Some(&settings) {
                return Ok(());
            }
            data.devices.insert(address, settings.clone());
            self.save_settings(&data)
        };
        self.raise_host_settings_changed(address, &settings);
        result
    }

    /// Like `set`, but only for a pair without saved settings.
    pub(crate) fn set_if_missing(&self, address: u64, settings: HostSettings) -> io::Result<()> {
        let result = {
            let mut data = self.lock();
            if data.devices.contains_key(&address) {
                return Ok(());
            }
            data.devices.insert(address, settings.clone());
            self.save_settings(&data)
        };
        self.raise_host_settings_changed(address, &settings);
        result
    }

    pub(crate) fn set_model(&self, address: u64, model: DeviceModel) -> io::Result<bool> {
        self.store(|d| &mut d.models, address, model)
    }

    pub(crate) fn set_capabilities(&self, address: u64, capabilities: DeviceCapabilities) -> io::Result<bool> {
        self.store(|d| &mut d.capabilities, address, capabilities)
    }

    /// Records the oldest install date of the pair's Windows entries. Only a newer date whose stored entry is gone
    /// means the pair was re-paired: remembered capabilities and pod settings are cleared and true is returned. An
    /// older date (the native radio's entry seen again after a usbip one) is only stored, and a newer date while the
    /// stored entry still exists (a new usbip radio devnode) changes nothing.
    pub(crate) fn set_pairing_date(
        &self,
        address: u64,
        date: SystemTime,
        entry_exists: impl Fn(SystemTime) -> bool,
    ) -> io::Result<bool> {
        let mut data = self.lock();
        let stored = data.pairing_dates.get(&address).copied();
        if stored == Some(date) || stored.is_some_and(|s| s < date && entry_exists(s)) {
            return Ok(false);
        }
        let repaired = stored.is_some_and(|s| s < date);
        data.pairing_dates.insert(address, date);
        if repaired {
            data.capabilities.remove(&address);
            data.pod_settings.remove(&address);
        }
        self.save_settings(&data)?;
        let mac = mac::format(address);
        log::info(
            "settings",
            match stored {
                Some(stored) if repaired => format!(
                    "{mac}: paired again (Windows entry {} -> {}); remembered capabilities and pod settings cleared",
                    format_date(stored),
                    format_date(date)
                ),
                Some(stored) => {
                    format!("{mac}: older entry on another radio, pairing date {} -> {}", format_date(stored), format_date(date))
                }
                None => format!("{mac}: pairing date {} stored", format_date(date)),
            },
        );
        Ok(repaired)
    }

    pub(crate) fn set_pod_settings(&self, address: u64, settings: PodSettings) -> io::Result<bool> {
        self.store(|d| &mut d.pod_settings, address, settings)
    }

    /// Stores a valid (`aap::is_valid_stem_modes`) stem cycle mask.
    pub(crate) fn set_stem_modes(&self, address: u64, modes: StemModes) -> io::Result<bool> {
        self.store(|d| &mut d.stem_modes, address, modes)
    }

    pub(crate) fn set_ear_detection(&self, address: u64, on: bool) -> io::Result<()> {
        if self.store(|d| &mut d.ear_detection, address, on)? {
            log::info("settings", format!("{}: earDetection = {on}", mac::format(address)));
        }
        Ok(())
    }

    pub(crate) fn set_allow_off(&self, address: u64, on: bool) -> io::Result<()> {
        if self.store(|d| &mut d.allow_off, address, on)? {
            log::info("settings", format!("{}: allowOff = {on}", mac::format(address)));
        }
        Ok(())
    }

    pub(crate) fn set_mic_side(&self, address: u64, side: MicSide) -> io::Result<()> {
        if self.store(|d| &mut d.mic_side, address, side)? {
            log::info("settings", format!("{}: micSide = {}", mac::format(address), mic_side_name(side)));
        }
        Ok(())
    }

    /// Stores keys; false when identical to the stored ones (nothing written).
    pub(crate) fn set_keys(&self, address: u64, keys: ProximityKeys) -> io::Result<bool> {
        let mut data = self.lock();
        if data.keys.get(&address).is_some_and(|current| current.irk == keys.irk && current.enc_key == keys.enc_key) {
            return Ok(false);
        }
        data.keys.insert(address, Arc::new(keys));
        self.save_keys(&data)?;
        log::info("settings", format!("proximity keys stored for {}", mac::format(address)));
        Ok(true)
    }

    // Ok(false) when value equals the stored one (nothing written). The value stays in memory when saving fails.
    fn store<T: PartialEq>(
        &self,
        map: impl Fn(&mut Data) -> &mut HashMap<u64, T>,
        address: u64,
        value: T,
    ) -> io::Result<bool> {
        let mut data = self.lock();
        let target = map(&mut data);
        if target.get(&address) == Some(&value) {
            return Ok(false);
        }
        target.insert(address, value);
        self.save_settings(&data)?;
        Ok(true)
    }

    // True when settings.json could not be loaded (every setting is the default then).
    fn load_settings(&self, data: &mut Data) -> bool {
        // An antivirus or backup tool can hold the file for a moment: one retry before falling back to defaults.
        let loaded = fs::read(&self.settings_path)
            .or_else(|_| {
                std::thread::sleep(std::time::Duration::from_millis(300));
                fs::read(&self.settings_path)
            })
            .map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string()))
            .and_then(|file| load_file(&file, data));
        let failed = match loaded {
            Ok(true) => return false,
            Ok(false) => {
                log::error("settings", "settings.json is null, using defaults", None);
                true
            }
            Err(e) => {
                // Start from defaults, never from a partial load; the next change rewrites the file.
                log::error("settings", "settings.json unreadable, using defaults", Some(&e));
                *data = Data::new();
                true
            }
        };
        // The next change overwrites the file: the old one is kept beside it, never over an earlier kept copy.
        let mut backup = self.settings_path.clone().into_os_string();
        backup.push(".bad");
        let mut backup = PathBuf::from(backup);
        for n in 1.. {
            if !backup.exists() {
                break;
            }
            backup = self.settings_path.with_extension(format!("json.bad{n}"));
        }
        match fs::copy(&self.settings_path, &backup) {
            Ok(_) => log::warn("settings", format!("previous settings kept as {}", backup.display())),
            Err(e) => log::warn("settings", format!("previous settings not kept: {e}")),
        }
        failed
    }

    fn save_settings(&self, data: &Data) -> io::Result<()> {
        let mut file = Map::new();
        file.insert("lastUsed".into(), if data.last_used == 0 { Value::Null } else { mac::format(data.last_used).into() });
        file.insert("ui".into(), ui_to_json(&data.ui));
        file.insert("mic".into(), save_mic(&data.mic));
        file.insert("mixer".into(), save_mixer(&data.mixer));
        file.insert("hotkeys".into(), save_hotkeys(&data.hotkeys));
        file.insert("devices".into(), save_map(&data.devices, host_to_json));
        file.insert("models".into(), save_map(&data.models, |m| json!({ "number": m.number, "name": m.name })));
        file.insert("capabilities".into(), save_map(&data.capabilities, |c| flags_to_json(capabilities_bits(*c), CAPABILITY_NAMES)));
        file.insert("stemModes".into(), save_map(&data.stem_modes, |m| flags_to_json(stem_modes_bits(*m), STEM_MODE_NAMES)));
        file.insert("earDetection".into(), save_map(&data.ear_detection, |&b| b.into()));
        file.insert("allowOff".into(), save_map(&data.allow_off, |&b| b.into()));
        file.insert("micSide".into(), save_map(&data.mic_side, |&s| mic_side_name(s).into()));
        file.insert("podSettings".into(), save_map(&data.pod_settings, pod_to_json));
        file.insert("pairingDates".into(), save_map(&data.pairing_dates, |&d| format_date(d).into()));
        let bytes = serde_json::to_vec_pretty(&Value::Object(file)).map_err(io::Error::other)?;
        self.write_atomic(&self.settings_path, &bytes)
    }

    // keys.bin = DPAPI(record*), record = address u64 LE | IRK 16 | ENC_KEY 16.
    fn load_keys(&self, data: &mut Data) {
        let encrypted = match fs::read(&self.keys_path) {
            Ok(bytes) => bytes,
            Err(e) => {
                log::error("settings", "keys.bin unreadable", Some(&e));
                return;
            }
        };
        let Some(mut plain) = native::dpapi(&encrypted, false) else {
            log::warn("settings", "keys.bin could not be decrypted");
            return;
        };
        for record in plain.chunks_exact(KEY_RECORD_SIZE) {
            let address = u64::from_le_bytes(record[..8].try_into().unwrap());
            data.keys.insert(
                address,
                Arc::new(ProximityKeys { irk: record[8..24].to_vec(), enc_key: record[24..40].to_vec() }),
            );
        }
        plain.fill(0);
    }

    fn save_keys(&self, data: &Data) -> io::Result<()> {
        let mut plain = Vec::with_capacity(data.keys.len() * KEY_RECORD_SIZE);
        for (address, keys) in &data.keys {
            plain.extend_from_slice(&address.to_le_bytes());
            plain.extend_from_slice(&keys.irk);
            plain.extend_from_slice(&keys.enc_key);
        }
        let protected = native::dpapi(&plain, true);
        plain.fill(0);
        match protected {
            Some(bytes) => self.write_atomic(&self.keys_path, &bytes),
            None => Err(io::Error::other("the keys could not be encrypted (DPAPI)")),
        }
    }

    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
        fs::create_dir_all(&self.directory)?;
        let mut temp = path.as_os_str().to_owned();
        temp.push(".tmp");
        let temp = PathBuf::from(temp);
        // Flushed before the rename: after a power loss NTFS can keep the rename but lose unflushed data.
        {
            let mut stream = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_WRITE_THROUGH)
                .open(&temp)?;
            stream.write_all(data)?;
            stream.sync_all()?;
        }
        // An antivirus or backup tool may hold the target for a moment, as on load.
        retry_locked(|| fs::rename(&temp, path), RENAME_RETRIES)
    }
}

// Waits before each retry of a write that hit a file held by another process.
const RENAME_RETRIES: [u64; 3] = [50, 100, 200];

// Runs `operation`, again after each delay (ms) while it fails because another process holds the file.
fn retry_locked(mut operation: impl FnMut() -> io::Result<()>, delays: [u64; 3]) -> io::Result<()> {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let mut result = operation();
    for delay in delays {
        match &result {
            Err(e) if matches!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)) => {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                result = operation();
            }
            _ => break,
        }
    }
    result
}

// ---- settings.json reading ----

type JResult<T> = Result<T, String>;

fn type_error(what: &str, value: &Value) -> String {
    format!("The JSON value could not be converted to {what}: {value}")
}

fn as_object<'a>(value: &'a Value, what: &str) -> JResult<&'a Map<String, Value>> {
    value.as_object().ok_or_else(|| type_error(what, value))
}

fn read_bool(value: &Value) -> JResult<bool> {
    value.as_bool().ok_or_else(|| type_error("Boolean", value))
}

fn read_i32(value: &Value) -> JResult<i32> {
    value.as_i64().and_then(|n| i32::try_from(n).ok()).ok_or_else(|| type_error("Int32", value))
}

fn read_f64(value: &Value) -> JResult<f64> {
    value.as_f64().ok_or_else(|| type_error("Double", value))
}

// A reference-type value: null is allowed.
fn read_string(value: &Value) -> JResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(type_error("String", value)),
    }
}

// A nullable value type: null is None.
fn read_nullable<T>(value: &Value, read: impl Fn(&Value) -> JResult<T>) -> JResult<Option<T>> {
    if value.is_null() { Ok(None) } else { read(value).map(Some) }
}

// An init-only property: the source-generated reader sets a missing one to default(T), not to its initializer.
fn init_prop<T: Default>(map: &Map<String, Value>, key: &str, read: impl Fn(&Value) -> JResult<T>) -> JResult<T> {
    map.get(key).map(read).unwrap_or_else(|| Ok(T::default()))
}

// A JSON object as a Dictionary<string, T>; null = missing.
fn read_dictionary<T>(value: Option<&Value>, read: impl Fn(&Value) -> JResult<T>) -> JResult<Vec<(String, T)>> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    as_object(value, "Dictionary")?.iter().map(|(k, v)| Ok((k.clone(), read(v)?))).collect()
}

fn parse_mac(text: &str) -> Option<u64> {
    let (ok, address) = mac::try_parse(text);
    ok.then_some(address)
}

// JsonStringEnumConverter: a name (any case) or an integer.
fn read_enum(value: &Value, what: &str, names: &[(&str, u32)]) -> JResult<u32> {
    match value {
        Value::Number(_) => value.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| type_error(what, value)),
        Value::String(s) => names
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(s.trim()))
            .map(|&(_, v)| v)
            .ok_or_else(|| type_error(what, value)),
        _ => Err(type_error(what, value)),
    }
}

// JsonStringEnumConverter on a [Flags] enum: "A, B" or an integer.
fn read_flags(value: &Value, what: &str, names: &[(&str, u32)]) -> JResult<u32> {
    match value {
        Value::String(s) => {
            let mut bits = 0;
            for part in s.split(',') {
                bits |= read_enum(&Value::String(part.trim().to_string()), what, names)?;
            }
            Ok(bits)
        }
        _ => read_enum(value, what, names),
    }
}

// Enum.ToString on a [Flags] enum: the names of the set bits in value order, "None" for 0, the number when a bit
// has no name.
fn flags_to_json(bits: u32, names: &[(&str, u32)]) -> Value {
    if let Some((name, _)) = names.iter().find(|&&(_, v)| v == bits) {
        return (*name).into();
    }
    let mut parts = Vec::new();
    let mut rest = bits;
    for &(name, v) in names {
        if v != 0 && bits & v == v {
            parts.push(name);
            rest &= !v;
        }
    }
    if rest != 0 { bits.into() } else { parts.join(", ").into() }
}

// Returns Ok(false) when the file is JSON null.
fn load_file(file: &Value, data: &mut Data) -> JResult<bool> {
    if file.is_null() {
        return Ok(false);
    }
    let file = as_object(file, "SettingsFile")?;
    // A JSON null bypasses the nullable annotations: every collection, entry and UI string is checked here.
    data.ui = match file.get("ui").filter(|v| !v.is_null()) {
        Some(ui) => load_ui(ui)?,
        None => UiPrefs::default(),
    };
    data.mic = match file.get("mic").filter(|v| !v.is_null()) {
        Some(mic) => load_mic(mic)?,
        None => MicConfig::default(),
    };
    data.mixer = match file.get("mixer").filter(|v| !v.is_null()) {
        Some(mixer) => load_mixer(mixer)?,
        None => MixerConfig::default(),
    };
    data.hotkeys = match file.get("hotkeys").filter(|v| !v.is_null()) {
        Some(hotkeys) => load_hotkeys(hotkeys)?,
        None => HotkeyConfig::default(),
    };
    if let Some(last) = file.get("lastUsed").map(read_string).transpose()?.flatten()
        && let Some(last_used) = parse_mac(&last)
    {
        data.last_used = last_used;
    }
    for (mac, settings) in read_dictionary(file.get("devices"), |v| read_nullable(v, load_host))? {
        if let (Some(settings), Some(address)) = (settings, parse_mac(&mac)) {
            data.devices.insert(address, normalize(address, settings));
        }
    }
    for (mac, model) in read_dictionary(file.get("models"), |v| read_nullable(v, load_model))? {
        if let (Some((Some(number), Some(name))), Some(address)) = (model, parse_mac(&mac)) {
            data.models.insert(address, DeviceModel { number, name });
        }
    }
    for (mac, bits) in read_dictionary(file.get("capabilities"), |v| read_flags(v, "DeviceCapabilities", CAPABILITY_NAMES))? {
        if let Some(address) = parse_mac(&mac) {
            data.capabilities.insert(address, capabilities_from_bits(bits));
        }
    }
    for (mac, bits) in read_dictionary(file.get("stemModes"), |v| read_flags(v, "StemModes", STEM_MODE_NAMES))? {
        let Some(address) = parse_mac(&mac) else {
            continue;
        };
        let modes = u8::try_from(bits).map_err(|_| format!("StemModes {bits} out of range"))?;
        let modes = stem_modes_from_bits(modes);
        if aap::is_valid_stem_modes(modes) {
            data.stem_modes.insert(address, modes);
        } else {
            log::warn(
                "settings",
                format!(
                    "{mac}: stemModes {} invalid (needs 2+ of Off, NC, Transparency, Adaptive), using the default",
                    flags_to_json(bits, STEM_MODE_NAMES).to_string().trim_matches('"')
                ),
            );
        }
    }
    for (mac, on) in read_dictionary(file.get("earDetection"), read_bool)? {
        if let Some(address) = parse_mac(&mac) {
            data.ear_detection.insert(address, on);
        }
    }
    for (mac, on) in read_dictionary(file.get("allowOff"), read_bool)? {
        if let Some(address) = parse_mac(&mac) {
            data.allow_off.insert(address, on);
        }
    }
    for (mac, value) in read_dictionary(file.get("micSide"), |v| read_enum(v, "MicSide", MIC_SIDE_NAMES))? {
        let Some(address) = parse_mac(&mac) else {
            continue;
        };
        match u8::try_from(value).ok().and_then(mic_side_from) {
            Some(side) => {
                data.mic_side.insert(address, side);
            }
            None => log::warn("settings", format!("{mac}: micSide {value} invalid, using Automatic")),
        }
    }
    for (mac, settings) in read_dictionary(file.get("podSettings"), |v| read_nullable(v, load_pod))? {
        if let (Some(settings), Some(address)) = (settings, parse_mac(&mac)) {
            data.pod_settings.insert(address, settings);
        }
    }
    for (mac, date) in read_dictionary(file.get("pairingDates"), |v| {
        v.as_str().and_then(parse_date).ok_or_else(|| type_error("DateTime", v))
    })? {
        if let Some(address) = parse_mac(&mac) {
            data.pairing_dates.insert(address, date);
        }
    }
    Ok(true)
}

fn load_ui(value: &Value) -> JResult<UiPrefs> {
    let map = as_object(value, "UiPrefs")?;
    let defaults = UiPrefs::default();
    Ok(UiPrefs {
        theme: init_prop(map, "theme", read_string)?.unwrap_or(defaults.theme),
        use_accent: init_prop(map, "useAccent", read_bool)?,
        language: init_prop(map, "language", read_string)?.unwrap_or(defaults.language),
        window_height: init_prop(map, "windowHeight", read_f64)?,
        first_run_done: init_prop(map, "firstRunDone", read_bool)?,
        dismissed_update: init_prop(map, "dismissedUpdate", read_string)?,
        mixer_hide_disconnected: init_prop(map, "mixerHideDisconnected", read_bool)?,
        mixer_hide_disabled: init_prop(map, "mixerHideDisabled", read_bool)?,
        speaker_switch: init_prop(map, "speakerSwitch", |v| read_bool(v).map(Some))?.unwrap_or(defaults.speaker_switch),
        speakers_id: init_prop(map, "speakersId", read_string)?,
        speaker_resume: init_prop(map, "speakerResume", read_bool)?,
        low_battery_alert: init_prop(map, "lowBatteryAlert", |v| read_bool(v).map(Some))?
            .unwrap_or(defaults.low_battery_alert),
        case_popup: init_prop(map, "casePopup", |v| read_bool(v).map(Some))?.unwrap_or(defaults.case_popup),
    })
}

fn ui_to_json(ui: &UiPrefs) -> Value {
    json!({
        "theme": ui.theme,
        "useAccent": ui.use_accent,
        "language": ui.language,
        "windowHeight": ui.window_height,
        "firstRunDone": ui.first_run_done,
        "dismissedUpdate": ui.dismissed_update,
        "mixerHideDisconnected": ui.mixer_hide_disconnected,
        "mixerHideDisabled": ui.mixer_hide_disabled,
        "speakerSwitch": ui.speaker_switch,
        "speakersId": ui.speakers_id,
        "speakerResume": ui.speaker_resume,
        "lowBatteryAlert": ui.low_battery_alert,
        "casePopup": ui.case_popup,
    })
}

// MicModeJsonConverter.Read.
fn read_mic_mode(value: &Value) -> JResult<MicMode> {
    let text = value.as_str();
    let legacy = match text.map(str::to_lowercase).as_deref() {
        Some("voiceiso1" | "voiceiso2") => Some(MicMode::Standard),
        Some("voiceiso3" | "voiceiso4") => Some(MicMode::VoiceIsolation),
        _ => None,
    };
    if let Some(migrated) = legacy {
        log::info("settings", format!("stored micMode {} migrated to {}", text.unwrap_or(""), migrated.name()));
        return Ok(migrated);
    }
    MicConfig::try_parse_mode(text).ok_or_else(|| format!("Unknown micMode {}.", text.map_or(value.to_string(), String::from)))
}

// A missing value takes HostSettings::DEFAULT's, not the type's default (disableHandsFree is on by default).
fn load_host(value: &Value) -> JResult<HostSettings> {
    let map = as_object(value, "HostSettings")?;
    let defaults = HostSettings::DEFAULT;
    let prop = |key: &str| map.get(key);
    Ok(HostSettings {
        disable_hands_free: prop("disableHandsFree").map(read_bool).transpose()?.unwrap_or(defaults.disable_hands_free),
        low_latency: prop("lowLatency").map(read_bool).transpose()?.unwrap_or(defaults.low_latency),
        low_latency_mic: prop("lowLatencyMic").map(read_bool).transpose()?.unwrap_or(defaults.low_latency_mic),
        mic_mode: prop("micMode").map(read_mic_mode).transpose()?.unwrap_or(defaults.mic_mode),
        duck_percent: prop("duckPercent").map(read_i32).transpose()?.unwrap_or(defaults.duck_percent),
        hd_voice: prop("hdVoice").map(read_bool).transpose()?.unwrap_or(defaults.hd_voice),
    })
}

fn host_to_json(host: &HostSettings) -> Value {
    json!({
        "disableHandsFree": host.disable_hands_free,
        "lowLatency": host.low_latency,
        "lowLatencyMic": host.low_latency_mic,
        "micMode": host.mic_mode.name(),
        "duckPercent": host.duck_percent,
        "hdVoice": host.hd_voice,
    })
}

// Fills missing values and clamps out-of-range ones. The source-generated reader set a missing init property to 0
// instead of its default, and 0 is never a valid duck percent.
fn normalize(address: u64, mut settings: HostSettings) -> HostSettings {
    if settings.duck_percent == 0 {
        settings.duck_percent = HostSettings::DEFAULT_DUCK_PERCENT;
    }
    let duck = settings.duck_percent.clamp(HostSettings::MIN_DUCK_PERCENT, HostSettings::MAX_DUCK_PERCENT);
    if duck != settings.duck_percent {
        log::warn(
            "settings",
            format!("{}: duckPercent {} out of range, clamped to {duck}", mac::format(address), settings.duck_percent),
        );
        settings.duck_percent = duck;
    }
    settings
}

fn load_model(value: &Value) -> JResult<(Option<String>, Option<String>)> {
    let map = as_object(value, "DeviceModel")?;
    Ok((init_prop(map, "number", read_string)?, init_prop(map, "name", read_string)?))
}

fn mode_name(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Standard => "standard",
        MicMode::VoiceIsolation => "voiceIsolation",
        MicMode::WideSpectrum => "wideSpectrum",
    }
}

// Each field falls back on its own, so one bad value does not reset the others.
fn load_mic(value: &Value) -> JResult<MicConfig> {
    let map = as_object(value, "MicFile")?;
    let names: Option<Vec<Option<String>>> = map
        .get("modes")
        .map(|v| read_nullable(v, |v| v.as_array().ok_or_else(|| type_error("List", v))?.iter().map(read_string).collect()))
        .transpose()?
        .flatten();
    let models: Option<Vec<(String, Option<String>)>> = map
        .get("models")
        .filter(|v| !v.is_null())
        .map(|v| read_dictionary(Some(v), read_string))
        .transpose()?;
    let enhancement = map.get("enhancement").map(read_string).transpose()?.flatten();

    let parsed = names.as_ref().and_then(|names| {
        if names.is_empty() {
            return None;
        }
        names.iter().map(|n| MicConfig::try_parse_mode(n.as_deref())).collect::<Option<HashSet<_>>>()
    });
    let modes = parsed.unwrap_or_else(|| {
        let listed: Vec<&str> = names.iter().flatten().map(|n| n.as_deref().unwrap_or("")).collect();
        log::warn("settings", format!("mic modes [{}] invalid, enabling all", listed.join(",")));
        MicConfig::ALL_MODES.into_iter().collect()
    });
    let mut mode_models = HashMap::new();
    for mode in MicConfig::ALL_MODES {
        let id = models.as_ref().and_then(|m| m.iter().find(|(k, _)| k == mode_name(mode))).and_then(|(_, v)| v.clone());
        let id = match id {
            Some(id) if mic_catalog::find_model(mode, &id).is_some() => id,
            other => {
                log::warn(
                    "settings",
                    format!("mic model {} for {} unknown, using the default", other.as_deref().unwrap_or("none"), mode.name()),
                );
                mic_catalog::default_model(mode).to_string()
            }
        };
        mode_models.insert(mode, id);
    }
    let enhancement = match enhancement {
        Some(e) if mic_catalog::find_enhancement(&e).is_none() => {
            log::warn("settings", format!("mic enhancement {e} unknown, using Off"));
            None
        }
        other => other,
    };
    Ok(MicConfig { modes, models: mode_models, enhancement })
}

fn save_mic(config: &MicConfig) -> Value {
    let modes: Vec<&str> =
        MicConfig::ALL_MODES.into_iter().filter(|m| config.modes.contains(m)).map(mode_name).collect();
    let models: Map<String, Value> = MicConfig::ALL_MODES
        .into_iter()
        .map(|m| (mode_name(m).to_string(), config.models.get(&m).cloned().map_or(Value::Null, Value::from)))
        .collect();
    json!({ "modes": modes, "models": models, "enhancement": config.enhancement })
}

// Null entries are dropped and volumes clamped to 0..100.
fn load_mixer(value: &Value) -> JResult<MixerConfig> {
    let map = as_object(value, "MixerFile")?;
    let mut sources = HashSet::new();
    if let Some(list) = map.get("sources").filter(|v| !v.is_null()) {
        for id in list.as_array().ok_or_else(|| type_error("List", list))? {
            if let Some(id) = read_string(id)? {
                sources.insert(id);
            }
        }
    }
    let mut volumes = HashMap::new();
    for (id, volume) in read_dictionary(map.get("volumes"), read_i32)? {
        volumes.insert(id, volume.clamp(0, 100));
    }
    let enabled = map.get("enabled").map(|v| read_nullable(v, read_bool)).transpose()?.flatten().unwrap_or(true);
    Ok(MixerConfig { sources, volumes, enabled })
}

fn save_mixer(config: &MixerConfig) -> Value {
    json!({ "sources": config.sources, "volumes": config.volumes, "enabled": config.enabled })
}

// Entries with a null or out-of-range shortcut are dropped; action ids are checked where hotkeys register.
fn load_hotkeys(value: &Value) -> JResult<HotkeyConfig> {
    let map = as_object(value, "HotkeyFile")?;
    let bindings = match map.get("bindings").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let mut bindings = HashMap::new();
            for (action, shortcut) in read_dictionary(Some(v), |v| {
                read_nullable(v, |v| {
                    let s = as_object(v, "ShortcutFile")?;
                    Ok((
                        s.get("vk").map(read_i32).transpose()?.unwrap_or(0),
                        s.get("mods").map(read_i32).transpose()?.unwrap_or(0),
                    ))
                })
            })? {
                if let Some((vk, mods)) = shortcut
                    && vk > 0
                    && vk < 0xFF
                    && (0..=0xF).contains(&mods)
                {
                    bindings.insert(action, Shortcut { vk, mods });
                }
            }
            Some(bindings)
        }
    };
    let sounds = map.get("sounds").map(|v| read_nullable(v, read_bool)).transpose()?.flatten().unwrap_or(true);
    Ok(HotkeyConfig { bindings, sounds })
}

fn save_hotkeys(config: &HotkeyConfig) -> Value {
    let bindings = config.bindings.as_ref().map(|b| {
        b.iter().map(|(action, s)| (action.clone(), json!({ "vk": s.vk, "mods": s.mods }))).collect::<Map<_, _>>()
    });
    json!({ "bindings": bindings, "sounds": config.sounds })
}

fn save_map<T>(source: &HashMap<u64, T>, write: impl Fn(&T) -> Value) -> Value {
    Value::Object(source.iter().map(|(address, value)| (mac::format(*address), write(value))).collect())
}

// The previous Near app kept its preferences in the same settings.json, with its own keys (snake_case, or PascalCase
// in its oldest versions) and none of this format's.
const PREVIOUS_KEYS: [[&str; 2]; 5] = [
    ["popup", "Flyout"],
    ["low_battery", "LowBattery"],
    ["speaker_switch", "SpeakerSwitch"],
    ["preferred_address", "PreferredAddress"],
    ["speakers_id", "SpeakersId"],
];

fn previous_app_prefs(path: &Path) -> Option<Map<String, Value>> {
    let Value::Object(file) = serde_json::from_slice::<Value>(&fs::read(path).ok()?).ok()? else {
        return None;
    };
    is_previous_app(&file).then_some(file)
}

fn is_previous_app(file: &Map<String, Value>) -> bool {
    let ours = ["ui", "devices", "lastUsed", "mic", "models"].iter().any(|key| file.contains_key(*key));
    !ours && PREVIOUS_KEYS.iter().flatten().any(|key| file.contains_key(*key))
}

// One-time import of the previous app's preferences that still apply; the rest are its own (animations follow
// Windows now, automatic pause follows the AirPods' own ear detection setting).
fn migrate_previous_app(file: &Map<String, Value>, data: &mut Data) {
    let get = |[name, alias]: [&str; 2]| file.get(name).or_else(|| file.get(alias));
    let flag = |keys| get(keys).and_then(Value::as_bool);
    let [popup, low_battery, speaker_switch, preferred, speakers] = PREVIOUS_KEYS;
    let defaults = UiPrefs::default();
    data.ui.case_popup = flag(popup).unwrap_or(defaults.case_popup);
    data.ui.low_battery_alert = flag(low_battery).unwrap_or(defaults.low_battery_alert);
    data.ui.speaker_switch = flag(speaker_switch).unwrap_or(defaults.speaker_switch);
    data.ui.speakers_id = get(speakers).and_then(Value::as_str).map(String::from);
    data.last_used = get(preferred).and_then(Value::as_u64).filter(|&a| a != 0 && a < 1 << 48).unwrap_or(0);
    log::info(
        "settings",
        format!(
            "previous app's preferences migrated: popup={} lowBattery={} speakerSwitch={} speakers={} lastUsed={}",
            data.ui.case_popup,
            data.ui.low_battery_alert,
            data.ui.speaker_switch,
            data.ui.speakers_id.is_some(),
            if data.last_used == 0 { "none".to_string() } else { mac::format(data.last_used) }
        ),
    );
}

// ---- DateTime (System.Text.Json round-trip format, UTC) ----

const TICKS_PER_SECOND: u64 = 10_000_000;

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, month, day)
}

// Signed 100 ns ticks since 1970-01-01 UTC.
fn unix_ticks(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_nanos() / 100) as i64,
        Err(e) => -((e.duration().as_nanos() / 100) as i64),
    }
}

/// "2024-05-01T12:34:56.1234567Z": trailing zeros of the fraction trimmed, no fraction when it is 0.
fn format_date(time: SystemTime) -> String {
    let ticks = unix_ticks(time);
    let seconds = ticks.div_euclid(TICKS_PER_SECOND as i64);
    let fraction = ticks.rem_euclid(TICKS_PER_SECOND as i64);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let second_of_day = seconds.rem_euclid(86_400);
    let mut text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        second_of_day / 3600,
        second_of_day / 60 % 60,
        second_of_day % 60
    );
    if fraction != 0 {
        text.push_str(format!(".{fraction:07}").trim_end_matches('0'));
    }
    text.push('Z');
    text
}

/// ISO 8601 date and time with an optional fraction and a Z or +hh:mm offset, as UTC. Without an offset the time is
/// taken as UTC (Near always wrote a Z).
fn parse_date(text: &str) -> Option<SystemTime> {
    let b = text.as_bytes();
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse().ok())?
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') || b[13] != b':' || b[16] != b':'
    {
        return None;
    }
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut at = 19;
    let mut fraction = 0i64;
    if b.get(at) == Some(&b'.') {
        let start = at + 1;
        at = start;
        while at < b.len() && b[at].is_ascii_digit() {
            at += 1;
        }
        let digits = &text[start..at];
        if digits.is_empty() {
            return None;
        }
        let mut padded: String = digits.chars().take(7).collect();
        while padded.len() < 7 {
            padded.push('0');
        }
        fraction = padded.parse().ok()?;
    }
    let offset_seconds = match &text[at..] {
        "" | "Z" | "z" => 0,
        rest if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() == 6 && &rest[3..4] == ":" => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (rest[1..3].parse::<i64>().ok()? * 3600 + rest[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds;
    let ticks = seconds * TICKS_PER_SECOND as i64 + fraction;
    Some(if ticks >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ticks as u64 * 100)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ticks.unsigned_abs() * 100)
    })
}

// ---- device_state enums in settings.json (by name) ----

const CAPABILITY_NAMES: &[(&str, u32)] = &[
    ("None", 0),
    ("ListeningMode", 1 << 0),
    ("Adaptive", 1 << 1),
    ("EarDetection", 1 << 2),
    ("ConversationAwareness", 1 << 3),
    ("OneBudAnc", 1 << 4),
    ("PersonalizedVolume", 1 << 5),
    ("AllowOff", 1 << 6),
    ("MicSide", 1 << 7),
    ("PressSpeed", 1 << 8),
    ("HoldDuration", 1 << 9),
    ("ToneVolume", 1 << 10),
    ("HearingAid", 1 << 11),
    ("HeartRate", 1 << 12),
    ("MediaAssist", 1 << 13),
];

const STEM_MODE_NAMES: &[(&str, u32)] =
    &[("None", 0), ("Off", 0x01), ("NoiseCancellation", 0x02), ("Transparency", 0x04), ("Adaptive", 0x08)];

const MIC_SIDE_NAMES: &[(&str, u32)] = &[("Automatic", 0), ("Right", 1), ("Left", 2)];

const LISTENING_MODE_NAMES: &[(&str, u32)] =
    &[("Off", 1), ("NoiseCancellation", 2), ("Transparency", 3), ("Adaptive", 4)];

const PRESS_SPEED_NAMES: &[(&str, u32)] = &[("Default", 0), ("Slower", 1), ("Slowest", 2)];

const HOLD_DURATION_NAMES: &[(&str, u32)] = &[("Default", 0), ("Shorter", 1), ("Shortest", 2)];

fn enum_name(value: u32, names: &[(&'static str, u32)]) -> Value {
    names.iter().find(|&&(_, v)| v == value).map_or(Value::from(value), |&(name, _)| Value::from(name))
}

fn capabilities_bits(capabilities: DeviceCapabilities) -> u32 {
    capabilities.0
}

fn capabilities_from_bits(bits: u32) -> DeviceCapabilities {
    DeviceCapabilities(bits)
}

fn stem_modes_bits(modes: StemModes) -> u32 {
    modes.0 as u32
}

fn stem_modes_from_bits(bits: u8) -> StemModes {
    StemModes(bits)
}

fn mic_side_name(side: MicSide) -> &'static str {
    match side {
        MicSide::Automatic => "Automatic",
        MicSide::Right => "Right",
        MicSide::Left => "Left",
    }
}

fn mic_side_from(value: u8) -> Option<MicSide> {
    match value {
        0 => Some(MicSide::Automatic),
        1 => Some(MicSide::Right),
        2 => Some(MicSide::Left),
        _ => None,
    }
}

// An undefined numeric value cannot be held by the Rust enums: it reads as null.
fn listening_mode_from(value: u32) -> Option<ListeningMode> {
    match value {
        1 => Some(ListeningMode::Off),
        2 => Some(ListeningMode::NoiseCancellation),
        3 => Some(ListeningMode::Transparency),
        4 => Some(ListeningMode::Adaptive),
        _ => None,
    }
}

fn press_speed_from(value: u32) -> Option<PressSpeed> {
    match value {
        0 => Some(PressSpeed::Default),
        1 => Some(PressSpeed::Slower),
        2 => Some(PressSpeed::Slowest),
        _ => None,
    }
}

fn hold_duration_from(value: u32) -> Option<HoldDuration> {
    match value {
        0 => Some(HoldDuration::Default),
        1 => Some(HoldDuration::Shorter),
        2 => Some(HoldDuration::Shortest),
        _ => None,
    }
}

fn load_pod(value: &Value) -> JResult<PodSettings> {
    let map = as_object(value, "PodSettings")?;
    let flag = |key: &str| init_prop(map, key, |v| read_nullable(v, read_bool));
    Ok(PodSettings {
        listening_mode: init_prop(map, "listeningMode", |v| {
            read_nullable(v, |v| read_enum(v, "ListeningMode", LISTENING_MODE_NAMES))
        })?
        .and_then(listening_mode_from),
        conversation_awareness: flag("conversationAwareness")?,
        personalized_volume: flag("personalizedVolume")?,
        one_bud_anc: flag("oneBudAnc")?,
        press_speed: init_prop(map, "pressSpeed", |v| read_nullable(v, |v| read_enum(v, "PressSpeed", PRESS_SPEED_NAMES)))?
            .and_then(press_speed_from),
        hold_duration: init_prop(map, "holdDuration", |v| {
            read_nullable(v, |v| read_enum(v, "HoldDuration", HOLD_DURATION_NAMES))
        })?
        .and_then(hold_duration_from),
        tone_volume: init_prop(map, "toneVolume", |v| {
            read_nullable(v, |v| v.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or_else(|| type_error("Byte", v)))
        })?,
        adaptive_strength: init_prop(map, "adaptiveStrength", |v| {
            read_nullable(v, |v| v.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or_else(|| type_error("Byte", v)))
        })?,
        hearing_aid_enrolled: flag("hearingAidEnrolled")?,
        hearing_aid_enabled: init_prop(map, "hearingAidEnabled", read_bool)?,
        media_assist_calls: flag("mediaAssistCalls")?,
        media_assist_media: flag("mediaAssistMedia")?,
    })
}

fn pod_to_json(pod: &PodSettings) -> Value {
    json!({
        "listeningMode": pod.listening_mode.map(|m| enum_name(m as u32, LISTENING_MODE_NAMES)),
        "conversationAwareness": pod.conversation_awareness,
        "personalizedVolume": pod.personalized_volume,
        "oneBudAnc": pod.one_bud_anc,
        "pressSpeed": pod.press_speed.map(|s| enum_name(s as u32, PRESS_SPEED_NAMES)),
        "holdDuration": pod.hold_duration.map(|d| enum_name(d as u32, HOLD_DURATION_NAMES)),
        "toneVolume": pod.tone_volume,
        "adaptiveStrength": pod.adaptive_strength,
        "hearingAidEnrolled": pod.hearing_aid_enrolled,
        "hearingAidEnabled": pod.hearing_aid_enabled,
        "mediaAssistCalls": pod.media_assist_calls,
        "mediaAssistMedia": pod.media_assist_media,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip_in_the_csharp_format() {
        // 2024-05-01T03:00:00Z + 0.12345 s.
        let date = native::from_file_time(133_590_060_001_234_500);
        let text = format_date(date);
        assert_eq!(text, "2024-05-01T03:00:00.12345Z");
        assert_eq!(parse_date(&text), Some(date));
        assert_eq!(parse_date("2024-05-01T05:00:00.12345+02:00"), Some(date));
        assert_eq!(format_date(native::from_file_time(133_590_060_000_000_000)), "2024-05-01T03:00:00Z");
    }

    #[test]
    fn flags_use_enum_tostring_names() {
        assert_eq!(flags_to_json(0x06, STEM_MODE_NAMES), Value::from("NoiseCancellation, Transparency"));
        assert_eq!(flags_to_json(0, STEM_MODE_NAMES), Value::from("None"));
        assert_eq!(flags_to_json(0x16, STEM_MODE_NAMES), Value::from(0x16));
        assert_eq!(read_flags(&Value::from("transparency, Off"), "StemModes", STEM_MODE_NAMES), Ok(0x05));
    }

    #[test]
    fn the_previous_apps_preferences_migrate_once() {
        let previous = json!({"popup": false, "motion": true, "low_battery": false, "ear_detection": false,
            "speaker_switch": false, "preferred_address": 0x1C0E_C2D3_1CABu64, "speakers_id": "{0.0.0.00000000}.{x}",
            "disconnected_addresses": [1]});
        let Value::Object(previous) = previous else { unreachable!() };
        assert!(is_previous_app(&previous));
        let mut data = Data::new();
        migrate_previous_app(&previous, &mut data);
        assert!(!data.ui.case_popup && !data.ui.low_battery_alert && !data.ui.speaker_switch);
        assert_eq!(data.ui.speakers_id.as_deref(), Some("{0.0.0.00000000}.{x}"));
        assert_eq!(data.last_used, 0x1C0E_C2D3_1CAB);
        // The oldest versions' names; missing ones keep the defaults.
        let Value::Object(oldest) = json!({"Flyout": false, "PreferredAddress": 0}) else { unreachable!() };
        assert!(is_previous_app(&oldest));
        let mut data = Data::new();
        migrate_previous_app(&oldest, &mut data);
        assert!(!data.ui.case_popup && data.ui.low_battery_alert && data.ui.speaker_switch);
        assert_eq!(data.last_used, 0);
        // A file in this format, even with a stray old key, is never migrated again.
        let Value::Object(ours) = json!({"lastUsed": null, "ui": {}, "popup": true}) else { unreachable!() };
        assert!(!is_previous_app(&ours));
        let Value::Object(empty) = json!({}) else { unreachable!() };
        assert!(!is_previous_app(&empty));
    }

    #[test]
    fn new_ui_prefs_default_on_and_round_trip() {
        let loaded = load_ui(&json!({})).unwrap();
        assert!(loaded.speaker_switch && loaded.low_battery_alert && loaded.case_popup);
        assert_eq!(loaded.speakers_id, None);
        assert!(!loaded.speaker_resume);
        let prefs = UiPrefs {
            speaker_switch: false,
            speakers_id: Some("id".into()),
            speaker_resume: true,
            case_popup: false,
            ..UiPrefs::default()
        };
        assert_eq!(load_ui(&ui_to_json(&prefs)).unwrap(), prefs);
    }

    #[test]
    fn missing_host_values_take_the_documented_defaults() {
        assert_eq!(load_host(&json!({})).unwrap(), HostSettings::DEFAULT);
        let loaded = load_host(&json!({"disableHandsFree": false, "duckPercent": 55})).unwrap();
        assert!(!loaded.disable_hands_free);
        assert_eq!(loaded.duck_percent, 55);
    }

    #[test]
    fn a_write_blocked_by_another_process_is_retried() {
        let mut calls = 0;
        let held = |calls: &mut i32, until: i32| {
            *calls += 1;
            if *calls < until { Err(io::Error::from_raw_os_error(32)) } else { Ok(()) }
        };
        assert!(retry_locked(|| held(&mut calls, 3), [0; 3]).is_ok());
        assert_eq!(calls, 3);
        calls = 0;
        assert!(retry_locked(|| held(&mut calls, 10), [0; 3]).is_err());
        assert_eq!(calls, 4);
        // Other errors fail at once.
        calls = 0;
        assert!(retry_locked(|| { calls += 1; Err(io::Error::from_raw_os_error(3)) }, [0; 3]).is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn only_a_newer_date_with_its_old_entry_gone_is_a_repair() {
        let dir = std::env::temp_dir().join(format!("near-pairing-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = SettingsStore::with_directory(dir.clone());
        let day = 864_000_000_000;
        let (native, usbip, repaired) = (
            native::from_file_time(133_590_060_000_000_000),
            native::from_file_time(133_590_060_000_000_000 + day),
            native::from_file_time(133_590_060_000_000_000 + 2 * day),
        );
        let address = 0x1C0E_C2D3_1CAB;
        let remembered = || store.get_capabilities(address) != DeviceCapabilities::NONE;
        store.set_capabilities(address, DeviceCapabilities::LISTENING_MODE).unwrap();
        assert!(!store.set_pairing_date(address, usbip, |_| true).unwrap());
        // The native radio's older entry after a usbip one: stored, nothing cleared.
        assert!(!store.set_pairing_date(address, native, |_| false).unwrap());
        assert!(remembered());
        // A new usbip devnode while the native entry still exists: the stored date stays.
        assert!(!store.set_pairing_date(address, usbip, |d| d == native).unwrap());
        assert_eq!(store.lock().pairing_dates.get(&address), Some(&native));
        assert!(remembered());
        // Removed in Settings (every entry gone) and paired again.
        assert!(store.set_pairing_date(address, repaired, |_| false).unwrap());
        assert!(!remembered());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_settings_are_kept_before_defaults_replace_them() {
        let dir = std::env::temp_dir().join(format!("near-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.json"), b"{ not json").unwrap();
        let store = SettingsStore::with_directory(dir.clone());
        assert!(store.load_failed);
        assert_eq!(fs::read(dir.join("settings.json.bad")).unwrap(), b"{ not json");
        // A second failure keeps the first copy.
        fs::write(dir.join("settings.json"), b"null").unwrap();
        assert!(SettingsStore::with_directory(dir.clone()).load_failed);
        assert_eq!(fs::read(dir.join("settings.json.bad")).unwrap(), b"{ not json");
        assert_eq!(fs::read(dir.join("settings.json.bad1")).unwrap(), b"null");
        let _ = fs::remove_dir_all(&dir);
    }
}
