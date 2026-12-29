//! HCI proxy between Windows' Bluetooth stack and the controller. Hides the service's own AAP channels (PSM 0x1001,
//! local CIDs from 0x7F40, signaling ids from 0xC0), its Hands-Free decline or HD voice session (RFCOMM, same ranges),
//! its voice link and their completed-packet counts from Windows; outbound ACL from both sides shares the controller
//! buffers, and ours never goes between fragments of a Windows L2CAP PDU.
//!
//! All state lives in one `Mutex<State>`; `buffers` is the condition variable that waits on it. A link's mutable state
//! is kept in `State::link_states`, keyed by the link, so the borrow checker sees one owner; `Arc<Link>` gives a link
//! its identity (`Arc::ptr_eq`).
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU16, AtomicU64, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};

use crate::{
    bluetooth_registry,
    hands_free_ag::HandsFreeAg,
    hci_proxy_avdtp::{AvdtpState, is_own_avdtp_answer},
    hci_proxy_voice::{VoiceLink, VoiceLinkInfo},
    log, protocol, rfcomm,
    urb::Urb,
};

const AAP_PSM: u16 = 0x1001;
const FIRST_CID: u16 = 0x7F40;
const OUR_MTU: u16 = protocol::MAX_AAP_PACKET as u16;
// Controller ACL buffers our own packets may hold at once.
const MAX_OURS_OUTSTANDING: i32 = 1;
// Windows' ACL OUT waiting this long for controller buffers is logged as a stall.
const STALLED_BUFFERS_MS: i64 = 500;

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const RFCOMM_PSM: u16 = 0x0003;
const L2CAP_NO_RESOURCES: u16 = 0x0004;
// The whole Hands-Free decline normally takes well under a second; past this it is cut short.
const DECLINE_TIMEOUT: Duration = Duration::from_secs(5);
const DECLINE_RETRY_DELAY: Duration = Duration::from_millis(250);
// Hands-Free DLC up and no AT command yet: closing it ends the AirPods wait
const SILENT_TIMEOUT: Duration = Duration::from_secs(1);
const AT_ERROR: &[u8] = b"\r\nERROR\r\n";

const MIC_SETTLE_MS: i64 = 500;
// A STOP right after a START is ignored: sent again this often while the AirPods still report the mic on.
const MIC_STOP_RETRY_MS: i64 = 300;
// Under the engine's 3 s limit for an unanswered command.
const MAX_CALL_AUDIO_HOLD_MS: i64 = 2000;
// AACP_STOP_AUDIO, as the app sends it.
const STOP_MICROPHONE: [u8; 12] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];

// Poll latency asked for AirPods links. Windows asks 25 ms: the AirPods may send only when polled, so their mic
// packets (one per 30 ms) waited a varying part of that and often went two at once.
const AIRPODS_POLL_LATENCY_US: u32 = 3750;

/// Sends one of the proxy's own packets (an internal URB) through the radio link.
pub type UrbSender = Box<dyn Fn(Arc<Urb>) + Send + Sync>;
/// Sends one of the proxy's own HCI commands (opcode + length + parameters).
pub type CommandSender = Box<dyn Fn(&[u8]) + Send + Sync>;
/// Told why the controller lost its state.
pub type TroubleHandler = Box<dyn Fn(&str) + Send + Sync>;
/// Told our voice link's info when it comes up, None when it goes down.
pub type VoiceLinkHandler = Box<dyn Fn(Option<Arc<VoiceLinkInfo>>) + Send + Sync>;

// FirstOfKind: count per command or event kind since the last per-minute summary (kinds in first-seen order).
#[derive(Default)]
struct Repeats {
    order: Vec<String>,
    counts: HashMap<String, i32>,
    since: i64,
}

impl Repeats {
    // True for the first of its kind; later ones are only counted.
    fn first(&mut self, kind: &str) -> bool {
        if let Some(count) = self.counts.get_mut(kind) {
            *count += 1;
            return false;
        }
        self.counts.insert(kind.to_string(), 0);
        self.order.push(kind.to_string());
        true
    }

    // The kinds counted since the last summary, as one list; None when there were none.
    fn summary(&mut self) -> Option<String> {
        let mut parts = Vec::new();
        for key in &self.order {
            let count = self.counts.get_mut(key).expect("counted kind");
            if *count > 0 {
                parts.push(format!("{key} x{count}"));
                *count = 0;
            }
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

static REPEATS: LazyLock<Mutex<Repeats>> = LazyLock::new(|| Mutex::new(Repeats { since: tick_ms(), ..Default::default() }));

static NEXT_OBJECT: AtomicU64 = AtomicU64::new(1);

/// A unique id for objects compared by identity (links, Hands-Free sessions, voice links, AVDTP
/// states), so a timer acts only for the object it was started for.
pub(crate) fn next_object_id() -> u64 {
    NEXT_OBJECT.fetch_add(1, SeqCst)
}

/// Milliseconds since boot.
pub(crate) fn tick_ms() -> i64 {
    // SAFETY: no arguments, no preconditions.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() as i64 }
}

pub(crate) fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Convert.ToHexString: uppercase, no separators.
pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

pub(crate) fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(crate) fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn cids(a: u16, b: u16) -> [u8; 4] {
    [a as u8, (a >> 8) as u8, b as u8, (b >> 8) as u8]
}

// BD_ADDR as HCI sends it: 6 bytes, least significant first.
pub(crate) fn read_address(b: &[u8]) -> u64 {
    let mut address = 0u64;
    for (i, &x) in b[..6].iter().enumerate() {
        address |= (x as u64) << (8 * i);
    }
    address
}

pub(crate) fn same_channel(a: &Option<Arc<AapChannel>>, b: &Arc<AapChannel>) -> bool {
    a.as_ref().is_some_and(|a| Arc::ptr_eq(a, b))
}

pub(crate) fn for_each_packet(data: &[u8], mut action: impl FnMut(i32, i32, &[u8])) {
    let mut at = 0usize;
    while at + 4 <= data.len() {
        let header = u16_at(data, at);
        let length = u16_at(data, at + 2) as usize;
        let end = data.len().min(at + 4 + length);
        action((header & 0x0FFF) as i32, ((header >> 12) & 3) as i32, &data[at + 4..end]);
        at += 4 + length;
    }
}

/// One ACL link (BR/EDR, or LE when `le`) as the controller reported it. Its mutable state is `LinkState`, reached
/// through `State::ls`; the `Arc<Link>` is its identity.
pub struct Link {
    pub(crate) id: u64,
    pub handle: i32,
    pub address: u64,
    pub le: bool,
}

impl Link {
    pub(crate) fn new(handle: i32, address: u64, le: bool) -> Arc<Link> {
        Arc::new(Link { id: next_object_id(), handle, address, le })
    }
}

/// The mutable part of a `Link`, guarded by the proxy lock.
pub(crate) struct LinkState {
    pub(crate) encrypted: bool,
    /// Call audio (SCO/eSCO) is being set up or is up on this link.
    pub(crate) call_audio: bool,
    /// The app's last mic write was START (the AirPods' mic streams over AAP).
    pub(crate) mic_streaming: bool,
    /// The AirPods report their mic streaming over AAP (audio state 0x0E, bit 0x20).
    pub(crate) mic_reported: bool,
    /// tick_ms of the last mic START or STOP, or of the AirPods reporting it off; 0 = none.
    pub(crate) mic_changed_at: i64,
    pub(crate) mic_stop_sent_at: i64,
    /// Per packet sent and not yet completed, in order: true = ours.
    pub(crate) owners: VecDeque<bool>,
    pub(crate) windows_remaining: i32,
    pub(crate) inbound_ours: bool,
    pub(crate) rx_pdu: Option<Vec<u8>>,
    pub(crate) rx_have: usize,
    pub(crate) aap: Option<Arc<AapChannel>>,
    /// Windows' cached SDP records of the device list AAP (PSM 0x1001): AirPods.
    pub(crate) aap_device: bool,
    pub(crate) decline: Option<HandsFreeDecline>,
    startup_decline_retry: StartupDeclineRetry,
    /// HD voice: our voice link on this link, and an app channel waiting for Hands-Free to connect.
    pub(crate) voice: Option<VoiceLink>,
    pub(crate) voice_wanted: Option<Arc<AapChannel>>,
    /// HD voice: our Hands-Free retries on this link since HD voice was switched, and the end of the current pause.
    pub(crate) gateway_retries: usize,
    pub(crate) gateway_not_before: i64,
    /// Windows' own RFCOMM channels (its CIDs); its requests (id -> its CID) and those the AirPods answered (their CID ->
    /// its CID); the AirPods' requests to it (their CIDs).
    pub(crate) windows_rfcomm: HashSet<u16>,
    pub(crate) rfcomm_requests: HashMap<u8, u16>,
    pub(crate) rfcomm_answered: HashMap<u16, u16>,
    pub(crate) rfcomm_incoming: HashSet<u16>,
    /// Windows' A2DP stream on this link (AVDTP channels, state), once its channels were seen.
    pub(crate) avdtp: Option<AvdtpState>,
    /// Windows' L2CAP requests for AVDTP (id -> its CID) and the AirPods' AVDTP channel requests (their CIDs).
    pub(crate) avdtp_requests: HashMap<u8, u16>,
    pub(crate) avdtp_incoming: HashSet<u16>,
    /// The A2DP stream is held for our voice link; the rest of a dropped media PDU is dropped too.
    pub(crate) a2dp_held: bool,
    pub(crate) dropping_pdu: bool,
    pub(crate) next_id: u8,
    pub(crate) ids: HashMap<u8, Request>,
}

impl LinkState {
    fn new() -> LinkState {
        LinkState {
            encrypted: false,
            call_audio: false,
            mic_streaming: false,
            mic_reported: false,
            mic_changed_at: 0,
            mic_stop_sent_at: 0,
            owners: VecDeque::new(),
            windows_remaining: 0,
            inbound_ours: false,
            rx_pdu: None,
            rx_have: 0,
            aap: None,
            aap_device: false,
            decline: None,
            startup_decline_retry: StartupDeclineRetry::Available,
            voice: None,
            voice_wanted: None,
            gateway_retries: 0,
            gateway_not_before: 0,
            windows_rfcomm: HashSet::new(),
            rfcomm_requests: HashMap::new(),
            rfcomm_answered: HashMap::new(),
            rfcomm_incoming: HashSet::new(),
            avdtp: None,
            avdtp_requests: HashMap::new(),
            avdtp_incoming: HashSet::new(),
            a2dp_held: false,
            dropping_pdu: false,
            next_id: 0xC0,
            ids: HashMap::new(),
        }
    }

    /// The link's Hands-Free session; only called where it is known to exist (it is `decline`).
    pub(crate) fn decline_mut(&mut self) -> &mut HandsFreeDecline {
        self.decline.as_mut().expect("Hands-Free session of the link")
    }

    /// The link's voice link; only called where it is known to exist (it is the link's `voice`).
    pub(crate) fn voice_mut(&mut self) -> &mut VoiceLink {
        self.voice.as_mut().expect("voice link of the link")
    }
}

/// Our pending signaling request; `channel` is None once the app gave up and for the Hands-Free decline, `cid` is our
/// CID in the response.
#[derive(Clone)]
pub(crate) struct Request {
    pub(crate) channel: Option<Arc<AapChannel>>,
    pub(crate) code: u8,
    pub(crate) cid: u16,
}

/// Our RFCOMM channel to the AirPods' Hands-Free service (see prepare_decline_locked); hidden from Windows.
pub(crate) struct HandsFreeDecline {
    pub(crate) id: u64,
    pub(crate) local_cid: u16,
    /// The AirPods' Hands-Free server channel as seen from the session initiator (direction bit 0).
    pub(crate) dlci: u8,
    pub(crate) remote_cid: u16,
    pub(crate) remote_configured: bool,
    pub(crate) local_configured: bool,
    pub(crate) step: DeclineStep,
    peer_rfcomm_refused: bool,
    /// HD voice: the session stays up as our Hands-Free gateway instead of being declined.
    pub(crate) gateway: Option<HandsFreeAg>,
    /// Frames the AirPods allow us to send (RFCOMM credits), and their frames not yet given credits back.
    pub(crate) remote_credits: i32,
    pub(crate) received: i32,
}

impl HandsFreeDecline {
    pub(crate) fn new(local_cid: u16, channel: u8, gateway: Option<HandsFreeAg>) -> HandsFreeDecline {
        HandsFreeDecline {
            id: next_object_id(),
            local_cid,
            dlci: channel << 1,
            remote_cid: 0,
            remote_configured: false,
            local_configured: false,
            step: DeclineStep::Waiting,
            peer_rfcomm_refused: false,
            gateway,
            remote_credits: 0,
            received: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StartupDeclineRetry {
    Available,
    Pending(u8),
    Used,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DeclineStep {
    /// For encryption.
    Waiting,
    /// L2CAP connection and configuration.
    Connecting,
    /// SABM on DLC 0 sent.
    Mux,
    /// Parameter Negotiation (credit-based flow control) for the Hands-Free DLC sent.
    Pn,
    /// SABM on the Hands-Free DLC sent.
    Dlc,
    /// Hands-Free DLC up, waiting for the AirPods' first AT command.
    Open,
    /// DISC on the Hands-Free DLC sent.
    ClosingDlc,
    /// DISC on DLC 0 sent.
    ClosingMux,
    /// L2CAP Disconnection Request sent.
    Closing,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Undecided,
    Windows,
    Ours,
}

/// Bytes waiting for Windows' IN requests. An empty chunk marks a packet end, so one transfer never carries two
/// packets, as with a real controller (Windows' stack relies on it).
#[derive(Default)]
pub(crate) struct ByteQueue {
    chunks: VecDeque<Vec<u8>>,
    offset: usize,
}

impl ByteQueue {
    pub(crate) fn add(&mut self, chunk: Vec<u8>) {
        if !chunk.is_empty() {
            self.chunks.push_back(chunk);
        }
    }

    pub(crate) fn end(&mut self) {
        self.chunks.push_back(Vec::new());
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.offset = 0;
    }

    /// Puts bytes of a cancelled `take` back in front, with the packet end it passed.
    pub(crate) fn put_back(&mut self, data: Vec<u8>, ended: bool) {
        let mut rest: Vec<Vec<u8>> = Vec::new();
        while let Some(c) = self.chunks.pop_front() {
            rest.push(if rest.is_empty() && self.offset > 0 { c[self.offset..].to_vec() } else { c });
        }
        self.offset = 0;
        self.chunks.push_back(data);
        if ended {
            self.chunks.push_back(Vec::new());
        }
        self.chunks.extend(rest);
    }

    /// Moves queued bytes into `dest`, stopping at a packet end; returns the count and whether a packet end was passed.
    pub(crate) fn take(&mut self, dest: &mut [u8]) -> (usize, bool) {
        let mut n = 0usize;
        let mut ended = false;
        while n < dest.len() {
            let Some(c) = self.chunks.front() else { break };
            if c.is_empty() {
                self.chunks.pop_front();
                if n > 0 {
                    ended = true;
                    break;
                }
                continue;
            }
            let k = (c.len() - self.offset).min(dest.len() - n);
            dest[n..n + k].copy_from_slice(&c[self.offset..self.offset + k]);
            n += k;
            self.offset += k;
            if self.offset == c.len() {
                self.chunks.pop_front();
                self.offset = 0;
            }
        }
        (n, ended)
    }
}

/// Everything the proxy's one lock guards.
pub(crate) struct State {
    pub(crate) links: HashMap<i32, Arc<Link>>,
    /// Mutable state per link, kept while anything still holds the link.
    pub(crate) link_states: HashMap<u64, (Weak<Link>, LinkState)>,
    pub(crate) send: Option<UrbSender>,
    pub(crate) acl_buffers: i32,
    pub(crate) acl_max_length: usize,
    pub(crate) le_shared: bool,
    pub(crate) outstanding: i32,
    pub(crate) next_cid: u16,

    pub(crate) event: [u8; 257],
    pub(crate) event_have: usize,
    pub(crate) events_out: ByteQueue,
    pub(crate) acl_head: [u8; 16],
    pub(crate) acl_head_have: usize,
    pub(crate) acl_route: Route,
    pub(crate) acl_remaining: usize,
    pub(crate) acl_handle: i32,
    pub(crate) acl_ours: Vec<u8>,
    pub(crate) acl_ours_have: usize,
    pub(crate) acl_out: ByteQueue,
    // Bulk IN is parsed as ACL only after an HCI_Reset completed.
    pub(crate) acl_framed: bool,
    // The controller's last reported version.
    pub(crate) local_version: Option<[u8; 8]>,
    // The controller's BD_ADDR (Read_BD_ADDR answer); 0 until Windows asked for it.
    pub(crate) local_address: u64,

    // Open SCO/eSCO (call audio) links: handle -> device address.
    pub(crate) sco_links: HashMap<i32, u64>,
    // The link whose call audio setup from Windows is held (one HCI command at a time), and since when.
    pub(crate) held_call_audio: Option<Arc<Link>>,
    pub(crate) held_since: i64,

    // HD voice (hci_proxy_voice): what sends our own HCI commands, and the ACL link our voice link runs on (one at a
    // time).
    pub(crate) send_command: Option<CommandSender>,
    pub(crate) voice_link: Option<Arc<Link>>,
}

impl State {
    fn new() -> State {
        State {
            links: HashMap::new(),
            link_states: HashMap::new(),
            send: None,
            acl_buffers: 0,
            acl_max_length: 1021,
            le_shared: false,
            outstanding: 0,
            next_cid: FIRST_CID,
            event: [0; 257],
            event_have: 0,
            events_out: ByteQueue::default(),
            acl_head: [0; 16],
            acl_head_have: 0,
            acl_route: Route::Undecided,
            acl_remaining: 0,
            acl_handle: 0,
            acl_ours: Vec::new(),
            acl_ours_have: 0,
            acl_out: ByteQueue::default(),
            acl_framed: false,
            local_version: None,
            local_address: 0,
            sco_links: HashMap::new(),
            held_call_audio: None,
            held_since: 0,
            send_command: None,
            voice_link: None,
        }
    }

    /// The mutable state of a link still held somewhere.
    pub(crate) fn ls(&mut self, link: &Link) -> &mut LinkState {
        &mut self.link_states.get_mut(&link.id).expect("state of a live link").1
    }

    pub(crate) fn ls_ref(&self, link: &Link) -> &LinkState {
        &self.link_states.get(&link.id).expect("state of a live link").1
    }

    /// `_links[handle] = link`; states of links nothing holds any more are dropped first.
    fn add_link(&mut self, link: Arc<Link>) {
        self.link_states.retain(|_, (held, _)| held.strong_count() > 0);
        self.link_states.insert(link.id, (Arc::downgrade(&link), LinkState::new()));
        self.links.insert(link.handle, link);
    }

    /// The link is still the controller's link for its handle.
    pub(crate) fn is_current(&self, link: &Arc<Link>) -> bool {
        self.links.get(&link.handle).is_some_and(|c| Arc::ptr_eq(c, link))
    }

    pub(crate) fn counted(&self, link: &Link) -> bool {
        !link.le || self.le_shared
    }
}

pub struct HciProxy {
    me: Weak<HciProxy>,
    /// Guards all state; `buffers` is waited on for controller buffers.
    pub(crate) gate: Mutex<State>,
    pub(crate) buffers: Condvar,
    // Send time of Windows' unanswered command (0 = none pending).
    pub(crate) command_sent_at: AtomicI64,
    // Opcode of our HCI command waiting for its status (0 = none).
    pub(crate) own_opcode: AtomicI32,
    /// The controller lost its state: Hardware_Error, or a changed local version (firmware reloaded or lost).
    /// Raised on a thread of its own.
    pub(crate) controller_trouble: Mutex<Option<TroubleHandler>>,
    /// The last SCO/eSCO link closed. Raised under the proxy lock on the event pipe thread; return at once.
    pub(crate) call_audio_ended: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// A SCO/eSCO link came up. Raised under the proxy lock on the event pipe thread.
    pub(crate) call_audio_started: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Our voice link came up (its info) or went down (None). Raised under the proxy lock; return at once.
    pub(crate) voice_link_changed: Mutex<Option<VoiceLinkHandler>>,
    /// HD voice is on for the pair (set by the engine).
    pub(crate) hd_voice_on: Mutex<Box<dyn Fn(u64) -> bool + Send + Sync>>,
}

impl HciProxy {
    pub fn new() -> Arc<HciProxy> {
        Arc::new_cyclic(|me| HciProxy {
            me: me.clone(),
            gate: Mutex::new(State::new()),
            buffers: Condvar::new(),
            command_sent_at: AtomicI64::new(0),
            own_opcode: AtomicI32::new(0),
            controller_trouble: Mutex::new(None),
            call_audio_ended: Mutex::new(None),
            call_audio_started: Mutex::new(None),
            voice_link_changed: Mutex::new(None),
            hd_voice_on: Mutex::new(Box::new(|_| false)),
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        locked(&self.gate)
    }

    /// Task.Delay then the proxy lock: runs `f` on a thread of its own after `delay`, unless the proxy is gone.
    pub(crate) fn after(&self, delay: Duration, f: impl FnOnce(&HciProxy, &mut State) + Send + 'static) {
        let me = self.me.clone();
        let _ = std::thread::Builder::new().name("hci timer".into()).spawn(move || {
            std::thread::sleep(delay);
            if let Some(proxy) = me.upgrade() {
                let mut st = proxy.lock();
                f(&proxy, &mut st);
            }
        });
    }

    pub fn set_controller_trouble(&self, handler: Option<TroubleHandler>) {
        *locked(&self.controller_trouble) = handler;
    }

    pub fn set_call_audio_ended(&self, handler: Option<Box<dyn Fn() + Send + Sync>>) {
        *locked(&self.call_audio_ended) = handler;
    }

    pub fn set_call_audio_started(&self, handler: Option<Box<dyn Fn() + Send + Sync>>) {
        *locked(&self.call_audio_started) = handler;
    }

    // Only a service-side updater would ask this; Near has none.
    #[allow(dead_code)]
    pub fn call_audio_active(&self) -> bool {
        !self.lock().sco_links.is_empty()
    }

    /// The controller's Bluetooth company ID from its last Read_Local_Version answer; None before one.
    pub fn manufacturer(&self) -> Option<u16> {
        self.lock().local_version.map(|v| u16_at(&v, 4))
    }

    /// How long Windows' last HCI command has waited for its answer (0 when answered).
    pub fn unanswered_ms(&self) -> i64 {
        let sent = self.command_sent_at.load(SeqCst);
        if sent == 0 { 0 } else { tick_ms() - sent }
    }

    /// Sets the radio link that sends the proxy's packets; None when the radio is detached.
    pub fn set_sender(&self, send: Option<UrbSender>) {
        {
            let mut st = self.lock();
            let why = if send.is_none() { "radio detached" } else { "radio attached" };
            st.send = send;
            // The next session may run another adapter.
            st.local_version = None;
            self.reset_locked(&mut st, why, true);
        }
        // A command sent to the previous radio will never be answered.
        self.command_sent_at.store(0, SeqCst);
    }

    /// Windows' QoS_Setup for AirPods goes to the radio with a shorter latency.
    pub fn rewrite_command(&self, command: &mut [u8]) {
        if command.len() < 3 + 20 || u16_at(command, 0) != 0x0807 {
            return;
        }
        let mut st = self.lock();
        let handle = (u16_at(command, 3) & 0x0FFF) as i32;
        let Some(link) = st.links.get(&handle).cloned() else { return };
        if !st.ls(&link).aap_device {
            return;
        }
        let asked = u32::from_le_bytes([command[15], command[16], command[17], command[18]]);
        command[15..19].copy_from_slice(&AIRPODS_POLL_LATENCY_US.to_le_bytes());
        log::info("hci", format!("{:012X}: QoS_Setup latency {asked} -> {AIRPODS_POLL_LATENCY_US} us", link.address));
    }

    /// HCI command from Windows (control OUT, class request). True when it must not reach the radio while
    /// `call_audio_held` is true.
    pub fn on_command(&self, command: &[u8]) -> bool {
        if command.len() < 3 {
            return false;
        }
        let mut held = false;
        let opcode = u16_at(command, 0);
        // Vendor commands (OGF 0x3F) may be answered outside the event pipe (Intel's bootloader answers on the bulk pipe,
        // MediaTek's WMT commands through a vendor request): they are not timed.
        if opcode >> 10 != 0x3F {
            self.command_sent_at.store(tick_ms(), SeqCst);
        }
        // First 32 parameter bytes of each opcode's first command, vendor ones included; never key material.
        if !is_advertising(opcode) && first_of_kind(&format!("command 0x{opcode:04X}")) {
            let parameters = if carries_key(opcode) {
                "(parameters not logged: they carry a key)".to_string()
            } else {
                hex(&command[3..command.len().min(35)])
            };
            log::info("hci", format!("command 0x{opcode:04X} {parameters}"));
        }
        if matches!(opcode, 0x0428 | 0x043D) && command.len() >= 5 {
            // (Enhanced_)Setup_Synchronous_Connection on an ACL link: Windows starts call audio.
            let mut st = self.lock();
            let handle = (u16_at(command, 3) & 0x0FFF) as i32;
            if let Some(link) = st.links.get(&handle).cloned() {
                set_call_audio_locked(&mut st, &link, true, "Windows sets up call audio");
                held = self.hold_for_mic_locked(&mut st, &link);
            }
        } else if matches!(opcode, 0x0429 | 0x043E) && command.len() >= 9 {
            // (Enhanced_)Accept_Synchronous_Connection_Request: Windows accepts the device's call audio.
            let mut st = self.lock();
            if let Some(link) = find_link_locked(&st, read_address(&command[3..])) {
                set_call_audio_locked(&mut st, &link, true, "Windows accepts call audio");
            }
        } else if opcode == 0x042A && command.len() >= 9 {
            // Reject_Synchronous_Connection_Request: no call audio after all.
            let mut st = self.lock();
            let address = read_address(&command[3..]);
            if let Some(link) = find_link_locked(&st, address) {
                let on = has_sco_locked(&st, address);
                set_call_audio_locked(&mut st, &link, on, "Windows rejects call audio");
            }
        }
        if opcode == 0x0C03 {
            let mut st = self.lock();
            self.reset_locked(&mut st, "HCI_Reset", false);
            st.acl_buffers = 0;
        } else if opcode == 0x0C31 && command.len() >= 4 && (command[3] & 1) != 0 {
            // Windows does not use this; if on, the controller would wait for acks of the packets consumed here.
            log::warn("hci", "Windows enabled controller-to-host ACL flow control: AAP traffic may stall");
        }
        held
    }

    // The interrupt and bulk IN pipes are byte streams: a packet may span transfers and a transfer may hold several, so
    // both are parsed across transfers and Windows gets only bytes already routed to it, in pieces fitting its requests.

    /// Feeds one event-pipe transfer. `complete`: it ended with a short packet, so an event still incomplete lost bytes
    /// (cancelled read) and is dropped to keep later events aligned.
    pub fn feed_events(&self, data: &[u8], complete: bool) {
        let mut st = self.lock();
        self.feed_events_locked(&mut st, data);
        if complete && st.event_have > 0 {
            log::warn("hci", format!("incomplete event dropped ({} bytes of 0x{:02X})", st.event_have, st.event[0]));
            st.event_have = 0;
        }
    }

    fn feed_events_locked(&self, st: &mut State, mut data: &[u8]) {
        while !data.is_empty() {
            let need = if st.event_have < 2 { 2 } else { 2 + st.event[1] as usize };
            let n = (need - st.event_have).min(data.len());
            let have = st.event_have;
            st.event[have..have + n].copy_from_slice(&data[..n]);
            st.event_have += n;
            data = &data[n..];
            if st.event_have == 2 + st.event[1] as usize {
                let e = st.event[..st.event_have].to_vec();
                if let Some(keep) = self.on_event_locked(st, e) {
                    st.events_out.add(keep);
                }
                st.event_have = 0;
            }
        }
    }

    /// Feeds one ACL IN transfer from the controller: Windows' packets are queued for it, ours consumed.
    pub fn feed_acl(&self, mut data: &[u8]) {
        let mut st = self.lock();
        if !st.acl_framed {
            // Before the first HCI_Reset the bulk pipe is not an ACL stream (Intel bootloaders send their events
            // there during firmware download): passed through as is, and it answers the pending command.
            st.acl_out.add(data.to_vec());
            st.acl_out.end();
            self.command_sent_at.store(0, SeqCst);
            return;
        }
        while !data.is_empty() {
            if st.acl_route == Route::Undecided {
                let need = acl_header_needed(&st);
                if st.acl_head_have < need {
                    let n = (need - st.acl_head_have).min(data.len());
                    let have = st.acl_head_have;
                    st.acl_head[have..have + n].copy_from_slice(&data[..n]);
                    st.acl_head_have += n;
                    data = &data[n..];
                    // Route as soon as the header is complete: the controller's next transfer may never come.
                    if st.acl_head_have < acl_header_needed(&st) {
                        continue;
                    }
                }
                self.decide_acl_locked(&mut st);
            } else {
                let n = st.acl_remaining.min(data.len());
                if st.acl_route == Route::Windows {
                    st.acl_out.add(data[..n].to_vec());
                } else {
                    let have = st.acl_ours_have;
                    st.acl_ours[have..have + n].copy_from_slice(&data[..n]);
                    st.acl_ours_have += n;
                }
                st.acl_remaining -= n;
                data = &data[n..];
            }
            if st.acl_route != Route::Undecided && st.acl_remaining == 0 {
                self.finish_acl_locked(&mut st);
            }
        }
    }

    /// Moves queued event or ACL bytes for Windows into `dest`; returns the count (0 when none) and whether it ended a
    /// packet.
    pub fn take(&self, events: bool, dest: &mut [u8]) -> (usize, bool) {
        let mut st = self.lock();
        if events { st.events_out.take(dest) } else { st.acl_out.take(dest) }
    }

    /// Returns bytes from `take` whose transfer Windows cancelled, for the next one.
    pub fn put_back(&self, events: bool, data: &[u8], ended: bool) {
        let mut st = self.lock();
        if events {
            st.events_out.put_back(data.to_vec(), ended);
        } else {
            st.acl_out.put_back(data.to_vec(), ended);
        }
    }

    fn decide_acl_locked(&self, st: &mut State) {
        let head_buf = st.acl_head;
        let head = &head_buf[..st.acl_head_have];
        let handle = (u16_at(head, 0) & 0x0FFF) as i32;
        let pb = (head[1] >> 4) & 3;
        let total = 4 + u16_at(head, 2) as usize;
        let mut ours = false;
        if let Some(link) = st.links.get(&handle).cloned() {
            if pb != 1 {
                st.ls(&link).inbound_ours = false;
                if head.len() >= 8 {
                    let cid = u16_at(head, 6);
                    // Classified by the L2CAP payload alone: ACL bytes past its length must not make a PDU look ours.
                    let l2 = &head[8..head.len().min(8 + u16_at(head, 4) as usize)];
                    let inbound_ours = {
                        let ls = st.ls_ref(&link);
                        ls.aap.as_ref().is_some_and(|ch| cid == ch.local_cid)
                            || ls.decline.as_ref().is_some_and(|d| cid == d.local_cid)
                    } || (cid == 0x0001 && self.signaling_is_ours_locked(st, &link, l2))
                        || (cid == 0x0001 && {
                            let ls = st.ls_ref(&link);
                            ls.aap.is_some() || ls.decline.is_some() || !ls.ids.is_empty()
                        } && has_several_commands(head))
                        || is_own_avdtp_answer(st, &link, cid, l2);
                    st.ls(&link).inbound_ours = inbound_ours;
                    if cid == 0x0001 && !inbound_ours {
                        self.note_inbound_signaling_locked(st, &link, l2);
                    }
                    let waiting = st.ls_ref(&link).ids.len();
                    if cid == 0x0001 && !inbound_ours && waiting > 0 && head.len() >= 10 {
                        log::info(
                            "aap",
                            format!(
                                "{:012X}: signaling 0x{:02X} id 0x{:02X} for Windows while ours wait ({waiting})",
                                link.address, head[8], head[9]
                            ),
                        );
                    }
                }
            }
            ours = st.ls_ref(&link).inbound_ours;
        }
        st.acl_handle = handle;
        st.acl_remaining = total.saturating_sub(st.acl_head_have);
        if ours {
            st.acl_route = Route::Ours;
            st.acl_ours = vec![0; total];
            st.acl_ours[..head.len()].copy_from_slice(head);
            st.acl_ours_have = head.len();
        } else {
            st.acl_route = Route::Windows;
            st.acl_out.add(head.to_vec());
        }
        st.acl_head_have = 0;
    }

    fn finish_acl_locked(&self, st: &mut State) {
        let link = st.links.get(&st.acl_handle).cloned();
        if st.acl_route == Route::Ours
            && let Some(link) = link
        {
            let ours = std::mem::take(&mut st.acl_ours);
            let payload = &ours[4..st.acl_ours_have];
            if ((ours[1] >> 4) & 3) != 1 {
                self.start_pdu_locked(st, &link, payload);
            } else {
                self.continue_pdu_locked(st, &link, payload);
            }
        } else if st.acl_route == Route::Windows {
            st.acl_out.end();
        }
        st.acl_route = Route::Undecided;
        st.acl_ours = Vec::new();
        st.acl_ours_have = 0;
    }

    /// Waits for a free controller ACL buffer per counted packet of one Windows bulk OUT transfer, then records them as
    /// sent. False when cancelled while waiting.
    pub fn reserve_out(&self, packets: &[u8], cancelled: &dyn Fn() -> bool) -> bool {
        let mut st = self.lock();
        let mut wait_start: i64 = 0;
        let mut stalled_at: i64 = 0;
        loop {
            if cancelled() {
                return false;
            }
            let needed = counted_locked(&st, packets);
            if st.acl_buffers == 0 || needed == 0 || st.outstanding + needed <= st.acl_buffers {
                break;
            }
            if wait_start == 0 {
                wait_start = tick_ms();
            } else if wait_start > 0 && tick_ms() - wait_start > STALLED_BUFFERS_MS {
                wait_start = -1;
                stalled_at = tick_ms();
                log::warn(
                    "hci",
                    format!(
                        "ACL OUT (Windows') waiting for controller buffers over {STALLED_BUFFERS_MS} ms: {} of {} outstanding ({})",
                        st.outstanding,
                        st.acl_buffers,
                        owners_text(&st)
                    ),
                );
            }
            st = self.buffers.wait_timeout(st, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
        }
        if stalled_at != 0 {
            log::info(
                "hci",
                format!("controller buffers free again after {} ms", tick_ms() - stalled_at + STALLED_BUFFERS_MS),
            );
        }
        record_locked(&mut st, packets, false);
        true
    }

    /// Records all fragments of one of our PDUs as sent if buffers are free for all of them now, else returns false so
    /// Windows' traffic never waits behind ours. Ours hold at most MAX_OURS_OUTSTANDING buffers (or the fragment count),
    /// so AirPods that stop taking our packets (e.g. busy with another device) cannot starve Windows.
    pub fn try_reserve_own(&self, fragments: &[Vec<u8>]) -> bool {
        let mut st = self.lock();
        let needed: i32 = fragments.iter().map(|f| counted_locked(&st, f)).sum();
        if st.acl_buffers != 0
            && needed != 0
            && (st.outstanding + needed > st.acl_buffers
                || ours_outstanding_locked(&st) + needed > MAX_OURS_OUTSTANDING.max(needed))
        {
            return false;
        }
        for f in fragments {
            record_locked(&mut st, f, true);
        }
        true
    }

    /// Undoes `reserve_out` for a transfer the controller did not take.
    pub fn unreserve_out(&self, packets: &[u8]) {
        let mut st = self.lock();
        for_each_packet(packets, |handle, _, _| {
            let Some(link) = st.links.get(&handle).cloned() else { return };
            if st.counted(&link) && !st.ls_ref(&link).owners.is_empty() {
                st.ls(&link).owners.pop_back();
                st.outstanding -= 1;
            }
        });
        self.buffers.notify_all();
    }

    /// Whether our packets for `handle` must wait: Windows is in the middle of a PDU there.
    pub fn must_defer(&self, handle: i32) -> bool {
        let st = self.lock();
        st.links.get(&handle).is_some_and(|link| st.ls_ref(link).windows_remaining > 0)
    }

    pub fn link_exists(&self, handle: i32) -> bool {
        self.lock().links.contains_key(&handle)
    }

    /// Opens the AAP channel on Windows' ACL link and waits (up to 10 s) for it; the error is 0 or a protocol error
    /// code. `client_gone` set while waiting (the app closed its pipe) ends the wait like the timeout. `messages`
    /// receives the channel's framed pipe messages for the app; it is dropped once the channel ended.
    pub fn open(
        &self,
        address: u64,
        client_gone: &AtomicBool,
        messages: mpsc::Sender<Vec<u8>>,
    ) -> (u32, Option<Arc<AapChannel>>) {
        let ch;
        {
            let mut st = self.lock();
            let mut found: Option<Arc<Link>> = None;
            for l in st.links.values() {
                if l.address == address && !l.le {
                    found = Some(l.clone());
                }
            }
            let Some(link) = found else { return (protocol::ERROR_NOT_CONNECTED, None) };
            if st.ls_ref(&link).aap.is_some() {
                return (protocol::ERROR_BUSY, None);
            }
            let cid = next_cid_locked(&mut st);
            ch = Arc::new(AapChannel::new(&link, cid, messages));
            st.ls(&link).aap = Some(ch.clone());
            let encrypted = st.ls_ref(&link).encrypted;
            if encrypted {
                self.connect_locked(&mut st, &link, &ch);
            }
            log::info(
                "aap",
                format!(
                    "{address:012X}: opening channel 0x{:04X}{}",
                    ch.local_cid,
                    if encrypted { "" } else { " after encryption" }
                ),
            );
        }
        let error = ch.wait_opened(OPEN_TIMEOUT, client_gone);
        if error != 0 {
            log::warn("aap", format!("{address:012X}: channel not opened, error {error}"));
            self.close(&ch);
            return (error, None);
        }
        log::info(
            "aap",
            format!("{address:012X}: channel open (local 0x{:04X}, remote 0x{:04X})", ch.local_cid, ch.remote_cid()),
        );
        (0, Some(ch))
    }

    /// Sends one AAP packet; false when the channel is no longer open.
    pub fn send(&self, ch: &Arc<AapChannel>, packet: &[u8]) -> bool {
        let mut st = self.lock();
        if !ch.is_open() {
            return false;
        }
        let Some(link) = ch.link() else { return false };
        if !same_channel(&st.ls_ref(&link).aap, ch) {
            return false;
        }
        if let Some(start) = mic_command(packet) {
            if start && st.ls_ref(&link).call_audio {
                // Hands-Free has the mic: a stream started now makes the AirPods refuse call audio or drop the link.
                log::info("aap", format!("{:012X}: mic START dropped, call audio is starting or up", link.address));
                return true;
            }
            let ls = st.ls(&link);
            ls.mic_streaming = start;
            ls.mic_changed_at = tick_ms();
        }
        self.send_l2cap_locked(&st, &link, ch.remote_cid(), packet);
        true
    }

    // Windows' call audio setup must not reach the AirPods while their mic streams over AAP or within MIC_SETTLE_MS of
    // its last START or STOP: they refuse it or drop the link. True when the setup is held (see call_audio_held).
    fn hold_for_mic_locked(&self, st: &mut State, link: &Arc<Link>) -> bool {
        let now = tick_ms();
        let (streaming, reported) = {
            let ls = st.ls_ref(link);
            (ls.mic_streaming, ls.mic_reported)
        };
        if streaming || reported {
            self.stop_mic_locked(st, link, now);
        }
        let ls = st.ls_ref(link);
        if !ls.mic_reported && (ls.mic_changed_at == 0 || now - ls.mic_changed_at >= MIC_SETTLE_MS) {
            return false;
        }
        st.held_call_audio = Some(link.clone());
        st.held_since = now;
        log::info("hci", format!("{:012X}: call audio setup held until the mic is off", link.address));
        true
    }

    /// True while Windows' held call audio setup must still wait: the AirPods report their mic on (STOP is sent again
    /// every MIC_STOP_RETRY_MS) or it changed under MIC_SETTLE_MS ago. At most MAX_CALL_AUDIO_HOLD_MS, then it goes
    /// anyway.
    pub fn call_audio_held(&self) -> bool {
        let mut st = self.lock();
        let Some(link) = st.held_call_audio.clone() else { return false };
        let now = tick_ms();
        let gone = !st.is_current(&link);
        if !gone && now - st.held_since < MAX_CALL_AUDIO_HOLD_MS {
            let ls = st.ls_ref(&link);
            if ls.mic_reported {
                if now - ls.mic_stop_sent_at >= MIC_STOP_RETRY_MS {
                    self.stop_mic_locked(&mut st, &link, now);
                }
                return true;
            }
            if now - ls.mic_changed_at < MIC_SETTLE_MS {
                return true;
            }
        }
        st.held_call_audio = None;
        let still = if st.ls_ref(&link).mic_reported { ", the AirPods still report the mic on" } else { "" };
        log::info(
            "hci",
            format!("{:012X}: call audio setup released after {} ms{still}", link.address, now - st.held_since),
        );
        false
    }

    fn stop_mic_locked(&self, st: &mut State, link: &Arc<Link>, now: i64) {
        let Some(ch) = st.ls_ref(link).aap.clone().filter(|ch| ch.is_open()) else { return };
        let reported = if st.ls_ref(link).mic_reported { " (the AirPods report the mic on)" } else { "" };
        log::info("aap", format!("{:012X}: mic STOP before call audio setup{reported}", link.address));
        self.send_l2cap_locked(st, link, ch.remote_cid(), &STOP_MICROPHONE);
        let ls = st.ls(link);
        ls.mic_streaming = false;
        ls.mic_changed_at = now;
        ls.mic_stop_sent_at = now;
    }

    /// Closes the channel for the app, disconnecting it at the AirPods if the link is still up.
    pub fn close(&self, ch: &Arc<AapChannel>) {
        let mut st = self.lock();
        // A link nothing holds any more has no channel (its channel was cleared when it went).
        let Some(link) = ch.link() else { return };
        {
            let ls = st.ls_ref(&link);
            if ls.voice.as_ref().is_some_and(|v| Arc::ptr_eq(&v.owner, ch)) || same_channel(&ls.voice_wanted, ch) {
                self.stop_voice_locked(&mut st, &link, "the app closed its channel");
            }
        }
        if !same_channel(&st.ls_ref(&link).aap, ch) {
            return;
        }
        if ch.remote_cid() != 0 && st.links.contains_key(&link.handle) {
            self.signal_locked(&mut st, &link, None, 0x06, &cids(ch.remote_cid(), ch.local_cid), 0);
        }
        log::info("aap", format!("{:012X}: channel 0x{:04X} closed by the app", link.address, ch.local_cid));
        drop_locked(&mut st, ch);
        ch.end(0);
    }

    pub(crate) fn on_event_locked(&self, st: &mut State, e: Vec<u8>) -> Option<Vec<u8>> {
        log_event(&e);
        let e = self.on_voice_event_locked(st, e)?;
        if matches!(e[0], 0x0E | 0x0F) {
            self.command_sent_at.store(0, SeqCst);
        }
        let n = e.len();
        let kind = e[0];
        match kind {
            0x0E if n >= 6 && e[5] == 0 => self.on_command_complete_locked(st, &e),
            0x10 => {
                log::warn("hci", format!("controller hardware error 0x{:02X}", if n >= 3 { e[2] } else { 0 }));
                self.raise_trouble("hardware error");
            }
            0x0F if n >= 6 && e[2] != 0 && matches!(u16_at(&e, 4), 0x0428 | 0x043D | 0x0429 | 0x043E) => {
                // Windows' call audio setup or accept failed at once (the status names no link).
                let links: Vec<Arc<Link>> = st.links.values().cloned().collect();
                for link in links {
                    if !has_sco_locked(st, link.address) {
                        set_call_audio_locked(st, &link, false, &format!("call audio setup refused, status 0x{:02X}", e[2]));
                    }
                }
            }
            0x04 if n >= 12 && matches!(e[11], 0x00 | 0x02) => {
                // Connection_Request for an SCO/eSCO link: the device asks for call audio.
                if let Some(requester) = find_link_locked(st, read_address(&e[2..])) {
                    set_call_audio_locked(st, &requester, true, "the device asks for call audio");
                }
            }
            0x2C if n >= 11 => {
                // Synchronous_Connection_Complete: a call audio (SCO/eSCO) link is up, or its setup failed.
                let handle = (u16_at(&e, 3) & 0x0FFF) as i32;
                let address = read_address(&e[5..]);
                let acl = find_link_locked(st, address);
                if e[2] == 0 {
                    st.sco_links.insert(handle, address);
                    log::info("hci", format!("call audio link 0x{handle:03X} up"));
                    if let Some(f) = locked(&self.call_audio_started).as_ref() {
                        f();
                    }
                    if let Some(acl) = acl {
                        set_call_audio_locked(st, &acl, true, "call audio link up");
                    }
                } else if let Some(acl) = acl {
                    let on = has_sco_locked(st, address);
                    set_call_audio_locked(st, &acl, on, &format!("call audio setup failed, status 0x{:02X}", e[2]));
                }
            }
            0x03 if n >= 13 && e[2] == 0 && e[11] == 1 => {
                let handle = (u16_at(&e, 3) & 0x0FFF) as i32;
                let address = read_address(&e[5..]);
                let link = Link::new(handle, address, false);
                st.add_link(link.clone());
                log::info("hci", format!("ACL link 0x{handle:03X} to {address:012X}"));
                self.prepare_decline_locked(st, &link);
            }
            0x3E if n >= 6 && matches!(e[2], 0x01 | 0x0A | 0x29) && e[3] == 0 => {
                let handle = (u16_at(&e, 4) & 0x0FFF) as i32;
                st.add_link(Link::new(handle, 0, true));
            }
            0x05 if n >= 6 && e[2] == 0 => {
                let handle = (u16_at(&e, 3) & 0x0FFF) as i32;
                if let Some(sco_address) = st.sco_links.remove(&handle) {
                    log::info("hci", format!("call audio link 0x{handle:03X} closed, reason 0x{:02X}", e[5]));
                    if let Some(acl) = find_link_locked(st, sco_address) {
                        if !has_sco_locked(st, sco_address) {
                            set_call_audio_locked(st, &acl, false, "call audio link closed");
                        }
                    }
                    if st.sco_links.is_empty() {
                        if let Some(f) = locked(&self.call_audio_ended).as_ref() {
                            f();
                        }
                    }
                } else if let Some(link) = st.links.remove(&handle) {
                    // The controller flushed what was still queued for this link; its buffers are free again.
                    st.outstanding -= st.ls_ref(&link).owners.len() as i32;
                    self.buffers.notify_all();
                    if !link.le {
                        log::info(
                            "hci",
                            format!("ACL link 0x{handle:03X} to {:012X} closed, reason 0x{:02X}", link.address, e[5]),
                        );
                    }
                    self.end_voice_on_link_loss_locked(st, &link);
                    end_channel_locked(st, &link, protocol::ERROR_NOT_CONNECTED);
                }
            }
            0x08 | 0x59 if n >= 6 && e[2] == 0 => {
                let handle = (u16_at(&e, 3) & 0x0FFF) as i32;
                if let Some(link) = st.links.get(&handle).cloned() {
                    let was = st.ls_ref(&link).encrypted;
                    let now = e[5] != 0;
                    st.ls(&link).encrypted = now;
                    if !was && now {
                        if let Some(ch) = st.ls_ref(&link).aap.clone() {
                            if !ch.request_sent.load(SeqCst) {
                                self.connect_locked(st, &link, &ch);
                            }
                        }
                    }
                    if !was && now && st.ls_ref(&link).decline.as_ref().is_some_and(|d| d.step == DeclineStep::Waiting) {
                        self.connect_decline_locked(st, &link);
                    }
                }
            }
            0x13 if n >= 3 && n >= 3 + 4 * e[2] as usize => return self.on_completed_packets_locked(st, e),
            _ => {}
        }
        Some(e)
    }

    fn on_command_complete_locked(&self, st: &mut State, e: &[u8]) {
        let opcode = u16_at(e, 3);
        if opcode == 0x0C03 {
            // Reset on operational firmware: the bulk pipe now carries framed ACL data from a packet boundary.
            st.acl_framed = true;
        } else if opcode == 0x1005 && e.len() >= 11 {
            st.acl_max_length = u16_at(e, 6) as usize;
            st.acl_buffers = u16_at(e, 9) as i32;
            log::info("hci", format!("controller ACL buffers: {} x {} bytes", st.acl_buffers, st.acl_max_length));
        } else if opcode == 0x1009 && e.len() >= 12 {
            st.local_address = read_address(&e[6..]);
        } else if matches!(opcode, 0x2002 | 0x2060) && e.len() >= 9 {
            // No LE buffers of its own: LE links use the shared ACL buffers.
            st.le_shared = u16_at(e, 6) == 0 || e[8] == 0;
            log::info(
                "hci",
                format!("controller LE buffers {}", if st.le_shared { "shared with ACL" } else { "separate" }),
            );
        } else if opcode == 0x1001 && e.len() >= 14 {
            // HCI version and revision, LMP version, manufacturer, LMP subversion: the subversion identifies the
            // running firmware (a vendor patch or the ROM), so it changes when the controller lost its firmware.
            let mut version = [0u8; 8];
            version.copy_from_slice(&e[6..14]);
            match st.local_version {
                Some(before) if before != version => {
                    log::warn("hci", format!("controller version changed {} -> {}", hex(&before), hex(&version)));
                    self.raise_trouble("firmware changed");
                }
                None => log::info("hci", format!("controller version {}", hex(&version))),
                _ => {}
            }
            st.local_version = Some(version);
        }
    }

    fn raise_trouble(&self, reason: &'static str) {
        if locked(&self.controller_trouble).is_none() {
            return;
        }
        let me = self.me.clone();
        let _ = std::thread::Builder::new().name("controller trouble".into()).spawn(move || {
            if let Some(proxy) = me.upgrade() {
                if let Some(handler) = locked(&proxy.controller_trouble).as_ref() {
                    handler(reason);
                }
            }
        });
    }

    fn on_completed_packets_locked(&self, st: &mut State, mut e: Vec<u8>) -> Option<Vec<u8>> {
        let n = e[2] as usize;
        let mut any = false;
        for i in 0..n {
            let o = 3 + i * 4;
            let handle = (u16_at(&e, o) & 0x0FFF) as i32;
            let mut count = u16_at(&e, o + 2) as i32;
            if let Some(link) = st.links.get(&handle).cloned() {
                if st.counted(&link) {
                    let mut ours = 0;
                    let mut k = 0;
                    while k < count {
                        let Some(first) = st.ls(&link).owners.pop_front() else { break };
                        if first {
                            ours += 1;
                        }
                        st.outstanding -= 1;
                        k += 1;
                    }
                    count -= ours;
                    put_u16(&mut e, o + 2, count as u16);
                }
            }
            if count > 0 {
                any = true;
            }
        }
        self.buffers.notify_all();
        if any { Some(e) } else { None }
    }

    // Queued bytes for Windows are kept on HCI_Reset: its own Command Complete may be among them (an Intel bootloader
    // answers on the bulk pipe).
    fn reset_locked(&self, st: &mut State, why: &str, drop_queued: bool) {
        st.sco_links.clear();
        let links: Vec<Arc<Link>> = st.links.values().cloned().collect();
        for link in &links {
            end_channel_locked(st, link, protocol::ERROR_NOT_CONNECTED);
        }
        if !st.links.is_empty() {
            log::info("hci", format!("link state reset: {why}"));
        }
        st.links.clear();
        // Our voice link went with the controller's state; nothing is sent to the radio for it.
        if let Some(voice_link) = st.voice_link.clone() {
            self.end_voice_on_link_loss_locked(st, &voice_link);
        }
        self.own_opcode.store(0, SeqCst);
        st.outstanding = 0;
        st.acl_head_have = 0;
        st.acl_route = Route::Undecided;
        st.acl_ours = Vec::new();
        st.acl_ours_have = 0;
        st.acl_framed = false;
        if drop_queued {
            st.event_have = 0;
            st.events_out.clear();
            st.acl_out.clear();
        }
        self.buffers.notify_all();
    }

    fn connect_locked(&self, st: &mut State, link: &Arc<Link>, ch: &Arc<AapChannel>) {
        ch.request_sent.store(true, SeqCst);
        self.signal_locked(st, link, Some(ch), 0x02, &cids(AAP_PSM, ch.local_cid), 0);
    }

    // Responses to the request are routed to `ch`, or by `local_cid` when there is no AAP channel (the Hands-Free
    // decline). A Disconnection Request names our CID second (DCID, SCID).
    pub(crate) fn signal_locked(
        &self,
        st: &mut State,
        link: &Arc<Link>,
        ch: Option<&Arc<AapChannel>>,
        code: u8,
        data: &[u8],
        local_cid: u16,
    ) {
        let ls = st.ls(link);
        let id = ls.next_id;
        ls.next_id = if ls.next_id == 0xFF { 0xC0 } else { ls.next_id + 1 };
        let cid = if code == 0x06 { u16_at(data, 2) } else { ch.map_or(local_cid, |c| c.local_cid) };
        ls.ids.insert(id, Request { channel: ch.cloned(), code, cid });
        log::info("aap", format!("{:012X}: sending signaling 0x{code:02X} id 0x{id:02X} {}", link.address, hex(data)));
        self.send_command_locked(st, link, code, id, data);
    }

    pub(crate) fn send_command_locked(&self, st: &State, link: &Link, code: u8, id: u8, data: &[u8]) {
        let mut cmd = vec![0u8; 4 + data.len()];
        cmd[0] = code;
        cmd[1] = id;
        put_u16(&mut cmd, 2, data.len() as u16);
        cmd[4..].copy_from_slice(data);
        self.send_l2cap_locked(st, link, 0x0001, &cmd);
    }

    pub(crate) fn send_l2cap_locked(&self, st: &State, link: &Link, cid: u16, payload: &[u8]) {
        let Some(send) = st.send.as_ref() else { return };
        let mut l2 = vec![0u8; 4 + payload.len()];
        put_u16(&mut l2, 0, payload.len() as u16);
        put_u16(&mut l2, 2, cid);
        l2[4..].copy_from_slice(payload);
        let mut fragments = Vec::new();
        for (i, part) in l2.chunks(st.acl_max_length.max(1)).enumerate() {
            let mut acl = vec![0u8; 4 + part.len()];
            let pb: u16 = if i == 0 { 0b00 } else { 0b01 };
            put_u16(&mut acl, 0, link.handle as u16 | (pb << 12));
            put_u16(&mut acl, 2, part.len() as u16);
            acl[4..].copy_from_slice(part);
            fragments.push(acl);
        }
        send(Arc::new(Urb { internal: true, fragments: Some(fragments), seq: link.handle as u32, ..Default::default() }));
    }

    fn signaling_is_ours_locked(&self, st: &State, link: &Link, sig: &[u8]) -> bool {
        if sig.len() < 4 {
            return false;
        }
        let code = sig[0];
        let id = sig[1];
        let ls = st.ls_ref(link);
        if matches!(code, 0x01 | 0x03 | 0x05 | 0x07) {
            // Windows' identifiers reach our range too: a response is ours only if it answers our request kind with that
            // id and names our CID. A Command Reject names no CID, so the id alone decides.
            let Some(request) = ls.ids.get(&id) else { return false };
            if code == 0x01 {
                return true;
            }
            let at = if code == 0x05 { 4 } else { 6 };
            return code == request.code.wrapping_add(1) && sig.len() >= at + 2 && u16_at(sig, at) == request.cid;
        }
        // The AirPods open RFCOMM for Hands-Free while Windows has it off: refused here at once (see
        // refuses_rfcomm_locked).
        if code == 0x02 {
            return sig.len() >= 8 && u16_at(sig, 4) == RFCOMM_PSM && refuses_rfcomm_locked(st, link);
        }
        // Configure_Request and Disconnection_Request name the destination CID first: ours.
        if !matches!(code, 0x04 | 0x06) || sig.len() < 6 {
            return false;
        }
        let dcid = u16_at(sig, 4);
        ls.aap.as_ref().is_some_and(|ch| dcid == ch.local_cid) || ls.decline.as_ref().is_some_and(|d| dcid == d.local_cid)
    }

    fn start_pdu_locked(&self, st: &mut State, link: &Arc<Link>, l2: &[u8]) {
        let total = u16_at(l2, 0) as usize;
        let ls = st.ls(link);
        if let Some(unfinished) = &ls.rx_pdu {
            log::info("acl", format!("incomplete PDU dropped: {} of {} bytes", ls.rx_have, unfinished.len()));
        }
        let mut pdu = vec![0u8; 4 + total];
        let n = l2.len().min(pdu.len());
        pdu[..n].copy_from_slice(&l2[..n]);
        let complete = n >= pdu.len();
        ls.rx_pdu = Some(pdu);
        ls.rx_have = n;
        if complete {
            self.deliver_pdu_locked(st, link);
        }
    }

    fn continue_pdu_locked(&self, st: &mut State, link: &Arc<Link>, fragment: &[u8]) {
        let ls = st.ls(link);
        let have = ls.rx_have;
        let Some(pdu) = ls.rx_pdu.as_mut() else { return };
        let n = fragment.len().min(pdu.len() - have);
        pdu[have..have + n].copy_from_slice(&fragment[..n]);
        let complete = have + n >= pdu.len();
        ls.rx_have += n;
        if complete {
            self.deliver_pdu_locked(st, link);
        }
    }

    fn deliver_pdu_locked(&self, st: &mut State, link: &Arc<Link>) {
        let pdu = st.ls(link).rx_pdu.take().expect("a complete PDU");
        let cid = u16_at(&pdu, 2);
        if cid == 0x0001 {
            // Split per command: ours are handled here, Windows' are passed on in a frame of their own.
            let mut windows: Vec<u8> = Vec::new();
            let mut at = 4usize;
            while at + 4 <= pdu.len() {
                let end = pdu.len().min(at + 4 + u16_at(&pdu, at + 2) as usize);
                let command = &pdu[at..end];
                if self.signaling_is_ours_locked(st, link, command) {
                    self.on_signaling_locked(st, link, command);
                } else {
                    if command.len() >= 8 {
                        self.note_inbound_rfcomm_locked(st, link, command[0], command[1], &command[4..]);
                    }
                    windows.extend_from_slice(command);
                }
                at = end;
            }
            if !windows.is_empty() {
                let mut frame = vec![0u8; 8 + windows.len()];
                put_u16(&mut frame, 0, link.handle as u16 | (0b10 << 12));
                put_u16(&mut frame, 2, (4 + windows.len()) as u16);
                put_u16(&mut frame, 4, windows.len() as u16);
                put_u16(&mut frame, 6, 0x0001);
                frame[8..].copy_from_slice(&windows);
                st.acl_out.add(frame);
                st.acl_out.end();
            }
            return;
        }
        let aap = st.ls_ref(link).aap.clone().filter(|ch| ch.is_open() && cid == ch.local_cid);
        if let Some(ch) = aap {
            // Audio state: 04 00 04 00 0E 00, source address (6 bytes), state bits; 0x20 = mic streaming over AAP.
            if pdu.len() == 17 && pdu[4] == 0x04 && pdu[6] == 0x04 && pdu[8] == 0x0E && pdu[9] == 0x00 {
                let mic = (pdu[16] & 0x20) != 0;
                let ls = st.ls(link);
                if mic != ls.mic_reported {
                    ls.mic_reported = mic;
                    if !mic {
                        ls.mic_changed_at = tick_ms();
                    }
                }
            }
            ch.deliver(&pdu[4..]);
        } else if st.ls_ref(link).decline.as_ref().is_some_and(|d| cid == d.local_cid) {
            self.on_decline_frame_locked(st, link, &pdu[4..]);
        } else if st.ls_ref(link).avdtp.as_ref().is_some_and(|a| cid == a.signal_local) {
            self.on_own_avdtp_answer_locked(st, link, &pdu[4..]);
        } else {
            log::info("aap", format!("dropped PDU cid 0x{cid:04X} ({} bytes): no open channel", pdu.len() - 4));
        }
    }

    // Only for commands signaling_is_ours_locked accepted (at least 4 bytes).
    fn on_signaling_locked(&self, st: &mut State, link: &Arc<Link>, sig: &[u8]) {
        let code = sig[0];
        let id = sig[1];
        let d = &sig[4..];
        let ch = st.ls_ref(link).aap.clone();
        log::info(
            "aap",
            format!("{:012X}: signaling 0x{code:02X} id 0x{id:02X} {}", link.address, hex(&d[..d.len().min(12)])),
        );
        let decline_cid = st.ls_ref(link).decline.as_ref().map(|d| d.local_cid);
        if code == 0x03 && d.len() >= 8 {
            let result = u16_at(d, 4);
            if result == 1 {
                return; // pending
            }
            let Some(request) = st.ls(link).ids.remove(&id) else { return };
            if is_decline_request(st, link, &request) {
                self.on_decline_connected_locked(st, link, result, u16_at(d, 0));
                return;
            }
            let Some(requester) = request.channel else {
                if request.code == 0x02 && result == 0 {
                    self.signal_locked(st, link, None, 0x06, &cids(u16_at(d, 0), request.cid), 0);
                }
                return;
            };
            if !ch.as_ref().is_some_and(|ch| Arc::ptr_eq(ch, &requester)) {
                // The app gave up before the AirPods answered: close what they opened.
                if result == 0 {
                    self.signal_locked(st, link, None, 0x06, &cids(u16_at(d, 0), requester.local_cid), 0);
                }
                return;
            }
            let ch = requester;
            if result != 0 {
                log::warn("aap", format!("{:012X}: connection refused, result {result}", link.address));
                drop_locked(st, &ch);
                ch.end(protocol::ERROR_REFUSED);
                return;
            }
            let remote = u16_at(d, 0);
            ch.remote_cid.store(remote, SeqCst);
            let config = [remote as u8, (remote >> 8) as u8, 0, 0, 0x01, 2, OUR_MTU as u8, (OUR_MTU >> 8) as u8];
            self.signal_locked(st, link, Some(&ch), 0x04, &config, 0);
        } else if code == 0x04 && decline_cid.is_some_and(|c| u16_at(d, 0) == c) {
            let remote = st.ls_ref(link).decline.as_ref().unwrap().remote_cid;
            self.send_command_locked(st, link, 0x05, id, &[remote as u8, (remote >> 8) as u8, 0, 0, 0, 0]);
            st.ls(link).decline_mut().remote_configured = true;
            self.check_decline_open_locked(st, link);
        } else if code == 0x04
            && let Some(ch) = ch
        {
            let remote = ch.remote_cid();
            self.send_command_locked(st, link, 0x05, id, &[remote as u8, (remote >> 8) as u8, 0, 0, 0, 0]);
            ch.remote_configured.store(true, SeqCst);
            check_open_locked(st, &ch);
        } else if code == 0x05 && d.len() >= 6 {
            let result = u16_at(d, 4);
            if result == 4
            /* pending */
            {
                return;
            }
            // Only the answer to this channel's own request counts: a late answer for an earlier channel may
            // name the same CID.
            let Some(request) = st.ls(link).ids.remove(&id) else { return };
            if is_decline_request(st, link, &request) {
                if result != 0 {
                    log::warn(
                        "hfp",
                        format!("{:012X}: Hands-Free decline: configuration refused, result {result}", link.address),
                    );
                    self.close_decline_locked(st, link);
                    return;
                }
                st.ls(link).decline_mut().local_configured = true;
                self.check_decline_open_locked(st, link);
                return;
            }
            let Some(ch) = ch else { return };
            if !same_channel(&request.channel, &ch) {
                return;
            }
            if result != 0 {
                log::warn("aap", format!("{:012X}: configuration refused, result {result}", link.address));
                self.signal_locked(st, link, None, 0x06, &cids(ch.remote_cid(), ch.local_cid), 0);
                drop_locked(st, &ch);
                ch.end(protocol::ERROR_REFUSED);
                return;
            }
            ch.local_configured.store(true, SeqCst);
            check_open_locked(st, &ch);
        } else if code == 0x06 && decline_cid.is_some_and(|c| u16_at(d, 0) == c) {
            let (local, remote) = {
                let decline = st.ls_ref(link).decline.as_ref().unwrap();
                (decline.local_cid, decline.remote_cid)
            };
            self.send_command_locked(st, link, 0x07, id, &cids(local, remote));
            log::info("hfp", format!("{:012X}: Hands-Free decline: channel closed by the AirPods", link.address));
            self.stop_voice_locked(st, link, "Hands-Free closed by the AirPods");
            self.decline_ended_locked(st, link);
        } else if code == 0x06
            && let Some(ch) = ch
        {
            self.send_command_locked(st, link, 0x07, id, &cids(ch.local_cid, ch.remote_cid()));
            log::info("aap", format!("{:012X}: channel closed by the AirPods", link.address));
            drop_locked(st, &ch);
            ch.end(0);
        } else if code == 0x07 {
            let closed = st.ls(link).ids.remove(&id);
            if let Some(closed) = closed {
                let closing = st
                    .ls_ref(link)
                    .decline
                    .as_ref()
                    .is_some_and(|d| d.step == DeclineStep::Closing && closed.cid == d.local_cid);
                if closing {
                    self.decline_ended_locked(st, link);
                }
            }
        } else if code == 0x01 {
            let Some(rejected) = st.ls(link).ids.remove(&id) else { return };
            if ch.as_ref().is_some_and(|ch| same_channel(&rejected.channel, ch) && !ch.is_open()) {
                let ch = ch.unwrap();
                log::warn("aap", format!("{:012X}: command rejected", link.address));
                drop_locked(st, &ch);
                ch.end(protocol::ERROR_REFUSED);
            } else if is_decline_request(st, link, &rejected) {
                log::warn("hfp", format!("{:012X}: Hands-Free decline: command rejected", link.address));
                self.decline_ended_locked(st, link);
            }
        } else if code == 0x02 && d.len() >= 4 {
            // refuses_rfcomm_locked said so: "PSM not supported", Windows never sees the request.
            // Waiting too: the ACL pipe may deliver their request before the event pipe's Encryption Change.
            if let Some(decline) = st.ls(link).decline.as_mut()
                && matches!(decline.step, DeclineStep::Waiting | DeclineStep::Connecting)
                && decline.gateway.is_none()
            {
                decline.peer_rfcomm_refused = true;
            }
            log::info(
                "hfp",
                format!("{:012X}: Hands-Free is off in Windows: the AirPods' RFCOMM channel refused", link.address),
            );
            self.send_command_locked(st, link, 0x03, id, &[0, 0, d[2], d[3], 0x02, 0x00, 0, 0]);
        }
    }

    // AirPods whose Hands-Free service is off in Windows
    // never sets Hands-Free up, and the
    // holds back their settings report until their own attempt times out.
    // A Hands-Free connection from here ends that
    // wait at once.
    fn prepare_decline_locked(&self, st: &mut State, link: &Arc<Link>) {
        let (aap, channel) = bluetooth_registry::read_services(link.address);
        st.ls(link).aap_device = aap;
        if !aap || bluetooth_registry::hands_free_enabled(st.local_address, link.address) != Some(false) {
            return;
        }
        if channel == 0 {
            log::info(
                "hfp",
                format!(
                    "{:012X}: Hands-Free is off in Windows, but no cached Hands-Free channel: not declined",
                    link.address
                ),
            );
            return;
        }
        let hd = self.hd_voice_on(link.address);
        let cid = next_cid_locked(st);
        st.ls(link).decline = Some(HandsFreeDecline::new(cid, channel, if hd { Some(HandsFreeAg::new()) } else { None }));
        log::info(
            "hfp",
            if hd {
                format!("{:012X}: HD voice: running Hands-Free on RFCOMM channel {channel} once encrypted", link.address)
            } else {
                format!(
                    "{:012X}: Hands-Free is off in Windows: declining it on RFCOMM channel {channel} once encrypted",
                    link.address
                )
            },
        );
    }

    pub(crate) fn connect_decline_locked(&self, st: &mut State, link: &Arc<Link>) {
        let decline = st.ls(link).decline_mut();
        decline.step = DeclineStep::Connecting;
        let (local, id) = (decline.local_cid, decline.id);
        self.signal_locked(st, link, None, 0x02, &cids(RFCOMM_PSM, local), local);
        self.cut_decline_short(link, id, DECLINE_TIMEOUT);
    }

    fn on_decline_connected_locked(&self, st: &mut State, link: &Arc<Link>, result: u16, remote_cid: u16) {
        if result != 0 {
            log::info(
                "hfp",
                format!("{:012X}: Hands-Free decline: the AirPods refused the RFCOMM channel, result {result}", link.address),
            );
            let ls = st.ls(link);
            let retry = result == L2CAP_NO_RESOURCES
                && ls.startup_decline_retry == StartupDeclineRetry::Available
                && ls.decline.as_ref().is_some_and(|d| {
                    d.peer_rfcomm_refused && d.step == DeclineStep::Connecting && d.gateway.is_none()
                });
            if retry {
                ls.startup_decline_retry = StartupDeclineRetry::Pending(ls.decline.as_ref().unwrap().dlci >> 1);
            }
            // Free the failed attempt so an HD voice gateway can take over during the pause.
            self.decline_ended_locked(st, link);
            if retry {
                let link = link.clone();
                self.after(DECLINE_RETRY_DELAY, move |proxy, st| {
                    proxy.retry_startup_decline_locked(st, &link, refuses_rfcomm_locked);
                });
            }
            return;
        }
        let decline = st.ls(link).decline_mut();
        decline.remote_cid = remote_cid;
        let local = decline.local_cid;
        self.signal_locked(st, link, None, 0x04, &[remote_cid as u8, (remote_cid >> 8) as u8, 0, 0], local);
    }

    fn retry_startup_decline_locked(&self, st: &mut State, link: &Arc<Link>, hands_free_off: fn(&State, &Link) -> bool) {
        if !st.is_current(link) {
            return;
        }
        let ls = st.ls(link);
        let StartupDeclineRetry::Pending(channel) = ls.startup_decline_retry else { return };
        ls.startup_decline_retry = StartupDeclineRetry::Used;
        if !ls.encrypted
            || ls.decline.is_some()
            || !ls.windows_rfcomm.is_empty()
            || !ls.rfcomm_requests.is_empty()
            || !ls.rfcomm_answered.is_empty()
            || ls.call_audio
            || ls.mic_streaming
            || ls.mic_reported
            || ls.a2dp_held
            || ls.avdtp.as_ref().is_some_and(|a| a.streaming || a.windows_streaming)
            || self.hd_voice_on(link.address)
            || !hands_free_off(st, link)
        {
            return;
        }
        let cid = next_cid_locked(st);
        st.ls(link).decline = Some(HandsFreeDecline::new(cid, channel, None));
        log::info("hfp", format!("{:012X}: retrying startup Hands-Free decline after concurrent RFCOMM requests", link.address));
        self.connect_decline_locked(st, link);
    }

    fn check_decline_open_locked(&self, st: &mut State, link: &Arc<Link>) {
        let decline = st.ls(link).decline_mut();
        if decline.remote_configured && decline.local_configured && decline.step == DeclineStep::Connecting {
            decline.step = DeclineStep::Mux;
            let remote = decline.remote_cid;
            self.send_l2cap_locked(st, link, remote, &rfcomm::command(0, rfcomm::SABM));
        }
    }

    // Multiplexer up, PN, Hands-Free DLC up, Modem Status, then the AirPods' first AT command (AT+BRSF) gets ERROR and
    // everything is closed again (also without one within SILENT_TIMEOUT); with HD voice our gateway answers instead.
    fn on_decline_frame_locked(&self, st: &mut State, link: &Arc<Link>, frame: &[u8]) {
        let Some((dlci, control, info)) = rfcomm::try_parse(frame) else { return };
        let decline = st.ls(link).decline_mut();
        let (ddlci, remote, gateway, step) = (decline.dlci, decline.remote_cid, decline.gateway.is_some(), decline.step);
        // Frame kind and size only, never the content (our Hands-Free gateway logs its AT commands).
        if !gateway || dlci != ddlci || control != rfcomm::UIH {
            log::info(
                "hfp",
                format!(
                    "{:012X}: RFCOMM in: DLC {dlci}, control 0x{control:02X}, {} bytes, step {step:?}",
                    link.address,
                    info.len()
                ),
            );
        }
        if dlci == ddlci {
            decline.remote_credits += rfcomm::credits(frame) as i32;
        }
        let ua_or_dm = control == rfcomm::UA || control == rfcomm::DM;
        if control == rfcomm::UA && dlci == 0 && step == DeclineStep::Mux {
            decline.step = DeclineStep::Pn;
            self.send_l2cap_locked(st, link, remote, &rfcomm::parameter_negotiation(ddlci));
        } else if control == rfcomm::UIH
            && dlci == 0
            && step == DeclineStep::Pn
            && !info.is_empty()
            && info[0] >> 2 == rfcomm::PN_TYPE
            && (info[0] & 0x02) == 0
        {
            // The PN answer's last byte: the credits the AirPods give us.
            decline.remote_credits = if info.len() >= 10 { info[9] as i32 } else { 0 };
            decline.step = DeclineStep::Dlc;
            self.send_l2cap_locked(st, link, remote, &rfcomm::command(ddlci, rfcomm::SABM));
        } else if control == rfcomm::UA && dlci == ddlci && step == DeclineStep::Dlc {
            decline.step = DeclineStep::Open;
            let id = decline.id;
            self.send_l2cap_locked(st, link, remote, &rfcomm::modem_status(ddlci));
            if !gateway {
                self.cut_decline_short(link, id, SILENT_TIMEOUT);
            }
        } else if control == rfcomm::UIH && dlci == ddlci && step == DeclineStep::Open && !info.is_empty() && gateway {
            self.on_gateway_data_locked(st, link, info);
        } else if ua_or_dm && dlci == ddlci && matches!(step, DeclineStep::Dlc | DeclineStep::ClosingDlc) {
            decline.step = DeclineStep::ClosingMux;
            self.send_l2cap_locked(st, link, remote, &rfcomm::command(0, rfcomm::DISC));
        } else if ua_or_dm && dlci == 0 && matches!(step, DeclineStep::Mux | DeclineStep::ClosingMux) {
            self.close_decline_locked(st, link);
        } else if control == rfcomm::DISC {
            self.send_l2cap_locked(st, link, remote, &rfcomm::response(dlci, rfcomm::UA));
            if dlci == 0 {
                self.close_decline_locked(st, link);
            } else if dlci == ddlci && step == DeclineStep::Open {
                st.ls(link).decline_mut().step = DeclineStep::ClosingMux;
                self.send_l2cap_locked(st, link, remote, &rfcomm::command(0, rfcomm::DISC));
            }
        } else if control == rfcomm::UIH && dlci == 0 && !info.is_empty() && (info[0] & 0x02) != 0 {
            // A multiplexer command (Modem Status and the like): answered with the same values.
            let mut answer = info.to_vec();
            answer[0] &= 0xFD;
            self.send_l2cap_locked(st, link, remote, &rfcomm::data(0, &answer));
        } else if control == rfcomm::UIH && dlci == ddlci && step == DeclineStep::Open && !info.is_empty() {
            log::info(
                "hfp",
                format!(
                    "{:012X}: Hands-Free decline: first command ({} bytes) answered ERROR, closing",
                    link.address,
                    info.len()
                ),
            );
            self.send_l2cap_locked(st, link, remote, &rfcomm::data(ddlci, AT_ERROR));
            st.ls(link).decline_mut().step = DeclineStep::ClosingDlc;
            self.send_l2cap_locked(st, link, remote, &rfcomm::command(ddlci, rfcomm::DISC));
        }
    }

    // The link's decline stays until the AirPods answer the Disconnection Request (signaling 0x07), so their late
    // frames still land here.
    pub(crate) fn close_decline_locked(&self, st: &mut State, link: &Arc<Link>) {
        if st.ls(link).decline_mut().step == DeclineStep::Closing {
            return;
        }
        self.stop_voice_locked(st, link, "Hands-Free closing");
        log::info("hfp", format!("{:012X}: Hands-Free decline: closing the RFCOMM channel", link.address));
        let decline = st.ls(link).decline_mut();
        decline.step = DeclineStep::Closing;
        if decline.remote_cid == 0 {
            self.decline_ended_locked(st, link);
            return;
        }
        let (local, remote) = (decline.local_cid, decline.remote_cid);
        self.signal_locked(st, link, None, 0x06, &cids(remote, local), 0);
    }

    fn cut_decline_short(&self, link: &Arc<Link>, decline_id: u64, delay: Duration) {
        let link = link.clone();
        self.after(delay, move |proxy, st| {
            let stale = match st.ls_ref(&link).decline.as_ref() {
                Some(d) if d.id == decline_id => {
                    d.step == DeclineStep::Closing || (d.gateway.is_some() && d.step == DeclineStep::Open)
                }
                _ => true,
            };
            if stale || !st.is_current(&link) {
                return;
            }
            let step = st.ls_ref(&link).decline.as_ref().unwrap().step;
            log::warn(
                "hfp",
                format!(
                    "{:012X}: Hands-Free decline not done after {} ms (step {step:?}): closing it",
                    link.address,
                    delay.as_millis()
                ),
            );
            proxy.close_decline_locked(st, &link);
        });
    }

    pub(crate) fn hd_voice_on(&self, address: u64) -> bool {
        (locked(&self.hd_voice_on))(address)
    }
}

// Bytes of the current packet needed to decide its route: the ACL header, and for a start fragment also the L2CAP
// header and the signaling command header with its first two CIDs (16 bytes), or the whole packet if shorter.
fn acl_header_needed(st: &State) -> usize {
    if st.acl_head_have < 4 {
        return 4;
    }
    let total = 4 + u16_at(&st.acl_head, 2) as usize;
    let pb = (st.acl_head[1] >> 4) & 3;
    total.min(if pb != 1 { st.acl_head.len() } else { 4 })
}

// Records the counted packets of one transfer as sent (owner per link, in order) and tracks Windows' PDUs.
fn record_locked(st: &mut State, packets: &[u8], ours: bool) {
    for_each_packet(packets, |handle, pb, payload| {
        let Some(link) = st.links.get(&handle).cloned() else { return };
        if st.counted(&link) {
            st.ls(&link).owners.push_back(ours);
            st.outstanding += 1;
        }
        if !ours {
            // Track Windows' L2CAP PDU so ours are not sent between its fragments.
            let ls = st.ls(&link);
            if pb != 1 && payload.len() >= 2 {
                ls.windows_remaining = 0.max(4 + u16_at(payload, 0) as i32 - payload.len() as i32);
            } else if pb == 1 {
                ls.windows_remaining = 0.max(ls.windows_remaining - payload.len() as i32);
            }
        }
    });
}

fn ours_outstanding_locked(st: &State) -> i32 {
    st.links.values().map(|l| st.ls_ref(l).owners.iter().filter(|&&o| o).count() as i32).sum()
}

fn owners_text(st: &State) -> String {
    let mut parts = Vec::new();
    for l in st.links.values() {
        let owners = &st.ls_ref(l).owners;
        if !owners.is_empty() {
            let ours = owners.iter().filter(|&&o| o).count();
            parts.push(format!("0x{:03X}: {} ({ours} ours)", l.handle, owners.len()));
        }
    }
    parts.join(", ")
}

fn counted_locked(st: &State, packets: &[u8]) -> i32 {
    let mut n = 0;
    for_each_packet(packets, |handle, _, _| {
        if st.links.get(&handle).is_some_and(|link| st.counted(link)) {
            n += 1;
        }
    });
    n
}

// The app's AAP 0x58 mic START (true) or STOP (false), else None.
fn mic_command(p: &[u8]) -> Option<bool> {
    if p.len() >= 9 && p[0] == 0x04 && p[2] == 0x04 && p[4] == 0x58 && p[5] == 0x00 && p[6] == 0x00 {
        match p[8] {
            0x09 => Some(true),
            0x02 => Some(false),
            _ => None,
        }
    } else {
        None
    }
}

pub(crate) fn next_cid_locked(st: &mut State) -> u16 {
    let cid = st.next_cid;
    st.next_cid = if st.next_cid == 0x7FFF { FIRST_CID } else { st.next_cid + 1 };
    cid
}

// A signaling frame longer than its first command holds several; while we have a channel or requests on the link,
// it is taken whole and split per command.
fn has_several_commands(head: &[u8]) -> bool {
    head.len() >= 12 && u16_at(head, 4) as u32 > 4 + u16_at(head, 10) as u32
}

// Windows answers an RFCOMM channel from the AirPods while their Hands-Free service is off, but never their first
// Hands-Free command: the AirPods hold back their settings report until it times out. Read from Windows' own
// state each time, so a change in Near or in Windows' settings applies at once.
fn refuses_rfcomm_locked(st: &State, link: &Link) -> bool {
    st.ls_ref(link).aap_device && bluetooth_registry::hands_free_enabled(st.local_address, link.address) == Some(false)
}

fn check_open_locked(st: &State, ch: &Arc<AapChannel>) {
    if ch.remote_configured.load(SeqCst) && ch.local_configured.load(SeqCst) && !ch.is_open() {
        ch.is_open.store(true, SeqCst);
        ch.try_set_opened(0);
        if ch.link().is_some_and(|link| st.ls_ref(&link).call_audio) {
            ch.send_call_audio(true);
        }
    }
}

pub(crate) fn drop_locked(st: &mut State, ch: &Arc<AapChannel>) {
    if let Some(link) = ch.link() {
        let ls = st.ls(&link);
        if same_channel(&ls.aap, ch) {
            // Without a channel the AirPods mic cannot stream here, and its last report would hold call audio setups.
            ls.aap = None;
            ls.mic_streaming = false;
            ls.mic_reported = false;
        }
    }
    ch.is_open.store(false, SeqCst);
}

pub(crate) fn is_decline_request(st: &State, link: &Link, request: &Request) -> bool {
    request.channel.is_none() && st.ls_ref(link).decline.as_ref().is_some_and(|d| request.cid == d.local_cid)
}

// Tells the app that call audio (Hands-Free) starts or ended on the link, so it stops the AirPods' mic stream
// before the call audio link is up: both at once make the controller fail.
fn set_call_audio_locked(st: &mut State, link: &Link, on: bool, why: &str) {
    let ls = st.ls(link);
    if ls.call_audio == on {
        return;
    }
    ls.call_audio = on;
    log::info("hci", format!("{:012X}: call audio {} ({why})", link.address, if on { "starting" } else { "ended" }));
    if let Some(ch) = ls.aap.as_ref().filter(|ch| ch.is_open()) {
        ch.send_call_audio(on);
    }
}

pub(crate) fn find_link_locked(st: &State, address: u64) -> Option<Arc<Link>> {
    st.links.values().find(|l| !l.le && l.address == address).cloned()
}

pub(crate) fn has_sco_locked(st: &State, address: u64) -> bool {
    st.sco_links.values().any(|&a| a == address)
}

// Commands whose parameters may hold a key or pairing value. Link control (OGF 0x01) by default, as its request replies
// carry link keys, PINs, passkeys and OOB data; only the connection commands below are logged. Also
// Write_Stored_Link_Key, LE_Encrypt, LE_Enable_Encryption, LE_Long_Term_Key_Request_Reply and
// LE_Add_Device_To_Resolving_List (IRKs).
fn carries_key(opcode: u16) -> bool {
    if opcode >> 10 == 0x01 {
        // Inquiry (cancel), Create_Connection, Disconnect, Create_Connection_Cancel, Accept / Reject_Connection_Request,
        // Change_Connection_Packet_Type, Authentication_Requested, Set_Connection_Encryption, Remote_Name_Request
        // (cancel), Read_Remote_(Extended_)Features, Read_Remote_Version_Information, the (Enhanced_)Setup / Accept /
        // Reject_Synchronous_Connection commands.
        return !matches!(
            opcode,
            0x0401
                | 0x0402
                | 0x0405
                | 0x0406
                | 0x0408
                | 0x0409
                | 0x040A
                | 0x040F
                | 0x0411
                | 0x0413
                | 0x0419
                | 0x041A
                | 0x041B
                | 0x041C
                | 0x041D
                | 0x0428
                | 0x0429
                | 0x042A
                | 0x043D
                | 0x043E
        );
    }
    matches!(opcode, 0x0C11 | 0x2017 | 0x2019 | 0x201A | 0x2027)
}

// Return_Link_Keys, Link_Key_Notification, User_Passkey_Notification, LE Generate_DHKey_Complete.
fn event_carries_secret(e: &[u8]) -> bool {
    // 0x33: User Confirmation Request carries the pairing's comparison number.
    matches!(e[0], 0x15 | 0x18 | 0x33 | 0x3B) || (e[0] == 0x3E && e.len() >= 3 && e[2] == 0x09)
}

// Legacy and extended LE advertising (parameters, data, enable, sets): Windows repeats them all day, and their
// failures still log.
fn is_advertising(opcode: u16) -> bool {
    matches!(opcode, 0x2006..=0x200A | 0x2035..=0x2039 | 0x203C | 0x203D)
}

// Skips advertising reports and Number_Of_Completed_Packets. Failed commands and link events (connection,
// disconnection, encryption, hardware error, role change, call audio) always log; the rest via first_of_kind.
// Events and answers carrying a key or secret are logged by code only.
fn log_event(e: &[u8]) {
    if e[0] == 0x13 || (e[0] == 0x3E && e.len() >= 3 && matches!(e[2], 0x02 | 0x0B | 0x0D)) {
        return;
    }
    let secret = event_carries_secret(e);
    if e[0] == 0x0E && e.len() >= 6 {
        let opcode = u16_at(e, 3);
        if e[5] != 0 || (!is_advertising(opcode) && first_of_kind(&format!("command complete 0x{opcode:04X}"))) {
            let parameters = if answer_carries_secret(opcode) {
                "(return parameters not logged)".to_string()
            } else {
                hex(&e[6..6 + (e.len() - 6).min(32)])
            };
            log::info("hci", format!("command complete 0x{opcode:04X} status {} {parameters}", e[5]));
        }
    } else if e[0] == 0x0F && e.len() >= 6 {
        let opcode = u16_at(e, 4);
        if e[2] != 0 || (!is_advertising(opcode) && first_of_kind(&format!("command status 0x{opcode:04X}"))) {
            log::info("hci", format!("command status 0x{opcode:04X} status {}", e[2]));
        }
    } else {
        let code = if e[0] == 0x3E && e.len() >= 3 {
            format!("event 0x{:02X}/{:02X}", e[0], e[2])
        } else {
            format!("event 0x{:02X}", e[0])
        };
        if matches!(e[0], 0x03 | 0x05 | 0x08 | 0x10 | 0x12 | 0x2C | 0x30) || first_of_kind(&code) {
            let parameters = if secret {
                "(parameters not logged: they carry a key)".to_string()
            } else {
                hex(&e[2..2 + (e.len() - 2).min(32)])
            };
            log::info("hci", format!("{code} {parameters}"));
        }
    }
}

// True for the first command or event of its kind; later ones are only counted, all kinds in one line at most once a
// minute.
fn first_of_kind(kind: &str) -> bool {
    let mut r = locked(&REPEATS);
    let elapsed = tick_ms() - r.since;
    if elapsed >= 60_000 {
        if let Some(summary) = r.summary() {
            log::info("hci", format!("repeated in the last {} s: {summary}", elapsed / 1000));
        }
        r.since += elapsed;
    }
    r.first(kind)
}

// Command answers with secrets: Read_Local_OOB_(Extended_)Data (pairing values), LE_Encrypt, LE_Rand.
fn answer_carries_secret(opcode: u16) -> bool {
    matches!(opcode, 0x0C57 | 0x0C7D | 0x2017 | 0x2018)
}

fn end_channel_locked(st: &mut State, link: &Link, error: u32) {
    if let Some(ch) = st.ls_ref(link).aap.clone() {
        drop_locked(st, &ch);
        ch.end(error);
    }
}

// Mic audio queued for the app is capped (~30 ms per packet): an app slower than real time gets dropped audio
// instead of an ever-growing delay. Control packets always pass.
const MAX_QUEUED_AUDIO: i32 = 4;
// HD voice uplink queued for the app is capped like the AAP mic audio.
const MAX_QUEUED_VOICE: i32 = 16;
// HD voice downlink from the app, and the silent unit sent when it runs dry. At most ~60 ms wait (oldest dropped),
// so a sender running ahead of the link never adds delay.
const DOWNLINK_PACKETS: usize = 8;
const CVSD_MAX_DOWNLINK: usize = 60 * 16;
const H2_SEQUENCE: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];

struct Downlink {
    max: usize,
    data: VecDeque<u8>,
    silence: Option<Vec<u8>>,
    silent_fills: i64,
    overflow_bytes: i64,
    // HFP codec of the voice link while it is up.
    codec: i32,
    sequence: u8,
    h2: usize,
}

impl Downlink {
    // Our own sequence numbers on outgoing data: mSBC's H2 header per 60-byte packet, the [sequence][length] units of
    // Apple's codecs; CVSD PCM stays as it is.
    fn stamp(&mut self, units: &mut [u8]) {
        if self.codec == 2 {
            let mut at = 0;
            while at + 1 < units.len() {
                units[at + 1] = H2_SEQUENCE[self.h2];
                self.h2 = (self.h2 + 1) % H2_SEQUENCE.len();
                at += 60;
            }
            return;
        }
        if self.codec == 1 {
            return;
        }
        let mut unit = 0usize;
        while unit + 2 <= units.len() && units[unit + 1] > 0 && unit + 2 + units[unit + 1] as usize <= units.len() {
            units[unit] = self.sequence;
            self.sequence = self.sequence.wrapping_add(1);
            unit += 2 + units[unit + 1] as usize;
        }
    }
}

/// One AAP channel per app connection; its framed pipe messages for the app go to the `mpsc::Sender` given to
/// `HciProxy::open`; dropping the sender ends the messages.
///
/// How pipes.rs uses it (`AapPipeServer::serve`):
/// 1. `let (tx, rx) = mpsc::channel(); let (error, ch) = hci.open(address, &gone, tx)` on the connection's thread
///    (blocks up to 10 s); `gone` is an `AtomicBool` the pipe reader sets when the app goes away during the open.
/// 2. Write the 0x02 reply with `error`; if that write fails and `ch` is Some, call `hci.close(&ch)`. Stop if None.
/// 3. A dedicated writer thread does `for m in rx { write m; ch.sent(&m) }` (the loop ends after the channel ended and
///    its last message, then the writer disposes of the pipe).
/// 4. Each message from the app: 0xF1/0xF2/0xF3 go to `hci.on_voice_message(&ch, msg)`, anything else to
///    `hci.send(&ch, msg)`, stopping when it returns false.
/// 5. When the read loop ends for any reason: `hci.close(&ch)`, then wait for the writer thread.
pub struct AapChannel {
    // A weak reference, so a link nothing else holds can go (a gone link had its
    // channel dropped already, so every use of it was a no-op).
    link: Weak<Link>,
    pub local_cid: u16,
    pub(crate) remote_cid: AtomicU16,
    pub(crate) request_sent: AtomicBool,
    pub(crate) remote_configured: AtomicBool,
    pub(crate) local_configured: AtomicBool,
    pub(crate) is_open: AtomicBool,
    opened: Mutex<Option<u32>>,
    opened_changed: Condvar,
    // Read by one dedicated writer thread (pipes): no thread pool hop between the radio and the app.
    messages: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    queued_audio: AtomicI32,
    dropped_audio: AtomicI64,
    queued_voice: AtomicI32,
    dropped_voice: AtomicI64,
    downlink: Mutex<Downlink>,
}

impl AapChannel {
    pub(crate) fn new(link: &Arc<Link>, local_cid: u16, messages: mpsc::Sender<Vec<u8>>) -> AapChannel {
        AapChannel {
            link: Arc::downgrade(link),
            local_cid,
            remote_cid: AtomicU16::new(0),
            request_sent: AtomicBool::new(false),
            remote_configured: AtomicBool::new(false),
            local_configured: AtomicBool::new(false),
            is_open: AtomicBool::new(false),
            opened: Mutex::new(None),
            opened_changed: Condvar::new(),
            messages: Mutex::new(Some(messages)),
            queued_audio: AtomicI32::new(0),
            dropped_audio: AtomicI64::new(0),
            queued_voice: AtomicI32::new(0),
            dropped_voice: AtomicI64::new(0),
            downlink: Mutex::new(Downlink {
                max: DOWNLINK_PACKETS * 60,
                data: VecDeque::new(),
                silence: None,
                silent_fills: 0,
                overflow_bytes: 0,
                codec: 0,
                sequence: 0,
                h2: 0,
            }),
        }
    }

    pub(crate) fn link(&self) -> Option<Arc<Link>> {
        self.link.upgrade()
    }

    pub fn remote_cid(&self) -> u16 {
        self.remote_cid.load(SeqCst)
    }

    pub fn is_open(&self) -> bool {
        self.is_open.load(SeqCst)
    }

    // Sets the open's result once; false when it was set already.
    pub(crate) fn try_set_opened(&self, error: u32) -> bool {
        let mut opened = locked(&self.opened);
        if opened.is_some() {
            return false;
        }
        *opened = Some(error);
        self.opened_changed.notify_all();
        true
    }

    // Waits for the open's result: ERROR_TIMEOUT on timeout or cancellation.
    fn wait_opened(&self, timeout: Duration, cancelled: &AtomicBool) -> u32 {
        let deadline = Instant::now() + timeout;
        let mut opened = locked(&self.opened);
        loop {
            if let Some(error) = *opened {
                return error;
            }
            let now = Instant::now();
            if cancelled.load(SeqCst) || now >= deadline {
                return protocol::ERROR_TIMEOUT;
            }
            // shortcut: the cancellation flag is polled every 50 ms instead of waking the wait; fine for an app
            // that went away.
            let slice = (deadline - now).min(Duration::from_millis(50));
            opened = self.opened_changed.wait_timeout(opened, slice).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    pub fn deliver(&self, packet: &[u8]) {
        let audio = is_audio(packet);
        if audio && self.queued_audio.fetch_add(1, SeqCst) + 1 > MAX_QUEUED_AUDIO {
            self.queued_audio.fetch_sub(1, SeqCst);
            let dropped = self.dropped_audio.fetch_add(1, SeqCst) + 1;
            if dropped == 1 || dropped % 100 == 0 {
                log::warn("aap", format!("the app reads the mic slower than real time: {dropped} audio packets dropped so far"));
            }
            return;
        }
        let mut m = Vec::with_capacity(1 + packet.len());
        m.push(protocol::AAP_DATA);
        m.extend_from_slice(packet);
        self.post(m);
    }

    /// Queues the call audio (Hands-Free) state of the channel's link for the app.
    pub fn send_call_audio(&self, on: bool) {
        self.post(vec![protocol::AAP_CALL_AUDIO, on as u8]);
    }

    pub fn send_voice_state(&self, state: u8, codec: i32, slots: i32, rx_length: i32, tx_length: i32) {
        let mut m = vec![0u8; 1 + 1 + 2 + 1 + 2 + 2];
        m[0] = protocol::VOICE_STATE;
        m[1] = state;
        put_u16(&mut m, 2, codec as u16);
        m[4] = slots as u8;
        put_u16(&mut m, 5, rx_length as u16);
        put_u16(&mut m, 7, tx_length as u16);
        {
            let mut d = locked(&self.downlink);
            d.codec = if state == 1 { codec } else { 0 };
            d.max = if codec == 1 { CVSD_MAX_DOWNLINK } else { DOWNLINK_PACKETS * tx_length.max(60) as usize };
            if state != 1 {
                d.data.clear();
                d.silence = None;
                log::info(
                    "hfp",
                    format!(
                        "downlink: {} packets filled with silence, {} bytes dropped (queue full)",
                        d.silent_fills, d.overflow_bytes
                    ),
                );
                d.silent_fills = 0;
                d.overflow_bytes = 0;
            }
        }
        self.post(m);
    }

    pub fn send_voice_data(&self, payload: &[u8]) {
        if self.queued_voice.fetch_add(1, SeqCst) + 1 > MAX_QUEUED_VOICE {
            self.queued_voice.fetch_sub(1, SeqCst);
            let dropped = self.dropped_voice.fetch_add(1, SeqCst) + 1;
            if dropped == 1 || dropped % 100 == 0 {
                log::warn(
                    "hfp",
                    format!("the app reads the voice link slower than real time: {dropped} messages dropped so far"),
                );
            }
            return;
        }
        let mut m = Vec::with_capacity(1 + payload.len());
        m.push(protocol::VOICE_DATA);
        m.extend_from_slice(payload);
        self.post(m);
    }

    /// Queues downlink data from the app; it must start and end on unit boundaries of the link's framing.
    pub fn add_downlink(&self, data: &[u8]) {
        let mut units = data.to_vec();
        let mut d = locked(&self.downlink);
        if d.codec == 0 {
            // No link up: what the app still sends for one that ended never goes out on the next.
            return;
        }
        d.stamp(&mut units);
        d.data.extend(units);
        if d.data.len() > d.max {
            // Whole units only (the silent unit's length), so the stream stays aligned to its framing.
            let unit = d.silence.as_ref().map_or(1, |s| s.len()).max(1);
            let excess = d.data.len() - d.max;
            let drop = d.data.len().min(excess.div_ceil(unit) * unit);
            d.data.drain(..drop);
            d.overflow_bytes += drop as i64;
        }
    }

    pub fn set_silence(&self, unit: &[u8]) {
        locked(&self.downlink).silence = if unit.is_empty() { None } else { Some(unit.to_vec()) };
    }

    /// The next `length` downlink bytes; silent units (else zeros) where the app sent none.
    pub fn take_downlink(&self, length: usize) -> Vec<u8> {
        let mut d = locked(&self.downlink);
        if d.data.len() < length && d.silence.is_some() {
            d.silent_fills += 1;
        }
        while d.data.len() < length {
            let Some(mut unit) = d.silence.clone() else { break };
            d.stamp(&mut unit);
            d.data.extend(unit);
        }
        let mut packet = vec![0u8; length];
        let n = length.min(d.data.len());
        for (dest, b) in packet.iter_mut().zip(d.data.drain(..n)) {
            *dest = b;
        }
        packet
    }

    // Ignored once the channel ended.
    fn post(&self, message: Vec<u8>) {
        if let Some(tx) = locked(&self.messages).as_ref() {
            let _ = tx.send(message);
        }
    }

    fn complete_adding(&self) {
        *locked(&self.messages) = None;
    }

    /// A message for the app reached its pipe.
    pub fn sent(&self, message: &[u8]) {
        if message.len() > 1 && message[0] == protocol::AAP_DATA && is_audio(&message[1..]) {
            self.queued_audio.fetch_sub(1, SeqCst);
        } else if !message.is_empty() && message[0] == protocol::VOICE_DATA {
            self.queued_voice.fetch_sub(1, SeqCst);
        }
    }

    /// Ends the channel: an open fails with `error`, an open channel reports it to the app.
    pub fn end(&self, error: u32) {
        if self.try_set_opened(if error == 0 { protocol::ERROR_NOT_CONNECTED } else { error }) {
            self.complete_adding();
            return;
        }
        let mut m = vec![protocol::AAP_ENDED];
        m.extend_from_slice(&error.to_le_bytes());
        self.post(m);
        self.complete_adding();
    }
}

// AAP 0x58 inbound mic audio: 04 00 04 00 58 00 01 00 ...
fn is_audio(p: &[u8]) -> bool {
    p.len() >= 8 && p[0] == 0x04 && p[2] == 0x04 && p[4] == 0x58 && p[5] == 0x00 && p[6] == 0x01
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_decline_retries_after_both_sides_refuse_rfcomm() {
        let proxy = HciProxy::new();
        let link = Link::new(1, 0x1122_3344_5566, false);
        let mut st = proxy.lock();
        st.add_link(link.clone());
        st.ls(&link).encrypted = true;
        let first_cid = next_cid_locked(&mut st);
        st.ls(&link).decline = Some(HandsFreeDecline::new(first_cid, 7, None));
        proxy.connect_decline_locked(&mut st, &link);
        refuse_both_rfcomm_requests(&proxy, &mut st, &link);
        assert_eq!(st.ls_ref(&link).startup_decline_retry, StartupDeclineRetry::Pending(7));
        assert!(st.ls_ref(&link).decline.is_none());

        proxy.retry_startup_decline_locked(&mut st, &link, |_, _| true);
        let retry = st.ls_ref(&link).decline.as_ref().unwrap();
        assert_ne!(retry.local_cid, first_cid);
        assert_eq!(retry.step, DeclineStep::Connecting);
        assert_eq!(st.ls_ref(&link).ids.len(), 1);
        refuse_both_rfcomm_requests(&proxy, &mut st, &link);
        assert_eq!(st.ls_ref(&link).startup_decline_retry, StartupDeclineRetry::Used);
        assert!(st.ls_ref(&link).decline.is_none());
    }

    fn refuse_both_rfcomm_requests(proxy: &HciProxy, st: &mut State, link: &Arc<Link>) {
        let request_id = *st.ls_ref(link).ids.keys().next().unwrap();
        let [cid_low, cid_high] = st.ls_ref(link).decline.as_ref().unwrap().local_cid.to_le_bytes();
        proxy.on_signaling_locked(st, link, &[0x02, 7, 4, 0, RFCOMM_PSM as u8, 0, 0x40, 0]);
        proxy.on_signaling_locked(st, link, &[0x03, request_id, 8, 0, 0, 0, cid_low, cid_high, 4, 0, 0, 0]);
    }

    #[test]
    fn startup_decline_retries_when_the_airpods_request_comes_before_encryption() {
        let proxy = HciProxy::new();
        let link = Link::new(1, 0x1122_3344_5566, false);
        let mut st = proxy.lock();
        st.add_link(link.clone());
        st.ls(&link).decline = Some(HandsFreeDecline::new(next_cid_locked(&mut st), 7, None));
        proxy.on_signaling_locked(&mut st, &link, &[0x02, 7, 4, 0, RFCOMM_PSM as u8, 0, 0x40, 0]);
        st.ls(&link).encrypted = true;
        proxy.connect_decline_locked(&mut st, &link);
        let request_id = *st.ls_ref(&link).ids.keys().next().unwrap();
        let [cid_low, cid_high] = st.ls_ref(&link).decline.as_ref().unwrap().local_cid.to_le_bytes();
        proxy.on_signaling_locked(&mut st, &link, &[0x03, request_id, 8, 0, 0, 0, cid_low, cid_high, 4, 0, 0, 0]);
        assert_eq!(st.ls_ref(&link).startup_decline_retry, StartupDeclineRetry::Pending(7));
    }

    #[test]
    fn startup_decline_retry_is_skipped_while_windows_opens_rfcomm() {
        let proxy = HciProxy::new();
        let link = Link::new(1, 0x1122_3344_5566, false);
        let mut st = proxy.lock();
        st.add_link(link.clone());
        let ls = st.ls(&link);
        ls.encrypted = true;
        ls.startup_decline_retry = StartupDeclineRetry::Pending(7);
        ls.rfcomm_requests.insert(9, 0x0050);

        proxy.retry_startup_decline_locked(&mut st, &link, |_, _| true);
        assert_eq!(st.ls_ref(&link).startup_decline_retry, StartupDeclineRetry::Used);
        assert!(st.ls_ref(&link).decline.is_none());
    }

    #[test]
    fn startup_decline_retry_is_consumed_if_stereo_already_started() {
        let proxy = HciProxy::new();
        let link = Link::new(1, 0x1122_3344_5566, false);
        let mut st = proxy.lock();
        st.add_link(link.clone());
        let ls = st.ls(&link);
        ls.encrypted = true;
        ls.startup_decline_retry = StartupDeclineRetry::Pending(7);
        ls.avdtp = Some(AvdtpState {
            id: next_object_id(),
            signal_local: 0x0040,
            signal_remote: 0x0041,
            media_remote: 0x0042,
            seid: 1,
            streaming: false,
            windows_streaming: true,
            last_windows_label: 0,
            own_label: -1,
            own_sent: 0,
        });

        proxy.retry_startup_decline_locked(&mut st, &link, |_, _| true);
        assert_eq!(st.ls_ref(&link).startup_decline_retry, StartupDeclineRetry::Used);
        assert!(st.ls_ref(&link).decline.is_none());
        assert!(st.ls_ref(&link).ids.is_empty());
    }

    #[test]
    fn short_avdtp_answer_does_not_panic() {
        let proxy = HciProxy::new();
        let link = Link::new(0x0001, 0x1122_3344_5566, false);
        {
            let mut st = proxy.lock();
            st.acl_framed = true;
            st.add_link(link.clone());
            st.ls(&link).avdtp = Some(AvdtpState {
                id: next_object_id(),
                signal_local: 0x0040,
                signal_remote: 0x0041,
                media_remote: 0,
                seid: 1,
                streaming: true,
                windows_streaming: true,
                last_windows_label: 0,
                own_label: 3,
                own_sent: 1,
            });
        }
        // Start fragment on our AVDTP channel: L2CAP length 1, but 2 ACL bytes that read as the answer to label 3.
        proxy.feed_acl(&[0x01, 0x20, 6, 0, 1, 0, 0x40, 0x00, 0x32, 0x09]);
        let mut st = proxy.lock();
        proxy.on_own_avdtp_answer_locked(&mut st, &link, &[0x32]);
        assert_eq!(st.ls_ref(&link).avdtp.as_ref().unwrap().own_label, 3);
    }

    #[test]
    fn only_a_successful_avdtp_connection_response_opens_a_channel() {
        let proxy = HciProxy::new();
        let link = Link::new(0x0001, 0x1122_3344_5566, false);
        let mut st = proxy.lock();
        st.add_link(link.clone());
        // Connection Response id 7: DCID 0x0050, SCID 0x0040, result, status 0.
        let response = |result: u16| {
            let mut s = vec![0x03, 7, 8, 0, 0x50, 0, 0x40, 0];
            s.extend_from_slice(&result.to_le_bytes());
            s.extend_from_slice(&[0, 0]);
            s
        };
        st.ls(&link).avdtp_requests.insert(7, 0x0040);
        proxy.note_inbound_signaling_locked(&mut st, &link, &response(1));
        assert!(st.ls_ref(&link).avdtp_requests.contains_key(&7), "pending keeps the request");
        proxy.note_inbound_signaling_locked(&mut st, &link, &response(4));
        assert!(st.ls_ref(&link).avdtp.is_none());
        assert!(st.ls_ref(&link).avdtp_requests.is_empty());
        st.ls(&link).avdtp_requests.insert(7, 0x0040);
        proxy.note_inbound_signaling_locked(&mut st, &link, &response(0));
        assert_eq!(st.ls_ref(&link).avdtp.as_ref().map(|a| a.signal_remote), Some(0x0050));
        // The real path sees only the 16-byte ACL head: 8 signaling bytes, result cut off.
        st.ls(&link).avdtp = None;
        st.ls(&link).avdtp_requests.insert(7, 0x0040);
        proxy.note_inbound_signaling_locked(&mut st, &link, &response(0)[..8]);
        assert_eq!(st.ls_ref(&link).avdtp.as_ref().map(|a| a.signal_remote), Some(0x0050));
    }

    #[test]
    fn a_closed_avdtp_channel_is_forgotten() {
        let proxy = HciProxy::new();
        let link = Link::new(0x0001, 0x1122_3344_5566, false);
        let mut st = proxy.lock();
        st.add_link(link.clone());
        // Windows opens a channel (its CID `local`) and the AirPods accept it with their CID `remote`.
        let open = |st: &mut State, id: u8, local: u16, remote: u16| {
            st.ls(&link).avdtp_requests.insert(id, local);
            let mut s = vec![0x03, id, 8, 0];
            s.extend_from_slice(&remote.to_le_bytes());
            s.extend_from_slice(&local.to_le_bytes());
            proxy.note_inbound_signaling_locked(st, &link, &s);
        };
        // Disconnection Request, DCID then SCID.
        let disconnect = |dcid: u16, scid: u16| {
            let mut s = vec![0x06, 9, 4, 0];
            s.extend_from_slice(&dcid.to_le_bytes());
            s.extend_from_slice(&scid.to_le_bytes());
            s
        };
        let channels = |st: &State| st.ls_ref(&link).avdtp.as_ref().map(|a| (a.signal_remote, a.media_remote));

        // A signaling channel that never got its media channel, closed by the AirPods: the pair opened next is a
        // signaling and a media channel again, not the old session's media channel and a new session.
        open(&mut st, 1, 0x0041, 0x0305);
        proxy.note_inbound_signaling_locked(&mut st, &link, &disconnect(0x0041, 0x0305));
        assert_eq!(channels(&st), None);
        open(&mut st, 2, 0x0044, 0x0704);
        open(&mut st, 3, 0x0045, 0x0805);
        assert_eq!(channels(&st), Some((0x0704, 0x0805)));

        // Windows closes the media channel: the session stays, without a stream, and takes the next channel as media.
        st.ls(&link).avdtp.as_mut().unwrap().streaming = true;
        st.ls(&link).avdtp.as_mut().unwrap().windows_streaming = true;
        crate::hci_proxy_avdtp::note_windows_signaling_locked(&mut st, &link, &disconnect(0x0805, 0x0045));
        let a = st.ls_ref(&link).avdtp.as_ref().unwrap();
        assert_eq!((a.signal_remote, a.media_remote, a.streaming, a.windows_streaming), (0x0704, 0, false, false));
        open(&mut st, 4, 0x0046, 0x0904);
        assert_eq!(channels(&st), Some((0x0704, 0x0904)));

        // Another channel's Disconnection Request changes nothing; the signaling channel's ends the session.
        crate::hci_proxy_avdtp::note_windows_signaling_locked(&mut st, &link, &disconnect(0x0F00, 0x0050));
        assert_eq!(channels(&st), Some((0x0704, 0x0904)));
        crate::hci_proxy_avdtp::note_windows_signaling_locked(&mut st, &link, &disconnect(0x0704, 0x0044));
        assert_eq!(channels(&st), None);
    }

    #[test]
    fn pairing_secrets_are_never_logged() {
        for opcode in [0x040B, 0x040D, 0x042E, 0x0430, 0x0445, 0x0C11, 0x2017, 0x2027] {
            assert!(carries_key(opcode), "0x{opcode:04X}");
        }
        // Link control replies are hidden by default, even ones not listed by name.
        assert!(carries_key(0x0434));
        for opcode in [0x0405, 0x0406, 0x0428, 0x043D, 0x0C03, 0x2039] {
            assert!(!carries_key(opcode), "0x{opcode:04X}");
        }
        assert!(event_carries_secret(&[0x3B, 10, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x40, 0xE2, 0x01, 0x00]));
        assert!(event_carries_secret(&[0x18, 23]));
        assert!(event_carries_secret(&[0x3E, 34, 0x09]));
        assert!(!event_carries_secret(&[0x05, 4, 0, 1, 0, 0x16]));
    }

    #[test]
    fn advertising_set_commands_are_not_logged() {
        for opcode in [0x2035, 0x2036, 0x2037, 0x2039, 0x203C, 0x2008] {
            assert!(is_advertising(opcode), "0x{opcode:04X}");
        }
        assert!(!is_advertising(0x2042));
        assert!(!is_advertising(0x0C28));
    }

    #[test]
    fn repeats_are_summed_up_in_one_line() {
        let mut r = Repeats::default();
        assert!(r.first("command 0x0C28"));
        assert!(!r.first("command 0x0C28"));
        assert!(!r.first("command 0x0C28"));
        assert!(r.first("event 0x0D"));
        assert!(!r.first("event 0x0D"));
        assert!(r.first("event 0x14"));
        assert_eq!(r.summary().as_deref(), Some("command 0x0C28 x2, event 0x0D x1"));
        assert_eq!(r.summary(), None);
    }
}
