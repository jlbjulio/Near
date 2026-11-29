//! Mute of Near's virtual mic. It is Windows' own mute of that capture endpoint (the service's USB feature unit
//! applies it to the stream), so Near's hotkey, the Sound settings and other apps flip the same switch, and a
//! volume notification reports every change, whoever made it.
use crate::app_core::{
    log,
    native::{self, Agile},
    service_status::watch_service_running,
};
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        Media::Audio::{
            AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
            Endpoints::{IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl},
            IDeviceTopology, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, eCapture,
        },
        System::Com::{CLSCTX_ALL, CoTaskMemFree},
    },
    core::{PCWSTR, implement},
};

// In the KS filter path behind the capture endpoint of the service's virtual USB mic (pid.codes 1209:0001).
const MIC_FILTER: &str = "vid_1209&pid_0001";

struct Endpoint {
    id: String,
    volume: Agile<IAudioEndpointVolume>,
    callback: Agile<IAudioEndpointVolumeCallback>,
}

#[derive(Default)]
struct Inner {
    endpoint: Option<Endpoint>,
    muted: Option<bool>,
}

pub struct MicMute {
    me: Weak<MicMute>,
    changed: Box<dyn Fn(Option<bool>) + Send + Sync>,
    inner: Mutex<Inner>,
    // One scan at a time; events during a scan queue one more.
    scan: Mutex<()>,
    scan_queued: AtomicBool,
    registration: Mutex<Option<(Agile<IMMDeviceEnumerator>, Agile<IMMNotificationClient>)>>,
    audio_service_seen: AtomicBool,
}

impl MicMute {
    /// `changed` runs on any thread with the new state; None while Near's mic endpoint is absent.
    pub fn new(changed: Box<dyn Fn(Option<bool>) + Send + Sync>) -> Arc<Self> {
        let mute = Arc::new_cyclic(|me: &Weak<MicMute>| Self {
            me: me.clone(),
            changed,
            inner: Mutex::default(),
            scan: Mutex::new(()),
            scan_queued: AtomicBool::new(false),
            registration: Mutex::new(None),
            audio_service_seen: AtomicBool::new(false),
        });
        let owner = Arc::downgrade(&mute);
        std::thread::spawn(move || {
            if let Some(mute) = owner.upgrade() {
                mute.start();
            }
        });
        let owner = Arc::downgrade(&mute);
        watch_service_running("Audiosrv", move || {
            if let Some(mute) = owner.upgrade() {
                mute.on_audio_service_running();
            }
        });
        mute
    }

    /// The last known state; None while Near's mic endpoint is absent.
    pub fn muted(&self) -> Option<bool> {
        self.inner.lock().unwrap().muted
    }

    /// Mutes (`Some(true)`), unmutes or, with None, flips. Returns the new state, None when Near's mic endpoint is
    /// absent. Blocking: call off the UI thread.
    pub fn set(&self, mute: Option<bool>) -> windows::core::Result<Option<bool>> {
        native::ensure_mta()?;
        let Some(volume) = self.inner.lock().unwrap().endpoint.as_ref().map(|e| e.volume.0.clone()) else {
            return Ok(None);
        };
        let target = match mute {
            Some(target) => target,
            None => !unsafe { volume.GetMute()? }.as_bool(),
        };
        unsafe { volume.SetMute(target, std::ptr::null())? };
        self.report(None, Some(target));
        Ok(Some(target))
    }

    // On a worker thread: the device notifications, then the first scan.
    fn start(&self) {
        if let Err(e) = native::ensure_mta().and_then(|_| self.register()) {
            log::warn("mic", format!("mic mute: endpoint changes not followed: error 0x{:08X}", e.code().0));
        }
        self.rescan(true);
    }

    // A restarted audio service drops the old registrations; its first report is the service already running.
    fn on_audio_service_running(&self) {
        // Skipped only when the first registration worked: if the service wasn't up at start, this is its real start.
        if !self.audio_service_seen.swap(true, Ordering::SeqCst) && self.registration.lock().unwrap().is_some() {
            return;
        }
        log::info("mic", "mic mute: audio service started, following the endpoint again");
        self.start();
    }

    fn register(&self) -> windows::core::Result<()> {
        let enumerator = native::create_enumerator()?;
        let client: IMMNotificationClient = DeviceEvents { owner: self.me.clone() }.into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        if let Some((old_enumerator, old_client)) =
            self.registration.lock().unwrap().replace((Agile(enumerator), Agile(client)))
        {
            let _ = unsafe { old_enumerator.0.UnregisterEndpointNotificationCallback(&old_client.0) };
        }
        Ok(())
    }

    // From a device notification: returns at once, the scan runs on its own thread.
    fn queue_rescan(&self) {
        if self.scan_queued.swap(true, Ordering::SeqCst) {
            return;
        }
        let owner = self.me.clone();
        std::thread::spawn(move || {
            if let Some(mute) = owner.upgrade() {
                mute.scan_queued.store(false, Ordering::SeqCst);
                mute.rescan(false);
            }
        });
    }

    // Finds Near's mic endpoint and follows its mute; `again` follows it anew even when it is the same endpoint.
    fn rescan(&self, again: bool) {
        let _scan = self.scan.lock().unwrap();
        let found = native::ensure_mta().and_then(|_| find_near_mic());
        let device = found.unwrap_or_else(|e| {
            log::warn("mic", format!("mic mute: endpoints not read: error 0x{:08X}", e.code().0));
            None
        });
        let id = device.as_ref().and_then(endpoint_id);
        let old = {
            let mut inner = self.inner.lock().unwrap();
            if !again && inner.endpoint.as_ref().map(|e| &e.id) == id.as_ref() {
                return;
            }
            inner.endpoint.take()
        };
        // Outside the lock: a volume notification in flight takes it.
        if let Some(old) = old {
            let _ = unsafe { old.volume.0.UnregisterControlChangeNotify(&old.callback.0) };
        }
        let (Some(device), Some(id)) = (device, id) else {
            self.report(None, None);
            return;
        };
        match self.follow(&device, &id) {
            Ok((endpoint, muted)) => {
                log::info("mic", format!("mic mute: following Near's mic endpoint (muted={muted})"));
                self.inner.lock().unwrap().endpoint = Some(endpoint);
                self.report(None, Some(muted));
            }
            Err(e) => {
                log::warn("mic", format!("mic mute: endpoint not followed: error 0x{:08X}", e.code().0));
                self.report(None, None);
            }
        }
    }

    fn follow(&self, device: &IMMDevice, id: &str) -> windows::core::Result<(Endpoint, bool)> {
        let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let callback: IAudioEndpointVolumeCallback = VolumeEvents { owner: self.me.clone(), id: id.to_owned() }.into();
        unsafe { volume.RegisterControlChangeNotify(&callback)? };
        let muted = unsafe { volume.GetMute()? }.as_bool();
        Ok((Endpoint { id: id.to_owned(), volume: Agile(volume), callback: Agile(callback) }, muted))
    }

    // `from`: the endpoint a volume notification came from, ignored when it is no longer the one followed.
    fn report(&self, from: Option<&str>, muted: Option<bool>) {
        let mut inner = self.inner.lock().unwrap();
        if from.is_some_and(|id| inner.endpoint.as_ref().is_none_or(|e| e.id != id)) || inner.muted == muted {
            return;
        }
        inner.muted = muted;
        (self.changed)(muted);
    }
}

/// The active capture endpoint of Near's virtual mic, found by the USB device behind it.
pub fn find_near_mic() -> windows::core::Result<Option<IMMDevice>> {
    let enumerator = native::create_enumerator()?;
    let endpoints = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
    for i in 0..unsafe { endpoints.GetCount()? } {
        let Ok(endpoint) = (unsafe { endpoints.Item(i) }) else {
            continue;
        };
        if filter_of(&endpoint).is_some_and(|filter| filter.to_ascii_lowercase().contains(MIC_FILTER)) {
            return Ok(Some(endpoint));
        }
    }
    Ok(None)
}

// The KS filter (device interface path) the endpoint's first connector is wired to.
fn filter_of(endpoint: &IMMDevice) -> Option<String> {
    unsafe {
        let topology = endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None).ok()?;
        let connector = topology.GetConnector(0).ok()?;
        let id = connector.GetDeviceIdConnectedTo().ok()?;
        let filter = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const c_void));
        filter
    }
}

fn endpoint_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const c_void));
        text
    }
}

#[implement(IMMNotificationClient)]
struct DeviceEvents {
    owner: Weak<MicMute>,
}

impl DeviceEvents_Impl {
    fn rescan(&self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.queue_rescan();
        }
    }
}

impl IMMNotificationClient_Impl for DeviceEvents_Impl {
    fn OnDeviceStateChanged(&self, _device_id: &PCWSTR, _new_state: DEVICE_STATE) -> windows::core::Result<()> {
        self.rescan();
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        self.rescan();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        self.rescan();
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, _flow: EDataFlow, _role: ERole, _default_device_id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device_id: &PCWSTR, _key: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeEvents {
    owner: Weak<MicMute>,
    id: String,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeEvents_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if let (Some(owner), Some(data)) = (self.owner.upgrade(), unsafe { data.as_ref() }) {
            owner.report(Some(&self.id), Some(data.bMuted.as_bool()));
        }
        Ok(())
    }
}
