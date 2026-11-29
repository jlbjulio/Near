//! Runs a 16 kHz model on the low band of the 48 kHz stream.

use crate::denoiser::FRAME_SIZE;
use crate::dsp::resampler::FACTOR;
use crate::dsp::{Biquad, Downsampler48To16, Upsampler16To48};

/// What a 16 kHz model stage does with the 8-24 kHz band it cannot see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HighBand {
    /// Scaled by the model's own gain in the 4-8 kHz band (enhanced / noisy energy, per 10 ms frame).
    GainTransfer,
    /// Passed through unchanged (delayed to stay aligned).
    Pass,
}

pub const BLOCK: usize = FRAME_SIZE / FACTOR;

const ROUND_TRIP: usize = Downsampler48To16::LATENCY_SAMPLES * FACTOR + Upsampler16To48::LATENCY_SAMPLES;
const BAND_FLOOR: f32 = 1e-10;

/// `split` turns a 480-sample frame into 160 samples at 16 kHz (`Downsampler48To16`) and keeps the rest (input minus
/// the 16 kHz round trip, so low + high = input exactly); the model processes those 160 samples with a fixed delay of
/// model_latency samples; `merge` upsamples the result and adds the high band, delayed to match and handled per
/// `HighBand`. Total delay = 270 + 3 x model_latency at 48 kHz. No allocation per call; one caller at a time.
pub struct BandSplit16k {
    mode: HighBand,
    down: Downsampler48To16,
    up_enhanced: Upsampler16To48,
    up_noisy: Upsampler16To48,
    noisy_band: Biquad,
    enhanced_band: Biquad,
    input_delay: Vec<f32>,
    high_delay: Vec<f32>,
    noisy_delay: Vec<f32>,
    high: [f32; FRAME_SIZE],
    low_up: [f32; FRAME_SIZE],
    scratch: [f32; BLOCK],
    gain: f32,
    noisy_energy: f32,
}

impl BandSplit16k {
    /// `model_latency`: delay of the 16 kHz model path in 16 kHz samples (including its own buffering).
    pub fn new(model_latency: usize, mode: HighBand) -> Self {
        Self {
            mode,
            down: Downsampler48To16::new(),
            up_enhanced: Upsampler16To48::new(),
            up_noisy: Upsampler16To48::new(),
            noisy_band: Biquad::high_pass(16000.0, 4000.0, 0.707),
            enhanced_band: Biquad::high_pass(16000.0, 4000.0, 0.707),
            input_delay: vec![0.0; ROUND_TRIP + FRAME_SIZE],
            high_delay: vec![0.0; FACTOR * model_latency + FRAME_SIZE],
            noisy_delay: vec![0.0; model_latency + BLOCK],
            high: [0.0; FRAME_SIZE],
            low_up: [0.0; FRAME_SIZE],
            scratch: [0.0; BLOCK],
            gain: 1.0,
            noisy_energy: 0.0,
        }
    }

    /// Takes a 480-sample 48 kHz frame, writes its 160-sample 16 kHz low band for the model.
    pub fn split(&mut self, frame_48k: &[f32], low_16k: &mut [f32]) {
        self.down.process(frame_48k, low_16k);
        // High band = input delayed by the round trip minus the round trip itself.
        self.up_noisy.process(low_16k, &mut self.low_up);
        delay(&mut self.input_delay, frame_48k, &mut self.high);
        for (h, l) in self.high.iter_mut().zip(&self.low_up) {
            *h -= l;
        }
        delay_in_place(&mut self.high_delay, &mut self.high);
        if self.mode == HighBand::GainTransfer {
            // Noisy 4-8 kHz energy of the block the model returns now (model_latency samples ago).
            delay(&mut self.noisy_delay, low_16k, &mut self.scratch);
            self.noisy_band.process(&mut self.scratch);
            self.noisy_energy = sum_squares(&self.scratch);
        }
    }

    /// Takes the model's 160-sample output (the low band, delayed by model_latency) and writes the 48 kHz frame.
    pub fn merge(&mut self, enhanced_16k: &[f32], frame_48k: &mut [f32]) {
        self.up_enhanced.process(enhanced_16k, frame_48k);
        let mut target = 1.0;
        if self.mode == HighBand::GainTransfer {
            self.scratch.copy_from_slice(enhanced_16k);
            self.enhanced_band.process(&mut self.scratch);
            let enhanced = sum_squares(&self.scratch);
            target = f32::min(1.0, ((enhanced + BAND_FLOOR) / (self.noisy_energy + BAND_FLOOR)).sqrt());
        }
        // Linear gain ramp across the frame avoids steps between frames.
        let step = (target - self.gain) / FRAME_SIZE as f32;
        for (out, h) in frame_48k.iter_mut().zip(&self.high) {
            self.gain += step;
            *out += self.gain * h;
        }
        self.gain = target;
    }
}

fn sum_squares(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |sum, v| sum + v * v)
}

/// Delay line: line holds (delay + block) samples.
fn delay(line: &mut [f32], input: &[f32], output: &mut [f32]) {
    let delay = line.len() - input.len();
    line[delay..].copy_from_slice(input);
    output.copy_from_slice(&line[..output.len()]);
    line.copy_within(output.len()..output.len() + delay, 0);
}

/// `delay` with the output written over the input.
fn delay_in_place(line: &mut [f32], io: &mut [f32]) {
    let delay = line.len() - io.len();
    line[delay..].copy_from_slice(io);
    io.copy_from_slice(&line[..io.len()]);
    line.copy_within(io.len()..io.len() + delay, 0);
}
