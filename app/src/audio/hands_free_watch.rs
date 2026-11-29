//! Wakes the mic pipeline when an app opens or closes a pair's Hands-Free mic: audio session notifications on the
//! pair's capture endpoints (only Hands-Free has one), so the stream need not poll every few milliseconds to stop in
//! time. A session created later is watched too. Dropping it unregisters everything; never drop it from one of its
//! own callbacks.
use crate::app_core::native::{self, Agile};
use std::sync::{Arc, Mutex};
use windows::{
    Win32::{
        Media::Audio::{
            AudioSessionDisconnectReason, AudioSessionState, DEVICE_STATE_ACTIVE, IAudioSessionControl,
            IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2, IAudioSessionNotification,
            IAudioSessionNotification_Impl, eCapture,
        },
        System::Com::CLSCTX_ALL,
    },
    core::{BOOL, GUID, PCWSTR, Ref, implement},
};

type Changed = Arc<dyn Fn() + Send + Sync>;

// Every session watched so far, with its events object (needed to unregister).
type Watched = Arc<Mutex<Vec<(Agile<IAudioSessionControl>, Agile<IAudioSessionEvents>)>>>;

pub struct HandsFreeWatch {
    managers: Vec<(Agile<IAudioSessionManager2>, Agile<IAudioSessionNotification>)>,
    sessions: Watched,
}

impl HandsFreeWatch {
    /// Watches the capture endpoints of the pair at `address`; `changed` runs on an audio thread when a session there
    /// is created or changes state, and must not block. Empty (no endpoint yet) is not an error. Call on an MTA thread.
    pub fn start(address: u64, changed: Changed) -> windows::core::Result<Self> {
        native::ensure_mta()?;
        let sessions: Watched = Arc::default();
        let mut watch = Self { managers: Vec::new(), sessions: sessions.clone() };
        let Some(container_id) = native::find_container_id(address)? else {
            return Ok(watch);
        };
        let enumerator = native::create_enumerator()?;
        let endpoints = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
        for i in 0..unsafe { endpoints.GetCount()? } {
            let Ok(endpoint) = (unsafe { endpoints.Item(i) }) else {
                continue;
            };
            if native::endpoint_container(&endpoint).ok().flatten() != Some(container_id) {
                continue;
            }
            let manager = unsafe { endpoint.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)? };
            let notification: IAudioSessionNotification =
                Created { sessions: sessions.clone(), changed: changed.clone() }.into();
            unsafe {
                manager.RegisterSessionNotification(&notification)?;
                // The manager raises OnSessionCreated only after its sessions were enumerated once.
                let list = manager.GetSessionEnumerator()?;
                for s in 0..list.GetCount()? {
                    if let Ok(session) = list.GetSession(s) {
                        watch_session(&sessions, &changed, &session);
                    }
                }
            }
            watch.managers.push((Agile(manager), Agile(notification)));
        }
        Ok(watch)
    }

    /// False when the pair had no capture endpoint at `start`.
    pub fn watching(&self) -> bool {
        !self.managers.is_empty()
    }
}

fn watch_session(sessions: &Watched, changed: &Changed, session: &IAudioSessionControl) {
    let events: IAudioSessionEvents = StateEvents { changed: changed.clone() }.into();
    if unsafe { session.RegisterAudioSessionNotification(&events) }.is_ok() {
        sessions.lock().unwrap_or_else(|e| e.into_inner()).push((Agile(session.clone()), Agile(events)));
    }
}

impl Drop for HandsFreeWatch {
    fn drop(&mut self) {
        for (manager, notification) in self.managers.drain(..) {
            let _ = unsafe { manager.0.UnregisterSessionNotification(&notification.0) };
        }
        for (session, events) in self.sessions.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            let _ = unsafe { session.0.UnregisterAudioSessionNotification(&events.0) };
        }
    }
}

#[implement(IAudioSessionNotification)]
struct Created {
    sessions: Watched,
    changed: Changed,
}

impl IAudioSessionNotification_Impl for Created_Impl {
    fn OnSessionCreated(&self, session: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
        if let Some(session) = session.as_ref() {
            watch_session(&self.sessions, &self.changed, session);
        }
        (self.changed)();
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct StateEvents {
    changed: Changed,
}

impl IAudioSessionEvents_Impl for StateEvents_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(&self, _: u32, _: *const f32, _: u32, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _: AudioSessionState) -> windows::core::Result<()> {
        (self.changed)();
        Ok(())
    }

    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> windows::core::Result<()> {
        (self.changed)();
        Ok(())
    }
}
