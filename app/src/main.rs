//! Near: single instance, then the core services and the tray app on the UI thread.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(unsafe_op_in_unsafe_fn)]
mod app_core;
mod audio;
mod nearby;
mod ui;
mod ui_thread;

use app_core::{
    audio_routes::AudioRouting, connection_manager::ConnectionManager, default_output_watcher::DefaultOutputWatcher,
    log, other_headphones::OtherHeadphones, settings_store::SettingsStore, startup_registration,
};
use audio::{
    conversation_ducker::ConversationDucker,
    ear_pause::EarPause,
    low_latency_keep_alive::LowLatencyKeepAlive,
    mic_pipeline::MicPipeline,
    mixer::Mixer,
};
use nearby::nearby_service::NearbyService;
use std::sync::Mutex;
use ui::{localization::Localization, native_ui, quit_event, tray_app::TrayApp, tray_menu};
use windows::{
    Win32::{
        Foundation::*,
        System::{SystemInformation::*, Threading::*},
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{HRESULT, HSTRING, PCWSTR, w},
};

static ACTIVATION_REQUESTED: Mutex<Vec<Box<dyn Fn() + Send + Sync>>> = Mutex::new(Vec::new());
static QUIT_REQUESTED: Mutex<Vec<Box<dyn Fn() + Send + Sync>>> = Mutex::new(Vec::new());

/// A second instance asked this one to show itself. Fires on a worker thread.
pub fn add_activation_requested(handler: Box<dyn Fn() + Send + Sync>) {
    ACTIVATION_REQUESTED.lock().unwrap().push(handler);
}

/// `Near.exe --quit` asked this instance to exit. Fires once, on a worker thread.
pub fn add_quit_requested(handler: Box<dyn Fn() + Send + Sync>) {
    QUIT_REQUESTED.lock().unwrap().push(handler);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RegisterApplicationRestart(command_line: PCWSTR, flags: u32) -> HRESULT;
    fn UnregisterApplicationRestart() -> HRESULT;
}

/// Restart-after-crash only: at sign-out Windows' "restartable apps" would otherwise relaunch Near even with Start
/// with Windows off.
pub(crate) fn unregister_restart() {
    let _ = unsafe { UnregisterApplicationRestart() };
}
const RESTART_NO_PATCH: u32 = 4;
const RESTART_NO_REBOOT: u32 = 8;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut startup = false;
    for arg in &args {
        if arg.eq_ignore_ascii_case("--quit") {
            std::process::exit(quit_event::quit_running());
        }
        // Setup's "Start Near when I sign in", and its uninstaller: change and exit at once, no UI.
        let register = arg.eq_ignore_ascii_case("--register-startup");
        if register || arg.eq_ignore_ascii_case("--unregister-startup") {
            let code = match startup_registration::set_enabled(register) {
                Ok(()) => 0,
                Err(e) => {
                    log::warn("app", format!("startup registration not changed: {e}"));
                    1
                }
            };
            log::flush();
            std::process::exit(code);
        }
        if arg.eq_ignore_ascii_case("--startup") {
            startup = true;
        }
    }

    // Per Windows user. The name differs from the previous Near app's ("Near.Rust.<hash>"), which close_previous_app
    // stops instead.
    let user = std::env::var("USERPROFILE").unwrap_or_default();
    let hash = user.bytes().fold(14695981039346656037u64, |h, b| (h ^ b as u64).wrapping_mul(1099511628211));
    let (instance, activation) = unsafe {
        let instance = CreateMutexW(None, true, &HSTRING::from(format!("Local\\Near.App.{hash:x}")));
        let first_instance = GetLastError() != ERROR_ALREADY_EXISTS;
        let activation = CreateEventW(None, false, false, &HSTRING::from(format!("Local\\Near.App.{hash:x}.Activate")));
        let (Ok(instance), Ok(activation)) = (instance, activation) else {
            return;
        };
        if !first_instance {
            native_ui::allow_set_foreground_window(ASFW_ANY);
            let _ = SetEvent(activation);
            let _ = CloseHandle(activation);
            let _ = CloseHandle(instance);
            return;
        }
        (instance, activation)
    };
    close_previous_app();
    startup_registration::take_over_previous();
    // Created now so a --quit that comes during start-up stays set until the wait below is registered.
    let quit = quit_event::create().inspect_err(|e| log::warn("app", format!("--quit event not created: {e}"))).ok();
    // A crash or hang brings Near back (once it ran 60 s). Not after an update, where the setup starts it.
    if let Err(e) = unsafe { RegisterApplicationRestart(w!("--startup"), RESTART_NO_PATCH | RESTART_NO_REBOOT) }.ok() {
        log::warn("app", format!("restart after a crash not registered: {e}"));
    }
    // The setup that relaunched Near is still finishing: its file is free a little later.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(60));
        crate::app_core::updater::remove_finished_setups();
    });
    let mut activation_wait = HANDLE::default();
    unsafe {
        let _ = RegisterWaitForSingleObject(
            &mut activation_wait,
            activation,
            Some(on_activation_requested),
            None,
            INFINITE,
            WT_EXECUTEDEFAULT,
        );
    }

    log::info(
        "app",
        format!(
            "start Near {} on Windows {} args=[{}] pid={}",
            env!("CARGO_PKG_VERSION"),
            os_version(),
            args.join(" "),
            std::process::id()
        ),
    );
    // The Rust side of WinForms' UnhandledException/ThreadException handlers: log, flush, then the default (abort).
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error("app", format!("unhandled panic: {info}"), None);
        log::flush();
        default_hook(info);
    }));

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    tray_menu::allow_dark_mode();
    // Before any window: the taskbar and toasts group under this ID.
    ui::toast_notifications::register();

    let Some(locales) = Localization::load() else {
        log::error("app", "no locales found", None);
        log::flush();
        unsafe {
            MessageBoxW(None, w!("No locales found"), w!("Near"), MB_OK | MB_ICONERROR);
        }
        return;
    };
    log::info("app", format!("locales loaded: {}", locales.files().map(|(code, _)| code).collect::<Vec<_>>().join(",")));

    // WebView2 needs the UI thread in a single-threaded apartment (WinForms' [STAThread] did this).
    if let Err(e) = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) }.ok() {
        log::error("app", format!("COM init failed: {e}"), None);
    }
    if let Err(e) = ui_thread::init() {
        log::error("app", format!("UI thread init failed: {e}"), None);
        log::flush();
        return;
    }
    let settings = SettingsStore::new();
    let connections = ConnectionManager::new(&settings);
    let mic = MicPipeline::new(&connections);
    let keep_alive = LowLatencyKeepAlive::new(&connections);
    let ducker = ConversationDucker::new(&connections, &mic);
    let mixer = Mixer::new(&connections, &mic);
    let _ear_pause = EarPause::new(&connections);
    let routing = AudioRouting::new(&connections);
    let known = connections.clone();
    let other = OtherHeadphones::new(move |address| known.is_airpods(address));
    let nearby = NearbyService::new(&connections);
    // Opening the case releases a pair the user disconnected while Windows still has its link up.
    let case_connections = connections.clone();
    nearby.add_case_opened(Box::new(move |address| case_connections.on_case_opened(address)));
    let _app = TrayApp::new(
        settings,
        connections.clone(),
        nearby.clone(),
        mic,
        keep_alive,
        ducker,
        mixer,
        routing,
        other.clone(),
        locales,
        startup,
    );
    let default_output = DefaultOutputWatcher::new(&connections);
    connections.start();
    nearby.start();
    other.start();
    // After TrayApp subscribed to QUIT_REQUESTED.
    let mut quit_wait = HANDLE::default();
    if let Some(quit) = quit {
        unsafe {
            let _ = RegisterWaitForSingleObject(
                &mut quit_wait,
                quit,
                Some(on_quit_requested),
                None,
                INFINITE,
                WT_EXECUTEDEFAULT | WT_EXECUTEONLYONCE,
            );
        }
    }
    ui_thread::run();

    drop(default_output);
    unsafe {
        let _ = UnregisterWait(activation_wait);
        let _ = CloseHandle(activation);
        if let Some(quit) = quit {
            let _ = UnregisterWait(quit_wait);
            let _ = CloseHandle(quit);
        }
        let _ = CloseHandle(instance);
    }
    log::info("app", "exit");
    log::flush();
}

unsafe extern "system" fn on_activation_requested(_context: *mut core::ffi::c_void, _timed_out: bool) {
    log::info("app", "second instance asked to show the window");
    for handler in ACTIVATION_REQUESTED.lock().unwrap().iter() {
        handler();
    }
}

unsafe extern "system" fn on_quit_requested(_context: *mut core::ffi::c_void, _timed_out: bool) {
    log::info("app", "--quit asked this instance to exit");
    for handler in QUIT_REQUESTED.lock().unwrap().iter() {
        handler();
    }
}

/// The previous Near app (same Near.exe name, other window class and mutex) drives the same AirPods and rewrites
/// settings.json in its own format: if it still runs, it is asked to quit through its own "--quit" message.
fn close_previous_app() {
    const PREVIOUS_QUIT: (u32, usize) = (WM_APP + 2, 3);
    unsafe {
        if let Ok(window) = FindWindowW(w!("Near.Native.Flyout"), None) {
            log::info("app", "asking the previous Near app to quit");
            let _ = PostMessageW(Some(window), PREVIOUS_QUIT.0, WPARAM(PREVIOUS_QUIT.1), LPARAM(0));
        }
    }
}

fn os_version() -> String {
    let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    unsafe {
        let _ = GetVersionExW(&mut info);
    }
    format!("{}.{}.{}", info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber)
}
