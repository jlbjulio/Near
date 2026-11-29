//! The page origin is served from the assets embedded in the exe (build.rs `WEB` table) through
//! WebResourceRequested.
use crate::app_core::log;
use crate::ui::native_ui::{Color, Rectangle};
use crate::ui::protocol::PageMessage;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::atomic::{AtomicBool, Ordering},
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{Foundation::*, UI::Shell::SHCreateMemStream},
    core::{HSTRING, Interface, PWSTR},
};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

const HOST_NAME: &str = "app.near";

/// One WebView2 controller in a host window, showing a page of the embedded web UI through https://app.near/.
/// Messages from the page arrive on the UI thread; `post` drops messages until the page has sent "ready".
pub struct WebPane {
    this: Weak<WebPane>,
    on_message: Box<dyn Fn(&Rc<WebPane>, PageMessage)>,
    on_failed: Box<dyn Fn(&Rc<WebPane>, COREWEBVIEW2_PROCESS_FAILED_KIND)>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    bounds: Cell<Rectangle>,
    visible: Cell<bool>,
    disposed: Cell<bool>,
    ready: Cell<bool>,
}

impl WebPane {
    pub fn new(
        on_message: Box<dyn Fn(&Rc<WebPane>, PageMessage)>,
        on_failed: Box<dyn Fn(&Rc<WebPane>, COREWEBVIEW2_PROCESS_FAILED_KIND)>,
    ) -> Rc<WebPane> {
        Rc::new_cyclic(|this| WebPane {
            this: this.clone(),
            on_message,
            on_failed,
            controller: RefCell::new(None),
            bounds: Cell::new(Rectangle::default()),
            visible: Cell::new(true),
            disposed: Cell::new(false),
            ready: Cell::new(false),
        })
    }

    /// The page sent "ready" (it has its listener and waits for init).
    pub fn ready(&self) -> bool {
        self.ready.get()
    }

    /// One environment per process; user data in %LOCALAPPDATA%\Near\WebView2. `completed` runs on the UI thread.
    pub fn create_environment(completed: Box<dyn FnOnce(windows::core::Result<ICoreWebView2Environment>)>) {
        let folder = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default().join("Near").join("WebView2");
        let options: ICoreWebView2EnvironmentOptions = CoreWebView2EnvironmentOptions::default().into();
        // Shared between the handler and the synchronous-failure path: whichever runs first takes it.
        let completed = Rc::new(RefCell::new(Some(completed)));
        let on_done = completed.clone();
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, environment| {
            if let Some(done) = on_done.borrow_mut().take() {
                done(result.and_then(|_| environment.ok_or_else(|| E_POINTER.into())));
            }
            Ok(())
        }));
        let started = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(None, &HSTRING::from(folder.as_os_str()), &options, &handler)
        };
        if let Err(e) = started {
            if let Some(done) = completed.borrow_mut().take() {
                done(Err(e));
            }
        }
    }

    /// Creates the controller in `parent` and navigates to `page` (e.g. "index.html"). `completed` gets Ok once the
    /// navigation started, or the error that stopped it.
    pub fn initialize_async(
        &self,
        environment: &ICoreWebView2Environment,
        parent: HWND,
        page: &str,
        background: Color,
        completed: Box<dyn FnOnce(windows::core::Result<()>)>,
    ) {
        let completed = Rc::new(RefCell::new(Some(completed)));
        let finish = {
            let completed = completed.clone();
            move |result: windows::core::Result<()>| {
                if let Some(done) = completed.borrow_mut().take() {
                    done(result);
                }
            }
        };
        let start = || -> windows::core::Result<()> {
            let environment10: ICoreWebView2Environment10 = environment.cast()?;
            let options = unsafe { environment10.CreateCoreWebView2ControllerOptions()? };
            unsafe { options.cast::<ICoreWebView2ControllerOptions3>()?.SetDefaultBackgroundColor(color(background))? };
            let this = self.this.clone();
            let environment = environment.clone();
            let page = page.to_owned();
            let finish = finish.clone();
            let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
                let outcome = result
                    .and_then(|_| controller.ok_or_else(|| E_POINTER.into()))
                    .and_then(|controller| match this.upgrade() {
                        Some(pane) => pane.attach(&environment, controller, &page),
                        None => unsafe { controller.Close() },
                    });
                finish(outcome);
                Ok(())
            }));
            unsafe { environment10.CreateCoreWebView2ControllerWithOptions(parent, &options, &handler) }
        };
        if let Err(e) = start() {
            finish(Err(e));
        }
    }

    // The rest of InitializeAsync, after the controller exists.
    fn attach(&self, environment: &ICoreWebView2Environment, controller: ICoreWebView2Controller, page: &str) -> windows::core::Result<()> {
        if self.disposed.get() {
            return unsafe { controller.Close() };
        }
        *self.controller.borrow_mut() = Some(controller.clone());
        unsafe {
            controller.cast::<ICoreWebView2Controller4>()?.SetAllowExternalDrop(false)?;
            controller.SetBounds(rect(self.bounds.get()))?;
            controller.SetIsVisible(self.visible.get())?;
            let core = controller.CoreWebView2()?;
            let settings = core.Settings()?;
            settings.SetAreDevToolsEnabled(cfg!(debug_assertions))?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetIsZoomControlEnabled(false)?;
            settings.cast::<ICoreWebView2Settings5>()?.SetIsPinchZoomEnabled(false)?;
            settings.cast::<ICoreWebView2Settings6>()?.SetIsSwipeNavigationEnabled(false)?;
            settings.cast::<ICoreWebView2Settings3>()?.SetAreBrowserAcceleratorKeysEnabled(false)?;
            let settings4 = settings.cast::<ICoreWebView2Settings4>()?;
            settings4.SetIsGeneralAutofillEnabled(false)?;
            settings4.SetIsPasswordAutosaveEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.cast::<ICoreWebView2Settings9>()?.SetIsNonClientRegionSupportEnabled(false)?;
            // SmartScreen would send the page's URLs to Microsoft; the only network call Near makes is the update check.
            settings.cast::<ICoreWebView2Settings8>()?.SetIsReputationCheckingRequired(false)?;
            let mut token = 0i64;
            core.AddWebResourceRequestedFilter(
                &HSTRING::from(format!("https://{HOST_NAME}/*")),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            )?;
            let env = environment.clone();
            core.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        serve(&env, &args)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            core.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            // Only the embedded pages may load: a link or script can't take the pane to another origin.
            core.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        let uri = take_pwstr(uri);
                        if !own_origin(&uri) {
                            blocked("navigation", &uri);
                            args.SetCancel(true)?;
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let this = self.this.clone();
            core.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                    if let (Some(pane), Some(args)) = (this.upgrade(), args) {
                        let mut source = PWSTR::null();
                        args.Source(&mut source)?;
                        let source = take_pwstr(source);
                        if own_origin(&source) {
                            pane.on_web_message(&args);
                        } else {
                            blocked("page message", &source);
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let this = self.this.clone();
            let page_name = page.to_owned();
            core.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    args.ProcessFailedKind(&mut kind)?;
                    let mut reason = COREWEBVIEW2_PROCESS_FAILED_REASON::default();
                    if let Ok(args2) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
                        let _ = args2.Reason(&mut reason);
                    }
                    log::warn(
                        "ui",
                        &format!("WebView2 {page_name} process failed: {} {}", kind_name(kind), reason_name(reason)),
                    );
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    {
                        if let Some(pane) = this.upgrade() {
                            // Before the host's posted rebuild: nothing queued earlier may post to the dead webview.
                            pane.ready.set(false);
                            (pane.on_failed)(&pane, kind);
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            core.Navigate(&HSTRING::from(format!("https://{HOST_NAME}/{page}")))
        }
    }

    pub fn post(&self, json: &str) {
        if !self.ready.get() {
            return;
        }
        if let Some(controller) = self.controller.borrow().as_ref() {
            if let Err(e) = unsafe { controller.CoreWebView2().and_then(|core| core.PostWebMessageAsJson(&HSTRING::from(json))) } {
                log::warn("ui", &format!("page message not posted: {e}"));
            }
        }
    }

    pub fn set_bounds(&self, bounds: Rectangle) {
        self.bounds.set(bounds);
        if let Some(controller) = self.controller.borrow().as_ref() {
            unsafe {
                let _ = controller.SetBounds(rect(bounds));
            }
        }
    }

    /// Hidden = no rendering; showing again also resumes a suspended page.
    pub fn set_visible(&self, visible: bool) {
        self.visible.set(visible);
        if let Some(controller) = self.controller.borrow().as_ref() {
            unsafe {
                let _ = controller.SetIsVisible(visible);
            }
        }
    }

    /// Suspends the hidden page's script and timers (frees memory); a later `set_visible(true)` resumes it.
    pub fn suspend_async(&self) {
        let Some(controller) = self.controller.borrow().clone() else { return };
        let mut visible = true.into();
        if unsafe { controller.IsVisible(&mut visible) }.is_err() || visible.as_bool() {
            return;
        }
        let handler = TrySuspendCompletedHandler::create(Box::new(|result, _| {
            if let Err(e) = result {
                not_suspended(&e);
            }
            Ok(())
        }));
        if let Err(e) = unsafe { controller.CoreWebView2().and_then(|c| c.cast::<ICoreWebView2_3>()).and_then(|c| c.TrySuspend(&handler)) } {
            not_suspended(&e);
        }
    }

    pub fn set_background(&self, background: Color) {
        if let Some(controller) = self.controller.borrow().as_ref() {
            unsafe {
                let _ = controller.cast::<ICoreWebView2Controller2>().and_then(|c| c.SetDefaultBackgroundColor(color(background)));
            }
        }
    }

    pub fn focus(&self) {
        if let Some(controller) = self.controller.borrow().as_ref() {
            unsafe {
                let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }
    }

    pub fn notify_moved(&self) {
        if let Some(controller) = self.controller.borrow().as_ref() {
            unsafe {
                let _ = controller.NotifyParentWindowPositionChanged();
            }
        }
    }

    pub fn dispose(&self) {
        self.disposed.set(true);
        self.ready.set(false);
        if let Some(controller) = self.controller.borrow_mut().take() {
            unsafe {
                let _ = controller.Close();
            }
        }
    }

    fn on_web_message(&self, args: &ICoreWebView2WebMessageReceivedEventArgs) {
        let mut json = PWSTR::null();
        if unsafe { args.WebMessageAsJson(&mut json) }.is_err() {
            return;
        }
        let json = take_pwstr(json);
        let message = match serde_json::from_str::<Option<PageMessage>>(&json) {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(e) => {
                log::warn("ui", &format!("page message not parsed: {e}"));
                return;
            }
        };
        if message.r#type == "ready" {
            self.ready.set(true);
        }
        if let Some(this) = self.this.upgrade() {
            (self.on_message)(&this, message);
        }
    }
}

fn own_origin(uri: &str) -> bool {
    uri.strip_prefix("https://").and_then(|rest| rest.strip_prefix(HOST_NAME)).is_some_and(|rest| rest.starts_with('/'))
}

// Logged once per process: a misbehaving page could otherwise flood the log.
fn blocked(what: &str, uri: &str) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        log::warn("ui", &format!("{what} from outside https://{HOST_NAME}/ blocked: {uri}"));
    }
}

// Not suspendable right now; it stays hidden, which is enough.
fn not_suspended(e: &windows::core::Error) {
    log::info("ui", &format!("page not suspended: {}", e.message()));
}

/// Answers a request for https://app.near/<path> from the embedded assets (404 when there is none).
fn serve(environment: &ICoreWebView2Environment, args: &ICoreWebView2WebResourceRequestedEventArgs) -> windows::core::Result<()> {
    let mut uri = PWSTR::null();
    unsafe { args.Request()?.Uri(&mut uri)? };
    let uri = take_pwstr(uri);
    let path = uri
        .strip_prefix(&format!("https://{HOST_NAME}/"))
        .unwrap_or_default()
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let asset = embedded::WEB.iter().find(|(name, _)| *name == path);
    let response = unsafe {
        match asset {
            Some((name, bytes)) => {
                let stream = SHCreateMemStream(Some(bytes));
                environment.CreateWebResourceResponse(
                    stream.as_ref(),
                    200,
                    &HSTRING::from("OK"),
                    &HSTRING::from(format!("Content-Type: {}", mime(name))),
                )?
            }
            None => environment.CreateWebResourceResponse(None, 404, &HSTRING::from("Not Found"), &HSTRING::new())?,
        }
    };
    unsafe { args.SetResponse(&response) }
}

fn mime(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn rect(r: Rectangle) -> RECT {
    RECT { left: r.left(), top: r.top(), right: r.right(), bottom: r.bottom() }
}

fn color(c: Color) -> COREWEBVIEW2_COLOR {
    COREWEBVIEW2_COLOR { A: c.a, R: c.r, G: c.g, B: c.b }
}

fn kind_name(kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> String {
    let name = match kind.0 {
        0 => "BrowserProcessExited",
        1 => "RenderProcessExited",
        2 => "RenderProcessUnresponsive",
        3 => "FrameRenderProcessExited",
        4 => "UtilityProcessExited",
        5 => "SandboxHelperProcessExited",
        6 => "GpuProcessExited",
        7 => "PpapiPluginProcessExited",
        8 => "PpapiBrokerProcessExited",
        9 => "UnknownProcessExited",
        other => return other.to_string(),
    };
    name.to_owned()
}

fn reason_name(reason: COREWEBVIEW2_PROCESS_FAILED_REASON) -> String {
    let name = match reason.0 {
        0 => "Unexpected",
        1 => "Unresponsive",
        2 => "Terminated",
        3 => "Crashed",
        4 => "LaunchFailed",
        5 => "OutOfMemory",
        6 => "ProfileDeleted",
        other => return other.to_string(),
    };
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::own_origin;

    #[test]
    fn only_the_embedded_origin_is_trusted() {
        assert!(own_origin("https://app.near/index.html"));
        assert!(own_origin("https://app.near/"));
        for uri in ["https://app.near", "https://app.near.evil.com/", "https://app.near@evil.com/", "http://app.near/", "about:blank"] {
            assert!(!own_origin(uri), "{uri}");
        }
    }
}
