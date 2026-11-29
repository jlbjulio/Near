//! HD voice downlink of one voice link: what Windows plays to the attached pair (loopback, mono 48 kHz) encoded in the
//! link's codec and framing and sent as 0xF2 as it is captured, on its own audio thread. The uplink's decoded samples
//! (`advance_link`) are the link's clock: when the capture drifts a frame away from it, a frame is dropped or repeated.
//! Created and dropped on the mic thread.
use super::{
    ffmpeg::FfmpegEncoder,
    near_native::{self, Lc3Encoder, Loopback, NearNative},
    voice_decoder::{
        CODEC_CVSD, CODEC_LC3, CODEC_LC3_SPREAD, CODEC_MSBC, CVSD_RATE, LC3_FRAME_BYTES, LC3_FRAME_SAMPLES, LC3_FRAME_US,
        LC3_RATE, MSBC_FRAME_BYTES, MSBC_PACKET_BYTES, MSBC_RATE, OUTPUT_RATE, UNIT_HEADER,
    },
};
use crate::app_core::{aap_session::{AapSession, VoiceLink}, log, native, service_pipes};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const RATE: i32 = OUTPUT_RATE;
// Every codec takes 7.5 ms frames: one LC3 frame, one mSBC frame (120 samples at 16 kHz), 60 CVSD samples.
const FRAME_SAMPLES: usize = LC3_FRAME_SAMPLES;
const MSBC_FRAME_SAMPLES: usize = 120;
// Link interval slots are 0.625 ms.
const SAMPLES_PER_SLOT: usize = (RATE * 625 / 1_000_000) as usize;
const PCM_CAPACITY: usize = 4096;
const UNIT_CAPACITY: usize = 512;
// No audio for this long is a gap (Windows plays nothing there): the service's silence covers it and the next audio
// starts anew.
const READ_TIMEOUT_MS: u32 = 50;
const OPEN_RETRY_MS: u64 = 1000;
const REOPEN_MS: u64 = 100;
// Frames per 0xF2 message; writes in flight beyond which frames are dropped (the pipe is stuck).
const MAX_BATCH_FRAMES: usize = 3;
const MAX_PENDING_WRITES: usize = 4;
// Drift: the average of (sent - link samples) over a window against the first window's. A frame off drops or repeats
// one; more than RESYNC_SAMPLES is a jump (uplink lost or stalled), taken as the new reference.
const DRIFT_WINDOW_FRAMES: usize = 2 * RATE as usize / FRAME_SAMPLES;
const RESYNC_SAMPLES: f64 = (RATE * 80 / 1000) as f64;

const H2_SEQUENCE: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];

enum Codec {
    Lc3(Lc3Encoder),
    Msbc(FfmpegEncoder),
    Cvsd(FfmpegEncoder),
}

// Shared by the mic thread, the downlink thread and its writer.
struct Shared {
    stopping: AtomicBool,
    wake: (Mutex<bool>, Condvar),
    // Uplink samples decoded since the link came up (mic thread adds, downlink thread reads).
    link_samples: AtomicI64,
    pending_writes: AtomicUsize,
    failed_writes: AtomicI64,
}

impl Shared {
    // AutoResetEvent.WaitOne(timeout).
    fn wait(&self, ms: u64) {
        let (lock, wake) = &self.wake;
        let set = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut set, _) =
            wake.wait_timeout_while(set, Duration::from_millis(ms), |set| !*set).unwrap_or_else(|e| e.into_inner());
        *set = false;
    }
}

#[derive(Default)]
struct Stats {
    frames: i64,
    lead_in: i64,
    dropped: i64,
    repeated: i64,
    resyncs: i64,
    gaps: i64,
    stuck_dropped: i64,
    encode_errors: i64,
}

pub struct VoiceEncoder {
    codec: u16,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Stats>>,
}

impl VoiceEncoder {
    /// None for a codec Near cannot encode (its downlink stays the silent unit); Err when the native encoder cannot load.
    pub fn start(link: VoiceLink, session: Arc<AapSession>) -> Result<Option<VoiceEncoder>, String> {
        let codec = match link.codec {
            CODEC_LC3 | CODEC_LC3_SPREAD => Codec::Lc3(Lc3Encoder::new(LC3_FRAME_US, LC3_RATE, RATE)?),
            CODEC_MSBC => Codec::Msbc(FfmpegEncoder::new("sbc", &[("msbc", "1")], MSBC_RATE, MSBC_FRAME_SAMPLES)?),
            CODEC_CVSD => Codec::Cvsd(FfmpegEncoder::pcm(CVSD_RATE)?),
            _ => {
                log::info("voice", format!("codec {}: no encoder, the downlink stays silent", link.codec));
                return Ok(None);
            }
        };
        let api = near_native::api()?;
        let shared = Arc::new(Shared {
            stopping: AtomicBool::new(false),
            wake: (Mutex::new(false), Condvar::new()),
            link_samples: AtomicI64::new(0),
            pending_writes: AtomicUsize::new(0),
            failed_writes: AtomicI64::new(0),
        });
        let (writes, queue) = mpsc::channel::<Vec<u8>>();
        let writer_shared = shared.clone();
        let writer_session = session.clone();
        // The writes in flight, one at a time like the session's write gate; ends when the downlink thread does.
        thread::Builder::new()
            .name("voice downlink writer".into())
            .spawn(move || {
                for data in queue {
                    if !writer_session.write_voice(service_pipes::VOICE_DOWNLINK, &data) {
                        writer_shared.failed_writes.fetch_add(1, Ordering::SeqCst);
                    }
                    writer_shared.pending_writes.fetch_sub(1, Ordering::SeqCst);
                }
            })
            .map_err(|e| e.to_string())?;
        let mut downlink = Downlink {
            link,
            session,
            api,
            codec,
            shared: shared.clone(),
            writes,
            capture: None,
            period: 0,
            open_error: 0,
            pcm: vec![0.0; PCM_CAPACITY],
            fill: 0,
            unit: [0; UNIT_CAPACITY],
            batch: vec![0; MAX_BATCH_FRAMES * UNIT_CAPACITY],
            batch_bytes: 0,
            batch_frames: 0,
            sequence: 0,
            anchored: false,
            anchor_link: 0,
            sent: 0,
            drift: Drift::default(),
            drop_next: false,
            repeat_next: false,
            stats: Stats::default(),
        };
        let thread = thread::Builder::new()
            .name("voice downlink".into())
            .spawn(move || {
                downlink.run();
                downlink.stats
            })
            .map_err(|e| e.to_string())?;
        Ok(Some(VoiceEncoder { codec: link.codec, shared, thread: Some(thread) }))
    }

    /// Mic thread: `samples` uplink samples (48 kHz) were decoded or concealed.
    pub fn advance_link(&self, samples: usize) {
        self.shared.link_samples.fetch_add(samples as i64, Ordering::SeqCst);
    }
}

impl Drop for VoiceEncoder {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        *self.shared.wake.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.shared.wake.1.notify_all();
        let s = self.thread.take().and_then(|t| t.join().ok()).unwrap_or_default();
        log::info(
            "voice",
            format!(
                "codec {} downlink ended: {} frames sent ({} silent lead-in), {} dropped and {} repeated for drift, {} resyncs, {} capture gaps, {} not written (pipe stuck or session closed), {} writes failed, {} encode errors",
                self.codec,
                s.frames - s.stuck_dropped,
                s.lead_in,
                s.dropped,
                s.repeated,
                s.resyncs,
                s.gaps,
                s.stuck_dropped,
                self.shared.failed_writes.load(Ordering::SeqCst),
                s.encode_errors
            ),
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DriftAction {
    None,
    Drop,
    Repeat,
    Resync,
}

// Window averages smooth out the uplink's and capture's arrival in bursts.
#[derive(Default)]
struct Drift {
    window_sum: f64,
    window_frames: usize,
    reference: Option<f64>,
}

impl Drift {
    // `offset`: samples sent minus link samples since the anchor, after one frame.
    fn track(&mut self, offset: i64) -> DriftAction {
        self.window_sum += offset as f64;
        self.window_frames += 1;
        if self.window_frames < DRIFT_WINDOW_FRAMES {
            return DriftAction::None;
        }
        let average = self.window_sum / self.window_frames as f64;
        self.window_sum = 0.0;
        self.window_frames = 0;
        let Some(reference) = self.reference else {
            self.reference = Some(average);
            return DriftAction::None;
        };
        let drift = average - reference;
        if drift.abs() > RESYNC_SAMPLES {
            self.reference = Some(average);
            DriftAction::Resync
        } else if drift > FRAME_SAMPLES as f64 {
            DriftAction::Drop
        } else if drift < -(FRAME_SAMPLES as f64) {
            DriftAction::Repeat
        } else {
            DriftAction::None
        }
    }
}

// The downlink thread's state.
struct Downlink {
    link: VoiceLink,
    session: Arc<AapSession>,
    api: &'static NearNative,
    codec: Codec,
    shared: Arc<Shared>,
    writes: mpsc::Sender<Vec<u8>>,
    capture: Option<Loopback>,
    period: usize,
    open_error: i32,
    pcm: Vec<f32>,
    fill: usize,
    unit: [u8; UNIT_CAPACITY],
    batch: Vec<u8>,
    batch_bytes: usize,
    batch_frames: usize,
    sequence: u8,
    // Since the last start (first audio, or audio after a gap): link samples then, samples sent since, drift window.
    anchored: bool,
    anchor_link: i64,
    sent: i64,
    drift: Drift,
    drop_next: bool,
    repeat_next: bool,
    stats: Stats,
}

impl Downlink {
    fn run(&mut self) {
        native::make_audio_thread();
        if let Err(e) = near_voice::set_ftz_daz() {
            log::warn("voice", format!("FTZ/DAZ not set: {e}"));
        }
        while !self.shared.stopping.load(Ordering::SeqCst) {
            if self.capture.is_none() && !self.open() {
                self.shared.wait(OPEN_RETRY_MS);
                continue;
            }
            let fill = self.fill;
            let read = self.capture.as_mut().map_or(-1, |c| c.read(&mut self.pcm[fill..], READ_TIMEOUT_MS));
            if read < 0 {
                log::warn("voice", format!("downlink capture failed: 0x{read:08X}, reopening"));
                self.capture = None;
                self.restart();
                self.shared.wait(REOPEN_MS);
                continue;
            }
            if read == 0 {
                if self.anchored {
                    self.stats.gaps += 1;
                    self.restart();
                }
                continue;
            }
            self.fill += read as usize;
            let mut offset = 0;
            while self.fill - offset >= FRAME_SAMPLES {
                let mut frame = [0.0f32; FRAME_SAMPLES];
                frame.copy_from_slice(&self.pcm[offset..offset + FRAME_SAMPLES]);
                self.frame(&mut frame);
                offset += FRAME_SAMPLES;
            }
            self.pcm.copy_within(offset..self.fill, 0);
            self.fill -= offset;
            self.flush();
        }
        self.capture = None;
    }

    fn open(&mut self) -> bool {
        match Loopback::open(self.api, self.session.address()) {
            Err(hr) => {
                if hr != self.open_error {
                    self.open_error = hr;
                    log::warn("voice", format!("downlink capture not opened: 0x{hr:08X}, retrying every {OPEN_RETRY_MS} ms"));
                }
                false
            }
            Ok((capture, period)) => {
                self.open_error = 0;
                self.capture = Some(capture);
                self.period = period as usize;
                log::info("voice", format!("downlink capture opened: {period} samples per packet"));
                true
            }
        }
    }

    // A gap or a reopen: the partial frame is dropped and the next audio starts anew.
    fn restart(&mut self) {
        self.anchored = false;
        self.fill = 0;
    }

    fn frame(&mut self, frame: &mut [f32]) {
        if !self.anchored {
            self.anchor();
        }
        if self.drop_next {
            self.drop_next = false;
            self.stats.dropped += 1;
        } else {
            for sample in frame.iter_mut() {
                *sample = sample.clamp(-1.0, 1.0);
            }
            self.encode(frame);
            if self.repeat_next {
                self.repeat_next = false;
                self.stats.repeated += 1;
                self.encode(frame);
            }
        }
        let offset = self.sent - (self.shared.link_samples.load(Ordering::SeqCst) - self.anchor_link);
        match self.drift.track(offset) {
            DriftAction::None => {}
            DriftAction::Drop => self.drop_next = true,
            DriftAction::Repeat => self.repeat_next = true,
            DriftAction::Resync => self.stats.resyncs += 1,
        }
    }

    // The service's queue ran dry meanwhile: silence goes first, enough to cover a link interval plus a capture packet,
    // so the packets' arrival pattern does not run it dry again.
    fn anchor(&mut self) {
        self.anchored = true;
        self.anchor_link = self.shared.link_samples.load(Ordering::SeqCst);
        self.sent = 0;
        self.drift = Drift::default();
        self.drop_next = false;
        self.repeat_next = false;
        let lead_in = lead_in_frames(self.link.interval, self.period);
        for _ in 0..lead_in {
            self.encode(&[0.0; FRAME_SAMPLES]);
            self.stats.lead_in += 1;
        }
    }

    // One frame into the batch in the link's framing; the service rewrites the sequence bytes.
    fn encode(&mut self, frame: &[f32]) {
        let length = match &mut self.codec {
            Codec::Lc3(encoder) => {
                self.unit[0] = self.sequence;
                self.sequence = self.sequence.wrapping_add(1);
                self.unit[1] = LC3_FRAME_BYTES as u8;
                if encoder.encode(frame, &mut self.unit[UNIT_HEADER..UNIT_HEADER + LC3_FRAME_BYTES]) == 0 {
                    (UNIT_HEADER + LC3_FRAME_BYTES) as i32
                } else {
                    -1
                }
            }
            Codec::Msbc(encoder) => encode_msbc(encoder, frame, &mut self.unit, &mut self.sequence),
            Codec::Cvsd(encoder) => {
                if encoder.push(frame) {
                    encoder.next(&mut self.unit)
                } else {
                    -1
                }
            }
        };
        if length < 0 {
            self.stats.encode_errors += 1;
            return;
        }
        let length = length as usize;
        if self.batch_bytes + length > self.batch.len() {
            self.flush();
        }
        self.batch[self.batch_bytes..self.batch_bytes + length].copy_from_slice(&self.unit[..length]);
        self.batch_bytes += length;
        self.batch_frames += 1;
        self.sent += FRAME_SAMPLES as i64;
        self.stats.frames += 1;
        if self.batch_frames >= MAX_BATCH_FRAMES {
            self.flush();
        }
    }

    // Sends the batch as one 0xF2 message. Frames that cannot be written (session closed, pipe stuck) are not counted
    // as sent, so the drift reference stays right.
    fn flush(&mut self) {
        if self.batch_frames == 0 {
            return;
        }
        let frames = self.batch_frames as i64;
        let length = self.batch_bytes;
        self.batch_bytes = 0;
        self.batch_frames = 0;
        if length == 0 {
            return;
        }
        if self.session.is_completed() || self.shared.pending_writes.load(Ordering::SeqCst) >= MAX_PENDING_WRITES {
            self.stats.stuck_dropped += frames;
            self.sent -= frames * FRAME_SAMPLES as i64;
            return;
        }
        self.shared.pending_writes.fetch_add(1, Ordering::SeqCst);
        if self.writes.send(self.batch[..length].to_vec()).is_err() {
            self.shared.pending_writes.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn lead_in_frames(interval: u8, period: usize) -> usize {
    (interval as usize * SAMPLES_PER_SLOT + period).div_ceil(FRAME_SAMPLES)
}

// 0, 1 or (resampler timing) 2 packets of H2 header + 57-byte frame + pad byte.
fn encode_msbc(encoder: &mut FfmpegEncoder, frame: &[f32], unit: &mut [u8], sequence: &mut u8) -> i32 {
    if !encoder.push(frame) {
        return -1;
    }
    let mut length = 0;
    while length + MSBC_PACKET_BYTES <= unit.len() {
        let encoded = encoder.next(&mut unit[length + UNIT_HEADER..length + UNIT_HEADER + MSBC_FRAME_BYTES]);
        if encoded == 0 {
            break;
        }
        if encoded != MSBC_FRAME_BYTES as i32 {
            return -1;
        }
        unit[length] = 0x01;
        unit[length + 1] = H2_SEQUENCE[(*sequence & 3) as usize];
        *sequence = sequence.wrapping_add(1);
        unit[length + MSBC_PACKET_BYTES - 1] = 0;
        length += MSBC_PACKET_BYTES;
    }
    length as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lead_in_covers_interval_and_capture_packet() {
        // 12 slots = 360 samples, plus a 480-sample packet: 840 -> 3 frames of 360.
        assert_eq!(lead_in_frames(12, 480), 3);
        assert_eq!(lead_in_frames(12, 0), 1);
        assert_eq!(lead_in_frames(0, 0), 0);
    }

    fn window(drift: &mut Drift, offset: i64) -> DriftAction {
        let mut action = DriftAction::None;
        for _ in 0..DRIFT_WINDOW_FRAMES {
            action = drift.track(offset);
        }
        action
    }

    #[test]
    fn drift_drops_repeats_and_resyncs_against_the_first_window() {
        let mut drift = Drift::default();
        assert_eq!(window(&mut drift, 1000), DriftAction::None);
        assert_eq!(window(&mut drift, 1000 + 300), DriftAction::None);
        assert_eq!(window(&mut drift, 1000 + 361), DriftAction::Drop);
        assert_eq!(window(&mut drift, 1000 - 361), DriftAction::Repeat);
        assert_eq!(window(&mut drift, 1000 + 4000), DriftAction::Resync);
        // The jump is the new reference.
        assert_eq!(window(&mut drift, 1000 + 4000), DriftAction::None);
    }
}
