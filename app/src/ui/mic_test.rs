//! Mic test: records a few seconds from Near's virtual mic, as any app would (so the AirPods mic, the mode and the
//! model in use are what is heard), then plays it on Windows' default output.
use crate::{
    app_core::{log, native},
    ui::{
        mic_mute,
        tray_app::{TrayApp, off_ui, post_app},
    },
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IAudioRenderClient, WAVEFORMATEX,
        eMultimedia, eRender,
    },
    Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT,
    System::Com::CLSCTX_ALL,
};

pub const RECORD: Duration = Duration::from_secs(5);
// The mic starts when the first app records: until the AirPods' voice arrives the endpoint gives silence, which is
// not counted, up to this long.
const START_LIMIT: Duration = Duration::from_secs(4);
// The AirPods take about a second to go back from the mic to stereo, which would swallow the start.
const PLAYBACK_LEAD: Duration = Duration::from_millis(1200);
const RATE: u32 = 48000;
// 100 ns units.
const BUFFER: i64 = 5_000_000;
const POLL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub enum MicTestError {
    /// Near's mic is not there (the service is not running or no pair is attached).
    NoMic,
    Audio(windows::core::Error),
}

impl From<windows::core::Error> for MicTestError {
    fn from(e: windows::core::Error) -> Self {
        Self::Audio(e)
    }
}

impl TrayApp {
    /// The mic page's test: "micTest" messages carry the phase (recording, playing, then done, noMic or failed).
    pub(super) fn mic_test(self: &Rc<Self>) {
        if self.mic_testing.replace(true) {
            return;
        }
        self.post_mic_test("recording");
        let app = self.clone();
        off_ui(
            || run(|| post_app(|app| app.post_mic_test("playing"))),
            move |result| {
                app.mic_testing.set(false);
                let phase = match result {
                    Ok(()) => "done",
                    Err(MicTestError::NoMic) => "noMic",
                    Err(MicTestError::Audio(e)) => {
                        log::warn("mic", format!("mic test failed: error 0x{:08X}", e.code().0));
                        "failed"
                    }
                };
                app.post_mic_test(phase);
            },
        );
    }

    fn post_mic_test(&self, phase: &str) {
        self.post_main(self.message("micTest", |w| w.write_string("phase", phase)));
    }
}

/// Records, calls `recorded`, plays back. Blocking for about 12 s: off the UI thread.
pub fn run(recorded: impl FnOnce()) -> Result<(), MicTestError> {
    native::ensure_mta()?;
    let Some(mic) = mic_mute::find_near_mic()? else {
        return Err(MicTestError::NoMic);
    };
    let samples = record(&mic)?;
    recorded();
    std::thread::sleep(PLAYBACK_LEAD);
    let output = native::create_enumerator().and_then(|e| unsafe { e.GetDefaultAudioEndpoint(eRender, eMultimedia) })?;
    play(&output, &samples)?;
    Ok(())
}

// 32-bit float mono at 48 kHz; Windows converts from and to the device formats.
fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 1,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn open(device: &windows::Win32::Media::Audio::IMMDevice) -> windows::core::Result<IAudioClient> {
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = format();
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER,
            0,
            &format,
            None,
        )?;
        Ok(client)
    }
}

fn record(mic: &windows::Win32::Media::Audio::IMMDevice) -> windows::core::Result<Vec<f32>> {
    let wanted = (RATE as u64 * RECORD.as_millis() as u64 / 1000) as usize;
    let mut samples: Vec<f32> = Vec::with_capacity(wanted);
    unsafe {
        let client = open(mic)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let started = Instant::now();
        let result = (|| -> windows::core::Result<()> {
            while samples.len() < wanted {
                // A stream that never delivers packets would keep the test running forever.
                if started.elapsed() > RECORD + START_LIMIT + Duration::from_secs(3) {
                    return Err(windows::core::Error::from(windows::Win32::Foundation::ERROR_TIMEOUT.to_hresult()));
                }
                std::thread::sleep(POLL);
                while capture.GetNextPacketSize()? > 0 {
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    let packet: &[f32] =
                        if silent || data.is_null() { &[] } else { std::slice::from_raw_parts(data as *const f32, frames as usize) };
                    let voice = packet.iter().any(|s| *s != 0.);
                    if !samples.is_empty() || voice || started.elapsed() >= START_LIMIT {
                        if packet.is_empty() {
                            samples.resize(samples.len() + frames as usize, 0.);
                        } else {
                            samples.extend_from_slice(packet);
                        }
                    }
                    capture.ReleaseBuffer(frames)?;
                }
            }
            Ok(())
        })();
        let _ = client.Stop();
        result?;
    }
    samples.truncate(wanted);
    Ok(samples)
}

fn play(output: &windows::Win32::Media::Audio::IMMDevice, samples: &[f32]) -> windows::core::Result<()> {
    unsafe {
        let client = open(output)?;
        let render: IAudioRenderClient = client.GetService()?;
        let size = client.GetBufferSize()? as usize;
        let mut written = 0;
        let mut started = false;
        let result = (|| -> windows::core::Result<()> {
            while written < samples.len() {
                let free = size - client.GetCurrentPadding()? as usize;
                let count = free.min(samples.len() - written);
                if count > 0 {
                    let buffer = render.GetBuffer(count as u32)?;
                    std::slice::from_raw_parts_mut(buffer as *mut f32, count).copy_from_slice(&samples[written..written + count]);
                    render.ReleaseBuffer(count as u32, 0)?;
                    written += count;
                }
                if !started {
                    client.Start()?;
                    started = true;
                }
                std::thread::sleep(POLL);
            }
            while client.GetCurrentPadding()? > 0 {
                std::thread::sleep(POLL);
            }
            Ok(())
        })();
        let _ = client.Stop();
        result
    }
}
