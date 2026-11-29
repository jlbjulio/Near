//! The ONNX model stages: 16 kHz spectrum models on the low band, DPDFNet, FastEnhancer and NSNet2.
//! A failed model run stops the stage: the frame passes through unchanged and `failure` reports why.

use super::band_split::{BLOCK, BandSplit16k, HighBand};
use super::model::OnnxModel;
use crate::MicStage;
use crate::denoiser::FRAME_SIZE;
use crate::dsp::{FrameFifo, Stft, StftWindow};

/// 16 kHz spectrum-to-spectrum streaming ONNX models: GTCRN by Xiaobin Rong (MIT) and the GTCRN-vd spec2spec export
/// of the FastEnhancer onnx-vd release (SNU, MIT), both with a sqrt-Hann window. Per hop the model takes the 257-bin
/// spectrum of a 512-sample frame plus its caches and returns the enhanced spectrum. Runs on the low band through
/// `BandSplit16k`; the hop of 256 goes through a `FrameFifo`. Delay at 16 kHz: (512 - 256) + FIFO
/// (256 - gcd(160, 256)) = 256 + 224 = 480 samples (30 ms), plus the band split.
/// No allocation per frame; one caller at a time.
pub struct Spectrum16kStage {
    model: OnnxModel,
    stft: Stft,
    fifo: FrameFifo,
    split: BandSplit16k,
    low: [f32; BLOCK],
    block: [f32; Self::HOP],
    failure: Option<String>,
}

impl Spectrum16kStage {
    pub const GTCRN_FILE: &str = "gtcrn_simple.onnx";
    const FFT_SIZE: usize = 512;
    const HOP: usize = 256;

    /// Model file of a FastEnhancer onnx-vd spec2spec export, e.g. "gtcrn".
    pub fn vd_spec_file(name: &str) -> String {
        format!("fevd_{name}_spec.onnx")
    }

    pub fn new(file_name: &str, high_band: HighBand) -> Result<Self, String> {
        let stft = Stft::sqrt_hann(Self::FFT_SIZE, Self::HOP);
        let fifo = FrameFifo::new(BLOCK, Self::HOP);
        let mut model = OnnxModel::new(file_name, 1)?;
        let bins = stft.bins();
        if model.input().len() != 2 * bins || model.output().len() != 2 * bins {
            return Err(format!("{file_name}: spectrum tensors are not {bins} bins."));
        }
        let split = BandSplit16k::new(stft.latency_samples() + fifo.latency_samples(), high_band);
        Ok(Self { model, stft, fifo, split, low: [0.0; BLOCK], block: [0.0; Self::HOP], failure: None })
    }
}

impl MicStage for Spectrum16kStage {
    fn process(&mut self, frame: &mut [f32]) {
        if self.failure.is_some() {
            return;
        }
        self.split.split(frame, &mut self.low);
        self.fifo.push_input(&self.low);
        while self.fifo.pop_block(&mut self.block) {
            self.stft.analyze(&self.block, self.model.input());
            if let Err(e) = self.model.run() {
                self.failure = Some(e);
                return;
            }
            self.stft.synthesize(self.model.output(), &mut self.block);
            self.fifo.push_block(&self.block);
        }
        self.fifo.pop_output(&mut self.low);
        self.split.merge(&self.low, frame);
    }

    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

/// DPDFNet (Ceva, Apache-2.0; DeepFilterNet2 + dual-path RNN blocks), streaming ONNX export: per hop the model takes
/// the spectrum of a two-hop Vorbis-windowed frame plus one flat state vector (whose ERB and spectral normalization
/// parts start from the model's metadata) and returns the enhanced spectrum. 48 kHz models only (sample_rate metadata
/// checked; 960 / 480), run on the stream directly. Delay: one hop (STFT) plus the model's own 4-hop delay.
/// No allocation per frame; one caller at a time.
pub struct DpdfNetStage {
    model: OnnxModel,
    stft: Stft,
    failure: Option<String>,
}

impl DpdfNetStage {
    pub const DPDF2_FILE: &str = "dpdfnet2_48khz_hr.onnx";
    pub const DPDF8_FILE: &str = "dpdfnet8_48khz_hr.onnx";

    /// `intra_op_threads`: ONNX Runtime threads per operator.
    pub fn new(file_name: &str, intra_op_threads: i32) -> Result<Self, String> {
        let mut model = OnnxModel::new(file_name, intra_op_threads)?;
        let rate_text = model.metadata("sample_rate")?.unwrap_or_else(|| "48000".into());
        let rate: i32 = rate_text.trim().parse().map_err(|_| format!("{file_name}: bad sample_rate {rate_text}."))?;
        if rate != 48000 {
            return Err(format!("{file_name}: unsupported sample rate {rate}."));
        }
        let stft = Stft::new(2 * FRAME_SIZE, FRAME_SIZE, StftWindow::Vorbis, 0);
        if model.input().len() != 2 * stft.bins() {
            return Err(format!(
                "{file_name}: spectrum input has {} floats, expected {}.",
                model.input().len(),
                2 * stft.bins()
            ));
        }
        let erb = model.metadata("erb_norm_init")?;
        let spec = model.metadata("spec_norm_init")?;
        let state = model.state(1);
        let offset = fill(state, 0, erb.as_deref())?;
        fill(state, offset, spec.as_deref())?;
        Ok(Self { model, stft, failure: None })
    }
}

/// Writes the comma-separated floats of a metadata value at offset; returns the offset after them.
fn fill(state: &mut [f32], mut offset: usize, values: Option<&str>) -> Result<usize, String> {
    let values = values.ok_or("DPDFNet model lacks its state initialization metadata.")?;
    for part in values.split(',') {
        let value: f32 = part.trim().parse().map_err(|_| format!("DPDFNet state metadata has a bad number: {part}"))?;
        *state.get_mut(offset).ok_or("DPDFNet state metadata is longer than the state.")? = value;
        offset += 1;
    }
    Ok(offset)
}

impl MicStage for DpdfNetStage {
    fn process(&mut self, frame: &mut [f32]) {
        if self.failure.is_some() {
            return;
        }
        self.stft.analyze(frame, self.model.input());
        if let Err(e) = self.model.run() {
            self.failure = Some(e);
            return;
        }
        self.stft.synthesize(self.model.output(), frame);
    }

    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

/// FastEnhancer (SNU, MIT) waveform-to-waveform streaming ONNX export: per call the model takes one hop of new
/// samples (its STFT, network and overlap-add run inside the graph, with the input and output overlap as caches) and
/// returns one hop, delayed by n_fft - hop (the length of its first cache). Older exports (onnx-vd release) take the
/// whole n_fft-sample frame instead of one hop; the stage then keeps that frame as a sliding window. 48 kHz models run
/// on the stream directly; hops other than one 10 ms frame go through a `FrameFifo`. No allocation per frame; one
/// caller at a time.
pub struct FastEnhancerStage {
    model: OnnxModel,
    fifo: FrameFifo,
    block: Vec<f32>,
    failure: Option<String>,
}

impl FastEnhancerStage {
    pub const T48K_FILE: &str = "fastenhancer48k_t.onnx";
    pub const B48K_FILE: &str = "fastenhancer48k_b.onnx";
    pub const S48K_FILE: &str = "fastenhancer48k_s.onnx";
    pub const M48K_FILE: &str = "fastenhancer48k_m.onnx";
    pub const L48K_FILE: &str = "fastenhancer48k_l.onnx";

    pub fn new(file_name: &str) -> Result<Self, String> {
        let model = OnnxModel::new(file_name, 1)?;
        let block = vec![0.0; model.output().len()];
        let fifo = FrameFifo::new(FRAME_SIZE, block.len());
        Ok(Self { model, fifo, block, failure: None })
    }
}

impl MicStage for FastEnhancerStage {
    fn process(&mut self, frame: &mut [f32]) {
        if self.failure.is_some() {
            return;
        }
        self.fifo.push_input(frame);
        let hop = self.block.len();
        while self.fifo.pop_block(&mut self.block) {
            let input = self.model.input();
            let len = input.len();
            input.copy_within(hop.., 0);
            input[len - hop..].copy_from_slice(&self.block);
            if let Err(e) = self.model.run() {
                self.failure = Some(e);
                return;
            }
            self.fifo.push_block(self.model.output());
        }
        self.fifo.pop_output(frame);
    }

    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

const NSNET2_FILE: &str = "nsnet2_48k.onnx";
const MIN_GAIN: f32 = 1e-4;
const MIN_POWER: f32 = 1e-12;

/// Microsoft NSNet2 (DNS Challenge baseline; weights CC-BY-4.0, code MIT), GRU gain mask on log-power spectra,
/// streamed frame by frame (its GRU states exposed as graph inputs / outputs). 48 kHz model: 960-sample sqrt-Hann
/// window zero-padded to 1024, hop 512 through a `FrameFifo` (delay 448 + 480 = 928 samples). Gains are floored at
/// -80 dB as upstream. No allocation per frame; one caller at a time.
pub struct NsNet2Stage {
    model: OnnxModel,
    stft: Stft,
    fifo: FrameFifo,
    block: Vec<f32>,
    spectrum: Vec<f32>,
    failure: Option<String>,
}

impl NsNet2Stage {
    pub fn new() -> Result<Self, String> {
        let mut model = OnnxModel::new(NSNET2_FILE, 1)?;
        let stft = Stft::new(1024, 512, StftWindow::SqrtHann, 960);
        let bins = stft.bins();
        if model.input().len() != bins || model.output().len() != bins {
            return Err(format!("{NSNET2_FILE}: gain tensors are not {bins} bins."));
        }
        let block = vec![0.0; stft.hop()];
        let spectrum = vec![0.0; 2 * bins];
        let fifo = FrameFifo::new(FRAME_SIZE, stft.hop());
        Ok(Self { model, stft, fifo, block, spectrum, failure: None })
    }
}

impl MicStage for NsNet2Stage {
    fn process(&mut self, frame: &mut [f32]) {
        if self.failure.is_some() {
            return;
        }
        self.fifo.push_input(frame);
        while self.fifo.pop_block(&mut self.block) {
            self.stft.analyze(&self.block, &mut self.spectrum);
            for (k, feature) in self.model.input().iter_mut().enumerate() {
                let (re, im) = (self.spectrum[2 * k], self.spectrum[2 * k + 1]);
                *feature = (re * re + im * im).max(MIN_POWER).log10();
            }
            if let Err(e) = self.model.run() {
                self.failure = Some(e);
                return;
            }
            for (k, &gain) in self.model.output().iter().enumerate() {
                let g = gain.max(MIN_GAIN);
                self.spectrum[2 * k] *= g;
                self.spectrum[2 * k + 1] *= g;
            }
            self.stft.synthesize(&self.spectrum, &mut self.block);
            self.fifo.push_block(&self.block);
        }
        self.fifo.pop_output(frame);
    }

    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}
