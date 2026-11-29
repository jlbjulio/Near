//! Windows toast notifications under Near's AppUserModelID. A toast's buttons and body call back into the running app
//! only (no COM activator): one clicked after Near closed does nothing.
use crate::app_core::log;
use std::{cell::RefCell, collections::VecDeque, path::PathBuf};
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{NotificationSetting, ToastActivatedEventArgs, ToastNotification, ToastNotificationManager},
    Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW},
        UI::Shell::SetCurrentProcessExplicitAppUserModelID,
    },
    core::{HSTRING, IInspectable, Interface, Ref},
};

/// The installer's Start menu shortcut carries the same ID.
pub const APP_ID: &str = "Near.App";
// Toasts of an app without a package or shortcut take their name and icon from here.
const REGISTRY_KEY: &str = r"Software\Classes\AppUserModelId\Near.App";
// Toasts whose buttons may still be clicked: Windows raises Activated only while the object lives.
const KEPT: usize = 8;

thread_local! {
    static SHOWN: RefCell<VecDeque<ToastNotification>> = const { RefCell::new(VecDeque::new()) };
}

/// At start: the process ID groups the taskbar and toasts, and the per-user registration gives toasts Near's name and
/// icon even without the installer's shortcut (the zip build).
pub fn register() {
    if let Err(e) = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID)) } {
        log::warn("ui", format!("app user model ID not set: {e}"));
    }
    set_value("DisplayName", "Near");
    let (Some(icon), Some(png)) = (icon_path(), largest_png(ICON)) else {
        return;
    };
    if std::fs::read(&icon).ok().as_deref() != Some(png)
        && let Err(e) = std::fs::create_dir_all(icon.parent().unwrap()).and_then(|()| std::fs::write(&icon, png))
    {
        log::warn("ui", format!("toast icon not written: {e}"));
        return;
    }
    set_value("IconUri", &icon.to_string_lossy());
}

const ICON: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/near.ico"));

fn icon_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Near").join("near.png"))
}

// IconUri takes an image file, not an .ico: the icon's largest PNG frame.
fn largest_png(ico: &[u8]) -> Option<&[u8]> {
    let count = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?) as usize;
    (0..count)
        .filter_map(|i| {
            let entry = ico.get(6 + 16 * i..22 + 16 * i)?;
            let width = if entry[0] == 0 { 256 } else { entry[0] as u32 };
            let size = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
            let image = ico.get(offset..offset.checked_add(size)?)?;
            image.starts_with(b"\x89PNG").then_some((width, image))
        })
        .max_by_key(|&(width, _)| width)
        .map(|(_, image)| image)
}

fn set_value(name: &str, value: &str) {
    let data: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(REGISTRY_KEY),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        )
    };
    if result != ERROR_SUCCESS {
        log::warn("ui", format!("toast registration {name} not written: {result:?}"));
    }
}

/// Shows one toast, replacing an earlier one with the same `tag`. `buttons` are (label, argument); a click on a button
/// gives its argument to `activated` (on a worker thread), a click on the body gives "".
/// Err when Windows can't show it or the user turned Near's notifications off.
pub fn show(
    tag: &str,
    text: &str,
    buttons: &[(String, String)],
    activated: impl Fn(String) + Send + Sync + 'static,
) -> windows::core::Result<()> {
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?;
    let setting = notifier.Setting()?;
    if setting != NotificationSetting::Enabled {
        return Err(windows::core::Error::new(windows::core::HRESULT(-1), format!("notifications are off ({setting:?})")));
    }
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(toast_xml(text, buttons)))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.SetTag(&HSTRING::from(tag))?;
    toast.Activated(&TypedEventHandler::new(move |_: Ref<ToastNotification>, args: Ref<IInspectable>| {
        let argument = args
            .as_ref()
            .and_then(|a| a.cast::<ToastActivatedEventArgs>().ok())
            .and_then(|a| a.Arguments().ok())
            .map(|a| a.to_string())
            .unwrap_or_default();
        activated(argument);
        Ok(())
    }))?;
    notifier.Show(&toast)?;
    SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        shown.push_back(toast);
        if shown.len() > KEPT {
            shown.pop_front();
        }
    });
    Ok(())
}

/// The window shows what the toasts said: they leave the notification center.
pub fn clear() {
    SHOWN.with(|shown| shown.borrow_mut().clear());
    if let Err(e) = ToastNotificationManager::History().and_then(|h| h.ClearWithId(&HSTRING::from(APP_ID))) {
        log::warn("ui", format!("toasts not cleared: {e}"));
    }
}

fn toast_xml(text: &str, buttons: &[(String, String)]) -> String {
    let mut xml = format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text></binding></visual>"#,
        escape(text)
    );
    if !buttons.is_empty() {
        xml.push_str("<actions>");
        for (label, argument) in buttons {
            xml.push_str(&format!(r#"<action content="{}" arguments="{}"/>"#, escape(label), escape(argument)));
        }
        xml.push_str("</actions>");
    }
    xml.push_str("</toast>");
    xml
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ICON, largest_png, toast_xml};

    #[test]
    fn near_icon_has_a_large_png_frame() {
        let png = largest_png(ICON).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 256);
        assert!(largest_png(b"\0\0\x01\0\x01\0").is_none());
    }

    #[test]
    fn toast_xml_escapes_text_and_buttons() {
        let xml = toast_xml("A <b> & \"c\"", &[("Try again".into(), "connect:1".into())]);
        assert_eq!(
            xml,
            r#"<toast><visual><binding template="ToastGeneric"><text>A &lt;b&gt; &amp; &quot;c&quot;</text></binding></visual><actions><action content="Try again" arguments="connect:1"/></actions></toast>"#
        );
        assert!(!toast_xml("x", &[]).contains("<actions>"));
    }
}
