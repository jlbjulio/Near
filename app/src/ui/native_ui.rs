//! Win32 calls of the UI host, plus the value types
//! (Rectangle, Point, Color, FormWindowState) and the window-procedure plumbing the UI's raw Win32 windows share.
use std::rc::Weak;
use windows::{
    Win32::{
        Foundation::*,
        Globalization::*,
        Graphics::{Dwm::*, Gdi::*},
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR},
};

pub const WM_SETTING_CHANGE: u32 = 0x001A;
pub const WM_DISPLAY_CHANGE: u32 = 0x007E;
pub const WM_GET_MIN_MAX_INFO: u32 = 0x0024;
pub const WM_NC_CALC_SIZE: u32 = 0x0083;
pub const WM_NC_HIT_TEST: u32 = 0x0084;
pub const WM_NC_L_BUTTON_DOWN: u32 = 0x00A1;
pub const WM_HOT_KEY: u32 = 0x0312;
pub const WM_EXIT_SIZE_MOVE: u32 = 0x0232;
pub const WM_DPI_CHANGED: u32 = 0x02E0;
pub const WM_DWM_COLORIZATION_COLOR_CHANGED: u32 = 0x0320;
pub const WM_MOUSE_ACTIVATE: u32 = 0x0021;

pub const HT_CLIENT: isize = 1;
pub const HT_CAPTION: isize = 2;
pub const HT_TOP: isize = 12;
pub const HT_BOTTOM: isize = 15;
pub const MA_NO_ACTIVATE: isize = 3;

pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_THICK_FRAME: u32 = 0x0004_0000;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WS_EX_TOOL_WINDOW: u32 = 0x0000_0080;
pub const WS_EX_NO_ACTIVATE: u32 = 0x0800_0000;

pub const SM_CX_SM_ICON: i32 = 49;

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CTRL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NO_REPEAT: u32 = 0x4000;

pub const DWMWA_USE_IMMERSIVE_DARK_MODE: i32 = 20;
pub const DWMWA_WINDOW_CORNER_PREFERENCE: i32 = 33;
/// A cloaked window stays shown (its content keeps painting) but DWM draws nothing of it, frame included.
pub const DWMWA_CLOAK: i32 = 13;
pub const DWMWCP_ROUND: i32 = 2;

const MUI_LANGUAGE_NAME: u32 = 0x8;
const LOCALE_S_NATIVE_DISPLAY_NAME: u32 = 0x73;

/// System.Drawing.Point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// System.Drawing.Rectangle: position and size in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rectangle {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rectangle {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self { x, y, width, height }
    }

    pub const fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self::new(left, top, right - left, bottom - top)
    }

    pub const fn left(&self) -> i32 {
        self.x
    }

    pub const fn top(&self) -> i32 {
        self.y
    }

    pub const fn right(&self) -> i32 {
        self.x + self.width
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.height
    }

    pub const fn location(&self) -> Point {
        Point { x: self.x, y: self.y }
    }
}

/// System.Drawing.Color (ARGB).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Color {
    pub a: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const fn from_argb(a: u8, r: u8, g: u8, b: u8) -> Self {
        Self { a, r, g, b }
    }

    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::from_argb(255, r, g, b)
    }

    pub(crate) const fn colorref(self) -> COLORREF {
        COLORREF(self.r as u32 | (self.g as u32) << 8 | (self.b as u32) << 16)
    }
}

/// System.Windows.Forms.FormWindowState.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormWindowState {
    Normal = 0,
    Minimized = 1,
    Maximized = 2,
}

pub fn release_capture() -> bool {
    unsafe { ReleaseCapture().is_ok() }
}

pub fn send_message(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))).0 }
}

pub fn register_hot_key(hwnd: HWND, id: i32, modifiers: u32, vk: u32) -> bool {
    unsafe { RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(modifiers), vk).is_ok() }
}

pub fn unregister_hot_key(hwnd: HWND, id: i32) -> bool {
    unsafe { UnregisterHotKey(Some(hwnd), id).is_ok() }
}

/// MAPVK_VK_TO_CHAR (2): the unshifted character of a key in the current layout, 0 if none.
pub fn map_virtual_key(code: u32, map_type: u32) -> u32 {
    unsafe { MapVirtualKeyW(code, MAP_VIRTUAL_KEY_TYPE(map_type)) }
}

pub fn set_foreground_window(hwnd: HWND) -> bool {
    unsafe { SetForegroundWindow(hwnd).as_bool() }
}

pub fn is_foreground_window(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd }
}

/// Lets any process (the running instance) take the foreground; called by a second instance before it signals.
pub fn allow_set_foreground_window(process_id: u32) -> bool {
    unsafe { AllowSetForegroundWindow(process_id).is_ok() }
}

pub fn get_dpi_for_window(hwnd: HWND) -> u32 {
    unsafe { GetDpiForWindow(hwnd) }
}

pub fn get_system_metrics_for_dpi(index: i32, dpi: u32) -> i32 {
    unsafe { GetSystemMetricsForDpi(SYSTEM_METRICS_INDEX(index), dpi) }
}

pub fn destroy_icon(icon: HICON) -> bool {
    unsafe { DestroyIcon(icon).is_ok() }
}

pub fn set_bounds(hwnd: HWND, bounds: Rectangle) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn set_window_int(hwnd: HWND, attribute: i32, value: i32) {
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(attribute),
            &value as *const i32 as *const _,
            size_of::<i32>() as u32,
        );
    }
}

/// Work area and effective DPI of the monitor nearest to `point`.
pub fn monitor_at(point: Point) -> (Rectangle, u32) {
    monitor(unsafe { MonitorFromPoint(POINT { x: point.x, y: point.y }, MONITOR_DEFAULTTONEAREST) })
}

pub fn primary_monitor() -> (Rectangle, u32) {
    monitor(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) })
}

/// The monitor nearest to the window (WinForms' Screen.FromHandle).
pub(crate) fn window_monitor(hwnd: HWND) -> (Rectangle, u32) {
    monitor(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

fn monitor(monitor: HMONITOR) -> (Rectangle, u32) {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut dpi, mut dpi_y) = (0u32, 0u32);
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut info);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() {
            dpi = 96;
        }
    }
    let w = info.rcWork;
    (Rectangle::from_ltrb(w.left, w.top, w.right, w.bottom), dpi)
}

/// First Windows display language (e.g. "uk-UA"); "" if none.
pub fn user_ui_language() -> String {
    let mut buffer = [0u16; 256];
    let mut length = 256u32;
    let mut count = 0u32;
    unsafe {
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, Some(windows::core::PWSTR(buffer.as_mut_ptr())), &mut length)
            .is_ok()
            && length > 1
        {
            return until_nul(&buffer);
        }
        let count = GetUserDefaultLocaleName(&mut buffer[..85]);
        if count > 1 { until_nul(&buffer) } else { String::new() }
    }
}

/// The language's name in itself, e.g. "English (United States)".
pub fn native_display_name(locale: &str) -> String {
    let mut buffer = [0u16; 128];
    let count = unsafe { GetLocaleInfoEx(&HSTRING::from(locale), LOCALE_S_NATIVE_DISPLAY_NAME, Some(&mut buffer)) };
    if count > 1 { until_nul(&buffer) } else { locale.to_owned() }
}

fn until_nul(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// The window procedure of one of the UI's windows (WinForms' WndProc override). None = DefWindowProcW.
pub(crate) trait WindowProc {
    fn wnd_proc(&self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT>;
}

/// Creates a top-level window of `class` (registered on first use) whose messages go to `handler` while it lives.
pub(crate) fn create_window(
    class: PCWSTR,
    ex_style: u32,
    style: u32,
    title: &str,
    bounds: Rectangle,
    handler: Weak<dyn WindowProc>,
) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(trampoline),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        };
        // Fails harmlessly with ERROR_CLASS_ALREADY_EXISTS after the first window of the class.
        RegisterClassExW(&wc);
        // Freed on WM_NCDESTROY. shortcut: leaked if creation fails before WM_NCCREATE (a few bytes, never seen).
        let handler = Box::into_raw(Box::new(handler));
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            class,
            &HSTRING::from(title),
            WINDOW_STYLE(style),
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            None,
            None,
            Some(instance.into()),
            Some(handler as *const _),
        )
    }
}

unsafe extern "system" fn trampoline(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let handler = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Weak<dyn WindowProc>;
        let mut result = None;
        if !handler.is_null() {
            // The upgraded Rc keeps the window object alive while it handles the message.
            if let Some(window) = (*handler).upgrade() {
                result = window.wnd_proc(hwnd, msg, wparam, lparam);
            }
            if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(handler));
            }
        }
        result.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
    }
}

/// Fills the client area with `color` (WinForms' BackColor on WM_ERASEBKGND).
pub(crate) fn erase_background(hwnd: HWND, hdc: HDC, color: Color) -> LRESULT {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let brush = CreateSolidBrush(color.colorref());
        FillRect(hdc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
    LRESULT(1)
}

/// GetWindowRect as a Rectangle (WinForms' Form.Bounds).
pub(crate) fn window_bounds(hwnd: HWND) -> Rectangle {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    Rectangle::from_ltrb(r.left, r.top, r.right, r.bottom)
}
