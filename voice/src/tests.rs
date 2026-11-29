//! Every catalog id built from the real DLLs and models in target\release, run on a noisy speech-like signal.

use super::*;
use std::f32::consts::PI;
use std::time::Instant;

const FRAMES: usize = 400;

/// 4 s of voiced "syllables" (harmonics of a gliding 120-220 Hz pitch, 4 per second, about -24 dBFS RMS while voiced,
/// the level enhancements see after the pipeline's x4) over white noise at about -40 dBFS. Mode models run before the
/// x4, so the test feeds them a quarter of it.
fn noisy_speech() -> Vec<f32> {
    let mut state = 0x1234_5678u32;
    let mut phase = 0f32;
    (0..FRAMES * FRAME)
        .map(|n| {
            let t = n as f32 / 48000.0;
            let f0 = 170.0 + 50.0 * (2.0 * PI * 0.7 * t).sin();
            phase += 2.0 * PI * f0 / 48000.0;
            let envelope = (2.0 * PI * 2.0 * t).sin().max(0.0).powi(2);
            let voiced: f32 = (1..=20).map(|h| (h as f32 * phase).sin() / h as f32).sum();
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let white = (state as f32 / u32::MAX as f32) * 2.0 - 1.0;
            0.06 * envelope * voiced + 0.017 * white
        })
        .collect()
}

#[test]
fn every_catalog_id_runs_on_the_real_models() {
    set_ftz_daz().expect("near_native.dll");
    let input = noisy_speech();
    let mut failures = Vec::new();
    for option in STANDARD.iter().chain(VOICE_ISOLATION).chain(WIDE_SPECTRUM).chain(ENHANCEMENTS) {
        let created = Instant::now();
        let mut stage = match create(option.id) {
            Ok(Some(stage)) => stage,
            Ok(None) => {
                assert_eq!(option.id, "raw");
                println!("{:16} no stage", option.id);
                continue;
            }
            Err(e) => {
                failures.push(format!("{}: create failed: {e}", option.id));
                continue;
            }
        };
        let create_ms = created.elapsed().as_secs_f64() * 1000.0;
        let scale = if ENHANCEMENTS.contains(option) { 1.0 } else { 0.25 };
        let mut frame = [0f32; FRAME];
        let (mut energy, mut peak, mut slowest) = (0f64, 0f32, 0f64);
        let started = Instant::now();
        for chunk in input.chunks(FRAME) {
            for (x, &y) in frame.iter_mut().zip(chunk) {
                *x = y * scale;
            }
            let t = Instant::now();
            stage.process(&mut frame);
            slowest = slowest.max(t.elapsed().as_secs_f64());
            if let Some(e) = stage.failure() {
                failures.push(format!("{}: failed while processing: {e}", option.id));
                break;
            }
            for &x in &frame {
                if !x.is_finite() {
                    failures.push(format!("{}: non-finite sample", option.id));
                    break;
                }
                peak = peak.max(x.abs());
                energy += (x * x) as f64;
            }
        }
        let per_frame_ms = started.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64;
        if peak > 1.0 {
            failures.push(format!("{}: peak {peak} beyond full scale", option.id));
        }
        // Relative to the input level (energy scales with its square).
        if energy < 1e-3 * (scale * scale) as f64 {
            failures.push(format!("{}: output is silent (energy {energy})", option.id));
        }
        println!(
            "{:16} create {create_ms:7.1} ms, {per_frame_ms:6.3} ms per 10 ms frame (RTF {:.3}, slowest {:.2} ms), peak {peak:.3}",
            option.id,
            per_frame_ms / 10.0,
            slowest * 1000.0
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn sha256_matches_the_standard_vector() {
    let digest = deep_filter::sha256(b"abc").unwrap();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

#[test]
fn unknown_id_is_an_error() {
    assert!(create("nope").is_err());
    assert!(matches!(create("raw"), Ok(None)));
}
