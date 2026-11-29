//! Jitter buffer for the Near mic's virtual USB device. The AirPods send 30 ms of audio per packet, unevenly; every
//! block pushed carries its position on the AirPods' clock. Playout runs a measured delay behind that clock (covering
//! the latest arrival of the last 10 s), holds it by playing up to 0.5 % faster or slower, and conceals only audio that
//! has not arrived when it is due.
use std::{
    collections::VecDeque,
    sync::{Mutex, OnceLock},
    time::Instant,
};

use crate::{engine::lock, log};

const RATE: i32 = 48000;
const RING_SIZE: usize = 1 << 15; // ~680 ms
const RING_MASK: i64 = RING_SIZE as i64 - 1;
// Arrivals the delay is sized from: one late burst keeps the delay up this long, then it eases back.
const WINDOW_SECONDS: f64 = 10.0;
const MARGIN_SECONDS: f64 = 0.002;
const MAX_DELAY_SECONDS: f64 = 0.3;
// The first seconds of a stream use at least the last stream's spread, at most START_SPREAD_SECONDS (also the first
// stream's), until the window has seen enough arrivals.
const WARM_UP_SECONDS: f64 = 2.0;
const START_SPREAD_SECONDS: f64 = 0.04;
// The playhead this far from where it should be jumps there instead of being steered.
const RESYNC_SECONDS: f64 = 0.15;
// Steering corrects an error over about this long, never changing the rate by more than MAX_RATE_CHANGE.
const STEER_SECONDS: f64 = 2.0;
const MAX_RATE_CHANGE: f64 = 0.005;
// An arrival this far off the clock seen so far starts a new stream (the AirPods restarted their clock).
const CLOCK_JUMP_SECONDS: f64 = 1.0;
const SHORT_GAP: i32 = RATE * 40 / 1000; // a longer gap is the AirPods' silence, not a dropout
const FADE: i32 = 96; // 2 ms
const HISTORY_LENGTH: usize = 1440; // 30 ms
const PITCH_WINDOW: usize = 480; // 10 ms
const MIN_PERIOD: usize = (RATE / 400) as usize; // 400 Hz
const MAX_PERIOD: usize = (RATE / 66) as usize; // 66 Hz
const VOICED_CORRELATION: f64 = 0.5;
const CONCEAL_HOLD: i32 = RATE * 30 / 1000;
const CONCEAL_DECAY: i32 = RATE * 30 / 1000;
const SILENT_RMS: f32 = 33.0; // -60 dBFS
const PAST: usize = PITCH_WINDOW + MAX_PERIOD + FADE as usize;
const MINUTE_SAMPLES: i32 = RATE * 60;

/// Totals since the last reset.
#[derive(Clone, Copy, Default, Debug)]
pub struct JitterStats {
    pub received: i64,
    pub sent: i64,
    pub concealed: i64,
    pub dropouts: i64,
    pub trimmed: i64,
    pub delay_ms: i32,
}

fn now_seconds() -> f64 {
    // Only differences matter: seconds since the first use.
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn conceal_gain(concealed: i32) -> f32 {
    if concealed < CONCEAL_HOLD {
        1.0
    } else {
        (1.0 - ((concealed - CONCEAL_HOLD) as f32 / CONCEAL_DECAY as f32)).max(0.0)
    }
}

/// Smallest (`LARGEST` false) or largest value of the last WINDOW_SECONDS, in O(1) amortized per value.
#[derive(Default)]
struct WindowExtreme<const LARGEST: bool> {
    values: VecDeque<(f64, f64)>,
}

impl<const LARGEST: bool> WindowExtreme<LARGEST> {
    fn clear(&mut self) {
        self.values.clear();
    }

    // Only read once a value was added.
    fn value(&self) -> f64 {
        self.values.front().map_or(0.0, |v| v.1)
    }

    fn add(&mut self, time: f64, v: f64) {
        while self.values.back().is_some_and(|b| if LARGEST { b.1 <= v } else { b.1 >= v }) {
            self.values.pop_back();
        }
        self.values.push_back((time, v));
        while self.values.front().is_some_and(|f| f.0 < time - WINDOW_SECONDS) {
            self.values.pop_front();
        }
    }
}

struct State {
    // Samples by position on the AirPods' clock; a slot holds the position it was written for (-1: none).
    ring: Vec<i16>,
    slot: Vec<i64>,
    // Arrival clock offsets of the window: the earliest set the clock, the spread to the latest sets the delay.
    earliest: WindowExtreme<false>,
    latest: WindowExtreme<true>,
    anchored: bool,
    resync: bool, // anchored since the last pull
    anchored_at: f64,
    start_spread: f64,
    spread: f64, // the latest pull's, kept for the next stream's warm-up
    delay: f64,
    play: f64, // playhead, in positions on the AirPods' clock
    received: i64,
    sent: i64,
    missing: i64,
    dropouts: i64,
    late: i64,
    // Concealing since the playhead found nothing (or the stream start); gap counts up to SHORT_GAP.
    concealing: bool,
    gap: i32,
    blend: i32,
    history: Vec<f32>,
    period: Vec<f32>,
    pitch_scratch: Vec<f32>,
    history_pos: usize,
    period_length: usize,
    period_pos: usize,
    concealed: i32,
    minute_sent: i32,
    minute_dropouts: i32,
    minute_longest: i32,
    minute_late: i64,
}

/// The jitter buffer; one caller pushes and another pulls, each call under its lock.
pub struct Jitter {
    state: Mutex<State>,
}

impl Jitter {
    pub fn new() -> Self {
        let mut s = State {
            ring: vec![0; RING_SIZE],
            slot: vec![-1; RING_SIZE],
            earliest: WindowExtreme::default(),
            latest: WindowExtreme::default(),
            anchored: false,
            resync: false,
            anchored_at: 0.0,
            start_spread: START_SPREAD_SECONDS,
            spread: START_SPREAD_SECONDS,
            delay: 0.0,
            play: 0.0,
            received: 0,
            sent: 0,
            missing: 0,
            dropouts: 0,
            late: 0,
            concealing: true,
            gap: SHORT_GAP,
            blend: FADE,
            history: vec![0.0; HISTORY_LENGTH],
            period: vec![0.0; MAX_PERIOD],
            pitch_scratch: vec![0.0; PAST],
            history_pos: 0,
            period_length: 0,
            period_pos: 0,
            concealed: 0,
            minute_sent: 0,
            minute_dropouts: 0,
            minute_longest: 0,
            minute_late: 0,
        };
        s.clear();
        Self { state: Mutex::new(s) }
    }

    pub fn reset(&self) {
        let mut s = lock(&self.state);
        s.start_spread = s.spread.min(START_SPREAD_SECONDS);
        s.clear();
    }

    /// Queues mono 48 kHz samples whose first is at `pos` on the AirPods' clock.
    pub fn push(&self, pcm: &[i16], pos: i64) {
        let mut s = lock(&self.state);
        let now = now_seconds();
        // When the block's first sample was sent, on this PC's clock, plus a constant: only differences matter.
        let offset = now - (pos as f64 / RATE as f64);
        if s.anchored && (offset - s.earliest.value()).abs() > CLOCK_JUMP_SECONDS {
            s.earliest.clear();
            s.latest.clear();
            s.anchored = false;
        }
        if !s.anchored {
            // Until the next pull's resync the playhead sits at this block, so the block is kept.
            s.anchored = true;
            s.anchored_at = now;
            s.resync = true;
            s.play = pos as f64;
        }
        s.earliest.add(now, offset);
        s.latest.add(now, offset);
        for (k, &v) in pcm.iter().enumerate() {
            let p = pos + k as i64;
            if (p as f64) < s.play {
                s.late += 1;
                s.minute_late += 1;
                continue;
            }
            let at = (p & RING_MASK) as usize;
            s.ring[at] = v;
            s.slot[at] = p;
        }
        s.received += pcm.len() as i64;
    }

    /// Fills `out` with the samples due now (int16 scale), concealing what has not arrived.
    pub fn pull(&self, out: &mut [f32]) {
        let mut line = None;
        {
            let mut s = lock(&self.state);
            let count = out.len();
            let mut step = 1.0;
            if s.anchored {
                let now = now_seconds();
                // The spread, the samples one pull takes (all of them must have arrived) and a margin.
                s.spread = s.spread(now);
                s.delay = (s.spread + (count as f64 / RATE as f64) + MARGIN_SECONDS).min(MAX_DELAY_SECONDS);
                // Where the playhead should be: each sample plays its delay after the earliest arrivals' clock.
                let wanted = (now - s.earliest.value() - s.delay) * RATE as f64;
                let error = wanted - s.play;
                // A new clock always jumps: pulls before its first audio moved the playhead by an arbitrary amount.
                if s.resync || error.abs() > RESYNC_SECONDS * RATE as f64 {
                    s.play = wanted;
                    s.resync = false;
                } else {
                    step = 1.0 + (error / (STEER_SECONDS * RATE as f64)).clamp(-MAX_RATE_CHANGE, MAX_RATE_CHANGE);
                }
            }
            for o in out.iter_mut() {
                *o = if s.anchored {
                    s.next()
                } else {
                    let v = s.conceal();
                    s.remember(v)
                };
                s.play += step;
            }
            s.sent += count as i64;
            s.minute_sent += count as i32;
            if s.minute_sent >= MINUTE_SAMPLES {
                if s.minute_dropouts > 0 || s.minute_late > 0 {
                    line = Some(format!(
                        "last minute: {} dropouts concealed (longest {} ms), {:.0} ms arrived too late, delay {:.0} ms",
                        s.minute_dropouts,
                        s.minute_longest * 1000 / RATE,
                        s.minute_late as f64 * 1000.0 / RATE as f64,
                        s.delay * 1000.0
                    ));
                }
                s.minute_sent = 0;
                s.minute_dropouts = 0;
                s.minute_longest = 0;
                s.minute_late = 0;
            }
        }
        // Logged after the lock, on the pulling thread.
        if let Some(line) = line {
            log::info("mic", line);
        }
    }

    pub fn stats(&self) -> JitterStats {
        let s = lock(&self.state);
        JitterStats {
            received: s.received,
            sent: s.sent,
            concealed: s.missing,
            dropouts: s.dropouts,
            trimmed: s.late,
            delay_ms: (s.delay * 1000.0).round() as i32,
        }
    }
}

impl State {
    fn clear(&mut self) {
        self.slot.fill(-1);
        self.earliest.clear();
        self.latest.clear();
        self.anchored = false;
        self.resync = false;
        self.play = 0.0;
        self.delay = 0.0;
        self.received = 0;
        self.sent = 0;
        self.missing = 0;
        self.dropouts = 0;
        self.late = 0;
        self.concealing = true;
        self.gap = SHORT_GAP;
        self.blend = FADE;
        self.period_length = 0;
        self.history.fill(0.0);
        self.minute_sent = 0;
        self.minute_dropouts = 0;
        self.minute_longest = 0;
        self.minute_late = 0;
    }

    // Between the earliest and the latest arrivals of the window (the link's unevenness); never under the starting
    // spread while warming up.
    fn spread(&self, now: f64) -> f64 {
        let spread = self.latest.value() - self.earliest.value();
        if now - self.anchored_at < WARM_UP_SECONDS { spread.max(self.start_spread) } else { spread }
    }

    fn has(&self, p: i64) -> bool {
        p >= 0 && self.slot[(p & RING_MASK) as usize] == p
    }

    fn at(&self, p: i64) -> f32 {
        self.ring[(p & RING_MASK) as usize] as f32
    }

    // The sample at the playhead (cubic over its four neighbours, the edge sample standing in for one not received),
    // crossfaded out of the concealment after a gap; concealment while it has not arrived.
    fn next(&mut self) -> f32 {
        let i = self.play.floor() as i64;
        if self.has(i) && self.has(i + 1) {
            let t = (self.play - i as f64) as f32;
            let x1 = self.at(i);
            let x2 = self.at(i + 1);
            let x0 = if self.has(i - 1) { self.at(i - 1) } else { x1 };
            let x3 = if self.has(i + 2) { self.at(i + 2) } else { x2 };
            let k1 = 0.5 * (x2 - x0);
            let k2 = x0 - (2.5 * x1) + (2.0 * x2) - (0.5 * x3);
            let k3 = (0.5 * (x3 - x0)) + (1.5 * (x1 - x2));
            let mut v = (((k3 * t) + k2) * t + k1) * t + x1;
            if self.concealing {
                self.concealing = false;
                self.blend = 0;
                if self.gap > 0 && self.gap < SHORT_GAP {
                    self.dropouts += 1;
                    self.minute_dropouts += 1;
                    self.minute_longest = self.minute_longest.max(self.gap);
                }
            }
            if self.blend < FADE {
                self.blend += 1;
                let w = self.blend as f32 / (FADE as f32 + 1.0);
                v = (self.conceal() * (1.0 - w)) + (v * w);
            }
            // The cubic overshoots next to full-scale peaks; the virtual mic converts to int16.
            return self.remember(v.clamp(-32768.0, 32767.0));
        }
        if !self.concealing {
            self.concealing = true;
            self.gap = 0;
            self.begin_conceal();
        }
        self.gap = (self.gap + 1).min(SHORT_GAP);
        self.missing += 1;
        let v = self.conceal();
        self.remember(v)
    }

    fn remember(&mut self, v: f32) -> f32 {
        self.history[self.history_pos] = v;
        self.history_pos = (self.history_pos + 1) % HISTORY_LENGTH;
        v
    }

    // Loops the last pitch period sent (best normalised autocorrelation over 10 ms), or 15 ms when the sound is not
    // voiced; none for silence. The loop's end is crossfaded into the samples before its start, so it wraps seamlessly.
    fn begin_conceal(&mut self) {
        self.concealed = 0;
        self.period_pos = 0;
        self.period_length = 0;
        // Oldest first: the last PITCH_WINDOW + MAX_PERIOD + FADE samples sent.
        let first = self.history_pos + HISTORY_LENGTH - PAST;
        for k in 0..PAST {
            self.pitch_scratch[k] = self.history[(first + k) % HISTORY_LENGTH];
        }
        let past = &self.pitch_scratch;
        let recent = &past[PAST - PITCH_WINDOW..];
        let energy: f64 = recent.iter().map(|&r| (r * r) as f64).sum();
        if (energy / PITCH_WINDOW as f64).sqrt() < SILENT_RMS as f64 {
            return;
        }
        let mut best = MIN_PERIOD;
        let mut best_score = f64::MIN;
        for lag in MIN_PERIOD..=MAX_PERIOD {
            let lagged = &past[PAST - PITCH_WINDOW - lag..];
            let mut cross = 0.0;
            let mut power = 0.0;
            for n in 0..PITCH_WINDOW {
                cross += (recent[n] * lagged[n]) as f64;
                power += (lagged[n] * lagged[n]) as f64;
            }
            let score = if power > 0.0 { cross / (energy * power).sqrt() } else { 0.0 };
            if score > best_score {
                best_score = score;
                best = lag;
            }
        }
        if best_score < VOICED_CORRELATION {
            best = MAX_PERIOD;
        }
        self.period_length = best;
        self.period[..best].copy_from_slice(&past[PAST - best..]);
        let overlap = (best / 4).min(FADE as usize);
        let before = &past[PAST - best - overlap..];
        for (k, &b) in before[..overlap].iter().enumerate() {
            let w = (k + 1) as f32 / (overlap as f32 + 1.0);
            let i = best - overlap + k;
            self.period[i] = (self.period[i] * (1.0 - w)) + (b * w);
        }
    }

    fn conceal(&mut self) -> f32 {
        if self.period_length == 0 {
            return 0.0;
        }
        let gain = conceal_gain(self.concealed);
        if gain <= 0.0 {
            self.period_length = 0;
            return 0.0;
        }
        let v = self.period[self.period_pos] * gain;
        self.period_pos = (self.period_pos + 1) % self.period_length;
        self.concealed += 1;
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_received_samples_at_the_playhead() {
        let jitter = Jitter::new();
        let mut s = lock(&jitter.state);
        for p in 0..8i64 {
            s.ring[p as usize] = (p * 100) as i16;
            s.slot[p as usize] = p;
        }
        s.anchored = true;
        s.concealing = false;
        s.blend = FADE;
        s.play = 3.0;
        assert_eq!(s.next(), 300.0);
        // Halfway between two samples of a straight line: the cubic gives the midpoint.
        s.play = 3.5;
        assert_eq!(s.next(), 350.0);
        // Not received: concealment of silence.
        s.play = 20.0;
        assert_eq!(s.next(), 0.0);
        assert_eq!(s.missing, 1);
    }

    #[test]
    fn conceals_a_voiced_gap_with_its_pitch_period() {
        let jitter = Jitter::new();
        let mut s = lock(&jitter.state);
        // 200 Hz at 48 kHz: a 240-sample period.
        for n in 0..HISTORY_LENGTH {
            let v = 8000.0 * (2.0 * std::f32::consts::PI * n as f32 / 240.0).sin();
            s.remember(v);
        }
        s.begin_conceal();
        // A pure tone correlates fully at every whole number of periods; not the unvoiced 15 ms fallback.
        assert_eq!(s.period_length % 240, 0, "period {}", s.period_length);
        let peak = (0..240).map(|_| s.conceal().abs()).fold(0.0, f32::max);
        assert!(peak > 7000.0, "peak {peak}");
    }

    #[test]
    fn window_extremes_follow_the_last_ten_seconds() {
        let mut low = WindowExtreme::<false>::default();
        let mut high = WindowExtreme::<true>::default();
        for (t, v) in [(0.0, 5.0), (1.0, 3.0), (2.0, 7.0)] {
            low.add(t, v);
            high.add(t, v);
        }
        assert_eq!((low.value(), high.value()), (3.0, 7.0));
        low.add(11.5, 6.0);
        high.add(11.5, 6.0);
        // 3.0 (t = 1) has left the window; 7.0 (t = 2) has not.
        assert_eq!((low.value(), high.value()), (6.0, 7.0));
    }
}
