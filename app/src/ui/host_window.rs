use crate::ui::native_ui::{self, Rectangle, WindowProc};
use std::{cell::RefCell, collections::HashSet, rc::Rc};
use windows::{
    Win32::{
        Foundation::*,
        UI::WindowsAndMessaging::{DestroyWindow, SPI_SETWORKAREA, WM_ENDSESSION, WM_QUERYENDSESSION},
    },
    core::{PCWSTR, w},
};

/// Hidden top-level window for system broadcasts (colour, theme, display and DPI changes) and global hotkeys: the
/// popup's Win+Shift+A and the user's hotkeys. Message-only windows don't receive broadcasts, so this is a real
/// (never shown) popup window.
pub struct HostWindow {
    inner: Rc<Inner>,
}

struct Inner {
    hwnd: std::cell::Cell<HWND>,
    colors_changed: Box<dyn Fn()>,
    display_changed: Box<dyn Fn()>,
    hot_key: Box<dyn Fn(i32)>,
    end_session: Box<dyn Fn()>,
    registered: RefCell<HashSet<i32>>,
}

/// WM_HOTKEY id of the popup's Win+Shift+A.
pub const POPUP_HOT_KEY_ID: i32 = 1;

const VK_A: u32 = 0x41;

impl HostWindow {
    pub fn new(
        colors_changed: Box<dyn Fn()>,
        display_changed: Box<dyn Fn()>,
        hot_key: Box<dyn Fn(i32)>,
        end_session: Box<dyn Fn()>,
    ) -> windows::core::Result<HostWindow> {
        let inner = Rc::new(Inner {
            hwnd: Default::default(),
            colors_changed,
            display_changed,
            hot_key,
            end_session,
            registered: Default::default(),
        });
        let weak: std::rc::Weak<dyn WindowProc> = Rc::downgrade(&inner) as _;
        let hwnd = native_ui::create_window(
            w!("Near.Host"),
            native_ui::WS_EX_TOOL_WINDOW,
            native_ui::WS_POPUP,
            "Near",
            Rectangle::default(),
            weak,
        )?;
        inner.hwnd.set(hwnd);
        Ok(HostWindow { inner })
    }

    pub fn handle(&self) -> HWND {
        self.inner.hwnd.get()
    }

    /// Registers or unregisters Win+Shift+A; a shortcut already taken by another app is skipped silently.
    pub fn set_hot_key(&self, enabled: bool) {
        if enabled {
            self.register(POPUP_HOT_KEY_ID, native_ui::MOD_WIN | native_ui::MOD_SHIFT, VK_A);
        } else {
            self.unregister(POPUP_HOT_KEY_ID);
        }
    }

    /// False when Windows or another app already has the shortcut. Auto-repeat never fires it again.
    pub fn register(&self, id: i32, modifiers: u32, vk: u32) -> bool {
        if self.inner.registered.borrow().contains(&id) {
            return true;
        }
        if !native_ui::register_hot_key(self.handle(), id, modifiers | native_ui::MOD_NO_REPEAT, vk) {
            return false;
        }
        self.inner.registered.borrow_mut().insert(id);
        true
    }

    pub fn unregister(&self, id: i32) {
        if self.inner.registered.borrow_mut().remove(&id) {
            native_ui::unregister_hot_key(self.handle(), id);
        }
    }
}

impl HostWindow {
    /// Unregisters every hotkey and destroys the window.
    pub fn dispose(&self) {
        for id in self.inner.registered.borrow_mut().drain() {
            native_ui::unregister_hot_key(self.handle(), id);
        }
        unsafe {
            let _ = DestroyWindow(self.handle());
        }
    }
}

impl WindowProc for Inner {
    fn wnd_proc(&self, _hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            native_ui::WM_SETTING_CHANGE if wparam.0 == SPI_SETWORKAREA.0 as usize => (self.display_changed)(),
            native_ui::WM_DISPLAY_CHANGE | native_ui::WM_DPI_CHANGED => (self.display_changed)(),
            native_ui::WM_SETTING_CHANGE
                if lparam.0 != 0 && unsafe { PCWSTR(lparam.0 as *const u16).to_string() }.is_ok_and(|s| s == "ImmersiveColorSet") =>
            {
                (self.colors_changed)()
            }
            native_ui::WM_DWM_COLORIZATION_COLOR_CHANGED => (self.colors_changed)(),
            native_ui::WM_HOT_KEY => (self.hot_key)(wparam.0 as i32),
            // Sign-out, shutdown or an installer's Restart Manager: Windows ends the process once this returns.
            // Windows notes the restartable apps here, before WM_ENDSESSION.
            WM_QUERYENDSESSION => crate::unregister_restart(),
            WM_ENDSESSION if wparam.0 != 0 => {
                (self.end_session)();
                return Some(LRESULT(0));
            }
            _ => {}
        }
        None
    }
}
