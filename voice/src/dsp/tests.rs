//! Known-value checks of the DSP blocks.

use super::*;
use std::f64::consts::PI;

/// Deterministic pseudo-random samples in -1..1.
fn noise(len: usize, seed: u32) -> Vec<f32> {
    let mut state = seed.wrapping_mul(2654435761).max(1);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32) * 2.0 - 1.0
        })
        .collect()
}

fn sine(len: usize, hz: f64, rate: f64) -> Vec<f32> {
    (0..len).map(|n| (2.0 * PI * hz * n as f64 / rate).sin() as f32).collect()
}

#[test]
fn fft_matches_direct_dft_and_round_trips() {
    // 480 / 960 / 1024 / 512 exercise radix 4, 2, 3 and 5.
    for size in [8, 30, 480, 512, 960, 1024] {
        let x = noise(size, size as u32);
        let mut fft = RealFft::new(size);
        assert_eq!(fft.bins(), size / 2 + 1);
        let mut spectrum = vec![0f32; size + 2];
        fft.forward(&x, &mut spectrum);
        for k in 0..=size / 2 {
            let (mut re, mut im) = (0f64, 0f64);
            for (n, &v) in x.iter().enumerate() {
                let a = -2.0 * PI * (k * n) as f64 / size as f64;
                re += v as f64 * a.cos();
                im += v as f64 * a.sin();
            }
            let tolerance = 1e-4 * size as f64;
            assert!((spectrum[2 * k] as f64 - re).abs() < tolerance, "size {size} bin {k} re");
            assert!((spectrum[2 * k + 1] as f64 - im).abs() < tolerance, "size {size} bin {k} im");
        }
        let mut back = vec![0f32; size];
        fft.inverse(&spectrum, &mut back);
        let error = x.iter().zip(&back).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(error < 1e-5, "size {size} round trip error {error}");
    }
}

#[test]
fn fft_impulse_and_cosine() {
    let mut fft = RealFft::new(960);
    let mut x = vec![0f32; 960];
    x[0] = 1.0;
    let mut s = vec![0f32; 962];
    fft.forward(&x, &mut s);
    assert!(s.chunks(2).all(|c| (c[0] - 1.0).abs() < 1e-6 && c[1].abs() < 1e-6));
    // cos at bin 10: X[10] = N / 2, everything else 0.
    let x: Vec<f32> = (0..960).map(|n| (2.0 * PI * 10.0 * n as f64 / 960.0).cos() as f32).collect();
    fft.forward(&x, &mut s);
    for k in 0..481 {
        let expected = if k == 10 { 480.0 } else { 0.0 };
        assert!((s[2 * k] - expected).abs() < 1e-3 && s[2 * k + 1].abs() < 1e-3, "bin {k}");
    }
}

#[test]
fn resampler_filter_and_round_trip() {
    let filter = &*resampler::FILTER;
    let dc: f64 = filter.iter().map(|&t| t as f64).sum();
    assert!((dc - 1.0).abs() < 1e-6, "DC gain {dc}");
    for n in 0..resampler::TAPS {
        assert_eq!(filter[n], filter[resampler::TAPS - 1 - n], "tap {n} not symmetric");
    }

    // 1 kHz through 48 -> 16 -> 48 kHz comes back delayed by 270 samples, within the passband ripple.
    let input = sine(48000, 1000.0, 48000.0);
    let mut down = Downsampler48To16::new();
    let mut up = Upsampler16To48::new();
    let mut output = vec![0f32; input.len()];
    let (mut low, mut frame) = ([0f32; 160], [0f32; 480]);
    for (i, chunk) in input.chunks(480).enumerate() {
        down.process(chunk, &mut low);
        up.process(&low, &mut frame);
        output[i * 480..(i + 1) * 480].copy_from_slice(&frame);
    }
    let delay = Downsampler48To16::LATENCY_SAMPLES * 3 + Upsampler16To48::LATENCY_SAMPLES;
    assert_eq!(delay, 270);
    let error = (4800..48000).map(|n| (output[n] - input[n - delay]).abs()).fold(0f32, f32::max);
    assert!(error < 1e-3, "round trip error {error}");

    // 12 kHz (above 8 kHz) is gone after decimation: about 90 dB stopband.
    let input = sine(48000, 12000.0, 48000.0);
    let mut down = Downsampler48To16::new();
    let mut peak = 0f32;
    for (i, chunk) in input.chunks(480).enumerate() {
        down.process(chunk, &mut low);
        if i > 2 {
            peak = low.iter().fold(peak, |p, v| p.max(v.abs()));
        }
    }
    assert!(peak < 1e-4, "12 kHz leaks at {peak}");
}

/// Steady-state amplitude of a filter's response to a sine.
fn gain_at(mut filter: Biquad, hz: f64) -> f32 {
    let mut x = sine(48000, hz, 48000.0);
    filter.process(&mut x);
    x[24000..].iter().fold(0f32, |p, v| p.max(v.abs()))
}

#[test]
fn biquad_responses() {
    let db = |g: f32| 20.0 * g.log10();
    // Butterworth (Q 0.7071) low/high pass: -3 dB at the corner, unity far in the passband.
    assert!((db(gain_at(Biquad::low_pass(48000.0, 1000.0, 0.7071), 1000.0)) + 3.01).abs() < 0.05);
    assert!((gain_at(Biquad::low_pass(48000.0, 1000.0, 0.7071), 50.0) - 1.0).abs() < 0.01);
    assert!((db(gain_at(Biquad::high_pass(48000.0, 1000.0, 0.7071), 1000.0)) + 3.01).abs() < 0.05);
    assert!(db(gain_at(Biquad::high_pass(48000.0, 1000.0, 0.7071), 50.0)) < -50.0);
    // Peaking: the gain at the centre frequency.
    assert!((db(gain_at(Biquad::peaking(48000.0, 3000.0, 0.9, 2.5), 3000.0)) - 2.5).abs() < 0.02);
    assert!((db(gain_at(Biquad::peaking(48000.0, 275.0, 1.0, -3.0), 275.0)) + 3.0).abs() < 0.02);
    // High shelf: full gain well above the corner, unity well below.
    assert!((db(gain_at(Biquad::high_shelf(48000.0, 2000.0, 0.7071, 6.0), 18000.0)) - 6.0).abs() < 0.1);
    assert!(db(gain_at(Biquad::high_shelf(48000.0, 2000.0, 0.7071, 6.0), 50.0)).abs() < 0.05);
    // RBJ low pass coefficients: the first impulse response sample is b0 = (1 - cos w0) / 2 / (1 + alpha).
    let w0 = 2.0 * PI * 1000.0 / 48000.0;
    let b0 = ((1.0 - w0.cos()) / 2.0 / (1.0 + w0.sin() / (2.0 * 0.7071f32 as f64))) as f32;
    let mut impulse = [1f32, 0.0, 0.0];
    Biquad::low_pass(48000.0, 1000.0, 0.7071).process(&mut impulse);
    assert_eq!(impulse[0], b0);
}

#[test]
fn frame_fifo_delays_by_its_latency() {
    for (frame, hop, latency) in [(480, 512, 480), (160, 256, 224), (480, 480, 0), (480, 160, 0), (480, 1024, 992)] {
        let mut fifo = FrameFifo::new(frame, hop);
        assert_eq!(fifo.latency_samples(), latency);
        let input: Vec<f32> = (0..frame * 40).map(|n| n as f32 + 1.0).collect();
        let mut output = Vec::new();
        let (mut block, mut out) = (vec![0f32; hop], vec![0f32; frame]);
        for chunk in input.chunks(frame) {
            fifo.push_input(chunk);
            while fifo.pop_block(&mut block) {
                fifo.push_block(&block);
            }
            fifo.pop_output(&mut out);
            output.extend_from_slice(&out);
        }
        assert!(output[..latency].iter().all(|&v| v == 0.0));
        assert_eq!(&output[latency..], &input[..input.len() - latency], "frame {frame} hop {hop}");
    }
}

#[test]
fn stft_reconstructs_delayed_input() {
    for (fft, hop, window, size) in
        [(960, 480, StftWindow::Vorbis, 0), (960, 480, StftWindow::SqrtHann, 0), (1024, 512, StftWindow::SqrtHann, 960), (512, 256, StftWindow::SqrtHann, 0)]
    {
        let mut stft = Stft::new(fft, hop, window, size);
        assert_eq!(stft.bins(), fft / 2 + 1);
        let input = noise(hop * 30, 7);
        let mut spectrum = vec![0f32; 2 * stft.bins()];
        let mut output = vec![0f32; input.len()];
        for (i, chunk) in input.chunks(hop).enumerate() {
            stft.analyze(chunk, &mut spectrum);
            stft.synthesize(&spectrum, &mut output[i * hop..(i + 1) * hop]);
        }
        let delay = stft.latency_samples();
        let error = (delay + stft.window_size()..input.len()).map(|n| (output[n] - input[n - delay]).abs()).fold(0f32, f32::max);
        assert!(error < 1e-5, "fft {fft} hop {hop} {window:?}: error {error}");
    }
}
