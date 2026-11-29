//! AAP session: connection, command and read loop.
//! The methods block (call them from a worker thread, not the UI thread), except `dispose_async`.
//! A cancellation token is an `Option<&AtomicBool>` checked while waiting; failures are `SessionError` variants.
use crate::app_core::{
    aap::{self, ProximityKeys},
    device_state::{
        DeviceCapabilities, DeviceChange, DeviceState, HeartRateStatus, HoldDuration, ListeningMode, MicSide,
        PodSettings, PressSpeed, SessionStatus, StemModes,
    },
    log, mac, models, native,
    service_pipes::{self, NamedPipeClientStream},
    settings_store::{self, SettingsStore},
};
use std::{
    any::Any,
    collections::HashMap,
    fmt, io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SessionEnd {
    /// Closed by Near.
    Closed,
    /// The service ended the channel with 1167: the ACL link is gone.
    LinkLost,
    /// Any other channel end (closed by the AirPods, other error), read error or end of stream.
    Failed,
    /// Closed by the session itself: no handshake reply, init writes failed, or the initial 0x09 report never came.
    NoInitialReport,
}

/// HD voice link state reported by the service (0x04).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum VoiceLinkState {
    Down = 0,
    Up = 1,
    /// No codec worked.
    Failed = 2,
}

impl VoiceLinkState {
    pub fn from_repr(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Down,
            1 => Self::Up,
            2 => Self::Failed,
            _ => return None,
        })
    }
}

/// An HD voice link report: HFP codec ID, interval in 0.625 ms slots, over-the-air packet lengths.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct VoiceLink {
    pub state: VoiceLinkState,
    pub codec: u16,
    pub interval: u8,
    pub packet_in: u16,
    pub packet_out: u16,
}

/// Why a session command failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionError {
    /// The caller's cancel flag was set.
    Cancelled,
    /// The device lacks the feature.
    InvalidOperation(&'static str),
    /// A value outside the range the device accepts.
    ArgumentOutOfRange(&'static str),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("The operation was canceled."),
            Self::InvalidOperation(m) | Self::ArgumentOutOfRange(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for SessionError {}

pub type ChangedHandler = dyn Fn(DeviceChange) + Send + Sync;
/// Raw inbound AAP packet; the slice is valid only during the call.
pub type PacketHandler = dyn Fn(&[u8]) + Send + Sync;
pub type CallAudioHandler = dyn Fn(bool) + Send + Sync;
pub type VoiceLinkHandler = dyn Fn(VoiceLink) + Send + Sync;

// AAP packets are at most 1691 bytes; HD voice data messages may carry several voice packets.
const READ_BUFFER_SIZE: usize = 65536;
// An L2CAP write normally completes in milliseconds; 5 s means the channel is stuck. The write is then cancelled
// (CancelIoEx) and its completion awaited, so no buffer outlives it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const KEYS_TIMEOUT: Duration = Duration::from_secs(3);
// The 0x09 settings report has no end marker and may come right after the handshake or over 30 s later. It counts as
// done 1 s after the first 0x09; without one in time the session closes itself and is reopened.
const INITIAL_REPORT_WINDOW: Duration = Duration::from_secs(1);
const INITIAL_REPORT_TIMEOUT: Duration = Duration::from_secs(60);
const HEART_RATE_FIRST_READING_TIMEOUT: Duration = Duration::from_secs(12);
const HEART_RATE_ATTEMPTS: usize = 3;
const HEART_RATE_PERIOD_US: u32 = 1_000_000;
// How often waits check their cancel flags.
const POLL: Duration = Duration::from_millis(20);
// Writes in a row that time out before the channel counts as stuck.
const STUCK_WRITES: u8 = 3;

type Save = Box<dyn FnOnce() -> io::Result<()> + Send>;

/// One open AAP channel through the Near service. Packet and voice handlers run on the read loop, changed handlers on
/// worker threads serialized under the state lock. Handlers must not block.
pub struct AapSession {
    me: Weak<AapSession>,
    address: u64,
    state: Arc<DeviceState>,
    // The open AAP pipe (message mode): one packet per message out; in, a kind byte, then a packet or the channel end.
    stream: Arc<NamedPipeClientStream>,
    settings: Arc<SettingsStore>,
    write_gate: Gate,
    // Serializes stem-cycle (0x1A) writes from attach, set_stem_modes and Allow Off.
    stem_gate: Gate,
    // Serializes set_heart_rate (user toggles and the restart after a re-attach).
    heart_rate_gate: Gate,
    // Serializes Hearing Aid and Media Assist changes: each computes the shared Hearing Assist (0x33) from the state.
    hearing_gate: Gate,
    // Life token: set once when the session closes.
    life: AtomicBool,
    state_lock: Mutex<Locked>,
    first_packet: Mutex<Option<Arc<Signal>>>,
    first_setting: Mutex<Option<Arc<Signal>>>,
    keys_reply: Mutex<Option<Arc<Signal>>>,
    heart_rate_reading: Mutex<Option<Arc<Signal>>>,
    heart_rate: Mutex<HeartRateRun>,
    read_loop: Arc<Completion<SessionEnd>>,
    stream_sequence: AtomicU8,
    // Reported capability set last queued for settings (read loop and initialization).
    saved_reported: Mutex<DeviceCapabilities>,
    call_audio: AtomicBool,
    // Settings writes run on the save thread, never on the read loop (which also carries mic audio) or under the
    // state lock. One pending save per kind, so a burst is one write and the last value wins.
    saves: Mutex<Saves>,
    // Set before life so the read loop ends with NoInitialReport.
    no_initial_report: AtomicBool,
    // Writes in a row that timed out; at STUCK_WRITES the channel counts as stuck and the session ends as Failed
    // (`stuck`, set before life), so the connection manager reopens it while the link is up.
    write_timeouts: AtomicU8,
    stuck: AtomicBool,
    // Heart rate ran in the session this one replaced (carry_over): started again once Ready.
    resume_heart_rate: AtomicBool,
    // Read loop: 0x58 mic audio packets are logged as one count at the end of the session.
    audio: Mutex<(u64, Instant)>,
    // Read loop: the last inbound packet per opcode, so a repeat of the same content is not logged again.
    last_inbound: Mutex<HashMap<i32, Vec<u8>>>,
    changed: Event<ChangedHandler>,
    packet_received: Event<PacketHandler>,
    call_audio_changed: Event<CallAudioHandler>,
    voice_link_changed: Event<VoiceLinkHandler>,
    voice_data_received: Event<PacketHandler>,
}

// Guarded by the state lock.
struct Locked {
    // Pod-saved settings last queued for settings.
    saved_pod_settings: PodSettings,
    // True while watch_listening_modes runs.
    watching_modes: bool,
}

struct HeartRateRun {
    cancel: Option<Arc<AtomicBool>>,
    task: Arc<Completion<()>>,
}

struct Saves {
    pending: Vec<(&'static str, Save)>,
    running: bool,
    done: Arc<Completion<()>>,
}

impl AapSession {
    /// `product_id`: the pair's Bluetooth product ID (`LinkDevice::product_id`), 0 when unknown.
    pub fn new(
        address: u64,
        stream: Arc<NamedPipeClientStream>,
        settings: Arc<SettingsStore>,
        product_id: u16,
    ) -> Arc<Self> {
        // The AirPods send 0x1D (model) only once this PC is their active device, which can take half a minute;
        // until then the stored or product-ID model is used but not saved.
        let model_number =
            settings.get_model(address).map(|m| m.number).or_else(|| models::model_number_of(product_id).map(String::from));
        let baseline = models::from_model_number(model_number.as_deref())
            .map_or(DeviceCapabilities::NONE, |m| m.capabilities);
        let saved_pod_settings = settings.get_pod_settings(address);
        let state = DeviceState::new(settings.get_capabilities(address), baseline, saved_pod_settings.clone());
        state.set_model_number(model_number);
        // The AirPods never report 0x0A, 0x01 or 0x34, so the stored values are the starting state and are written on
        // attach; a device report of 0x0A or 0x01 still replaces them.
        state.set_setting(aap::EAR_DETECTION_ID, aap::bool(settings.get_ear_detection(address)));
        state.set_setting(aap::MIC_SIDE_ID, settings.get_mic_side(address) as u8);
        state.set_setting(aap::ALLOW_OFF_ID, aap::bool(settings.get_allow_off(address)));
        let saved_reported = state.reported();
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            address,
            state,
            stream,
            settings,
            write_gate: Gate::default(),
            stem_gate: Gate::default(),
            heart_rate_gate: Gate::default(),
            hearing_gate: Gate::default(),
            life: AtomicBool::new(false),
            state_lock: Mutex::new(Locked { saved_pod_settings, watching_modes: false }),
            first_packet: Mutex::new(None),
            first_setting: Mutex::new(None),
            keys_reply: Mutex::new(None),
            heart_rate_reading: Mutex::new(None),
            heart_rate: Mutex::new(HeartRateRun { cancel: None, task: Completion::done(()) }),
            read_loop: Completion::new(Some(SessionEnd::Closed)),
            stream_sequence: AtomicU8::new(0),
            saved_reported: Mutex::new(saved_reported),
            call_audio: AtomicBool::new(false),
            saves: Mutex::new(Saves { pending: Vec::new(), running: false, done: Completion::done(()) }),
            no_initial_report: AtomicBool::new(false),
            write_timeouts: AtomicU8::new(0),
            stuck: AtomicBool::new(false),
            resume_heart_rate: AtomicBool::new(false),
            audio: Mutex::new((0, Instant::now())),
            last_inbound: Mutex::new(HashMap::new()),
            changed: Event::default(),
            packet_received: Event::default(),
            call_audio_changed: Event::default(),
            voice_link_changed: Event::default(),
            voice_data_received: Event::default(),
        })
    }

    pub fn address(&self) -> u64 {
        self.address
    }

    pub fn state(&self) -> Arc<DeviceState> {
        self.state.clone()
    }

    /// Every inbound packet (including 0x58 mic audio), before it is parsed. Returns the id for `remove_packet_received`.
    pub fn add_packet_received(&self, handler: impl Fn(&[u8]) + Send + Sync + 'static) -> usize {
        self.packet_received.add(Arc::new(handler))
    }

    pub fn remove_packet_received(&self, id: usize) {
        self.packet_received.remove(id);
    }

    /// At most one per inbound packet or command; never raised when nothing changed. Returns the id for
    /// `remove_changed`.
    pub fn add_changed(&self, handler: impl Fn(DeviceChange) + Send + Sync + 'static) -> usize {
        self.changed.add(Arc::new(handler))
    }

    pub fn remove_changed(&self, id: usize) {
        self.changed.remove(id);
    }

    /// Call audio (Hands-Free) starts being set up on this link (true) or ends; raised on the read loop.
    pub fn add_call_audio_changed(&self, handler: impl Fn(bool) + Send + Sync + 'static) -> usize {
        self.call_audio_changed.add(Arc::new(handler))
    }

    pub fn remove_call_audio_changed(&self, id: usize) {
        self.call_audio_changed.remove(id);
    }

    /// Call audio is being set up or is up on this link.
    pub fn call_audio(&self) -> bool {
        self.call_audio.load(Ordering::SeqCst)
    }

    /// The service's HD voice link changed state or codec; raised on the read loop.
    pub fn add_voice_link_changed(&self, handler: impl Fn(VoiceLink) + Send + Sync + 'static) -> usize {
        self.voice_link_changed.add(Arc::new(handler))
    }

    pub fn remove_voice_link_changed(&self, id: usize) {
        self.voice_link_changed.remove(id);
    }

    /// HD voice uplink data as it came over the air (whole packets, in order); raised on the read loop.
    pub fn add_voice_data_received(&self, handler: impl Fn(&[u8]) + Send + Sync + 'static) -> usize {
        self.voice_data_received.add(Arc::new(handler))
    }

    pub fn remove_voice_data_received(&self, id: usize) {
        self.voice_data_received.remove(id);
    }

    /// True once the read loop has ended (also true before `start`).
    pub fn is_completed(&self) -> bool {
        self.read_loop.get().is_some()
    }

    /// Blocks until the read loop ends and returns how it ended.
    pub fn completion(&self) -> SessionEnd {
        self.read_loop.wait()
    }

    /// Automatic re-attach, before `start`: shows the previous session's battery and ear state until this one reports
    /// its own, and restarts heart rate once Ready if it was on.
    pub fn carry_over(&self, previous: &AapSession) {
        self.state.carry_over(&previous.state);
        self.resume_heart_rate.store(previous.state.heart_rate() != HeartRateStatus::Off, Ordering::SeqCst);
    }

    pub fn start(&self) {
        self.read_loop.reset();
        let me = self.arc();
        thread::spawn(move || {
            let end = me.read_loop_run();
            me.read_loop.set(end);
        });
        let me = self.arc();
        thread::spawn(move || me.initialize());
    }

    /// False when the session is closed or the write failed or timed out; Err only when `ct` is set.
    pub fn write(&self, packet: &[u8], ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.write_message(packet, true, Ct::token(ct))
    }

    /// Writes an HD voice message (0xF1 start/stop, 0xF2 downlink data, 0xF3 silence); false like `write`.
    pub fn write_voice(&self, kind: u8, payload: &[u8]) -> bool {
        let mut message = Vec::with_capacity(1 + payload.len());
        message.push(kind);
        message.extend_from_slice(payload);
        self.write_message(&message, false, Ct::default()).unwrap_or(false)
    }

    fn write_message(&self, message: &[u8], log_packet: bool, ct: Ct<'_>) -> Result<bool, SessionError> {
        let _gate = self.write_gate.enter(ct)?;
        if self.closing() {
            log::info("aap", "write skipped: session closed");
            return Ok(false);
        }
        if log_packet {
            log::packet(true, message);
        }
        match self.stream.write_cancellable(message, WRITE_TIMEOUT, &|| ct.is_cancelled()) {
            Ok(()) => {
                self.write_timeouts.store(0, Ordering::SeqCst);
                Ok(true)
            }
            Err(e) if is_cancel(&e) => {
                if ct.is_cancelled() {
                    return Err(SessionError::Cancelled);
                }
                if self.closing() {
                    log::warn("aap", "write cancelled: session closing");
                } else if e.kind() == io::ErrorKind::TimedOut {
                    let timeouts = self.write_timeouts.fetch_add(1, Ordering::SeqCst) + 1;
                    log::warn("aap", format!("write timed out after 5 s ({timeouts} in a row)"));
                    if timeouts >= STUCK_WRITES {
                        log::warn("aap", "channel stuck: closing the session to reopen it");
                        self.stuck.store(true, Ordering::SeqCst);
                        self.cancel_life();
                    }
                }
                Ok(false)
            }
            Err(e) => {
                log::warn("aap", format!("write failed: 0x{:08X} {e}", service_pipes::hresult(&e)));
                Ok(false)
            }
        }
    }

    /// The newest request stays shown until reported back, so echoes of earlier requests cause no flicker.
    pub fn set_listening_mode(&self, mode: ListeningMode, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.set_listening_mode_ct(mode, Ct::token(ct))
    }

    fn set_listening_mode_ct(&self, mode: ListeningMode, ct: Ct<'_>) -> Result<bool, SessionError> {
        let id = {
            let mut locked = self.lock_state();
            let id = self.state.push_listening_mode(mode as u8);
            if !locked.watching_modes {
                locked.watching_modes = true;
                let me = self.arc();
                thread::spawn(move || me.watch_listening_modes());
            }
            id
        };
        log::info("aap", format!("listening mode {mode:?} requested"));
        let packet = aap::setting(aap::LISTENING_MODE_ID, mode as u8);
        let written = match self.write_message(&packet, true, ct) {
            Ok(written) => written,
            Err(e) => {
                self.drop_listening_mode(id);
                return Err(e);
            }
        };
        if !written {
            self.drop_listening_mode(id);
            return Ok(false);
        }
        let mut locked = self.lock_state();
        // Optimistic update, unless a newer request was made meanwhile.
        if self.state.is_newest_listening_mode(id) {
            let change = aap::apply_setting(&packet, &self.state);
            if !change.is_empty() {
                self.raise_changed(change);
                self.save_pod_settings(&mut locked, change);
            }
        }
        Ok(true)
    }

    /// Writes 0x0A; once written it is stored and written again on every attach.
    pub fn set_ear_detection(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        if !self.send_setting(&aap::setting(aap::EAR_DETECTION_ID, aap::bool(on)), Ct::token(ct))? {
            return Ok(false);
        }
        self.save_ear_detection(on);
        Ok(true)
    }

    pub fn set_conversation_awareness(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.send_setting(&aap::setting(aap::CONVERSATION_AWARENESS_ID, aap::bool(on)), Ct::token(ct))
    }

    pub fn set_personalized_volume(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.send_setting(&aap::setting(aap::PERSONALIZED_VOLUME_ID, aap::bool(on)), Ct::token(ct))
    }

    pub fn set_one_bud_anc(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.send_setting(&aap::setting(aap::ONE_BUD_ANC_ID, aap::bool(on)), Ct::token(ct))
    }

    /// Writes 0x34; once written it is stored and written again on every attach. Off also drops Off from the stem
    /// cycle and moves an Off listening mode to Transparency.
    pub fn set_allow_off(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        if !self.state.capabilities().intersects(DeviceCapabilities::ALLOW_OFF) {
            return Err(SessionError::InvalidOperation("This AirPods device has no Allow Off setting."));
        }
        let ct = Ct::token(ct);
        if !self.send_setting(&aap::setting(aap::ALLOW_OFF_ID, aap::bool(on)), ct)? {
            return Ok(false);
        }
        self.save_allow_off(on);
        if !on {
            self.enforce_allow_off(ct)?;
        }
        Ok(true)
    }

    /// Writes 0x01; once written it is stored and written again on every attach.
    pub fn set_mic_side(&self, side: MicSide, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        if !self.send_setting(&aap::setting(aap::MIC_SIDE_ID, side as u8), Ct::token(ct))? {
            return Ok(false);
        }
        self.save_mic_side(side);
        Ok(true)
    }

    pub fn set_press_speed(&self, speed: PressSpeed, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.send_setting(&aap::setting(aap::PRESS_SPEED_ID, speed as u8), Ct::token(ct))
    }

    pub fn set_hold_duration(&self, duration: HoldDuration, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.send_setting(&aap::setting(aap::HOLD_DURATION_ID, duration as u8), Ct::token(ct))
    }

    /// Writes the stem press-and-hold cycle (0x1A); once written it is stored and written again on every attach.
    pub fn set_stem_modes(&self, modes: StemModes, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        if !aap::is_valid_stem_modes(modes) {
            return Err(SessionError::ArgumentOutOfRange(
                "Select at least two of Off, Noise Cancellation, Transparency and Adaptive.",
            ));
        }
        let capabilities = self.state.capabilities();
        if !capabilities.intersects(DeviceCapabilities::LISTENING_MODE) {
            return Err(SessionError::InvalidOperation("This AirPods device has no listening modes."));
        }
        if modes.intersects(StemModes::ADAPTIVE) && !capabilities.intersects(DeviceCapabilities::ADAPTIVE) {
            return Err(SessionError::InvalidOperation("This AirPods device has no Adaptive listening mode."));
        }
        let ct = Ct::token(ct);
        let _gate = self.stem_gate.enter(ct)?;
        log::info("aap", format!("stem modes {modes} (0x{:02X}) requested", modes.0));
        if !self.write_stem_modes(modes, ct)? {
            return Ok(false);
        }
        if let Err(e) = self.settings.set_stem_modes(self.address, modes) {
            // The device has it; the next attach writes the previously stored mask again.
            log::warn("aap", format!("stem modes not saved: {e}"));
        }
        Ok(true)
    }

    /// 0..100 (1-byte form).
    pub fn set_tone_volume(&self, volume: u8, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        if volume > 100 {
            return Err(SessionError::ArgumentOutOfRange("volume must be at most 100."));
        }
        self.send_setting(&aap::tone_volume(volume), Ct::token(ct))
    }

    /// Adaptive Audio strength, 0..100.
    pub fn set_adaptive_strength(&self, strength: u8, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        if strength > 100 {
            return Err(SessionError::ArgumentOutOfRange("strength must be at most 100."));
        }
        self.send_setting(&aap::adaptive_strength(strength), Ct::token(ct))
    }

    pub fn set_hearing_aid(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.set_hearing_modes(Some(on), None, None, Ct::token(ct))
    }

    pub fn set_media_assist_calls(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.set_hearing_modes(None, Some(on), None, Ct::token(ct))
    }

    pub fn set_media_assist_media(&self, on: bool, ct: Option<&AtomicBool>) -> Result<bool, SessionError> {
        self.set_hearing_modes(None, None, Some(on), Ct::token(ct))
    }

    /// Hearing Aid (0x2C) and Media Assist (0x53) share Hearing Assist (0x33), on while any is on; None keeps the shown
    /// value. Turning 0x33 on writes the others first, turning it off writes 0x33 first, 300 ms apart.
    fn set_hearing_modes(
        &self,
        hearing_aid: Option<bool>,
        calls: Option<bool>,
        media: Option<bool>,
        ct: Ct<'_>,
    ) -> Result<bool, SessionError> {
        if self.state.hearing_aid_enrolled() != Some(true) {
            return Err(SessionError::InvalidOperation(
                "Hearing Aid has not been reported as configured on this AirPods device.",
            ));
        }
        let _gate = self.hearing_gate.enter(ct)?;
        let s = &self.state;
        let record = s.media_assist_record();
        if record.is_none() && (calls.is_some() || media.is_some()) {
            return Err(SessionError::InvalidOperation("Media Assist has not been reported by this AirPods device."));
        }
        let aid = hearing_aid.unwrap_or_else(|| s.hearing_aid_enabled());
        let assist_calls = calls.unwrap_or_else(|| s.media_assist_calls() == Some(true));
        let assist_media = media.unwrap_or_else(|| s.media_assist_media() == Some(true));
        let mut modes = Vec::new();
        if s.hearing_aid_enabled_byte() != aap::bool(aid) {
            modes.push(aap::hearing_aid(aid));
        }
        if let Some(record) = &record
            && (record[aap::MEDIA_ASSIST_CALLS_OFFSET] != aap::bool(assist_calls)
                || record[aap::MEDIA_ASSIST_MEDIA_OFFSET] != aap::bool(assist_media))
        {
            modes.push(aap::media_assist(record, assist_calls, assist_media));
        }
        let assist = aid || assist_calls || assist_media;
        log::info(
            "aap",
            format!("hearing modes requested: hearing aid {aid}, media assist calls {assist_calls}, media {assist_media}"),
        );
        if s.hearing_assist() == Some(assist) {
            return self.send_hearing_modes(&modes, ct);
        }
        let hearing_assist = aap::setting(aap::HEARING_ASSIST_ID, aap::bool(assist));
        if assist {
            if !self.send_hearing_modes(&modes, ct)? {
                return Ok(false);
            }
            if !modes.is_empty() {
                delay(Duration::from_millis(300), ct)?;
            }
            return self.send_setting(&hearing_assist, ct);
        }
        if !self.send_setting(&hearing_assist, ct)? {
            return Ok(false);
        }
        if !modes.is_empty() {
            delay(Duration::from_millis(300), ct)?;
        }
        self.send_hearing_modes(&modes, ct)
    }

    // 0x2C settings and 0x53 records in order; false at the first one not written.
    fn send_hearing_modes(&self, packets: &[Vec<u8>], ct: Ct<'_>) -> Result<bool, SessionError> {
        for packet in packets {
            let written =
                if aap::is_setting(packet) { self.send_setting(packet, ct)? } else { self.send_media_assist(packet, ct)? };
            if !written {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Starts (3 attempts of 12 s each for a first reading) or stops the heart-rate stream. Calls are serialized and a
    /// stop waits for any running start, so the last call wins.
    pub fn set_heart_rate(&self, on: bool) -> Result<bool, SessionError> {
        if on && !self.state.heart_rate_supported() {
            return Err(SessionError::InvalidOperation(
                "Heart-rate streaming is only enabled for a device that reports AirPods Pro 3 support.",
            ));
        }
        let _gate = self.heart_rate_gate.enter(Ct::default())?;
        let previous = {
            let mut run = lock(&self.heart_rate);
            run.cancel.take().map(|cancel| (cancel, run.task.clone()))
        };
        if let Some((cancel, task)) = previous {
            cancel.store(true, Ordering::SeqCst);
            task.wait();
        }
        if on {
            self.set_heart_rate_status(HeartRateStatus::Starting, false);
            let cancel = Arc::new(AtomicBool::new(false));
            let task = Completion::new(None);
            *lock(&self.heart_rate) = HeartRateRun { cancel: Some(cancel.clone()), task: task.clone() };
            let me = self.arc();
            thread::spawn(move || {
                me.run_heart_rate(&cancel);
                task.set(());
            });
            return Ok(true);
        }
        self.set_heart_rate_status(HeartRateStatus::Off, true);
        Ok(self.write(&aap::heart_rate_stream(self.next_sequence(), aap::HEART_RATE_SERVICE, 0), None)?
            && self.write(&aap::heart_rate_stream(self.next_sequence(), aap::HEART_RATE_LEGACY_SERVICE, 0), None)?)
    }

    /// Closes the channel: waits for the read loop, heart rate and queued settings writes, then closes the pipe.
    /// Blocking.
    pub fn dispose_async(&self) {
        log::info("aap", format!("close session {}", mac::format(self.address)));
        self.cancel_life();
        self.read_loop.wait();
        {
            let mut audio = lock(&self.audio);
            if audio.0 > 0 {
                log::info("aap", format!("RX 0x58 audio x{} over {} ms", audio.0, audio.1.elapsed().as_millis()));
                audio.0 = 0;
            }
        }
        let heart_rate = lock(&self.heart_rate).task.clone();
        heart_rate.wait();
        // Queued settings writes finish before the session is gone (run_saves logs its own errors).
        let saves = lock(&self.saves).done.clone();
        saves.wait();
        // Always: the service allows one client per channel (170), a leaked pipe fails every re-attach.
        self.stream.dispose();
    }

    fn arc(&self) -> Arc<Self> {
        self.me.upgrade().expect("AapSession is used through its Arc")
    }

    fn closing(&self) -> bool {
        self.life.load(Ordering::SeqCst)
    }

    fn cancel_life(&self) {
        self.life.store(true, Ordering::SeqCst);
        self.stream.abort();
    }

    fn lock_state(&self) -> MutexGuard<'_, Locked> {
        lock(&self.state_lock)
    }

    fn raise_changed(&self, change: DeviceChange) {
        for handler in self.changed.handlers() {
            handler(change);
        }
    }

    fn next_sequence(&self) -> u8 {
        self.stream_sequence.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
    }

    fn read_loop_run(&self) -> SessionEnd {
        let mut buffer = vec![0u8; 1 + READ_BUFFER_SIZE];
        loop {
            let count = match self.stream.read(&mut buffer) {
                Ok(count) => count,
                Err(_) if self.closing() => {
                    return if self.stuck.load(Ordering::SeqCst) {
                        SessionEnd::Failed
                    } else if self.no_initial_report.load(Ordering::SeqCst) {
                        SessionEnd::NoInitialReport
                    } else {
                        SessionEnd::Closed
                    };
                }
                Err(e) => {
                    log::warn("aap", format!("read failed: {:?} 0x{:08X} {e}", e.kind(), service_pipes::hresult(&e)));
                    return SessionEnd::Failed;
                }
            };
            if count == 0 {
                log::warn("aap", "read: end of stream");
                return SessionEnd::Failed;
            }
            let kind = buffer[0];
            if kind == service_pipes::AAP_ENDED {
                // The service closes the pipe after this message.
                if count < 5 {
                    log::warn("aap", "read: channel ended, no error code");
                    return SessionEnd::Failed;
                }
                let error = i32::from_le_bytes([buffer[1], buffer[2], buffer[3], buffer[4]]);
                if error == native::ERROR_DEVICE_NOT_CONNECTED as i32 {
                    log::warn("aap", "read: channel ended, 1167 (device not connected)");
                    return SessionEnd::LinkLost;
                }
                log::warn(
                    "aap",
                    format!(
                        "read: channel ended, Win32 error {error}{}",
                        if error == 0 { " (closed by the AirPods)" } else { "" }
                    ),
                );
                return SessionEnd::Failed;
            }
            if kind == service_pipes::AAP_CALL_AUDIO && count >= 2 {
                let on = buffer[1] != 0;
                self.call_audio.store(on, Ordering::SeqCst);
                log::info("aap", format!("call audio {} on the link", if on { "starting" } else { "ended" }));
                guarded("call audio handler failed", || {
                    for handler in self.call_audio_changed.handlers() {
                        handler(on);
                    }
                });
                continue;
            }
            if kind == service_pipes::VOICE_STATE && count >= 9 {
                let m = &buffer[1..count];
                let Some(state) = VoiceLinkState::from_repr(m[0]) else {
                    log::warn("aap", format!("read: unknown voice link state {}, ignored", m[0]));
                    continue;
                };
                let link = VoiceLink {
                    state,
                    codec: u16::from_le_bytes([m[1], m[2]]),
                    interval: m[3],
                    packet_in: u16::from_le_bytes([m[4], m[5]]),
                    packet_out: u16::from_le_bytes([m[6], m[7]]),
                };
                log::info(
                    "aap",
                    format!(
                        "voice link {:?}: codec {}, interval {} slots, packets {} in / {} out",
                        link.state, link.codec, link.interval, link.packet_in, link.packet_out
                    ),
                );
                guarded("voice link handler failed", || {
                    for handler in self.voice_link_changed.handlers() {
                        handler(link);
                    }
                });
                continue;
            }
            if kind == service_pipes::VOICE_DATA {
                guarded("voice data handler failed", || {
                    for handler in self.voice_data_received.handlers() {
                        handler(&buffer[1..count]);
                    }
                });
                continue;
            }
            if kind != service_pipes::AAP_PACKET {
                log::warn("aap", format!("read: unknown message kind 0x{kind:02X} ({count} bytes), ignored"));
                continue;
            }
            // A panicking handler must not end the session with its stream still open.
            guarded("packet handler failed", || self.on_packet(&buffer[1..count]));
        }
    }

    fn on_packet(&self, packet: &[u8]) {
        self.log_inbound(packet);
        for handler in self.packet_received.handlers() {
            handler(packet);
        }
        let is_setting = aap::is_setting(packet);
        set_signal(&self.first_packet);
        if is_setting {
            set_signal(&self.first_setting);
        }
        if let (true, keys) = aap::try_parse_keys(packet) {
            self.on_keys(keys);
        }
        let change = {
            let mut locked = self.lock_state();
            let change = aap::apply(packet, &self.state);
            if !change.is_empty() {
                self.raise_changed(change);
                self.save_pod_settings(&mut locked, change);
            }
            change
        };
        if change.intersects(DeviceChange::HEART_RATE) {
            set_signal(&self.heart_rate_reading);
        }
        if self.state.initial_report_done() && self.state.reported() != *lock(&self.saved_reported) {
            self.save_capabilities();
        }
        if is_setting && packet[6] == aap::EAR_DETECTION_ID && matches!(packet[7], 0x01 | 0x02) {
            log::info(
                "aap",
                format!("device reports ear detection {}; stored", if packet[7] == 0x01 { "on" } else { "off" }),
            );
            self.save_ear_detection(packet[7] == 0x01);
        }
        // Mic side (0x01): 00 Automatic, 01 Right, 02 Left.
        if is_setting
            && packet[6] == aap::MIC_SIDE_ID
            && let Some(side) = MicSide::from_repr(packet[7])
        {
            log::info("aap", format!("device reports mic side {side:?}; stored"));
            self.save_mic_side(side);
        }
    }

    // DeviceChange::KEYS is raised by the save, once the store has the keys.
    fn on_keys(&self, keys: Option<ProximityKeys>) {
        set_signal(&self.keys_reply);
        let Some(keys) = keys else {
            log::warn("aap", "keys reply without IRK and ENC_KEY");
            return;
        };
        let (me, settings, address) = (self.me.clone(), self.settings.clone(), self.address);
        self.queue_save(
            "keys",
            Box::new(move || {
                let stored = settings.set_keys(address, keys)?;
                log::info("aap", if stored { "keys reply: stored (new or changed)" } else { "keys reply: same as stored" });
                if stored && let Some(me) = me.upgrade() {
                    let _locked = me.lock_state();
                    me.raise_changed(DeviceChange::KEYS);
                }
                Ok(())
            }),
        );
    }

    // Inbound packets as hex when they differ from the last one with the same opcode, except 0x58 mic audio (counted)
    // and the 0x31 keys reply (length only).
    fn log_inbound(&self, packet: &[u8]) {
        let opcode = if packet.len() >= 6 && packet[..4] == [0x04, 0x00, 0x04, 0x00] {
            packet[4] as i32 | (packet[5] as i32) << 8
        } else {
            -1
        };
        if opcode == 0x58 {
            let mut audio = lock(&self.audio);
            if audio.0 == 0 {
                audio.1 = Instant::now();
            }
            audio.0 += 1;
        } else if opcode == 0x31 {
            log::info("aap", format!("RX 0x31 keys reply, {} bytes (content not logged)", packet.len()));
        } else {
            let mut last = lock(&self.last_inbound);
            if last.get(&opcode).is_none_or(|l| l.as_slice() != packet) {
                last.insert(opcode, packet.to_vec());
                log::packet(false, packet);
            }
        }
    }

    fn initialize(&self) {
        if self.initialize_steps().is_err() {
            // Session closed.
            log::info("aap", "init: stopped, session closed");
        }
    }

    // Handshake -> any reply -> 100 ms -> feature flags -> notifications (filter carries the stored ear detection)
    // -> 1 s -> allow off -> stem modes -> ear detection -> mic side -> proximity keys (one retry).
    fn initialize_steps(&self) -> Result<(), SessionError> {
        let ct = Ct::flag(&self.life);
        log::info("aap", format!("init {}: handshake", mac::format(self.address)));
        let first = new_signal(&self.first_packet);
        let first_setting = new_signal(&self.first_setting);
        if !self.write_message(aap::HANDSHAKE, true, ct)? || !wait(&first, HANDSHAKE_TIMEOUT, ct)? {
            log::warn("aap", "init: handshake not written or no packet within 10 s; closing the session");
            self.set_status(SessionStatus::NoResponse);
            return self.close_without_initial_report(ct);
        }
        delay(Duration::from_millis(100), ct)?;
        if !self.write_message(aap::FEATURE_FLAGS, true, ct)?
            || !self.write_message(&aap::request_notifications(self.settings.get_ear_detection(self.address)), true, ct)?
        {
            log::warn("aap", "init: feature flags / notification request not written; closing the session");
            return self.close_without_initial_report(ct);
        }
        self.set_status(SessionStatus::Ready);
        let me = self.arc();
        thread::spawn(move || me.finish_initial_report(&first_setting));
        if self.resume_heart_rate.load(Ordering::SeqCst) {
            log::info("aap", "init: starting heart rate again (it ran in the session this one replaced)");
            if let Err(e) = self.set_heart_rate(true) {
                log::warn("aap", format!("init: heart rate not started: {e}"));
            }
        }
        delay(INITIAL_REPORT_WINDOW, ct)?;
        if self.state.capabilities().intersects(DeviceCapabilities::ALLOW_OFF) {
            let allow_off = self.settings.get_allow_off(self.address);
            log::info("aap", format!("init: writing allow off {}", if allow_off { "on" } else { "off" }));
            if !self.send_setting(&aap::setting(aap::ALLOW_OFF_ID, aap::bool(allow_off)), ct)? {
                log::warn("aap", "init: allow off not written");
            }
        }
        self.write_stem_modes_on_attach(ct)?;
        let ear_detection = self.settings.get_ear_detection(self.address);
        log::info("aap", format!("init: writing ear detection {}", if ear_detection { "on" } else { "off" }));
        if !self.send_setting(&aap::setting(aap::EAR_DETECTION_ID, aap::bool(ear_detection)), ct)? {
            log::warn("aap", "init: ear detection not written");
        }
        let mic_side = self.settings.get_mic_side(self.address);
        log::info("aap", format!("init: writing mic side {mic_side:?}"));
        if !self.send_setting(&aap::setting(aap::MIC_SIDE_ID, mic_side as u8), ct)? {
            log::warn("aap", "init: mic side not written");
        }
        for attempt in 0..2 {
            let reply = new_signal(&self.keys_reply);
            if !self.write_message(aap::REQUEST_KEYS, true, ct)? || wait(&reply, KEYS_TIMEOUT, ct)? {
                return Ok(());
            }
            log::warn("aap", format!("init: no keys reply within 3 s (attempt {})", attempt + 1));
        }
        Ok(())
    }

    // Ends the initial report ("checking" off) INITIAL_REPORT_WINDOW after the first 0x09 setting, at the earliest
    // that long after Ready. Without one within INITIAL_REPORT_TIMEOUT the session closes itself.
    fn finish_initial_report(&self, first_setting: &Signal) {
        let ct = Ct::flag(&self.life);
        // Err: session closed.
        let _ = (|| -> Result<(), SessionError> {
            let start = Instant::now();
            if !wait(first_setting, INITIAL_REPORT_TIMEOUT, ct)? {
                log::warn(
                    "aap",
                    format!("init: no 0x09 setting within {} s; closing the session", INITIAL_REPORT_TIMEOUT.as_secs()),
                );
                return self.close_without_initial_report(ct);
            }
            log::info("aap", format!("init: first 0x09 setting {} ms after Ready", start.elapsed().as_millis()));
            delay(INITIAL_REPORT_WINDOW, ct)?;
            {
                let mut locked = self.lock_state();
                self.state.finish_initial_report();
                self.raise_changed(DeviceChange::INITIAL_REPORT);
                self.save_pod_settings(&mut locked, DeviceChange::INITIAL_REPORT);
            }
            self.save_capabilities();
            Ok(())
        })();
    }

    // The read loop then ends with NoInitialReport and the session is reopened; a session already closing stays
    // Closed.
    fn close_without_initial_report(&self, ct: Ct<'_>) -> Result<(), SessionError> {
        if ct.is_cancelled() {
            return Err(SessionError::Cancelled);
        }
        self.no_initial_report.store(true, Ordering::SeqCst);
        self.cancel_life();
        Ok(())
    }

    fn run_heart_rate(&self, cancel: &AtomicBool) {
        // Linked to the session's life.
        let ct = Ct::linked(cancel, &self.life);
        let result = (|| -> Result<(), SessionError> {
            for _ in 0..HEART_RATE_ATTEMPTS {
                let reading = new_signal(&self.heart_rate_reading);
                if !self.send_heart_rate_start(ct)? {
                    self.set_heart_rate_status(HeartRateStatus::Failed, false);
                    return Ok(());
                }
                if wait(&reading, HEART_RATE_FIRST_READING_TIMEOUT, ct)? {
                    return Ok(());
                }
            }
            self.set_heart_rate_status(HeartRateStatus::NoReading, false);
            Ok(())
        })();
        if result.is_err() {
            // Stopped or session closed.
            log::info("aap", "heart rate start sequence stopped");
        }
    }

    // Timing: init packets with 180/220 ms gaps, power-on, 120 ms, stream 0x54, 120 ms, stream 0x13.
    fn send_heart_rate_start(&self, ct: Ct<'_>) -> Result<bool, SessionError> {
        let steps: [(&[u8], u64); 5] = [
            (aap::HEART_RATE_CONNECT_SERVICE0, 180),
            (aap::HEART_RATE_CAPABILITIES_SERVICE0, 220),
            (aap::HEART_RATE_CONNECT_SERVICE4, 180),
            (aap::HEART_RATE_CAPABILITIES_SERVICE4, 220),
            (aap::HEART_RATE_POWER_ON, 120),
        ];
        for (packet, gap) in steps {
            if !self.write_message(packet, true, ct)? {
                return Ok(false);
            }
            delay(Duration::from_millis(gap), ct)?;
        }
        let stream = aap::heart_rate_stream(self.next_sequence(), aap::HEART_RATE_SERVICE, HEART_RATE_PERIOD_US);
        if !self.write_message(&stream, true, ct)? {
            return Ok(false);
        }
        delay(Duration::from_millis(120), ct)?;
        let legacy = aap::heart_rate_stream(self.next_sequence(), aap::HEART_RATE_LEGACY_SERVICE, HEART_RATE_PERIOD_US);
        self.write_message(&legacy, true, ct)
    }

    // Drops sent listening modes after LISTENING_MODE_QUIET_MS without a request or report.
    fn watch_listening_modes(&self) {
        loop {
            let wait = {
                let mut locked = self.lock_state();
                let (changed, wait) = self.state.expire_listening_modes();
                if changed {
                    self.raise_changed(DeviceChange::LISTENING_MODE);
                    self.save_pod_settings(&mut locked, DeviceChange::LISTENING_MODE);
                }
                if wait.is_zero() {
                    locked.watching_modes = false;
                    return;
                }
                wait
            };
            if delay(wait, Ct::flag(&self.life)).is_err() {
                // Session closed.
                return;
            }
        }
    }

    fn drop_listening_mode(&self, id: i32) {
        let mut locked = self.lock_state();
        if self.state.drop_listening_mode(id) {
            self.raise_changed(DeviceChange::LISTENING_MODE);
            self.save_pod_settings(&mut locked, DeviceChange::LISTENING_MODE);
        }
    }

    // iOS writes 0x1A on every reconnect and the AirPods never report it on attach, so the stored mask is written.
    fn write_stem_modes_on_attach(&self, ct: Ct<'_>) -> Result<(), SessionError> {
        let capabilities = self.state.capabilities();
        if !capabilities.intersects(DeviceCapabilities::LISTENING_MODE) {
            log::info("aap", "init: stem modes not written (no listening-mode capability)");
            return Ok(());
        }
        let _gate = self.stem_gate.enter(ct)?;
        let stored = self.settings.get_stem_modes(self.address);
        let mut modes = stored;
        if modes.intersects(StemModes::ADAPTIVE) && !capabilities.intersects(DeviceCapabilities::ADAPTIVE) {
            modes &= !StemModes::ADAPTIVE;
            if !aap::is_valid_stem_modes(modes) {
                modes = settings_store::DEFAULT_STEM_MODES;
            }
            log::warn(
                "aap",
                format!("init: stored stem modes {stored} include Adaptive, which this pair lacks; writing {modes}"),
            );
        }
        // Allow Off already reported off: Off leaves the cycle. Not reported yet: the report fixes it later.
        let drop_off = modes.intersects(StemModes::OFF)
            && capabilities.intersects(DeviceCapabilities::ALLOW_OFF)
            && self.state.allow_off() == Some(false);
        if drop_off {
            modes = without_off(modes);
            log::info("aap", format!("init: allow off is off; Off dropped from stem modes {stored}"));
        }
        log::info("aap", format!("init: writing stem modes {modes} (0x{:02X})", modes.0));
        if !self.write_stem_modes(modes, ct)? {
            log::warn("aap", "init: stem modes not written");
        } else if drop_off {
            self.save_stem_modes(modes);
        }
        Ok(())
    }

    // Writes 0x1A only; 0x34 (allow Off) is its own setting (set_allow_off), never written with the cycle.
    fn write_stem_modes(&self, modes: StemModes, ct: Ct<'_>) -> Result<bool, SessionError> {
        self.send_setting(&aap::setting(aap::STEM_MODES_ID, modes.0), ct)
    }

    fn enforce_allow_off(&self, ct: Ct<'_>) -> Result<(), SessionError> {
        {
            let _gate = self.stem_gate.enter(ct)?;
            let stored = self.settings.get_stem_modes(self.address);
            if stored.intersects(StemModes::OFF) {
                let modes = without_off(stored);
                log::info("aap", format!("allow off is off; stem modes {stored} -> {modes} (0x{:02X})", modes.0));
                if self.write_stem_modes(modes, ct)? {
                    self.save_stem_modes(modes);
                } else {
                    log::warn("aap", "allow off: stem modes not written");
                }
            }
        }
        if self.state.listening_mode() == Some(ListeningMode::Off)
            && !self.set_listening_mode_ct(ListeningMode::Transparency, ct)?
        {
            log::warn("aap", "allow off: listening mode Transparency not written");
        }
        Ok(())
    }

    // Writes a 0x09 setting, then applies the same bytes as the device echo would (optimistic update).
    fn send_setting(&self, packet: &[u8], ct: Ct<'_>) -> Result<bool, SessionError> {
        if !self.write_message(packet, true, ct)? {
            return Ok(false);
        }
        let mut locked = self.lock_state();
        let change = aap::apply_setting(packet, &self.state);
        if !change.is_empty() {
            self.raise_changed(change);
            self.save_pod_settings(&mut locked, change);
        }
        Ok(true)
    }

    // Writes a 0x53 record, then applies it as the device report would (optimistic update; the AirPods do not echo it).
    fn send_media_assist(&self, packet: &[u8], ct: Ct<'_>) -> Result<bool, SessionError> {
        if !self.write_message(packet, true, ct)? {
            return Ok(false);
        }
        let mut locked = self.lock_state();
        let change = aap::apply(packet, &self.state);
        if !change.is_empty() {
            self.raise_changed(change);
            self.save_pod_settings(&mut locked, change);
        }
        Ok(true)
    }

    fn save_ear_detection(&self, on: bool) {
        let (settings, address) = (self.settings.clone(), self.address);
        self.queue_save("ear detection", Box::new(move || settings.set_ear_detection(address, on)));
    }

    fn save_allow_off(&self, on: bool) {
        let (settings, address) = (self.settings.clone(), self.address);
        self.queue_save("allow off", Box::new(move || settings.set_allow_off(address, on)));
    }

    fn save_mic_side(&self, side: MicSide) {
        let (settings, address) = (self.settings.clone(), self.address);
        self.queue_save("mic side", Box::new(move || settings.set_mic_side(address, side)));
    }

    // Stores a cycle the session changed on its own and raises DeviceChange::STEM_MODES.
    fn save_stem_modes(&self, modes: StemModes) {
        if let Err(e) = self.settings.set_stem_modes(self.address, modes) {
            // The device has it; the next attach writes the previously stored mask again.
            log::warn("aap", format!("stem modes not saved: {e}"));
            return;
        }
        let _locked = self.lock_state();
        self.raise_changed(DeviceChange::STEM_MODES);
    }

    // Under the state lock. Remembers pod settings for display on the next attach, only once the initial report ended
    // (earlier values may be partial).
    fn save_pod_settings(&self, locked: &mut Locked, change: DeviceChange) {
        if !self.state.initial_report_done()
            || !change.intersects(DeviceChange::LISTENING_MODE | DeviceChange::SETTINGS | DeviceChange::INITIAL_REPORT)
        {
            return;
        }
        let settings = self.state.get_pod_settings(&locked.saved_pod_settings);
        if settings == locked.saved_pod_settings {
            return;
        }
        locked.saved_pod_settings = settings.clone();
        let (store, address) = (self.settings.clone(), self.address);
        self.queue_save("pod settings", Box::new(move || store.set_pod_settings(address, settings).map(drop)));
    }

    // Refreshes the pair's remembered (reported) capabilities; SettingsStore skips the write when unchanged.
    fn save_capabilities(&self) {
        let reported = self.state.reported();
        *lock(&self.saved_reported) = reported;
        let (settings, address) = (self.settings.clone(), self.address);
        self.queue_save("capabilities", Box::new(move || settings.set_capabilities(address, reported).map(drop)));
    }

    fn queue_save(&self, what: &'static str, save: Save) {
        let mut saves = lock(&self.saves);
        match saves.pending.iter_mut().find(|(w, _)| *w == what) {
            Some(entry) => entry.1 = save,
            None => saves.pending.push((what, save)),
        }
        if !saves.running {
            saves.running = true;
            let done = Completion::new(None);
            saves.done = done.clone();
            let me = self.arc();
            thread::spawn(move || {
                me.run_saves();
                done.set(());
            });
        }
    }

    // One run at a time, so saves of one kind stay in order; never panics (dispose waits for it). A failed value stays
    // in SettingsStore memory and goes out with its next file write.
    fn run_saves(&self) {
        loop {
            let saves = {
                let mut saves = lock(&self.saves);
                if saves.pending.is_empty() {
                    saves.running = false;
                    return;
                }
                std::mem::take(&mut saves.pending)
            };
            for (what, save) in saves {
                match catch_unwind(AssertUnwindSafe(save)) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log::warn("aap", format!("{what} not saved: {e}")),
                    Err(panic) => log::error("aap", format!("{what} not saved"), Some(&panic_message(&panic))),
                }
            }
        }
    }

    fn set_status(&self, status: SessionStatus) {
        log::info("aap", format!("status {:?} -> {status:?}", self.state.status()));
        let _locked = self.lock_state();
        self.state.set_status(status);
        self.raise_changed(DeviceChange::CONNECTION);
    }

    fn set_heart_rate_status(&self, status: HeartRateStatus, clear_reading: bool) {
        let _locked = self.lock_state();
        if self.state.heart_rate() == status && !clear_reading {
            return;
        }
        log::info("aap", format!("heart rate {:?} -> {status:?}", self.state.heart_rate()));
        self.state.set_heart_rate(status);
        if clear_reading {
            self.state.set_heart_rate_bpm(None);
        }
        self.raise_changed(DeviceChange::HEART_RATE);
    }
}

// Allow Off is off: Off leaves the cycle; one mode left gets Transparency, else Noise Cancellation.
fn without_off(mut modes: StemModes) -> StemModes {
    modes &= !StemModes::OFF;
    if !aap::is_valid_stem_modes(modes) {
        modes |= if modes.intersects(StemModes::TRANSPARENCY) {
            StemModes::NOISE_CANCELLATION
        } else {
            StemModes::TRANSPARENCY
        };
    }
    modes
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cancellation token: cancelled once a flag is set. Two flags make a linked token.
#[derive(Clone, Copy, Default)]
struct Ct<'a> {
    flags: [Option<&'a AtomicBool>; 2],
}

impl<'a> Ct<'a> {
    /// A caller's token, or none (CancellationToken.None).
    fn token(ct: Option<&'a AtomicBool>) -> Self {
        Self { flags: [ct, None] }
    }

    fn flag(flag: &'a AtomicBool) -> Self {
        Self { flags: [Some(flag), None] }
    }

    fn linked(a: &'a AtomicBool, b: &'a AtomicBool) -> Self {
        Self { flags: [Some(a), Some(b)] }
    }

    fn is_cancelled(&self) -> bool {
        self.flags.iter().flatten().any(|f| f.load(Ordering::SeqCst))
    }
}

// Timed out, cancelled by the caller, or aborted by the session closing.
fn is_cancel(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) || e.raw_os_error() == Some(995)
}

// Runs an event handler, catching and logging its panic so the read loop survives it.
fn guarded(what: &str, f: impl FnOnce()) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(f)) {
        log::error("aap", what, Some(&panic_message(&panic)));
    }
}

fn panic_message(panic: &Box<dyn Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_string())
}

/// A one-shot signal.
#[derive(Default)]
struct Signal {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    fn set(&self) {
        *lock(&self.set) = true;
        self.changed.notify_all();
    }
}

fn new_signal(slot: &Mutex<Option<Arc<Signal>>>) -> Arc<Signal> {
    let signal = Arc::new(Signal::default());
    *lock(slot) = Some(signal.clone());
    signal
}

fn set_signal(slot: &Mutex<Option<Arc<Signal>>>) {
    if let Some(signal) = lock(slot).as_ref() {
        signal.set();
    }
}

/// True once `signal` is set, false after `timeout`; Err(Cancelled) once `ct` is cancelled (a set signal wins).
fn wait(signal: &Signal, timeout: Duration, ct: Ct<'_>) -> Result<bool, SessionError> {
    let deadline = Instant::now() + timeout;
    let mut set = lock(&signal.set);
    loop {
        if *set {
            return Ok(true);
        }
        if ct.is_cancelled() {
            return Err(SessionError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        set = signal.changed.wait_timeout(set, (deadline - now).min(POLL)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Task.Delay with a cancel token.
fn delay(duration: Duration, ct: Ct<'_>) -> Result<(), SessionError> {
    wait(&Signal::default(), duration, ct).map(|_| ())
}

/// SemaphoreSlim(1, 1): entering waits for the holder and is cancellable.
#[derive(Default)]
struct Gate {
    busy: Mutex<bool>,
    released: Condvar,
}

struct GateGuard<'a>(&'a Gate);

impl Gate {
    fn enter(&self, ct: Ct<'_>) -> Result<GateGuard<'_>, SessionError> {
        let mut busy = lock(&self.busy);
        loop {
            if ct.is_cancelled() {
                return Err(SessionError::Cancelled);
            }
            if !*busy {
                *busy = true;
                return Ok(GateGuard(self));
            }
            busy = self.released.wait_timeout(busy, POLL).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.0.busy) = false;
        self.0.released.notify_one();
    }
}

/// A task's result: set once, waited for by any number of threads.
struct Completion<T> {
    value: Mutex<Option<T>>,
    changed: Condvar,
}

impl<T: Copy> Completion<T> {
    fn new(value: Option<T>) -> Arc<Self> {
        Arc::new(Self { value: Mutex::new(value), changed: Condvar::new() })
    }

    fn done(value: T) -> Arc<Self> {
        Self::new(Some(value))
    }

    fn reset(&self) {
        *lock(&self.value) = None;
    }

    fn set(&self, value: T) {
        *lock(&self.value) = Some(value);
        self.changed.notify_all();
    }

    fn get(&self) -> Option<T> {
        *lock(&self.value)
    }

    fn wait(&self) -> T {
        let mut value = lock(&self.value);
        loop {
            if let Some(v) = *value {
                return v;
            }
            value = self.changed.wait(value).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// An event: handlers are called on a snapshot, so one may add or remove handlers while it runs.
struct Event<F: ?Sized> {
    next: AtomicUsize,
    handlers: Mutex<Vec<(usize, Arc<F>)>>,
}

impl<F: ?Sized> Default for Event<F> {
    fn default() -> Self {
        Self { next: AtomicUsize::new(1), handlers: Mutex::new(Vec::new()) }
    }
}

impl<F: ?Sized> Event<F> {
    fn add(&self, handler: Arc<F>) -> usize {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.handlers).push((id, handler));
        id
    }

    fn remove(&self, id: usize) {
        lock(&self.handlers).retain(|(i, _)| *i != id);
    }

    fn handlers(&self) -> Vec<Arc<F>> {
        lock(&self.handlers).iter().map(|(_, h)| h.clone()).collect()
    }
}
