//! Windows colour settings read from HKCU (no WinRT): app/taskbar light
//! mode and the accent palette.
use windows::{
    Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RegGetValueW},
    core::{HSTRING, w},
};

/// Windows accent ramp as "#rrggbb" (UISettings Accent, AccentDark1..3, AccentLight1..3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccentRamp {
    pub accent: String,
    pub dark1: String,
    pub dark2: String,
    pub dark3: String,
    pub light1: String,
    pub light2: String,
    pub light3: String,
}

const PERSONALIZE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// "Choose your default app mode" is Light.
pub fn apps_use_light() -> bool {
    read_flag("AppsUseLightTheme")
}

/// "Choose your default Windows mode" (taskbar) is Light.
pub fn taskbar_uses_light() -> bool {
    read_flag("SystemUsesLightTheme")
}

/// AccentPalette = 8 RGBA entries: Light3, Light2, Light1, Accent, Dark1, Dark2, Dark3, (unused). None when missing.
pub fn read_accent() -> Option<AccentRamp> {
    let key = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent");
    let mut size = 0u32;
    unsafe {
        if RegGetValueW(HKEY_CURRENT_USER, key, w!("AccentPalette"), RRF_RT_REG_BINARY, None, None, Some(&mut size)).is_err() {
            return None;
        }
        let mut p = vec![0u8; size as usize];
        if RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            w!("AccentPalette"),
            RRF_RT_REG_BINARY,
            None,
            Some(p.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .is_err()
        {
            return None;
        }
        p.truncate(size as usize);
        if p.len() < 28 {
            return None;
        }
        Some(AccentRamp {
            accent: hex(&p, 3),
            dark1: hex(&p, 4),
            dark2: hex(&p, 5),
            dark3: hex(&p, 6),
            light1: hex(&p, 2),
            light2: hex(&p, 1),
            light3: hex(&p, 0),
        })
    }
}

fn hex(palette: &[u8], entry: usize) -> String {
    let c = &palette[entry * 4..];
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// Accessibility > Visual effects > "Always show scrollbars" (DynamicScrollbars = 0); WebView2 doesn't follow it.
pub fn always_show_scrollbars() -> bool {
    !read_dword_flag(r"Control Panel\Accessibility", "DynamicScrollbars")
}

/// True unless the value is a DWORD 0 (missing or another type counts as light).
fn read_flag(name: &str) -> bool {
    read_dword_flag(PERSONALIZE_KEY, name)
}

fn read_dword_flag(key: &str, name: &str) -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    read.is_err() || value != 0
}
