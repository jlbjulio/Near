//! Screen reader announcements for windows that never take focus (the popup and the hotkey notification): a live
//! region there is not read, because Narrator and others follow live regions of the focused window only.
use windows::{
    Win32::{
        Foundation::HWND,
        UI::Accessibility::{
            NotificationKind_Other, NotificationProcessing_ImportantMostRecent, UiaHostProviderFromHwnd,
            UiaRaiseNotificationEvent,
        },
    },
    core::BSTR,
};

/// Raises a UIA notification on `window`; a newer one replaces one not read yet. Errors (no UIA client) are ignored.
pub fn announce(window: HWND, text: &str) {
    if text.is_empty() {
        return;
    }
    unsafe {
        if let Ok(provider) = UiaHostProviderFromHwnd(window) {
            let _ = UiaRaiseNotificationEvent(
                &provider,
                NotificationKind_Other,
                NotificationProcessing_ImportantMostRecent,
                &BSTR::from(text),
                &BSTR::from("Near.Announce"),
            );
        }
    }
}
