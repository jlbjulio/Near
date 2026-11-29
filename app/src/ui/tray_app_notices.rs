//! Notices raised while the main window is hidden: a Windows toast (the tray balloon if toasts fail) now, and a short
//! list the window shows when it opens.
use crate::{
    app_core::{log, mac},
    ui::{
        toast_notifications,
        tray_app::{TrayApp, post_app},
        tray_app_commands::launch,
    },
};
use std::{cell::RefCell, rc::Rc};

// Older notices drop off: the window shows the latest few.
const MISSED_MAX: usize = 5;

struct Missed {
    id: String,
    device: u64,
    code: Option<String>,
}

thread_local! {
    static MISSED: RefCell<Vec<Missed>> = const { RefCell::new(Vec::new()) };
}

/// The toast button for a notice: its label key and the action given back on a click.
fn button(id: &str) -> Option<(&'static str, &'static str)> {
    Some(match id {
        "noResponse" => ("toast.action.reconnect", "reconnect"),
        "connectFailed" => ("toast.action.tryAgain", "connect"),
        "bluetoothOff" => ("toast.action.openSettings", "bluetoothSettings"),
        "bluetoothNative" => ("toast.action.tryAgain", "retryBluetooth"),
        "updateDownloadFailed" | "updateInstallFailed" => ("toast.action.tryAgain", "updateNow"),
        // The window has the confirmed restart and the reinstall advice.
        "serviceDown" | "restartToFinish" => ("toast.action.openNear", "open"),
        _ => return None,
    })
}

/// Adds the notice to the missed list; false when the same one (same device) is already waiting there.
fn remember(missed: &mut Vec<Missed>, id: &str, device: u64, code: Option<&str>) -> bool {
    if let Some(earlier) = missed.iter_mut().find(|m| m.id == id && m.device == device) {
        earlier.code = code.map(str::to_string);
        return false;
    }
    if missed.len() == MISSED_MAX {
        missed.remove(0);
    }
    missed.push(Missed { id: id.to_string(), device, code: code.map(str::to_string) });
    true
}

impl TrayApp {
    /// UI thread, main window hidden. A repeat of a notice still waiting for the window raises no second toast.
    pub(super) fn notify_hidden(&self, id: &str, device: u64, code: Option<&str>) {
        if !MISSED.with(|m| remember(&mut m.borrow_mut(), id, device, code)) {
            log::info("ui", format!("toast {id} device={} kept for the window (already notified)", mac::format(device)));
            return;
        }
        let text = self.text(&format!("toast.{id}")).replace("{code}", code.unwrap_or(""));
        let buttons: Vec<(String, String)> = button(id)
            .map(|(label, action)| (self.text(label), format!("{action}:{}", mac::format(device))))
            .into_iter()
            .collect();
        let tag = format!("{id}{device:x}");
        log::info("ui", format!("toast {id} device={} sent to Windows (main window not showing)", mac::format(device)));
        self.show_notification(&tag, &text, &buttons);
    }

    /// A Windows toast, or the tray balloon when Windows can't show it.
    pub(super) fn show_notification(&self, tag: &str, text: &str, buttons: &[(String, String)]) {
        let activated = |argument: String| post_app(move |app| app.on_toast_activated(&argument));
        if let Err(e) = toast_notifications::show(tag, text, buttons, activated) {
            log::warn("ui", format!("toast {tag} not shown ({e}): tray balloon instead"));
            self.tray.show_balloon_tip(10_000, "", text);
        }
    }

    /// The main window's page is live: it shows what was missed, oldest first, and the toasts leave Windows' list.
    pub(super) fn send_missed_toasts(&self) {
        let missed = MISSED.with(|m| std::mem::take(&mut *m.borrow_mut()));
        if missed.is_empty() {
            return;
        }
        toast_notifications::clear();
        for m in missed {
            self.send_toast(&m.id, m.device, m.code.as_deref());
        }
    }

    fn on_toast_activated(self: &Rc<Self>, argument: &str) {
        log::info("ui", format!("toast clicked: {}", if argument.is_empty() { "body" } else { argument }));
        let (action, device) = argument.split_once(':').unwrap_or((argument, ""));
        let device = match mac::try_parse(device) {
            (true, address) => address,
            _ => 0,
        };
        match action {
            "reconnect" if device != 0 => self.disconnect(device, true),
            "connect" if device != 0 => self.connect(device),
            "bluetoothSettings" => launch("ms-settings:bluetooth"),
            "retryBluetooth" => self.service.retry(),
            "updateNow" => self.start_update(),
            _ => self.show_main(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MISSED_MAX, Missed, remember};

    #[test]
    fn missed_notices_are_deduplicated_and_capped() {
        let mut missed: Vec<Missed> = Vec::new();
        assert!(remember(&mut missed, "serviceDown", 0, Some("B1")));
        assert!(!remember(&mut missed, "serviceDown", 0, Some("B1")));
        assert!(remember(&mut missed, "noResponse", 1, None));
        assert!(remember(&mut missed, "noResponse", 2, None));
        assert_eq!(missed.len(), 3);
        for i in 0..MISSED_MAX as u64 {
            remember(&mut missed, "connectFailed", 10 + i, None);
        }
        assert_eq!(missed.len(), MISSED_MAX);
        assert!(missed.iter().all(|m| m.id == "connectFailed"));
    }
}
