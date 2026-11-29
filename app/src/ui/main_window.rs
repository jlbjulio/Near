//! The main window, a raw Win32 window; the members TrayApp uses (show, hide, activate, bounds, window state...) are
//! methods here.
use crate::ui::native_ui::{self, Color, FormWindowState, Point, Rectangle, WindowProc};
use crate::ui::web_pane::WebPane;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::{HDC, InvalidateRect},
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

pub const WIDTH_DIP: i32 = 400;
pub const MIN_HEIGHT_DIP: i32 = 480;
pub const MAX_HEIGHT_DIP: i32 = 960;
const RESIZE_STRIP_DIP: i32 = 4;

type Listener<T> = RefCell<Option<Rc<dyn Fn(T)>>>;

/// The main window: no title bar or frame (the page draws its own), Windows 11 round corners and shadow by DWM,
/// 400 DIPs wide, 480 to 960 DIPs tall, resizable vertically only from a thin strip at the top and bottom edge
/// (the page covers everything else, so the strips are the only area that sees WM_NCHITTEST).
pub struct MainWindow {
    hwnd: Cell<HWND>,
    pane: Rc<WebPane>,
    background: Cell<Color>,
    disposed: Cell<bool>,
    close_requested: RefCell<Option<Rc<dyn Fn()>>>,
    height_changed: Listener<f64>,
    minimized_changed: Listener<bool>,
    minimized: Cell<bool>,
    deactivated_at: Cell<Option<Instant>>,
}

impl MainWindow {
    pub fn new(
        bounds: Rectangle,
        background: Color,
        dark: bool,
        title: &str,
        icon: HICON,
        pane: Rc<WebPane>,
    ) -> windows::core::Result<Rc<MainWindow>> {
        let window = Rc::new(MainWindow {
            hwnd: Cell::new(HWND::default()),
            pane,
            background: Cell::new(background),
            disposed: Cell::new(false),
            close_requested: RefCell::new(None),
            height_changed: RefCell::new(None),
            minimized_changed: RefCell::new(None),
            minimized: Cell::new(false),
            deactivated_at: Cell::new(None),
        });
        // FormBorderStyle.Sizable without the maximize box; WinForms adds the clip styles and WS_EX_APPWINDOW.
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        let weak: std::rc::Weak<dyn WindowProc> = Rc::downgrade(&window) as _;
        let hwnd = native_ui::create_window(w!("Near.Main"), WS_EX_APPWINDOW.0, style.0, title, bounds, weak)?;
        window.hwnd.set(hwnd);
        unsafe {
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(icon.0 as isize)));
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(icon.0 as isize)));
        }
        // OnHandleCreated.
        native_ui::set_window_int(hwnd, native_ui::DWMWA_WINDOW_CORNER_PREFERENCE, native_ui::DWMWCP_ROUND);
        native_ui::set_window_int(hwnd, native_ui::DWMWA_USE_IMMERSIVE_DARK_MODE, dark as i32);
        // CreateWindowExW sizes the frame with wParam 0, which keeps Windows' title bar: recalculated without it.
        unsafe {
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        window.pane.set_bounds(window.pane_bounds());
        Ok(window)
    }

    pub fn pane(&self) -> &Rc<WebPane> {
        &self.pane
    }

    pub fn handle(&self) -> HWND {
        self.hwnd.get()
    }

    /// Close button, Alt+F4, the taskbar's Close or an outside WM_CLOSE: the app hides the window instead.
    /// Single subscriber (TrayApp).
    pub fn set_close_requested(&self, handler: Box<dyn Fn()>) {
        *self.close_requested.borrow_mut() = Some(Rc::from(handler));
    }

    /// The user finished resizing; new height in DIPs. Single subscriber (TrayApp).
    pub fn set_height_changed(&self, handler: Box<dyn Fn(f64)>) {
        *self.height_changed.borrow_mut() = Some(Rc::from(handler));
    }

    /// Minimized (true) or restored (false). Single subscriber (TrayApp).
    pub fn set_minimized_changed(&self, handler: Box<dyn Fn(bool)>) {
        *self.minimized_changed.borrow_mut() = Some(Rc::from(handler));
    }

    /// In the foreground, or it was until the click on the tray icon that is being handled: the click activates the
    /// taskbar first.
    pub fn was_foreground(&self) -> bool {
        const TRAY_CLICK: Duration = Duration::from_millis(500);
        native_ui::is_foreground_window(self.handle())
            || self.deactivated_at.get().is_some_and(|at| at.elapsed() < TRAY_CLICK)
    }

    fn dpi_scale(&self) -> f32 {
        native_ui::get_dpi_for_window(self.handle()) as f32 / 96.0
    }

    pub fn set_theme(&self, background: Color, dark: bool) {
        self.background.set(background);
        self.pane.set_background(background);
        unsafe {
            let _ = InvalidateRect(Some(self.handle()), None, true);
        }
        native_ui::set_window_int(self.handle(), native_ui::DWMWA_USE_IMMERSIVE_DARK_MODE, dark as i32);
    }

    /// Destroys the window for real (exit, language switch, hidden too long).
    pub fn destroy(&self) {
        self.pane.dispose();
        self.disposed.set(true);
        unsafe {
            let _ = DestroyWindow(self.handle());
        }
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.get()
    }

    /// Resizes to fit the page's content (DIPs, without the resize strips); see `set_height_dip`.
    pub fn fit_content_height(&self, content_dip: f64) {
        self.set_height_dip(content_dip + 2.0 * RESIZE_STRIP_DIP as f64);
    }

    /// Sets the window height in DIPs within the height limits and the work area, keeping the window's centre. Not
    /// saved as the user's height.
    pub fn set_height_dip(&self, height_dip: f64) {
        if self.window_state() != FormWindowState::Normal {
            return;
        }
        let (area, _) = native_ui::window_monitor(self.handle());
        let bounds = self.bounds();
        let dip = height_dip.clamp(MIN_HEIGHT_DIP as f64, MAX_HEIGHT_DIP as f64);
        let height = ((dip * self.dpi_scale() as f64).ceil() as i32).min(area.height);
        let top = (bounds.y - (height - bounds.height) / 2).clamp(area.top(), area.bottom() - height);
        native_ui::set_bounds(self.handle(), Rectangle::new(bounds.x, top, bounds.width, height));
    }

    pub fn begin_drag(&self) {
        native_ui::release_capture();
        native_ui::send_message(self.handle(), native_ui::WM_NC_L_BUTTON_DOWN, native_ui::HT_CAPTION as usize, 0);
    }

    /// Form.Show: shown and activated.
    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.handle(), SW_SHOW);
        }
    }

    pub fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.handle(), SW_HIDE);
        }
    }

    /// Form.Activate: brings the window to the foreground.
    pub fn activate(&self) {
        native_ui::set_foreground_window(self.handle());
    }

    pub fn bounds(&self) -> Rectangle {
        native_ui::window_bounds(self.handle())
    }

    pub fn set_bounds(&self, bounds: Rectangle) {
        native_ui::set_bounds(self.handle(), bounds);
    }

    pub fn location(&self) -> Point {
        self.bounds().location()
    }

    pub fn window_state(&self) -> FormWindowState {
        unsafe {
            if IsIconic(self.handle()).as_bool() {
                FormWindowState::Minimized
            } else if IsZoomed(self.handle()).as_bool() {
                FormWindowState::Maximized
            } else {
                FormWindowState::Normal
            }
        }
    }

    pub fn set_window_state(&self, state: FormWindowState) {
        let command = match state {
            FormWindowState::Normal => SW_NORMAL,
            FormWindowState::Minimized => SW_MINIMIZE,
            FormWindowState::Maximized => SW_MAXIMIZE,
        };
        unsafe {
            let _ = ShowWindow(self.handle(), command);
        }
    }

    fn strip(&self) -> i32 {
        (RESIZE_STRIP_DIP as f32 * self.dpi_scale()).round() as i32
    }

    fn pane_bounds(&self) -> Rectangle {
        let strip = self.strip();
        let bounds = self.bounds();
        Rectangle::new(0, strip, bounds.width, (bounds.height - 2 * strip).max(0))
    }
}

impl WindowProc for MainWindow {
    fn wnd_proc(&self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if self.hwnd.get().is_invalid() {
            // Messages sent while CreateWindowExW runs.
            self.hwnd.set(hwnd);
        }
        match msg {
            // The whole window is client area.
            native_ui::WM_NC_CALC_SIZE if wparam.0 != 0 => Some(LRESULT(0)),
            native_ui::WM_NC_HIT_TEST => {
                let bounds = self.bounds();
                let y = ((lparam.0 >> 16) as i16) as i32 - bounds.y;
                let strip = self.strip();
                let hit = if y < strip {
                    native_ui::HT_TOP
                } else if y >= bounds.height - strip {
                    native_ui::HT_BOTTOM
                } else {
                    native_ui::HT_CLIENT
                };
                Some(LRESULT(hit))
            }
            native_ui::WM_GET_MIN_MAX_INFO => {
                let scale = native_ui::get_dpi_for_window(hwnd) as f32 / 96.0;
                let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                let width = (WIDTH_DIP as f32 * scale).round() as i32;
                info.ptMinTrackSize = POINT { x: width, y: (MIN_HEIGHT_DIP as f32 * scale).round() as i32 };
                info.ptMaxTrackSize = POINT { x: width, y: (MAX_HEIGHT_DIP as f32 * scale).round() as i32 };
                Some(LRESULT(0))
            }
            native_ui::WM_DPI_CHANGED => {
                let r = unsafe { *(lparam.0 as *const RECT) };
                native_ui::set_bounds(hwnd, Rectangle::from_ltrb(r.left, r.top, r.right, r.bottom));
                Some(LRESULT(0))
            }
            native_ui::WM_EXIT_SIZE_MOVE => {
                let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
                let handler = self.height_changed.borrow().clone();
                if let Some(handler) = handler {
                    handler(self.bounds().height as f64 / self.dpi_scale() as f64);
                }
                Some(result)
            }
            // OnFormClosing: only destroy() really closes it; TrayApp keeps using the window otherwise.
            WM_CLOSE => {
                let handler = self.close_requested.borrow().clone();
                if let Some(handler) = handler {
                    handler();
                }
                Some(LRESULT(0))
            }
            // OnResize.
            WM_SIZE => {
                self.pane.set_bounds(self.pane_bounds());
                let minimized = wparam.0 == SIZE_MINIMIZED as usize;
                if minimized != self.minimized.replace(minimized) {
                    let handler = self.minimized_changed.borrow().clone();
                    if let Some(handler) = handler {
                        handler(minimized);
                    }
                }
                None
            }
            // OnMove.
            WM_MOVE => {
                self.pane.notify_moved();
                None
            }
            // OnActivated.
            WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 != WA_INACTIVE => {
                self.deactivated_at.set(None);
                self.pane.focus();
                None
            }
            WM_ACTIVATE => {
                self.deactivated_at.set(Some(Instant::now()));
                None
            }
            WM_ERASEBKGND => Some(native_ui::erase_background(hwnd, HDC(wparam.0 as *mut _), self.background.get())),
            _ => None,
        }
    }
}
