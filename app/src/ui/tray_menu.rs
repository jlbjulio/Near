//! The tray icon's right-click menu as a native Win32 popup menu, so Windows draws its own check mark, spacing,
//! DPI scaling and menu theme.
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
        UI::WindowsAndMessaging::*,
    },
    core::{HSTRING, PCSTR, PCWSTR, w},
};

pub const OPEN: i32 = 1;
pub const STARTUP: i32 = 2;
pub const QUIT: i32 = 3;
pub const RESTART_AUDIO: i32 = 4;
/// Noise-control item `i` returns MODE_BASE + i.
pub const MODE_BASE: i32 = 100;

/// A noise-control mode item: label, checked (current mode), enabled.
pub type ModeItem = (String, bool, bool);

// uxtheme.dll exports by ordinal only (undocumented, used by Explorer and Notepad): SetPreferredAppMode, FlushMenuThemes.
const SET_PREFERRED_APP_MODE_ORDINAL: usize = 135;
const FLUSH_MENU_THEMES_ORDINAL: usize = 136;
const ALLOW_DARK: i32 = 1;

static FLUSH_MENU_THEMES: AtomicUsize = AtomicUsize::new(0);

/// Lets Win32 menus follow Windows' light/dark app mode. Call once before the first menu; without the ordinals
/// (other Windows builds) menus stay light.
pub fn allow_dark_mode() {
    unsafe {
        let Ok(uxtheme) = LoadLibraryW(w!("uxtheme.dll")) else {
            return;
        };
        if let Some(set_preferred_app_mode) = GetProcAddress(uxtheme, PCSTR(SET_PREFERRED_APP_MODE_ORDINAL as *const u8)) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_preferred_app_mode);
            f(ALLOW_DARK);
        }
        if let Some(flush) = GetProcAddress(uxtheme, PCSTR(FLUSH_MENU_THEMES_ORDINAL as *const u8)) {
            FLUSH_MENU_THEMES.store(flush as usize, Ordering::SeqCst);
        }
    }
}

/// Drops cached menu themes after Windows' app mode changed.
pub fn flush_themes() {
    let flush = FLUSH_MENU_THEMES.load(Ordering::SeqCst);
    if flush != 0 {
        unsafe {
            let f: unsafe extern "system" fn() = std::mem::transmute(flush);
            f();
        }
    }
}

/// Shows the menu at the cursor and returns the chosen command (0 = dismissed).
pub fn show(
    owner: HWND,
    open: &str,
    startup: &str,
    startup_checked: bool,
    quit: &str,
    modes: &[ModeItem],
    restart_audio: Option<(&str, bool)>,
) -> i32 {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let _ = AppendMenuW(menu, MF_STRING, OPEN as usize, &HSTRING::from(open));
        let _ = AppendMenuW(
            menu,
            MF_STRING | if startup_checked { MF_CHECKED } else { MF_STRING },
            STARTUP as usize,
            &HSTRING::from(startup),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        for (i, (label, checked, enabled)) in modes.iter().enumerate() {
            let flags = MF_STRING | if *checked { MF_CHECKED } else { MF_STRING } | if *enabled { MF_STRING } else { MF_GRAYED };
            let _ = AppendMenuW(menu, flags, (MODE_BASE + i as i32) as usize, &HSTRING::from(label.as_str()));
        }
        if !modes.is_empty() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        if let Some((label, enabled)) = restart_audio {
            let flags = MF_STRING | if enabled { MF_STRING } else { MF_GRAYED };
            let _ = AppendMenuW(menu, flags, RESTART_AUDIO as usize, &HSTRING::from(label));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        let _ = AppendMenuW(menu, MF_STRING, QUIT as usize, &HSTRING::from(quit));
        let _ = SetMenuDefaultItem(menu, OPEN as u32, 0);
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        // The documented tray pattern: foreground first so the menu closes on an outside click, WM_NULL after.
        let _ = SetForegroundWindow(owner);
        let command = TrackPopupMenuEx(
            menu,
            (align | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD).0,
            cursor.x,
            cursor.y,
            owner,
            None,
        );
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        command.0
    }
}
