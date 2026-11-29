use super::fft::RealFft;
use std::f64::consts::PI;

/// Analysis and synthesis window of an `Stft` (periodic, the same shape on both sides).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StftWindow {
    /// sqrt(Hann): power-complementary at 50 % overlap.
    SqrtHann,
    /// Vorbis power-complementary window (DeepFilterNet's choice): sin(pi/2 sin^2(pi (n + 0.5) / W)).
    Vorbis,
}

/// Streaming STFT / inverse STFT (weighted overlap-add). Each `analyze` call takes `hop()` new samples and returns the
/// spectrum of the last `window_size()` samples (windowed, zero-padded to the FFT size, unnormalized `RealFft` layout:
/// `bins()` interleaved re/im pairs). Each `synthesize` call takes one spectrum and returns `hop()` samples. The
/// synthesis window is divided by the overlap-added product of both windows, so an unmodified spectrum reconstructs
/// the input exactly, delayed by `latency_samples()` = window_size - hop. Analysis and synthesis states are
/// independent. No allocation per call; one caller at a time.
pub struct Stft {
    fft: RealFft,
    hop: usize,
    window_size: usize,
    analysis_window: Vec<f32>,
    synthesis_window: Vec<f32>,
    input: Vec<f32>,
    frame: Vec<f32>,
    overlap: Vec<f32>,
}

impl Stft {
    /// `fft_size`: even, half factors into 2, 3, 5. `hop`: samples per call, 1..window_size. `window_size`: window
    /// length, at most fft_size; 0 means fft_size. Panics on invalid sizes.
    pub fn new(fft_size: usize, hop: usize, window: StftWindow, window_size: usize) -> Self {
        let window_size = if window_size == 0 { fft_size } else { window_size };
        assert!(window_size >= 1 && window_size <= fft_size, "Window size must be 1..fft_size.");
        assert!(hop >= 1 && hop <= window_size, "Hop must be 1..window_size.");
        let fft = RealFft::new(fft_size);

        let analysis_window: Vec<f32> = (0..window_size)
            .map(|n| {
                let hann = 0.5 - 0.5 * (2.0 * PI * n as f64 / window_size as f64).cos();
                let sine = (PI * (n as f64 + 0.5) / window_size as f64).sin();
                (match window {
                    StftWindow::SqrtHann => hann.sqrt(),
                    StftWindow::Vorbis => (0.5 * PI * sine * sine).sin(),
                }) as f32
            })
            .collect();

        // Output sample n of a frame is summed with the frames hop, 2 hop, ... away: divide by that window sum.
        let synthesis_window: Vec<f32> = (0..window_size)
            .map(|n| {
                let mut sum = 0f64;
                let mut j = n % hop;
                while j < window_size {
                    sum += analysis_window[j] as f64 * analysis_window[j] as f64;
                    j += hop;
                }
                assert!(sum > 1e-9, "Window and hop do not overlap-add to a usable sum.");
                (analysis_window[n] as f64 / sum) as f32
            })
            .collect();

        Self {
            fft,
            hop,
            window_size,
            analysis_window,
            synthesis_window,
            input: vec![0.0; window_size],
            frame: vec![0.0; fft_size],
            overlap: vec![0.0; window_size],
        }
    }

    /// sqrt-Hann window as long as the FFT.
    pub fn sqrt_hann(fft_size: usize, hop: usize) -> Self {
        Self::new(fft_size, hop, StftWindow::SqrtHann, 0)
    }

    pub fn hop(&self) -> usize {
        self.hop
    }

    pub fn window_size(&self) -> usize {
        self.window_size
    }

    /// Complex bins per spectrum (fft_size / 2 + 1); a spectrum slice holds 2 * bins floats.
    pub fn bins(&self) -> usize {
        self.fft.bins()
    }

    /// Input-to-output delay of an analysis + synthesis round trip, in samples.
    pub fn latency_samples(&self) -> usize {
        self.window_size - self.hop
    }

    /// Takes `hop()` new samples and writes 2 * `bins()` floats.
    pub fn analyze(&mut self, input: &[f32], spectrum: &mut [f32]) {
        assert!(input.len() == self.hop, "analyze needs hop input samples.");
        let keep = self.window_size - self.hop;
        self.input.copy_within(self.hop.., 0);
        self.input[keep..].copy_from_slice(input);
        for n in 0..self.window_size {
            self.frame[n] = self.input[n] * self.analysis_window[n];
        }
        self.frame[self.window_size..].fill(0.0);
        self.fft.forward(&self.frame, spectrum);
    }

    /// Takes 2 * `bins()` floats and writes `hop()` output samples.
    pub fn synthesize(&mut self, spectrum: &[f32], output: &mut [f32]) {
        assert!(output.len() == self.hop, "synthesize writes hop output samples.");
        self.fft.inverse(spectrum, &mut self.frame);
        for n in 0..self.window_size {
            self.overlap[n] += self.frame[n] * self.synthesis_window[n];
        }
        output.copy_from_slice(&self.overlap[..self.hop]);
        self.overlap.copy_within(self.hop.., 0);
        let tail = self.window_size - self.hop;
        self.overlap[tail..].fill(0.0);
    }
}
