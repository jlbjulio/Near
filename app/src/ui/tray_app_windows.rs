//! Main window and popup lifecycle, init messages, theme.
use crate::{
    app_core::{log, mac, startup_registration},
    ui::{
        main_window::{self, MainWindow},
        native_ui::{self, Color, FormWindowState, Point, Rectangle},
        popup_window::{self, PopupWindow},
        protocol::{JsonWriter, MessageWriter},
        tray_app::{Dirty, TrayApp, defer, with_app},
        tray_menu,
        web_pane::WebPane,
        windows_theme,
    },
};
use std::rc::Rc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED, ICoreWebView2Environment,
};

pub(super) const SUSPEND_AFTER_MS: u32 = 30_000;
pub(super) const DESTROY_AFTER_MS: u32 = 10 * 60_000;
const POPUP_HOLD_MS: u32 = 700;

// Match tokens.css bg-window / surface-flyout, so the window never flashes another colour before the page paints.
const MAIN_LIGHT: Color = Color::from_rgb(0xF3, 0xF5, 0xEF);
const MAIN_DARK: Color = Color::from_rgb(0x11, 0x19, 0x17);
const POPUP_LIGHT: Color = Color::from_rgb(0xFB, 0xFC, 0xF8);
const POPUP_DARK: Color = Color::from_rgb(0x1B, 0x26, 0x22);

type EnvironmentResult = windows::core::Result<ICoreWebView2Environment>;
type EnvironmentWaiter = Box<dyn FnOnce(EnvironmentResult)>;

/// The cached WebView2 environment: one creation in flight shared by every window that needs it.
pub(super) enum Environment {
    Pending(Vec<EnvironmentWaiter>),
    Ready(ICoreWebView2Environment),
}

impl TrayApp {
    pub(super) fn dark(&self) -> bool {
        let prefs = self.prefs.borrow();
        prefs.theme == "dark" || (prefs.theme == "auto" && !self.apps_light.get())
    }

    pub(super) fn main_background(&self) -> Color {
        if self.dark() { MAIN_DARK } else { MAIN_LIGHT }
    }

    pub(super) fn popup_background(&self) -> Color {
        if self.dark() { POPUP_DARK } else { POPUP_LIGHT }
    }

    /// `then` gets the shared environment on the UI thread, creating it on first use.
    pub(super) fn environment_async(&self, then: EnvironmentWaiter) {
        let mut environment = self.environment.borrow_mut();
        match &mut *environment {
            Some(Environment::Ready(ready)) => {
                let ready = ready.clone();
                drop(environment);
                then(Ok(ready));
            }
            Some(Environment::Pending(waiters)) => waiters.push(then),
            None => {
                *environment = Some(Environment::Pending(vec![then]));
                drop(environment);
                WebPane::create_environment(Box::new(|result| {
                    with_app(|app| {
                        let waiters = match app.environment.borrow_mut().take() {
                            Some(Environment::Pending(waiters)) => waiters,
                            other => {
                                // Dropped meanwhile (a failure elsewhere): keep whatever replaced it.
                                *app.environment.borrow_mut() = other;
                                Vec::new()
                            }
                        };
                        if let Ok(ready) = &result {
                            *app.environment.borrow_mut() = Some(Environment::Ready(ready.clone()));
                        }
                        for waiter in waiters {
                            waiter(result.clone());
                        }
                    })
                }));
            }
        }
    }

    // ---- Main window ----

    pub(super) fn show_main(self: &Rc<Self>) {
        if self.exiting.get() {
            return;
        }
        self.hide_timer.stop();
        let Some(window) = self.main.borrow().clone() else {
            log::info("ui", "main window: create");
            self.create_main();
            return;
        };
        if !self.main_shown.get() {
            log::info("ui", format!("main window: show (page ready={})", window.pane().ready()));
            if window.window_state() == FormWindowState::Normal {
                window.set_bounds(clamp_to_work_area(window.bounds()));
            }
            window.pane().set_visible(true);
            self.main_shown.set(true);
            window.show();
            if window.pane().ready() {
                if self.main_init_sent.get() {
                    self.send_main_refresh(window.pane());
                } else {
                    self.send_main_init();
                }
            }
        }
        if window.window_state() == FormWindowState::Minimized {
            window.set_window_state(FormWindowState::Normal);
        }
        window.activate();
    }

    pub(super) fn create_main(self: &Rc<Self>) {
        let pane = WebPane::new(
            Box::new(|pane, m| with_app(|app| app.on_main_message(pane, m))),
            Box::new(|pane, kind| with_app(|app| app.on_pane_failed(pane, kind))),
        );
        let window = match MainWindow::new(
            self.main_bounds(),
            self.main_background(),
            self.dark(),
            &self.text("app.name"),
            self.app_icon,
            pane.clone(),
        ) {
            Ok(window) => window,
            Err(e) => {
                log::error("ui", "main window: create failed", Some(&e));
                return;
            }
        };
        window.set_close_requested(Box::new(|| with_app(|app| app.hide_main())));
        window.set_height_changed(Box::new(|height| with_app(|app| app.on_main_height_changed(height))));
        window.set_minimized_changed(Box::new(|minimized| with_app(|app| app.on_main_minimized(minimized))));
        *self.main.borrow_mut() = Some(window.clone());
        self.main_shown.set(true);
        window.show();
        window.activate();
        let background = self.main_background();
        let app = self.clone();
        self.environment_async(Box::new(move |environment| {
            let failed = {
                let app = app.clone();
                let window = window.clone();
                move |e: windows::core::Error| {
                    // No usable WebView2: drop the empty window so the next show tries again.
                    log::error("ui", "main window: WebView2 init failed", Some(&e));
                    *app.environment.borrow_mut() = None;
                    if app.main.borrow().as_ref().is_some_and(|m| Rc::ptr_eq(m, &window)) {
                        app.destroy_main();
                        app.show_web_view_failed();
                    }
                }
            };
            match environment {
                Ok(environment) if !window.is_disposed() => pane.initialize_async(
                    &environment,
                    window.handle(),
                    "index.html",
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

    pub(super) fn hide_main(&self) {
        let Some(window) = self.main.borrow().clone() else {
            return;
        };
        if !self.main_shown.get() {
            return;
        }
        if window.window_state() == FormWindowState::Normal {
            self.main_position.set(Some(window.location()));
        }
        log::info("ui", "main window: hide");
        // A hotkey being recorded on the page ends with it.
        self.hotkeys.pause(false);
        self.post_visibility(window.pane(), false);
        self.main_shown.set(false);
        window.hide();
        window.pane().set_visible(false);
        self.suspend_pending.set(true);
        self.hide_timer.start(SUSPEND_AFTER_MS, |app| app.on_hide_timer());
    }

    // Suspends the hidden page after SUSPEND_AFTER and destroys the window after DESTROY_AFTER.
    fn on_hide_timer(&self) {
        self.hide_timer.stop();
        let Some(window) = self.main.borrow().clone() else {
            return;
        };
        if self.main_shown.get() {
            return;
        }
        if self.suspend_pending.get() {
            self.suspend_pending.set(false);
            self.hide_timer.start(DESTROY_AFTER_MS - SUSPEND_AFTER_MS, |app| app.on_hide_timer());
            log::info("ui", "main window: suspend page");
            window.pane().suspend_async();
            return;
        }
        self.destroy_main();
    }

    // Minimized: the page stops rendering and is suspended after SUSPEND_AFTER, as when hidden, but the window stays.
    fn on_main_minimized(&self, minimized: bool) {
        let Some(window) = self.main.borrow().clone() else {
            return;
        };
        if !self.main_shown.get() {
            return;
        }
        self.post_visibility(window.pane(), !minimized);
        window.pane().set_visible(!minimized);
        if minimized {
            self.hide_timer.start(SUSPEND_AFTER_MS, |app| app.on_minimized_timer());
        } else {
            self.hide_timer.stop();
            // Messages to the suspended page may have been dropped.
            if window.pane().ready() && self.main_init_sent.get() {
                self.send_main_refresh(window.pane());
            }
        }
    }

    fn on_minimized_timer(&self) {
        self.hide_timer.stop();
        let Some(window) = self.main.borrow().clone() else {
            return;
        };
        if self.main_shown.get() && window.window_state() == FormWindowState::Minimized {
            log::info("ui", "main window: minimized, suspend page");
            window.pane().suspend_async();
        }
    }

    pub(super) fn destroy_main(&self) {
        let Some(window) = self.main.borrow().clone() else {
            return;
        };
        if window.window_state() == FormWindowState::Normal {
            self.main_position.set(Some(window.location()));
        }
        log::info("ui", "main window: destroy");
        self.hotkeys.pause(false);
        *self.main.borrow_mut() = None;
        self.main_shown.set(false);
        self.main_init_sent.set(false);
        self.hide_timer.stop();
        window.destroy();
    }

    fn on_main_height_changed(&self, height_dip: f64) {
        let height = height_dip.clamp(main_window::MIN_HEIGHT_DIP as f64, main_window::MAX_HEIGHT_DIP as f64).round_ties_even();
        if height != self.prefs.borrow().window_height {
            let prefs = self.prefs.borrow().clone();
            self.save_prefs(crate::app_core::settings_store::UiPrefs { window_height: height, ..prefs });
        }
    }

    // A WebView2 process died and the pane is no longer ready: rebuild that window's page.
    pub(super) fn on_pane_failed(&self, pane: &Rc<WebPane>, kind: COREWEBVIEW2_PROCESS_FAILED_KIND) {
        if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
            // The cached environment's browser process is gone: the rebuild creates a new one.
            *self.environment.borrow_mut() = None;
        }
        let failed = pane.clone();
        defer(move || {
            with_app(|app| {
                let is = |window: Option<&Rc<WebPane>>| window.is_some_and(|p| Rc::ptr_eq(p, &failed));
                let main = app.main.borrow().as_ref().map(|m| m.pane().clone());
                let popup = app.popup.borrow().as_ref().map(|p| p.pane().clone());
                let osd = app.osd.borrow().as_ref().map(|o| o.pane().clone());
                let which = if is(main.as_ref()) {
                    "main"
                } else if is(popup.as_ref()) {
                    "popup"
                } else if is(osd.as_ref()) {
                    "osd"
                } else {
                    "stale pane"
                };
                log::warn("ui", format!("WebView2 process failed ({which})"));
                if is(main.as_ref()) {
                    let shown = app.main_shown.get();
                    app.destroy_main();
                    if shown {
                        app.create_main();
                    }
                } else if is(popup.as_ref()) {
                    app.destroy_popup();
                    app.update_popup();
                } else if is(osd.as_ref()) {
                    // The next hotkey creates it again.
                    app.destroy_osd();
                }
            })
        });
    }

    /// Last position, else centred on the primary work area; scaled to that monitor's DPI.
    fn main_bounds(&self) -> Rectangle {
        let position = self.main_position.get();
        let (area, dpi) = match position {
            Some(position) => native_ui::monitor_at(position),
            None => native_ui::primary_monitor(),
        };
        let scale = dpi as f32 / 96.;
        let width = (main_window::WIDTH_DIP as f32 * scale).round_ties_even() as i32;
        let height = (self
            .prefs
            .borrow()
            .window_height
            .clamp(main_window::MIN_HEIGHT_DIP as f64, main_window::MAX_HEIGHT_DIP as f64)
            * scale as f64)
            .round_ties_even() as i32;
        let location = position.unwrap_or(Point { x: area.x + (area.width - width) / 2, y: area.y + (area.height - height) / 2 });
        clamp_to_work_area(Rectangle::new(location.x, location.y, width, height))
    }

    pub(super) fn send_main_init(&self) {
        self.last_sent.borrow_mut().fill(None);
        let session = self.session.borrow().clone();
        let state = session.as_ref().map(|s| s.state());
        let json = self.message("init", |w| {
            MessageWriter::write_locale(w, &self.locale.borrow());
            w.write_start_array("languages");
            for (code, file) in self.locales.files() {
                w.write_start_object(None);
                w.write_string("code", code);
                w.write_string("originalName", &file.original_name);
                w.write_string("engName", &file.eng_name);
                w.write_end_object();
            }
            w.write_end_array();
            let language = self.prefs.borrow().language.clone();
            w.write_string("language", if language == "system" { "" } else { &language });
            w.write_string("windowsLanguageName", &native_ui::native_display_name(&native_ui::user_ui_language()));
            self.write_prefs(w);
            w.write_boolean("startup", startup_registration::is_enabled());
            {
                let prefs = self.prefs.borrow();
                w.write_boolean("speakerSwitch", prefs.speaker_switch);
                w.write_boolean("speakerResume", prefs.speaker_resume);
                w.write_boolean("lowBatteryAlert", prefs.low_battery_alert);
                w.write_boolean("casePopup", prefs.case_popup);
            }
            w.write_boolean("firstRun", !self.prefs.borrow().first_run_done);
            w.write_boolean("adapterUnsupported", self.adapter_unsupported.get());
            w.write_boolean("restartPending", self.restart_pending.get());
            self.write_update(w);
            self.write_devices(w);
            match self.selected() {
                Some(selected) => w.write_string("selected", &mac::format(selected)),
                None => w.write_null("selected"),
            }
            MessageWriter::write_state(w, state.as_deref());
            w.write_string("mic", MessageWriter::camel(self.mic_status.get()));
            MessageWriter::write_mic_extras(w, self.mic_mute.muted());
            MessageWriter::write_mic_catalog(w);
            MessageWriter::write_mic_config(w, "micConfig", &self.settings.mic());
            MessageWriter::write_mixer(w, &self.mixer.devices(), &self.settings, &self.prefs.borrow());
            MessageWriter::write_hotkeys(w, &self.hotkeys, self.settings.hotkeys().sounds);
            w.write_boolean("visible", self.main_shown.get());
        });
        self.post_main(json);
        if let Some(phase) = self.mic_test_phase.get() {
            self.post_mic_test(phase);
        }
        self.main_init_sent.set(true);
        if self.settings_reset_pending.get() {
            self.settings_reset_pending.set(false);
            self.queue_toast("settingsReset", 0, Some("S1"));
        }
        self.send_missed_toasts();
    }

    // Re-show of an initialized page: resends what may have changed while hidden, since hidden sends are dropped.
    fn send_main_refresh(&self, pane: &Rc<WebPane>) {
        self.last_sent.borrow_mut().fill(None);
        self.post_visibility(pane, true);
        let session = self.session.borrow().clone();
        self.send_main_deltas(Dirty::DEVICES | Dirty::SESSION | Dirty::MIC | Dirty::MIXER, session.as_ref());
        self.send_startup_pref();
        self.send_update();
        self.send_adapter();
        self.send_restart();
        self.send_hotkeys();
        // Carries handsFreeApplying, which no other message does: a dropped one leaves the spinner stuck.
        let addresses: Vec<u64> = self.devices.borrow().iter().map(|d| d.address).collect();
        for address in addresses {
            self.send_host_settings(address);
        }
        self.post_main(self.message("accent", |w| MessageWriter::write_accent(w, self.accent.borrow().as_ref())));
        self.post_main(self.message("micConfig", |w| MessageWriter::write_mic_config(w, "config", &self.settings.mic())));
        let stages = self.mic_stages.borrow().clone();
        for stage in stages.into_iter().flatten() {
            self.post_main(stage);
        }
        // A playing/done message dropped while hidden would otherwise leave the test button stuck.
        self.post_mic_test(self.mic_test_phase.get().unwrap_or("done"));
        self.send_missed_toasts();
    }

    fn selected(&self) -> Option<u64> {
        if let Some(session) = self.session.borrow().as_ref() {
            return Some(session.address());
        }
        let last = self.connections.last_used();
        let devices = self.devices.borrow();
        if devices.iter().any(|d| d.address == last) {
            return Some(last);
        }
        devices.first().map(|d| d.address)
    }

    pub(super) fn write_prefs(&self, w: &mut JsonWriter) {
        let prefs = self.prefs.borrow();
        w.write_string("theme", &prefs.theme);
        w.write_boolean("useAccent", prefs.use_accent);
        MessageWriter::write_accent(w, self.accent.borrow().as_ref());
    }

    pub(super) fn post_visibility(&self, pane: &WebPane, visible: bool) {
        pane.post(&self.message("visibility", |w| w.write_boolean("visible", visible)));
    }

    pub(super) fn save_prefs(&self, prefs: crate::app_core::settings_store::UiPrefs) {
        *self.prefs.borrow_mut() = prefs.clone();
        if let Err(e) = self.settings.set_ui(prefs) {
            // Kept for this session; the next successful save writes it.
            log::warn("ui", format!("prefs not saved: {e}"));
        }
    }

    // ---- Nearby popup ----

    pub(super) fn update_popup(self: &Rc<Self>) {
        let count = self.offers.borrow().len();
        let shown = self.popup.borrow().is_some() && !self.popup_parked.get();
        if count == 0 || !self.prefs.borrow().case_popup || !shown && quiet_time() {
            self.park_popup();
            return;
        }
        let Some(window) = self.popup.borrow().clone() else {
            self.create_popup();
            return;
        };
        if !self.popup_parked.get() {
            window.pane().post(&self.offers_message());
            return;
        }
        log::info("ui", format!("popup: reuse ({count} offers)"));
        self.popup_parked.set(false);
        self.popup_timer.stop();
        window.pane().set_visible(true);
        // Full init: a suspended page may have missed labels, prefs or accent sent while parked.
        if window.pane().ready() {
            self.send_popup_init();
        }
        // Card height unchanged since its last report: the page reports no new size, so show at that height.
        if self.popup_height.get() > 0. {
            self.on_popup_size(self.popup_height.get());
        }
    }

    // Hides the popup but keeps its page, so the next case open skips the WebView2 cold start.
    // The empty offers make the page hide its card and report height 0.
    fn park_popup(&self) {
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        if self.popup_parked.get() {
            return;
        }
        log::info("ui", "popup: park");
        self.hide_popup();
        window.pane().post(&self.offers_message());
        self.popup_parked.set(true);
        self.popup_suspend_pending.set(true);
        self.popup_timer.start(SUSPEND_AFTER_MS, |app| app.on_popup_timer());
    }

    fn on_popup_timer(&self) {
        self.popup_timer.stop();
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        if !self.popup_parked.get() {
            return;
        }
        if self.popup_suspend_pending.get() {
            self.popup_suspend_pending.set(false);
            self.popup_timer.start(DESTROY_AFTER_MS - SUSPEND_AFTER_MS, |app| app.on_popup_timer());
            log::info("ui", "popup: suspend page");
            window.pane().set_visible(false);
            window.pane().suspend_async();
            return;
        }
        self.destroy_popup();
    }

    fn create_popup(self: &Rc<Self>) {
        log::info("ui", format!("popup: create ({} offers)", self.offers.borrow().len()));
        let pane = WebPane::new(
            Box::new(|pane, m| with_app(|app| app.on_popup_message(pane, m))),
            Box::new(|pane, kind| with_app(|app| app.on_pane_failed(pane, kind))),
        );
        let window = match PopupWindow::new(self.popup_background(), self.dark(), pane.clone()) {
            Ok(window) => window,
            Err(e) => {
                log::error("ui", "popup: create failed", Some(&e));
                return;
            }
        };
        window.set_scale_changed(Box::new(|| with_app(|app| app.place_popup())));
        window.set_close_requested(Box::new(|| with_app(|app| app.hide_popup())));
        *self.popup.borrow_mut() = Some(window.clone());
        self.popup_shown.set(false);
        self.popup_height.set(0.);
        // Laid out hidden at a typical height; shown once the page reports its card height.
        let (area, dpi) = native_ui::primary_monitor();
        let scale = dpi as f32 / 96.;
        let width = (popup_window::WIDTH_DIP as f32 * scale).round_ties_even() as i32;
        let height = (360. * scale).round_ties_even() as i32;
        window.set_bounds(Rectangle::new(area.right() - width, area.bottom() - height, width, height));
        pane.set_bounds(Rectangle::new(0, 0, width, height));
        let background = self.popup_background();
        let app = self.clone();
        self.environment_async(Box::new(move |environment| {
            let failed = {
                let app = app.clone();
                let window = window.clone();
                move |e: windows::core::Error| {
                    log::error("ui", "popup: WebView2 init failed", Some(&e));
                    *app.environment.borrow_mut() = None;
                    if app.popup.borrow().as_ref().is_some_and(|p| Rc::ptr_eq(p, &window)) {
                        // Dropped so the next offers retry with a new popup.
                        app.destroy_popup();
                        if !app.popup_failure_shown.get() {
                            app.popup_failure_shown.set(true);
                            app.show_web_view_failed();
                        }
                    }
                }
            };
            match environment {
                Ok(environment) if !window.is_disposed() => pane.initialize_async(
                    &environment,
                    window.handle(),
                    "popup.html",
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

    pub(super) fn on_popup_size(&self, height_dip: f64) {
        self.popup_height.set(height_dip);
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        if height_dip <= 0. || self.offers.borrow().is_empty() {
            self.hide_popup();
            return;
        }
        self.place_popup();
        if !self.popup_shown.get() {
            // Full screen may have started while the page was loading.
            if quiet_time() {
                self.park_popup();
                return;
            }
            // Windows often connects the AirPods by itself right after the case opens: an offer gone within
            // POPUP_HOLD_MS never flashes on screen.
            if !self.popup_held.get() {
                // Counted from the first offer: later resizes while the rows fill in must not push it back.
                if !self.popup_hold_timer.is_running() {
                    self.popup_hold_timer.start(POPUP_HOLD_MS, |app| app.on_popup_hold_timer());
                }
                return;
            }
            log::info("ui", "popup: show");
            self.popup_shown.set(true);
            window.show();
            self.post_visibility(window.pane(), true);
            self.host.set_hot_key(true);
        }
    }

    // Bottom-right corner of the primary work area, which excludes the taskbar.
    fn place_popup(&self) {
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        if self.popup_height.get() <= 0. {
            return;
        }
        let (area, dpi) = native_ui::primary_monitor();
        let scale = dpi as f32 / 96.;
        let width = (popup_window::WIDTH_DIP as f32 * scale).round_ties_even() as i32;
        let height = (self.popup_height.get() * scale as f64).ceil() as i32;
        let margin = (popup_window::MARGIN_DIP as f32 * scale).round_ties_even() as i32;
        native_ui::set_bounds(
            window.handle(),
            Rectangle::new(area.right() - margin - width, area.bottom() - margin - height, width, height),
        );
    }

    fn on_popup_hold_timer(&self) {
        self.popup_hold_timer.stop();
        self.popup_held.set(true);
        self.on_popup_size(self.popup_height.get());
    }

    fn hide_popup(&self) {
        self.popup_hold_timer.stop();
        self.popup_held.set(false);
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        if !self.popup_shown.get() {
            return;
        }
        log::info("ui", "popup: hide");
        self.popup_shown.set(false);
        self.host.set_hot_key(false);
        self.post_visibility(window.pane(), false);
        window.hide();
    }

    pub(super) fn destroy_popup(&self) {
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        self.hide_popup();
        log::info("ui", "popup: destroy");
        *self.popup.borrow_mut() = None;
        self.popup_parked.set(false);
        self.popup_timer.stop();
        window.destroy();
    }

    pub(super) fn send_popup_init(&self) {
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        let json = self.message("init", |w| {
            MessageWriter::write_locale(w, &self.locale.borrow());
            self.write_prefs(w);
            w.write_boolean("visible", self.popup_shown.get());
            self.write_offers(w);
        });
        window.pane().post(&json);
    }

    fn offers_message(&self) -> String {
        self.message("offers", |w| self.write_offers(w))
    }

    fn write_offers(&self, w: &mut JsonWriter) {
        w.write_start_array("offers");
        for offer in self.offers.borrow().iter() {
            MessageWriter::write_offer(w, offer);
        }
        w.write_end_array();
    }

    // Win+Shift+A: the hotkey grants this process the foreground, so the popup may take it.
    pub(super) fn focus_popup(&self) {
        let Some(window) = self.popup.borrow().clone() else {
            return;
        };
        if !self.popup_shown.get() {
            return;
        }
        native_ui::set_foreground_window(window.handle());
        window.pane().focus();
        window.pane().post(&self.message("focus", |_| {}));
    }

    // ---- Theme and display ----

    pub(super) fn apply_theme(&self) {
        log::info("ui", format!("theme {}, dark={}", self.prefs.borrow().theme, self.dark()));
        if let Some(main) = self.main.borrow().clone() {
            main.set_theme(self.main_background(), self.dark());
        }
        if let Some(popup) = self.popup.borrow().clone() {
            popup.set_theme(self.popup_background(), self.dark());
        }
        if let Some(osd) = self.osd.borrow().clone() {
            osd.set_theme(self.popup_background(), self.dark());
        }
    }

    /// Only the popup and the notification need this; the main page applied the change itself.
    pub(super) fn send_prefs_to_popup(&self) {
        let json = self.message("prefs", |w| {
            let prefs = self.prefs.borrow();
            w.write_string("theme", &prefs.theme);
            w.write_boolean("useAccent", prefs.use_accent);
        });
        self.post_popups(&json);
    }

    /// Posts `json` to the popup and the notification, where they exist.
    pub(super) fn post_popups(&self, json: &str) {
        if let Some(popup) = self.popup.borrow().clone() {
            popup.pane().post(json);
        }
        if let Some(osd) = self.osd.borrow().clone() {
            osd.pane().post(json);
        }
    }

    // Windows app/taskbar mode or accent colour changed.
    pub(super) fn on_colors_changed(&self) {
        self.light_taskbar.set(windows_theme::taskbar_uses_light());
        let apps_light = windows_theme::apps_use_light();
        if apps_light != self.apps_light.get() {
            self.apps_light.set(apps_light);
            self.apply_theme();
            tray_menu::flush_themes();
        }
        let accent = windows_theme::read_accent();
        if accent != *self.accent.borrow() {
            *self.accent.borrow_mut() = accent.clone();
            let json = self.message("accent", |w| MessageWriter::write_accent(w, accent.as_ref()));
            self.post_main(json.clone());
            self.post_popups(&json);
        }
        self.update_tray();
    }

    pub(super) fn on_display_changed(&self) {
        self.tray_dpi.set(native_ui::primary_monitor().1);
        self.update_tray();
        self.place_popup();
        self.place_osd();
    }
}

/// A full-screen game, video or presentation is in front: a topmost popup there makes Windows compose it, which costs
/// the game frames, and Windows holds its own notifications back too.
fn quiet_time() -> bool {
    use windows::Win32::UI::Shell::{
        QUNS_APP, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
    };
    // QUNS_APP: a full-screen Store app (a video player, for one).
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| {
        state == QUNS_BUSY || state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE || state == QUNS_APP
    })
}

fn clamp_to_work_area(bounds: Rectangle) -> Rectangle {
    let (area, _) = native_ui::monitor_at(Point { x: bounds.x + bounds.width / 2, y: bounds.y + bounds.height / 2 });
    let x = area.left().max(bounds.x.min(area.right() - bounds.width));
    let y = area.top().max(bounds.y.min(area.bottom() - bounds.height));
    Rectangle::new(x, y, bounds.width, bounds.height)
}
