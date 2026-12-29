//! Windows' default playback device around the attached pair.
//!
//! - Which output really plays: a SteelSeries Sonar virtual output counts as the device Sonar routes it to, so
//!   "is the pair the default output" holds when Windows' default is Sonar and Sonar plays on the pair.
//! - Automatic switching (setting "speakerSwitch"): with both buds out of the ears, a pair selected directly as the
//!   default moves to the speakers, and back once a bud is in again; when such a pair disconnects, the speakers take
//!   over. Mixers (Sonar, Voicemeeter, ...) are never switched away from.
//! - A mixer stays the default when the pair connects: Windows makes newly connected headphones the default, which
//!   would bypass the mixer the user picked; that route is put back for a short while after the link comes up.
use crate::app_core::{
    aap_session::AapSession,
    connection_manager::ConnectionManager,
    device_state::{DeviceChange, EarStatus},
    log,
    native::{self, Agile},
    settings_store::SettingsStore,
    sonar,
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
            DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
            IMMNotificationClient_Impl, eConsole, eMultimedia, eRender,
        },
        System::Com::{
            CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ,
            StructuredStorage::{PropVariantClear, PropVariantToGUID, PropVariantToStringAlloc, PropVariantToUInt32},
        },
        UI::Shell::PropertiesSystem::IPropertyStore,
    },
    core::{GUID, HRESULT, Interface, PCWSTR, define_interface, implement},
};

const FRIENDLY_NAME: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };
const INSTANCE_ID: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57), pid: 256 };
const CONTAINER_ID: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c), pid: 2 };
const FORM_FACTOR: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e), pid: 0 };
// DEVICE_STATE_ACTIVE | DEVICE_STATE_UNPLUGGED.
const LISTED: u32 = 9;
// Windows switches to newly connected headphones within a few seconds of the link coming up.
const RESTORE_WINDOW: Duration = Duration::from_secs(18);
// Windows raises one notification per role and device for each change.
const COALESCE_DELAY: Duration = Duration::from_millis(250);

/// A Windows audio endpoint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
    pub instance: String,
    pub container: Option<GUID>,
    /// Form factor Speakers.
    pub speakers: bool,
    /// Form factor Headphones: a pair's stereo (A2DP) output; its hands-free output is a Headset.
    pub headphones: bool,
    pub state: u32,
}

/// The pair as its audio endpoints know it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pair {
    pub address: u64,
    pub container: Option<GUID>,
}

impl Pair {
    pub fn of(address: u64) -> Self {
        Self { address, container: native::find_container_id(address).ok().flatten() }
    }
}

pub fn matches(e: &Endpoint, pair: &Pair) -> bool {
    pair.container.is_some() && e.container == pair.container
        || e.instance
            .to_ascii_uppercase()
            .split(['&', '_', '\\', '{', '}'])
            .any(|part| part == format!("{:012X}", pair.address))
}

/// Mixers and virtual cables: the sound goes on to another device, so they are never switched away from.
pub fn is_virtual(e: &Endpoint) -> bool {
    let text = format!("{} {}", e.name, e.instance).to_ascii_lowercase();
    ["steelseries sonar", "steelseriessonar", "voicemeeter", "vb-audio", "virtual audio", "root\\sonar", "steam streaming", "nvidia broadcast"]
        .iter()
        .any(|part| text.contains(part))
}

fn is_speaker_target(e: &Endpoint, pair: &Pair) -> bool {
    e.state == DEVICE_STATE_ACTIVE.0
        && !is_virtual(e)
        && !matches(e, pair)
        && !e.instance.to_ascii_uppercase().contains("BTH")
}

unsafe fn string(store: &IPropertyStore, key: &PROPERTYKEY) -> String {
    unsafe {
        let Ok(mut value) = store.GetValue(key) else {
            return String::new();
        };
        let text = PropVariantToStringAlloc(&value)
            .ok()
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0.cast()));
                s
            })
            .unwrap_or_default();
        let _ = PropVariantClear(&mut value);
        text
    }
}

fn endpoint(device: &IMMDevice) -> windows::core::Result<Endpoint> {
    unsafe {
        let props = device.OpenPropertyStore(STGM_READ)?;
        let state = device.GetState()?;
        let id = device.GetId()?;
        let id_text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0.cast()));
        let container = props.GetValue(&CONTAINER_ID).ok().and_then(|mut value| {
            let guid = PropVariantToGUID(&value).ok();
            let _ = PropVariantClear(&mut value);
            guid
        });
        let mut form = props.GetValue(&FORM_FACTOR).unwrap_or_default();
        let form_factor = PropVariantToUInt32(&form).ok();
        let _ = PropVariantClear(&mut form);
        Ok(Endpoint {
            id: id_text,
            name: string(&props, &FRIENDLY_NAME),
            instance: string(&props, &INSTANCE_ID),
            container,
            speakers: form_factor == Some(1),
            headphones: form_factor == Some(3),
            state: state.0,
        })
    }
}

/// Playback endpoints in `states` (DEVICE_STATE_* bits).
pub fn outputs(enumerator: &IMMDeviceEnumerator, states: u32) -> windows::core::Result<Vec<Endpoint>> {
    unsafe {
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE(states))?;
        let mut list = vec![];
        for i in 0..devices.GetCount()?.min(64) {
            // A device removed mid-enumeration fails alone; it must not empty the whole list.
            if let Ok(e) = devices.Item(i).and_then(|device| endpoint(&device)) {
                list.push(e);
            }
        }
        Ok(list)
    }
}

/// The playback device that really plays Windows' default output: the default console endpoint, or for a Sonar
/// virtual output the device Sonar routes it to (the Sonar output itself when Sonar's routing cannot be read).
pub fn effective_default_output(enumerator: &IMMDeviceEnumerator) -> windows::core::Result<Option<IMMDevice>> {
    let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
        Ok(device) => device,
        Err(e) if e.code() == HRESULT::from_win32(native::ERROR_NOT_FOUND) => return Ok(None),
        Err(e) => return Err(e),
    };
    let name = unsafe { device.OpenPropertyStore(STGM_READ).map(|p| string(&p, &FRIENDLY_NAME)) }.unwrap_or_default();
    let Some(channel) = sonar::channel(&name) else {
        return Ok(Some(device));
    };
    let Some(id) = sonar::routed_endpoint(channel) else {
        return Ok(Some(device));
    };
    let wide: Vec<u16> = id.encode_utf16().chain([0]).collect();
    match unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) } {
        Ok(routed) => Ok(Some(routed)),
        Err(e) => {
            log::warn("sonar", format!("routed device {id} not found: 0x{:08X}", e.code().0));
            Ok(Some(device))
        }
    }
}

/// Whether Windows has the pair's stereo output connected; None when it has no such output or it cannot be read.
/// Synchronous; not on the UI thread.
pub fn stereo_output_connected(address: u64) -> Option<bool> {
    // An output Windows dropped altogether is "not present"; one the user disabled in Sound settings is left out.
    const ACTIVE_UNPLUGGED_OR_GONE: u32 = LISTED | 4;
    let run = || -> windows::core::Result<Option<bool>> {
        native::ensure_mta()?;
        Ok(stereo_state(&outputs(&native::create_enumerator()?, ACTIVE_UNPLUGGED_OR_GONE)?, &Pair::of(address)))
    };
    run().ok().flatten()
}

fn stereo_state(list: &[Endpoint], pair: &Pair) -> Option<bool> {
    let mut mine = list.iter().filter(|e| e.headphones && matches(e, pair)).peekable();
    mine.peek()?;
    Some(mine.any(|e| e.state == DEVICE_STATE_ACTIVE.0))
}

/// 1 if the pair plays Windows' default output (directly or through Sonar), 0 if not, <0 HRESULT. Synchronous; not
/// on the UI thread.
pub fn is_default_output(address: u64) -> i32 {
    let run = || -> windows::core::Result<i32> {
        native::ensure_mta()?;
        let Some(device) = effective_default_output(&native::create_enumerator()?)? else {
            return Ok(0);
        };
        let Some(container) = native::endpoint_container(&device)? else {
            return Ok(0);
        };
        Ok((native::find_container_id(address)? == Some(container)) as i32)
    };
    run().unwrap_or_else(|e| e.code().0)
}

// ---- Default device writes ----

trait Routes {
    fn current(&self, role: ERole) -> Option<String>;
    fn select(&mut self, role: ERole, id: &str) -> bool;
}

struct WindowsRoutes<'a>(&'a IMMDeviceEnumerator);

impl Routes for WindowsRoutes<'_> {
    fn current(&self, role: ERole) -> Option<String> {
        unsafe {
            let p = self.0.GetDefaultAudioEndpoint(eRender, role).ok()?.GetId().ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0.cast()));
            s
        }
    }

    fn select(&mut self, role: ERole, id: &str) -> bool {
        let done = set_default(id, role);
        log::info("routes", format!("default output ({}) -> {id}: {}", role.0, if done.is_ok() { "ok" } else { "failed" }));
        done.is_ok()
    }
}

// The undocumented policy interface Windows' own Sound settings use to change the default device.
define_interface!(IPolicyConfig, IPolicyConfig_Vtbl, 0xf8679f50_850a_41cf_9c72_430f290290c8);
#[repr(C)]
pub struct IPolicyConfig_Vtbl {
    base: windows::core::IUnknown_Vtbl,
    preceding: [usize; 10],
    set_default: unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, i32) -> HRESULT,
    visibility: usize,
}

fn set_default(id: &str, role: ERole) -> windows::core::Result<()> {
    unsafe {
        let policy: IPolicyConfig =
            CoCreateInstance(&GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9), None, CLSCTX_ALL)?;
        let name: Vec<u16> = id.encode_utf16().chain([0]).collect();
        (policy.vtable().set_default)(policy.as_raw(), PCWSTR(name.as_ptr()), role.0).ok()
    }
}

// ---- Automatic switching ----

/// The first usable output of `preferred` (in order), else the first with the Speakers form factor.
fn speakers<'a>(outputs: &'a [Endpoint], pair: &Pair, preferred: &[Option<&str>]) -> Option<&'a Endpoint> {
    let eligible = |e: &&Endpoint| is_speaker_target(e, pair);
    preferred
        .iter()
        .flatten()
        .find_map(|id| outputs.iter().filter(eligible).find(|e| e.id == *id))
        .or_else(|| outputs.iter().filter(eligible).find(|e| e.speakers))
}

fn selected_headset<'a>(outputs: &'a [Endpoint], pair: &Pair, current: Option<&str>) -> Option<&'a Endpoint> {
    outputs.iter().find(|e| {
        Some(e.id.as_str()) == current && e.state == DEVICE_STATE_ACTIVE.0 && !is_virtual(e) && matches(e, pair)
    })
}

#[derive(Default)]
struct Router {
    // Role -> the pair's endpoint it was switched away from. Kept while the pair is away.
    previous: HashMap<i32, String>,
    // The speakers it was switched to.
    last: String,
    // Role -> the pair's endpoint last seen as that role's default.
    direct: HashMap<i32, String>,
}

impl Router {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn update(&mut self, ears: [Option<bool>; 2], pair: &Pair, outputs: &[Endpoint], preferred: &[Option<&str>], routes: &mut impl Routes) {
        if ears.contains(&Some(true)) && !self.previous.is_empty() {
            self.previous.retain(|role, id| {
                let role = ERole(*role);
                // The role goes back from any speakers, not only the ones Near picked: Windows moves it between them
                // by itself (an HDMI output that comes back takes it). A mixer or another headset is the user's choice.
                let current = routes.current(role);
                if !outputs.iter().any(|e| Some(e.id.as_str()) == current.as_deref() && is_speaker_target(e, pair)) {
                    return false;
                }
                // The ear report can arrive before Windows finishes activating the output.
                selected_headset(outputs, pair, Some(id)).is_none() || !routes.select(role, id)
            });
            if self.previous.is_empty() {
                self.last.clear();
            }
            return;
        }
        if ears != [Some(false); 2] || !self.previous.is_empty() {
            return;
        }
        let Some(target) = speakers(outputs, pair, preferred) else {
            return;
        };
        for role in [eConsole, eMultimedia] {
            let current = routes.current(role);
            if let Some(headset) = selected_headset(outputs, pair, current.as_deref())
                && routes.select(role, &target.id)
            {
                self.previous.insert(role.0, headset.id.clone());
                self.last = target.id.clone();
            }
        }
    }

    /// A pair selected directly that disconnects hands its roles to the speakers.
    fn disconnected(&mut self, pair: &Pair, outputs: &[Endpoint], preferred: &[Option<&str>], routes: &mut impl Routes) {
        for role in [eConsole, eMultimedia] {
            let key = role.0;
            let source = match routes.current(role) {
                Some(id) => {
                    let Some(physical) = outputs.iter().find(|e| e.id == id && !is_virtual(e) && matches(e, pair)) else {
                        self.direct.remove(&key);
                        continue;
                    };
                    self.direct.insert(key, id.clone());
                    Some(physical)
                }
                None => self.direct.get(&key).and_then(|id| outputs.iter().find(|e| e.id == *id)),
            };
            if source.is_some_and(|e| e.state == DEVICE_STATE_ACTIVE.0) || !self.direct.contains_key(&key) {
                continue;
            }
            if let Some(target) = speakers(outputs, pair, preferred)
                && routes.select(role, &target.id)
            {
                // Windows now takes the speakers for the user's choice and does not go back to the pair by itself.
                if let Some(id) = self.direct.remove(&key) {
                    self.previous.insert(key, id);
                    self.last = target.id.clone();
                }
            }
        }
    }
}

/// The mixer outputs that were Windows' defaults before the pair connected.
#[derive(Default)]
struct ConnectionRoutes(Vec<(i32, String)>);

impl ConnectionRoutes {
    fn capture(pair: &Pair, outputs: &[Endpoint], routes: &impl Routes) -> Self {
        let mut saved = vec![];
        for role in [eConsole, eMultimedia] {
            if let Some(id) = routes.current(role)
                && outputs.iter().any(|e| {
                    e.id == id && e.state == DEVICE_STATE_ACTIVE.0 && !matches(e, pair) && is_virtual(e)
                })
            {
                saved.push((role.0, id));
            }
        }
        Self(saved)
    }

    /// Puts a saved mixer back where Windows switched the role to the pair; a role the user moved elsewhere is
    /// dropped.
    fn restore(&mut self, pair: &Pair, outputs: &[Endpoint], routes: &mut impl Routes) {
        self.0.retain(|(role, saved)| {
            let current = routes.current(ERole(*role));
            if !outputs.iter().any(|e| e.id == *saved && e.state == DEVICE_STATE_ACTIVE.0) {
                return false;
            }
            if current.as_deref().is_none_or(|id| id == saved) {
                return true;
            }
            if outputs.iter().any(|e| Some(e.id.as_str()) == current.as_deref() && !is_virtual(e) && matches(e, pair)) {
                return !routes.select(ERole(*role), saved);
            }
            false
        });
    }
}

fn ears_of(session: &AapSession) -> [Option<bool>; 2] {
    let state = session.state();
    let state = state.ear_source();
    // Over-ear models report one status: both ears follow it, so taking them off switches to the speakers.
    let secondary = if state.is_over_ear() { state.primary_ear() } else { state.secondary_ear() };
    [state.primary_ear(), secondary].map(|ear| match ear {
        Some(EarStatus::InEar) => Some(true),
        Some(EarStatus::OutOfEar | EarStatus::InCase) => Some(false),
        _ => None,
    })
}

// ---- The running component ----

#[derive(Default)]
struct Work {
    pending: bool,
    running: bool,
    disposed: bool,
}

#[derive(Default)]
struct Pass {
    address: u64,
    router: Router,
    saved: ConnectionRoutes,
    // `saved` was captured while no pair was linked, so it is still the mixer to restore for any pair.
    saved_idle: bool,
    linked: bool,
    restore_until: Option<Instant>,
    // The speakers last seen as Windows' default, other than by Near's own switch: where the pair's sound goes back to.
    before: Option<String>,
}

impl Pass {
    fn retarget(&mut self, address: u64) {
        if address == self.address {
            return;
        }
        // The output in use before any pair came stays the target when Near moves to another pair, and so does a
        // mixer default saved while none was linked.
        let before = self.before.take();
        let (saved, saved_idle) =
            if self.saved_idle { (std::mem::take(&mut self.saved), true) } else { (ConnectionRoutes::default(), false) };
        *self = Pass { address, before, saved, saved_idle, ..Pass::default() };
    }
}

/// Runs the routing above on the pair Near shows. Create before `ConnectionManager::start`; dispose on exit.
pub struct AudioRouting {
    me: Weak<AudioRouting>,
    connections: Arc<ConnectionManager>,
    settings: Arc<SettingsStore>,
    work: Mutex<Work>,
    pass: Mutex<Pass>,
    registration: Mutex<Option<(Agile<IMMDeviceEnumerator>, Agile<IMMNotificationClient>)>>,
    subscriptions: Mutex<HashMap<usize, usize>>,
}

impl AudioRouting {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let routing = Arc::new_cyclic(|me: &Weak<AudioRouting>| Self {
            me: me.clone(),
            connections: connections.clone(),
            settings: connections.settings().clone(),
            work: Mutex::new(Work::default()),
            pass: Mutex::new(Pass::default()),
            registration: Mutex::new(None),
            subscriptions: Mutex::new(HashMap::new()),
        });
        let me = routing.me.clone();
        connections.add_attached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_attached(session);
            }
        });
        let me = routing.me.clone();
        connections.add_detached(move |session| {
            if let Some(me) = me.upgrade() {
                if let Some(id) = me.subscriptions.lock().unwrap().remove(&(Arc::as_ptr(session) as usize)) {
                    session.remove_changed(id);
                }
                me.kick();
            }
        });
        let me = routing.me.clone();
        connections.add_link_changed(move |_, _| {
            if let Some(me) = me.upgrade() {
                me.kick();
            }
        });
        match native::create_enumerator() {
            Ok(enumerator) => {
                let client: IMMNotificationClient = Notifications { owner: routing.me.clone() }.into();
                match unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
                    Ok(()) => *routing.registration.lock().unwrap() = Some((Agile(enumerator), Agile(client))),
                    Err(e) => log::warn("routes", format!("device changes not followed: 0x{:08X}", e.code().0)),
                }
            }
            Err(e) => log::warn("routes", format!("device changes not followed: 0x{:08X}", e.code().0)),
        }
        // A first pass at start saves the current mixer default before any connect can replace it.
        routing.kick();
        routing
    }

    /// The setting changed: a switch made while it was on is left as it is.
    pub fn settings_changed(&self) {
        self.kick();
    }

    pub fn dispose(&self) {
        {
            let mut work = self.work.lock().unwrap();
            if work.disposed {
                return;
            }
            work.disposed = true;
        }
        if let Some((enumerator, client)) = self.registration.lock().unwrap().take() {
            let _ = unsafe { enumerator.0.UnregisterEndpointNotificationCallback(&client.0) };
        }
    }

    fn on_attached(&self, session: &Arc<AapSession>) {
        let me = self.me.clone();
        let id = session.add_changed(move |change| {
            if change.0 & DeviceChange::EAR.0 != 0
                && let Some(me) = me.upgrade()
            {
                me.kick();
            }
        });
        self.subscriptions.lock().unwrap().insert(Arc::as_ptr(session) as usize, id);
        self.kick();
    }

    // Any thread: flags a pass and starts the worker if none runs.
    fn kick(&self) {
        {
            let mut work = self.work.lock().unwrap();
            if work.disposed {
                return;
            }
            work.pending = true;
            if work.running {
                return;
            }
            work.running = true;
        }
        let me = self.me.clone();
        std::thread::spawn(move || {
            if let Some(me) = me.upgrade() {
                me.run();
            }
        });
    }

    fn run(&self) {
        std::thread::sleep(COALESCE_DELAY);
        loop {
            {
                let mut work = self.work.lock().unwrap_or_else(|e| e.into_inner());
                if !work.pending || work.disposed {
                    work.running = false;
                    return;
                }
                work.pending = false;
            }
            if let Err(e) = self.pass() {
                log::warn("routes", format!("pass failed: 0x{:08X}", e.code().0));
            }
        }
    }

    fn pass(&self) -> windows::core::Result<()> {
        native::ensure_mta()?;
        let session = self.connections.session();
        let address = session.as_ref().map_or_else(|| self.connections.last_used(), |s| s.address());
        let mut pass = self.pass.lock().unwrap_or_else(|e| e.into_inner());
        pass.retarget(address);
        let enumerator = native::create_enumerator()?;
        let mut routes = WindowsRoutes(&enumerator);
        let pair = Pair::of(address);
        let outputs = outputs(&enumerator, LISTED)?;
        let devices = self.connections.get_devices();
        if address == 0 {
            // No pair used yet: remember the mixer default for the first one that connects.
            if !devices.iter().any(|d| d.link_up) {
                pass.saved = ConnectionRoutes::capture(&pair, &outputs, &routes);
                pass.saved_idle = true;
            }
            return Ok(());
        }
        let linked = devices.iter().any(|d| d.address == address && d.link_up);
        if !linked {
            pass.saved = ConnectionRoutes::capture(&pair, &outputs, &routes);
            pass.saved_idle = !devices.iter().any(|d| d.link_up);
            pass.restore_until = None;
        } else if !pass.linked {
            pass.restore_until = Some(Instant::now() + RESTORE_WINDOW);
        }
        pass.linked = linked;
        // The speakers in use, with the pair away or linked. Speakers Near switched to itself are not taken: picked
        // for want of any, they would stay the ones to go back to.
        if let Some(id) = routes.current(eConsole)
            && (pass.router.previous.is_empty() || id != pass.router.last)
            && outputs.iter().any(|e| e.id == id && is_speaker_target(e, &pair))
        {
            pass.before = Some(id);
        }
        if pass.restore_until.is_some_and(|until| Instant::now() < until) {
            pass.saved.restore(&pair, &outputs, &mut routes);
        } else if pass.restore_until.take().is_some() {
            pass.saved = ConnectionRoutes::default();
            pass.saved_idle = false;
        }
        let ui = self.settings.ui();
        if !ui.speaker_switch {
            pass.router.reset();
            return Ok(());
        }
        // A chosen output, else the one in use before the pair came, else the first with the Speakers form factor.
        let before = pass.before.clone();
        let preferred = [ui.speakers_id.as_deref(), before.as_deref()];
        let preferred = &preferred[..];
        // A pair that went away keeps the roles Near moved to the speakers: they go back when it is worn again.
        if let Some(session) = session.filter(|_| linked) {
            pass.router.update(ears_of(&session), &pair, &outputs, preferred, &mut routes);
        }
        pass.router.disconnected(&pair, &outputs, preferred, &mut routes);
        Ok(())
    }
}

impl Drop for AudioRouting {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[implement(IMMNotificationClient)]
struct Notifications {
    owner: Weak<AudioRouting>,
}

impl Notifications {
    fn kick(&self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.kick();
        }
    }
}

impl IMMNotificationClient_Impl for Notifications_Impl {
    fn OnDeviceStateChanged(&self, _device_id: &PCWSTR, _new_state: DEVICE_STATE) -> windows::core::Result<()> {
        self.kick();
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, _role: ERole, _default_device_id: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender {
            self.kick();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device_id: &PCWSTR, _key: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeRoutes {
        defaults: HashMap<i32, String>,
        writes: Vec<(i32, String)>,
    }

    impl Routes for FakeRoutes {
        fn current(&self, role: ERole) -> Option<String> {
            self.defaults.get(&role.0).cloned()
        }

        fn select(&mut self, role: ERole, id: &str) -> bool {
            self.defaults.insert(role.0, id.into());
            self.writes.push((role.0, id.into()));
            true
        }
    }

    fn fixture() -> (Pair, Vec<Endpoint>, FakeRoutes) {
        let container = GUID::from_u128(1);
        let pair = Pair { address: 1, container: Some(container) };
        let active = DEVICE_STATE_ACTIVE.0;
        let outputs = vec![
            Endpoint {
                id: "sonar".into(),
                name: "SteelSeries Sonar - Gaming (SteelSeries Sonar Virtual Audio Device)".into(),
                speakers: true,
                state: active,
                ..Default::default()
            },
            Endpoint { id: "pods".into(), name: "AirPods".into(), container: Some(container), state: active, ..Default::default() },
            Endpoint { id: "speakers".into(), name: "Speakers".into(), speakers: true, state: active, ..Default::default() },
        ];
        let mut routes = FakeRoutes::default();
        for role in [eConsole, eMultimedia] {
            routes.defaults.insert(role.0, "sonar".into());
        }
        (pair, outputs, routes)
    }

    #[test]
    fn a_mixer_saved_with_no_pair_linked_survives_a_change_of_pair() {
        let (pair, outputs, routes) = fixture();
        let mut pass = Pass::default();
        pass.retarget(1);
        pass.saved = ConnectionRoutes::capture(&pair, &outputs, &routes);
        pass.saved_idle = true;
        pass.retarget(2);
        assert_eq!(pass.saved.0.len(), 2);
        // Saved while another pair was linked: that pair's routes do not carry over.
        pass.saved_idle = false;
        pass.retarget(3);
        assert!(pass.saved.0.is_empty());
    }

    #[test]
    fn sonar_defaults_are_untouched_by_ears_and_disconnection() {
        let (pair, mut outputs, mut routes) = fixture();
        let before = routes.defaults.clone();
        let mut router = Router::default();
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        outputs[1].state = 8;
        router.disconnected(&pair, &outputs, &[], &mut routes);
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.defaults, before);
        assert!(routes.writes.is_empty());
    }

    #[test]
    fn one_worn_earbud_or_an_unknown_sensor_keeps_the_airpods_output() {
        let (pair, outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        for state in [[Some(true), Some(false)], [Some(false), Some(true)], [None, Some(false)], [Some(false), None], [None; 2]] {
            router.update(state, &pair, &outputs, &[], &mut routes);
            assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
            assert!(routes.writes.is_empty());
        }
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        assert_eq!(routes.writes.len(), 1);
    }

    #[test]
    fn direct_airpods_switch_to_physical_speakers_and_restore_only_owned_routes() {
        let (pair, outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        // A mixer is never picked as the speakers.
        router.update([Some(false); 2], &pair, &outputs, &[Some("sonar")], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        assert_eq!(routes.current(eMultimedia).as_deref(), Some("sonar"));
        // The user moved the role meanwhile: it stays.
        routes.defaults.insert(eConsole.0, "sonar".into());
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("sonar"));
        assert_eq!(routes.writes.len(), 1);
    }

    #[test]
    fn an_owned_speaker_route_goes_back_to_the_airpods() {
        let (pair, outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        router.update([Some(true), None], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
        assert_eq!(routes.writes.len(), 2);
    }

    #[test]
    fn the_speaker_route_returns_after_the_airpods_output_becomes_active() {
        let (pair, mut outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);

        outputs[1].state = 8;
        router.update([Some(true), None], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));

        outputs[1].state = DEVICE_STATE_ACTIVE.0;
        router.update([Some(true), None], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
    }

    #[test]
    fn missing_default_after_disconnect_falls_back_only_if_airpods_were_selected() {
        let (pair, mut outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.disconnected(&pair, &outputs, &[], &mut routes);
        assert!(routes.writes.is_empty());
        outputs[1].state = 8;
        routes.defaults.remove(&eConsole.0);
        router.disconnected(&pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        assert_eq!(routes.current(eMultimedia).as_deref(), Some("sonar"));
        assert_eq!(routes.writes.len(), 1);
    }

    #[test]
    fn a_pair_taken_off_and_disconnected_gets_its_role_back_when_worn_again() {
        let (pair, mut outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        // The link drops (AirPods Max in the Smart Case) and comes back; the output is active a little later.
        outputs[1].state = 8;
        router.disconnected(&pair, &outputs, &[], &mut routes);
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        outputs[1].state = DEVICE_STATE_ACTIVE.0;
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
    }

    #[test]
    fn a_pair_that_disconnected_while_selected_gets_its_role_back_when_worn_again() {
        let (pair, mut outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.disconnected(&pair, &outputs, &[], &mut routes);
        outputs[1].state = 8;
        router.disconnected(&pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        outputs[1].state = DEVICE_STATE_ACTIVE.0;
        // Back but not worn: the speakers stay.
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
    }

    #[test]
    fn the_role_goes_back_from_speakers_windows_moved_it_to() {
        let (pair, mut outputs, mut routes) = fixture();
        outputs.push(Endpoint { id: "monitor".into(), name: "Monitor".into(), state: DEVICE_STATE_ACTIVE.0, ..Default::default() });
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("speakers"));
        routes.defaults.insert(eConsole.0, "monitor".into());
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
    }

    #[test]
    fn a_role_the_user_moved_while_the_pair_was_away_stays() {
        let (pair, mut outputs, mut routes) = fixture();
        routes.defaults.insert(eConsole.0, "pods".into());
        let mut router = Router::default();
        router.update([Some(false); 2], &pair, &outputs, &[], &mut routes);
        outputs[1].state = 8;
        routes.defaults.insert(eConsole.0, "sonar".into());
        outputs[1].state = DEVICE_STATE_ACTIVE.0;
        router.update([Some(true); 2], &pair, &outputs, &[], &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("sonar"));
    }

    #[test]
    fn connecting_from_plain_speakers_lets_the_sound_move_to_the_airpods() {
        let (pair, outputs, mut routes) = fixture();
        for role in [eConsole, eMultimedia] {
            routes.defaults.insert(role.0, "speakers".into());
        }
        let mut saved = ConnectionRoutes::capture(&pair, &outputs, &routes);
        routes.defaults.insert(eConsole.0, "pods".into());
        saved.restore(&pair, &outputs, &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("pods"));
        assert!(routes.writes.is_empty());
    }

    #[test]
    fn connection_restores_sonar_only_where_windows_switched_to_the_airpods() {
        let (pair, outputs, mut routes) = fixture();
        let mut saved = ConnectionRoutes::capture(&pair, &outputs, &routes);
        // Not switched yet: nothing to do, the route stays saved for a later switch.
        saved.restore(&pair, &outputs, &mut routes);
        assert!(routes.writes.is_empty());
        routes.defaults.insert(eConsole.0, "pods".into());
        routes.defaults.insert(eMultimedia.0, "speakers".into());
        saved.restore(&pair, &outputs, &mut routes);
        assert_eq!(routes.current(eConsole).as_deref(), Some("sonar"));
        assert_eq!(routes.current(eMultimedia).as_deref(), Some("speakers"));
        assert_eq!(routes.writes, vec![(eConsole.0, "sonar".to_string())]);
    }

    #[test]
    fn a_virtual_output_is_never_taken_for_the_pair() {
        let (pair, outputs, _) = fixture();
        assert!(selected_headset(&outputs, &pair, Some("sonar")).is_none());
        assert!(selected_headset(&outputs, &pair, Some("speakers")).is_none());
        assert_eq!(selected_headset(&outputs, &pair, Some("pods")).unwrap().id, "pods");
        assert!(is_virtual(&outputs[0]));
        assert!(!is_virtual(&outputs[2]));
    }

    #[test]
    fn the_pair_matches_by_container_or_by_address_in_the_instance_id() {
        let pair = Pair { address: 0x1C0E_C2D3_1CAB, container: None };
        let by_instance = Endpoint { instance: r"BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&0001004C_PID&2014\7&1&1C0EC2D31CAB_C00000000".into(), ..Default::default() };
        assert!(matches(&by_instance, &pair));
        assert!(!matches(&Endpoint { instance: r"HDAUDIO\FUNC_01&VEN_10EC".into(), ..Default::default() }, &pair));
        let pair = Pair { address: 2, container: Some(GUID::from_u128(7)) };
        assert!(matches(&Endpoint { container: Some(GUID::from_u128(7)), ..Default::default() }, &pair));
    }

    #[test]
    fn stereo_state_reads_only_the_pairs_headphones_output() {
        let pair = Pair { address: 2, container: Some(GUID::from_u128(7)) };
        let mine = |headphones, state| Endpoint { container: pair.container, headphones, state, ..Default::default() };
        let other = Endpoint { container: Some(GUID::from_u128(8)), headphones: true, state: 1, ..Default::default() };
        assert_eq!(stereo_state(&[mine(true, 8), mine(false, 1), other.clone()], &pair), Some(false));
        assert_eq!(stereo_state(&[mine(true, 1)], &pair), Some(true));
        assert_eq!(stereo_state(&[mine(false, 1), other], &pair), None);
    }
}
