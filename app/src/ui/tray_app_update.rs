//! "Update now": download and verify the release's signed setup, run it, and close so it can replace Near's files
//! (the setup reopens Near). A release without a signed setup only opens its page.
use crate::{
    app_core::{
        log,
        updater::{self, UpdateError, UpdateStatus, VerifiedSetup},
    },
    ui::{
        tray_app::{TrayApp, off_ui, post_app},
        tray_app_commands::launch,
    },
};
use std::{
    rc::Rc,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

// One download at a time (the status guards it), so one flag serves.
static CANCEL: AtomicBool = AtomicBool::new(false);
// Progress reaches the page in these steps, so a screen reader isn't told every percent.
const PROGRESS_STEP: u64 = 5;

impl TrayApp {
    pub(super) fn start_update(self: &Rc<Self>) {
        if self.exiting.get() || self.update.borrow().status != UpdateStatus::Idle {
            // The page already shows a download; give it the real status back.
            self.send_update();
            return;
        }
        let release = self.update.borrow().release.clone();
        let Some(release) = release.filter(|r| r.setup.is_some()) else {
            self.open_release_page();
            self.send_update();
            return;
        };
        log::info("update", format!("downloading {}", release.version));
        CANCEL.store(false, Ordering::SeqCst);
        {
            let mut update = self.update.borrow_mut();
            update.status = UpdateStatus::Downloading;
            update.progress = 0;
        }
        self.send_update();
        let app = self.clone();
        off_ui(
            move || {
                let last = AtomicU8::new(0);
                let progress = |done: u64, total: u64| {
                    let percent = (done.min(total) * 100 / total.max(1) / PROGRESS_STEP * PROGRESS_STEP) as u8;
                    if last.swap(percent, Ordering::Relaxed) != percent {
                        post_app(move |app| app.on_update_progress(percent));
                    }
                };
                updater::download_and_verify(&release, &progress, &CANCEL)
            },
            move |result| app.on_update_downloaded(result),
        );
    }

    pub(super) fn cancel_update(&self) {
        if self.update.borrow().status == UpdateStatus::Downloading {
            log::info("update", "download cancel requested");
            CANCEL.store(true, Ordering::SeqCst);
        }
    }

    pub(super) fn open_release_page(&self) {
        let url = self.update.borrow().notes_url.clone();
        if updater::is_release_page(&url) {
            launch(&url);
        }
    }

    fn on_update_progress(&self, percent: u8) {
        let mut update = self.update.borrow_mut();
        if update.status != UpdateStatus::Downloading || update.progress >= percent {
            return;
        }
        update.progress = percent;
        drop(update);
        self.send_update();
    }

    fn on_update_downloaded(self: &Rc<Self>, result: Result<VerifiedSetup, UpdateError>) {
        if self.exiting.get() {
            return;
        }
        // A Cancel pressed while the finished download was being checked still counts.
        let result = result.and_then(|setup| if CANCEL.load(Ordering::SeqCst) { Err(UpdateError::Cancelled) } else { Ok(setup) });
        match result {
            Ok(setup) => {
                log::info("update", format!("verified {}: starting the setup", setup.path.display()));
                let app = self.clone();
                off_ui(move || updater::launch_setup(setup), move |result| app.on_setup_started(result));
            }
            Err(e) => self.update_failed(e),
        }
    }

    fn on_setup_started(self: &Rc<Self>, result: Result<(), UpdateError>) {
        match result {
            Ok(()) => {
                log::info("update", "setup started: closing so it can replace Near's files");
                self.exit();
            }
            Err(e) => self.update_failed(e),
        }
    }

    fn update_failed(&self, e: UpdateError) {
        log::warn("update", format!("update stopped: {e}"));
        {
            let mut update = self.update.borrow_mut();
            update.status = UpdateStatus::Idle;
            update.progress = 0;
        }
        self.send_update();
        let toast = match e {
            // The user's own choice, or nothing the user can act on.
            UpdateError::Cancelled | UpdateError::Declined | UpdateError::NotNewer => None,
            UpdateError::NoSetup => {
                self.open_release_page();
                None
            }
            UpdateError::Network(_) => Some(("updateDownloadFailed", "U3")),
            UpdateError::Digest | UpdateError::Signature => Some(("updateNotGenuine", "U4")),
            UpdateError::Disk(_) => Some(("updateInstallFailed", "U5")),
            UpdateError::Launch(_) => Some(("updateInstallFailed", "U6")),
        };
        if let Some((id, code)) = toast {
            self.queue_toast(id, 0, Some(code));
        }
    }
}
