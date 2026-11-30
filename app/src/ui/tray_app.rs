//! Owns the UI: tray icon, main window, nearby popup, notifications and the page protocol.
//! Core events only set dirty flags; one posted `flush` per burst sends the changes from the UI thread.
//! TrayApp lives on the UI thread (`Rc`); handlers of events raised on worker threads touch only `Shared` and post back.
use crate::{
    app_core::{
        aap_session::AapSession,
        audio_routes::AudioRouting,
        connection_manager::{ConnectionManager, IdleReason, KnownDevice, Signal},
        device_state::{Battery, BatteryStatus, DeviceCapabilities, DeviceChange, DeviceState, EarStatus, SessionStatus},
        log, mac, models, native,
        other_headphones::{OtherBattery, OtherHeadphones},
        service_status::{ServiceState, ServiceStatus},
        settings_store::{SettingsStore, UiPrefs},
        startup_registration,
        updater::{self, UpdateInfo, UpdateStatus},
    },
    audio::{
        conversation_ducker::ConversationDucker,
        low_latency_keep_alive::LowLatencyKeepAlive,
        mic_pipeline::{MicPipeline, MicStatus},
        mixer::Mixer,
    },
    nearby::nearby_service::{NearbyOffer, NearbyService, OfferState},
    ui::{
        host_window::HostWindow,
        hotkeys::Hotkeys,
        localization::{Localization, ResolvedLocale},
        main_window::MainWindow,
        native_ui::{self, FormWindowState, Point, WindowProc},
        popup_window::PopupWindow,
        protocol::{JsonWriter, MessageWriter},
        tray_app_commands::ConnectWait,
        tray_app_hotkeys::{NOISE_ORDER, noise_allowed, noise_blocked},
        tray_app_windows::Environment,
        tray_icon_renderer::{self, TrayDevice, TrayGlyph},
        tray_menu,
        windows_theme::{self, AccentRamp},
    },
    ui_thread,
};
use std::{
    any::Any,
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::GetDoubleClickTime, Shell::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) struct Dirty(pub(super) u32);

impl Dirty {
    pub(super) const NONE: Dirty = Dirty(0);
    pub(super) const SESSION: Dirty = Dirty(1 << 0);
    pub(super) const DEVICES: Dirty = Dirty(1 << 1);
    pub(super) const BATTERY: Dirty = Dirty(1 << 2);
    pub(super) const EAR: Dirty = Dirty(1 << 3);
    pub(super) const LISTENING_MODE: Dirty = Dirty(1 << 4);
    pub(super) const SETTINGS: Dirty = Dirty(1 << 5);
    pub(super) const HEART_RATE: Dirty = Dirty(1 << 6);
    pub(super) const STATUS: Dirty = Dirty(1 << 7);
    pub(super) const MIC: Dirty = Dirty(1 << 8);
    pub(super) const OFFERS: Dirty = Dirty(1 << 9);
    pub(super) const HOST_SETTINGS: Dirty = Dirty(1 << 10);
    pub(super) const TOAST: Dirty = Dirty(1 << 11);
    pub(super) const CAPS: Dirty = Dirty(1 << 12);
    pub(super) const CHECKING: Dirty = Dirty(1 << 13);
    pub(super) const MIXER: Dirty = Dirty(1 << 14);

    pub(super) fn any(self, other: Dirty) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOr for Dirty {
    type Output = Dirty;
    fn bitor(self, other: Dirty) -> Dirty {
        Dirty(self.0 | other.0)
    }
}

impl std::ops::BitOrAssign for Dirty {
    fn bitor_assign(&mut self, other: Dirty) {
        self.0 |= other.0;
    }
}

// Main-page messages whose last sent JSON is kept to skip sends that change nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Sent {
    Devices,
    Battery,
    Ear,
    ListeningMode,
    Settings,
    HeartRate,
    Caps,
    Checking,
    Mic,
}

const SENT_COUNT: usize = 9;

struct ToastRequest {
    id: String,
    device: u64,
    code: Option<String>,
}

const LOW_BATTERY_PERCENT: u8 = 10;
// How long the service must be down without a break before the B1 toast.
const SERVICE_DOWN_TOAST_MS: u32 = 10_000;
const UPDATE_FIRST_CHECK: Duration = Duration::from_secs(60);
const UPDATE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const UPDATE_JITTER_S: u32 = 2 * 60 * 60;
// Windows offers to force-close an app that still runs its session-end handling after about 5 s.
const END_SESSION_LIMIT: Duration = Duration::from_secs(3);
const AUDIO_RESTART_EXIT_LIMIT: Duration = Duration::from_secs(6);
const UPDATE_POLL: Duration = Duration::from_secs(60 * 60);
const MIDDLE_DOT: char = '\u{B7}';
const PART_LABELS: [&str; 4] = ["battery.left", "battery.right", "battery.case", "battery.max"];

/// What event handlers on worker threads may touch: dirty flags, queued toasts and the user connects' waits.
pub(super) struct Shared {
    dirty: AtomicU32,
    // Toasts raised together (e.g. on attach) are all shown, in order.
    toasts: Mutex<VecDeque<ToastRequest>>,
    host_settings_dirty: Mutex<HashSet<u64>>,
    pub(super) low_latency_failures: AtomicI32,
    last_attached: AtomicU64,
    mic_seen: Mutex<MicStatus>,
    // Link-up and attach waits of user connects, completed from core threads.
    pub(super) link_waits: Mutex<HashMap<u64, Arc<ConnectWait>>>,
    // Changed handler id per attached session (by pointer), removed on detach.
    changed_ids: Mutex<HashMap<usize, usize>>,
}

impl Shared {
    // ---- Any thread: record what changed, post one flush per burst ----

    pub(super) fn mark_dirty(&self, dirty: Dirty) {
        if self.dirty.fetch_or(dirty.0, Ordering::SeqCst) == 0 {
            post_app(|app| app.flush());
        }
    }

    pub(super) fn queue_toast(&self, id: &str, device: u64, code: Option<&str>) {
        let code_tag = code.map(|c| format!(" code={c}")).unwrap_or_default();
        log::info("ui", format!("toast queued: {id} device={}{code_tag}", mac::format(device)));
        self.toasts.lock().unwrap().push_back(ToastRequest {
            id: id.to_string(),
            device,
            code: code.map(str::to_string),
        });
        self.mark_dirty(Dirty::TOAST);
    }

    fn on_attached(self: &Arc<Self>, session: &Arc<AapSession>) {
        let shared = self.clone();
        let id = session.add_changed(move |change| shared.on_session_changed(change));
        self.changed_ids.lock().unwrap().insert(Arc::as_ptr(session) as usize, id);
        self.last_attached.store(session.address(), Ordering::SeqCst);
        if let Some(wait) = self.link_waits.lock().unwrap().get(&session.address())
            && wait.complete_attach()
        {
            log::info("ui", format!("attached {}: user connect wait completed", mac::format(session.address())));
        }
        self.mark_dirty(Dirty::SESSION);
    }

    fn on_detached(&self, session: &Arc<AapSession>) {
        if let Some(id) = self.changed_ids.lock().unwrap().remove(&(Arc::as_ptr(session) as usize)) {
            session.remove_changed(id);
        }
        self.mark_dirty(Dirty::SESSION);
    }

    fn on_session_changed(&self, change: DeviceChange) {
        let mut dirty = Dirty::NONE;
        let has = |flag: DeviceChange| change.intersects(flag);
        // Shown pod-saved values depend on "checking", so they are resent whenever it may end.
        if has(DeviceChange::CONNECTION) {
            dirty |= Dirty::STATUS | Dirty::LISTENING_MODE | Dirty::SETTINGS;
        }
        if has(DeviceChange::IDENTITY) {
            dirty |= Dirty::DEVICES;
        }
        if has(DeviceChange::BATTERY) {
            dirty |= Dirty::BATTERY;
        }
        if has(DeviceChange::EAR) {
            dirty |= Dirty::EAR;
        }
        if has(DeviceChange::LISTENING_MODE) {
            dirty |= Dirty::LISTENING_MODE;
        }
        if has(DeviceChange::SETTINGS) {
            dirty |= Dirty::SETTINGS;
        }
        if has(DeviceChange::HEART_RATE) {
            dirty |= Dirty::HEART_RATE;
        }
        if has(DeviceChange::CAPABILITIES) {
            dirty |= Dirty::CAPS;
        }
        if has(DeviceChange::INITIAL_REPORT) {
            dirty |= Dirty::CHECKING | Dirty::LISTENING_MODE | Dirty::SETTINGS;
        }
        if has(DeviceChange::STEM_MODES) {
            dirty |= Dirty::DEVICES;
        }
        if dirty != Dirty::NONE {
            self.mark_dirty(dirty);
        }
    }

    // CM notification thread. A link coming up ends a user connect's wait; a drop is only a status change.
    fn on_link_changed(&self, address: u64, up: bool) {
        if up
            && let Some(wait) = self.link_waits.lock().unwrap().get(&address)
            && wait.complete_link()
        {
            log::info("ui", format!("link up {}: user connect link wait completed", mac::format(address)));
        }
        self.mark_dirty(Dirty::DEVICES);
    }

    fn on_host_settings_changed(&self, address: u64) {
        self.host_settings_dirty.lock().unwrap().insert(address);
        // The Mixer shows a pair's Hands-Free mic only while its Hands-Free is enabled.
        self.mark_dirty(Dirty::HOST_SETTINGS | Dirty::MIXER);
    }

    // Under MicPipeline's lock. Entering Problem while an app captures shows a toast with the fault code.
    fn on_mic_status(&self, mic: &MicPipeline, status: MicStatus) {
        let mut seen = self.mic_seen.lock().unwrap();
        if status == MicStatus::Problem && *seen != MicStatus::Problem && mic.capturing() {
            self.queue_toast("micFailed", 0, mic.fault_code().as_deref());
        }
        *seen = status;
        self.mark_dirty(Dirty::MIC);
    }

    // Raised on the thread that applied the setting: on attach or inside set_host_settings_async.
    fn on_low_latency_failed(&self) {
        self.low_latency_failures.fetch_add(1, Ordering::SeqCst);
        self.queue_toast("lowLatencyFailed", self.last_attached.load(Ordering::SeqCst), None);
    }
}

// Continues a UI-thread request with the result its worker sent back.
type Pending = Box<dyn FnOnce(Box<dyn Any + Send>)>;

thread_local! {
    // The one TrayApp, for UI-thread callbacks (posts, timers, window procedures) that cannot hold an Rc themselves.
    static APP: RefCell<Weak<TrayApp>> = const { RefCell::new(Weak::new()) };
    static PENDING: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
    static NEXT_PENDING: Cell<u64> = const { Cell::new(0) };
}

/// Runs `f` with the TrayApp, if it still exists. UI thread only.
pub(super) fn with_app(f: impl FnOnce(&Rc<TrayApp>)) {
    let app = APP.with(|a| a.borrow().upgrade());
    if let Some(app) = app {
        f(&app);
    }
}

/// From any thread: runs `f` with the TrayApp on the UI thread.
pub(super) fn post_app(f: impl FnOnce(&Rc<TrayApp>) + Send + 'static) {
    ui_thread::post(move || with_app(f));
}

/// From the UI thread: `work` runs on a new thread, then `then` gets its result back on the
/// UI thread. `then` may hold UI-thread state (it never leaves the UI thread). UI thread only.
pub(super) fn off_ui<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, then: impl FnOnce(T) + 'static) {
    let id = park(Box::new(move |value: Box<dyn Any + Send>| then(*value.downcast::<T>().unwrap())));
    std::thread::spawn(move || {
        let value: Box<dyn Any + Send> = Box::new(work());
        ui_thread::post(move || resume(id, value));
    });
}

/// From the UI thread itself: runs `f` after the messages already queued. UI thread only.
pub(super) fn defer(f: impl FnOnce() + 'static) {
    let id = park(Box::new(move |_| f()));
    ui_thread::post(move || resume(id, Box::new(())));
}

// Keeps a UI-thread continuation until a posted message resumes it, since only Send closures can be posted.
fn park(then: Box<dyn FnOnce(Box<dyn Any + Send>)>) -> u64 {
    let id = NEXT_PENDING.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    PENDING.with(|p| p.borrow_mut().insert(id, then));
    id
}

fn resume(id: u64, value: Box<dyn Any + Send>) {
    if let Some(then) = PENDING.with(|p| p.borrow_mut().remove(&id)) {
        then(value);
    }
}

/// A System.Windows.Forms.Timer: ticks on the UI thread every `interval` ms between `start` and `stop`.
#[derive(Default)]
pub(super) struct UiTimer(Cell<Option<usize>>);

impl UiTimer {
    /// (Re)starts with `interval`; each tick runs `tick` with the TrayApp.
    pub(super) fn start(&self, interval_ms: u32, tick: fn(&Rc<TrayApp>)) {
        self.stop();
        self.0.set(Some(ui_thread::set_timer(interval_ms, move || with_app(tick))));
    }

    pub(super) fn stop(&self) {
        if let Some(id) = self.0.take() {
            ui_thread::kill_timer(id);
        }
    }

    pub(super) fn is_running(&self) -> bool {
        self.0.get().is_some()
    }
}

const WM_TRAY: u32 = WM_APP + 0x100;
// NIN_SELECT | NINF_KEY.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TrayEvent {
    /// A click.
    Select,
    /// Enter or Space on the focused icon.
    KeySelect,
    /// Right click, Shift+F10 or the menu key.
    Menu,
}

/// A Shell_NotifyIconW icon (version 4 events) owned by a hidden window that gets its clicks and keys and re-adds the
/// icon when Explorer restarts.
pub(super) struct NotifyIcon {
    window: Rc<TrayWindow>,
}

struct TrayWindow {
    hwnd: Cell<HWND>,
    data: RefCell<NOTIFYICONDATAW>,
    visible: Cell<bool>,
    text: RefCell<String>,
    taskbar_created: u32,
    // The second click of a double click is not a new toggle.
    last_select: Cell<Option<Instant>>,
}

impl NotifyIcon {
    fn new() -> windows::core::Result<Self> {
        let window = Rc::new(TrayWindow {
            hwnd: Cell::new(HWND::default()),
            data: RefCell::new(NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                uID: 1,
                // Version 4 shows the standard tooltip only with NIF_SHOWTIP.
                uFlags: NIF_MESSAGE | NIF_SHOWTIP,
                uCallbackMessage: WM_TRAY,
                ..Default::default()
            }),
            visible: Cell::new(false),
            text: RefCell::new(String::new()),
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            last_select: Cell::new(None),
        });
        let handler: Weak<dyn WindowProc> = Rc::downgrade(&window) as _;
        let hwnd = native_ui::create_window(
            w!("Near.TrayIcon"),
            native_ui::WS_EX_TOOL_WINDOW,
            native_ui::WS_POPUP,
            "Near",
            native_ui::Rectangle::default(),
            handler,
        )?;
        window.hwnd.set(hwnd);
        window.data.borrow_mut().hWnd = hwnd;
        Ok(Self { window })
    }

    fn set_icon(&self, icon: HICON) {
        {
            let mut data = self.window.data.borrow_mut();
            data.hIcon = icon;
            data.uFlags |= NIF_ICON;
        }
        self.window.update(NIM_MODIFY);
    }

    fn text(&self) -> String {
        self.window.text.borrow().clone()
    }

    fn set_text(&self, text: &str) {
        {
            let mut data = self.window.data.borrow_mut();
            data.szTip.fill(0);
            for (i, c) in text.encode_utf16().take(127).enumerate() {
                data.szTip[i] = c;
            }
            data.uFlags |= NIF_TIP;
        }
        *self.window.text.borrow_mut() = text.to_string();
        self.window.update(NIM_MODIFY);
    }

    fn set_visible(&self, visible: bool) {
        if visible == self.window.visible.get() {
            return;
        }
        if visible {
            self.window.visible.set(true);
            self.window.update(NIM_ADD);
        } else {
            self.window.update(NIM_DELETE);
            self.window.visible.set(false);
        }
    }

    pub(super) fn show_balloon_tip(&self, timeout_ms: u32, title: &str, text: &str) {
        if !self.window.visible.get() {
            return;
        }
        let mut data = *self.window.data.borrow();
        data.uFlags |= NIF_INFO;
        data.Anonymous.uTimeout = timeout_ms;
        data.dwInfoFlags = NIIF_NONE;
        for (i, c) in text.encode_utf16().take(255).enumerate() {
            data.szInfo[i] = c;
        }
        for (i, c) in title.encode_utf16().take(63).enumerate() {
            data.szInfoTitle[i] = c;
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    fn dispose(&self) {
        self.set_visible(false);
        unsafe {
            let _ = DestroyWindow(self.window.hwnd.get());
        }
    }
}

impl TrayWindow {
    fn update(&self, message: NOTIFY_ICON_MESSAGE) {
        if self.visible.get() {
            let mut data = *self.data.borrow();
            unsafe {
                if Shell_NotifyIconW(message, &data).as_bool() && message == NIM_ADD {
                    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                    let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
                }
            }
        }
    }
}

impl WindowProc for TrayWindow {
    fn wnd_proc(&self, _hwnd: HWND, msg: u32, _wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if msg == WM_TRAY {
            // Version 4: the event is in the low word.
            let event = match lparam.0 as u32 & 0xFFFF {
                NIN_SELECT => {
                    let double = unsafe { GetDoubleClickTime() };
                    let now = Instant::now();
                    let repeat = self.last_select.replace(Some(now)).is_some_and(|at| now - at < Duration::from_millis(double.into()));
                    (!repeat).then_some(TrayEvent::Select)
                }
                NIN_KEYSELECT => Some(TrayEvent::KeySelect),
                WM_CONTEXTMENU => Some(TrayEvent::Menu),
                _ => None,
            };
            if let Some(event) = event {
                with_app(|app| app.on_tray_click(event));
            }
            return Some(LRESULT(0));
        }
        if msg == self.taskbar_created {
            // Explorer restarted: its tray forgot the icon.
            self.update(NIM_ADD);
        }
        None
    }
}

pub struct TrayApp {
    pub(super) shared: Arc<Shared>,
    pub(super) settings: Arc<SettingsStore>,
    pub(super) connections: Arc<ConnectionManager>,
    pub(super) nearby: Arc<NearbyService>,
    pub(super) mic: Arc<MicPipeline>,
    pub(super) ducker: Arc<ConversationDucker>,
    pub(super) mixer: Arc<Mixer>,
    pub(super) locales: Localization,
    pub(super) host: Rc<HostWindow>,
    pub(super) tray: NotifyIcon,
    pub(super) writer: RefCell<MessageWriter>,
    pub(super) last_sent: RefCell<[Option<String>; SENT_COUNT]>,
    pub(super) low_notified: RefCell<[bool; 4]>,
    pub(super) offer_by_address: RefCell<HashMap<u64, NearbyOffer>>,
    pub(super) service: Arc<ServiceStatus>,
    pub(super) service_down_timer: UiTimer,
    pub(super) update: RefCell<UpdateInfo>,
    pub(super) routing: Arc<AudioRouting>,
    pub(super) other: Arc<OtherHeadphones>,
    pub(super) other_low_notified: RefCell<[bool; 3]>,
    // No Bluetooth adapter is connected over USB (B3): the window shows only that.
    pub(super) adapter_unsupported: Cell<bool>,
    // The service starts only after the Windows restart usbip-win2 needs: the window asks for it.
    pub(super) restart_pending: Cell<bool>,

    pub(super) prefs: RefCell<UiPrefs>,
    pub(super) locale: RefCell<ResolvedLocale>,
    pub(super) light_taskbar: Cell<bool>,
    pub(super) apps_light: Cell<bool>,
    pub(super) accent: RefCell<Option<AccentRamp>>,
    pub(super) tray_dpi: Cell<u32>,

    // settings.json could not be loaded: the S1 toast waits for the first page init.
    pub(super) settings_reset_pending: Cell<bool>,

    // UI-thread state, refreshed by flush.
    pub(super) session: RefCell<Option<Arc<AapSession>>>,
    pub(super) session_status: Cell<SessionStatus>,
    pub(super) devices: RefCell<Vec<KnownDevice>>,
    pub(super) offers: RefCell<Vec<NearbyOffer>>,
    pub(super) mic_status: Cell<MicStatus>,
    pub(super) glyph: Cell<Option<TrayGlyph>>,
    pub(super) tray_icon: Cell<HICON>,
    pub(super) exiting: Cell<bool>,
    audio_restart: RefCell<Option<Signal>>,
    // Last device/conn summary written to the log (UI thread).
    pub(super) conn_logged: RefCell<String>,

    // ---- TrayApp.Commands ----
    // User-initiated connects in progress, their cancel sources and cancel requests.
    pub(super) connecting: RefCell<HashSet<u64>>,
    pub(super) connect_cancels: RefCell<HashMap<u64, Arc<ConnectWait>>>,
    pub(super) cancelled: RefCell<HashSet<u64>>,
    pub(super) hands_free_applying: RefCell<HashMap<u64, i32>>,
    // Last micStage message per slot, replayed when the hidden main page shows again.
    pub(super) mic_stages: RefCell<[Option<String>; 2]>,

    // ---- TrayApp.Hotkeys ----
    pub(super) osd_timer: UiTimer,
    pub(super) hotkeys: Hotkeys,
    pub(super) osd: RefCell<Option<Rc<PopupWindow>>>,
    pub(super) osd_shown: Cell<bool>,
    pub(super) osd_suspend_pending: Cell<bool>,
    // (width, height) in DIPs; (0, 0) = none reported.
    pub(super) osd_size: Cell<(i32, i32)>,
    // Monitor the notification shows on, kept while it stays up so new content doesn't move it.
    pub(super) osd_anchor: Cell<Option<Point>>,
    // Last notification sent, posted again if the page loads after it; its number tells a stale "osdHidden" apart.
    pub(super) osd_message: RefCell<Option<String>>,
    pub(super) osd_seq: Cell<i32>,
    // Mode the attached pair had before its current one, for a second press of a mode's hotkey.
    pub(super) modes_session: RefCell<Option<Arc<AapSession>>>,
    pub(super) noise_last: Cell<Option<crate::app_core::device_state::ListeningMode>>,
    pub(super) noise_previous: Cell<Option<crate::app_core::device_state::ListeningMode>>,
    pub(super) mic_last: Cell<Option<crate::app_core::settings_store::MicMode>>,
    pub(super) mic_previous: Cell<Option<crate::app_core::settings_store::MicMode>>,
    pub(super) mic_mute: Arc<crate::ui::mic_mute::MicMute>,
    // Last requested mute while a hotkey set is in flight, plus queued presses in FIFO order.
    pub(super) mic_mute_target: Cell<Option<bool>>,
    pub(super) mic_mute_queue: RefCell<VecDeque<Box<dyn FnOnce()>>>,
    // Active mic test phase ("recording" or "playing"), replayed on refresh so a hidden page resets.
    pub(super) mic_test_phase: Cell<Option<&'static str>>,

    // ---- TrayApp.Windows ----
    pub(super) app_icon: HICON,
    pub(super) hide_timer: UiTimer,
    pub(super) popup_timer: UiTimer,
    // A hidden popup shows a new offer only once it has lasted POPUP_HOLD_MS (`popup_held`).
    pub(super) popup_hold_timer: UiTimer,
    pub(super) popup_held: Cell<bool>,
    pub(super) environment: RefCell<Option<Environment>>,
    pub(super) main: RefCell<Option<Rc<MainWindow>>>,
    pub(super) main_shown: Cell<bool>,
    pub(super) suspend_pending: Cell<bool>,
    // The main page got its init: a re-show sends only what can change while hidden.
    pub(super) main_init_sent: Cell<bool>,
    pub(super) main_position: Cell<Option<Point>>,
    pub(super) popup: RefCell<Option<Rc<PopupWindow>>>,
    pub(super) popup_shown: Cell<bool>,
    pub(super) popup_height: Cell<f64>,
    // No offers: the popup is hidden and kept for the next case open (see park_popup).
    pub(super) popup_parked: Cell<bool>,
    pub(super) popup_suspend_pending: Cell<bool>,
    // The popup opens on its own, so its WebView2 failure balloon shows once per run.
    pub(super) popup_failure_shown: Cell<bool>,
}

impl TrayApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        settings: Arc<SettingsStore>,
        connections: Arc<ConnectionManager>,
        nearby: Arc<NearbyService>,
        mic: Arc<MicPipeline>,
        keep_alive: Arc<LowLatencyKeepAlive>,
        ducker: Arc<ConversationDucker>,
        mixer: Arc<Mixer>,
        routing: Arc<AudioRouting>,
        other: Arc<OtherHeadphones>,
        locales: Localization,
        start_hidden: bool,
    ) -> Rc<TrayApp> {
        let prefs = settings.ui();
        let locale = locales.resolve(&prefs.language);
        log::info(
            "ui",
            format!("start: hidden={start_hidden}, language={} -> {}, theme={}", prefs.language, locale.code, prefs.theme),
        );
        let host = Rc::new(
            HostWindow::new(
                Box::new(|| with_app(|app| app.on_colors_changed())),
                Box::new(|| with_app(|app| app.on_display_changed())),
                Box::new(|id| with_app(|app| app.on_hot_key(id))),
                Box::new(|| with_app(|app| app.end_session())),
            )
            .expect("host window"),
        );
        let mic_status = mic.status();
        let shared = Arc::new(Shared {
            dirty: AtomicU32::new(0),
            toasts: Mutex::new(VecDeque::new()),
            host_settings_dirty: Mutex::new(HashSet::new()),
            low_latency_failures: AtomicI32::new(0),
            last_attached: AtomicU64::new(0),
            mic_seen: Mutex::new(mic_status),
            link_waits: Mutex::new(HashMap::new()),
            changed_ids: Mutex::new(HashMap::new()),
        });
        let app = Rc::new(TrayApp {
            shared: shared.clone(),
            settings: settings.clone(),
            connections: connections.clone(),
            nearby: nearby.clone(),
            mic: mic.clone(),
            ducker,
            mixer: mixer.clone(),
            locales,
            hotkeys: Hotkeys::new(host.clone()),
            host,
            tray: NotifyIcon::new().expect("tray icon window"),
            writer: RefCell::new(MessageWriter::new()),
            last_sent: RefCell::new(Default::default()),
            low_notified: RefCell::new([false; 4]),
            offer_by_address: RefCell::new(HashMap::new()),
            service: ServiceStatus::new(),
            service_down_timer: UiTimer::default(),
            update: RefCell::new(UpdateInfo::default()),
            routing,
            other: other.clone(),
            other_low_notified: RefCell::new([false; 3]),
            adapter_unsupported: Cell::new(false),
            restart_pending: Cell::new(false),
            locale: RefCell::new(locale),
            light_taskbar: Cell::new(windows_theme::taskbar_uses_light()),
            apps_light: Cell::new(windows_theme::apps_use_light()),
            accent: RefCell::new(windows_theme::read_accent()),
            tray_dpi: Cell::new(native_ui::primary_monitor().1),
            settings_reset_pending: Cell::new(settings.load_failed()),
            prefs: RefCell::new(prefs),
            session: RefCell::new(None),
            session_status: Cell::new(SessionStatus::Initializing),
            devices: RefCell::new(Vec::new()),
            offers: RefCell::new(Vec::new()),
            mic_status: Cell::new(mic_status),
            glyph: Cell::new(None),
            tray_icon: Cell::new(HICON::default()),
            exiting: Cell::new(false),
            audio_restart: RefCell::new(None),
            conn_logged: RefCell::new(String::new()),
            connecting: RefCell::new(HashSet::new()),
            connect_cancels: RefCell::new(HashMap::new()),
            cancelled: RefCell::new(HashSet::new()),
            hands_free_applying: RefCell::new(HashMap::new()),
            mic_stages: RefCell::new([None, None]),
            osd_timer: UiTimer::default(),
            osd: RefCell::new(None),
            osd_shown: Cell::new(false),
            osd_suspend_pending: Cell::new(false),
            osd_size: Cell::new((0, 0)),
            osd_anchor: Cell::new(None),
            osd_message: RefCell::new(None),
            osd_seq: Cell::new(0),
            modes_session: RefCell::new(None),
            noise_last: Cell::new(None),
            noise_previous: Cell::new(None),
            mic_last: Cell::new(None),
            mic_previous: Cell::new(None),
            mic_mute: {
                let shared = shared.clone();
                crate::ui::mic_mute::MicMute::new(Box::new(move |_| shared.mark_dirty(Dirty::MIC)))
            },
            mic_mute_target: Cell::new(None),
            mic_mute_queue: RefCell::new(VecDeque::new()),
            mic_test_phase: Cell::new(None),
            app_icon: unsafe {
                // Icon.ExtractAssociatedIcon(ProcessPath): the exe's icon resource 1 (build.rs).
                LoadIconW(GetModuleHandleW(None).ok().map(Into::into), PCWSTR(1 as _)).unwrap_or_default()
            },
            hide_timer: UiTimer::default(),
            popup_timer: UiTimer::default(),
            popup_hold_timer: UiTimer::default(),
            popup_held: Cell::new(false),
            environment: RefCell::new(None),
            main: RefCell::new(None),
            main_shown: Cell::new(false),
            suspend_pending: Cell::new(false),
            main_init_sent: Cell::new(false),
            main_position: Cell::new(None),
            popup: RefCell::new(None),
            popup_shown: Cell::new(false),
            popup_height: Cell::new(0.),
            popup_parked: Cell::new(false),
            popup_suspend_pending: Cell::new(false),
            popup_failure_shown: Cell::new(false),
        });
        APP.with(|a| *a.borrow_mut() = Rc::downgrade(&app));
        app.start_hotkeys();

        let s = shared.clone();
        connections.add_attached(move |session| s.on_attached(session));
        let s = shared.clone();
        connections.add_detached(move |session| s.on_detached(session));
        let s = shared.clone();
        connections.add_devices_changed(move || s.mark_dirty(Dirty::DEVICES));
        let s = shared.clone();
        connections.add_link_changed(move |address, up| s.on_link_changed(address, up));
        let s = shared.clone();
        connections.add_hands_free_failed(move |address, _| s.queue_toast("handsFreeFailed", address, None));
        connections.add_hands_free_changing(move |address, applying| {
            post_app(move |app| app.set_hands_free_applying(address, applying))
        });
        let service = app.service.clone();
        connections.add_hd_voice_changed(move |address, on| service.set_hd_voice(address, on));
        let s = shared.clone();
        settings.add_host_settings_changed(move |address, _| s.on_host_settings_changed(address));
        let s = shared.clone();
        let status_mic = mic.clone();
        mic.add_status_changed(Box::new(move |status| s.on_mic_status(&status_mic, status)));
        mic.add_stage_changed(Box::new(move |address, slot, id, load, code| {
            // Under MicPipeline's lock; applied on the UI thread in the same order.
            post_app(move |app| app.apply_mic_stage(address, slot, id, load, code))
        }));
        let s = shared.clone();
        mic.add_stage_stopped(Box::new(move |address| s.queue_toast("micModeStopped", address, Some("M3"))));
        mic.add_model_too_slow(Box::new(move |_, id| post_app(move |app| app.step_down_mic_model(id))));
        let s = shared.clone();
        keep_alive.add_failed(Box::new(move || s.on_low_latency_failed()));
        let s = shared.clone();
        mixer.add_changed(Box::new(move || s.mark_dirty(Dirty::MIXER)));
        let s = shared.clone();
        nearby.add_offers_changed(Box::new(move || s.mark_dirty(Dirty::OFFERS)));
        let s = shared.clone();
        nearby.add_nearby_changed(Box::new(move || s.mark_dirty(Dirty::DEVICES)));
        crate::add_activation_requested(Box::new(|| post_app(|app| app.show_main())));
        crate::add_quit_requested(Box::new(|| post_app(|app| app.exit())));
        app.service.set_changed(move |state| post_app(move |app| app.on_service_state(state)));
        other.add_changed(move || post_app(|app| app.on_other_headphones()));
        // A first check shortly after start, then daily, so the update note shows without a visit to Settings.
        std::thread::spawn(|| {
            std::thread::sleep(UPDATE_FIRST_CHECK);
            loop {
                post_app(|app| app.check_update(false));
                // By the wall clock, since a sleep's timeout leaves out the time the PC slept. The jitter spreads the
                // checks of PCs that started together.
                let jitter = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos()) % UPDATE_JITTER_S;
                let due = SystemTime::now() + UPDATE_INTERVAL + Duration::from_secs(jitter.into());
                while SystemTime::now() < due {
                    std::thread::sleep(UPDATE_POLL);
                }
            }
        });

        *app.devices.borrow_mut() = connections.get_devices();
        app.update_tray();
        app.tray.set_visible(true);
        if !start_hidden {
            app.show_main();
        }
        app.service.start();
        app
    }

    pub(super) fn main_live(&self) -> bool {
        self.main_shown.get() && self.main.borrow().as_ref().is_some_and(|m| m.pane().ready())
    }

    pub(super) fn mark_dirty(&self, dirty: Dirty) {
        self.shared.mark_dirty(dirty);
    }

    pub(super) fn queue_toast(&self, id: &str, device: u64, code: Option<&str>) {
        self.shared.queue_toast(id, device, code);
    }

    // ---- UI thread ----

    // Service state changes in order; NotRunning toasts only once it has lasted SERVICE_DOWN_TOAST_MS.
    fn on_service_state(self: &Rc<Self>, state: ServiceState) {
        if self.exiting.get() {
            return;
        }
        self.service_down_timer.stop();
        let unsupported = state == ServiceState::Unsupported && self.service.detail() == "not-usb";
        if unsupported != self.adapter_unsupported.get() {
            self.adapter_unsupported.set(unsupported);
            self.send_adapter();
            self.mark_dirty(Dirty::OFFERS);
        }
        // The service clears the flag when it starts, before its pipe opens.
        // Or usbip-win2's driver loads only after a restart (service detail usbip-restart).
        let restart_pending = ServiceStatus::waits_for_restart() || self.service.needs_restart();
        if restart_pending != self.restart_pending.get() {
            self.restart_pending.set(restart_pending);
            self.send_restart();
        }
        match state {
            ServiceState::Native => self.queue_toast("bluetoothNative", 0, Some("B2")),
            // A broken install: reinstalling brings usbip-win2 back.
            ServiceState::Unsupported if self.service.detail() == "usbip-missing" => {
                self.queue_toast("serviceDown", 0, Some("B1"))
            }
            ServiceState::NotRunning => self.service_down_timer.start(SERVICE_DOWN_TOAST_MS, |app| app.on_service_down_timer()),
            _ => {}
        }
    }

    /// Asks GitHub for the latest release off the UI thread; the result shows on the pages.
    /// `manual`: the user asked, so a failure is told; automatic checks fail silently.
    pub(super) fn check_update(self: &Rc<Self>, manual: bool) {
        // Also not while an update downloads: the check would reset its status.
        if self.exiting.get() || self.update.borrow().status != UpdateStatus::Idle {
            return;
        }
        self.update.borrow_mut().status = UpdateStatus::Checking;
        self.send_update();
        let app = self.clone();
        off_ui(updater::check, move |result| {
            let mut update = app.update.borrow_mut();
            update.status = UpdateStatus::Idle;
            match result {
                Ok(release) => {
                    log::info("update", format!("latest: {}", release.as_ref().map_or("this version", |r| r.version.as_str())));
                    update.checked = true;
                    update.error.clear();
                    (update.available, update.notes_url) =
                        release.as_ref().map(|r| (r.version.clone(), r.url.clone())).unwrap_or_default();
                    update.release = release;
                }
                Err(e) => {
                    log::warn("update", format!("check failed: {e}"));
                    update.error = e;
                }
            }
            let failed = !update.error.is_empty();
            drop(update);
            if manual && failed {
                app.queue_toast("updateCheckFailed", 0, Some("U2"));
            }
            app.send_update();
        });
    }

    fn on_service_down_timer(&self) {
        self.service_down_timer.stop();
        // After a first install the service waits for the restart usbip-win2 needs: not an error.
        if ServiceStatus::waits_for_restart() {
            self.queue_toast("restartToFinish", 0, None);
            return;
        }
        self.queue_toast("serviceDown", 0, Some("B1"));
    }

    fn flush(self: &Rc<Self>) {
        let mut dirty = Dirty(self.shared.dirty.swap(0, Ordering::SeqCst));
        if self.exiting.get() {
            return;
        }
        // Shown, not attached: an automatic re-attach after no initial report keeps showing the closed session.
        let session = self.connections.shown_session();
        let previous = self.session.borrow().clone();
        if !same_session(&session, &previous) {
            let name = |s: &Option<Arc<AapSession>>| s.as_ref().map_or("none".to_string(), |s| mac::format(s.address()));
            log::info("ui", format!("session {} -> {}", name(&previous), name(&session)));
            *self.session.borrow_mut() = session.clone();
            self.session_status.set(SessionStatus::Initializing);
            // An automatic re-attach of the same pair keeps the low-battery state: no repeated toast.
            if !session.as_ref().is_some_and(|s| s.state().is_carry_over()) {
                *self.low_notified.borrow_mut() = [false; 4];
            }
            dirty |= Dirty::SESSION | Dirty::DEVICES | Dirty::STATUS;
        }
        if dirty.any(Dirty::OFFERS) {
            // No nearby offers while the adapter cannot be used.
            let offers = if self.adapter_unsupported.get() { Vec::new() } else { self.nearby.offers().to_vec() };
            let mut by_address = self.offer_by_address.borrow_mut();
            by_address.clear();
            for offer in &offers {
                by_address.insert(offer.address, offer.clone());
            }
            *self.offers.borrow_mut() = offers;
            dirty |= Dirty::DEVICES;
        }
        if dirty.any(Dirty::DEVICES) {
            *self.devices.borrow_mut() = self.connections.get_devices();
        }
        if dirty.any(Dirty::MIC) {
            self.mic_status.set(self.mic.status());
        }
        self.track_modes(session.as_ref());
        if let Some(session) = &session {
            let state = session.state();
            if dirty.any(Dirty::STATUS) {
                let status = state.status();
                if status != self.session_status.get() {
                    log::info("ui", format!("session status {:?} -> {status:?}", self.session_status.get()));
                }
                if status == SessionStatus::NoResponse && self.session_status.get() != SessionStatus::NoResponse {
                    self.send_toast("noResponse", session.address(), None);
                }
                self.session_status.set(status);
            }
            if dirty.any(Dirty::BATTERY | Dirty::SESSION) {
                self.check_low_battery(&state);
            }
        }
        self.update_tray();
        if self.main_live() {
            self.send_main_deltas(dirty, session.as_ref());
        }
        if dirty.any(Dirty::OFFERS) {
            self.update_popup();
        }
        if dirty.any(Dirty::TOAST) {
            loop {
                let toast = self.shared.toasts.lock().unwrap().pop_front();
                let Some(toast) = toast else { break };
                self.send_toast(&toast.id, toast.device, toast.code.as_deref());
            }
        }
        if dirty.any(Dirty::DEVICES | Dirty::OFFERS | Dirty::SESSION | Dirty::STATUS) {
            self.log_conn();
        }
    }

    pub(super) fn log_conn(&self) {
        let mut text = String::new();
        for device in self.devices.borrow().iter() {
            text.push_str(&format!(
                "{}={}{}{} ",
                mac::format(device.address),
                self.conn(device).0,
                if device.link_up { " (link up" } else { " (link down" },
                if device.has_keys { ", keys)" } else { ", no keys)" }
            ));
        }
        text.push_str("attached=");
        match self.session.borrow().as_ref() {
            Some(session) => text.push_str(&format!("{} {:?}", mac::format(session.address()), self.session_status.get())),
            None => text.push_str("none"),
        }
        text.push_str(&format!(" offers={}", self.offers.borrow().len()));
        if text != *self.conn_logged.borrow() {
            log::info("ui", format!("conn: {text}"));
            *self.conn_logged.borrow_mut() = text;
        }
    }

    pub(super) fn send_main_deltas(&self, dirty: Dirty, session: Option<&Arc<AapSession>>) {
        if dirty.any(Dirty::DEVICES) {
            self.send_devices(false);
        }
        if dirty.any(Dirty::SESSION) {
            let state = session.map(|s| s.state());
            self.post_main(self.message("state", |w| MessageWriter::write_state(w, state.as_deref())));
            // The snapshot carries every state field: forget what was sent for the previous session.
            self.last_sent.borrow_mut()[Sent::Battery as usize..Sent::Mic as usize].fill(None);
        } else if let Some(session) = session {
            self.send_state_deltas(dirty, &session.state(), false);
        }
        if dirty.any(Dirty::MIC) {
            let json = self.message("mic", |w| {
                w.write_string("status", MessageWriter::camel(self.mic_status.get()));
                MessageWriter::write_mic_extras(w, self.mic_mute.muted());
            });
            self.send_main(Sent::Mic, json, false);
        }
        if dirty.any(Dirty::MIXER) {
            self.send_mixer();
        }
        if dirty.any(Dirty::HOST_SETTINGS) {
            let addresses: Vec<u64> = self.shared.host_settings_dirty.lock().unwrap().drain().collect();
            for address in addresses {
                self.send_host_settings(address);
            }
        }
    }

    pub(super) fn send_devices(&self, force: bool) {
        let json = self.message("devices", |w| self.write_devices(w));
        self.send_main(Sent::Devices, json, force);
    }

    /// Builds one host -> page message: `begin`, the fields `f` writes, `end`.
    pub(super) fn message(&self, r#type: &str, f: impl FnOnce(&mut JsonWriter)) -> String {
        let mut writer = self.writer.borrow_mut();
        f(writer.begin(r#type));
        writer.end()
    }

    /// Resends devices and state even if unchanged, so the page drops an optimistic view.
    pub(super) fn send_real_state(&self) {
        self.last_sent.borrow_mut()[Sent::Devices as usize] = None;
        self.mark_dirty(Dirty::SESSION | Dirty::DEVICES);
    }

    pub(super) fn send_state_deltas(&self, dirty: Dirty, state: &DeviceState, force: bool) {
        if dirty.any(Dirty::BATTERY) {
            let json = self.message("battery", |w| MessageWriter::write_batteries(w, state));
            self.send_main(Sent::Battery, json, force);
        }
        if dirty.any(Dirty::EAR) {
            let json = self.message("ear", |w| MessageWriter::write_ear(w, state));
            self.send_main(Sent::Ear, json, force);
        }
        if dirty.any(Dirty::LISTENING_MODE) {
            let json = self.message("listeningMode", |w| MessageWriter::write_listening_mode(w, state));
            self.send_main(Sent::ListeningMode, json, force);
        }
        if dirty.any(Dirty::SETTINGS) {
            let json = self.message("settings", |w| {
                w.write_start_object("settings");
                MessageWriter::write_setting_fields(w, state);
                w.write_end_object();
            });
            self.send_main(Sent::Settings, json, force);
        }
        if dirty.any(Dirty::HEART_RATE) {
            let json = self.message("heartRate", |w| MessageWriter::write_heart_rate(w, state));
            self.send_main(Sent::HeartRate, json, force);
        }
        if dirty.any(Dirty::CAPS) {
            let json = self.message("caps", |w| MessageWriter::write_caps(w, state));
            self.send_main(Sent::Caps, json, force);
        }
        if dirty.any(Dirty::STATUS | Dirty::CHECKING) {
            let json = self.message("checking", |w| MessageWriter::write_checking(w, state));
            self.send_main(Sent::Checking, json, force);
        }
    }

    fn send_main(&self, kind: Sent, json: String, force: bool) {
        if !force && self.last_sent.borrow()[kind as usize].as_deref() == Some(json.as_str()) {
            return;
        }
        self.last_sent.borrow_mut()[kind as usize] = Some(json.clone());
        self.post_main(json);
    }

    pub(super) fn post_main(&self, json: String) {
        if self.main_live() {
            let main = self.main.borrow().clone();
            if let Some(main) = main {
                main.pane().post(&json);
            }
        }
    }

    pub(super) fn send_host_settings(&self, address: u64) {
        let json = self.message("hostSettings", |w| {
            w.write_string("id", &mac::format(address));
            MessageWriter::write_host(w, &self.settings.get(address));
            w.write_boolean("handsFreeApplying", self.hands_free_applying.borrow().contains_key(&address));
        });
        self.post_main(json);
    }

    pub(super) fn send_mixer(&self) {
        let json =
            self.message("mixer", |w| MessageWriter::write_mixer(w, &self.mixer.devices(), &self.settings, &self.prefs.borrow()));
        self.post_main(json);
    }

    pub(super) fn send_toast(&self, id: &str, device: u64, code: Option<&str>) {
        let code_tag = code.map(|c| format!(" code={c}")).unwrap_or_default();
        if !self.main_live() {
            self.notify_hidden(id, device, code);
            return;
        }
        log::info("ui", format!("toast {id} device={}{code_tag} shown", mac::format(device)));
        let json = self.message("toast", |w| {
            w.write_string("toast", id);
            if device != 0 {
                w.write_string("device", &mac::format(device));
            } else {
                w.write_null("device");
            }
            if let Some(code) = code {
                w.write_string("code", code);
            }
        });
        self.post_main(json);
    }

    pub(super) fn write_devices(&self, w: &mut JsonWriter) {
        w.write_start_array("devices");
        for device in self.devices.borrow().iter() {
            let (conn, offer) = self.conn(device);
            let address = device.address;
            MessageWriter::write_device(
                w,
                device,
                conn,
                if conn == "elsewhere" { offer.as_ref().map(|o| &o.batteries) } else { None },
                &self.settings.get(address),
                &self.settings.get_pod_settings(address),
                self.settings.get_ear_detection(address),
                self.settings.get_allow_off(address),
                self.settings.get_mic_side(address),
            );
        }
        w.write_end_array();
        match self.session.borrow().as_ref() {
            Some(session) => w.write_string("attached", &mac::format(session.address())),
            None => w.write_null("attached"),
        }
    }

    pub(super) fn conn(&self, device: &KnownDevice) -> (&'static str, Option<NearbyOffer>) {
        let offer = self.offer_by_address.borrow().get(&device.address).cloned();
        if device.attached {
            return ("connected", offer);
        }
        if self.connecting.borrow().contains(&device.address)
            || offer.as_ref().is_some_and(|o| o.state == OfferState::Connecting)
        {
            return ("connecting", offer);
        }
        match device.idle {
            // Never "reconnecting" after a user Disconnect, even while Windows still has the link up.
            IdleReason::UserDisconnected => return ("notConnected", offer),
            IdleReason::AttachGaveUp => return ("attachFailed", offer),
            _ => {}
        }
        if device.link_up {
            // "Reconnecting" only while Near retries; otherwise a link just brought up is being joined.
            return (if self.connections.is_retrying(device.address) { "reconnecting" } else { "connecting" }, offer);
        }
        // Advertising nearby while its link to Windows is down: connected to another device.
        (if self.nearby.is_nearby(device.address) { "elsewhere" } else { "notConnected" }, offer)
    }

    pub(super) fn text(&self, key: &str) -> String {
        self.locale.borrow().text(key)
    }

    // ---- Tray icon, tooltip, low-battery notification ----

    fn on_tray_click(self: &Rc<Self>, event: TrayEvent) {
        if event == TrayEvent::Menu {
            self.show_tray_menu();
            return;
        }
        // A window covered by another one comes forward; the keyboard only opens.
        let in_front = event == TrayEvent::Select
            && self.main_shown.get()
            && self.main.borrow().as_ref().is_some_and(|m| m.window_state() != FormWindowState::Minimized && m.was_foreground());
        if in_front {
            log::info("ui", "tray click: hide window");
            self.hide_main();
        } else {
            log::info("ui", "tray click: show window");
            self.show_main();
        }
    }

    pub(super) fn update_tray(&self) {
        let size = native_ui::get_system_metrics_for_dpi(native_ui::SM_CX_SM_ICON, self.tray_dpi.get());
        let session = self.session.borrow().clone();
        let other = if session.is_none() { self.other.current() } else { None };
        let (glyph, tip) = match (&session, &other) {
            (None, Some(other)) => {
                // The lowest earbud (or the only battery), like AirPods.
                let shown = (0..if other.single { 1 } else { 2 })
                    .filter_map(|i| other.levels[i].map(|level| (level, other.charging[i] == Some(true))))
                    .min();
                (
                    TrayGlyph {
                        size,
                        light_taskbar: self.light_taskbar.get(),
                        connected: true,
                        device: if other.single { TrayDevice::Max } else { TrayDevice::Buds },
                        level: shown.map_or(-1, |(level, _)| i32::from(level)),
                        charging: shown.is_some_and(|(_, charging)| charging),
                        mic: false,
                    },
                    self.other_tooltip(other),
                )
            }
            (None, None) => (
                TrayGlyph {
                    size,
                    light_taskbar: self.light_taskbar.get(),
                    connected: false,
                    device: if self.is_max(self.connections.last_used()) { TrayDevice::Max } else { TrayDevice::Buds },
                    level: -1,
                    charging: false,
                    mic: false,
                },
                self.text("status.notConnected"),
            ),
            (Some(session), _) => {
                let state = session.state();
                // After an automatic re-attach, the replaced session's values until this one reports, as on the page.
                let battery = state.battery_source();
                let ear = state.ear_source();
                let (shown, device): (Battery, TrayDevice) =
                    if battery.headphone_battery().percent.is_some() || self.is_max(session.address()) {
                        (battery.headphone_battery(), TrayDevice::Max)
                    } else {
                        let left = battery.left_battery();
                        let right = battery.right_battery();
                        let buds_reported = left.percent.is_some() || right.percent.is_some();
                        let buds_in_case =
                            ear.primary_ear() == Some(EarStatus::InCase) && ear.secondary_ear() == Some(EarStatus::InCase);
                        if (buds_in_case || !buds_reported) && battery.case_battery().percent.is_some() {
                            (battery.case_battery(), TrayDevice::Case)
                        } else {
                            let use_left = match (left.percent, right.percent) {
                                (_, None) => true,
                                (Some(l), Some(r)) => l <= r,
                                (None, Some(_)) => false,
                            };
                            (if use_left { left } else { right }, TrayDevice::Buds)
                        }
                    };
                (
                    TrayGlyph {
                        size,
                        light_taskbar: self.light_taskbar.get(),
                        connected: true,
                        device,
                        level: shown.percent.map_or(-1, i32::from),
                        charging: shown.status == BatteryStatus::Charging,
                        mic: self.mic_status.get() == MicStatus::Live,
                    },
                    self.tooltip(session, &state),
                )
            }
        };
        if self.glyph.get() != Some(glyph) || self.tray_icon.get().is_invalid() {
            let handle = tray_icon_renderer::render(glyph);
            let old = self.tray_icon.replace(handle);
            self.tray.set_icon(handle);
            self.glyph.set(Some(glyph));
            if !old.is_invalid() {
                native_ui::destroy_icon(old);
            }
        }
        if tip != self.tray.text() {
            self.tray.set_text(&tip);
        }
    }

    // Two lines: the name, then the reported parts joined by middle dots.
    fn tooltip(&self, session: &AapSession, state: &DeviceState) -> String {
        let name = state.name().unwrap_or_else(|| self.device_name(session.address()));
        let battery = state.battery_source();
        let mut parts = String::new();
        self.append_part(&mut parts, "battery.left", battery.left_battery());
        self.append_part(&mut parts, "battery.right", battery.right_battery());
        self.append_part(&mut parts, "battery.case", battery.case_battery());
        self.append_part(&mut parts, "battery.max", battery.headphone_battery());
        let mut tip = if parts.is_empty() { name } else { format!("{name}\n{parts}") };
        if state.capabilities().intersects(DeviceCapabilities::LISTENING_MODE)
            && let Some(mode) = state.listening_mode()
        {
            tip.push('\n');
            tip.push_str(&self.noise_name(mode));
        }
        // NotifyIcon.Text holds at most 127 UTF-16 units.
        let units: Vec<u16> = tip.encode_utf16().collect();
        if units.len() <= 127 { tip } else { String::from_utf16_lossy(&units[..127]) }
    }

    fn append_part(&self, parts: &mut String, label: &str, battery: Battery) {
        let Some(pct) = battery.percent else {
            return;
        };
        if !parts.is_empty() {
            parts.push(' ');
            parts.push(MIDDLE_DOT);
            parts.push(' ');
        }
        parts.push_str(&self.text(label));
        parts.push(' ');
        parts.push_str(&self.text("battery.pct").replace("{pct}", &pct.to_string()));
        if battery.status == BatteryStatus::Charging {
            parts.push(' ');
            parts.push_str(&self.text("battery.charging").to_lowercase());
        }
    }

    fn other_battery(other: &OtherBattery, i: usize) -> Battery {
        Battery {
            percent: other.levels[i],
            status: if other.charging[i] == Some(true) { BatteryStatus::Charging } else { BatteryStatus::Unknown },
        }
    }

    fn other_labels(other: &OtherBattery) -> [&'static str; 3] {
        if other.single { ["battery.max", "", ""] } else { ["battery.left", "battery.right", "battery.case"] }
    }

    fn other_tooltip(&self, other: &OtherBattery) -> String {
        let mut parts = String::new();
        for (i, label) in Self::other_labels(other).into_iter().enumerate().filter(|(_, l)| !l.is_empty()) {
            self.append_part(&mut parts, label, Self::other_battery(other, i));
        }
        let tip = if parts.is_empty() { other.name.clone() } else { format!("{}\n{parts}", other.name) };
        let units: Vec<u16> = tip.encode_utf16().collect();
        if units.len() <= 127 { tip } else { String::from_utf16_lossy(&units[..127]) }
    }

    // Headphones that are not AirPods: tray icon, tooltip and the low-battery notification.
    pub(super) fn on_other_headphones(&self) {
        if self.exiting.get() {
            return;
        }
        self.update_tray();
        let Some(other) = self.other.current() else {
            *self.other_low_notified.borrow_mut() = [false; 3];
            return;
        };
        let mut lowest: Option<(usize, u8)> = None;
        {
            let mut notified = self.other_low_notified.borrow_mut();
            for (i, label) in Self::other_labels(&other).into_iter().enumerate() {
                let battery = Self::other_battery(&other, i);
                let (false, Some(pct)) = (label.is_empty(), battery.percent) else {
                    continue;
                };
                if newly_low(&mut notified[i], pct, battery.status == BatteryStatus::Charging)
                    && lowest.is_none_or(|(_, low)| pct < low)
                {
                    lowest = Some((i, pct));
                }
            }
        }
        if let Some((i, pct)) = lowest
            && self.prefs.borrow().low_battery_alert
        {
            let text = self
                .text("battery.low")
                .replace("{name}", &other.name)
                .replace("{part}", &self.text(Self::other_labels(&other)[i]))
                .replace("{pct}", &pct.to_string());
            self.show_notification("lowBatteryOther", &text, &[]);
        }
    }

    // Native menu, rebuilt on each open so labels and the startup check are current.
    fn show_tray_menu(self: &Rc<Self>) {
        // The attached pair's noise modes, shown and locked as on the home page.
        let mut modes = Vec::new();
        let mut items = Vec::new();
        let session = self.connections.session();
        if let Some(session) = &session {
            let s = session.state();
            if s.capabilities().intersects(DeviceCapabilities::LISTENING_MODE) {
                for mode in NOISE_ORDER.into_iter().filter(|&m| noise_allowed(&s, m)) {
                    items.push((self.noise_name(mode), s.listening_mode() == Some(mode), noise_blocked(&s, mode).is_none()));
                    modes.push(mode);
                }
            }
        }
        let restart_audio = self.text("tray.restartAudio");
        let choice = tray_menu::show(
            self.host.handle(),
            &self.text("tray.open"),
            &self.text("tray.startup"),
            startup_registration::is_enabled(),
            &self.text("tray.quit"),
            &items,
            session.as_ref().map(|s| (restart_audio.as_str(), !s.is_completed() && self.can_restart_audio())),
        );
        log::info("ui", format!("tray menu choice {choice}"));
        match choice {
            tray_menu::OPEN => self.show_main(),
            tray_menu::STARTUP => self.toggle_startup_from_tray(),
            tray_menu::QUIT => self.exit(),
            tray_menu::RESTART_AUDIO => {
                if let Some(session) = session {
                    self.restart_audio(session);
                }
            }
            _ => {
                if let Some(&mode) = usize::try_from(choice - tray_menu::MODE_BASE).ok().and_then(|i| modes.get(i)) {
                    self.run_command(Box::new(move |s, ct| s.set_listening_mode(mode, ct)), Dirty::LISTENING_MODE);
                }
            }
        }
    }

    fn can_restart_audio(&self) -> bool {
        self.audio_restart.borrow().is_none() && !self.mic.capturing() && !self.mic.hands_free_in_use()
    }

    fn restart_audio(self: &Rc<Self>, session: Arc<AapSession>) {
        if self.exiting.get() || session.is_completed() || !self.can_restart_audio() {
            return;
        }
        let finished = Signal::new();
        *self.audio_restart.borrow_mut() = Some(finished.clone());
        let connections = self.connections.clone();
        let mic = self.mic.clone();
        let app = self.clone();
        off_ui(
            move || {
                let address = session.address();
                let ready = || {
                    connections.session().is_some_and(|current| Arc::ptr_eq(&current, &session))
                        && !session.is_completed()
                        && !mic.capturing()
                        && !mic.hands_free_in_use()
                };
                let mut profile_missing = false;
                let result = native::reconnect_a2dp_if(address, || {
                    if !ready() {
                        return false;
                    }
                    profile_missing = !native::has_present_service_entry(address, &native::A2DP_SINK);
                    !profile_missing && ready()
                });
                log::info("audio", format!("{}: manual stereo restart: {result:?}", mac::format(address)));
                finished.try_set_result();
                result.map(|codes| codes == (0, 0)).or(profile_missing.then_some(false))
            },
            move |result| {
                app.audio_restart.borrow_mut().take();
                if !app.exiting.get() && let Some(restarted) = result {
                    let key = if restarted { "toast.audioRestarted" } else { "toast.audioRestartFailed" };
                    app.show_notification("restartAudio", &app.text(key), &[]);
                }
            },
        );
    }

    fn is_max(&self, address: u64) -> bool {
        self.devices.borrow().iter().find(|d| d.address == address).is_some_and(|device| {
            models::from_model_number(device.model_number.as_deref()).unwrap_or(&models::UNKNOWN).single_battery
        })
    }

    pub(super) fn device_name(&self, address: u64) -> String {
        let name = self.devices.borrow().iter().find(|d| d.address == address).map(|d| d.name.clone());
        name.unwrap_or_else(|| self.text("app.name"))
    }

    // Notifies once per discharge per part (see `newly_low`).
    fn check_low_battery(&self, state: &DeviceState) {
        let mut lowest: Option<usize> = None;
        let mut lowest_pct = 0u8;
        {
            let mut notified = self.low_notified.borrow_mut();
            for (i, flag) in notified.iter_mut().enumerate() {
                let battery = match i {
                    0 => state.left_battery(),
                    1 => state.right_battery(),
                    2 => state.case_battery(),
                    _ => state.headphone_battery(),
                };
                let Some(pct) = battery.percent else {
                    continue;
                };
                if newly_low(flag, pct, battery.status == BatteryStatus::Charging)
                    && (lowest.is_none() || pct < lowest_pct)
                {
                    lowest = Some(i);
                    lowest_pct = pct;
                }
            }
        }
        let Some(lowest) = lowest.filter(|_| self.prefs.borrow().low_battery_alert) else {
            return;
        };
        let session_address = self.session.borrow().as_ref().map_or(0, |s| s.address());
        let part = self.text(PART_LABELS[lowest]);
        let text = self
            .text("battery.low")
            .replace("{name}", &state.name().unwrap_or_else(|| self.device_name(session_address)))
            .replace("{part}", &part)
            .replace("{pct}", &lowest_pct.to_string());
        self.show_notification("lowBattery", &text, &[]);
    }

    // WebView2 could not start, so no page can show a toast: Windows tells the user (U1).
    pub(super) fn show_web_view_failed(&self) {
        let text = self.text("toast.webviewFailed").replace("{code}", "U1");
        self.show_notification("webviewFailed", &text, &[]);
    }

    // ---- Exit (tray menu) ----

    /// WM_ENDSESSION: Windows ends the process soon after this returns, so only what the user would notice afterwards,
    /// within END_SESSION_LIMIT: the ducked volume back, the mic stream stopped, the AirPods let go, the log written.
    pub(super) fn end_session(self: &Rc<Self>) {
        if self.exiting.replace(true) {
            return;
        }
        log::info("ui", "Windows is ending the session");
        crate::unregister_restart();
        let (ducker, mic, connections) = (self.ducker.clone(), self.mic.clone(), self.connections.clone());
        let audio_restart = self.audio_restart.borrow().clone();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ducker.dispose();
            wait_for_audio_restart(audio_restart, END_SESSION_LIMIT);
            mic.stop_stream_async();
            connections.dispose_async();
            let _ = done.send(());
        });
        if finished.recv_timeout(END_SESSION_LIMIT).is_err() {
            log::warn("ui", "session end: cleanup cut short");
        }
        self.tray.dispose();
        log::flush();
        ui_thread::quit();
    }

    pub(super) fn exit(self: &Rc<Self>) {
        if self.exiting.get() {
            return;
        }
        log::info("ui", "exit requested");
        self.exiting.set(true);
        self.destroy_popup();
        self.destroy_osd();
        self.destroy_main();
        let mic = self.mic.clone();
        let connections = self.connections.clone();
        let audio_restart = self.audio_restart.borrow().clone();
        let app = self.clone();
        off_ui(
            move || {
                wait_for_audio_restart(audio_restart, AUDIO_RESTART_EXIT_LIMIT);
                mic.stop_stream_async();
                // After the detach: the Mixer letting go of the mic earlier would START it again with low mic latency.
                connections.dispose_async();
            },
            move |()| {
                app.mixer.dispose();
                app.ducker.dispose();
                app.nearby.dispose();
                app.routing.dispose();
                app.other.dispose();
                app.service.dispose();
                app.service_down_timer.stop();
                app.osd_timer.stop();
                app.tray.dispose();
                native_ui::destroy_icon(app.tray_icon.get());
                app.host.dispose();
                ui_thread::quit();
            },
        );
    }
}

fn wait_for_audio_restart(restart: Option<Signal>, timeout: Duration) {
    if let Some(restart) = restart && restart.wait(Some(timeout)).is_err() {
        log::warn("ui", "exit: stereo restart did not finish before shutdown");
    }
}

// True once per discharge when a part reaches LOW_BATTERY_PERCENT; re-armed above it or while charging.
fn newly_low(notified: &mut bool, pct: u8, charging: bool) -> bool {
    if pct > LOW_BATTERY_PERCENT || charging {
        *notified = false;
        return false;
    }
    !std::mem::replace(notified, true)
}

pub(super) fn same_session(a: &Option<Arc<AapSession>>, b: &Option<Arc<AapSession>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::newly_low;

    #[test]
    fn low_battery_alerts_at_ten_once_per_discharge() {
        let mut notified = false;
        assert!(!newly_low(&mut notified, 11, false));
        assert!(newly_low(&mut notified, 10, false));
        assert!(!newly_low(&mut notified, 9, false));
        assert!(!newly_low(&mut notified, 10, true));
        assert!(newly_low(&mut notified, 10, false));
        assert!(!newly_low(&mut notified, 11, false));
        assert!(newly_low(&mut notified, 8, false));
    }
}
