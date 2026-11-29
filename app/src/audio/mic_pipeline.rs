//! AirPods mic to virtual mic: streams 0x58 audio while an app captures or the Mixer plays it (with low mic latency all
//! the time, decoded only then). The session read loop only queues the audio packets; one real-time mic thread (MMCSS
//! Pro Audio, performance cores) decodes AAC-ELD and runs mode model, gain, enhancement and limiter in float before one
//! 16-bit conversion. Create before `ConnectionManager::start`.
//! With HD voice on for the attached pair, the service's Hands-Free voice link is the source instead: started and
//! stopped with 0xF1, its uplink (0x05) decoded by `VoiceDecoder` into the same stages. Its downlink carries what
//! Windows plays to the pair (`VoiceEncoder`), as the AirPods play no A2DP meanwhile.
use super::{
    ffmpeg::FfmpegDecoder,
    hands_free_watch::HandsFreeWatch,
    mic_catalog::{self, MicOption},
    virtual_mic::{CaptureState, VirtualMic},
    voice_decoder::{self, VoiceDecoder},
    voice_encoder::VoiceEncoder,
};
use crate::app_core::{
    aap_session::{AapSession, VoiceLink, VoiceLinkState},
    connection_manager::{ConnectionManager, Event, Signal, SignalError, ThreadTimer},
    device_state::{DeviceChange, SessionStatus},
    log, mac, models, native, service_pipes,
    service_status::ServiceStatus,
    settings_store::{HostSettings, MicConfig, MicMode, SettingsStore},
};
use near_voice::{FRAME, MicStage};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const HEADER_LENGTH: usize = 22;
const RECORD_HEADER_LENGTH: usize = 5; // u32 LE timestamp + u8 AU length
const AU_TICKS: u32 = 180;
const PCM_CAPACITY: usize = 2048;
const STALL_AFTER_MS: i64 = 8000;
const RESTART_EVERY_MS: i64 = 5000;
// A START gets the AirPods' mic-on report within MIC_ON_REPORT_MS (seen 90-350 ms) unless they ignored it, then audio
// within FIRST_AUDIO_MS; it is resent otherwise, START_TRIES in all, then NO_AUDIO_GIVE_UP_MS more before the mic is a
// problem.
const MIC_ON_REPORT_MS: i64 = 400;
const FIRST_AUDIO_MS: i64 = 1000;
const START_TRIES: i32 = 5;
const NO_AUDIO_GIVE_UP_MS: i64 = 5000;
// HD voice: the service sets up the voice link itself and reports when no codec works, so 0xF1 is not resent while it
// does; nothing decoded within the 0x58 stream's whole no-audio budget is a problem.
const VOICE_NO_AUDIO_MS: i64 = START_TRIES as i64 * FIRST_AUDIO_MS + NO_AUDIO_GIVE_UP_MS;
// Hands-Free mic check interval while the mic streams. The AirPods drop the link when Hands-Free starts while their mic
// streams here, and they report Hands-Free call audio only after that, so an app opening the Hands-Free mic must be
// seen at once: audio session notifications (HandsFreeWatch) run the check then; the slow poll only covers an endpoint
// that appeared after the watch started. Without the watch (it failed) the check polls fast.
const HANDS_FREE_POLL_MS: u64 = 2000;
const HANDS_FREE_FAST_POLL_MS: u64 = 50;
const MIC_NAME_WAIT_MS: u64 = 5000;
// No START for this long after Hands-Free is enabled or starts being used: Windows lets it go and takes it again within
// that time, and a START in between makes the AirPods drop the link.
const HANDS_FREE_HOLD_MS: i64 = 3000;
const MAX_CONSECUTIVE_ERRORS: i32 = 8;
const LEVEL_LOG_INTERVAL_MS: i64 = 60_000;
const TIMING_LOG_INTERVAL_MS: i64 = 1000;
// AirPods Pro 2 speech decodes at -33..-40 dBFS RMS, peaks -20..-26 dBFS; +12 dB puts it near -25 dBFS RMS with peaks
// under the limiter knee. Applied after the mode model (loud speech would reach it above full scale).
const MAKE_UP_GAIN: f32 = 4.0;
// Audio queued longer than this is dropped, oldest first, so a stall does not add lasting delay.
const MAX_BACKLOG_MS: i64 = 200;
const FRAME_BUDGET: Duration = Duration::from_millis((FRAME * 1000 / 48_000) as u64);
// The STOP waits this long after the last listener stopped: apps close and reopen the mic within 0.15-0.5 s (a call
// app switching devices), and a STOP/START pair costs 0.4-2 s of mic and an A2DP reconnect.
const STOP_HOLD_MS: i64 = 1500;
// How long the mic must stay off after a STOP before the pair's stereo audio is reconnected.
const AUDIO_RECONNECT_DELAY: Duration = Duration::from_secs(3);
// Timing checks (one a second) in a row with most frames over budget before the mode model is reported too slow for
// this PC. Frames are timed by the wall clock, so a busy CPU (a game loading) also makes them late: 10 s keeps short
// bursts out, and no report follows within SLOW_COOLDOWN seconds of one, so one long burst steps down one level only.
const SLOW_CHECKS: i32 = 10;
const SLOW_COOLDOWN: i32 = 60;
// Recycled packet buffers kept at most.
const POOL_SIZE: usize = 64;

const START_MICROPHONE: [u8; 19] =
    [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x82, 0x00, 0x00, 0x00, 0x04, 0x96, 0x00];
// AACP_STOP_AUDIO.
const STOP_MICROPHONE: [u8; 12] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum MicStatus {
    /// No app captures, or one captures while no AirPods are attached or Hands-Free has their mic.
    #[default]
    NotActive,
    /// An app captures and AirPods are attached; they have not confirmed a START yet.
    Starting,
    /// The AirPods reported their mic on after a START, or audio was decoded; silence stays Live, as the AirPods send
    /// nothing while it is quiet.
    Live,
    /// While capturing: the decoder failed to load, a START write failed or no audio came.
    Problem,
    /// The attached pair has no stereo mic stream: its mic works only through Hands-Free.
    Unsupported,
}

const STATUSES: [MicStatus; 5] =
    [MicStatus::NotActive, MicStatus::Starting, MicStatus::Live, MicStatus::Problem, MicStatus::Unsupported];

/// A stage `MicPipeline` loads: the effective mic mode's model, or the voice enhancement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MicSlot {
    Mode,
    Enhancement,
}

const SLOTS: [MicSlot; 2] = [MicSlot::Mode, MicSlot::Enhancement];
const SLOT_KINDS: [&str; 2] = ["mode model", "enhancement"];

/// Load state of the newest request of a `MicSlot`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StageLoad {
    Loading,
    /// The stage (or none, for Off) runs, or waits for the next frame boundary to.
    Ready,
    /// Creation failed (or the session detached first); the previous stage keeps running.
    Failed,
}

type StageChangedFn = dyn Fn(u64, MicSlot, Option<String>, StageLoad, Option<String>) + Send + Sync;
pub type StageChangedHandler = Box<StageChangedFn>;
type WrittenFn = dyn Fn(&[i16], i64) + Send + Sync;

// Fault codes kept in an atomic, so `fault_code` never takes the lock (status handlers read it under the lock).
const FAULTS: [Option<&str>; 5] = [None, Some("M1"), Some("M2"), Some("M5"), Some("M6")];

fn tick() -> i64 {
    // SAFETY: no arguments.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() as i64 }
}

fn ms(value: i64) -> Duration {
    Duration::from_millis(value.max(0) as u64)
}

// Under the pipeline lock: one slot's newest request.
#[derive(Default)]
struct SlotRequest {
    requested: Option<&'static str>,
    published: Option<&'static str>,
    generation: u64,
}

// A stage created on a worker, swapped in by the mic thread at a frame boundary.
struct Swap {
    option: Option<&'static MicOption>,
    stage: Option<Box<dyn MicStage>>,
}

// Shared state; under the pipeline lock.
struct Shared {
    session: Option<Arc<AapSession>>,
    // Name of the attached pair at attach (the Windows name unless the AirPods already reported theirs).
    pair_name: String,
    // The attached pair's model has the 0x58 stream (models::has_stereo_mic); without it (and HD voice) no START and no
    // virtual mic.
    stereo_mic: bool,
    // HD voice is on and allowed for the attached pair: the voice link is the source (START/STOP = 0xF1 1/0), Windows'
    // Hands-Free is off for it, so its call audio and mic states are not tracked.
    hd_voice: bool,
    // The service reported that no codec worked for the voice link since the last start.
    voice_failed: bool,
    start_sent: bool,
    // Nobody listens any more: `timer` sends the STOP after STOP_HOLD_MS unless the stream is wanted again first.
    stop_pending: bool,
    // The AirPods reported their mic on after a START, or audio was decoded, in this session.
    started: bool,
    // The latest START write failed.
    start_failed: bool,
    // STARTs since the wait for audio began (begin_wait_locked, or a stall re-send).
    start_tries: i32,
    // No audio after START_TRIES STARTs, until audio comes or a new wait begins.
    no_audio: bool,
    last_start: i64,
    app_capture: CaptureState,
    direct_listener: bool,
    // Low mic latency of the attached pair: the mic streams with nobody listening, so a recording starts at once.
    keep_on: bool,
    // The AirPods' latest audio state report has their mic streaming.
    mic_on: bool,
    // Hands-Free has the AirPods mic during call audio (seen by the service or reported in 0x0E) or while an app
    // records from the Hands-Free mic. No START then: the AirPods' own mic stream running into it makes the controller
    // fail.
    hands_free_audio: bool,
    reported_call_audio: bool,
    link_call_audio: bool,
    hands_free_mic: bool,
    // Completed when both turn false or the session detaches.
    hands_free_ended: Option<Signal>,
    // No START before this tick (HANDS_FREE_HOLD_MS); kept across a reattach.
    hold_until: i64,
    // Windows' Hands-Free is off for the attached pair (disable_hands_free or HD voice).
    disable_hands_free: bool,
    // Saved mic mode of the attached pair.
    mode: MicMode,
    // The stereo mic's decoder, HD voice's decoder could not load.
    native_failed: bool,
    voice_native_failed: bool,
    slots: [SlotRequest; 2],
    // The stages were requested in this session (first capture, or attach with low mic latency); kept until detach.
    stages_wanted: bool,
    // STOPs sent so far: only the latest one's audio reconnect runs.
    stops: u64,
}

enum Job {
    // A detach reset; the mic thread answers once done.
    Reset(mpsc::SyncSender<()>),
    StereoMic(Vec<u8>),
    VoiceLink(VoiceLink),
    Voice(Vec<u8>),
}

impl Job {
    fn data(&self) -> bool {
        matches!(self, Job::StereoMic(_) | Job::Voice(_))
    }
}

// A 0x58 packet or 0x05 voice data received at `tick`, a voice link report, or a detach reset.
struct Work {
    job: Job,
    tick: i64,
}

#[derive(Default)]
struct Queue {
    work: VecDeque<Work>,
    dropped: i32,
    pool: Vec<Vec<u8>>,
}

impl Queue {
    fn recycle(&mut self, job: Job) {
        if let Job::StereoMic(buffer) | Job::Voice(buffer) = job {
            if self.pool.len() < POOL_SIZE {
                self.pool.push(buffer);
            }
        }
    }

    // Behind real time: drop the oldest audio rather than play it ever later.
    fn push(&mut self, work: Work) {
        let tick = work.tick;
        self.work.push_back(work);
        while self.work.front().is_some_and(|oldest| oldest.job.data() && tick - oldest.tick > MAX_BACKLOG_MS) {
            if let Some(oldest) = self.work.pop_front() {
                self.recycle(oldest.job);
            }
            self.dropped += 1;
        }
    }
}

// The session event subscriptions, removed on detach.
struct Subscriptions {
    changed: usize,
    packet: usize,
    call_audio: usize,
    voice_link: usize,
    voice_data: usize,
}

pub struct MicPipeline {
    me: Weak<MicPipeline>,
    connections: Arc<ConnectionManager>,
    settings: Arc<SettingsStore>,
    mic: Arc<VirtualMic>,
    lock: Mutex<Shared>,
    timer: ThreadTimer,
    hands_free_poll: ThreadTimer,
    // The pair whose Hands-Free mic sessions wake `hands_free_poll`, and their watch (empty when the pair has no capture
    // endpoint yet); set and replaced on the poll's thread, dropped on a worker.
    hands_free_watch: Mutex<Option<(u64, HandsFreeWatch)>>,
    // Falls back to the Windows name when the AirPods have not reported their own name soon after attach.
    mic_name_fallback: ThreadTimer,
    // Packets from the read loop to the mic thread.
    queue: Mutex<Queue>,
    queued: Condvar,
    // One slot's pending swap: set under the pipeline lock, taken by the mic thread.
    pending: [Mutex<Option<Swap>>; 2],
    // START/STOP and silence writes, in order, off the caller's thread (the session's writes block).
    writes: mpsc::Sender<Box<dyn FnOnce() + Send>>,
    subscriptions: Mutex<HashMap<usize, Subscriptions>>,
    // Read without the lock.
    status: AtomicU8,
    fault: AtomicU8,
    // An app records the virtual mic (VirtualMic's state) or the Mixer plays this mic directly; either streams it.
    capturing: AtomicBool,
    // Mirrors Shared::hd_voice for the mic thread.
    hd_voice: AtomicBool,
    flush: AtomicBool,
    last_audio: AtomicI64,
    status_changed: Event<dyn Fn(MicStatus) + Send + Sync>,
    capture_changed: Event<dyn Fn(bool) + Send + Sync>,
    stage_changed: Event<StageChangedFn>,
    stage_stopped: Event<dyn Fn(u64) + Send + Sync>,
    model_too_slow: Event<dyn Fn(u64, &'static str) + Send + Sync>,
    written: Event<WrittenFn>,
}

fn same(a: Option<&Arc<AapSession>>, b: &Arc<AapSession>) -> bool {
    a.is_some_and(|a| Arc::ptr_eq(a, b))
}

fn is_ready(session: &AapSession) -> bool {
    session.state().status() == SessionStatus::Ready
}

fn hd_voice_on(session: &AapSession, settings: &HostSettings) -> bool {
    settings.hd_voice && ServiceStatus::hd_voice_allowed(session.state().model_number().as_deref())
}

fn streaming(s: &Shared) -> bool {
    (s.stereo_mic || s.hd_voice) && (s.capturing_or_keep_on())
}

impl Shared {
    fn capturing_or_keep_on(&self) -> bool {
        self.app_capture == CaptureState::Capturing || self.direct_listener || self.keep_on
    }

    // How long a START may go without audio before it is resent.
    fn start_wait_ms(&self) -> i64 {
        if self.mic_on { FIRST_AUDIO_MS } else { MIC_ON_REPORT_MS }
    }
}

// "M4" for a model file that is missing, unreadable or damaged, "M0" for anything else.
fn failure_code(error: &str) -> &'static str {
    if error.contains("model") || error.contains(".onnx") { "M4" } else { "M0" }
}

fn dispose_later(stage: Option<Box<dyn MicStage>>) {
    if let Some(stage) = stage {
        thread::spawn(move || drop(stage));
    }
}

impl MicPipeline {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        let (writes, write_queue) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let pipeline = Arc::new_cyclic(|me: &Weak<MicPipeline>| {
            let on_timer = me.clone();
            let on_poll = me.clone();
            let on_fallback = me.clone();
            let on_capture = me.clone();
            MicPipeline {
                me: me.clone(),
                connections: connections.clone(),
                settings: connections.settings().clone(),
                mic: VirtualMic::new(Box::new(move |state| {
                    if let Some(p) = on_capture.upgrade() {
                        p.on_capture_changed(state);
                    }
                })),
                lock: Mutex::new(Shared {
                    session: None,
                    pair_name: String::new(),
                    stereo_mic: false,
                    hd_voice: false,
                    voice_failed: false,
                    start_sent: false,
                    stop_pending: false,
                    started: false,
                    start_failed: false,
                    start_tries: 0,
                    no_audio: false,
                    last_start: 0,
                    app_capture: CaptureState::Idle,
                    direct_listener: false,
                    keep_on: false,
                    mic_on: false,
                    hands_free_audio: false,
                    reported_call_audio: false,
                    link_call_audio: false,
                    hands_free_mic: false,
                    hands_free_ended: None,
                    hold_until: 0,
                    disable_hands_free: false,
                    mode: MicMode::Standard,
                    native_failed: false,
                    voice_native_failed: false,
                    slots: Default::default(),
                    stages_wanted: false,
                    stops: 0,
                }),
                timer: ThreadTimer::new(move || {
                    if let Some(p) = on_timer.upgrade() {
                        p.on_timer();
                    }
                }),
                hands_free_poll: ThreadTimer::new(move || {
                    if let Some(p) = on_poll.upgrade() {
                        p.on_hands_free_poll();
                    }
                }),
                hands_free_watch: Mutex::new(None),
                mic_name_fallback: ThreadTimer::new(move || {
                    if let Some(p) = on_fallback.upgrade() {
                        p.set_mic_device(true);
                    }
                }),
                queue: Mutex::new(Queue::default()),
                queued: Condvar::new(),
                pending: [Mutex::new(None), Mutex::new(None)],
                writes,
                subscriptions: Mutex::new(HashMap::new()),
                status: AtomicU8::new(0),
                fault: AtomicU8::new(0),
                capturing: AtomicBool::new(false),
                hd_voice: AtomicBool::new(false),
                flush: AtomicBool::new(false),
                last_audio: AtomicI64::new(0),
                status_changed: Event::default(),
                capture_changed: Event::default(),
                stage_changed: Event::default(),
                stage_stopped: Event::default(),
                model_too_slow: Event::default(),
                written: Event::default(),
            }
        });
        thread::Builder::new()
            .name("mic writes".into())
            .spawn(move || {
                for write in write_queue {
                    write();
                }
            })
            .expect("mic write thread");
        let owner = pipeline.clone();
        thread::Builder::new().name("mic".into()).spawn(move || MicThread::new(owner).run()).expect("mic thread");
        let me = pipeline.me.clone();
        connections.add_attached(move |session| {
            if let Some(p) = me.upgrade() {
                p.on_attached(session);
            }
        });
        let me = pipeline.me.clone();
        connections.add_detached(move |session| {
            if let Some(p) = me.upgrade() {
                p.on_detached(session);
            }
        });
        let me = pipeline.me.clone();
        pipeline.settings.add_host_settings_changed(move |address, settings| {
            if let Some(p) = me.upgrade() {
                p.on_host_settings_changed(address, settings);
            }
        });
        let me = pipeline.me.clone();
        pipeline.settings.add_mic_config_changed(move |config| {
            if let Some(p) = me.upgrade() {
                p.on_mic_config_changed(config);
            }
        });
        pipeline.mic.open();
        pipeline
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Raised on change, on the causing thread under an internal lock; handlers must not block.
    pub fn add_status_changed(&self, handler: Box<dyn Fn(MicStatus) + Send + Sync>) {
        self.status_changed.add(Arc::from(handler));
    }

    /// An app started (true) or stopped capturing; raised under internal locks, handlers must not block.
    pub fn add_capture_changed(&self, handler: Box<dyn Fn(bool) + Send + Sync>) {
        self.capture_changed.add(Arc::from(handler));
    }

    /// Load state of a slot's newest request (pair address, 0 after detach; option id). The last argument is the
    /// failure code: "M4" model file missing, unreadable or damaged, "M0" anything else. Under the lock; must not block.
    pub fn add_stage_changed(&self, handler: StageChangedHandler) {
        self.stage_changed.add(Arc::from(handler));
    }

    /// A running stage failed and was dropped; its slot passes audio through until the next request. Raised on the
    /// mic thread under the internal lock.
    pub fn add_stage_stopped(&self, handler: Box<dyn Fn(u64) + Send + Sync>) {
        self.stage_stopped.add(Arc::from(handler));
    }

    /// The running mode model (its id) kept falling behind real time on this PC. Raised on the mic thread after
    /// SLOW_CHECKS slow seconds in a row, then at most every SLOW_COOLDOWN seconds while it lasts.
    pub fn add_model_too_slow(&self, handler: Box<dyn Fn(u64, &'static str) + Send + Sync>) {
        self.model_too_slow.add(Arc::from(handler));
    }

    /// Each block of mic PCM (mono 48 kHz) as written to the virtual mic, with its first sample's position on the
    /// AirPods' clock (48 kHz samples); raised on the mic thread, must not block.
    pub fn add_written(&self, handler: Box<WrittenFn>) {
        self.written.add(Arc::from(handler));
    }

    pub fn status(&self) -> MicStatus {
        STATUSES[self.status.load(Ordering::SeqCst) as usize]
    }

    /// Problem cause: "M1" decoder or voice processor failed to load, "M2" START write failed, "M5" no audio after
    /// every START, "M6" the HD voice link failed or brought no audio. Set before the status handlers run.
    pub fn fault_code(&self) -> Option<String> {
        FAULTS[self.fault.load(Ordering::SeqCst) as usize].map(String::from)
    }

    pub fn capturing(&self) -> bool {
        self.capturing.load(Ordering::SeqCst)
    }

    /// Call audio on the attached pair, or, while capturing, an app recording from its Hands-Free mic.
    pub fn hands_free_in_use(&self) -> bool {
        let s = self.lock();
        s.hands_free_audio || s.hands_free_mic
    }

    /// Blocks until Hands-Free is no longer in use or the session detaches; false when `timeout` passed first.
    pub fn hands_free_ended_async(&self, timeout: Duration) -> bool {
        let ended = {
            let mut s = self.lock();
            if !s.hands_free_audio && !s.hands_free_mic {
                return true;
            }
            s.hands_free_ended.get_or_insert_with(Signal::new).clone()
        };
        ended.wait(Some(timeout)) != Err(SignalError::Timeout)
    }

    /// Sends 0x58 STOP (HD voice: 0xF1 0) before an intentional detach: AirPods cut off mid-stream may reconnect on
    /// their own. Blocks until it is written.
    pub fn stop_stream_async(&self) {
        let done = {
            let mut s = self.lock();
            let Some(session) = s.session.clone().filter(|_| s.start_sent) else {
                return;
            };
            self.stop_locked(&mut s, &session, "before detach")
        };
        let _ = done.wait(None);
    }

    /// The Mixer plays this mic directly, not through the virtual mic: the AirPods mic streams meanwhile.
    pub fn set_direct_listener(&self, on: bool) {
        let mut s = self.lock();
        if s.direct_listener == on {
            return;
        }
        s.direct_listener = on;
        self.apply_capture_locked(&mut s, if on { "mixer plays the mic" } else { "mixer stopped playing the mic" });
    }

    fn on_attached(&self, session: &Arc<AapSession>) {
        let address = session.address();
        let pair_name =
            self.connections.get_devices().into_iter().find(|d| d.address == address).map(|d| d.name).unwrap_or_default();
        let state = session.state();
        let stereo_mic = models::has_stereo_mic(state.model_number().as_deref());
        let has_mic;
        {
            let mut s = self.lock();
            s.session = Some(session.clone());
            s.pair_name = pair_name;
            s.stereo_mic = stereo_mic;
            s.start_sent = false;
            s.stop_pending = false;
            s.started = false;
            s.start_failed = false;
            s.no_audio = false;
            s.voice_failed = false;
            s.mic_on = false;
            Self::reset_hands_free_locked(&mut s);
            let settings = self.settings.get(address);
            self.set_hd_voice_locked(&mut s, hd_voice_on(session, &settings));
            has_mic = s.stereo_mic || s.hd_voice;
            s.mode = settings.mic_mode;
            s.disable_hands_free = settings.disable_hands_free || s.hd_voice;
            s.keep_on = settings.low_latency_mic;
            s.stages_wanted = false;
            let config = self.settings.mic();
            log::info(
                "mic",
                format!(
                    "session {} attached, mode={:?} (runs {:?}), capturing={}, keep on={}, stereo mic={}, HD voice={}",
                    mac::format(address),
                    s.mode,
                    config.effective_mode(s.mode),
                    self.capturing(),
                    s.keep_on,
                    s.stereo_mic,
                    s.hd_voice
                ),
            );
            self.request_stages_locked(&mut s, &config);
            self.update_status_locked(&mut s, "session attached");
            if streaming(&s) && !s.hd_voice {
                self.hands_free_poll.change(Some(Duration::ZERO));
            }
        }
        let me = self.me.clone();
        let changed = session.add_changed(move |change| {
            if let Some(p) = me.upgrade() {
                p.on_session_changed(change);
            }
        });
        let me = self.me.clone();
        let packet = session.add_packet_received(move |packet| {
            if let Some(p) = me.upgrade() {
                p.on_packet(packet);
            }
        });
        let me = self.me.clone();
        let call_audio = session.add_call_audio_changed(move |on| {
            if let Some(p) = me.upgrade() {
                p.on_call_audio_changed(on);
            }
        });
        let me = self.me.clone();
        let voice_link = session.add_voice_link_changed(move |link| {
            if let Some(p) = me.upgrade() {
                p.on_voice_link(link);
            }
        });
        let me = self.me.clone();
        let voice_data = session.add_voice_data_received(move |data| {
            if let Some(p) = me.upgrade() {
                p.on_voice_data(data);
            }
        });
        self.subscriptions.lock().unwrap_or_else(|e| e.into_inner()).insert(
            Arc::as_ptr(session) as usize,
            Subscriptions { changed, packet, call_audio, voice_link, voice_data },
        );
        // The service may have reported call audio before this subscription.
        self.on_call_audio_changed(session.call_audio());
        // The AirPods report their own name right after attach; sending the Windows name first would rename the mic
        // twice on every connect (and Windows gives a renamed mic a new endpoint). A pair without a mic needs no name.
        if state.name().is_none() && has_mic {
            self.mic_name_fallback.change(Some(Duration::from_millis(MIC_NAME_WAIT_MS)));
        } else {
            self.set_mic_device(false);
        }
    }

    // Raised after the session's read loop ended, so no packet follows. Waits until the mic thread has processed the
    // queued packets and reset its state, so the next attach starts clean.
    fn on_detached(&self, session: &Arc<AapSession>) {
        let subscriptions = self.subscriptions.lock().unwrap_or_else(|e| e.into_inner()).remove(&(Arc::as_ptr(session) as usize));
        if let Some(subs) = subscriptions {
            session.remove_packet_received(subs.packet);
            session.remove_call_audio_changed(subs.call_audio);
            session.remove_voice_link_changed(subs.voice_link);
            session.remove_voice_data_received(subs.voice_data);
            session.remove_changed(subs.changed);
        }
        {
            let mut s = self.lock();
            if same(s.session.as_ref(), session) {
                s.session = None;
                s.keep_on = false;
                Self::reset_hands_free_locked(&mut s);
                self.stop_hands_free_watch();
                self.update_status_locked(&mut s, "session detached");
            }
        }
        log::info("mic", format!("session {} detached", mac::format(session.address())));
        let (done, wait) = mpsc::sync_channel(1);
        self.enqueue(Job::Reset(done), 0);
        let _ = wait.recv();
    }

    fn on_session_changed(&self, change: DeviceChange) {
        if change.intersects(DeviceChange::IDENTITY) {
            // 0x1D may name another model than the product ID did.
            {
                let mut s = self.lock();
                if let Some(attached) = s.session.clone() {
                    let model = attached.state().model_number();
                    let hd_voice = hd_voice_on(&attached, &self.settings.get(attached.address()));
                    let reason = format!("model {} reported", model.as_deref().unwrap_or_default());
                    if self.set_source_locked(&mut s, models::has_stereo_mic(model.as_deref()), hd_voice, &reason) {
                        self.apply_streaming_locked(&mut s, "model reported");
                        self.update_status_locked(&mut s, "model reported");
                    }
                }
            }
            self.set_mic_device(false);
        }
        if !change.intersects(DeviceChange::CONNECTION) {
            return;
        }
        let mut s = self.lock();
        if let Some(session) = s.session.clone() {
            if streaming(&s) && !s.start_sent && !s.hands_free_audio && is_ready(&session) {
                self.try_start_locked(&mut s, &session, "session ready");
            }
        }
    }

    // AAP-reported name, else (allow_pair_name) the Windows name; no mic without the stereo mic stream or HD voice, "HD"
    // in its name for a model without the stereo mic. The lock is never held while calling into VirtualMic.
    fn set_mic_device(&self, allow_pair_name: bool) {
        let (session, pair_name, has_mic, stereo_mic) = {
            let s = self.lock();
            (s.session.clone(), s.pair_name.clone(), s.stereo_mic || s.hd_voice, s.stereo_mic)
        };
        let Some(session) = session else {
            return;
        };
        if !has_mic {
            self.mic_name_fallback.change(None);
            self.mic.clear_device();
        } else if let Some(name) = session.state().name() {
            self.mic_name_fallback.change(None);
            self.mic.set_device(session.address(), &name, true, !stereo_mic);
        } else if allow_pair_name {
            self.mic.set_device(session.address(), &pair_name, false, !stereo_mic);
        }
    }

    fn on_host_settings_changed(&self, address: u64, settings: &HostSettings) {
        let source_changed;
        {
            let mut s = self.lock();
            let Some(session) = s.session.clone().filter(|session| session.address() == address) else {
                return;
            };
            if s.mode != settings.mic_mode {
                s.mode = settings.mic_mode;
                log::info("mic", format!("mode -> {:?}", settings.mic_mode));
                self.request_stages_locked(&mut s, &self.settings.mic());
            }
            let hd_voice = hd_voice_on(&session, settings);
            let reason = if hd_voice { "HD voice on" } else { "HD voice off" };
            let stereo_mic = s.stereo_mic;
            source_changed = self.set_source_locked(&mut s, stereo_mic, hd_voice, reason);
            let disable_hands_free = settings.disable_hands_free || hd_voice;
            if s.disable_hands_free && !disable_hands_free {
                self.hold_locked(&mut s, "Hands-Free enabled");
            } else if source_changed && hd_voice {
                // Windows is letting Hands-Free go meanwhile; the voice link starts once it has.
                self.hold_locked(&mut s, "HD voice on");
            }
            s.disable_hands_free = disable_hands_free;
            if disable_hands_free && s.reported_call_audio {
                s.reported_call_audio = false;
                let (audio, mic) = (s.link_call_audio, s.hands_free_mic);
                self.set_hands_free_locked(&mut s, audio, mic, "Hands-Free disabled");
            }
            if s.keep_on != settings.low_latency_mic {
                s.keep_on = settings.low_latency_mic;
                let reason = if s.keep_on { "low mic latency on" } else { "low mic latency off" };
                self.apply_streaming_locked(&mut s, reason);
            } else if source_changed {
                self.apply_streaming_locked(&mut s, reason);
            }
            if source_changed {
                self.update_status_locked(&mut s, reason);
            }
        }
        if source_changed {
            self.set_mic_device(true);
        }
    }

    fn set_hd_voice_locked(&self, s: &mut Shared, on: bool) {
        s.hd_voice = on;
        self.hd_voice.store(on, Ordering::SeqCst);
    }

    // The attached pair's mic source (0x58 stream, HD voice or none) may change when its model is reported or HD voice
    // is switched: a running old source is stopped, the caller starts the new one. False when nothing changed.
    fn set_source_locked(&self, s: &mut Shared, stereo_mic: bool, hd_voice: bool, reason: &str) -> bool {
        if stereo_mic == s.stereo_mic && hd_voice == s.hd_voice {
            return false;
        }
        let active_changed = hd_voice != s.hd_voice || !hd_voice;
        if active_changed && s.start_sent {
            if let Some(session) = s.session.clone() {
                let _ = self.stop_locked(s, &session, reason);
            }
        }
        s.stereo_mic = stereo_mic;
        self.set_hd_voice_locked(s, hd_voice);
        log::info("mic", format!("stereo mic={stereo_mic}, HD voice={hd_voice} ({reason})"));
        self.flush.store(true, Ordering::SeqCst);
        if hd_voice {
            Self::reset_hands_free_locked(s);
            self.stop_hands_free_watch();
        }
        true
    }

    fn on_mic_config_changed(&self, config: &MicConfig) {
        let mut s = self.lock();
        if s.session.is_some() {
            self.request_stages_locked(&mut s, config);
        }
    }

    // Called by VirtualMic under its lock; this lock is never held while calling into VirtualMic.
    fn on_capture_changed(&self, state: CaptureState) {
        let mut s = self.lock();
        s.app_capture = state;
        self.apply_capture_locked(&mut s, &format!("capture state {state:?}"));
    }

    fn apply_capture_locked(&self, s: &mut Shared, reason: &str) {
        let capturing = s.app_capture == CaptureState::Capturing || s.direct_listener;
        let session = s.session.as_ref().map_or_else(
            || "none".to_string(),
            |session| format!("{} {:?}", mac::format(session.address()), session.state().status()),
        );
        log::info("mic", format!("{reason}: capturing={capturing}, session={session}, startSent={}", s.start_sent));
        if capturing != self.capturing() {
            self.capturing.store(capturing, Ordering::SeqCst);
            // Windows puts a background tray app on efficiency cores, where the mode model's workers fall behind.
            native::set_speed_throttling(!capturing);
            native::set_performance_cores_only(capturing);
            for handler in self.capture_changed.handlers() {
                handler(capturing);
            }
        } else if capturing {
            // Already streaming for the other listener.
            return;
        }
        if !capturing {
            self.apply_streaming_locked(s, "capture stopped");
            self.update_status_locked(s, reason);
            return;
        }
        self.flush.store(true, Ordering::SeqCst);
        if s.start_sent {
            // Streaming already (low mic latency): the timer checks at once that audio still comes.
            s.start_tries = 0;
            s.no_audio = false;
            self.arm_locked(0);
            self.update_status_locked(s, "capture started");
        } else {
            self.begin_wait_locked(s, tick(), "capture started");
        }
        self.apply_streaming_locked(s, "capture started");
    }

    // The AirPods mic streams while someone listens or, with low mic latency, all the time (only with the stereo mic or
    // HD voice).
    fn apply_streaming_locked(&self, s: &mut Shared, reason: &str) {
        if !streaming(s) {
            s.hands_free_mic = false;
            if !s.hands_free_audio {
                Self::complete_hands_free_ended_locked(s);
            }
            if !s.start_sent || s.session.is_none() {
                self.timer.change(None);
                self.stop_hands_free_watch();
            } else if !s.stop_pending {
                // The timer sends it (on_timer); no START re-send runs meanwhile. The Hands-Free check keeps running:
                // a call app moving to the AirPods' Hands-Free mic must still stop the stream at once.
                log::info("mic", format!("STOP in {STOP_HOLD_MS} ms ({reason})"));
                s.stop_pending = true;
                self.arm_locked(STOP_HOLD_MS);
            }
            return;
        }
        if s.stop_pending {
            s.stop_pending = false;
            log::info("mic", format!("held STOP cancelled ({reason})"));
        }
        let Some(session) = s.session.clone() else {
            return;
        };
        if !s.stages_wanted {
            self.request_stages_locked(s, &self.settings.mic());
        }
        if !s.hd_voice {
            self.hands_free_poll.change(Some(Duration::ZERO));
        }
        if !s.start_sent && !s.hands_free_audio && is_ready(&session) {
            self.try_start_locked(s, &session, reason);
        }
    }

    // Sends a START held back by a Hands-Free hold and re-sends START on a stall. Silence never changes the status: the
    // AirPods send nothing while it is quiet.
    fn on_timer(&self) {
        let mut s = self.lock();
        let Some(session) = s.session.clone() else {
            return;
        };
        if s.stop_pending {
            if !streaming(&s) && s.start_sent {
                let _ = self.stop_locked(&mut s, &session, &format!("nobody listened for {STOP_HOLD_MS} ms"));
            }
            s.stop_pending = false;
            self.stop_hands_free_watch();
            return;
        }
        if !streaming(&s) || s.hands_free_audio || s.hands_free_mic || !is_ready(&session) {
            // Capture start, session ready and the end of Hands-Free use restart the wait.
            return;
        }
        let now = tick();
        if !s.start_sent {
            self.try_start_locked(&mut s, &session, "Hands-Free hold ended");
            return;
        }
        if s.hd_voice {
            self.check_voice_locked(&mut s, &session, now);
            return;
        }
        let last_audio = self.last_audio.load(Ordering::SeqCst);
        let silent = now - last_audio;
        let mut since_start = now - s.last_start;
        if last_audio > s.last_start {
            // Audio flowed since the last START: re-send only when it stalled.
            if silent >= STALL_AFTER_MS && since_start >= RESTART_EVERY_MS {
                s.start_tries = 0;
                self.send_start_locked(&mut s, &session, now, &format!("stalled {silent} ms"));
                self.arm_locked(FIRST_AUDIO_MS);
                return;
            }
            self.arm_locked((STALL_AFTER_MS - silent).max(RESTART_EVERY_MS - since_start));
            return;
        }
        // The AirPods sometimes ignore a START (no mic-on report), so it is resent, START_TRIES in all, to avoid
        // seconds of initial silence. Nothing NO_AUDIO_GIVE_UP_MS later is a mic problem until audio comes or capture
        // restarts.
        if s.start_tries < START_TRIES {
            let wait = s.start_wait_ms();
            if since_start >= wait {
                let reason = format!(
                    "no audio {since_start} ms after START{}",
                    if s.mic_on { "" } else { ", mic not reported on" }
                );
                self.send_start_locked(&mut s, &session, now, &reason);
                since_start = 0;
            }
            self.arm_locked(wait - since_start);
            return;
        }
        if since_start < NO_AUDIO_GIVE_UP_MS {
            self.arm_locked(NO_AUDIO_GIVE_UP_MS - since_start);
            return;
        }
        log::warn(
            "mic",
            format!("no audio from the AirPods after {START_TRIES} STARTs, giving up until audio comes or capture starts again"),
        );
        s.no_audio = true;
        self.update_status_locked(&mut s, "no audio from the AirPods");
    }

    // HD voice: restarts the voice link when its audio stalled; nothing within VOICE_NO_AUDIO_MS of a start is a
    // problem.
    fn check_voice_locked(&self, s: &mut Shared, session: &Arc<AapSession>, now: i64) {
        let last_audio = self.last_audio.load(Ordering::SeqCst);
        let silent = now - last_audio;
        let since_start = now - s.last_start;
        if last_audio > s.last_start {
            // The voice link carries packets even in silence, so a gap is a stall.
            if silent >= STALL_AFTER_MS && since_start >= RESTART_EVERY_MS {
                log::info("mic", format!("voice link stop sent to {} (stalled {silent} ms)", mac::format(session.address())));
                let _ = self.write_stop(session.clone(), true);
                self.send_start_locked(s, session, now, &format!("stalled {silent} ms"));
                self.arm_locked(VOICE_NO_AUDIO_MS);
                return;
            }
            self.arm_locked((STALL_AFTER_MS - silent).max(RESTART_EVERY_MS - since_start));
            return;
        }
        if since_start < VOICE_NO_AUDIO_MS {
            self.arm_locked(VOICE_NO_AUDIO_MS - since_start);
            return;
        }
        log::warn(
            "mic",
            format!("no HD voice audio {since_start} ms after the voice link start, giving up until audio comes or capture starts again"),
        );
        s.no_audio = true;
        self.update_status_locked(s, "no HD voice audio");
    }

    // Read loop: handles the audio state report and queues audio packets for the mic thread.
    fn on_packet(&self, packet: &[u8]) {
        // Audio state: 04 00 04 00 0E 00, source address (6 bytes, zero when none), state bits.
        if packet.len() == 13 && packet[0] == 0x04 && packet[2] == 0x04 && packet[4] == 0x0E {
            let mut s = self.lock();
            // Bit 0x01 can be set without a call (seen on AirPods Pro 3 with a bud taken out), so it counts only while
            // Hands-Free is on.
            let call_audio = (packet[12] & 0x01) != 0 && !s.disable_hands_free;
            s.mic_on = (packet[12] & 0x20) != 0;
            if s.mic_on && s.start_sent && !s.started && !s.hd_voice {
                s.started = true;
                self.update_status_locked(&mut s, "mic on reported");
            }
            if call_audio != s.reported_call_audio && s.session.is_some() && !s.hd_voice {
                s.reported_call_audio = call_audio;
                log::info(
                    "mic",
                    format!("Hands-Free call audio {} (AirPods report)", if call_audio { "started" } else { "ended" }),
                );
                let (audio, mic) = (s.reported_call_audio || s.link_call_audio, s.hands_free_mic);
                self.set_hands_free_locked(&mut s, audio, mic, "Hands-Free call audio");
            }
            return;
        }
        if !is_audio_packet(packet) {
            return;
        }
        if !self.capturing() {
            // Low mic latency with nobody listening: not decoded, only seen arriving (for the stall check).
            self.last_audio.store(tick(), Ordering::SeqCst);
            return;
        }
        self.enqueue_data(packet, true);
    }

    // Read loop. The link's report goes through the queue too, so the mic thread switches decoders between the right
    // packets. A failure is a problem (M6) until the next start.
    fn on_voice_link(&self, link: VoiceLink) {
        {
            let mut s = self.lock();
            if link.state == VoiceLinkState::Failed && s.hd_voice && s.start_sent && !s.voice_failed {
                log::warn("mic", "voice link failed: no codec worked");
                s.voice_failed = true;
                self.update_status_locked(&mut s, "voice link failed");
            }
        }
        self.enqueue(Job::VoiceLink(link), tick());
    }

    // Read loop: decoded even with nobody listening (low mic latency), for the link's sequence and downlink silence.
    fn on_voice_data(&self, data: &[u8]) {
        if !data.is_empty() {
            self.enqueue_data(data, false);
        }
    }

    fn enqueue_data(&self, data: &[u8], stereo_mic: bool) {
        let mut queue = self.lock_queue();
        let mut buffer = queue.pool.pop().unwrap_or_default();
        buffer.clear();
        buffer.extend_from_slice(data);
        queue.push(Work { job: if stereo_mic { Job::StereoMic(buffer) } else { Job::Voice(buffer) }, tick: tick() });
        drop(queue);
        self.queued.notify_one();
    }

    fn enqueue(&self, job: Job, tick: i64) {
        self.lock_queue().push(Work { job, tick });
        self.queued.notify_one();
    }

    // The service saw call audio being set up (or up) on the attached pair's link, or end there.
    fn on_call_audio_changed(&self, on: bool) {
        let mut s = self.lock();
        if on == s.link_call_audio || s.session.is_none() || s.hd_voice {
            return;
        }
        s.link_call_audio = on;
        log::info("mic", format!("Hands-Free call audio {} (call audio link)", if on { "starting" } else { "ended" }));
        let (audio, mic) = (s.reported_call_audio || s.link_call_audio, s.hands_free_mic);
        self.set_hands_free_locked(&mut s, audio, mic, "Hands-Free call audio link");
    }

    // Timer thread, re-armed while the mic streams (one check at a time). The native check enumerates audio sessions,
    // so it runs outside the lock; a result for a pair that detached meanwhile is dropped.
    fn on_hands_free_poll(&self) {
        // While the stream runs, or its STOP is held back.
        let checks = |s: &Shared| (streaming(s) || s.stop_pending) && !s.hd_voice;
        let address = {
            let s = self.lock();
            match &s.session {
                Some(session) if checks(&s) => session.address(),
                _ => {
                    self.stop_hands_free_watch();
                    return;
                }
            }
        };
        let watched = self.watch_hands_free(address);
        let in_use = self.hands_free_mic_in_use(address);
        let mut s = self.lock();
        if !checks(&s) || s.session.as_ref().map(|session| session.address()) != Some(address) {
            // Stopped (or detached) while this check ran: its watch must not outlive the stream.
            if !checks(&s) || s.session.is_none() {
                self.stop_hands_free_watch();
            }
            return;
        }
        if in_use != s.hands_free_mic {
            log::info("mic", format!("Hands-Free mic {} by an app", if in_use { "opened" } else { "closed" }));
            let audio = s.hands_free_audio;
            self.set_hands_free_locked(&mut s, audio, in_use, "Hands-Free mic");
        }
        let every = if watched { HANDS_FREE_POLL_MS } else { HANDS_FREE_FAST_POLL_MS };
        self.hands_free_poll.change(Some(Duration::from_millis(every)));
    }

    // Poll thread: makes sure the pair's Hands-Free mic sessions are watched (again when it had no capture endpoint
    // yet); false when the watch could not be set up.
    fn watch_hands_free(&self, address: u64) -> bool {
        let mut watch = self.hands_free_watch.lock().unwrap_or_else(|e| e.into_inner());
        if watch.as_ref().is_some_and(|(watched, w)| *watched == address && w.watching()) {
            return true;
        }
        let me = self.me.clone();
        let started = HandsFreeWatch::start(
            address,
            Arc::new(move || {
                if let Some(p) = me.upgrade() {
                    p.hands_free_poll.change(Some(Duration::ZERO));
                }
            }),
        );
        // Replacing drops the old watch here, on the poll thread (MTA since `start`).
        match started {
            Ok(started) => {
                *watch = Some((address, started));
                true
            }
            Err(e) => {
                log::warn("mic", format!("Hands-Free mic watch failed: 0x{:08X}", e.code().0));
                *watch = None;
                false
            }
        }
    }

    // The stream stopped: the watch is dropped on a worker (never on one of its own callbacks' threads).
    fn stop_hands_free_watch(&self) {
        self.hands_free_poll.change(None);
        if let Some(watch) = self.hands_free_watch.lock().unwrap_or_else(|e| e.into_inner()).take() {
            thread::spawn(move || {
                let _ = native::ensure_mta();
                drop(watch);
            });
        }
    }

    // Enumerates audio sessions (a few ms); false while Hands-Free is disabled for the pair.
    fn hands_free_mic_in_use(&self, address: u64) -> bool {
        !self.settings.get(address).disable_hands_free && native::wpn_bt_handsfree_mic_in_use(address) == 1
    }

    // Before every START: the poll may not have run yet (both mics opened together, or a capture restart cleared it),
    // and Windows retries call audio at once while an app still records from the Hands-Free mic.
    fn check_hands_free_mic_locked(&self, s: &mut Shared, session: &AapSession) {
        s.hands_free_mic = self.hands_free_mic_in_use(session.address());
        if s.hands_free_mic {
            log::info("mic", "Hands-Free mic in use by an app, no START");
            self.update_status_locked(s, "Hands-Free mic");
        }
    }

    // Hands-Free takes the AirPods mic: the stream stops while it is in use and restarts when it ends.
    fn set_hands_free_locked(&self, s: &mut Shared, audio: bool, mic: bool, reason: &str) {
        let was_in_use = s.hands_free_audio || s.hands_free_mic;
        s.hands_free_audio = audio;
        s.hands_free_mic = mic;
        let in_use = audio || mic;
        let Some(session) = s.session.clone() else {
            return;
        };
        if in_use == was_in_use {
            return;
        }
        if in_use {
            self.hold_locked(s, reason);
            self.update_status_locked(s, reason);
            return;
        }
        Self::complete_hands_free_ended_locked(s);
        if streaming(s) && !s.start_sent && is_ready(&session) {
            self.try_start_locked(s, &session, &format!("{reason} ended"));
        }
    }

    // Hands-Free is taking the mic: STOP now and no START for HANDS_FREE_HOLD_MS (try_start_locked).
    fn hold_locked(&self, s: &mut Shared, reason: &str) {
        s.hold_until = tick() + HANDS_FREE_HOLD_MS;
        log::info("mic", format!("no START for {HANDS_FREE_HOLD_MS} ms ({reason})"));
        if !s.start_sent {
            return;
        }
        let Some(session) = s.session.clone() else {
            return;
        };
        let _ = self.stop_locked(s, &session, reason);
        if streaming(s) && !s.hands_free_audio && !s.hands_free_mic {
            // Not in use, only enabled: the stream comes back when the hold ends (STOP stopped the timer).
            self.try_start_locked(s, &session, &format!("{reason}, hold ended"));
        }
    }

    // Sends START, or within a Hands-Free hold arms the timer to send it when the hold ends.
    fn try_start_locked(&self, s: &mut Shared, session: &Arc<AapSession>, reason: &str) {
        let now = tick();
        if now < s.hold_until {
            self.update_status_locked(s, reason);
            self.arm_locked(s.hold_until - now);
            return;
        }
        if !s.hd_voice {
            self.check_hands_free_mic_locked(s, session);
            if s.hands_free_mic {
                return;
            }
        }
        self.begin_wait_locked(s, now, reason);
        self.send_start_locked(s, session, now, reason);
    }

    fn reset_hands_free_locked(s: &mut Shared) {
        s.hands_free_audio = false;
        s.reported_call_audio = false;
        s.link_call_audio = false;
        s.hands_free_mic = false;
        Self::complete_hands_free_ended_locked(s);
    }

    fn complete_hands_free_ended_locked(s: &mut Shared) {
        if let Some(ended) = s.hands_free_ended.take() {
            ended.try_set_result();
        }
    }

    // The config holds only listed ids (checked on load and by the page commands). A model load takes up to a second
    // and its memory stays: nothing loads before the first capture of a session (or at attach with low mic latency,
    // where a recording must start at once); from then on the stages stay loaded until detach.
    fn request_stages_locked(&self, s: &mut Shared, config: &MicConfig) {
        if !s.stages_wanted {
            if !(s.stereo_mic || s.hd_voice) || !(s.keep_on || self.capturing()) {
                return;
            }
            s.stages_wanted = true;
        }
        let mode = config.effective_mode(s.mode);
        let model = config.models.get(&mode).and_then(|id| mic_catalog::find_model(mode, id));
        self.request_locked(s, MicSlot::Mode, mode, model);
        let enhancement = config.enhancement.as_deref().and_then(mic_catalog::find_enhancement);
        self.request_locked(s, MicSlot::Enhancement, mode, enhancement);
    }

    fn report_locked(&self, s: &Shared, slot: MicSlot, id: Option<&str>, load: StageLoad, code: Option<&str>) {
        let address = s.session.as_ref().map_or(0, |session| session.address());
        for handler in self.stage_changed.handlers() {
            handler(address, slot, id.map(String::from), load, code.map(String::from));
        }
    }

    // Starts creating the slot's stage unless already requested; None = none, and "raw" has no stage. Stages are
    // created on a worker thread (model loads take up to a second) and swapped in by the mic thread at a frame boundary.
    fn request_locked(&self, s: &mut Shared, slot: MicSlot, mode: MicMode, option: Option<&'static MicOption>) {
        let index = slot as usize;
        let id = option.map(|o| o.id);
        if id == s.slots[index].requested {
            return;
        }
        s.slots[index].requested = id;
        s.slots[index].generation += 1;
        let generation = s.slots[index].generation;
        let Some(option) = option.filter(|o| o.has_stage()) else {
            dispose_later(self.publish_locked(s, index, Swap { option, stage: None }));
            self.report_locked(s, slot, id, StageLoad::Ready, None);
            return;
        };
        log::info("mic", format!("{} {} loading", SLOT_KINDS[index], option.id));
        self.report_locked(s, slot, id, StageLoad::Loading, None);
        if let Some(me) = self.me.upgrade() {
            thread::spawn(move || me.create_stage(slot, mode, option, generation));
        }
    }

    fn create_stage(&self, slot: MicSlot, mode: MicMode, requested: &'static MicOption, generation: u64) {
        let index = slot as usize;
        let kind = SLOT_KINDS[index];
        let start = tick();
        let stage = match near_voice::create(requested.id) {
            Ok(stage) => stage,
            Err(e) => {
                let mut s = self.lock();
                log::error(
                    "mic",
                    format!("{kind} {} could not be created, keeping {}", requested.id, s.slots[index].published.unwrap_or("off")),
                    Some(&e),
                );
                if generation == s.slots[index].generation {
                    s.slots[index].requested = s.slots[index].published;
                    self.report_locked(&s, slot, Some(requested.id), StageLoad::Failed, Some(failure_code(&e)));
                }
                return;
            }
        };
        log::info("mic", format!("{kind} {} created in {} ms", requested.id, tick() - start));
        let (option, stage) = if slot == MicSlot::Mode && self.capturing() {
            self.fit_real_time(mode, requested, stage, generation)
        } else {
            // Not capturing (low mic latency's load at attach), Windows throttles this process: a timing would lie.
            (requested, stage)
        };
        let (unused, address) = {
            let mut s = self.lock();
            let address = s.session.as_ref().map_or(0, |session| session.address());
            if generation == s.slots[index].generation {
                // A lighter model stands in for the requested one; the step-down below saves it as the mode's choice,
                // and that request then finds it loaded.
                s.slots[index].requested = Some(option.id);
                let unused = self.publish_locked(&mut s, index, Swap { option: Some(option), stage });
                self.report_locked(&s, slot, Some(option.id), StageLoad::Ready, None);
                (unused, address)
            } else {
                (stage, 0)
            }
        };
        drop(unused);
        if address != 0 && option.id != requested.id {
            for handler in self.model_too_slow.handlers() {
                handler(address, requested.id);
            }
        }
    }

    // Loader thread, before a mode model goes live: times it on BENCH_FRAMES frames and, while it is too slow for real
    // time on this PC, loads the next lighter model (chosen by measured frame time) instead. Returns the model to run.
    fn fit_real_time(
        &self,
        mode: MicMode,
        requested: &'static MicOption,
        stage: Option<Box<dyn MicStage>>,
        generation: u64,
    ) -> (&'static MicOption, Option<Box<dyn MicStage>>) {
        let (mut option, mut stage) = (requested, stage);
        let Some(running) = stage.as_mut() else {
            return (option, stage);
        };
        if mic_catalog::frame_time(option.id).is_some_and(|t| t <= mic_catalog::REAL_TIME_FRAME) {
            return (option, stage);
        }
        // The mic thread runs the stages with FTZ/DAZ; without it here, subnormals would slow the timing.
        let _ = near_voice::set_ftz_daz();
        let mut took = time_frames(running.as_mut());
        mic_catalog::record_frame_time(option.id, took);
        log::info("mic", format!("mode model {} takes {:.2} ms per 10 ms frame here", option.id, ms_f(took)));
        while took > mic_catalog::REAL_TIME_FRAME {
            let Some(next) = mic_catalog::lighter_model(mode, requested.id).filter(|next| next.id != option.id) else {
                log::warn("mic", format!("mode model {} is too slow here and nothing lighter loads; keeping it", option.id));
                break;
            };
            if generation != self.lock().slots[MicSlot::Mode as usize].generation {
                break;
            }
            let measured = mic_catalog::frame_time(next.id);
            log::warn("mic", format!("mode model {} too slow for real time here, loading {} instead", option.id, next.id));
            let mut next_stage = match near_voice::create(next.id) {
                Ok(Some(next_stage)) => next_stage,
                Ok(None) => break,
                Err(e) => {
                    log::error("mic", format!("mode model {} could not be created", next.id), Some(&e));
                    break;
                }
            };
            if measured.is_some() {
                // Every lighter model is timed already and none keeps up: this is the fastest of them.
                dispose_later(stage.replace(next_stage));
                option = next;
                break;
            }
            took = time_frames(next_stage.as_mut());
            mic_catalog::record_frame_time(next.id, took);
            log::info("mic", format!("mode model {} takes {:.2} ms per 10 ms frame here", next.id, ms_f(took)));
            dispose_later(stage.replace(next_stage));
            option = next;
        }
        (option, stage)
    }

    // Returns the stage of a pending swap the mic thread never took, for the caller to drop.
    fn publish_locked(&self, s: &mut Shared, index: usize, swap: Swap) -> Option<Box<dyn MicStage>> {
        s.slots[index].published = swap.option.map(|o| o.id);
        self.pending[index].lock().unwrap_or_else(|e| e.into_inner()).replace(swap).and_then(|old| old.stage)
    }

    // Detach (read loop ended), mic thread: drops the pending stage and creations in flight; the caller drops the
    // active one.
    fn reset_slot_locked(&self, s: &mut Shared, index: usize) {
        let slot = &s.slots[index];
        if slot.requested != slot.published {
            let requested = slot.requested;
            log::info("mic", format!("{} {} load dropped (detached)", SLOT_KINDS[index], requested.unwrap_or("")));
            self.report_locked(s, SLOTS[index], requested, StageLoad::Failed, None);
        }
        let slot = &mut s.slots[index];
        slot.generation += 1;
        slot.requested = None;
        slot.published = None;
        dispose_later(self.pending[index].lock().unwrap_or_else(|e| e.into_inner()).take().and_then(|swap| swap.stage));
    }

    // After a running stage failed: a later request for the dropped option creates it again.
    fn forget_locked(s: &mut Shared, index: usize, id: Option<&'static str>) {
        let slot = &mut s.slots[index];
        if slot.requested == id {
            slot.requested = None;
        }
        if slot.published == id {
            slot.published = None;
        }
    }

    fn begin_wait_locked(&self, s: &mut Shared, now: i64, reason: &str) {
        s.start_tries = 0;
        s.no_audio = false;
        self.last_audio.store(now, Ordering::SeqCst);
        self.arm_locked(s.start_wait_ms());
        self.update_status_locked(s, reason);
    }

    fn write_async(&self, write: impl FnOnce() + Send + 'static) {
        let _ = self.writes.send(Box::new(write));
    }

    fn send_start_locked(&self, s: &mut Shared, session: &Arc<AapSession>, now: i64, reason: &str) {
        log::info(
            "mic",
            format!("{} sent to {} ({reason})", if s.hd_voice { "voice link start" } else { "START" }, mac::format(session.address())),
        );
        s.start_tries += 1;
        s.start_sent = true;
        s.last_start = now;
        s.voice_failed = false;
        let voice = s.hd_voice;
        let session = session.clone();
        let me = self.me.clone();
        self.write_async(move || {
            let ok = if voice {
                session.write_voice(service_pipes::VOICE_CONTROL, &[1])
            } else {
                session.write(&START_MICROPHONE, None).unwrap_or(false)
            };
            if !ok {
                log::warn("mic", "START write failed");
            }
            if let Some(p) = me.upgrade() {
                p.on_start_written(&session, ok);
            }
        });
    }

    // A write skipped or cancelled because the session is closing is a detach, not a failure. A real failure is Problem
    // (M2) until a later START write succeeds or audio is decoded; the stall re-send retries.
    fn on_start_written(&self, session: &Arc<AapSession>, ok: bool) {
        let mut s = self.lock();
        if !s.start_sent
            || !same(s.session.as_ref(), session)
            || (!ok && (!same(self.connections.session().as_ref(), session) || session.is_completed()))
        {
            return;
        }
        s.start_failed = !ok;
        self.update_status_locked(&mut s, if ok { "START written" } else { "START write failed" });
    }

    // No status change: a detach after a Disconnect makes it NotActive; a later capture start sends START again. Stops
    // the stall timer so no START re-send follows the STOP. The signal is set once the STOP is written.
    fn stop_locked(&self, s: &mut Shared, session: &Arc<AapSession>, reason: &str) -> Signal {
        s.start_sent = false;
        s.stop_pending = false;
        s.started = false;
        s.start_failed = false;
        s.no_audio = false;
        s.voice_failed = false;
        self.timer.change(None);
        log::info(
            "mic",
            format!("{} sent to {} ({reason})", if s.hd_voice { "voice link stop" } else { "STOP" }, mac::format(session.address())),
        );
        if !s.hd_voice {
            s.stops += 1;
            self.reconnect_audio_later(session.clone(), s.stops);
        }
        self.write_stop(session.clone(), s.hd_voice)
    }

    // After a 0x58 STOP the AirPods play on one bud only, at lower quality, until their stereo audio is set up again;
    // pausing and resuming the stream is not enough, a full A2DP reconnect is. Runs AUDIO_RECONNECT_DELAY after the
    // STOP when the mic stayed off and the pair stayed attached, so a mic reopened at once (Sonar does) and a STOP before
    // a detach cause no reconnect.
    fn reconnect_audio_later(&self, session: Arc<AapSession>, stop: u64) {
        let Some(me) = self.me.upgrade() else { return };
        thread::spawn(move || {
            thread::sleep(AUDIO_RECONNECT_DELAY);
            {
                let s = me.lock();
                let attached = same(s.session.as_ref(), &session) && same(me.connections.session().as_ref(), &session);
                // A call holds the mic (hands-free), or a START is only waiting for a hold to end: the stereo
                // audio must not drop now.
                let busy = s.start_sent || streaming(&s) || s.hands_free_audio || s.hands_free_mic;
                if busy || s.stops != stop || !attached || session.is_completed() {
                    return;
                }
            }
            let address = session.address();
            // Only an output Windows still plays on: none (the user disabled it, or it is gone) is not this case.
            if crate::app_core::audio_routes::stereo_output_connected(address) != Some(true) {
                return;
            }
            log::info("mic", format!("{}: reconnecting its stereo audio after the mic stopped", mac::format(address)));
            match native::reconnect_a2dp(address) {
                Some((off, on)) => log::info("mic", format!("stereo audio reconnect: off={off} on={on}")),
                None => log::info("mic", "stereo audio reconnect not done: pair not found or just reconnected"),
            }
        });
    }

    fn write_stop(&self, session: Arc<AapSession>, voice: bool) -> Signal {
        let done = Signal::new();
        let written = done.clone();
        self.write_async(move || {
            let ok = if voice {
                session.write_voice(service_pipes::VOICE_CONTROL, &[0])
            } else {
                session.write(&STOP_MICROPHONE, None).unwrap_or(false)
            };
            if !ok {
                log::warn("mic", "STOP write failed");
            }
            written.try_set_result();
        });
        done
    }

    // The downlink's silent unit (one framed unit), which the service sends whenever it has no downlink data queued.
    fn send_downlink(&self, silence: Vec<u8>) {
        let Some(session) = self.lock().session.clone() else {
            return;
        };
        self.write_async(move || {
            if !session.write_voice(service_pipes::VOICE_SILENCE, &silence) {
                log::warn("mic", "downlink silence write failed");
            }
        });
    }

    fn update_status_locked(&self, s: &mut Shared, reason: &str) {
        if s.session.is_some() && !s.stereo_mic && !s.hd_voice {
            self.fault.store(0, Ordering::SeqCst);
            self.set_status_locked(MicStatus::Unsupported, reason);
            return;
        }
        if !self.capturing() {
            // Nothing records: an unavailable virtual mic pipe (the service is down, shown as such) is no mic problem.
            self.fault.store(0, Ordering::SeqCst);
            self.set_status_locked(MicStatus::NotActive, reason);
            return;
        }
        let off = s.session.is_none() || s.hands_free_audio || s.hands_free_mic;
        let fault = if off {
            None
        } else if s.native_failed || (s.hd_voice && s.voice_native_failed) {
            Some("M1")
        } else if s.start_failed {
            Some("M2")
        } else if s.hd_voice && (s.voice_failed || s.no_audio) {
            Some("M6")
        } else if s.no_audio {
            Some("M5")
        } else {
            None
        };
        self.fault.store(FAULTS.iter().position(|f| *f == fault).unwrap_or(0) as u8, Ordering::SeqCst);
        let status = if off {
            MicStatus::NotActive
        } else if fault.is_some() {
            MicStatus::Problem
        } else if s.started {
            MicStatus::Live
        } else {
            MicStatus::Starting
        };
        self.set_status_locked(status, reason);
    }

    fn arm_locked(&self, due_ms: i64) {
        self.timer.change(Some(ms(due_ms.max(1))));
    }

    fn set_status_locked(&self, status: MicStatus, reason: &str) {
        let old = self.status();
        if old == status {
            return;
        }
        log::info("mic", format!("status {old:?} -> {status:?} ({reason})"));
        self.status.store(status as u8, Ordering::SeqCst);
        for handler in self.status_changed.handlers() {
            handler(status);
        }
    }
}

fn is_audio_packet(packet: &[u8]) -> bool {
    packet.len() >= HEADER_LENGTH
        && packet[0] == 0x04
        && packet[2] == 0x04
        && packet[4] == 0x58
        && packet[6] == 0x01
        && packet[7] == 0x00
}

/// The records of a 0x58 packet: u32 LE timestamp, u8 length L, L bytes AU. A malformed record ends the packet.
struct Records<'a> {
    packet: &'a [u8],
    offset: usize,
}

fn records(packet: &[u8]) -> Records<'_> {
    Records { packet, offset: HEADER_LENGTH }
}

impl<'a> Iterator for Records<'a> {
    type Item = (u32, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let packet = self.packet;
        if packet.len().saturating_sub(self.offset) < RECORD_HEADER_LENGTH {
            return None;
        }
        let length = packet[self.offset + 4] as usize;
        let start = self.offset + RECORD_HEADER_LENGTH;
        if length == 0 || start + length > packet.len() {
            return None;
        }
        let timestamp = u32::from_le_bytes(packet[self.offset..self.offset + 4].try_into().unwrap_or_default());
        self.offset = start + length;
        Some((timestamp, &packet[start..start + length]))
    }
}

/// Position on the AirPods' clock (48 kHz samples) of the next sample written, -1 until the first AU; and the AU
/// timestamp expected next (24 kHz units). Lost AUs move the position on, so the jitter buffer conceals them.
struct Timeline {
    position: i64,
    next_timestamp: u32,
}

impl Timeline {
    // AU timestamps count 24 kHz ticks, 180 per 7.5 ms AU; positions count 48 kHz samples. An AU later than expected
    // means the ones between were lost: the position skips them.
    fn track(&mut self, timestamp: u32) {
        if self.position < 0 {
            self.position = timestamp as i64 * 2;
        } else {
            let lost = timestamp.wrapping_sub(self.next_timestamp) as i32;
            if lost > 0 {
                self.position += lost as i64 * 2;
            }
        }
        self.next_timestamp = timestamp.wrapping_add(AU_TICKS);
    }

    // A failed AU counts as lost, so the position moves past it.
    fn unwind(&mut self) {
        self.next_timestamp = self.next_timestamp.wrapping_sub(AU_TICKS);
    }
}

/// RMS and peak of the samples added since the last `take`, in dBFS (full scale = 1).
#[derive(Default)]
struct LevelMeter {
    sum: f64,
    peak: f32,
    count: i64,
}

impl LevelMeter {
    fn add(&mut self, sample: f32) {
        self.sum += (sample * sample) as f64;
        self.peak = self.peak.max(sample.abs());
        self.count += 1;
    }

    fn take(&mut self) -> String {
        // Silence floors at -120 dBFS instead of -infinity.
        let dbfs = |value: f64| 20.0 * value.max(1e-6).log10();
        let text = if self.count == 0 {
            "no samples".to_string()
        } else {
            format!("rms {:.1} dBFS, peak {:.1} dBFS", dbfs((self.sum / self.count as f64).sqrt()), dbfs(self.peak as f64))
        };
        *self = Self::default();
        text
    }
}

// Frames timed before a mode model goes live: 0.3 s of audio, enough for a steady median.
const BENCH_FRAMES: usize = 30;

/// Median time `stage` takes per 10 ms frame, on quiet noise (about -66 dBFS, inaudible in the state it leaves).
fn time_frames(stage: &mut dyn MicStage) -> Duration {
    let mut frame = [0f32; FRAME];
    let mut times = [Duration::ZERO; BENCH_FRAMES];
    let mut noise = 0x2545_F491u32;
    for time in &mut times {
        for x in &mut frame {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            *x = (noise as f32 / u32::MAX as f32 - 0.5) * 0.001;
        }
        let start = Instant::now();
        stage.process(&mut frame);
        *time = start.elapsed();
    }
    times.sort();
    times[BENCH_FRAMES / 2]
}

fn ms_f(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn apply_gain(samples: &mut [f32]) {
    for sample in samples {
        *sample *= MAKE_UP_GAIN;
    }
}

// Length of the crossfade between two stages (one 10 ms frame).
const CROSSFADE: usize = FRAME;

// A stage switch in progress: the old path (its stage, or the dry signal for None) keeps playing alone while the new
// stage fills its own delay (`hold` samples), then the two crossfade over CROSSFADE samples and the old one is dropped.
// A hard switch would cut the voice for the new model's delay and click.
struct Fade {
    old: Option<Box<dyn MicStage>>,
    hold: usize,
    ramp: usize,
}

impl Fade {
    // Mixes the old path's output into `frame` (the new path's); true once the crossfade is done.
    fn mix(&mut self, frame: &mut [f32], old: &[f32]) -> bool {
        for (y, &o) in frame.iter_mut().zip(old) {
            if self.hold > 0 {
                *y = o;
                self.hold -= 1;
            } else if self.ramp < CROSSFADE {
                self.ramp += 1;
                *y = o + (*y - o) * (self.ramp as f32 / CROSSFADE as f32);
            }
        }
        self.hold == 0 && self.ramp >= CROSSFADE
    }
}

// The stage a slot runs now (mic thread).
#[derive(Default)]
struct ActiveStage {
    stage: Option<Box<dyn MicStage>>,
    option: Option<&'static MicOption>,
    fade: Option<Fade>,
    // The old path's output during a fade.
    old_output: Vec<f32>,
}

impl ActiveStage {
    // At a frame boundary: applies a pending swap, fading from the stage that played until now.
    fn take_swap(&mut self, pending: &Mutex<Option<Swap>>, kind: &str) {
        let Some(swap) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let old = match self.fade.take() {
            // Mid-switch: the stage still filling its delay was never heard; the old path keeps playing.
            Some(fade) => {
                dispose_later(self.stage.take());
                fade.old
            }
            None => self.stage.take(),
        };
        if old.is_some() || swap.stage.is_some() {
            let hold = swap.option.filter(|_| swap.stage.is_some()).map_or(0, |o| (o.latency_ms * 48.0).round() as usize);
            self.fade = Some(Fade { old, hold, ramp: 0 });
        }
        self.stage = swap.stage;
        self.option = swap.option;
        log::info("mic", format!("{kind} -> {}", swap.option.map_or("off", |o| o.id)));
    }

    fn is_active(&self) -> bool {
        self.stage.is_some() || self.fade.is_some()
    }

    // Detach: drops the stage and a fade's old one.
    fn clear(&mut self) {
        dispose_later(self.stage.take());
        dispose_later(self.fade.take().and_then(|fade| fade.old));
        self.option = None;
    }

    // A stage that fails is dropped and the frame passes through as it is (a fade ends with it); returns the dropped
    // option's id (as Some).
    fn run(&mut self, frame: &mut [f32], kind: &str) -> Option<Option<&'static str>> {
        let mut fade = self.fade.take();
        if let Some(fade) = fade.as_mut() {
            self.old_output.clear();
            self.old_output.extend_from_slice(frame);
            if let Some(old) = fade.old.as_mut() {
                old.process(&mut self.old_output);
                // Its frame passed through as it was: the dry signal stands in for it.
                if old.failure().is_some() {
                    dispose_later(fade.old.take());
                }
            }
        }
        let failed = self.run_stage(frame, kind);
        if let Some(mut fade) = fade {
            if failed.is_none() && !fade.mix(frame, &self.old_output) {
                self.fade = Some(fade);
            } else {
                dispose_later(fade.old.take());
            }
        }
        failed
    }

    fn run_stage(&mut self, frame: &mut [f32], kind: &str) -> Option<Option<&'static str>> {
        let stage = self.stage.as_mut()?;
        stage.process(frame);
        let reason = stage.failure()?.to_string();
        Some(self.drop_failed(kind, &reason))
    }

    // Drops the running stage (and a fade); returns its option's id.
    fn drop_failed(&mut self, kind: &str, reason: &str) -> Option<&'static str> {
        let id = self.option.map(|o| o.id);
        log::error("mic", format!("{kind} {} failed while running, dropped", id.unwrap_or("")), Some(&reason));
        self.clear();
        id
    }
}

fn all_finite(frame: &[f32]) -> bool {
    frame.iter().all(|x| x.is_finite())
}

// The mic thread's state (one session at a time; reset on detach after its read loop ended).
struct MicThread {
    p: Arc<MicPipeline>,
    pcm: Vec<f32>,
    output: Vec<i16>,
    decoder: Option<FfmpegDecoder>,
    // HD voice: the current voice link's decoder, None while the link is down or its codec is not decoded; and its
    // downlink, None while the link is down or its codec has no encoder.
    voice: Option<VoiceDecoder>,
    downlink: Option<VoiceEncoder>,
    fill: usize,
    timeline: Timeline,
    errors: i32,
    input_meter: LevelMeter,
    output_meter: LevelMeter,
    level_log_tick: i64,
    timing_log_tick: i64,
    last_decoder_flush_log: i64,
    // Frames whose stages took longer than their 10 ms of audio, since the last timing check.
    frames: i32,
    late_frames: i32,
    slowest_frame: Duration,
    // Timing checks in a row where most frames ran over their 10 ms.
    slow_checks: i32,
    // Timing checks left before another too-slow report.
    slow_cooldown: i32,
    active: [ActiveStage; 2],
}

impl MicThread {
    fn new(p: Arc<MicPipeline>) -> Self {
        Self {
            p,
            pcm: vec![0.0; PCM_CAPACITY],
            output: vec![0; PCM_CAPACITY],
            decoder: None,
            voice: None,
            downlink: None,
            fill: 0,
            timeline: Timeline { position: -1, next_timestamp: 0 },
            errors: 0,
            input_meter: LevelMeter::default(),
            output_meter: LevelMeter::default(),
            level_log_tick: 0,
            timing_log_tick: 0,
            last_decoder_flush_log: 0,
            frames: 0,
            late_frames: 0,
            slowest_frame: Duration::ZERO,
            slow_checks: 0,
            slow_cooldown: 0,
            active: Default::default(),
        }
    }

    fn run(mut self) {
        native::make_audio_thread();
        // Subnormals in the models' states take the slow path; this thread is the mic's alone, so FTZ/DAZ stays on.
        if let Err(e) = near_voice::set_ftz_daz() {
            log::warn("mic", format!("FTZ/DAZ not set: {e}"));
        }
        loop {
            let work = {
                let mut queue = self.p.lock_queue();
                loop {
                    if let Some(work) = queue.work.pop_front() {
                        break work;
                    }
                    queue = self.p.queued.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            };
            let job = match work.job {
                Job::Reset(done) => {
                    self.reset();
                    let _ = done.send(());
                    continue;
                }
                Job::StereoMic(packet) => {
                    self.process_packet(&packet, work.tick);
                    Job::StereoMic(packet)
                }
                Job::VoiceLink(link) => {
                    self.apply_voice_link(link);
                    continue;
                }
                Job::Voice(data) => {
                    self.process_voice(&data, work.tick);
                    Job::Voice(data)
                }
            };
            self.p.lock_queue().recycle(job);
        }
    }

    // on_detached's reset.
    fn reset(&mut self) {
        self.decoder = None;
        self.downlink = None;
        self.voice = None;
        self.fill = 0;
        self.timeline.position = -1;
        let mut s = self.p.lock();
        s.native_failed = false;
        s.voice_native_failed = false;
        for (index, active) in self.active.iter_mut().enumerate() {
            self.p.reset_slot_locked(&mut s, index);
            active.clear();
        }
    }

    fn reset_stream(&mut self) {
        self.p.flush.store(false, Ordering::SeqCst);
        self.fill = 0;
        self.errors = 0;
        self.input_meter = LevelMeter::default();
        self.output_meter = LevelMeter::default();
        self.level_log_tick = tick();
        self.timing_log_tick = self.level_log_tick;
    }

    // One 0x58 audio packet, received at tick `now`.
    fn process_packet(&mut self, packet: &[u8], now: i64) {
        if self.p.flush.load(Ordering::SeqCst) {
            self.reset_stream();
            if let Some(decoder) = self.decoder.as_mut() {
                decoder.flush();
            }
            self.timeline.position = -1;
        }
        if self.decoder.is_none() && !self.try_create_native() {
            return;
        }
        let mut audio = false;
        for (timestamp, au) in records(packet) {
            self.timeline.track(timestamp);
            audio |= self.decode(au, now);
        }
        if audio {
            self.on_decoded(now, false);
        }
    }

    fn try_create_native(&mut self) -> bool {
        if self.p.lock().native_failed {
            return false;
        }
        match FfmpegDecoder::stereo_mic() {
            Ok(decoder) => {
                self.decoder = Some(decoder);
                log::info("mic", "decoder created");
                true
            }
            Err(e) => {
                // Problem (M1) until the next session, which retries.
                log::error("mic", "decoder init failed", Some(&e));
                let mut s = self.p.lock();
                s.native_failed = true;
                self.p.update_status_locked(&mut s, "decoder init failed");
                false
            }
        }
    }

    // A voice link that came up gets a new decoder and downlink; a link down drops them.
    fn apply_voice_link(&mut self, link: VoiceLink) {
        if link.state == VoiceLinkState::Up && self.voice.as_ref().is_some_and(|v| v.link() == link) {
            return;
        }
        self.downlink = None;
        self.voice = None;
        if link.state != VoiceLinkState::Up {
            return;
        }
        match VoiceDecoder::create(link) {
            Ok(voice) => self.voice = voice,
            Err(e) => {
                // Problem (M1) while HD voice is on; its own flag, so the stereo mic's decoder is still tried without it.
                log::error("mic", "voice decoder init failed", Some(&e));
                let mut s = self.p.lock();
                s.voice_native_failed = true;
                self.p.update_status_locked(&mut s, "voice decoder init failed");
                return;
            }
        }
        {
            let mut s = self.p.lock();
            if s.voice_native_failed {
                s.voice_native_failed = false;
                self.p.update_status_locked(&mut s, "voice decoder created");
            }
        }
        self.fill = 0;
        // Positions start at this PC's clock: a new link continues the old one's timeline, so the service's jitter
        // buffer never takes its samples as late.
        self.timeline.position = tick() * (voice_decoder::OUTPUT_RATE / 1000) as i64;
        if let Some(silence) = self.voice.as_mut().and_then(|v| v.take_silence()) {
            self.p.send_downlink(silence);
        }
        self.start_downlink(link);
    }

    // After the silent unit went out: the service sends that until the downlink's first data comes.
    fn start_downlink(&mut self, link: VoiceLink) {
        let session = self.p.lock().session.clone();
        let Some(session) = session.filter(|_| self.voice.is_some()) else {
            return;
        };
        match VoiceEncoder::start(link, session) {
            Ok(downlink) => self.downlink = downlink,
            // The uplink still works; the downlink stays the silent unit.
            Err(e) => log::error("mic", "voice encoder init failed", Some(&e)),
        }
    }

    // One 0x05 message; samples are dropped (but counted) while nobody listens.
    fn process_voice(&mut self, data: &[u8], now: i64) {
        let Some(mut voice) = self.voice.take() else {
            return;
        };
        if self.p.flush.load(Ordering::SeqCst) {
            self.reset_stream();
        }
        voice.push(data);
        let mut audio = false;
        loop {
            let fill = self.fill;
            let samples = voice.next(&mut self.pcm[fill..]);
            if samples == 0 {
                break;
            }
            audio = true;
            if let Some(downlink) = &self.downlink {
                downlink.advance_link(samples);
            }
            if !self.p.capturing() {
                self.timeline.position += samples as i64;
                continue;
            }
            for &sample in &self.pcm[fill..fill + samples] {
                self.input_meter.add(sample);
            }
            self.fill += samples;
            self.emit(now);
        }
        let silence = voice.take_silence();
        self.voice = Some(voice);
        if let Some(silence) = silence {
            self.p.send_downlink(silence);
        }
        if audio {
            self.on_decoded(now, true);
        }
    }

    // Audio came through (voice: from the HD voice link); a pending start, fault or give-up ends. Audio of the source
    // not in use, still on its way after a switch, neither counts as flowing nor makes the mic Live.
    fn on_decoded(&mut self, now: i64, voice: bool) {
        if voice != self.p.hd_voice.load(Ordering::SeqCst) {
            return;
        }
        self.p.last_audio.store(now, Ordering::SeqCst);
        if self.p.status() == MicStatus::Live {
            return;
        }
        let mut s = self.p.lock();
        // Only with a START out: packets still on their way after a STOP never make the mic Live.
        if self.p.capturing() && s.start_sent && (!s.started || s.start_failed || s.no_audio || s.voice_failed) {
            if s.no_audio {
                // The give-up stopped the timer: watch for stalls again.
                self.p.arm_locked(STALL_AFTER_MS);
            }
            s.started = true;
            s.start_failed = false;
            s.no_audio = false;
            s.voice_failed = false;
            self.p.update_status_locked(&mut s, "decoded audio");
        }
    }

    // A failed AU is skipped (counted as lost, so the position moves past it); repeated failures flush the decoder.
    fn decode(&mut self, au: &[u8], now: i64) -> bool {
        let fill = self.fill;
        let Some(decoder) = self.decoder.as_mut() else {
            return false;
        };
        let samples = decoder.decode(au, &mut self.pcm[fill..]);
        if samples < 0 {
            self.timeline.unwind();
            self.errors += 1;
            if self.errors >= MAX_CONSECUTIVE_ERRORS {
                decoder.flush();
                self.errors = 0;
                if now - self.last_decoder_flush_log >= 1000 {
                    self.last_decoder_flush_log = now;
                    log::warn("mic", format!("{MAX_CONSECUTIVE_ERRORS} AUs rejected in a row, decoder flushed"));
                }
            }
            return false;
        }
        self.errors = 0;
        if samples == 0 {
            return false;
        }
        let samples = samples as usize;
        for &sample in &self.pcm[fill..fill + samples] {
            self.input_meter.add(sample);
        }
        self.fill += samples;
        self.emit(now);
        true
    }

    // Without stages everything is written at once; otherwise whole 480-sample frames are written.
    fn emit(&mut self, now: i64) {
        for (index, active) in self.active.iter_mut().enumerate() {
            active.take_swap(&self.p.pending[index], SLOT_KINDS[index]);
        }
        let mut ready = 0;
        if !self.active.iter().any(ActiveStage::is_active) {
            ready = self.fill;
            apply_gain(&mut self.pcm[..ready]);
        } else {
            while self.fill - ready >= FRAME {
                let frame = &mut self.pcm[ready..ready + FRAME];
                let start = Instant::now();
                let [model, enhancement] = &mut self.active;
                let mut model_failed = model.run(frame, SLOT_KINDS[0]);
                // A NaN or infinity would stay in every later filter and level state (and come out as silence for
                // good): the frame is muted before the enhancement sees it, and the stage that made it is dropped.
                if !all_finite(frame) {
                    frame.fill(0.0);
                    if model_failed.is_none() && model.is_active() {
                        model_failed = Some(model.drop_failed(SLOT_KINDS[0], "non-finite output"));
                    }
                }
                apply_gain(frame);
                let mut enhancement_failed = enhancement.run(frame, SLOT_KINDS[1]);
                if !all_finite(frame) {
                    frame.fill(0.0);
                    if enhancement_failed.is_none() && enhancement.is_active() {
                        enhancement_failed = Some(enhancement.drop_failed(SLOT_KINDS[1], "non-finite output"));
                    }
                }
                let took = start.elapsed();
                self.frames += 1;
                if took > FRAME_BUDGET {
                    self.late_frames += 1;
                }
                self.slowest_frame = self.slowest_frame.max(took);
                for (index, failed) in [model_failed, enhancement_failed].into_iter().enumerate() {
                    if let Some(id) = failed {
                        let mut s = self.p.lock();
                        MicPipeline::forget_locked(&mut s, index, id);
                        let address = s.session.as_ref().map_or(0, |session| session.address());
                        for handler in self.p.stage_stopped.handlers() {
                            handler(address);
                        }
                    }
                }
                ready += FRAME;
            }
            if ready == 0 {
                return;
            }
        }
        for i in 0..ready {
            let sample = near_voice::to_pcm16(self.pcm[i]);
            self.output[i] = sample;
            self.output_meter.add(sample as f32 / 32768.0);
        }
        let position = self.timeline.position;
        self.p.mic.write(&self.output[..ready], position);
        for handler in self.p.written.handlers() {
            handler(&self.output[..ready], position);
        }
        self.timeline.position += ready as i64;
        self.fill -= ready;
        self.pcm.copy_within(ready..ready + self.fill, 0);
        if now - self.level_log_tick >= LEVEL_LOG_INTERVAL_MS {
            self.level_log_tick = now;
            log::info(
                "mic",
                format!(
                    "level in {} | out {} | model {}, enhancement {}, gain {MAKE_UP_GAIN:.2}",
                    self.input_meter.take(),
                    self.output_meter.take(),
                    self.active[0].option.map_or("none", |o| o.id),
                    self.active[1].option.map_or("off", |o| o.id)
                ),
            );
        }
        if now - self.timing_log_tick >= TIMING_LOG_INTERVAL_MS {
            self.timing_log_tick = now;
            self.log_timing();
        }
    }

    // Warns at most once a second when frames ran over their real time or queued audio had to be dropped.
    fn log_timing(&mut self) {
        let dropped = std::mem::take(&mut self.p.lock_queue().dropped);
        if self.late_frames > 0 || dropped > 0 {
            log::warn(
                "mic",
                format!(
                    "behind real time: {} of {} frames over 10 ms (slowest {:.1} ms), {dropped} packets dropped",
                    self.late_frames,
                    self.frames,
                    self.slowest_frame.as_secs_f64() * 1000.0
                ),
            );
        }
        self.slow_checks = if self.frames > 0 && self.late_frames * 2 > self.frames { self.slow_checks + 1 } else { 0 };
        self.slow_cooldown = (self.slow_cooldown - 1).max(0);
        if self.slow_checks >= SLOW_CHECKS
            && self.slow_cooldown == 0
            && let Some(option) = self.active[0].option
        {
            self.slow_checks = 0;
            self.slow_cooldown = SLOW_COOLDOWN;
            // Its load-time timing passed, yet it falls behind here: the next load must not skip the check.
            mic_catalog::record_frame_time(option.id, FRAME_BUDGET);
            let address = self.p.lock().session.as_ref().map_or(0, |session| session.address());
            for handler in self.p.model_too_slow.handlers() {
                handler(address, option.id);
            }
        }
        self.frames = 0;
        self.late_frames = 0;
        self.slowest_frame = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(records: &[(u32, &[u8])]) -> Vec<u8> {
        let mut packet = vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00];
        packet.resize(HEADER_LENGTH, 0);
        for (timestamp, au) in records {
            packet.extend_from_slice(&timestamp.to_le_bytes());
            packet.push(au.len() as u8);
            packet.extend_from_slice(au);
        }
        packet
    }

    #[test]
    fn records_stop_at_a_malformed_one() {
        let mut data = packet(&[(100, &[1, 2, 3]), (280, &[4])]);
        assert!(is_audio_packet(&data));
        let parsed: Vec<_> = records(&data).collect();
        assert_eq!(parsed, [(100, &[1u8, 2, 3][..]), (280, &[4u8][..])]);
        // A record claiming more bytes than the packet has ends it.
        data.extend_from_slice(&[0, 0, 0, 0, 9, 1]);
        assert_eq!(records(&data).count(), 2);
        // A zero-length record ends it too.
        let data = packet(&[(1, &[]), (2, &[5])]);
        assert_eq!(records(&data).count(), 0);
        assert!(!is_audio_packet(&data[..HEADER_LENGTH - 1]));
    }

    #[test]
    fn timeline_skips_lost_aus_and_failed_ones() {
        let mut timeline = Timeline { position: -1, next_timestamp: 0 };
        timeline.track(1000);
        assert_eq!(timeline.position, 2000);
        // In order: no skip (the samples written move the position).
        timeline.track(1180);
        assert_eq!(timeline.position, 2000);
        // Two AUs lost.
        timeline.track(1720);
        assert_eq!(timeline.position, 2000 + 720);
        // A failed AU: the next one counts it as lost.
        timeline.unwind();
        timeline.track(1900);
        assert_eq!(timeline.position, 2720 + 360);
        // Late or repeated AUs never move it back; the timestamp wraps.
        timeline.track(1000);
        assert_eq!(timeline.position, 3080);
        let mut timeline = Timeline { position: 0, next_timestamp: u32::MAX - 79 };
        timeline.track(100);
        assert_eq!(timeline.position, 360);
    }

    #[test]
    fn backlog_drops_oldest_audio_only() {
        let mut queue = Queue::default();
        queue.push(Work { job: Job::Voice(vec![1]), tick: 0 });
        queue.push(Work { job: Job::VoiceLink(VoiceLink { state: VoiceLinkState::Down, codec: 0, interval: 0, packet_in: 0, packet_out: 0 }), tick: 10 });
        queue.push(Work { job: Job::StereoMic(vec![2]), tick: 150 });
        queue.push(Work { job: Job::StereoMic(vec![3]), tick: 250 });
        // The first audio is 250 ms old: dropped; the link report stops the trimming.
        assert_eq!(queue.dropped, 1);
        assert_eq!(queue.work.len(), 3);
        assert!(matches!(queue.work[0].job, Job::VoiceLink(_)));
        assert_eq!(queue.pool.len(), 1);
    }

    #[test]
    fn level_meter_reports_dbfs() {
        let mut meter = LevelMeter::default();
        assert_eq!(meter.take(), "no samples");
        meter.add(0.5);
        meter.add(-0.5);
        assert_eq!(meter.take(), "rms -6.0 dBFS, peak -6.0 dBFS");
        meter.add(0.0);
        assert_eq!(meter.take(), "rms -120.0 dBFS, peak -120.0 dBFS");
    }

    // Writes one value.
    struct Constant(f32);

    impl MicStage for Constant {
        fn process(&mut self, frame: &mut [f32]) {
            frame.fill(self.0);
        }
    }

    fn swap(option: Option<&'static MicOption>, value: f32) -> Mutex<Option<Swap>> {
        Mutex::new(Some(Swap { option, stage: Some(Box::new(Constant(value))) }))
    }

    #[test]
    fn stage_switch_holds_the_old_path_then_crossfades() {
        let mut active = ActiveStage::default();
        // From nothing (the dry signal) to a stage without delay: a crossfade over the first frame.
        active.take_swap(&swap(mic_catalog::find_enhancement("clearAuto"), 1.0), "test");
        let mut frame = [0.5; FRAME];
        assert_eq!(active.run(&mut frame, "test"), None);
        assert!(frame[0] > 0.5 && frame[0] < 0.51);
        assert!(frame.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(frame[FRAME - 1], 1.0);
        assert!(active.fade.is_none());
        // To DPDFNet-2 (50 ms delay): the old stage plays alone for 5 frames, then the crossfade.
        let dpdfnet2 = mic_catalog::find_model(MicMode::VoiceIsolation, "dpdfnet2");
        active.take_swap(&swap(dpdfnet2, -1.0), "test");
        for _ in 0..5 {
            let mut frame = [0.0; FRAME];
            active.run(&mut frame, "test");
            assert!(frame.iter().all(|&x| x == 1.0));
        }
        let mut frame = [0.0; FRAME];
        active.run(&mut frame, "test");
        assert!(frame[0] < 1.0 && frame[0] > 0.99);
        assert_eq!(frame[FRAME - 1], -1.0);
        assert!(active.fade.is_none());
        // A swap to "off" fades back to the dry signal at once.
        active.take_swap(&Mutex::new(Some(Swap { option: None, stage: None })), "test");
        let mut frame = [0.25; FRAME];
        active.run(&mut frame, "test");
        assert!(frame[0] < -0.99);
        assert_eq!(frame[FRAME - 1], 0.25);
        assert!(!active.is_active());
    }

    #[test]
    fn a_swap_mid_fade_keeps_the_old_path() {
        let mut active = ActiveStage::default();
        let dpdfnet2 = mic_catalog::find_model(MicMode::VoiceIsolation, "dpdfnet2");
        active.take_swap(&swap(mic_catalog::find_enhancement("clearAuto"), 1.0), "test");
        active.run(&mut [0.0; FRAME], "test");
        active.take_swap(&swap(dpdfnet2, -1.0), "test");
        active.run(&mut [0.0; FRAME], "test");
        // The -1 stage was never heard: the next switch still holds the 1.0 stage.
        active.take_swap(&swap(dpdfnet2, 3.0), "test");
        let mut frame = [0.0; FRAME];
        active.run(&mut frame, "test");
        assert!(frame.iter().all(|&x| x == 1.0));
        active.clear();
        assert!(!active.is_active());
    }

    #[test]
    fn frame_timing_is_a_median() {
        assert!(time_frames(&mut Constant(0.0)) < Duration::from_millis(1));
        assert!(all_finite(&[0.0, 1.0]));
        assert!(!all_finite(&[0.0, f32::NAN]));
        assert!(!all_finite(&[f32::INFINITY]));
    }

    #[test]
    fn failure_codes() {
        assert_eq!(failure_code("ONNX model not found: C:\\x.onnx"), "M4");
        assert_eq!(failure_code("onnxruntime.dll could not be loaded"), "M0");
    }
}
