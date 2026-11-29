//! Loops an inaudible 18.5 kHz, 1-LSB tone on the default output so Windows keeps the Bluetooth audio stream open (no
//! wake-up delay). Active only while a session is attached and that device's low_latency (low audio latency) host
//! setting is on. Create before `ConnectionManager::start`.
use crate::app_core::{
    connection_manager::{ConnectionManager, Event},
    log, mac,
    settings_store::SettingsStore,
};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use windows::{
    Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FLAGS, SND_LOOP, SND_MEMORY, SND_PURGE},
    core::PCWSTR,
};

const SAMPLE_RATE: usize = 44_100;
const TONE_HZ: f64 = 18_500.0;
const CHANNELS: usize = 2;
// 1 s; 18 500 whole cycles, loops seamlessly.
const DATA_LENGTH: usize = SAMPLE_RATE * CHANNELS * size_of::<i16>();
const HEADER_LENGTH: usize = 44;

struct State {
    address: u64,
    playing: bool,
}

pub struct LowLatencyKeepAlive {
    settings: Arc<SettingsStore>,
    lock: Mutex<State>,
    // Built once and never freed: PlaySound reads it asynchronously for as long as it loops.
    wave: OnceLock<Box<[u8]>>,
    failed: Event<dyn Fn() + Send + Sync>,
}

impl LowLatencyKeepAlive {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let keep_alive = Arc::new(Self {
            settings: connections.settings().clone(),
            lock: Mutex::new(State { address: 0, playing: false }),
            wave: OnceLock::new(),
            failed: Event::default(),
        });
        let me = Arc::downgrade(&keep_alive);
        connections.add_attached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_attached(session.address());
            }
        });
        let me = Arc::downgrade(&keep_alive);
        connections.add_detached(move |session| {
            if let Some(me) = me.upgrade() {
                me.on_detached(session.address());
            }
        });
        let me: Weak<Self> = Arc::downgrade(&keep_alive);
        keep_alive.settings.add_host_settings_changed(move |address, _| {
            if let Some(me) = me.upgrade() {
                me.on_host_settings_changed(address);
            }
        });
        keep_alive
    }

    /// Windows refused to play the keep-alive sound. Raised on the thread that applied the change (attach: a worker
    /// thread; settings change: the caller of `set_host_settings_async`); must not block.
    pub fn add_failed(&self, handler: impl Fn() + Send + Sync + 'static) -> usize {
        self.failed.add(Arc::new(handler))
    }

    fn on_attached(&self, address: u64) {
        let mut state = self.lock.lock().unwrap();
        state.address = address;
        self.apply_locked(&mut state);
    }

    fn on_detached(&self, address: u64) {
        let mut state = self.lock.lock().unwrap();
        if state.address == address {
            state.address = 0;
            self.apply_locked(&mut state);
        }
    }

    fn on_host_settings_changed(&self, address: u64) {
        let mut state = self.lock.lock().unwrap();
        if address == state.address {
            self.apply_locked(&mut state);
        }
    }

    fn apply_locked(&self, state: &mut State) {
        let wanted = state.address != 0 && self.settings.get(state.address).low_latency;
        if wanted == state.playing {
            return;
        }
        if !wanted {
            unsafe {
                let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
            }
            state.playing = false;
            log::info("keepalive", "stopped");
            return;
        }
        let wave = self.wave.get_or_init(create_wave);
        state.playing =
            unsafe { PlaySoundW(PCWSTR(wave.as_ptr().cast()), None, SND_FLAGS(SND_MEMORY.0 | SND_LOOP.0 | SND_ASYNC.0)) }
                .as_bool();
        if !state.playing {
            log::warn("keepalive", format!("PlaySound refused for {}", mac::format(state.address)));
            for handler in self.failed.handlers() {
                handler();
            }
            return;
        }
        log::info("keepalive", format!("started for {}", mac::format(state.address)));
    }
}

fn create_wave() -> Box<[u8]> {
    let mut wave = vec![0u8; HEADER_LENGTH + DATA_LENGTH].into_boxed_slice();
    let mut put = |offset: usize, bytes: &[u8]| wave[offset..offset + bytes.len()].copy_from_slice(bytes);
    put(0, b"RIFF");
    put(4, &((HEADER_LENGTH - 8 + DATA_LENGTH) as i32).to_le_bytes());
    put(8, b"WAVEfmt ");
    put(16, &16i32.to_le_bytes());
    // PCM
    put(20, &1i16.to_le_bytes());
    put(22, &(CHANNELS as i16).to_le_bytes());
    put(24, &(SAMPLE_RATE as i32).to_le_bytes());
    put(28, &((SAMPLE_RATE * CHANNELS * size_of::<i16>()) as i32).to_le_bytes());
    put(32, &((CHANNELS * size_of::<i16>()) as i16).to_le_bytes());
    put(34, &16i16.to_le_bytes());
    put(36, b"data");
    put(40, &(DATA_LENGTH as i32).to_le_bytes());
    for n in 0..SAMPLE_RATE {
        // Math.Round rounds half to even.
        let value = ((2.0 * std::f64::consts::PI * TONE_HZ * n as f64 / SAMPLE_RATE as f64).sin().round_ties_even()
            as i16)
            .to_le_bytes();
        let offset = HEADER_LENGTH + 4 * n;
        put(offset, &value);
        put(offset + 2, &value);
    }
    wave
}
