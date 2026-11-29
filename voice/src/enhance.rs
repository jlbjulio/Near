//! Voice enhancement blocks (EQ, leveller, de-esser, compressor, expander, gain) and the enhancement chains built
//! from them and from WebRTC AGC2.

use crate::denoiser::{Denoiser, FRAME_SIZE};
use crate::dsp::Biquad;
use crate::webrtc_apm::WebRtcApm;
use crate::{MicChain, MicStage};

/// Level conversions and envelope time constants shared by the enhancement blocks (48 kHz).
pub mod level {
    pub const SAMPLE_RATE: f32 = 48000.0;

    // dB of a power from its log2 (10 * log10(2)); log2 of a gain from its dB (log2(10) / 20).
    pub const POWER_DB_PER_LOG2: f32 = 3.01029996;
    pub const LOG2_PER_DB: f32 = 0.166096404;

    pub fn db_to_gain(db: f32) -> f32 {
        10f32.powf(db / 20.0)
    }

    /// Power (mean square) to dBFS, floored at -120 dBFS.
    pub fn power_to_db(power: f32) -> f32 {
        10.0 * (power + 1e-12).log10()
    }

    /// One-pole smoothing coefficient for a time constant in ms at 48 kHz per sample.
    pub fn coefficient(ms: f32) -> f32 {
        (-1.0 / (ms * 0.001 * SAMPLE_RATE)).exp()
    }
}

/// Feed-forward downward compressor: RMS detector (10 ms), soft knee, gain smoothed in dB with separate attack and
/// release. No look-ahead, no latency.
pub struct Compressor {
    threshold_db: f32,
    slope: f32,
    knee_db: f32,
    detect: f32,
    attack: f32,
    release: f32,
    // Detector power at the start of the knee; at or below it the target gain is 0 dB.
    knee_start_power: f32,
    power: f32,
    gain_db: f32,
}

impl Compressor {
    pub fn new(threshold_db: f32, ratio: f32, knee_db: f32, attack_ms: f32, release_ms: f32) -> Self {
        Self {
            threshold_db,
            slope: 1.0 - 1.0 / ratio,
            knee_db,
            detect: level::coefficient(10.0),
            attack: level::coefficient(attack_ms),
            release: level::coefficient(release_ms),
            knee_start_power: 10f32.powf((threshold_db - knee_db / 2.0) / 10.0),
            power: 0.0,
            gain_db: 0.0,
        }
    }

    /// Compresses one sample.
    fn sample(&mut self, x: f32) -> f32 {
        self.power = x * x + self.detect * (self.power - x * x);
        let target_db = if self.power <= self.knee_start_power {
            0.0
        } else {
            self.gain_for(level::POWER_DB_PER_LOG2 * (self.power + 1e-12).log2())
        };
        let coefficient = if target_db < self.gain_db { self.attack } else { self.release };
        self.gain_db = target_db + coefficient * (self.gain_db - target_db);
        x * (self.gain_db * level::LOG2_PER_DB).exp2()
    }

    fn gain_for(&self, level_db: f32) -> f32 {
        let over = level_db - self.threshold_db;
        if 2.0 * over <= -self.knee_db {
            return 0.0;
        }
        if 2.0 * over < self.knee_db {
            let x = over + self.knee_db / 2.0;
            return -self.slope * x * x / (2.0 * self.knee_db);
        }
        -self.slope * over
    }
}

impl MicStage for Compressor {
    fn process(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            *s = self.sample(*s);
        }
    }
}

/// Split-band de-esser: the side chain is the 5-9 kHz band (high-pass + low-pass), followed by a peak envelope
/// (1 ms attack, 50 ms release); above the threshold the part of the signal above the 5 kHz split
/// (signal - low-pass 5 kHz, so the bands always sum back to the input) is turned down by (1 - 1/ratio) dB per dB,
/// at most the max reduction. Everything below 5 kHz is untouched. IIR, no latency.
pub struct DeEsser {
    split: Biquad,
    side_high_pass: Biquad,
    side_low_pass: Biquad,
    low: [f32; FRAME_SIZE],
    side: [f32; FRAME_SIZE],
    threshold_db: f32,
    // Envelope (amplitude) at the threshold; at or below it nothing is reduced.
    threshold_lin: f32,
    slope: f32,
    max_reduction_db: f32,
    attack: f32,
    release: f32,
    envelope: f32,
}

impl DeEsser {
    /// Defaults: ratio 4, max reduction 6 dB.
    pub fn new(threshold_db: f32, ratio: f32, max_reduction_db: f32) -> Self {
        Self {
            split: Biquad::low_pass(level::SAMPLE_RATE, 5000.0, 0.7071),
            side_high_pass: Biquad::high_pass(level::SAMPLE_RATE, 5000.0, 0.7071),
            side_low_pass: Biquad::low_pass(level::SAMPLE_RATE, 9000.0, 0.7071),
            low: [0.0; FRAME_SIZE],
            side: [0.0; FRAME_SIZE],
            threshold_db,
            threshold_lin: level::db_to_gain(threshold_db),
            slope: 1.0 - 1.0 / ratio,
            max_reduction_db,
            attack: level::coefficient(1.0),
            release: level::coefficient(50.0),
            envelope: 0.0,
        }
    }
}

impl MicStage for DeEsser {
    fn process(&mut self, frame: &mut [f32]) {
        let n = frame.len();
        let low = &mut self.low[..n];
        let side = &mut self.side[..n];
        low.copy_from_slice(frame);
        self.split.process(low);
        side.copy_from_slice(frame);
        self.side_high_pass.process(side);
        self.side_low_pass.process(side);
        for i in 0..n {
            let magnitude = side[i].abs();
            let c = if magnitude > self.envelope { self.attack } else { self.release };
            self.envelope = magnitude + c * (self.envelope - magnitude);
            if self.envelope <= self.threshold_lin {
                continue;
            }
            let over_db = level::POWER_DB_PER_LOG2 * (self.envelope * self.envelope + 1e-12).log2() - self.threshold_db;
            if over_db > 0.0 {
                let gain = (-(over_db * self.slope).min(self.max_reduction_db) * level::LOG2_PER_DB).exp2();
                frame[i] = low[i] + (frame[i] - low[i]) * gain;
            }
        }
    }
}

/// Static EQ: a cascade of biquads (high-pass, shelves, peaks) applied in order. IIR, no latency.
pub struct Equalizer(pub Vec<Biquad>);

impl MicStage for Equalizer {
    fn process(&mut self, frame: &mut [f32]) {
        for filter in &mut self.0 {
            filter.process(frame);
        }
    }
}

/// Downward expander (noise floor guard): an RMS detector (10 ms) feeds an envelope in dB with instant attack, a hold
/// and a release at a fixed dB/s rate; below the threshold the signal is pushed down by (ratio - 1) dB per dB, never
/// more than the floor. Speech above the threshold passes untouched; the hiss between words sinks by up to the floor
/// depth. No latency.
pub struct Expander {
    threshold_db: f32,
    ratio_minus_one: f32,
    floor_db: f32,
    hold_samples: i32,
    release_db_per_sample: f32,
    detect: f32,
    power: f32,
    envelope_db: f32,
    // Detector power (+ floor) the envelope was last set from; the envelope stays at its dB while holding.
    envelope_power: f32,
    hold: i32,
}

impl Expander {
    /// Defaults: ratio 2, floor -15 dB, hold 100 ms, release 100 dB/s.
    pub fn new(threshold_db: f32, ratio: f32, floor_db: f32, hold_ms: f32, release_db_per_second: f32) -> Self {
        Self {
            threshold_db,
            ratio_minus_one: ratio - 1.0,
            floor_db,
            hold_samples: (hold_ms * level::SAMPLE_RATE / 1000.0) as i32,
            release_db_per_sample: release_db_per_second / level::SAMPLE_RATE,
            detect: level::coefficient(10.0),
            power: 0.0,
            envelope_db: -120.0,
            envelope_power: 0.0,
            hold: 0,
        }
    }
}

impl MicStage for Expander {
    fn process(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            let x = *s;
            self.power = x * x + self.detect * (self.power - x * x);
            let power = self.power + 1e-12;
            if self.hold > 0 && power < self.envelope_power {
                // Holding below the envelope: the level in dB is not needed.
                self.hold -= 1;
            } else {
                // Holding at or above the envelope power means the level in dB is at or above the envelope (attack).
                let level_db = level::POWER_DB_PER_LOG2 * power.log2();
                if level_db >= self.envelope_db {
                    self.envelope_db = level_db;
                    self.envelope_power = power;
                    self.hold = self.hold_samples;
                } else {
                    self.envelope_db = level_db.max(self.envelope_db - self.release_db_per_sample);
                }
            }
            let under_db = self.envelope_db - self.threshold_db;
            if under_db < 0.0 {
                *s = x * ((under_db * self.ratio_minus_one).max(self.floor_db) * level::LOG2_PER_DB).exp2();
            }
        }
    }
}

/// Fixed make-up gain: brings a variant's typical speech back to the loudness of enhancement Off.
pub struct Gain(f32);

impl Gain {
    pub fn new(db: f32) -> Self {
        Self(level::db_to_gain(db))
    }
}

impl MicStage for Gain {
    fn process(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            *s *= self.0;
        }
    }
}

const RN_NOISE_SCALE: f32 = 32768.0;
const INITIAL_GAIN_DB: f32 = 0.0;
const MIN_GAIN_DB: f32 = -24.0;
const SPEECH_THRESHOLD: f32 = 0.90; // voice probability from which a frame counts as speech
const NOISE_THRESHOLD: f32 = 0.20;
const SPEECH_ALPHA: f32 = 0.02; // per voiced frame: ~0.5 s
const INITIAL_NOISE_DB: f32 = -60.0;
const NOISE_RISE_DB_PER_FRAME: f32 = 5.0 / 100.0;
const NOISE_FALL_ALPHA: f32 = 0.5;
const MAX_UP_DB_PER_FRAME: f32 = 6.0 / 100.0;
const MAX_DOWN_DB_PER_FRAME: f32 = 20.0 / 100.0;

/// Automatic speech leveller in the style of WebRTC AGC2 adaptive digital (own code): an RNNoise voice probability per
/// frame keys a speech level estimate (RMS of voiced frames, ~0.5 s average) and a noise floor estimate (frames with
/// almost no voice: falls fast, rises at most 5 dB/s so keyboard clicks between words do not lift it; starts at
/// -60 dBFS). Gain = target - speech level, limited to [-24 dB, max gain] and capped so the noise floor never comes
/// out above the noise ceiling (AGC2 max_output_noise_level_dbfs). The gain moves at most 6 dB/s up (AGC2
/// max_gain_change_db_per_second) and 20 dB/s down, ramped per sample across the frame. Runs after the pipeline's
/// fixed x4 (like every enhancement; the mode model runs before it), starts at 0 dB and sets the final speech level
/// itself; the gain range is relative to that x4 signal. The audio does not pass through RNNoise: no latency. Creation fails when rnnoise.dll is missing.
/// One caller at a time.
pub struct Leveller {
    vad: Denoiser,
    target_db: f32,
    max_gain_db: f32,
    noise_ceiling_db: f32,
    speech_power: f32,
    noise_db: f32,
    gain_db: f32,
    input: [f32; FRAME_SIZE],
    unused: [f32; FRAME_SIZE],
}

impl Leveller {
    /// `target_db`: speech RMS level to reach, dBFS. `max_gain_db`: largest gain on top of the x4, dB (AGC2
    /// max_gain_db 30 at x1 = 18 after x4; default 18). `noise_ceiling_db`: highest output noise floor, dBFS (AGC2
    /// max_output_noise_level_dbfs; default -50).
    pub fn new(target_db: f32, max_gain_db: f32, noise_ceiling_db: f32) -> Result<Self, String> {
        Ok(Self {
            vad: Denoiser::new()?,
            target_db,
            max_gain_db,
            noise_ceiling_db,
            // Start as if the speech level were already measured at the level that gives the initial gain.
            speech_power: 10f32.powf((target_db - INITIAL_GAIN_DB) / 10.0),
            noise_db: INITIAL_NOISE_DB,
            gain_db: INITIAL_GAIN_DB,
            input: [0.0; FRAME_SIZE],
            unused: [0.0; FRAME_SIZE],
        })
    }
}

impl MicStage for Leveller {
    fn process(&mut self, frame: &mut [f32]) {
        let frame: &mut [f32; FRAME_SIZE] = frame.try_into().expect("Leveller takes 480-sample frames");
        let mut power = 0f32;
        for (x, input) in frame.iter().zip(self.input.iter_mut()) {
            power += x * x;
            *input = x * RN_NOISE_SCALE;
        }
        power /= FRAME_SIZE as f32;
        let voice = self.vad.process(&mut self.unused, &self.input);
        if voice >= SPEECH_THRESHOLD {
            self.speech_power += SPEECH_ALPHA * (power - self.speech_power);
        } else if voice < NOISE_THRESHOLD {
            let frame_db = level::power_to_db(power);
            self.noise_db = if frame_db < self.noise_db {
                self.noise_db + NOISE_FALL_ALPHA * (frame_db - self.noise_db)
            } else {
                frame_db.min(self.noise_db + NOISE_RISE_DB_PER_FRAME)
            };
        }
        let mut target_gain_db =
            (self.target_db - level::power_to_db(self.speech_power)).clamp(MIN_GAIN_DB, self.max_gain_db);
        target_gain_db = target_gain_db.min(self.noise_ceiling_db - self.noise_db);
        let start_gain = level::db_to_gain(self.gain_db);
        self.gain_db += (target_gain_db - self.gain_db).clamp(-MAX_DOWN_DB_PER_FRAME, MAX_UP_DB_PER_FRAME);
        let step = (level::db_to_gain(self.gain_db) - start_gain) / FRAME_SIZE as f32;
        for (i, s) in frame.iter_mut().enumerate() {
            *s *= start_gain + step * (i + 1) as f32;
        }
    }
}

fn hp(hz: f32) -> Biquad {
    Biquad::high_pass(level::SAMPLE_RATE, hz, 0.7071)
}

fn peak(hz: f32, q: f32, gain_db: f32) -> Biquad {
    Biquad::peaking(level::SAMPLE_RATE, hz, q, gain_db)
}

fn high_shelf(hz: f32, gain_db: f32) -> Biquad {
    Biquad::high_shelf(level::SAMPLE_RATE, hz, 0.7071, gain_db)
}

// Voice enhancements: fixed chains, run on the x4 signal (the pipeline applies x4 after the mode's model, which sees
// the x1 signal). Thresholds are tuned
// for the measured AirPods speech level (about -36 dBFS RMS at x1, so about -24 dBFS after x4). Every chain is loudness
// matched to enhancement Off at that level: chains without leveller end in a fixed make-up gain; chains with leveller
// level speech to the loudness of Off and end in a make-up gain for the compression after the leveller. All blocks
// are IIR or envelope based: no latency.

/// Without leveller.
pub fn clean_eq() -> MicChain {
    MicChain(vec![
        Box::new(Equalizer(vec![hp(80.0), peak(275.0, 1.0, -3.0), peak(3500.0, 0.9, 2.5)])),
        Box::new(Gain::new(0.5)),
    ])
}

/// With leveller: the target puts speech at the loudness of Off; a trailing make-up gain restores what the compressor
/// after it takes off (raising the target instead would only push the compressor harder).
pub fn apple_inspired() -> Result<MicChain, String> {
    Ok(MicChain(vec![
        Box::new(Equalizer(vec![hp(90.0), peak(300.0, 1.0, -2.0), peak(3000.0, 0.7, 2.0), high_shelf(10000.0, 1.5)])),
        Box::new(Leveller::new(-23.6, 18.0, -50.0)?),
        Box::new(DeEsser::new(-42.0, 4.0, 6.0)),
        Box::new(Compressor::new(-28.0, 2.5, 8.0, 5.0, 150.0)),
        Box::new(Expander::new(-48.0, 2.0, -10.0, 100.0, 100.0)),
        Box::new(Gain::new(3.9)),
    ]))
}

// WebRTC AGC2 enhancements: they run after the mode's model on the x4 signal and are loudness matched to enhancement
// Off at the measured AirPods speech level (about -24 dBFS RMS after x4) through their target (headroom). AGC2's
// adaptive gain never goes below 0 dB, so two families: on the x4 signal (raises only speech quieter than Off, starts
// at 0 dB) and full range (the x4 undone first, as AGC2 would see the raw microphone: raises and lowers, starts at the
// WebRTC default 15 dB). No latency.

/// On the x4 signal: a booster for quiet speech, Off-level speech passes at 0 dB.
pub fn agc2_clean_eq() -> Result<MicChain, String> {
    Ok(MicChain(vec![Box::new(clean_eq()), Box::new(WebRtcApm::agc2(8.0, 0.0)?)]))
}

/// Full range: input back at the x1 level, AGC2 sets the final level.
pub fn agc2_full_clean_eq() -> Result<MicChain, String> {
    Ok(MicChain(vec![Box::new(Gain::new(-12.04)), Box::new(clean_eq()), Box::new(WebRtcApm::agc2(6.8, 15.0)?)]))
}
