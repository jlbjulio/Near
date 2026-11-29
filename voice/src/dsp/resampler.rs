use std::sync::LazyLock;

pub const FACTOR: usize = 3;
pub const HALF_ORDER_16K: usize = 45;
pub const TAPS: usize = 6 * HALF_ORDER_16K + 1;
pub const MAX_INPUT_48K: usize = 480;

const CUTOFF_HZ: f64 = 7500.0;
const SAMPLE_RATE: f64 = 48000.0;
const KAISER_BETA: f64 = 8.96;

/// Linear-phase low-pass shared by `Downsampler48To16` and `Upsampler16To48`: Kaiser-windowed sinc at 48 kHz,
/// 6 * 45 + 1 = 271 taps (delay 135 samples at 48 kHz = 45 at 16 kHz), cutoff 7.5 kHz, Kaiser beta 8.96 (about 90 dB
/// stopband): passband to about 7 kHz, stopband from about 8 kHz. Taps with DC gain 1 (symmetric, so also its own
/// reverse).
pub static FILTER: LazyLock<[f32; TAPS]> = LazyLock::new(design);

/// Dot product of two equal-length slices, in 8 lanes (vectorizes), then the tail.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut acc = [0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let (ra, rb) = (ca.remainder(), cb.remainder());
    for (x, y) in ca.zip(cb) {
        for l in 0..8 {
            acc[l] += x[l] * y[l];
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        sum += x * y;
    }
    sum
}

fn design() -> [f32; TAPS] {
    let center = (TAPS / 2) as i32;
    let fc = CUTOFF_HZ / SAMPLE_RATE;
    let i0_beta = bessel_i0(KAISER_BETA);
    let mut taps = [0f64; TAPS];
    let mut total = 0.0;
    for (n, tap) in taps.iter_mut().enumerate() {
        let t = n as i32 - center;
        let tf = t as f64;
        let sinc = if t == 0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * tf).sin() / (std::f64::consts::PI * tf) };
        let r = tf / center as f64;
        *tap = sinc * bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) / i0_beta;
        total += *tap;
    }
    let mut filter = [0f32; TAPS];
    for n in 0..TAPS {
        filter[n] = (taps[n] / total) as f32;
    }
    filter
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..50 {
        let f = x / (2 * k) as f64;
        term *= f * f;
        sum += term;
    }
    sum
}

/// Streaming 48 kHz to 16 kHz decimator (mono float): filter with `FILTER`, keep every third sample. Input length a
/// multiple of 3 up to 480 (one 10 ms frame), output one third of it. Delay `LATENCY_SAMPLES` = 45 samples at 16 kHz
/// (2.8125 ms). No allocation per call; one caller at a time.
pub struct Downsampler48To16 {
    buffer: [f32; Self::HISTORY + MAX_INPUT_48K],
}

impl Default for Downsampler48To16 {
    fn default() -> Self {
        Self::new()
    }
}

impl Downsampler48To16 {
    /// Output delay in 16 kHz samples.
    pub const LATENCY_SAMPLES: usize = HALF_ORDER_16K;
    const HISTORY: usize = TAPS - 1;

    pub fn new() -> Self {
        Self { buffer: [0.0; Self::HISTORY + MAX_INPUT_48K] }
    }

    /// Panics unless input is 3 x output samples, at most 480.
    pub fn process(&mut self, input_48k: &[f32], output_16k: &mut [f32]) {
        let count = input_48k.len();
        assert!(
            count <= MAX_INPUT_48K && count == output_16k.len() * FACTOR,
            "Input must be 3 x output samples, at most 480."
        );
        self.buffer[Self::HISTORY..Self::HISTORY + count].copy_from_slice(input_48k);
        let filter = &*FILTER;
        for (i, out) in output_16k.iter_mut().enumerate() {
            *out = dot(filter, &self.buffer[FACTOR * i..FACTOR * i + TAPS]);
        }
        self.buffer.copy_within(count..count + Self::HISTORY, 0);
    }
}

const PHASE_TAPS: usize = TAPS.div_ceil(FACTOR);

/// y[3n + r] = 3 sum_k h[3k + r] x[n - k]; stored reversed (oldest input first) so each output is one dot product
/// with the history window ending at x[n].
static PHASES: LazyLock<[[f32; PHASE_TAPS]; FACTOR]> = LazyLock::new(|| {
    let mut phases = [[0f32; PHASE_TAPS]; FACTOR];
    for (r, phase) in phases.iter_mut().enumerate() {
        for k in 0..PHASE_TAPS {
            let tap = FACTOR * k + r;
            phase[PHASE_TAPS - 1 - k] = if tap < TAPS { FACTOR as f32 * FILTER[tap] } else { 0.0 };
        }
    }
    phases
});

/// Streaming 16 kHz to 48 kHz interpolator (mono float): polyphase form of zero-stuffing by 3 and filtering with
/// `FILTER` (gain 3). Input length up to 160 (one 10 ms frame), output three times it. Delay `LATENCY_SAMPLES` = 135
/// samples at 48 kHz (2.8125 ms). No allocation per call; one caller at a time.
pub struct Upsampler16To48 {
    buffer: [f32; Self::HISTORY + Self::MAX_INPUT],
}

impl Default for Upsampler16To48 {
    fn default() -> Self {
        Self::new()
    }
}

impl Upsampler16To48 {
    /// Output delay in 48 kHz samples.
    pub const LATENCY_SAMPLES: usize = HALF_ORDER_16K * FACTOR;
    const HISTORY: usize = PHASE_TAPS - 1;
    const MAX_INPUT: usize = MAX_INPUT_48K / FACTOR;

    pub fn new() -> Self {
        Self { buffer: [0.0; Self::HISTORY + Self::MAX_INPUT] }
    }

    /// Panics unless output is 3 x input samples, input at most 160.
    pub fn process(&mut self, input_16k: &[f32], output_48k: &mut [f32]) {
        let count = input_16k.len();
        assert!(
            count <= Self::MAX_INPUT && output_48k.len() == count * FACTOR,
            "Output must be 3 x input samples, input at most 160."
        );
        self.buffer[Self::HISTORY..Self::HISTORY + count].copy_from_slice(input_16k);
        let phases = &*PHASES;
        for n in 0..count {
            let window = &self.buffer[n..n + PHASE_TAPS];
            for r in 0..FACTOR {
                output_48k[FACTOR * n + r] = dot(&phases[r], window);
            }
        }
        self.buffer.copy_within(count..count + Self::HISTORY, 0);
    }
}
