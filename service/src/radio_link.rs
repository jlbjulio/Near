//! The Bluetooth adapter as usbip-win2 sees it: runs Windows' USB/IP requests on the WinUSB-bound radio, one worker per
//! pipe (in-order completion, as on a real host controller). HCI events and ACL data go through `HciProxy`.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering},
    },
    thread::{self, JoinHandle, ThreadId},
    time::{Duration, Instant},
};

use windows::Win32::System::{
    SystemInformation::GetTickCount64,
    Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL},
};

use crate::{
    hci_proxy::HciProxy,
    hci_proxy_voice::VoiceLinkInfo,
    log,
    urb::{IsoResult, Urb},
    usb_ip,
    win_usb::{IsoDone, IsoPipe, WinUsbDevice},
};

// mSBC frame of silence (57 bytes; ffmpeg sbc -msbc of 16 kHz zeros) and the H2 header's sequence bytes.
const MSBC_SILENCE: [u8; 57] = [
    0xAD, 0x00, 0x00, 0xC5, 0x00, 0x00, 0x00, 0x00, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD,
    0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD,
    0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6C,
];
const H2_SEQUENCE: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];

// How long Windows' driver setup may take after it first configured the virtual adapter.
const SETUP_MS: i64 = 30_000;

// HD voice: our own voice link streams on the call audio interface while Windows has none. Each SCO packet in is
// answered with one out, keeping the controller's rate and timing; 2-frame IN URBs space sparse transparent packets
// evenly, while CVSD's PCM fills every frame in one continuous OUT stream.
const TRANSPARENT_URBS: usize = 8;
const TRANSPARENT_FRAMES: i32 = 2;
const CVSD_URBS: usize = 8;
const CVSD_FRAMES: i32 = 8;
// CVSD's SCO packets carry 48 bytes of PCM (3 frames with the header); the OUT stream starts that many ahead.
const CVSD_PACKET_BYTES: u8 = 48;
const CVSD_LEAD_PACKETS: i32 = 4;
// Failed IN URBs in a row after which the voice stream gives up.
const MAX_VOICE_FAILURES: i32 = 20;

// Distinct vendor writes logged per session; a driver writing many registers would otherwise fill the log.
const MAX_LOGGED_VENDOR_WRITES: usize = 64;

// Windows reads HCI events without a pause: once its request for them was answered, the next one arrives within
// milliseconds. None for this long (or a reply it does not take, or a request not handled, for this long) means the
// USB/IP connection stopped: every Bluetooth device then stays "connected" and dead until the virtual adapter is
// plugged in again.
const STALL_MS: i64 = 10_000;
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
// A link still running this long after its connection was closed has a thread stuck for good: the process ends and
// the service's recovery starts it again.
const STUCK_EXIT: Duration = Duration::from_secs(30);

// What the request loop is doing, for the stall's log line.
const WAITING: u8 = 0;
const UNLINKING: u8 = 1;
const READING: u8 = 2;
const COMMAND: u8 = 3;
const SET_INTERFACE: u8 = 4;
const CALL_AUDIO: u8 = 5;
const QUEUEING: u8 = 6;

#[derive(Debug, PartialEq)]
enum VendorAction {
    AnswerWrite,
    RewriteRead,
    Forward,
}

/// What happens to a control request. Vendor writes (any vendor OUT: recipient, request, length or wIndex aside) never
/// reach the chip and are answered as done: sent to it, a MediaTek register write (0x42/0x02, address 0x70002610 in
/// wValue:wIndex) hung the adapter until it fell off USB. Vendor reads go to the chip; MediaTek's register read over the
/// USB hardware path (0xC2/0x01 to an endpoint that does not exist, which WinUSB refuses for most addresses) becomes the
/// plain register read 0xC0/0x63 of the same address.
fn vendor_action(rt: u8, req: u8, length: u32, index_is_endpoint: bool) -> VendorAction {
    if rt & 0x60 != 0x40 {
        return VendorAction::Forward;
    }
    if rt & 0x80 == 0 {
        return VendorAction::AnswerWrite;
    }
    if rt == 0xC2 && req == 0x01 && length == 4 && !index_is_endpoint {
        return VendorAction::RewriteRead;
    }
    VendorAction::Forward
}

/// Milliseconds since boot.
fn tick_count64() -> i64 {
    unsafe { GetTickCount64() as i64 }
}

/// Convert.ToHexString.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// The iso lock: reentrant (IsoPipe::submit completes a failed URB on the caller's thread, back into
/// `ret_iso`/`on_voice_iso`, and `start_voice_locked` calls `close_iso`), with timed try-enter.
struct ReentrantLock {
    owner: Mutex<(Option<ThreadId>, usize)>,
    freed: Condvar,
}

struct ReentrantGuard<'a>(&'a ReentrantLock);

impl ReentrantLock {
    fn new() -> Self {
        Self { owner: Mutex::new((None, 0)), freed: Condvar::new() }
    }

    fn enter(&self) -> ReentrantGuard<'_> {
        self.acquire(None).expect("an untimed enter always succeeds")
    }

    fn try_enter(&self) -> Option<ReentrantGuard<'_>> {
        self.acquire(Some(Instant::now()))
    }

    fn try_enter_for(&self, timeout: Duration) -> Option<ReentrantGuard<'_>> {
        self.acquire(Some(Instant::now() + timeout))
    }

    fn acquire(&self, deadline: Option<Instant>) -> Option<ReentrantGuard<'_>> {
        let me = thread::current().id();
        let mut s = self.owner.lock().unwrap();
        loop {
            match s.0 {
                None => {
                    *s = (Some(me), 1);
                    return Some(ReentrantGuard(self));
                }
                Some(owner) if owner == me => {
                    s.1 += 1;
                    return Some(ReentrantGuard(self));
                }
                Some(_) => {}
            }
            match deadline {
                None => s = self.freed.wait(s).unwrap(),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return None;
                    }
                    s = self.freed.wait_timeout(s, d - now).unwrap().0;
                }
            }
        }
    }
}

impl Drop for ReentrantGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.0.owner.lock().unwrap();
        s.1 -= 1;
        if s.1 == 0 {
            s.0 = None;
            self.0.freed.notify_one();
        }
    }
}

/// A pipe worker's queue of URBs.
struct PipeQueue {
    items: Mutex<(VecDeque<Arc<Urb>>, bool)>,
    ready: Condvar,
}

impl PipeQueue {
    fn new() -> Self {
        Self { items: Mutex::new((VecDeque::new(), false)), ready: Condvar::new() }
    }

    // After complete_adding the URB is dropped.
    fn add(&self, u: Arc<Urb>) {
        let mut s = self.items.lock().unwrap();
        if s.1 {
            return;
        }
        s.0.push_back(u);
        self.ready.notify_one();
    }

    fn complete_adding(&self) {
        self.items.lock().unwrap().1 = true;
        self.ready.notify_all();
    }

    fn is_completed(&self) -> bool {
        let s = self.items.lock().unwrap();
        s.1 && s.0.is_empty()
    }

    /// None after `timeout` (None = no limit), or once completed and empty.
    fn try_take(&self, timeout: Option<Duration>) -> Option<Arc<Urb>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut s = self.items.lock().unwrap();
        loop {
            if let Some(u) = s.0.pop_front() {
                return Some(u);
            }
            if s.1 {
                return None;
            }
            match deadline {
                None => s = self.ready.wait(s).unwrap(),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return None;
                    }
                    s = self.ready.wait_timeout(s, d - now).unwrap().0;
                }
            }
        }
    }
}

/// Windows' requests for HCI events: how many wait for one, and when the last was answered with none left waiting
/// (0 = one waits, Windows cancelled its last one, or it never asked).
#[derive(Default)]
struct EventRequests {
    waiting: i32,
    answered_at: i64,
}

impl EventRequests {
    fn asked(&mut self) {
        self.waiting += 1;
        self.answered_at = 0;
    }

    // `answered`: it got an event. A cancelled or failed one says nothing: Windows stops asking on its own then
    // (sleep, the adapter turned off).
    fn done(&mut self, answered: bool, now: i64) {
        self.waiting = (self.waiting - 1).max(0);
        if self.waiting == 0 {
            self.answered_at = if answered { now } else { 0 };
        }
    }

    // How long Windows has not asked again since its last request was answered; 0 while one waits or it stopped
    // asking on its own.
    fn silent_ms(&self, now: i64) -> i64 {
        if self.answered_at == 0 { 0 } else { now - self.answered_at }
    }
}

/// Fields under the iso lock. The mutex is only for Rust: it is taken briefly while holding `iso_lock`, never across a
/// call that may come back here (IsoPipe submit or close).
#[derive(Default)]
struct IsoState {
    // Call audio ended since the last SET_INTERFACE, and iso pipes whose open failure was already logged for the
    // current alternate setting.
    call_audio_ended: bool,
    iso_open_failed: HashSet<u8>,
    iso_pipes: HashMap<u8, Arc<IsoPipe>>,
    // Per alternate setting: our silence packets so far, and the SCO packet header being parsed from the incoming
    // stream (whether Windows sent any call audio out is `RadioLink::windows_sends_out`).
    silence_packets: i64,
    sco_in_header: [u8; 3],
    sco_in_have: usize,
    sco_in_skip: usize,
    silence_sequence: usize,
    voice: Option<Arc<VoiceLinkInfo>>,
    // The session ended; the interface our link streams on.
    voice_closed: bool,
    voice_interface: usize,
    voice_in: Option<Arc<IsoPipe>>,
    voice_out: Option<Arc<IsoPipe>>,
    // CVSD: the OUT stream's lead of silence goes with its first write.
    voice_lead_due: bool,
}

/// Iso completion thread of the voice IN pipe only: the SCO packet being parsed, failed IN URBs in a row, and per voice
/// link the SCO packets by packet status flag (0 good, 1 possibly invalid, 2 no data, 3 partly lost) and bytes.
struct VoiceParse {
    header: [u8; 3],
    header_have: usize,
    packet: [u8; 255],
    packet_have: usize,
    remaining: usize,
    failures: i32,
    status: [i64; 4],
    bytes: i64,
}

impl VoiceParse {
    // Lost data: the SCO packet being parsed is dropped and the next one starts anew.
    fn drop_packet(&mut self) {
        self.header_have = 0;
        self.packet_have = 0;
        self.remaining = 0;
    }
}

fn same_info(a: &Option<Arc<VoiceLinkInfo>>, b: &Option<Arc<VoiceLinkInfo>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

// Two voice links are the same when every value is.
fn equal_info(a: &Option<Arc<VoiceLinkInfo>>, b: &VoiceLinkInfo) -> bool {
    a.as_ref().is_some_and(|a| a.handle == b.handle && a.tx_length == b.tx_length && a.transparent == b.transparent)
}

pub struct RadioLink {
    me: Weak<RadioLink>,
    client: TcpStream,
    device: Arc<WinUsbDevice>,
    hci: Arc<HciProxy>,
    write: Mutex<()>,
    queues: Mutex<HashMap<u8, Arc<PipeQueue>>>,
    live: Mutex<HashMap<u32, Arc<Urb>>>,
    iso_lock: ReentrantLock,
    iso: Mutex<IsoState>,
    // Written under the iso lock, read without it.
    windows_sends_out: AtomicBool,
    event_pipe: u8,
    acl_in: u8,
    acl_out: u8,
    workers: Mutex<Vec<JoinHandle<()>>>,
    lost: AtomicBool,
    // When Windows first configured the virtual adapter (0 = not configured).
    configured_at: AtomicI64,
    // MediaTek register reads were answered in place (logged once).
    uhw_logged: AtomicBool,
    // Vendor writes answered in place, by setup packet (each logged once).
    vendor_writes_logged: Mutex<HashSet<u64>>,
    reset_requested: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
    on_stall: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    // Windows' HCI commands that arrived, and those the control worker got to (sent or cancelled).
    commands_arrived: AtomicI64,
    commands_run: AtomicI64,
    // The proxy's latest link (any thread).
    voice_wanted: Mutex<Option<Arc<VoiceLinkInfo>>>,
    voice_parse: Mutex<VoiceParse>,
    // The stall watch: Windows' requests for events, the reply being written (0 = none) and the last one written, what
    // the request loop does and since when, the PC asleep, the connection closed for a stall, and `run` done.
    events: Mutex<EventRequests>,
    sending_since: AtomicI64,
    replied_at: AtomicI64,
    loop_stage: AtomicU8,
    loop_since: AtomicI64,
    asleep: AtomicBool,
    stalled: AtomicBool,
    ended: AtomicBool,
}

impl RadioLink {
    pub fn new(client: TcpStream, device: Arc<WinUsbDevice>, hci: Arc<HciProxy>) -> Arc<Self> {
        let (event_pipe, acl_in, acl_out) = find_hci_pipes(device.config_descriptor());
        log::info("radio", format!("HCI pipes: events 0x{event_pipe:02X}, ACL in 0x{acl_in:02X}, ACL out 0x{acl_out:02X}"));
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            client,
            device,
            hci,
            write: Mutex::new(()),
            queues: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
            iso_lock: ReentrantLock::new(),
            iso: Mutex::new(IsoState { voice_interface: 1, ..Default::default() }),
            windows_sends_out: AtomicBool::new(false),
            event_pipe,
            acl_in,
            acl_out,
            workers: Mutex::new(Vec::new()),
            lost: AtomicBool::new(false),
            configured_at: AtomicI64::new(0),
            uhw_logged: AtomicBool::new(false),
            vendor_writes_logged: Mutex::new(HashSet::new()),
            reset_requested: Mutex::new(Vec::new()),
            on_stall: Mutex::new(None),
            commands_arrived: AtomicI64::new(0),
            commands_run: AtomicI64::new(0),
            voice_wanted: Mutex::new(None),
            voice_parse: Mutex::new(VoiceParse {
                header: [0; 3],
                header_have: 0,
                packet: [0; 255],
                packet_have: 0,
                remaining: 0,
                failures: 0,
                status: [0; 4],
                bytes: 0,
            }),
            events: Mutex::new(EventRequests::default()),
            sending_since: AtomicI64::new(0),
            replied_at: AtomicI64::new(0),
            loop_stage: AtomicU8::new(WAITING),
            loop_since: AtomicI64::new(tick_count64()),
            asleep: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        })
    }

    /// Adds a handler for: Windows' driver reset the virtual adapter, so the real one must be reset too. Raised on the
    /// control pipe worker before the request is answered: handlers must return at once.
    pub fn add_reset_requested(&self, handler: Arc<dyn Fn() + Send + Sync>) {
        self.reset_requested.lock().unwrap().push(handler);
    }

    /// Sets what runs on the stall watch's thread when Windows' side of the connection stopped (see STALL_MS), before
    /// the connection is closed.
    pub fn set_on_stall(&self, handler: Box<dyn Fn() + Send + Sync>) {
        *self.on_stall.lock().unwrap() = Some(handler);
    }

    /// Set once a WinUSB transfer failed because the radio is gone.
    pub fn device_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Set once the connection was closed because Windows' side of it stopped (see STALL_MS).
    pub fn stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst)
    }

    /// The PC goes to sleep or woke up. Asleep, Windows stops asking for events, which is no stall; after the wake it
    /// gets the whole STALL_MS again.
    pub fn set_asleep(&self, asleep: bool) {
        if !asleep {
            let mut events = self.events.lock().unwrap();
            if events.answered_at != 0 {
                events.answered_at = tick_count64();
            }
        }
        self.asleep.store(asleep, Ordering::SeqCst);
    }

    fn state(&self) -> MutexGuard<'_, IsoState> {
        self.iso.lock().unwrap()
    }

    fn at(&self, stage: u8) {
        self.loop_stage.store(stage, Ordering::SeqCst);
        self.loop_since.store(tick_count64(), Ordering::SeqCst);
    }

    // One of Windows' requests for HCI events is over. Called before its reply goes out: the next request can follow
    // the reply at once.
    fn event_request_done(&self, answered: bool) {
        self.events.lock().unwrap().done(answered, tick_count64());
    }

    // Every WATCH_INTERVAL until the link ended: Windows' side stopped (see STALL_MS) closes the USB/IP connection,
    // which ends the session, and the engine starts the next one on a virtual adapter plugged in again.
    fn watch(link: Weak<RadioLink>) {
        loop {
            thread::sleep(WATCH_INTERVAL);
            let Some(link) = link.upgrade() else { return };
            if link.ended.load(Ordering::SeqCst) {
                return;
            }
            if link.asleep.load(Ordering::SeqCst) {
                continue;
            }
            let now = tick_count64();
            let silent = link.events.lock().unwrap().silent_ms(now);
            let sending = link.sending_since.load(Ordering::SeqCst);
            let stage = link.loop_stage.load(Ordering::SeqCst);
            let why = if silent > STALL_MS {
                format!("Windows asked for no HCI events for {silent} ms after its last request for them was answered")
            } else if sending != 0 && now - sending > STALL_MS {
                format!("Windows has not taken a reply for {} ms", now - sending)
            } else if stage != WAITING && now - link.loop_since.load(Ordering::SeqCst) > STALL_MS {
                // Every step of the request loop but the wait for a request takes milliseconds, 2 s at most.
                "the request loop is stuck".to_string()
            } else {
                continue;
            };
            let stage = match stage {
                WAITING => "waits for a request",
                UNLINKING => "unlinks a request",
                READING => "reads a request's data",
                COMMAND => "passes an HCI command to the proxy",
                SET_INTERFACE => "sets an interface",
                CALL_AUDIO => "submits call audio",
                _ => "queues a request",
            };
            let replied = link.replied_at.load(Ordering::SeqCst);
            log::warn(
                "radio",
                format!(
                    "{why}: closing the USB/IP connection, so the virtual adapter is plugged in again (the request loop \
                     {stage} since {} ms, last reply {}, {} requests pending, command unanswered for {} ms)",
                    now - link.loop_since.load(Ordering::SeqCst),
                    if replied == 0 { "none".to_string() } else { format!("{} ms ago", now - replied) },
                    link.live.lock().unwrap().len(),
                    link.hci.unanswered_ms()
                ),
            );
            link.stalled.store(true, Ordering::SeqCst);
            if let Some(handler) = link.on_stall.lock().unwrap().as_ref() {
                handler();
            }
            link.dispose();
            let closed = Instant::now();
            while !link.ended.load(Ordering::SeqCst) {
                if closed.elapsed() > STUCK_EXIT {
                    log::warn("radio", "the link did not end after its connection was closed: ending the service process");
                    log::flush();
                    std::process::exit(1);
                }
                thread::sleep(Duration::from_millis(250));
            }
            return;
        }
    }

    /// Serves Windows' requests on the caller's thread until the device is detached, lost or disposed.
    pub fn run(&self) {
        let watched = self.me.clone();
        let _ = thread::Builder::new().name("stall watch".into()).spawn(move || RadioLink::watch(watched));
        let me = self.me.clone();
        self.hci.set_sender(Some(Box::new(move |urb: Arc<Urb>| {
            if let Some(link) = me.upgrade() {
                link.send_internal(urb);
            }
        })));
        let me = self.me.clone();
        self.hci.set_command_sender(Some(Box::new(move |command: &[u8]| {
            if let Some(link) = me.upgrade() {
                link.send_own_command(command);
            }
        })));
        let me = self.me.clone();
        self.hci.set_call_audio_ended(Some(Box::new(move || {
            if let Some(link) = me.upgrade() {
                link.on_call_audio_ended();
            }
        })));
        let me = self.me.clone();
        self.hci.set_call_audio_started(Some(Box::new(move || {
            if let Some(link) = me.upgrade() {
                link.on_call_audio_started();
            }
        })));
        let me = self.me.clone();
        self.hci.set_voice_link_changed(Some(Box::new(move |info: Option<Arc<VoiceLinkInfo>>| {
            if let Some(link) = me.upgrade() {
                link.on_voice_link_changed(info);
            }
        })));
        if let Err(e) = self.run_loop() {
            log::info("radio", format!("USB/IP connection ended: {e}"));
        }
        self.hci.set_voice_link_changed(None);
        self.hci.set_call_audio_started(None);
        self.hci.set_call_audio_ended(None);
        self.hci.set_command_sender(None);
        self.hci.set_sender(None);
        self.stop();
        self.ended.store(true, Ordering::SeqCst);
    }

    /// Closes the USB/IP connection: `run` ends. Any thread.
    pub fn dispose(&self) {
        let _ = self.client.shutdown(Shutdown::Both);
    }

    fn run_loop(&self) -> io::Result<()> {
        let mut header = [0u8; 48];
        loop {
            self.at(WAITING);
            (&self.client).read_exact(&mut header)?;
            let cmd = usb_ip::u32(&header, 0);
            let seq = usb_ip::u32(&header, 4);
            let dir = usb_ip::u32(&header, 12);
            let ep = usb_ip::u32(&header, 16);
            if cmd == usb_ip::CMD_UNLINK {
                self.at(UNLINKING);
                self.unlink(seq, usb_ip::u32(&header, 20))?;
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
            self.at(READING);
            let data = if dir == 0 && length > 0 { self.read_n(length as usize)? } else { Vec::new() };
            let pipe = (ep | if dir == 1 { 0x80 } else { 0 }) as u8;
            if packets != usb_ip::NO_ISO && packets > 0 {
                let descriptors = self.read_n(16 * packets as usize)?;
                if !usb_ip::iso_descriptors_ok(&descriptors, length) {
                    return Err(io::Error::other("USB/IP iso packets outside their transfer"));
                }
                let iu = Arc::new(Urb {
                    seq,
                    pipe,
                    is_in: dir == 1,
                    length,
                    data,
                    iso_descriptors: Some(descriptors),
                    packets: packets as i32,
                    start_frame: usb_ip::u32(&header, 28),
                    ..Default::default()
                });
                self.at(CALL_AUDIO);
                self.submit_iso(iu);
                continue;
            }
            let urb = if ep == 0 {
                // Control: data = 8-byte setup + OUT data.
                let mut with_setup = vec![0u8; 8 + data.len()];
                with_setup[..8].copy_from_slice(&header[40..48]);
                with_setup[8..].copy_from_slice(&data);
                let mut held = false;
                if header[40] == 0x20 {
                    self.at(COMMAND);
                    self.hci.rewrite_command(&mut with_setup[8..]);
                    held = self.hci.on_command(&data);
                    self.commands_arrived.fetch_add(1, Ordering::SeqCst);
                }
                Arc::new(Urb { seq, pipe: 0, is_in: dir == 1, length, data: with_setup, held, ..Default::default() })
            } else {
                Arc::new(Urb { seq, pipe, is_in: dir == 1, length, data, ..Default::default() })
            };
            self.live.lock().unwrap().insert(seq, urb.clone());
            if ep == 0 && header[40] == 0x01 && header[41] == 0x0B {
                // SET_INTERFACE runs here, before the iso URBs Windows sends right after it: queued behind other control
                // transfers it would come too late, and the first call audio URBs would fail without bandwidth.
                self.at(SET_INTERFACE);
                self.execute(0, &urb)?;
                continue;
            }
            self.at(QUEUEING);
            if urb.pipe == self.event_pipe {
                self.events.lock().unwrap().asked();
            }
            self.queue(urb.pipe).add(urb);
        }
    }

    fn read_n(&self, n: usize) -> io::Result<Vec<u8>> {
        let mut b = vec![0u8; n];
        (&self.client).read_exact(&mut b)?;
        Ok(b)
    }

    fn send(&self, frame: &[u8]) -> io::Result<()> {
        let _write = self.write.lock().unwrap();
        self.sending_since.store(tick_count64(), Ordering::SeqCst);
        let sent = (&self.client).write_all(frame);
        self.replied_at.store(tick_count64(), Ordering::SeqCst);
        self.sending_since.store(0, Ordering::SeqCst);
        sent
    }

    fn unlink(&self, seq: u32, victim: u32) -> io::Result<()> {
        let found = self.live.lock().unwrap().get(&victim).cloned();
        let Some(u) = found else {
            return self.send(&usb_ip::ret_unlink_frame(seq, 0));
        };
        if u.iso_descriptors.is_some() {
            u.cancelled.store(true, Ordering::SeqCst);
            {
                let _iso = self.iso_lock.enter();
                let ip = self.state().iso_pipes.get(&u.pipe).cloned();
                if let Some(ip) = ip {
                    ip.cancel(&u);
                }
            }
            return self.send(&usb_ip::ret_unlink_frame(seq, usb_ip::ECONNRESET));
        }
        let completed = u.completed.lock().unwrap();
        if *completed {
            // Its RET_SUBMIT already went out: nothing to unlink.
            return self.send(&usb_ip::ret_unlink_frame(seq, 0));
        }
        u.cancelled.store(true, Ordering::SeqCst);
        // Only while this transfer runs (completed is set before the pipe's next one starts).
        if u.running.load(Ordering::SeqCst) && u.pipe != 0 {
            if let Some(iface) = self.device.try_get_pipe_interface(u.pipe) {
                self.device.abort(iface, u.pipe);
            }
        }
        let sent = self.send(&usb_ip::ret_unlink_frame(seq, usb_ip::ECONNRESET));
        drop(completed);
        sent
    }

    // The service's own ACL packets join Windows' on the ACL OUT pipe, in order.
    fn send_internal(&self, urb: Arc<Urb>) {
        self.queue(self.acl_out).add(urb);
    }

    // The service's own HCI command (opcode, length, parameters) goes through the control pipe worker, between Windows'.
    fn send_own_command(&self, command: &[u8]) {
        let mut data = vec![0u8; 8 + command.len()];
        data[0] = 0x20;
        data[6..8].copy_from_slice(&(command.len() as u16).to_le_bytes());
        data[8..].copy_from_slice(command);
        self.queue(0).add(Arc::new(Urb {
            pipe: 0,
            internal: true,
            data,
            length: command.len() as u32,
            ..Default::default()
        }));
    }

    // Waits (up to 1 s) for Windows' command at the controller to be answered, then sends ours; its events never reach
    // Windows. One still queued behind ours is not waited for: Windows only sends it once its previous one was answered.
    fn execute_own_command(&self, u: &Urb) {
        let mut i = 0;
        while ((self.hci.unanswered_ms() > 0
            && self.commands_arrived.load(Ordering::SeqCst) == self.commands_run.load(Ordering::SeqCst))
            || self.hci.own_command_pending())
            && i < 50
        {
            thread::sleep(Duration::from_millis(20));
            i += 1;
        }
        let opcode = u16::from_le_bytes([u.data[8], u.data[9]]);
        self.hci.own_command_sent(opcode);
        let mut buffer = u.data[8..].to_vec();
        let (error, _) = self.device.control(u64::from_le_bytes(u.data[..8].try_into().unwrap()), &mut buffer);
        if error != 0 {
            self.hci.own_command_failed(opcode);
            self.note_error(error);
            log::warn("radio", format!("own HCI command 0x{opcode:04X} not sent, Win32 error {error}"));
        }
    }

    fn queue(&self, pipe: u8) -> Arc<PipeQueue> {
        let mut queues = self.queues.lock().unwrap();
        if let Some(q) = queues.get(&pipe) {
            return q.clone();
        }
        let q = Arc::new(PipeQueue::new());
        queues.insert(pipe, q.clone());
        self.start_worker(pipe, q.clone());
        q
    }

    fn start_worker(&self, pipe: u8, q: Arc<PipeQueue>) {
        let Some(link) = self.me.upgrade() else { return };
        let high = pipe == self.event_pipe || pipe == self.acl_in || pipe == self.acl_out;
        let spawned = thread::Builder::new().name(format!("pipe {pipe:02X}")).spawn(move || {
            if high {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
            }
            link.work(pipe, &q);
        });
        if let Ok(t) = spawned {
            self.workers.lock().unwrap().push(t);
        }
    }

    fn work(&self, pipe: u8, q: &PipeQueue) {
        // An error means the connection closed: the link is stopping.
        let _ = self.work_loop(pipe, q);
    }

    fn work_loop(&self, pipe: u8, q: &PipeQueue) -> io::Result<()> {
        let mut deferred: VecDeque<Arc<Urb>> = VecDeque::new();
        // Own packets deferred since the last log line: at most one line a minute.
        let mut deferrals = 0;
        let mut deferrals_since = tick_count64();
        while !q.is_completed() {
            let Some(u) = q.try_take(if deferred.is_empty() { None } else { Some(Duration::from_millis(50)) }) else {
                self.flush_deferred(&mut deferred);
                continue;
            };
            if u.internal && pipe == 0 {
                self.execute_own_command(&u);
                continue;
            }
            if u.internal {
                // Ours wait without blocking Windows' packets: while Windows is mid-PDU on the link, while the
                // controller has no buffers, and behind earlier ones of ours.
                if !deferred.is_empty() || self.hci.must_defer(u.seq as i32) || !self.write_internal(&u) {
                    deferred.push_back(u);
                    deferrals += 1;
                    let elapsed = tick_count64() - deferrals_since;
                    if elapsed >= 60_000 {
                        log::info(
                            "acl",
                            format!(
                                "{deferrals} own ACL packets deferred in the last {} s (Windows mid-PDU or no controller buffers)",
                                elapsed / 1000
                            ),
                        );
                        deferrals = 0;
                        deferrals_since = tick_count64();
                    }
                }
                continue;
            }
            // Call audio setup waiting for the AirPods' mic to stop.
            while u.held && self.hci.call_audio_held() {
                thread::sleep(Duration::from_millis(20));
            }
            let command = pipe == 0 && u.data.len() > 8 && u.data[0] == 0x20;
            // One HCI command at a time: Windows' next one waits for our command's status.
            let mut i = 0;
            while command && self.hci.own_command_pending() && i < 100 {
                thread::sleep(Duration::from_millis(20));
                i += 1;
            }
            if command {
                self.commands_run.fetch_add(1, Ordering::SeqCst);
            }
            if u.cancelled.load(Ordering::SeqCst) {
                if pipe == self.event_pipe {
                    self.event_request_done(false);
                }
                self.live.lock().unwrap().remove(&u.seq);
                continue;
            }
            self.execute(pipe, &u)?;
            if !deferred.is_empty() {
                self.flush_deferred(&mut deferred);
            }
        }
        Ok(())
    }

    fn flush_deferred(&self, deferred: &mut VecDeque<Arc<Urb>>) {
        while let Some(u) = deferred.front() {
            if !self.hci.link_exists(u.seq as i32) {
                deferred.pop_front();
                continue;
            }
            if self.hci.must_defer(u.seq as i32) || !self.write_internal(u) {
                return;
            }
            deferred.pop_front();
        }
    }

    // Writes one of our PDUs, all its fragments back to back. False when the controller has no buffers for it now
    // (nothing written; tried again later); true when written, or dropped on a write error.
    fn write_internal(&self, u: &Urb) -> bool {
        let Some(iface) = self.device.try_get_pipe_interface(self.acl_out) else {
            return true;
        };
        let fragments = u.fragments.as_deref().unwrap_or_default();
        if !self.hci.try_reserve_own(fragments) {
            return false;
        }
        for (i, fragment) in fragments.iter().enumerate() {
            let (error, got) = self.device.write(iface, self.acl_out, fragment);
            if error != 0 {
                // This one and the rest were reserved but not sent.
                for k in (i..fragments.len()).rev() {
                    self.hci.unreserve_out(&fragments[k]);
                }
                self.note_error(error);
                log::warn("radio", format!("own ACL packet not sent, Win32 error {error}"));
                return true;
            }
            if fragment.len() >= 8 && u16::from_le_bytes([fragment[6], fragment[7]]) == 0x0001 {
                log::info("radio", format!("own signaling packet written: {} ({got} bytes)", hex(fragment)));
            }
        }
        true
    }

    fn execute(&self, pipe: u8, u: &Arc<Urb>) -> io::Result<()> {
        u.running.store(true, Ordering::SeqCst);
        let mut status = 0;
        let mut got: u32 = 0;
        let mut result: Vec<u8> = Vec::new();
        // IN data taken from the proxy's queues, and whether it ended a packet (to put it back if Windows cancels).
        let mut taken = false;
        let mut ended = false;
        if pipe == 0 {
            (status, got, result) = self.control(u);
            // Successful HCI commands are logged by the proxy.
            if u.data[0] != 0x20 || status != 0 {
                let data = if u.is_in && !result.is_empty() {
                    format!(" {}", hex(&result[..result.len().min(64)]))
                } else {
                    String::new()
                };
                log::info(
                    "usb",
                    format!(
                        "control {}: status {status}, {} bytes{data}",
                        hex(&u.data[..8]),
                        if u.is_in { result.len() as u32 } else { got }
                    ),
                );
            }
        } else if let Some(iface) = self.device.try_get_pipe_interface(pipe) {
            if u.is_in {
                (status, got, result, taken, ended) = self.read_in(pipe, iface, u);
            } else {
                let acl = pipe == self.acl_out;
                if acl && self.hci.filter_windows_acl(&u.data) {
                    // Held A2DP media or an AVDTP command answered by the proxy: completed as if sent.
                    got = u.data.len() as u32;
                } else if acl && !self.hci.reserve_out(&u.data, &|| u.cancelled.load(Ordering::SeqCst)) {
                    u.running.store(false, Ordering::SeqCst);
                    self.live.lock().unwrap().remove(&u.seq);
                    return Ok(());
                } else {
                    let (error, written) = self.device.write(iface, pipe, &u.data);
                    got = written;
                    if error != 0 {
                        if acl {
                            self.hci.unreserve_out(&u.data);
                        }
                        self.note_error(error);
                        status = usb_ip::errno(error);
                    }
                }
            }
        } else {
            status = usb_ip::EPIPE;
        }
        u.running.store(false, Ordering::SeqCst);
        // Completion and Unlink exclude each other: a transfer cancelled first sends nothing and its bytes go to the next
        // one; a completed one is answered before any RET_UNLINK for it.
        let mut completed = u.completed.lock().unwrap();
        if u.cancelled.load(Ordering::SeqCst) {
            if taken {
                self.hci.put_back(pipe == self.event_pipe, &result, ended);
            }
            if pipe == self.event_pipe {
                self.event_request_done(false);
            }
            self.live.lock().unwrap().remove(&u.seq);
            return Ok(()); // RET_UNLINK already sent, no RET_SUBMIT
        }
        *completed = true;
        if pipe == self.event_pipe {
            self.event_request_done(status == 0);
        }
        // actual_length of an OUT transfer stays as the device reported it; only IN data may have been filtered.
        self.send(&usb_ip::ret(
            u.seq,
            status,
            if u.is_in { result.len() as u32 } else { got },
            if u.is_in { &result } else { &[] },
        ))?;
        self.live.lock().unwrap().remove(&u.seq);
        Ok(())
    }

    // Events and ACL data go through the proxy: Windows gets what it queued, and while nothing is queued (only our own
    // traffic arrived) the device is read again, so Windows' request stays pending.
    fn read_in(&self, pipe: u8, iface: isize, u: &Urb) -> (i32, u32, Vec<u8>, bool, bool) {
        let mut buffer = vec![0u8; u.length as usize];
        let events = pipe == self.event_pipe;
        let hci = events || pipe == self.acl_in;
        let mut read = if hci { vec![0u8; u.length as usize] } else { Vec::new() };
        loop {
            if hci {
                // A cancelled transfer takes nothing: what is queued stays for Windows' next one.
                if u.cancelled.load(Ordering::SeqCst) {
                    return (usb_ip::ECONNRESET, 0, Vec::new(), false, false);
                }
                let (queued, ended) = self.hci.take(events, &mut buffer);
                if queued > 0 {
                    return (0, queued as u32, buffer[..queued].to_vec(), true, ended);
                }
            }
            let target = if hci { &mut read } else { &mut buffer };
            let (error, got) = self.device.read(iface, pipe, target);
            if error != 0 {
                self.note_error(error);
                return (usb_ip::errno(error), 0, Vec::new(), false, false);
            }
            if !hci {
                return (0, got, buffer[..got as usize].to_vec(), false, false);
            }
            if events {
                // A transfer shorter than the read ends with a short packet: the controller's event ends there.
                self.hci.feed_events(&read[..got as usize], (got as usize) < read.len());
            } else {
                self.hci.feed_acl(&read[..got as usize]);
            }
        }
    }

    fn note_error(&self, error: u32) {
        if WinUsbDevice::is_device_lost(error) && !self.lost.swap(true, Ordering::SeqCst) {
            log::warn("radio", format!("radio lost (Win32 error {error})"));
            self.dispose();
        }
    }

    // Standard requests that WinUSB owns are emulated; the rest go to the device.
    fn control(&self, u: &Urb) -> (i32, u32, Vec<u8>) {
        let sp = &u.data[..8];
        let rt = sp[0];
        let req = sp[1];
        let value = u16::from_le_bytes([sp[2], sp[3]]);
        let index = u16::from_le_bytes([sp[4], sp[5]]);
        if rt == 0x00 && req == 0x09 {
            // SET_CONFIGURATION: WinUSB already configured the device. Drivers may repeat it during setup (Intel's ~0.1 s
            // in); a later one means the driver reset the adapter, which usbip-win2 never passes on, so the real chip is
            // reset too. 0 (driver unloading) starts over. Runs on the control pipe worker only.
            let now = tick_count64();
            let mut again = false;
            let configured_at = self.configured_at.load(Ordering::SeqCst);
            if value == 0 {
                self.configured_at.store(0, Ordering::SeqCst);
            } else if configured_at == 0 {
                self.configured_at.store(now, Ordering::SeqCst);
            } else {
                again = now - configured_at > SETUP_MS;
            }
            log::info(
                "radio",
                format!("SET_CONFIGURATION {value}{}", if again { ": again, the driver reset the adapter" } else { "" }),
            );
            if again {
                let handlers = self.reset_requested.lock().unwrap().clone();
                for handler in handlers {
                    handler();
                }
            }
            return (0, 0, Vec::new());
        }
        if rt == 0x01 && req == 0x0B {
            let ifn = (index & 0xFF) as usize;
            if ifn < self.device.interfaces().len() {
                self.close_iso(ifn);
            }
            {
                let _iso = self.iso_lock.enter();
                // A new alternate setting: call audio may flow again, and open failures are worth one warning again.
                let mut s = self.state();
                s.call_audio_ended = false;
                s.iso_open_failed.clear();
                self.windows_sends_out.store(false, Ordering::SeqCst);
                s.silence_packets = 0;
                s.sco_in_have = 0;
                s.sco_in_skip = 0;
            }
            let error = self.device.set_alternate(ifn, value as u8);
            log::info(
                "radio",
                format!(
                    "SET_INTERFACE {ifn} alt {value}: {}",
                    if error == 0 { "ok".to_string() } else { format!("Win32 error {error}") }
                ),
            );
            return (if error == 0 { 0 } else { usb_ip::EPIPE }, 0, Vec::new());
        }
        if rt == 0x02 && req == 0x01 && value == 0 {
            // CLEAR_FEATURE(ENDPOINT_HALT)
            if let Some(iface) = self.device.try_get_pipe_interface(index as u8) {
                self.device.reset(iface, index as u8);
            }
            return (0, 0, Vec::new());
        }
        if rt == 0x80
            && req == 0x06
            && ((value >> 8) == 1
                || ((value >> 8) == 2 && self.device.is_function())
                || value == (0x0300 | WinUsbDevice::SERIAL_INDEX as u16))
        {
            // Device descriptor (with our serial index), a combined device's function configuration, our serial string.
            let d: Vec<u8> = match value >> 8 {
                1 => self.device.device_descriptor().to_vec(),
                2 => self.device.config_descriptor().to_vec(),
                _ => usb_ip::string_descriptor(self.device.serial()),
            };
            let part = d[..d.len().min(u.length as usize)].to_vec();
            return (0, part.len() as u32, part);
        }
        let mut setup = u64::from_le_bytes(sp.try_into().unwrap());
        let mut buffer = if u.is_in { vec![0u8; u.length as usize] } else { u.data[8..].to_vec() };
        match vendor_action(rt, req, u.length, self.device.try_get_pipe_interface(index as u8).is_some()) {
            VendorAction::AnswerWrite => {
                let mut logged = self.vendor_writes_logged.lock().unwrap();
                if logged.len() < MAX_LOGGED_VENDOR_WRITES && logged.insert(setup) {
                    log::info(
                        "radio",
                        format!(
                            "vendor write rt=0x{rt:02X} req=0x{req:02X} v=0x{value:04X} i=0x{index:04X} length {} \
                             answered without reaching the adapter",
                            u.length
                        ),
                    );
                }
                return (0, if u.is_in { 0 } else { u.length }, Vec::new());
            }
            VendorAction::RewriteRead => {
                if !self.uhw_logged.swap(true, Ordering::SeqCst) {
                    log::info("radio", "MediaTek register reads use 0x63");
                }
                setup = (setup & !0xFFFFu64) | 0x63C0;
            }
            VendorAction::Forward => {}
        }
        let (e, got) = self.device.control(setup, &mut buffer);
        if e != 0 && rt == 0x80 && req == 0x06 && value == 0x0300 {
            // An adapter without any strings has no language list either; ours (English) makes the serial readable.
            let part = usb_ip::ENGLISH_LANGUAGES[..4.min(u.length as usize)].to_vec();
            return (0, part.len() as u32, part);
        }
        if e != 0 {
            self.note_error(e);
            log::warn(
                "radio",
                format!("control rt=0x{rt:02X} req=0x{req:02X} v=0x{value:04X} i=0x{index:04X} failed, Win32 error {e}"),
            );
            return (usb_ip::errno(e), 0, Vec::new());
        }
        // GET_DESCRIPTOR(CONFIGURATION): clear bmAttributes bit 5 (remote wakeup). USB/IP cannot carry a wake signal,
        // so a device advertised as wake-capable gets selectively suspended and never resumes.
        if u.is_in && rt == 0x80 && req == 0x06 && (value >> 8) == 2 && got >= 8 {
            buffer[7] &= !0x20;
        }
        (0, got, if u.is_in { buffer[..got as usize].to_vec() } else { Vec::new() })
    }

    fn iso_done(&self) -> IsoDone {
        let me = self.me.clone();
        Arc::new(move |u: Arc<Urb>, status: i32, result: Option<IsoResult>| {
            if let Some(link) = me.upgrade() {
                link.ret_iso(&u, status, result);
            }
        })
    }

    // Under the iso lock throughout, so on_call_audio_ended and SET_INTERFACE never close a pipe while a URB goes into
    // it.
    fn submit_iso(&self, u: Arc<Urb>) {
        self.live.lock().unwrap().insert(u.seq, u.clone());
        let _iso = self.iso_lock.enter();
        if !u.is_in && self.state().call_audio_ended {
            // No call audio link any more: what Windows still sends until it switches the interface goes nowhere
            // (the controller can fail on call audio data for a link it closed).
            self.ret_iso(&u, 0, Some(IsoPipe::out_result(&u)));
            return;
        }
        let Some(ip) = self.open_iso_pipe_locked(u.pipe) else {
            self.ret_iso(&u, usb_ip::EPIPE, None);
            return;
        };
        if !u.is_in && !self.windows_sends_out.load(Ordering::SeqCst) {
            self.windows_sends_out.store(true, Ordering::SeqCst);
            let silence_packets = self.state().silence_packets;
            log::info(
                "radio",
                format!(
                    "call audio: Windows sends outgoing audio{}",
                    if silence_packets > 0 {
                        format!(" (after {silence_packets} silence packets of ours)")
                    } else {
                        String::new()
                    }
                ),
            );
        }
        ip.submit(u);
    }

    // The open pipe, else opened now; None when the interface's current setting has none or no bandwidth for it.
    fn open_iso_pipe_locked(&self, pipe: u8) -> Option<Arc<IsoPipe>> {
        if let Some(ip) = self.state().iso_pipes.get(&pipe) {
            return Some(ip.clone());
        }
        let iface = self.device.try_get_pipe_interface(pipe)?;
        match IsoPipe::new(self.device.clone(), iface, pipe, self.iso_done(), false) {
            Ok(ip) => {
                self.state().iso_pipes.insert(pipe, ip.clone());
                Some(ip)
            }
            Err(e) => {
                // Once per pipe and alternate setting: Windows keeps submitting until it selects one with bandwidth.
                if self.state().iso_open_failed.insert(pipe) {
                    log::warn("radio", format!("iso pipe 0x{pipe:02X} open failed: {e}"));
                }
                None
            }
        }
    }

    // While a call audio link is up and Windows sends nothing out (only recording, nothing playing), the AirPods hang up
    // after ~3 s. Each SCO packet that comes in is answered with a silent one of the same size until Windows sends.
    fn feed_silence(&self, in_urb: &Urb, result: &IsoResult) {
        if self.windows_sends_out.load(Ordering::SeqCst) {
            return;
        }
        let Some(_iso) = self.iso_lock.try_enter() else { return };
        let mut silence = Vec::new();
        let mut count = 0;
        {
            let mut s = self.state();
            if self.windows_sends_out.load(Ordering::SeqCst) || s.call_audio_ended {
                return;
            }
            for i in 0..in_urb.packets.max(0) as usize {
                if result.status[i] != 0 {
                    continue;
                }
                let start = result.offsets[i] as usize;
                for b in start..start + result.actual[i].max(0) as usize {
                    if s.sco_in_skip > 0 {
                        s.sco_in_skip -= 1;
                        continue;
                    }
                    let have = s.sco_in_have;
                    s.sco_in_header[have] = result.data[b];
                    s.sco_in_have += 1;
                    if s.sco_in_have < 3 {
                        continue;
                    }
                    s.sco_in_have = 0;
                    let length = s.sco_in_header[2] as usize;
                    s.sco_in_skip = length;
                    // Same handle (flags cleared) and length as the packet that came in.
                    silence.push(s.sco_in_header[0]);
                    silence.push(s.sco_in_header[1] & 0x0F);
                    silence.push(length as u8);
                    silence.extend_from_slice(&silence_payload(&mut s, length, &result.data[b + 1..]));
                    count += 1;
                }
            }
        }
        if count == 0 {
            return;
        }
        let out_pipe = in_urb.pipe & 0x7F;
        let Some(ip) = self.open_iso_pipe_locked(out_pipe) else { return };
        {
            let mut s = self.state();
            if s.silence_packets == 0 {
                log::info("radio", "call audio: Windows sends nothing out, sending silence until it does");
            }
            s.silence_packets += count as i64;
        }
        ip.submit(Arc::new(Urb { pipe: out_pipe, is_in: false, internal: true, data: silence, packets: count, ..Default::default() }));
    }

    fn ret_iso(&self, u: &Arc<Urb>, status: i32, result: Option<IsoResult>) {
        if u.internal {
            if u.is_in {
                self.on_voice_iso(u, status, result);
            }
            return;
        }
        self.live.lock().unwrap().remove(&u.seq);
        if u.cancelled.load(Ordering::SeqCst) {
            return;
        }
        // An error means the connection is ending; the URB loop reports it.
        let _ = self.send(&usb_ip::ret_iso(
            u.seq,
            status,
            u.start_frame,
            u.iso_descriptors.as_deref().unwrap_or_default(),
            u.packets,
            u.is_in,
            result.as_ref(),
        ));
        if u.is_in && status == 0 {
            if let Some(r) = &result {
                self.feed_silence(u, r);
            }
        }
    }

    // Stops outgoing call audio at once and drops what was queued, as Linux btusb does when no SCO link is left.
    // The work runs off the proxy's lock.
    fn on_call_audio_ended(&self) {
        {
            let _iso = self.iso_lock.enter();
            self.state().call_audio_ended = true;
        }
        let Some(link) = self.me.upgrade() else { return };
        let _ = thread::Builder::new().spawn(move || {
            {
                let _iso = link.iso_lock.enter();
                let closing: Vec<Arc<IsoPipe>> = {
                    let mut s = link.state();
                    let out: Vec<u8> = s.iso_pipes.keys().copied().filter(|pipe| (pipe & 0x80) == 0).collect();
                    out.iter().filter_map(|pipe| s.iso_pipes.remove(pipe)).collect()
                };
                for ip in closing {
                    ip.close();
                }
            }
            log::info("radio", "call audio ended: outgoing call audio stopped until Windows switches the interface");
        });
    }

    // A call audio link came up: its outgoing audio flows again even if Windows keeps the interface's setting.
    fn on_call_audio_started(&self) {
        let _iso = self.iso_lock.enter();
        self.state().call_audio_ended = false;
    }

    // Each change is applied on a thread of its own and threads may run out of order: each applies the latest wanted
    // link, so a late start never revives one that ended. Every change is a new info (compared by reference).
    fn on_voice_link_changed(&self, info: Option<Arc<VoiceLinkInfo>>) {
        *self.voice_wanted.lock().unwrap() = info;
        let Some(link) = self.me.upgrade() else { return };
        let _ = thread::Builder::new().spawn(move || link.apply_voice_link());
    }

    fn voice_wanted(&self) -> Option<Arc<VoiceLinkInfo>> {
        self.voice_wanted.lock().unwrap().clone()
    }

    fn apply_voice_link(&self) {
        let info;
        let (input, output);
        {
            let _iso = self.iso_lock.enter();
            info = self.voice_wanted();
            let mut s = self.state();
            if s.voice_closed || same_info(&info, &s.voice) {
                return;
            }
            (input, output) = (s.voice_in.take(), s.voice_out.take());
            s.voice = None;
        }
        // Closed outside the lock: their completer may wait for the proxy's lock, whose holder may wait for this one.
        if let Some(p) = input {
            p.close();
        }
        if let Some(p) = output {
            p.close();
        }
        let _iso = self.iso_lock.enter();
        let voice_interface = {
            let s = self.state();
            if s.voice_closed || s.voice.is_some() {
                return;
            }
            s.voice_interface
        };
        match info {
            Some(info) if same_info(&self.voice_wanted(), &Some(info.clone())) => self.start_voice_locked(info),
            _ => {
                self.device.set_alternate(voice_interface, 0);
                let p = self.voice_parse.lock().unwrap();
                log::info(
                    "radio",
                    format!(
                        "voice link stopped: interface {voice_interface} alt 0; {} bytes in, SCO packets by status {}",
                        p.bytes,
                        p.status.iter().map(|n| n.to_string()).collect::<Vec<_>>().join("/")
                    ),
                );
            }
        }
    }

    // Called with the iso lock held.
    fn start_voice_locked(&self, info: Arc<VoiceLinkInfo>) {
        let index = self.call_audio_interface();
        // Also none once the device is disposed (unplugged meanwhile).
        let Some(iface) = self.device.interfaces().get(index).copied() else {
            log::warn("radio", "voice link: the adapter has no call audio interface");
            return;
        };
        self.state().voice_interface = index;
        self.close_iso(index);
        // Transparent data as Windows streams mSBC (alt 6, else 1); 16-bit PCM for one CVSD link: alt 2.
        let mut alt: u8 = if info.transparent { 6 } else { 2 };
        let mut error = self.device.set_alternate(index, alt);
        // Right after a previous voice link WinUSB may still report the interface busy for a moment.
        let mut i = 0;
        while error == 170 && i < 10 {
            thread::sleep(Duration::from_millis(200));
            error = self.device.set_alternate(index, alt);
            i += 1;
        }
        if error != 0 && info.transparent {
            alt = 1;
            error = self.device.set_alternate(index, alt);
        }
        let (in_pipe, out_pipe) = if error == 0 { self.device.iso_pipes(index) } else { (0, 0) };
        if in_pipe == 0 || out_pipe == 0 {
            log::warn("radio", format!("voice link: interface {index} alt {alt} not usable (Win32 error {error})"));
            if error == 0 {
                self.device.set_alternate(index, 0);
            }
            return;
        }
        let opened = IsoPipe::new(self.device.clone(), iface, in_pipe, self.iso_done(), false).and_then(|input| {
            self.state().voice_in = Some(input);
            IsoPipe::new(self.device.clone(), iface, out_pipe, self.iso_done(), !info.transparent)
        });
        let voice_in = match opened {
            Ok(output) => {
                let mut s = self.state();
                s.voice_out = Some(output);
                s.voice = Some(info.clone());
                s.voice_lead_due = !info.transparent;
                s.voice_in.clone()
            }
            Err(e) => {
                log::warn("radio", format!("voice link: iso pipes not opened: {e}"));
                self.stop_voice_locked();
                self.device.set_alternate(index, 0);
                return;
            }
        };
        {
            let mut p = self.voice_parse.lock().unwrap();
            p.drop_packet();
            p.failures = 0;
            p.status = [0; 4];
            p.bytes = 0;
        }
        log::info(
            "radio",
            format!("voice link 0x{:03X}: interface {index} alt {alt}, pipes 0x{in_pipe:02X}/0x{out_pipe:02X}", info.handle),
        );
        let Some(voice_in) = voice_in else { return };
        for _ in 0..(if info.transparent { TRANSPARENT_URBS } else { CVSD_URBS }) {
            voice_in.submit(Arc::new(Urb {
                pipe: in_pipe,
                is_in: true,
                internal: true,
                packets: if info.transparent { TRANSPARENT_FRAMES } else { CVSD_FRAMES },
                ..Default::default()
            }));
        }
    }

    // Call audio is the interface after the HCI one: 1, or 3 on Apple adapters with keyboard and mouse first.
    fn call_audio_interface(&self) -> usize {
        if let Some(hci) = self.device.try_get_pipe_interface(self.acl_in) {
            for (i, &h) in self.device.interfaces().iter().enumerate() {
                if h == hci {
                    return i + 1;
                }
            }
        }
        1
    }

    // Called with the iso lock held.
    fn stop_voice_locked(&self) {
        let (input, output) = {
            let mut s = self.state();
            s.voice = None;
            (s.voice_in.take(), s.voice_out.take())
        };
        if let Some(p) = input {
            p.close();
        }
        if let Some(p) = output {
            p.close();
        }
    }

    // Our IN URB completed: its SCO payloads go to the proxy, one OUT packet per SCO packet in goes out, and the URB is
    // resubmitted (also after a failure, unless they keep failing).
    fn on_voice_iso(&self, u: &Urb, status: i32, result: Option<IsoResult>) {
        let voice = self.state().voice.clone();
        let Some(voice) = voice else { return };
        if status == usb_ip::ECONNRESET {
            return;
        }
        let mut uplink = Vec::new();
        let mut downlink = Vec::new();
        let mut count = 0;
        // The OUT payload length of each SCO packet in, taken from the proxy in order once the parse state is released
        // (holding it across the proxy's lock could close a cycle with the iso lock).
        let mut wanted = Vec::new();
        {
            let mut p = self.voice_parse.lock().unwrap();
            match (status, &result) {
                (0, Some(r)) => {
                    p.failures = 0;
                    for i in 0..u.packets.max(0) as usize {
                        if r.status[i] != 0 {
                            p.drop_packet();
                            continue;
                        }
                        let start = r.offsets[i] as usize;
                        for b in start..start + r.actual[i].max(0) as usize {
                            if p.remaining > 0 {
                                let have = p.packet_have;
                                p.packet[have] = r.data[b];
                                p.packet_have += 1;
                                p.remaining -= 1;
                                if p.remaining == 0 {
                                    uplink.extend_from_slice(&p.packet[..p.packet_have]);
                                    p.packet_have = 0;
                                }
                                continue;
                            }
                            let have = p.header_have;
                            p.header[have] = r.data[b];
                            p.header_have += 1;
                            if p.header_have < 3 {
                                continue;
                            }
                            p.header_have = 0;
                            if (p.header[0] as i32 | (((p.header[1] & 0x0F) as i32) << 8)) != voice.handle {
                                // Out of step after lost data: SCO packets start on a frame, so the rest of this one is
                                // skipped.
                                break;
                            }
                            p.remaining = p.header[2] as usize;
                            let flag = ((p.header[1] >> 4) & 3) as usize;
                            p.status[flag] += 1;
                            p.bytes += p.remaining as i64;
                            // Transparent data goes out in the link's packets; 16-bit PCM (CVSD) in the controller's own
                            // size.
                            wanted.push(if voice.transparent { voice.tx_length } else { p.remaining });
                        }
                    }
                }
                _ => {
                    p.drop_packet();
                    p.failures += 1;
                    if p.failures >= MAX_VOICE_FAILURES {
                        if p.failures == MAX_VOICE_FAILURES {
                            log::warn(
                                "radio",
                                format!("voice link: {MAX_VOICE_FAILURES} IN transfers failed in a row, the voice stream stops"),
                            );
                        }
                        return;
                    }
                }
            }
        }
        for length in wanted {
            let payload = self.hci.take_voice_out(length);
            downlink.push(voice.handle as u8);
            downlink.push((voice.handle >> 8) as u8);
            downlink.push(payload.len() as u8);
            downlink.extend_from_slice(&payload);
            count += 1;
        }
        if !uplink.is_empty() {
            self.hci.on_voice_in(voice.handle, &uplink);
        }
        // stop_voice holds the lock while it closes the pipes and waits for this thread: give up once the link is gone.
        let _iso = loop {
            if let Some(guard) = self.iso_lock.try_enter_for(Duration::from_millis(5)) {
                break guard;
            }
            if !equal_info(&self.state().voice, &voice) {
                return;
            }
        };
        let (in_pipe, out_pipe, lead_due) = {
            let mut s = self.state();
            if !equal_info(&s.voice, &voice) {
                return;
            }
            let Some(in_pipe) = s.voice_in.clone() else { return };
            let out_pipe = s.voice_out.clone();
            let lead_due = count > 0 && out_pipe.is_some() && s.voice_lead_due;
            if lead_due {
                s.voice_lead_due = false;
            }
            (in_pipe, out_pipe, lead_due)
        };
        if count > 0 {
            if let Some(out_pipe) = out_pipe {
                if lead_due {
                    add_cvsd_lead(&mut downlink, voice.handle);
                    count += CVSD_LEAD_PACKETS;
                }
                out_pipe.submit(Arc::new(Urb {
                    pipe: u.pipe & 0x7F,
                    is_in: false,
                    internal: true,
                    data: downlink,
                    packets: count,
                    ..Default::default()
                }));
            }
        }
        in_pipe.submit(Arc::new(Urb { pipe: u.pipe, is_in: true, internal: true, packets: u.packets, ..Default::default() }));
    }

    // Iso pipes of one interface close before its alternate setting changes (their buffers belong to the old setting).
    fn close_iso(&self, interface_index: usize) {
        let Some(iface) = self.device.interfaces().get(interface_index).copied() else { return };
        let _iso = self.iso_lock.enter();
        let closing: Vec<Arc<IsoPipe>> = {
            let mut s = self.state();
            let pipes: Vec<u8> = s.iso_pipes.iter().filter(|(_, ip)| ip.interface() == iface).map(|(&pipe, _)| pipe).collect();
            pipes.iter().filter_map(|pipe| s.iso_pipes.remove(pipe)).collect()
        };
        for ip in closing {
            ip.close();
        }
    }

    fn stop(&self) {
        self.dispose();
        {
            let _iso = self.iso_lock.enter();
            self.state().voice_closed = true;
            self.stop_voice_locked();
            let all: Vec<Arc<IsoPipe>> = self.state().iso_pipes.drain().map(|(_, ip)| ip).collect();
            for ip in all {
                ip.close();
            }
        }
        // Give back the isochronous (SCO) bandwidth a call reserved: alternate setting 0, as Linux btusb does.
        for i in 1..self.device.interfaces().len() {
            self.device.set_alternate(i, 0);
        }
        let queues: Vec<(u8, Arc<PipeQueue>)> = self.queues.lock().unwrap().iter().map(|(&p, q)| (p, q.clone())).collect();
        for (_, q) in &queues {
            q.complete_adding();
        }
        // Blocked reads end once their pipes are aborted.
        for (pipe, _) in &queues {
            if *pipe != 0 {
                if let Some(iface) = self.device.try_get_pipe_interface(*pipe) {
                    self.device.abort(iface, *pipe);
                }
            }
        }
        // Thread.Join(2000) per worker; one still running after that is left to end on its own: the device's dispose
        // waits for its WinUSB call and fails its later ones.
        let mut workers = self.workers.lock().unwrap();
        for t in workers.drain(..) {
            let end = Instant::now() + Duration::from_millis(2000);
            while !t.is_finished() && Instant::now() < end {
                thread::sleep(Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

// The HCI interface is the first whose default setting has an interrupt IN (HCI events, the first one) and bulk IN
// and OUT pipes (ACL data): interface 0, or 2 on Apple adapters with keyboard and mouse interfaces first.
fn find_hci_pipes(c: &[u8]) -> (u8, u8, u8) {
    let mut events = 0u8;
    let mut acl_in = 0u8;
    let mut acl_out = 0u8;
    let mut in_default = false;
    let mut at = 0usize;
    while at + 2 <= c.len() && c[at] > 0 {
        if c[at + 1] == 4 && at + 4 <= c.len() {
            if events != 0 && acl_in != 0 && acl_out != 0 {
                break;
            }
            in_default = c[at + 3] == 0;
            events = 0;
            acl_in = 0;
            acl_out = 0;
        } else if c[at + 1] == 5 && in_default && at + 4 <= c.len() {
            let address = c[at + 2];
            let kind = c[at + 3] & 3;
            if kind == 3 && (address & 0x80) != 0 {
                events = if events == 0 { address } else { events };
            } else if kind == 2 && (address & 0x80) != 0 {
                acl_in = address;
            } else if kind == 2 {
                acl_out = address;
            }
        }
        at += c[at] as usize;
    }
    if events != 0 && acl_in != 0 && acl_out != 0 { (events, acl_in, acl_out) } else { (0x81, 0x82, 0x02) }
}

// Silence for one SCO payload: an mSBC frame of silence when the call carries mSBC (the AirPods' packets start with
// the H2 header), else zero PCM.
fn silence_payload(s: &mut IsoState, length: usize, incoming: &[u8]) -> Vec<u8> {
    let mut payload = vec![0u8; length];
    let msbc = length >= 2 + MSBC_SILENCE.len()
        && incoming.len() >= 3
        && incoming[0] == 0x01
        && (incoming[1] & 0x0F) == 0x08
        && incoming[2] == 0xAD;
    if msbc {
        payload[0] = 0x01;
        payload[1] = H2_SEQUENCE[s.silence_sequence];
        s.silence_sequence = (s.silence_sequence + 1) % H2_SEQUENCE.len();
        payload[2..2 + MSBC_SILENCE.len()].copy_from_slice(&MSBC_SILENCE);
    }
    payload
}

// CVSD's PCM fills every frame: the OUT stream's first write starts with CVSD_LEAD_PACKETS of silence, so each later
// completion's packets join it before it runs dry.
fn add_cvsd_lead(downlink: &mut Vec<u8>, handle: i32) {
    let packet = 3 + CVSD_PACKET_BYTES as usize;
    let mut lead = vec![0u8; CVSD_LEAD_PACKETS as usize * packet];
    for at in (0..lead.len()).step_by(packet) {
        lead[at] = handle as u8;
        lead[at + 1] = (handle >> 8) as u8;
        lead[at + 2] = CVSD_PACKET_BYTES;
    }
    downlink.splice(0..0, lead);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_answered_event_request_with_none_waiting_counts_as_silence() {
        let mut events = EventRequests::default();
        // Windows never asked, or waits for an event: no silence however long.
        assert_eq!(events.silent_ms(50_000), 0);
        events.asked();
        assert_eq!(events.silent_ms(50_000), 0);
        // Answered and not asked again.
        events.done(true, 1_000);
        assert_eq!(events.silent_ms(12_000), 11_000);
        events.asked();
        assert_eq!(events.silent_ms(12_000), 0);
        // Cancelled by Windows, or failed: it stopped asking on its own.
        events.done(false, 13_000);
        assert_eq!(events.silent_ms(50_000), 0);
        // Two waiting: the first answer leaves one, and a cancelled last one clears the silence.
        events.asked();
        events.asked();
        events.done(true, 14_000);
        assert_eq!(events.silent_ms(50_000), 0);
        events.done(false, 15_000);
        assert_eq!(events.silent_ms(50_000), 0);
    }

    #[test]
    fn vendor_writes_never_reach_the_chip() {
        // MediaTek register writes, also to an address whose low byte matches an endpoint (0x82).
        assert_eq!(vendor_action(0x42, 0x02, 4, false), VendorAction::AnswerWrite);
        assert_eq!(vendor_action(0x42, 0x02, 4, true), VendorAction::AnswerWrite);
        // Device and interface recipients, other requests and lengths.
        assert_eq!(vendor_action(0x40, 0x01, 4, false), VendorAction::AnswerWrite);
        assert_eq!(vendor_action(0x41, 0x02, 0, false), VendorAction::AnswerWrite);
        assert_eq!(vendor_action(0x42, 0x02, 8, false), VendorAction::AnswerWrite);
        assert_eq!(vendor_action(0x43, 0x7F, 255, true), VendorAction::AnswerWrite);
    }

    #[test]
    fn vendor_reads_are_forwarded() {
        assert_eq!(vendor_action(0xC2, 0x01, 4, false), VendorAction::RewriteRead);
        // To a real endpoint, or of another length: forwarded as they are.
        assert_eq!(vendor_action(0xC2, 0x01, 4, true), VendorAction::Forward);
        assert_eq!(vendor_action(0xC2, 0x01, 8, false), VendorAction::Forward);
        assert_eq!(vendor_action(0xC0, 0x01, 64, false), VendorAction::Forward);
        assert_eq!(vendor_action(0xC0, 0x63, 4, false), VendorAction::Forward);
    }

    #[test]
    fn standard_and_class_requests_are_not_vendor() {
        // HCI commands (class, interface) and standard requests.
        assert_eq!(vendor_action(0x20, 0x00, 7, false), VendorAction::Forward);
        assert_eq!(vendor_action(0x21, 0x00, 7, false), VendorAction::Forward);
        assert_eq!(vendor_action(0x00, 0x09, 0, false), VendorAction::Forward);
        assert_eq!(vendor_action(0x80, 0x06, 18, false), VendorAction::Forward);
    }
}
