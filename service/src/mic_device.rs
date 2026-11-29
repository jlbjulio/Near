//! The Near microphone: a virtual USB Audio Class 1 capture device (mono 48 kHz 16-bit) for Windows' usbaudio driver,
//! named "<terminal> (<product>)" = "Headset (A2DP, <AirPods name>)", or "Headset (HD, ...)" for a model without the
//! stereo mic, whose mic is HD voice. The serial comes from the pair's address, so each pair has its own endpoint.
//! SET_INTERFACE 1 alt 1/0 = an app started/stopped recording.
use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Arc, LazyLock, Mutex, mpsc,
        atomic::{AtomicBool, AtomicI16, AtomicU8, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};

use crate::{
    engine::{lock, reg_subkeys},
    jitter::Jitter,
    log, radio_driver,
    urb::IsoResult,
    usb_ip,
    win_usb::{self, IsoPipe},
};

pub const VID: u16 = 0x1209;
// pid.codes shared test PID.
pub const PID: u16 = 0x0001;
const RATE: i32 = 48000;
// Feature unit 2 as Windows set it: mute, and volume in 1/256 dB (-60..0 dB) with its linear gain.
const MIN_VOLUME: i16 = -60 * 256;

// The shared jitter buffer (playout by the AirPods' clock, concealment). One for the service's lifetime: a mic is made
// per attach, and only one is attached at a time.
static JITTER: LazyLock<Jitter> = LazyLock::new(Jitter::new);

type CaptureChanged = Box<dyn Fn(bool) + Send + Sync>;

// One iso IN transfer waiting for its time.
struct Job {
    seq: u32,
    descriptors: Vec<u8>,
    packets: i32,
    due: Instant,
}

pub struct MicDevice {
    address: u64,
    name: String,
    hd: bool,
    product: String,
    serial: String,
    device: Vec<u8>,
    config: Vec<u8>,
    strings: HashMap<u8, Vec<u8>>,
    // Peaks of push and fill (in, out), which run on different threads.
    peaks: Mutex<(i32, i32)>,
    capturing: AtomicBool,
    muted: AtomicBool,
    volume: AtomicI16,
    // f32 bits of the linear gain.
    gain: AtomicU32,
    configuration: AtomicU8,
    alt: AtomicU8,
    capture_changed: Mutex<Option<CaptureChanged>>,
}

impl MicDevice {
    pub fn new(address: u64, name: &str, hd: bool) -> Arc<Self> {
        let product = format!("{}{}", if hd { "HD, " } else { "A2DP, " }, name.chars().take(100).collect::<String>());
        let serial = MicDevice::serial_of(address);
        let device = vec![
            18, 0x01, 0x10, 0x01, 0x00, 0x00, 0x00, 64, VID as u8, (VID >> 8) as u8, PID as u8, (PID >> 8) as u8, 0x00,
            0x01, 1, 2, 3, 1,
        ];
        let strings = HashMap::from([
            (0, usb_ip::ENGLISH_LANGUAGES.to_vec()),
            (1, usb_ip::string_descriptor("Near")),
            (2, usb_ip::string_descriptor(&product)),
            (3, usb_ip::string_descriptor(&serial)),
            (4, usb_ip::string_descriptor("Headset")),
        ]);
        #[rustfmt::skip]
        let mut config = vec![
            9, 0x02, 0, 0, 2, 1, 0, 0x80, 50,                        // configuration: 2 interfaces, bus powered
            9, 0x04, 0, 0, 0, 0x01, 0x01, 0x00, 0,                   // AC interface 0
            9, 0x24, 0x01, 0x00, 0x01, 39, 0, 1, 1,                  // AC header, wTotalLength 9+12+9+9 = 39, AS interface 1
            12, 0x24, 0x02, 1, 0x01, 0x02, 0, 1, 0x00, 0x00, 0, 4,   // input terminal 1: microphone, mono, iTerminal 4
            9, 0x24, 0x03, 3, 0x01, 0x01, 0, 2, 0,                   // output terminal 3: USB streaming, source FU 2
            9, 0x24, 0x06, 2, 1, 1, 0x03, 0x00, 0,                   // feature unit 2: mute + volume, source IT 1
            9, 0x04, 1, 0, 0, 0x01, 0x02, 0x00, 0,                   // AS interface 1 alt 0 (zero bandwidth)
            9, 0x04, 1, 1, 1, 0x01, 0x02, 0x00, 0,                   // AS interface 1 alt 1
            7, 0x24, 0x01, 3, 1, 0x01, 0x00,                         // AS general: terminal link 3, PCM
            11, 0x24, 0x02, 1, 1, 2, 16, 1, 0x80, 0xBB, 0x00,        // format type I: mono, 2 bytes, 16 bits, 48000 Hz
            9, 0x05, 0x81, 0x0D, 96, 0, 1, 0, 0,                     // iso IN endpoint 1, synchronous, 96 bytes every 1 ms
            7, 0x25, 0x01, 0x01, 0, 0, 0,                            // CS endpoint: sampling frequency control
        ];
        let total = (config.len() as u16).to_le_bytes();
        config[2..4].copy_from_slice(&total);
        Arc::new(Self {
            address,
            name: name.to_string(),
            hd,
            product,
            serial,
            device,
            config,
            strings,
            peaks: Mutex::new((0, 0)),
            capturing: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            volume: AtomicI16::new(0),
            gain: AtomicU32::new(1f32.to_bits()),
            configuration: AtomicU8::new(0),
            alt: AtomicU8::new(0),
            capture_changed: Mutex::new(None),
        })
    }

    pub fn address(&self) -> u64 {
        self.address
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn hd(&self) -> bool {
        self.hd
    }

    /// The USB product string: "A2DP, name" or "HD, name".
    pub fn product(&self) -> &str {
        &self.product
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    pub fn device(&self) -> &[u8] {
        &self.device
    }

    pub fn config(&self) -> &[u8] {
        &self.config
    }

    /// Sets the handler raised on the URB loop thread when an app starts (true) or stops (false) recording.
    pub fn set_capture_changed(&self, handler: CaptureChanged) {
        *lock(&self.capture_changed) = Some(handler);
    }

    pub fn capturing(&self) -> bool {
        self.capturing.load(Ordering::SeqCst)
    }

    pub fn serial_of(address: u64) -> String {
        format!("NEAR{address:012X}")
    }

    /// Queues PCM from the app (mono 48 kHz s16le) whose first sample is at `position` on the AirPods' clock. Dropped
    /// while no app records.
    pub fn push(&self, position: i64, pcm: &[u8]) {
        if !self.capturing() {
            return;
        }
        let samples: Vec<i16> = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        {
            let mut peaks = lock(&self.peaks);
            for &s in &samples {
                peaks.0 = peaks.0.max((s as i32).abs());
            }
        }
        JITTER.push(&samples, position);
    }

    /// Serves usbaudio's requests on the caller's thread until the connection ends.
    pub fn serve(self: &Arc<Self>, client: TcpStream) {
        let client = Arc::new(client);
        let write = Arc::new(Mutex::new(()));
        let pending = Arc::new(Mutex::new(HashSet::<u32>::new()));
        let (jobs, queued) = mpsc::channel::<Job>();
        // Dropped by the pacer as it ends, so the end can be awaited with a timeout.
        let (pacer_alive, pacer_gone) = mpsc::channel::<()>();
        let pacer = {
            let (mic, client, write, pending) = (self.clone(), client.clone(), write.clone(), pending.clone());
            thread::Builder::new().name("mic iso".into()).spawn(move || {
                let _alive = pacer_alive;
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                for job in queued {
                    wait_until(job.due);
                    if !lock(&pending).remove(&job.seq) {
                        continue; // unlinked
                    }
                    let result = mic.fill(&job.descriptors, job.packets);
                    let frame = usb_ip::ret_iso(
                        job.seq,
                        0,
                        start_frame_of(job.packets),
                        &job.descriptors,
                        job.packets,
                        true,
                        Some(&result),
                    );
                    if send(&client, &write, &frame).is_err() {
                        // Connection closed.
                        return;
                    }
                }
            })
        };
        let result = match pacer {
            Ok(_) => self.serve_loop(&client, &write, &pending, &jobs),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            log::info("mic", format!("USB/IP connection ended: {e}"));
        }
        drop(jobs);
        let _ = client.shutdown(Shutdown::Both);
        let _ = pacer_gone.recv_timeout(Duration::from_secs(1));
        self.configuration.store(0, Ordering::SeqCst);
        self.set_alt(0);
    }

    fn serve_loop(
        &self,
        client: &TcpStream,
        write: &Mutex<()>,
        pending: &Mutex<HashSet<u32>>,
        jobs: &mpsc::Sender<Job>,
    ) -> io::Result<()> {
        let mut next_due = Instant::now();
        let mut header = [0u8; 48];
        loop {
            (&*client).read_exact(&mut header)?;
            let cmd = usb_ip::u32(&header, 0);
            let seq = usb_ip::u32(&header, 4);
            let dir = usb_ip::u32(&header, 12);
            let ep = usb_ip::u32(&header, 16);
            if cmd == usb_ip::CMD_UNLINK {
                let unlinked = lock(pending).remove(&usb_ip::u32(&header, 20));
                send(client, write, &usb_ip::ret_unlink_frame(seq, if unlinked { usb_ip::ECONNRESET } else { 0 }))?;
                continue;
            }
            if cmd != usb_ip::CMD_SUBMIT {
                return Err(io::Error::other(format!("unknown USB/IP command {cmd}")));
            }
            let length = usb_ip::u32(&header, 24);
            let packets = usb_ip::u32(&header, 32);
            if !usb_ip::submit_size_ok(length, packets) {
                return Err(io::Error::other(format!("USB/IP request too large ({length} bytes, {packets} packets)")));
            }
            let mut out_data = vec![0u8; if dir == 0 && length > 0 { length as usize } else { 0 }];
            (&*client).read_exact(&mut out_data)?;
            let mut descriptors = Vec::new();
            if packets != usb_ip::NO_ISO && packets > 0 {
                descriptors = vec![0u8; 16 * packets as usize];
                (&*client).read_exact(&mut descriptors)?;
                if !usb_ip::iso_descriptors_ok(&descriptors, length) {
                    return Err(io::Error::other("USB/IP iso packets outside their transfer"));
                }
            }
            if ep == 0 {
                let (mut data, status) = self.control(&header[40..48], &out_data);
                if let Some(d) = &mut data {
                    d.truncate(length as usize);
                }
                let actual = if dir == 0 {
                    if status == 0 { out_data.len() as u32 } else { 0 }
                } else {
                    data.as_ref().map_or(0, |d| d.len() as u32)
                };
                let reply = if dir == 1 { data.as_deref().unwrap_or_default() } else { &[] };
                send(client, write, &usb_ip::ret(seq, status, actual, reply))?;
                continue;
            }
            if ep == 1 && dir == 1 && !descriptors.is_empty() {
                next_due = next_due.max(Instant::now()) + Duration::from_millis(packets as u64);
                lock(pending).insert(seq);
                let _ = jobs.send(Job { seq, descriptors, packets: packets as i32, due: next_due });
                continue;
            }
            send(client, write, &usb_ip::ret(seq, usb_ip::EPIPE, 0, &[]))?;
        }
    }

    // One iso IN transfer: every packet full (its CMD length) with PCM from the jitter buffer.
    fn fill(&self, descriptors: &[u8], packets: i32) -> IsoResult {
        let count = packets.max(0) as usize;
        let mut offsets = vec![0i32; count];
        let mut actual = vec![0i32; count];
        let mut total = 0i32;
        for i in 0..count {
            offsets[i] = total;
            actual[i] = usb_ip::u32(descriptors, (16 * i) + 4) as i32 & !1;
            total += actual[i];
        }
        let mut data = vec![0u8; total.max(0) as usize];
        if self.capturing() {
            let want = data.len() / 2;
            let mut pulled = vec![0f32; want];
            JITTER.pull(&mut pulled);
            let mut peaks = lock(&self.peaks);
            for (i, &v) in pulled.iter().enumerate() {
                let s = self.scale(v as i16);
                peaks.1 = peaks.1.max((s as i32).abs());
                data[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
            }
        }
        IsoResult { data, offsets, actual, status: vec![0; count] }
    }

    // Windows' mute and input volume for this mic (feature unit 2), applied to every sample sent.
    fn scale(&self, s: i16) -> i16 {
        let gain = f32::from_bits(self.gain.load(Ordering::SeqCst));
        if self.muted.load(Ordering::SeqCst) {
            0
        } else if gain == 1.0 {
            s
        } else {
            (s as f32 * gain) as i16
        }
    }

    // Returns (data, status): status 0 = OK, -32 = stall.
    fn control(&self, setup: &[u8], out_data: &[u8]) -> (Option<Vec<u8>>, i32) {
        let rt = setup[0];
        let req = setup[1];
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let index = u16::from_le_bytes([setup[4], setup[5]]);
        if rt & 0x60 == 0 {
            return match req {
                0x06 => match value >> 8 {
                    1 => (Some(self.device.clone()), 0),
                    2 => (Some(self.config.clone()), 0),
                    3 => match self.strings.get(&(value as u8)) {
                        Some(s) => (Some(s.clone()), 0),
                        None => (None, usb_ip::EPIPE),
                    },
                    _ => (None, usb_ip::EPIPE),
                },
                0x05 => (None, 0),
                0x09 => {
                    self.configuration.store(value as u8, Ordering::SeqCst);
                    self.set_alt(0);
                    (None, 0)
                }
                0x08 => (Some(vec![self.configuration.load(Ordering::SeqCst)]), 0),
                0x0B => {
                    if index == 1 {
                        self.set_alt(value as u8);
                        (None, 0)
                    } else if index == 0 && value == 0 {
                        (None, 0)
                    } else {
                        (None, usb_ip::EPIPE)
                    }
                }
                0x0A => (Some(vec![if index == 1 { self.alt.load(Ordering::SeqCst) } else { 0 }]), 0),
                0x00 => (Some(vec![0, 0]), 0),
                0x01 | 0x03 => (None, 0),
                _ => (None, usb_ip::EPIPE),
            };
        }
        let recipient = rt & 0x1F;
        if recipient == 0x02 && (value >> 8) == 0x01 && index as u8 == 0x81 {
            // Endpoint sampling frequency: only 48 kHz.
            if req == 0x01 {
                let rate = if out_data.len() >= 3 {
                    out_data[0] as i32 | ((out_data[1] as i32) << 8) | ((out_data[2] as i32) << 16)
                } else {
                    0
                };
                return if rate == RATE || rate == 0 { (None, 0) } else { (None, usb_ip::EPIPE) };
            }
            if matches!(req, 0x81..=0x83) {
                return (Some(vec![0x80, 0xBB, 0x00]), 0);
            }
            if req == 0x84 {
                return (Some(vec![1, 0, 0]), 0);
            }
        }
        if recipient == 0x01 && (index >> 8) == 2 {
            // Feature unit 2: mute, and volume -60..0 dB in 1 dB steps.
            let selector = value >> 8;
            if selector == 1 {
                if req == 0x01 && !out_data.is_empty() {
                    let muted = out_data[0] != 0;
                    self.muted.store(muted, Ordering::SeqCst);
                    log::info("mic", if muted { "muted" } else { "unmuted" });
                }
                return if req == 0x01 { (None, 0) } else { (Some(vec![self.muted.load(Ordering::SeqCst) as u8]), 0) };
            }
            if selector == 2 {
                if req == 0x01 && out_data.len() >= 2 {
                    let volume = i16::from_le_bytes([out_data[0], out_data[1]]).clamp(MIN_VOLUME, 0);
                    self.volume.store(volume, Ordering::SeqCst);
                    self.gain.store(10f32.powf(volume as f32 / 256.0 / 20.0).to_bits(), Ordering::SeqCst);
                    log::info("mic", format!("volume {} dB", one_decimal(volume as f32 / 256.0)));
                }
                if req == 0x01 {
                    return (None, 0);
                }
                let v = match req {
                    0x81 => self.volume.load(Ordering::SeqCst),
                    0x82 => MIN_VOLUME,
                    0x84 => 256,
                    _ => 0,
                };
                return (Some(v.to_le_bytes().to_vec()), 0);
            }
        }
        log::warn("mic", format!("stall: control rt=0x{rt:02X} req=0x{req:02X} v=0x{value:04X} i=0x{index:04X}"));
        (None, usb_ip::EPIPE)
    }

    fn set_alt(&self, alt: u8) {
        let was = self.capturing();
        self.alt.store(alt, Ordering::SeqCst);
        let now = self.configuration.load(Ordering::SeqCst) == 1 && alt == 1;
        if now == was {
            return;
        }
        let mut stats = String::new();
        if now {
            JITTER.reset();
            *lock(&self.peaks) = (0, 0);
        } else {
            let s = JITTER.stats();
            let (peak_in, peak_out) = *lock(&self.peaks);
            stats = format!(
                ": {} samples from the app, {} sent, {} of them concealment or silence (no PCM in time), {} dropouts concealed, {} arrived too late, delay {} ms; peak in {peak_in}, out {peak_out}",
                s.received, s.sent, s.concealed, s.dropouts, s.trimmed, s.delay_ms
            );
        }
        self.capturing.store(now, Ordering::SeqCst);
        log::info("mic", if now { "capture started".to_string() } else { format!("capture stopped{stats}") });
        if let Some(handler) = lock(&self.capture_changed).as_ref() {
            handler(now);
        }
    }

    /// Forgets Windows' device nodes of the mic with `serial`, so the next attach gets a fresh endpoint with the new
    /// name instead of Windows' cached one.
    pub fn forget_devnodes(serial: &str) {
        let parent = format!("{}\\{serial}", usb_device());
        // The detach is not instant: wait until Windows has unplugged the device (only hidden nodes are forgotten).
        for _ in 0..30 {
            if !radio_driver::is_present(&parent) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let removed = radio_driver::forget_hidden_subtree(&parent, true, false);
        log::info("mic", format!("forgot {removed} device nodes of {parent}"));
    }

    /// Forgets every pair's mic devnodes; Near serials only, as other devices may share the test ID.
    pub fn forget_all_devnodes() {
        for serial in reg_subkeys(&format!("SYSTEM\\CurrentControlSet\\Enum\\{}", usb_device())) {
            if serial.to_ascii_uppercase().starts_with("NEAR") {
                radio_driver::forget_hidden_subtree(&format!("{}\\{serial}", usb_device()), true, false);
            }
        }
    }
}

fn send(client: &TcpStream, write: &Mutex<()>, frame: &[u8]) -> io::Result<()> {
    let _write = lock(write);
    (&*client).write_all(frame)
}

// The frame a transfer that just ended started in, as a host controller reports it (frame numbers: see
// IsoPipe::now_frame); usbaudio dates captured audio by it (an echoed 0 makes recordings empty).
fn start_frame_of(packets: i32) -> u32 {
    (IsoPipe::now_frame() - packets as i64) as u32
}

fn wait_until(due: Instant) {
    loop {
        let left = due.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        // A high-resolution timer overshoots the last millisecond by under 1 ms, which the host's request queue absorbs;
        // spinning would cost CPU.
        win_usb::sleep_precise(Duration::from_millis((left.as_millis() as u64).max(1)));
    }
}

// At most one decimal, none when it is zero.
fn one_decimal(v: f32) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

fn usb_device() -> String {
    format!("USB\\VID_{VID:04X}&PID_{PID:04X}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(rt: u8, req: u8, value: u16, index: u16, length: u16) -> [u8; 8] {
        let mut s = [rt, req, 0, 0, 0, 0, 0, 0];
        s[2..4].copy_from_slice(&value.to_le_bytes());
        s[4..6].copy_from_slice(&index.to_le_bytes());
        s[6..8].copy_from_slice(&length.to_le_bytes());
        s
    }

    #[test]
    fn descriptors_are_well_formed() {
        let mic = MicDevice::new(0x20F4D4140E72, "AirPods Pro", false);
        assert_eq!(mic.serial(), "NEAR20F4D4140E72");
        assert_eq!(mic.product(), "A2DP, AirPods Pro");
        let (config, status) = mic.control(&setup(0x80, 0x06, 0x0200, 0, 255), &[]);
        let config = config.unwrap();
        assert_eq!(status, 0);
        // wTotalLength covers every descriptor, and the lengths chain to the end exactly.
        assert_eq!(u16::from_le_bytes([config[2], config[3]]) as usize, config.len());
        let mut at = 0;
        while at < config.len() {
            assert!(config[at] >= 2);
            at += config[at] as usize;
        }
        assert_eq!(at, config.len());
        // The AC header's wTotalLength: header + input terminal + output terminal + feature unit.
        assert_eq!(config[18 + 5], 9 + 12 + 9 + 9);
        let (product, _) = mic.control(&setup(0x80, 0x06, 0x0302, 0x0409, 255), &[]);
        assert_eq!(product.unwrap(), usb_ip::string_descriptor("A2DP, AirPods Pro"));
        assert_eq!(mic.control(&setup(0x80, 0x06, 0x0305, 0x0409, 255), &[]).1, usb_ip::EPIPE);
    }

    #[test]
    fn audio_class_requests() {
        let mic = MicDevice::new(1, "x", true);
        assert_eq!(mic.product(), "HD, x");
        // Endpoint sampling frequency: 48 kHz only.
        assert_eq!(mic.control(&setup(0x22, 0x01, 0x0100, 0x0081, 3), &[0x80, 0xBB, 0x00]).1, 0);
        assert_eq!(mic.control(&setup(0x22, 0x01, 0x0100, 0x0081, 3), &[0x44, 0xAC, 0x00]).1, usb_ip::EPIPE);
        assert_eq!(mic.control(&setup(0xA2, 0x81, 0x0100, 0x0081, 3), &[]).0.unwrap(), [0x80, 0xBB, 0x00]);
        // Feature unit 2 volume: minimum -60 dB, resolution 1 dB.
        assert_eq!(mic.control(&setup(0xA1, 0x82, 0x0200, 0x0200, 2), &[]).0.unwrap(), (-60i16 * 256).to_le_bytes());
        assert_eq!(mic.control(&setup(0xA1, 0x84, 0x0200, 0x0200, 2), &[]).0.unwrap(), 256i16.to_le_bytes());
        assert_eq!(mic.control(&setup(0xA1, 0x81, 0x0100, 0x0200, 1), &[]).0.unwrap(), [0]);
        assert_eq!(mic.control(&setup(0x81, 0x0A, 0, 1, 1), &[]).0.unwrap(), [0]);
    }

    #[test]
    fn fill_keeps_packets_whole_samples() {
        let mic = MicDevice::new(1, "x", false);
        let mut descriptors = vec![0u8; 32];
        usb_ip::p32(&mut descriptors, 4, 96);
        usb_ip::p32(&mut descriptors, 20, 97);
        let r = mic.fill(&descriptors, 2);
        assert_eq!(r.offsets, [0, 96]);
        assert_eq!(r.actual, [96, 96]);
        assert_eq!(r.data.len(), 192);
        // Not capturing: silence.
        assert!(r.data.iter().all(|&b| b == 0));
        assert_eq!(one_decimal(-12.5), "-12.5");
        assert_eq!(one_decimal(-60.0), "-60");
    }
}
