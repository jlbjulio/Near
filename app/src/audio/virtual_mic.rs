//! Client of the Near service's virtual mic pipe (Near.Mic): sends the pair and PCM, receives the capture state
//! (raised under the internal lock; the handler must not call back in). Failures reopen with capped backoff.
use crate::app_core::{
    connection_manager::ThreadTimer,
    log, mac,
    service_pipes::{self, NamedPipeClientStream},
};
use std::{
    sync::{Arc, Mutex, MutexGuard, Weak},
    thread,
    time::Duration,
};

const MAX_PCM_BYTES: usize = 65536;
const MAX_BACKOFF_SHIFT: u32 = 6; // 1 s -> 64 s
// Five 10 ms frames: longer and the block is late anyway; the service's jitter buffer conceals the gap.
const PCM_WRITE_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CaptureState {
    Idle,
    Capturing,
    /// The virtual mic pipe cannot be opened or its capture state cannot be read.
    Unavailable,
}

struct Inner {
    pipe: Option<Arc<NamedPipeClientStream>>,
    // The 0x10 message of the pair the mic is for, sent on every (re)connect.
    device: Option<Vec<u8>>,
    state: Option<CaptureState>,
    failures: u32,
    pcm_message: Vec<u8>,
    // PCM blocks dropped by a write timeout since the last one that went through.
    dropped: u32,
}

pub struct VirtualMic {
    me: Weak<VirtualMic>,
    state_changed: Box<dyn Fn(CaptureState) + Send + Sync>,
    lock: Mutex<Inner>,
    reopen: ThreadTimer,
}

/// The 0x10 message: u64 LE address, flags, UTF-8 name.
pub fn device_message(address: u64, name: &str, reported: bool, hd_voice: bool) -> Vec<u8> {
    let mut message = Vec::with_capacity(10 + name.len());
    message.push(service_pipes::MIC_DEVICE);
    message.extend_from_slice(&address.to_le_bytes());
    message.push(
        if reported { service_pipes::MIC_NAME_REPORTED } else { 0 } | if hd_voice { service_pipes::MIC_HD_VOICE } else { 0 },
    );
    message.extend_from_slice(name.as_bytes());
    message
}

/// Fills `message` (1 + 8 + MAX_PCM_BYTES bytes) with a 0x11 message: i64 LE position, s16le PCM; returns its length.
fn pcm_message(message: &mut [u8], pcm: &[i16], position: i64) -> usize {
    message[0] = service_pipes::MIC_PCM;
    message[1..9].copy_from_slice(&position.to_le_bytes());
    for (bytes, sample) in message[9..].chunks_exact_mut(2).zip(pcm) {
        bytes.copy_from_slice(&sample.to_le_bytes());
    }
    9 + pcm.len() * 2
}

/// A 0x12 message's capture flag; None for any other message.
fn parse_capture(message: &[u8]) -> Option<bool> {
    (message.len() >= 2 && message[0] == service_pipes::MIC_CAPTURE).then(|| message[1] != 0)
}

impl VirtualMic {
    pub fn new(state_changed: Box<dyn Fn(CaptureState) + Send + Sync>) -> Arc<Self> {
        Arc::new_cyclic(|me: &Weak<VirtualMic>| {
            let owner = me.clone();
            Self {
                me: me.clone(),
                state_changed,
                lock: Mutex::new(Inner {
                    pipe: None,
                    device: None,
                    state: None,
                    failures: 0,
                    pcm_message: vec![0; 1 + 8 + MAX_PCM_BYTES],
                    dropped: 0,
                }),
                reopen: ThreadTimer::new(move || {
                    if let Some(mic) = owner.upgrade() {
                        mic.connect();
                    }
                }),
            }
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens the pipe on a worker thread; returns at once.
    pub fn open(&self) {
        if let Some(me) = self.me.upgrade() {
            thread::spawn(move || me.connect());
        }
    }

    /// Sets the pair shown as "Headset (A2DP, name)", or "Headset (HD, name)" with `hd_voice` (a model without the
    /// stereo mic). `reported`: the name came from the AirPods; a Windows name is only used for a pair the service has
    /// no name for yet. Resent on every reopen.
    pub fn set_device(&self, address: u64, name: &str, reported: bool, hd_voice: bool) {
        let message = device_message(address, name, reported, hd_voice);
        let mut inner = self.lock();
        if inner.device.as_ref() == Some(&message) {
            return;
        }
        log::info("vmic", format!("device {} \"{name}\"{}", mac::format(address), if hd_voice { " (HD voice)" } else { "" }));
        inner.device = Some(message.clone());
        if let Some(pipe) = inner.pipe.clone() {
            self.send_locked(&mut inner, &pipe, &message, "device");
        }
    }

    /// No virtual mic: the attached pair has neither the stereo mic stream nor HD voice. Resent on every reopen.
    pub fn clear_device(&self) {
        self.set_device(0, "", false, false);
    }

    /// Writes mono 48 kHz s16 PCM, its first sample at `position` on the AirPods' clock (48 kHz samples), as messages
    /// of at most 65536 PCM bytes. Dropped while the pipe is closed, and a block the service does not take within
    /// PCM_WRITE_TIMEOUT is dropped (the mic thread must not wait on it). Called by the mic thread only.
    pub fn write(&self, pcm: &[i16], position: i64) {
        // The write runs without the lock, so a stuck service never blocks the capture-state reader or a reopen.
        let (pipe, mut message) = {
            let mut inner = self.lock();
            let Some(pipe) = inner.pipe.clone() else {
                return;
            };
            (pipe, std::mem::take(&mut inner.pcm_message))
        };
        message.resize(1 + 8 + MAX_PCM_BYTES, 0);
        let mut failed = None;
        let mut timed_out = false;
        for (i, chunk) in pcm.chunks(MAX_PCM_BYTES / 2).enumerate() {
            let length = pcm_message(&mut message, chunk, position + (i * MAX_PCM_BYTES / 2) as i64);
            match pipe.write_cancellable(&message[..length], PCM_WRITE_TIMEOUT, &|| false) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    timed_out = true;
                    break;
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        let mut inner = self.lock();
        inner.pcm_message = message;
        if timed_out {
            if inner.dropped == 0 {
                log::warn("vmic", format!("PCM write took over {} ms; dropping blocks", PCM_WRITE_TIMEOUT.as_millis()));
            }
            inner.dropped += 1;
        } else if inner.dropped > 0 && failed.is_none() {
            log::info("vmic", format!("PCM writes flow again, {} blocks dropped", inner.dropped));
            inner.dropped = 0;
        }
        if let Some(e) = failed {
            // Only the pipe still open is closed; a reopen may have replaced it meanwhile.
            if inner.pipe.as_ref().is_some_and(|p| Arc::ptr_eq(p, &pipe)) {
                log::warn("vmic", format!("PCM write failed: 0x{:08X} {e}; closing", service_pipes::hresult(&e)));
                self.close_locked(&mut inner);
            }
        }
    }

    // Worker or reopen timer, one at a time: a reopen is scheduled only while the pipe is closed.
    fn connect(&self) {
        let (pipe, error) = service_pipes::connect(service_pipes::MIC_PIPE);
        let mut inner = self.lock();
        let Some(pipe) = pipe else {
            log::warn("vmic", format!("open failed, Win32 error {error}"));
            self.schedule_reopen_locked(&mut inner);
            self.set_state_locked(&mut inner, CaptureState::Unavailable);
            return;
        };
        log::info("vmic", "opened");
        inner.pipe = Some(pipe.clone());
        if let Some(device) = inner.device.clone() {
            if !self.send_locked(&mut inner, &pipe, &device, "device") {
                // The device write failed and closed it.
                return;
            }
        }
        drop(inner);
        let Some(me) = self.me.upgrade() else {
            return;
        };
        thread::spawn(move || me.read_loop(pipe));
    }

    // Capture-state messages until the pipe fails or the service closes it; then closes it unless that already
    // happened.
    fn read_loop(&self, pipe: Arc<NamedPipeClientStream>) {
        let mut buffer = [0u8; 16];
        let reason = loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break "pipe closed by the service".to_string(),
                Ok(count) => {
                    let Some(capturing) = parse_capture(&buffer[..count]) else {
                        log::warn("vmic", format!("unknown message kind 0x{:02X} ({count} bytes), ignored", buffer[0]));
                        continue;
                    };
                    let mut inner = self.lock();
                    if !inner.pipe.as_ref().is_some_and(|p| Arc::ptr_eq(p, &pipe)) {
                        return;
                    }
                    inner.failures = 0;
                    self.set_state_locked(&mut inner, if capturing { CaptureState::Capturing } else { CaptureState::Idle });
                }
                Err(e) => break format!("read failed: 0x{:08X} {e}", service_pipes::hresult(&e)),
            }
        };
        let mut inner = self.lock();
        if inner.pipe.as_ref().is_some_and(|p| Arc::ptr_eq(p, &pipe)) {
            log::warn("vmic", format!("capture state {reason}; closing"));
            self.close_locked(&mut inner);
        }
    }

    // False when the write failed and closed the pipe.
    fn send_locked(&self, inner: &mut Inner, pipe: &NamedPipeClientStream, message: &[u8], what: &str) -> bool {
        match pipe.write(message) {
            Ok(()) => true,
            Err(e) => {
                log::warn("vmic", format!("{what} write failed: 0x{:08X} {e}; closing", service_pipes::hresult(&e)));
                self.close_locked(inner);
                false
            }
        }
    }

    // A pending capture-state read ends with an error; its loop then sees the pipe is no longer current.
    fn close_locked(&self, inner: &mut Inner) {
        if let Some(pipe) = inner.pipe.take() {
            pipe.dispose();
        }
        self.schedule_reopen_locked(inner);
        self.set_state_locked(inner, CaptureState::Unavailable);
    }

    fn set_state_locked(&self, inner: &mut Inner, state: CaptureState) {
        if inner.state == Some(state) {
            return;
        }
        log::info(
            "vmic",
            format!("capture state {} -> {state:?}", inner.state.map_or_else(|| "unknown".to_string(), |s| format!("{s:?}"))),
        );
        inner.state = Some(state);
        (self.state_changed)(state);
    }

    fn schedule_reopen_locked(&self, inner: &mut Inner) {
        let delay = 1000u64 << inner.failures;
        log::info("vmic", format!("reopen in {delay} ms"));
        self.reopen.change(Some(Duration::from_millis(delay)));
        inner.failures = (inner.failures + 1).min(MAX_BACKOFF_SHIFT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_message_carries_address_flags_and_name() {
        let message = device_message(0x40DA_5C66_8CB3, "Ana’s AirPods", true, true);
        assert_eq!(message[0], 0x10);
        assert_eq!(u64::from_le_bytes(message[1..9].try_into().unwrap()), 0x40DA_5C66_8CB3);
        assert_eq!(message[9], 3);
        assert_eq!(&message[10..], "Ana’s AirPods".as_bytes());
        assert_eq!(device_message(0, "", false, false), [0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn pcm_message_is_position_then_samples() {
        let mut message = vec![0u8; 1 + 8 + MAX_PCM_BYTES];
        let length = pcm_message(&mut message, &[1, -2], -5);
        assert_eq!(&message[..length], [0x11, 0xFB, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 1, 0, 0xFE, 0xFF]);
    }

    #[test]
    fn capture_state_needs_kind_and_flag() {
        assert_eq!(parse_capture(&[0x12, 1]), Some(true));
        assert_eq!(parse_capture(&[0x12, 0]), Some(false));
        assert_eq!(parse_capture(&[0x12]), None);
        assert_eq!(parse_capture(&[0x13, 1]), None);
    }
}
