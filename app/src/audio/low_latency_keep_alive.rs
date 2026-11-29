//! Keeps the pair's Bluetooth audio stream open (no wake-up delay at the start of every sound) by rendering an
//! inaudible 18.5 kHz, 1-LSB tone through event-driven shared-mode WASAPI on the pair's stereo (A2DP) endpoint. Runs
//! only while a session is attached, that device's low_latency (low audio latency) host setting is on and that endpoint
//! plays Windows' default output (directly or through Sonar); another default output, the pair's Hands-Free endpoint
//! or a disconnected pair stops it. Create before `ConnectionManager::start`.
use crate::app_core::{
    audio_routes::{self, Pair},
    connection_manager::{ConnectionManager, Event},
    log, mac,
    native::{self, Agile},
    settings_store::SettingsStore,
};
use std::{
    sync::{Arc, Mutex, Weak, mpsc},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_FAIL, HANDLE, PROPERTYKEY, WAIT_OBJECT_0},
        Media::{
            Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IAudioClient, IAudioRenderClient,
                IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, WAVEFORMATEX,
                WAVEFORMATEXTENSIBLE, eRender,
            },
            Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        },
        System::{
            Com::{CLSCTX_ALL, CoTaskMemFree},
            Threading::{CreateEventW, SetEvent, WaitForMultipleObjects},
        },
    },
    core::{PCWSTR, implement},
};

const TONE_HZ: f64 = 18_500.0;
// One 16-bit LSB, as float.
const TONE_LEVEL: f32 = 1.0 / 32768.0;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
// A wait without an event this long means the device stopped asking: the stream is restarted from scratch.
const RENDER_WAIT_MS: u32 = 2000;
// Windows raises several notifications for one change.
const COALESCE: Duration = Duration::from_millis(250);

struct State {
    address: u64,
}

pub struct LowLatencyKeepAlive {
    settings: Arc<SettingsStore>,
    lock: Mutex<State>,
    // Wakes the worker to check again what should play.
    wake: mpsc::Sender<()>,
    failed: Event<dyn Fn() + Send + Sync>,
}

impl LowLatencyKeepAlive {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let (wake, woken) = mpsc::channel();
        let keep_alive = Arc::new(Self {
            settings: connections.settings().clone(),
            lock: Mutex::new(State { address: 0 }),
            wake,
            failed: Event::default(),
        });
        let me = Arc::downgrade(&keep_alive);
        thread::Builder::new().name("keep-alive".into()).spawn(move || worker(me, woken)).expect("keep-alive thread");
        let me = Arc::downgrade(&keep_alive);
        connections.add_attached(move |session| {
            if let Some(me) = me.upgrade() {
                me.set_address(session.address(), None);
            }
        });
        let me = Arc::downgrade(&keep_alive);
        connections.add_detached(move |session| {
            if let Some(me) = me.upgrade() {
                me.set_address(0, Some(session.address()));
            }
        });
        let me: Weak<Self> = Arc::downgrade(&keep_alive);
        keep_alive.settings.add_host_settings_changed(move |address, _| {
            if let Some(me) = me.upgrade()
                && me.lock.lock().unwrap().address == address
            {
                me.kick();
            }
        });
        keep_alive
    }

    /// Windows refused to play the keep-alive stream on the pair. Raised on the keep-alive thread; must not block.
    pub fn add_failed(&self, handler: impl Fn() + Send + Sync + 'static) -> usize {
        self.failed.add(Arc::new(handler))
    }

    // Detach (`only_if` the detached address) clears it; attach sets it.
    fn set_address(&self, address: u64, only_if: Option<u64>) {
        let mut state = self.lock.lock().unwrap();
        if only_if.is_none_or(|detached| detached == state.address) {
            state.address = address;
            drop(state);
            self.kick();
        }
    }

    fn kick(&self) {
        let _ = self.wake.send(());
    }

    // The pair's stereo endpoint while it should play: attached, low audio latency on, and it plays the default output.
    fn wanted(&self) -> Option<(u64, String)> {
        let address = self.lock.lock().unwrap().address;
        if address == 0 || !self.settings.get(address).low_latency {
            return None;
        }
        let enumerator = native::create_enumerator().ok()?;
        pair_default_stereo_endpoint(&enumerator, address).map(|id| (address, id))
    }
}

/// The id of the pair's stereo output when it is the effective default output, else None.
fn pair_default_stereo_endpoint(enumerator: &IMMDeviceEnumerator, address: u64) -> Option<String> {
    let device = audio_routes::effective_default_output(enumerator).ok()??;
    let id = unsafe {
        let id = device.GetId().ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast()));
        text?
    };
    let pair = Pair::of(address);
    audio_routes::outputs(enumerator, DEVICE_STATE_ACTIVE.0)
        .ok()?
        .into_iter()
        .any(|e| e.id == id && e.headphones && audio_routes::matches(&e, &pair))
        .then_some(id)
}

// Re-checks on every wake (attach, detach, settings, default or device state change, a stream that ended) and starts,
// moves or stops the stream to match.
fn worker(owner: Weak<LowLatencyKeepAlive>, woken: mpsc::Receiver<()>) {
    let _ = native::ensure_mta();
    let mut notifications: Option<(Agile<IMMDeviceEnumerator>, Agile<IMMNotificationClient>)> = None;
    let mut playing: Option<Stream> = None;
    let mut refused = None;
    while woken.recv().is_ok() {
        // Coalesce a burst of notifications into one check.
        while woken.recv_timeout(COALESCE).is_ok() {}
        let Some(me) = owner.upgrade() else {
            return;
        };
        let wanted = me.wanted();
        if playing.as_ref().is_some_and(|stream| !stream.is_running()) {
            playing = None;
        }
        if playing.as_ref().map(|stream| &stream.endpoint) != wanted.as_ref().map(|(_, id)| id) {
            if let Some(stream) = playing.take() {
                stream.stop();
                log::info("keepalive", "stopped");
            }
            // An endpoint that refused the stream isn't retried (or reported again) on every device or default change.
            if refused.is_some() && refused.as_ref() != wanted.as_ref().map(|(_, id)| id) {
                refused = None;
            }
            if let Some((address, endpoint)) = wanted.filter(|(_, id)| refused.as_ref() != Some(id)) {
                match Stream::start(endpoint.clone(), me.wake.clone()) {
                    Ok(stream) => {
                        log::info("keepalive", format!("started for {}", mac::format(address)));
                        playing = Some(stream);
                    }
                    Err(e) => {
                        refused = Some(endpoint);
                        log::warn("keepalive", format!("stream refused for {}: {e}", mac::format(address)));
                        for handler in me.failed.handlers() {
                            handler();
                        }
                    }
                }
            }
        }
        // Default output changes matter only while a pair wants the keep-alive.
        let active = me.lock.lock().unwrap().address != 0;
        if active && notifications.is_none() {
            notifications = register(me.wake.clone());
        } else if !active && let Some((enumerator, client)) = notifications.take() {
            let _ = unsafe { enumerator.0.UnregisterEndpointNotificationCallback(&client.0) };
        }
    }
}

fn register(wake: mpsc::Sender<()>) -> Option<(Agile<IMMDeviceEnumerator>, Agile<IMMNotificationClient>)> {
    let enumerator = native::create_enumerator().ok()?;
    let client: IMMNotificationClient = Notifications { wake: Mutex::new(wake) }.into();
    unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.ok()?;
    Some((Agile(enumerator), Agile(client)))
}

// One render thread on one endpoint.
struct Stream {
    endpoint: String,
    stop: Agile<HANDLE>,
    thread: thread::JoinHandle<()>,
}

impl Stream {
    // Starts rendering; Err when the endpoint refused the stream. `ended` is woken when it ends by itself.
    fn start(endpoint: String, ended: mpsc::Sender<()>) -> Result<Self, String> {
        let stop = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| e.to_string())?;
        let (started, result) = mpsc::sync_channel(1);
        let id = endpoint.clone();
        let stop_for_thread = Agile(stop);
        let thread = thread::Builder::new()
            .name("keep-alive render".into())
            .spawn(move || {
                let stop = stop_for_thread;
                if let Err(e) = render(&id, stop.0, &started) {
                    // Taken by `start` only when the stream never started; a stream that ran and broke (the device
                    // went away) makes the worker check again.
                    if started.try_send(Err(e.to_string())).is_err() {
                        log::warn("keepalive", format!("stream ended: {e}"));
                        let _ = ended.send(());
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        match result.recv() {
            Ok(Ok(())) => Ok(Self { endpoint, stop: Agile(stop), thread }),
            Ok(Err(e)) => {
                let _ = thread.join();
                unsafe {
                    let _ = CloseHandle(stop);
                }
                Err(e)
            }
            Err(_) => Err("render thread ended".into()),
        }
    }

    fn is_running(&self) -> bool {
        !self.thread.is_finished()
    }

    fn stop(self) {
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
        let _ = self.thread.join();
        unsafe {
            let _ = CloseHandle(self.stop.0);
        }
    }
}

/// How the tone is written in the endpoint's mix format: 32-bit float channels, or silence for any other format (the
/// stream still keeps the link up).
fn float_channels(format: &WAVEFORMATEX) -> Option<usize> {
    let tag = format.wFormatTag;
    let bits = format.wBitsPerSample;
    let float = match tag {
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_EXTENSIBLE => {
            // SAFETY: a WAVE_FORMAT_EXTENSIBLE header is the start of a WAVEFORMATEXTENSIBLE.
            let extensible =
                unsafe { std::ptr::read_unaligned((format as *const WAVEFORMATEX).cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = extensible.SubFormat;
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        }
        _ => false,
    };
    (float && bits == 32).then_some(format.nChannels as usize)
}

/// The tone's sample `n` at `rate`: -1, 0 or +1 LSB. None above the rate's Nyquist limit (no tone then).
fn tone_sample(n: u64, rate: u32) -> Option<f32> {
    if rate as f64 <= 2.0 * TONE_HZ {
        return None;
    }
    let phase = 2.0 * std::f64::consts::PI * TONE_HZ * (n % rate as u64) as f64 / rate as f64;
    Some(phase.sin().round_ties_even() as f32 * TONE_LEVEL)
}

// Render thread: event-driven shared-mode stream until `stop` is set or the device goes away. Reports the start
// result through `started`.
fn render(endpoint: &str, stop: HANDLE, started: &mpsc::SyncSender<Result<(), String>>) -> windows::core::Result<()> {
    native::ensure_mta()?;
    let enumerator = native::create_enumerator()?;
    let wide: Vec<u16> = endpoint.encode_utf16().chain([0]).collect();
    unsafe {
        let device = enumerator.GetDevice(PCWSTR(wide.as_ptr()))?;
        let client = device.Activate::<IAudioClient>(CLSCTX_ALL, None)?;
        let format = client.GetMixFormat()?;
        let initialized =
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 0, 0, format, None);
        let (rate, channels) = ((*format).nSamplesPerSec, float_channels(&*format));
        CoTaskMemFree(Some(format.cast()));
        initialized?;
        let event = CreateEventW(None, false, false, PCWSTR::null())?;
        let result = (|| {
            client.SetEventHandle(event)?;
            let size = client.GetBufferSize()?;
            let renderer = client.GetService::<IAudioRenderClient>()?;
            let mut n = 0u64;
            let mut fill = |frames: u32| -> windows::core::Result<()> {
                if frames == 0 {
                    return Ok(());
                }
                let buffer = renderer.GetBuffer(frames)?;
                match (channels, tone_sample(0, rate)) {
                    (Some(channels), Some(_)) => {
                        let samples = std::slice::from_raw_parts_mut(buffer.cast::<f32>(), frames as usize * channels);
                        for frame in samples.chunks_exact_mut(channels) {
                            frame.fill(tone_sample(n, rate).unwrap_or(0.0));
                            n += 1;
                        }
                        renderer.ReleaseBuffer(frames, 0)
                    }
                    _ => renderer.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32),
                }
            };
            fill(size)?;
            client.Start()?;
            let _ = started.try_send(Ok(()));
            loop {
                let woke = WaitForMultipleObjects(&[stop, event], false, RENDER_WAIT_MS);
                if woke == WAIT_OBJECT_0 {
                    break;
                }
                if woke.0 != WAIT_OBJECT_0.0 + 1 {
                    return Err(windows::core::Error::new(E_FAIL, "the device stopped asking for audio"));
                }
                fill(size - client.GetCurrentPadding()?)?;
            }
            Ok(())
        })();
        let _ = client.Stop();
        let _ = CloseHandle(event);
        result
    }
}

#[implement(IMMNotificationClient)]
struct Notifications {
    wake: Mutex<mpsc::Sender<()>>,
}

impl Notifications {
    fn kick(&self) {
        let _ = self.wake.lock().unwrap().send(());
    }
}

impl IMMNotificationClient_Impl for Notifications_Impl {
    fn OnDeviceStateChanged(&self, _device_id: &PCWSTR, _new_state: DEVICE_STATE) -> windows::core::Result<()> {
        self.kick();
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device_id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, _role: ERole, _default_device_id: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender {
            self.kick();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device_id: &PCWSTR, _key: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_is_one_lsb_and_needs_a_high_rate() {
        let samples: Vec<f32> = (0..48_000).map(|n| tone_sample(n, 48_000).unwrap()).collect();
        assert!(samples.iter().all(|&x| x == 0.0 || x.abs() == TONE_LEVEL));
        assert!(samples.iter().any(|&x| x > 0.0) && samples.iter().any(|&x| x < 0.0));
        // Whole cycles in a second: it loops seamlessly.
        assert_eq!(tone_sample(48_000, 48_000), tone_sample(0, 48_000));
        assert!(tone_sample(0, 44_100).is_some());
        assert_eq!(tone_sample(0, 32_000), None);
    }

    // Plays the inaudible tone on this PC's default output for half a second.
    #[test]
    #[ignore = "needs an audio output"]
    fn renders_on_the_default_output() {
        native::ensure_mta().unwrap();
        let enumerator = native::create_enumerator().unwrap();
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, windows::Win32::Media::Audio::eConsole) }.unwrap();
        let id = unsafe { device.GetId().unwrap().to_string().unwrap() };
        let (ended, woken) = mpsc::channel();
        let stream = Stream::start(id, ended).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(stream.is_running());
        stream.stop();
        assert!(woken.try_recv().is_err());
    }

    #[test]
    fn float_formats_only() {
        let mut format = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_IEEE_FLOAT, nChannels: 2, wBitsPerSample: 32, ..Default::default() };
        assert_eq!(float_channels(&format), Some(2));
        format.wFormatTag = 1;
        format.wBitsPerSample = 16;
        assert_eq!(float_channels(&format), None);
        let extensible = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX { wFormatTag: WAVE_FORMAT_EXTENSIBLE, nChannels: 2, wBitsPerSample: 32, cbSize: 22, ..Default::default() },
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            ..Default::default()
        };
        assert_eq!(float_channels(&extensible.Format), Some(2));
    }
}
