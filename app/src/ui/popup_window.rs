//! The popup window (nearby popup and hotkey notification), a raw Win32 window; the members TrayApp uses (show, hide, bounds...) are methods here.
use crate::ui::native_ui::{self, Color, Rectangle, WindowProc};
use crate::ui::web_pane::WebPane;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::{HDC, InvalidateRect},
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

pub const WIDTH_DIP: i32 = 320;
pub const MARGIN_DIP: i32 = 12;

/// The nearby popup and the hotkey notification: a topmost tool window that never activates on show or click (only
/// Win+Shift+A activates the popup), no frame, DWM round corners and shadow. The host sizes and places it.
pub struct PopupWindow {
    hwnd: Cell<HWND>,
    pane: Rc<WebPane>,
    background: Cell<Color>,
    disposed: Cell<bool>,
    scale_changed: RefCell<Option<Rc<dyn Fn()>>>,
    close_requested: RefCell<Option<Rc<dyn Fn()>>>,
}

impl PopupWindow {
    pub fn new(background: Color, dark: bool, pane: Rc<WebPane>) -> windows::core::Result<Rc<PopupWindow>> {
        let window = Rc::new(PopupWindow {
            hwnd: Cell::new(HWND::default()),
            pane,
            background: Cell::new(background),
            disposed: Cell::new(false),
            scale_changed: RefCell::new(None),
            close_requested: RefCell::new(None),
        });
        // A thick frame (removed again by WM_NCCALCSIZE) is what gives the window its DWM shadow.
        let style = native_ui::WS_POPUP | native_ui::WS_THICK_FRAME | (WS_CLIPCHILDREN | WS_CLIPSIBLINGS).0;
        let ex_style = native_ui::WS_EX_NO_ACTIVATE | native_ui::WS_EX_TOOL_WINDOW | native_ui::WS_EX_TOPMOST;
        let weak: std::rc::Weak<dyn WindowProc> = Rc::downgrade(&window) as _;
        let hwnd = native_ui::create_window(w!("Near.Popup"), ex_style, style, "", Rectangle::default(), weak)?;
        window.hwnd.set(hwnd);
        // OnHandleCreated.
        native_ui::set_window_int(hwnd, native_ui::DWMWA_WINDOW_CORNER_PREFERENCE, native_ui::DWMWCP_ROUND);
        native_ui::set_window_int(hwnd, native_ui::DWMWA_USE_IMMERSIVE_DARK_MODE, dark as i32);
        Ok(window)
    }

    pub fn pane(&self) -> &Rc<WebPane> {
        &self.pane
    }

    pub fn handle(&self) -> HWND {
        self.hwnd.get()
    }

    /// The window moved to a monitor with another DPI; the host places it again. Single subscriber (TrayApp).
    pub fn set_scale_changed(&self, handler: Box<dyn Fn()>) {
        *self.scale_changed.borrow_mut() = Some(Rc::from(handler));
    }

    /// Alt+F4 or an outside WM_CLOSE: the app hides the window instead. Single subscriber (TrayApp).
    pub fn set_close_requested(&self, handler: Box<dyn Fn()>) {
        *self.close_requested.borrow_mut() = Some(Rc::from(handler));
    }

    pub fn set_theme(&self, background: Color, dark: bool) {
        self.background.set(background);
        self.pane.set_background(background);
        unsafe {
            let _ = InvalidateRect(Some(self.handle()), None, true);
        }
        native_ui::set_window_int(self.handle(), native_ui::DWMWA_USE_IMMERSIVE_DARK_MODE, dark as i32);
    }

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

    /// Form.Show with ShowWithoutActivation: shown without taking the focus.
    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.handle(), SW_SHOWNOACTIVATE);
        }
    }

    pub fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.handle(), SW_HIDE);
        }
    }

    pub fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.handle()).as_bool() }
    }

    pub fn bounds(&self) -> Rectangle {
        native_ui::window_bounds(self.handle())
    }

    pub fn set_bounds(&self, bounds: Rectangle) {
        native_ui::set_bounds(self.handle(), bounds);
    }

    fn invoke(handler: &RefCell<Option<Rc<dyn Fn()>>>) {
        let handler = handler.borrow().clone();
        if let Some(handler) = handler {
            handler();
        }
    }
}

impl WindowProc for PopupWindow {
    fn wnd_proc(&self, hwnd: HWND, msg: u32, wparam: WPARAM, _lparam: LPARAM) -> Option<LRESULT> {
        if self.hwnd.get().is_invalid() {
            // Messages sent while CreateWindowExW runs.
            self.hwnd.set(hwnd);
        }
        match msg {
            native_ui::WM_NC_CALC_SIZE if wparam.0 != 0 => Some(LRESULT(0)),
            native_ui::WM_NC_HIT_TEST => Some(LRESULT(native_ui::HT_CLIENT)),
            native_ui::WM_MOUSE_ACTIVATE => Some(LRESULT(native_ui::MA_NO_ACTIVATE)),
            native_ui::WM_DPI_CHANGED => {
                Self::invoke(&self.scale_changed);
                Some(LRESULT(0))
            }
            // OnFormClosing (UserClosing, TaskManagerClosing).
            WM_CLOSE => {
                Self::invoke(&self.close_requested);
                Some(LRESULT(0))
            }
            // OnResize.
            WM_SIZE => {
                let bounds = self.bounds();
                self.pane.set_bounds(Rectangle::new(0, 0, bounds.width, bounds.height));
                None
            }
            // OnMove.
            WM_MOVE => {
                self.pane.notify_moved();
                None
            }
            WM_ERASEBKGND => Some(native_ui::erase_background(hwnd, HDC(wparam.0 as *mut _), self.background.get())),
            _ => None,
        }
    }
}
