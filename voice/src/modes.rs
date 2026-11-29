//! DeepFilterNet 3 stage and the residual (Wiener-type) post-filter.

use crate::MicStage;
use crate::deep_filter::DeepFilter;
use crate::denoiser::FRAME_SIZE;
use crate::dsp::Stft;

/// DeepFilterNet 3 stage, no speech gate: one `DeepFilter` state with the standard model, no attenuation limit,
/// optional post filter and the libDF stage thresholds. One caller at a time, no allocation per frame.
pub struct DfnStage {
    deep_filter: DeepFilter,
    output: [f32; FRAME_SIZE],
    input: [f32; FRAME_SIZE],
}

impl DfnStage {
    /// Measured input-to-output delay of the standard model (10 ms STFT + 2 frames lookahead).
    pub const STANDARD_LATENCY_SAMPLES: usize = 1440;

    /// `post_filter_beta`: libDF post filter strength (0.02 = libDF default when on, 0.05 = strongest suggested);
    /// 0 = off.
    pub fn new(post_filter_beta: f32) -> Result<Self, String> {
        let mut deep_filter = DeepFilter::new()?;
        if post_filter_beta > 0.0 {
            deep_filter.set_post_filter_beta(post_filter_beta);
        }
        Ok(Self { deep_filter, output: [0.0; FRAME_SIZE], input: [0.0; FRAME_SIZE] })
    }
}

impl MicStage for DfnStage {
    fn process(&mut self, frame: &mut [f32]) {
        self.input.copy_from_slice(frame);
        let _ = self.deep_filter.process(&mut self.output, &mut self.input);
        frame.copy_from_slice(&self.output);
    }
}

const FFT_SIZE: usize = 960;
const HOP: usize = FRAME_SIZE;
const POWER_SMOOTHING: f32 = 0.8;
const NOISE_RISE_PER_HOP: f32 = 1.0116; // 10^(5 dB/s * 0.01 s / 10)
const POWER_FLOOR: f32 = 1e-12;
const SILENCE_LEVEL: f32 = 1e-6; // about -120 dBFS
const OVERSUBTRACTION: f32 = 2.0;
const GAIN_SMOOTHING: f32 = 0.7;

/// Residual spectral post-filter (Wiener-type) for noise a model lets through while speech is present (between pitch
/// harmonics, coarse high bands). Wraps the model stage: the noise power is tracked on the NOISY input (the model
/// output is near silent between words, so it carries no usable noise estimate), the per-bin gain
/// G = max(1 - a N / |Y|^2, floor) is computed from the noisy input delayed by the model latency, smoothed over time
/// and applied to the model output. Without a model it is a plain Wiener-type suppressor on its own input.
/// STFT 960 / 480 sqrt-Hann (50 Hz bins), adds 480 samples (10 ms) to the model latency.
/// Noise tracking: power smoothed over about 45 ms (0.8 per hop), continuous minimum that rises at most 5 dB/s.
/// One caller at a time, no allocation per frame.
pub struct ResidualFilterStage {
    model: Option<Box<dyn MicStage>>,
    model_latency: usize,
    output: Stft,
    reference: Stft,
    delay: Vec<f32>,
    output_spectrum: Vec<f32>,
    reference_spectrum: Vec<f32>,
    power: Vec<f32>,
    noise: Vec<f32>,
    gain: Vec<f32>,
    floor: f32,
    started: bool,
}

impl ResidualFilterStage {
    /// `model`: stage to post-filter (owned); None = filter the input itself. `model_latency_samples`: its
    /// input-to-output delay in samples.
    pub fn new(model: Option<Box<dyn MicStage>>, model_latency_samples: usize) -> Self {
        let output = Stft::sqrt_hann(FFT_SIZE, HOP);
        let bins = output.bins();
        Self {
            model,
            model_latency: model_latency_samples,
            output,
            reference: Stft::sqrt_hann(FFT_SIZE, HOP),
            delay: vec![0.0; model_latency_samples + HOP],
            output_spectrum: vec![0.0; 2 * bins],
            reference_spectrum: vec![0.0; 2 * bins],
            power: vec![0.0; bins],
            noise: vec![0.0; bins],
            gain: vec![1.0; bins],
            floor: 10f32.powf(-20.0 / 20.0),
            started: false,
        }
    }

    fn update_gains(&mut self) {
        for k in 0..self.gain.len() {
            let re = self.reference_spectrum[2 * k];
            let im = self.reference_spectrum[2 * k + 1];
            let p = re * re + im * im + POWER_FLOOR;
            let power = if self.started { POWER_SMOOTHING * self.power[k] + (1.0 - POWER_SMOOTHING) * p } else { p };
            self.power[k] = power;
            self.noise[k] = if self.started { power.min(self.noise[k] * NOISE_RISE_PER_HOP) } else { power };
            let gain = (1.0 - OVERSUBTRACTION * self.noise[k] / p).max(self.floor);
            self.gain[k] = GAIN_SMOOTHING * self.gain[k] + (1.0 - GAIN_SMOOTHING) * gain;
        }
        self.started = true;
    }
}

impl MicStage for ResidualFilterStage {
    fn process(&mut self, frame: &mut [f32]) {
        let track;
        if let Some(model) = &mut self.model {
            // Delay line: after the shift, delay[0..HOP) is the input from model_latency samples ago.
            self.delay.copy_within(HOP..HOP + self.model_latency, 0);
            self.delay[self.model_latency..].copy_from_slice(frame);
            let reference = &self.delay[..HOP];
            // Digital silence (stream start, delay line still empty) would pin the minimum tracker at zero: such
            // frames keep the previous estimate and gains.
            track = reference.iter().any(|x| x.abs() > SILENCE_LEVEL);
            self.reference.analyze(reference, &mut self.reference_spectrum);
            model.process(frame);
            if model.failure().is_some() {
                return;
            }
            self.output.analyze(frame, &mut self.output_spectrum);
        } else {
            track = frame.iter().any(|x| x.abs() > SILENCE_LEVEL);
            self.output.analyze(frame, &mut self.output_spectrum);
            self.reference_spectrum.copy_from_slice(&self.output_spectrum);
        }
        if track {
            self.update_gains();
        }
        for (k, &g) in self.gain.iter().enumerate() {
            self.output_spectrum[2 * k] *= g;
            self.output_spectrum[2 * k + 1] *= g;
        }
        self.output.synthesize(&self.output_spectrum, frame);
    }

    fn failure(&self) -> Option<&str> {
        self.model.as_ref().and_then(|m| m.failure())
    }
}
