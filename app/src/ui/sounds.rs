//! Short confirmation sounds for hotkeys, synthesized on first use and played on Windows' default output (the AirPods
//! while Near follows them) through WASAPI. A new sound cuts the one still playing.
use crate::app_core::log;
use std::sync::Mutex;
use windows::{
    Win32::{
        Media::Audio::{Endpoints::IAudioMeterInformation, *},
        System::Com::*,
    },
    core::GUID,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cue {
    On,
    Off,
    Standard,
    VoiceIsolation,
    WideSpectrum,
    Error,
}

const PEAK: f32 = 0.25;
// An idle Bluetooth output needs a moment to wake, which would swallow the start of the sound.
const WAKE_LEAD_MS: i32 = 300;
const FORMAT_FLOAT: u16 = 3;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const FLOAT_SUB_FORMAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

type Partials = &'static [(f64, f64)];

// (frequency ratio, level) per partial.
const WARM: Partials = &[(1., 1.), (2., 0.18), (3., 0.04)];
const SOFT: Partials = &[(1., 1.), (2., 0.1)];
const PURE: Partials = &[(1., 1.), (2., 0.04)];
const THUD: Partials = &[(1., 1.), (2., 0.25), (3., 0.06)];

struct Rendering {
    rate: i32,
    samples: std::sync::Arc<Vec<f32>>,
}

struct Playing(IAudioClient);
// WASAPI clients are free-threaded (MTA).
unsafe impl Send for Playing {}

struct Gate {
    // The stream playing now and the number of the last play call.
    playing: Option<Playing>,
    generation: i32,
}

// Rendered at the rate of the output last used; another rate renders again.
static RENDERED: Mutex<[Option<Rendering>; 6]> = Mutex::new([None, None, None, None, None, None]);
static GATE: Mutex<Gate> = Mutex::new(Gate { playing: None, generation: 0 });

/// Returns at once; the sound is prepared and started on another thread.
pub fn play(cue: Cue) {
    let generation = {
        let mut gate = GATE.lock().unwrap();
        gate.generation += 1;
        gate.generation
    };
    std::thread::spawn(move || play_now(cue, generation));
}

fn play_now(cue: Cue, generation: i32) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = try_play(cue, generation) {
            log::warn("hotkeys", &format!("sound {cue:?} not played: {}", e.message()));
        }
        CoUninitialize();
    }
}

unsafe fn try_play(cue: Cue, generation: i32) -> windows::core::Result<()> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
    let silent = is_silent(&device);
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    // Written in the output's own shared-mode format (32-bit float at its rate), so Windows converts nothing.
    let mix = client.GetMixFormat()?;
    let format = *mix;
    let channels = format.nChannels as usize;
    let rate = format.nSamplesPerSec as i32;
    let tag = format.wFormatTag;
    let is_float = tag == FORMAT_FLOAT
        || (tag == FORMAT_EXTENSIBLE
            && std::ptr::read_unaligned((mix as *const u8).add(24) as *const GUID) == FLOAT_SUB_FORMAT);
    if !is_float || format.wBitsPerSample != 32 || channels < 1 {
        CoTaskMemFree(Some(mix as *const _));
        log::warn("hotkeys", &format!("sound {cue:?} not played: output format tag 0x{tag:04X} is not 32-bit float"));
        return Ok(());
    }
    let stereo = samples(cue, rate);
    let lead = if silent { (WAKE_LEAD_MS * rate / 1000) as usize } else { 0 };
    let frames = lead + stereo.len() / 2;
    let duration = (frames as i64 + rate as i64 / 10) * 10_000_000 / rate as i64;
    let initialized = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, duration, 0, mix, None);
    CoTaskMemFree(Some(mix as *const _));
    initialized?;
    let render: IAudioRenderClient = client.GetService()?;
    let buffer = render.GetBuffer(frames as u32)?;
    let target = std::slice::from_raw_parts_mut(buffer as *mut f32, frames * channels);
    target.fill(0.);
    for i in 0..stereo.len() / 2 {
        let at = (lead + i) * channels;
        if channels == 1 {
            target[at] = (stereo[2 * i] + stereo[2 * i + 1]) / 2.;
        } else {
            target[at] = stereo[2 * i];
            target[at + 1] = stereo[2 * i + 1];
        }
    }
    render.ReleaseBuffer(frames as u32, 0)?;
    {
        let mut gate = GATE.lock().unwrap();
        // A newer sound already started: this one is dropped.
        if generation != gate.generation {
            close(&client);
            return Ok(());
        }
        if let Some(previous) = gate.playing.take() {
            close(&previous.0);
        }
        client.Start()?;
        gate.playing = Some(Playing(client.clone()));
    }
    std::thread::sleep(std::time::Duration::from_millis((frames as u64 * 1000 / rate as u64) + 100));
    let mut gate = GATE.lock().unwrap();
    if gate.playing.as_ref().is_some_and(|p| p.0 == client) {
        close(&client);
        gate.playing = None;
    }
    Ok(())
}

unsafe fn close(client: &IAudioClient) {
    let _ = client.Stop();
}

// Nothing is playing on the output, so it may be asleep.
unsafe fn is_silent(device: &IMMDevice) -> bool {
    match device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) {
        Ok(meter) => meter.GetPeakValue().map_or(true, |peak| peak <= 0.),
        Err(_) => true,
    }
}

struct Voice {
    start: f64,
    freq: f64,
    length: f64,
    gain: f64,
    decay: f64,
    partials: Partials,
    pan: f64,
    glide_from: f64,
    glide_time: f64,
}

const fn voice(start: f64, freq: f64, length: f64, gain: f64, decay: f64, partials: Partials) -> Voice {
    Voice { start, freq, length, gain, decay, partials, pan: 0., glide_from: 0., glide_time: 0. }
}

// Soft, low two-note chimes in the manner of the AirPods' own noise control tones. On rises a fifth (E4 to B4),
// Off falls back down it. Standard is one warm G4; Voice Isolation glides down into a pure A4 (focusing in); Wide
// Spectrum spreads C4, G4 and E5 across left, centre and right (opening up). Error is two low, muted taps.
fn score(cue: Cue) -> Vec<Voice> {
    match cue {
        Cue::On => vec![voice(0., 329.63, 0.34, 0.8, 0.2, WARM), voice(0.09, 493.88, 0.46, 0.85, 0.26, WARM)],
        Cue::Off => vec![voice(0., 493.88, 0.3, 0.7, 0.18, SOFT), voice(0.09, 329.63, 0.44, 0.8, 0.24, SOFT)],
        Cue::Standard => vec![voice(0., 392., 0.45, 0.9, 0.24, WARM)],
        Cue::VoiceIsolation => vec![Voice { glide_from: 587.33, glide_time: 0.09, ..voice(0., 440., 0.48, 0.9, 0.26, PURE) }],
        Cue::WideSpectrum => vec![
            voice(0., 261.63, 0.56, 0.55, 0.3, WARM),
            Voice { pan: -0.6, ..voice(0.05, 392., 0.52, 0.45, 0.28, WARM) },
            Voice { pan: 0.6, ..voice(0.1, 659.25, 0.48, 0.35, 0.24, WARM) },
        ],
        Cue::Error => vec![
            Voice { glide_from: 207.65, glide_time: 0.04, ..voice(0., 196., 0.16, 0.9, 0.07, THUD) },
            Voice { glide_from: 185., glide_time: 0.04, ..voice(0.14, 174.61, 0.22, 0.8, 0.09, THUD) },
        ],
    }
}

fn samples(cue: Cue, rate: i32) -> std::sync::Arc<Vec<f32>> {
    let mut rendered = RENDERED.lock().unwrap();
    if let Some(done) = rendered[cue as usize].as_ref().filter(|done| done.rate == rate) {
        return done.samples.clone();
    }
    let samples = std::sync::Arc::new(render(cue, rate));
    rendered[cue as usize] = Some(Rendering { rate, samples: samples.clone() });
    samples
}

// Interleaved float stereo at `rate`, peak-normalized to PEAK.
fn render(cue: Cue, rate: i32) -> Vec<f32> {
    let voices = score(cue);
    let end = voices.iter().map(|v| v.start + v.length).fold(0., f64::max);
    let frames = ((end + 0.02) * rate as f64) as usize;
    let mut left = vec![0f32; frames];
    let mut right = vec![0f32; frames];
    for v in &voices {
        mix(&mut left, &mut right, v, rate);
    }
    let peak = left.iter().zip(&right).fold(0f32, |p, (l, r)| p.max(l.abs().max(r.abs())));
    let scale = if peak > 0. { PEAK / peak } else { 0. };
    let mut samples = vec![0f32; frames * 2];
    for i in 0..frames {
        samples[2 * i] = left[i] * scale;
        samples[2 * i + 1] = right[i] * scale;
    }
    samples
}

// Sine partials with an 8 ms raised-cosine attack and an exponential decay (higher partials fade sooner), a 15 ms
// fade at the end so nothing clicks, an optional pitch glide into the note and an equal-power pan.
fn mix(left: &mut [f32], right: &mut [f32], v: &Voice, rate: i32) {
    const ATTACK: f64 = 0.008;
    const FADE: f64 = 0.015;
    use std::f64::consts::PI;
    let first = (v.start * rate as f64) as usize;
    let count = ((v.length * rate as f64) as usize).min(left.len().saturating_sub(first));
    let angle = (v.pan + 1.) * PI / 4.;
    let gain_left = angle.cos() * v.gain;
    let gain_right = angle.sin() * v.gain;
    let mut phases = vec![0f64; v.partials.len()];
    for n in 0..count {
        let t = n as f64 / rate as f64;
        let freq = if v.glide_time > 0. && t < v.glide_time {
            v.glide_from + (v.freq - v.glide_from) * (t / v.glide_time * PI / 2.).sin()
        } else {
            v.freq
        };
        let mut envelope = if t < ATTACK { 0.5 - 0.5 * (PI * t / ATTACK).cos() } else { 1. };
        let remaining = v.length - t;
        if remaining < FADE {
            envelope *= remaining / FADE;
        }
        let mut sample = 0.;
        for (p, &(ratio, level)) in v.partials.iter().enumerate() {
            phases[p] += 2. * PI * freq * ratio / rate as f64;
            sample += phases[p].sin() * level * (-t * (1. + 0.6 * (ratio - 1.)) / v.decay).exp();
        }
        sample *= envelope;
        left[first + n] += (sample * gain_left) as f32;
        right[first + n] += (sample * gain_right) as f32;
    }
}
