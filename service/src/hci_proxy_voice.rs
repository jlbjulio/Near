//! HD voice (experimental): for AirPods with HD voice on and Windows' Hands-Free off, the service is their Hands-Free
//! audio gateway and runs the voice link (eSCO) itself, hidden from Windows, so the app gets the voice codecs the
//! AirPods offer (Apple's LC3 and AAC-ELD ones too) and processes the mic like the AAP stream.
use std::{
    sync::{Arc, atomic::Ordering::SeqCst},
    time::Duration,
};

use crate::{
    bluetooth_registry,
    hands_free_ag::{AgEvent, HandsFreeAg},
    hci_proxy::{
        AapChannel, DeclineStep, HandsFreeDecline, HciProxy, Link, RFCOMM_PSM, State, find_link_locked, hex, locked,
        next_cid_locked, next_object_id, put_u16, read_address, tick_ms, u16_at,
    },
    log, protocol, rfcomm,
};

/// What the radio link needs to stream a voice link of ours: its SCO handle and packet shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceLinkInfo {
    pub handle: i32,
    pub tx_length: usize,
    pub transparent: bool,
}

/// One eSCO setup to try: HFP codec and the Setup_Synchronous_Connection parameters for it.
#[derive(Clone, Copy)]
pub(crate) struct VoiceAttempt {
    pub(crate) codec: i32,
    pub(crate) bandwidth: u32,
    pub(crate) max_latency: u16,
    pub(crate) voice_setting: u16,
    pub(crate) retransmission: u8,
    pub(crate) packet_types: u16,
}

const fn attempt(
    codec: i32,
    bandwidth: u32,
    max_latency: u16,
    voice_setting: u16,
    retransmission: u8,
    packet_types: u16,
) -> VoiceAttempt {
    VoiceAttempt { codec, bandwidth, max_latency, voice_setting, retransmission, packet_types }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VoiceStep {
    /// +BCS sent, waiting for the AirPods' AT+BCS.
    Selecting,
    /// Setup_Synchronous_Connection sent.
    Setting,
    /// The link is up; waiting for its first voice data.
    Checking,
    Up,
    /// Disconnect sent.
    Stopping,
}

/// Our voice link on an ACL link, for the app channel that asked for it.
pub(crate) struct VoiceLink {
    pub(crate) id: u64,
    pub(crate) owner: Arc<AapChannel>,
    pub(crate) attempts: Vec<VoiceAttempt>,
    pub(crate) index: usize,
    pub(crate) step: VoiceStep,
    pub(crate) handle: i32,
    pub(crate) slots: i32,
    pub(crate) rx_length: i32,
    pub(crate) tx_length: i32,
    /// Bumped on every step, so a timer of an earlier step does nothing.
    pub(crate) generation: i32,
    /// The app stopped it while a setup was in flight.
    pub(crate) stop_wanted: bool,
    /// Our Disconnect was sent to try the next attempt, not to stop.
    pub(crate) retrying: bool,
    /// Waiting for the AirPods to suspend Windows' A2DP stream before the first attempt.
    pub(crate) waiting_for_a2dp: bool,
}

impl VoiceLink {
    fn new(owner: Arc<AapChannel>, attempts: Vec<VoiceAttempt>) -> VoiceLink {
        VoiceLink {
            id: next_object_id(),
            owner,
            attempts,
            index: 0,
            step: VoiceStep::Selecting,
            handle: -1,
            slots: 0,
            rx_length: 0,
            tx_length: 0,
            generation: 0,
            stop_wanted: false,
            retrying: false,
            waiting_for_a2dp: false,
        }
    }

    pub(crate) fn current(&self) -> VoiceAttempt {
        self.attempts[self.index]
    }
}

// Codec preference and eSCO settings: latency and retransmission "don't care" with all packet types let the AirPods
// pick the interval for Apple's codecs. A codec's later entries are tried after an earlier one failed.
const VOICE_ATTEMPTS: [VoiceAttempt; 7] = [
    attempt(127, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // AAC-ELD (128, 129) is off until its 180-byte packets come through an adapter and its framing is known.
    // attempt(128, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // attempt(128, 0x3E80, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // attempt(129, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // attempt(129, 0x3E80, 0xFFFF, 0x0003, 0xFF, 0x003F),
    attempt(256, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    attempt(2, 0x1F40, 0x000D, 0x0003, 0x02, 0x0380),
    attempt(2, 0x1F40, 0x0008, 0x0003, 0x02, 0x03C8),
    attempt(1, 0x1F40, 0x000C, 0x0060, 0x02, 0x0380),
    attempt(1, 0x1F40, 0x000A, 0x0060, 0x01, 0x03C8),
    attempt(1, 0x1F40, 0xFFFF, 0x0060, 0xFF, 0x003F),
];
const CODEC_ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
// A link that carries no data (an adapter that cannot pass its packet size) is given up after this.
const FIRST_VOICE_DATA_TIMEOUT: Duration = Duration::from_millis(1500);
const GATEWAY_RECHECKS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(6)];

// Never several tries a second: refused tries in a row can leave the AirPods refusing Hands-Free until they are put
// back in their case.
const GATEWAY_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];
const GATEWAY_RECHECK_DELAY: Duration = Duration::from_secs(1);

impl HciProxy {
    /// HD voice is on for the pair (set by the engine).
    pub fn set_hd_voice_on(&self, hd_voice_on: Box<dyn Fn(u64) -> bool + Send + Sync>) {
        *locked(&self.hd_voice_on) = hd_voice_on;
    }

    /// Our voice link came up (its info) or went down (None). Raised under the proxy lock; return at once.
    pub fn set_voice_link_changed(&self, handler: Option<Box<dyn Fn(Option<Arc<VoiceLinkInfo>>) + Send + Sync>>) {
        *locked(&self.voice_link_changed) = handler;
    }

    fn raise_voice_link_changed(&self, info: Option<Arc<VoiceLinkInfo>>) {
        if let Some(handler) = locked(&self.voice_link_changed).as_ref() {
            handler(info);
        }
    }

    /// An HCI command of ours waits for its status: Windows' next command waits behind it.
    pub fn own_command_pending(&self) -> bool {
        self.own_opcode.load(SeqCst) != 0
    }

    /// Sets what sends our own HCI commands (opcode + length + parameters); None when the radio is detached.
    pub fn set_command_sender(&self, send: Option<crate::hci_proxy::CommandSender>) {
        let mut st = self.lock();
        st.send_command = send;
        self.own_opcode.store(0, SeqCst);
    }

    pub fn own_command_sent(&self, opcode: u16) {
        self.own_opcode.store(opcode as i32, SeqCst);
    }

    /// HD voice was switched for the pair: a link that is up starts or ends its Hands-Free session.
    pub fn hd_voice_changed(&self, address: u64) {
        {
            let mut st = self.lock();
            if let Some(link) = find_link_locked(&st, address) {
                let ls = st.ls(&link);
                ls.gateway_retries = 0;
                ls.gateway_not_before = 0;
            }
            self.check_gateway_locked(&mut st, address);
        }
        // Windows' Hands-Free state follows the app's change a moment later.
        for delay in GATEWAY_RECHECKS {
            self.recheck_gateway(address, delay);
        }
    }

    /// 0xF1 (start/stop), 0xF2 (downlink data) or 0xF3 (silent unit) from the app on its AAP channel.
    pub fn on_voice_message(&self, ch: &Arc<AapChannel>, message: &[u8]) {
        let Some(&kind) = message.first() else { return };
        match kind {
            protocol::VOICE_CONTROL if message.len() >= 2 => {
                let mut st = self.lock();
                // A link nothing holds any more had its voice state cleared when it went.
                let Some(link) = ch.link() else { return };
                if message[1] != 0 {
                    self.start_voice_locked(&mut st, ch);
                } else if st.ls_ref(&link).voice.as_ref().is_some_and(|v| Arc::ptr_eq(&v.owner, ch)) {
                    self.stop_voice_locked(&mut st, &link, "the app stopped it");
                } else {
                    st.ls(&link).voice_wanted = None;
                }
            }
            protocol::VOICE_DOWNLINK => ch.add_downlink(&message[1..]),
            protocol::VOICE_SILENCE => ch.set_silence(&message[1..]),
            _ => {}
        }
    }

    /// Uplink payloads of our voice link (radio link's iso thread).
    pub fn on_voice_in(&self, handle: i32, payload: &[u8]) {
        let mut st = self.lock();
        let Some(link) = st.voice_link.clone() else { return };
        let Some(v) = st.ls(&link).voice.as_mut() else { return };
        if v.handle != handle || payload.is_empty() {
            return;
        }
        if v.step == VoiceStep::Checking {
            v.step = VoiceStep::Up;
            v.generation += 1;
            log::info(
                "hfp",
                format!(
                    "{:012X}: voice link up, codec {}, every {} slots, {}/{} bytes",
                    link.address,
                    v.current().codec,
                    v.slots,
                    v.rx_length,
                    v.tx_length
                ),
            );
            v.owner.send_voice_state(1, v.current().codec, v.slots, v.rx_length, v.tx_length);
        }
        if v.step == VoiceStep::Up {
            v.owner.send_voice_data(payload);
        }
    }

    /// The next `length` bytes to send on our voice link (radio link's iso thread).
    pub fn take_voice_out(&self, length: usize) -> Vec<u8> {
        let owner = {
            let st = self.lock();
            st.voice_link.as_ref().and_then(|link| st.ls_ref(link).voice.as_ref().map(|v| v.owner.clone()))
        };
        match owner {
            Some(owner) => owner.take_downlink(length),
            None => vec![0; length],
        }
    }

    // Our Hands-Free channel ended (declined, refused or closed): with HD voice on, ours is tried again after a pause.
    pub(crate) fn decline_ended_locked(&self, st: &mut State, link: &Arc<Link>) {
        let had_gateway = st.ls(link).decline.take().is_some_and(|d| d.gateway.is_some());
        if !self.hd_voice_on(link.address) {
            return;
        }
        if !had_gateway {
            // HD voice came on while the startup decline ran.
            self.recheck_gateway(link.address, GATEWAY_RECHECK_DELAY);
            return;
        }
        let ls = st.ls(link);
        if ls.gateway_retries >= GATEWAY_RETRY_DELAYS.len() {
            log::warn(
                "hfp",
                format!(
                    "{:012X}: HD voice: Hands-Free not set up after {} tries",
                    link.address,
                    GATEWAY_RETRY_DELAYS.len()
                ),
            );
            return;
        }
        let delay = GATEWAY_RETRY_DELAYS[ls.gateway_retries];
        ls.gateway_retries += 1;
        hold_gateway_locked(st, link, delay);
        self.recheck_gateway(link.address, delay);
    }

    // Windows' own RFCOMM (Hands-Free) channels on the link: ours starts only once they are gone.
    pub(crate) fn note_windows_rfcomm_locked(&self, st: &mut State, link: &Arc<Link>, sig: &[u8]) {
        let mut at = 0usize;
        while at + 4 <= sig.len() {
            let code = sig[at];
            let id = sig[at + 1];
            let length = u16_at(sig, at + 2) as usize;
            let d = &sig[at + 4..at + 4 + length.min(sig.len() - at - 4)];
            if code == 0x02 && d.len() >= 4 {
                // A new request reusing an id or CID: what is still noted under it is a refused request's.
                let cid = u16_at(d, 2);
                let ls = st.ls(link);
                if let Some(remote) = ls.rfcomm_answered.iter().find(|&(_, &local)| local == cid).map(|(&r, _)| r) {
                    ls.rfcomm_answered.remove(&remote);
                }
                if u16_at(d, 0) == RFCOMM_PSM {
                    ls.rfcomm_requests.insert(id, cid);
                } else {
                    ls.rfcomm_requests.remove(&id);
                }
            } else if code == 0x03
                && d.len() >= 6
                && u16_at(d, 4) != 1
                && st.ls(link).rfcomm_incoming.remove(&u16_at(d, 2))
            {
                // Windows answers the AirPods' channel ("pending" comes first): DCID is Windows' end, SCID theirs.
                if u16_at(d, 4) == 0 {
                    add_windows_rfcomm_locked(st, link, u16_at(d, 0));
                }
            } else if code == 0x04 && d.len() >= 2 && st.ls_ref(link).rfcomm_answered.contains_key(&u16_at(d, 0)) {
                // Windows configures the channel the AirPods accepted: DCID is their end.
                let windows = st.ls(link).rfcomm_answered.remove(&u16_at(d, 0)).unwrap();
                add_windows_rfcomm_locked(st, link, windows);
            } else if code == 0x06 && d.len() >= 4 {
                self.remove_windows_rfcomm_locked(st, link, u16_at(d, 2));
            } else if code == 0x07 && d.len() >= 2 {
                // Windows answers the AirPods' Disconnection Request (DCID is Windows' end). Also catches a request
                // missed inbound, where only the first command of a PDU passed on whole is noted.
                self.remove_windows_rfcomm_locked(st, link, u16_at(d, 0));
            }
            at += 4 + length;
        }
    }

    /// One inbound L2CAP signaling command for Windows (at least 4 data bytes): the AirPods' side of Windows' RFCOMM.
    pub(crate) fn note_inbound_rfcomm_locked(&self, st: &mut State, link: &Arc<Link>, code: u8, id: u8, d: &[u8]) {
        let remote = u16_at(d, 0);
        if code == 0x03 && remote != 0 && st.ls_ref(link).rfcomm_requests.contains_key(&id) {
            // The AirPods answer Windows' request. Their result lies past the bytes seen here: the channel counts once
            // Windows configures it (refusals name no CID).
            let ls = st.ls(link);
            let windows = ls.rfcomm_requests.remove(&id).unwrap();
            ls.rfcomm_answered.insert(remote, windows);
        } else if code == 0x02 && u16_at(d, 0) == RFCOMM_PSM {
            st.ls(link).rfcomm_incoming.insert(u16_at(d, 2));
        } else if code == 0x06 {
            self.remove_windows_rfcomm_locked(st, link, u16_at(d, 0));
        }
    }

    fn remove_windows_rfcomm_locked(&self, st: &mut State, link: &Arc<Link>, cid: u16) {
        let ls = st.ls(link);
        if !ls.windows_rfcomm.remove(&cid) {
            return;
        }
        log::info("hfp", format!("{:012X}: Windows' RFCOMM channel 0x{cid:04X} closing", link.address));
        if ls.windows_rfcomm.is_empty() && self.hd_voice_on(link.address) {
            hold_gateway_locked(st, link, GATEWAY_RECHECK_DELAY);
            self.recheck_gateway(link.address, GATEWAY_RECHECK_DELAY);
        }
    }

    fn recheck_gateway(&self, address: u64, delay: Duration) {
        self.after(delay, move |proxy, st| proxy.check_gateway_locked(st, address));
    }

    // Starts our Hands-Free session where HD voice is on and Windows' Hands-Free off, ends it where HD voice went off.
    fn check_gateway_locked(&self, st: &mut State, address: u64) {
        let Some(link) = find_link_locked(st, address) else { return };
        if !st.ls_ref(&link).aap_device {
            return;
        }
        let wanted = self.hd_voice_on(address)
            && bluetooth_registry::hands_free_enabled(st.local_address, address) == Some(false);
        let running = st.ls_ref(&link).decline.as_ref().is_some_and(|d| d.gateway.is_some());
        if !wanted && running {
            log::info("hfp", format!("{address:012X}: HD voice off: ending our Hands-Free session"));
            self.stop_voice_locked(st, &link, "HD voice off");
            self.close_decline_locked(st, &link);
            return;
        }
        let ls = st.ls_ref(&link);
        if !wanted || ls.decline.is_some() || !ls.encrypted {
            return;
        }
        if !ls.windows_rfcomm.is_empty() {
            // Rechecked once Windows' channel closed (remove_windows_rfcomm_locked).
            log::info("hfp", format!("{address:012X}: HD voice: waiting for Windows' Hands-Free to close"));
            return;
        }
        // The recheck scheduled for the end of the pause may fire a timer tick early.
        if tick_ms() < ls.gateway_not_before - 50 {
            return;
        }
        let (_, channel) = bluetooth_registry::read_services(address);
        if channel == 0 {
            log::info("hfp", format!("{address:012X}: HD voice: no cached Hands-Free channel"));
            return;
        }
        let cid = next_cid_locked(st);
        st.ls(&link).decline = Some(HandsFreeDecline::new(cid, channel, Some(HandsFreeAg::new())));
        log::info("hfp", format!("{address:012X}: HD voice: running Hands-Free on RFCOMM channel {channel}"));
        self.connect_decline_locked(st, &link);
    }

    pub(crate) fn on_gateway_data_locked(&self, st: &mut State, link: &Arc<Link>, info: &[u8]) {
        let results = {
            let hf = st.ls(link).decline_mut();
            hf.received += 1;
            hf.gateway.as_mut().expect("Hands-Free gateway").feed(info)
        };
        for (reply, e, command) in results {
            log::info("hfp", format!("{:012X}: AT in: {command}", link.address));
            self.send_gateway_locked(st, link, &reply);
            let (codec, codecs) = match st.ls_ref(link).decline.as_ref().and_then(|d| d.gateway.as_ref()) {
                Some(ag) => (ag.codec(), ag.codecs().iter().map(|c| c.to_string()).collect::<Vec<_>>().join(",")),
                None => (0, String::new()),
            };
            let selecting = st.ls_ref(link).voice.as_ref().filter(|v| v.step == VoiceStep::Selecting).map(|v| v.current().codec);
            match e {
                AgEvent::Connected => {
                    log::info("hfp", format!("{:012X}: Hands-Free connected, codecs {codecs}", link.address));
                    if let Some(waiting) = st.ls(link).voice_wanted.take() {
                        self.start_voice_locked(st, &waiting);
                    }
                }
                AgEvent::CodecConfirmed if selecting == Some(codec) => self.setup_voice_locked(st, link),
                AgEvent::CodecRefused if selecting.is_some() => {
                    log::info("hfp", format!("{:012X}: codec {} refused", link.address, selecting.unwrap()));
                    self.next_attempt_locked(st, link, false);
                }
                _ => {}
            }
        }
    }

    // Each reply gives back the credits of the AirPods' frames received since the last one; a reply longer than the
    // negotiated frame size (AT+CIND=?) goes in several frames.
    fn send_gateway_locked(&self, st: &mut State, link: &Arc<Link>, text: &[u8]) {
        for part in text.chunks(rfcomm::MAX_FRAME as usize) {
            let hf = st.ls(link).decline_mut();
            let credits = hf.received.min(255) as u8;
            hf.received -= credits as i32;
            hf.remote_credits -= 1;
            if hf.remote_credits < 0 {
                log::warn("hfp", format!("{:012X}: no RFCOMM credits left from the AirPods, sending anyway", link.address));
            }
            let (remote, dlci) = (hf.remote_cid, hf.dlci);
            let frame =
                if credits > 0 { rfcomm::data_with_credits(dlci, credits, part) } else { rfcomm::data(dlci, part) };
            self.send_l2cap_locked(st, link, remote, &frame);
        }
    }

    fn start_voice_locked(&self, st: &mut State, ch: &Arc<AapChannel>) {
        // A link nothing holds any more had its voice state cleared when it went.
        let Some(link) = ch.link() else { return };
        let ls = st.ls(&link);
        if let Some(running) = ls.voice.as_mut() {
            running.stop_wanted = false;
            return;
        }
        let offered = ls.decline.as_ref().and_then(|d| d.gateway.as_ref()).filter(|ag| ag.connected());
        let Some(offered) = offered.map(|ag| ag.codecs().to_vec()) else {
            // Started once Hands-Free is connected.
            ls.voice_wanted = Some(ch.clone());
            log::info("hfp", format!("{:012X}: voice link wanted, Hands-Free not connected yet", link.address));
            return;
        };
        if st.voice_link.is_some() || !st.sco_links.is_empty() {
            log::warn("hfp", format!("{:012X}: voice link not started: another call audio link is up", link.address));
            ch.send_voice_state(2, 0, 0, 0, 0);
            return;
        }
        // CVSD is mandatory for every Hands-Free device, the others only when the AirPods listed them.
        let attempts: Vec<VoiceAttempt> =
            VOICE_ATTEMPTS.iter().copied().filter(|a| a.codec == 1 || offered.contains(&a.codec)).collect();
        let mut tried: Vec<i32> = Vec::new();
        for a in &attempts {
            if !tried.contains(&a.codec) {
                tried.push(a.codec);
            }
        }
        st.ls(&link).voice = Some(VoiceLink::new(ch.clone(), attempts));
        st.voice_link = Some(link.clone());
        log::info(
            "hfp",
            format!(
                "{:012X}: starting the voice link, trying codecs {}",
                link.address,
                tried.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(",")
            ),
        );
        if self.hold_a2dp_locked(st, &link) {
            st.ls(&link).voice_mut().waiting_for_a2dp = true;
            return;
        }
        self.try_attempt_locked(st, &link);
    }

    pub(crate) fn continue_voice_after_suspend_locked(&self, st: &mut State, link: &Arc<Link>) {
        if let Some(v) = st.ls(link).voice.as_mut().filter(|v| v.waiting_for_a2dp) {
            v.waiting_for_a2dp = false;
            self.try_attempt_locked(st, link);
        }
    }

    fn try_attempt_locked(&self, st: &mut State, link: &Arc<Link>) {
        let v = st.ls(link).voice_mut();
        if v.stop_wanted {
            self.end_voice_locked(st, link, 0, "stopped");
            return;
        }
        if v.index >= v.attempts.len() {
            self.end_voice_locked(st, link, 2, "no codec worked");
            return;
        }
        let open_gateway = st
            .ls_ref(link)
            .decline
            .as_ref()
            .and_then(|hf| hf.gateway.as_ref().filter(|_| hf.step == DeclineStep::Open))
            .map(|ag| ag.codec());
        let Some(ag_codec) = open_gateway else {
            self.end_voice_locked(st, link, 2, "Hands-Free closed");
            return;
        };
        let v = st.ls(link).voice_mut();
        let a = v.current();
        if ag_codec == a.codec && v.index > 0 && v.attempts[v.index - 1].codec == a.codec {
            self.setup_voice_locked(st, link);
            return;
        }
        v.step = VoiceStep::Selecting;
        v.generation += 1;
        let (generation, voice) = (v.generation, v.id);
        log::info("hfp", format!("{:012X}: selecting codec {}", link.address, a.codec));
        let text = st.ls(link).decline_mut().gateway.as_mut().expect("Hands-Free gateway").select_codec(a.codec);
        self.send_gateway_locked(st, link, &text);
        self.voice_timeout(link, voice, generation, CODEC_ANSWER_TIMEOUT, "no codec answer");
    }

    fn setup_voice_locked(&self, st: &mut State, link: &Arc<Link>) {
        let v = st.ls(link).voice_mut();
        let a = v.current();
        v.step = VoiceStep::Setting;
        v.generation += 1;
        let mut command = vec![0u8; 3 + 17];
        put_u16(&mut command, 0, 0x0428);
        command[2] = 17;
        let p = &mut command[3..];
        put_u16(p, 0, link.handle as u16);
        p[2..6].copy_from_slice(&a.bandwidth.to_le_bytes());
        p[6..10].copy_from_slice(&a.bandwidth.to_le_bytes());
        put_u16(p, 10, a.max_latency);
        put_u16(p, 12, a.voice_setting);
        p[14] = a.retransmission;
        put_u16(p, 15, a.packet_types);
        log::info("hfp", format!("{:012X}: voice link setup, codec {}: {}", link.address, a.codec, hex(&command[3..])));
        send_own_command_locked(st, &command);
    }

    // Moves to the next attempt: the same codec's next settings, or (same_codec false) the next codec.
    fn next_attempt_locked(&self, st: &mut State, link: &Arc<Link>, same_codec: bool) {
        let v = st.ls(link).voice_mut();
        let codec = v.current().codec;
        v.index += 1;
        if !same_codec {
            while v.index < v.attempts.len() && v.attempts[v.index].codec == codec {
                v.index += 1;
            }
        }
        self.try_attempt_locked(st, link);
    }

    fn voice_timeout(&self, link: &Arc<Link>, voice: u64, generation: i32, delay: Duration, why: &'static str) {
        let link = link.clone();
        self.after(delay, move |proxy, st| {
            let Some(v) = st.ls(&link).voice.as_mut() else { return };
            if v.id != voice || v.generation != generation {
                return;
            }
            log::info("hfp", format!("{:012X}: codec {}: {why}", link.address, v.current().codec));
            if v.step == VoiceStep::Checking {
                // The link carries nothing (e.g. packets larger than the adapter passes): closed, then the next one.
                v.retrying = true;
                disconnect_voice_locked(st, &link);
                return;
            }
            proxy.next_attempt_locked(st, &link, false);
        });
    }

    pub(crate) fn stop_voice_locked(&self, st: &mut State, link: &Arc<Link>, why: &str) {
        let ls = st.ls(link);
        ls.voice_wanted = None;
        let Some(v) = ls.voice.as_mut() else { return };
        log::info("hfp", format!("{:012X}: stopping the voice link ({why})", link.address));
        match v.step {
            VoiceStep::Checking | VoiceStep::Up => {
                v.retrying = false;
                disconnect_voice_locked(st, link);
            }
            VoiceStep::Setting => v.stop_wanted = true,
            // A retry's Disconnect is in flight: the link ends once it is down instead of trying the next.
            VoiceStep::Stopping => v.retrying = false,
            VoiceStep::Selecting => self.end_voice_locked(st, link, 0, why),
        }
    }

    // Ends the link's own voice link (every caller means that one).
    fn end_voice_locked(&self, st: &mut State, link: &Arc<Link>, state: u8, why: &str) {
        let Some(v) = st.ls(link).voice.take() else { return };
        if st.voice_link.as_ref().is_some_and(|l| Arc::ptr_eq(l, link)) {
            st.voice_link = None;
        }
        if st.is_current(link) {
            self.release_a2dp_locked(st, link);
        } else {
            st.ls(link).a2dp_held = false;
        }
        log::info(
            "hfp",
            format!("{:012X}: voice link {} ({why})", link.address, if state == 2 { "failed" } else { "down" }),
        );
        v.owner.send_voice_state(state, if v.index < v.attempts.len() { v.current().codec } else { 0 }, 0, 0, 0);
    }

    // Our command's status, our link's Synchronous_Connection_Complete and Disconnection_Complete: consumed (Windows
    // never asked for them). None = handled here.
    pub(crate) fn on_voice_event_locked(&self, st: &mut State, e: Vec<u8>) -> Option<Vec<u8>> {
        let answered: i32 = if e[0] == 0x0F && e.len() >= 6 {
            u16_at(&e, 4) as i32
        } else if e[0] == 0x0E && e.len() >= 6 {
            u16_at(&e, 3) as i32
        } else {
            -1
        };
        let own = self.own_opcode.load(SeqCst);
        if own != 0 && answered == own {
            self.own_opcode.store(0, SeqCst);
            self.on_own_status_locked(st, own, if e[0] == 0x0F { e[2] } else { e[5] });
            return None;
        }
        let Some(owner) = st.voice_link.clone() else { return Some(e) };
        let Some(voice) = st.ls(&owner).voice.as_mut() else { return Some(e) };
        if e[0] == 0x2C && e.len() >= 19 && voice.step == VoiceStep::Setting && read_address(&e[5..]) == owner.address {
            if e[2] != 0 {
                log::info(
                    "hfp",
                    format!(
                        "{:012X}: codec {}: setup failed, status 0x{:02X}",
                        owner.address,
                        voice.current().codec,
                        e[2]
                    ),
                );
                self.next_attempt_locked(st, &owner, true);
                return None;
            }
            voice.handle = (u16_at(&e, 3) & 0x0FFF) as i32;
            voice.slots = e[12] as i32;
            voice.rx_length = u16_at(&e, 14) as i32;
            voice.tx_length = u16_at(&e, 16) as i32;
            voice.step = VoiceStep::Checking;
            voice.generation += 1;
            let generation = voice.generation;
            log::info(
                "hfp",
                format!(
                    "{:012X}: codec {}: eSCO 0x{:03X}, every {} slots, {}/{} bytes, air mode {}",
                    owner.address,
                    voice.current().codec,
                    voice.handle,
                    voice.slots,
                    voice.rx_length,
                    voice.tx_length,
                    e[18]
                ),
            );
            let info = VoiceLinkInfo {
                handle: voice.handle,
                tx_length: voice.tx_length as usize,
                transparent: voice.current().voice_setting == 0x0003,
            };
            let (stop_wanted, id) = (voice.stop_wanted, voice.id);
            self.raise_voice_link_changed(Some(Arc::new(info)));
            if stop_wanted {
                disconnect_voice_locked(st, &owner);
            } else {
                self.voice_timeout(&owner, id, generation, FIRST_VOICE_DATA_TIMEOUT, "no voice data");
            }
            return None;
        }
        if e[0] == 0x05 && e.len() >= 6 && e[2] == 0 && (u16_at(&e, 3) & 0x0FFF) as i32 == voice.handle {
            self.raise_voice_link_changed(None);
            voice.handle = -1;
            let retry = voice.retrying && !voice.stop_wanted;
            if retry {
                voice.retrying = false;
            }
            if retry {
                self.next_attempt_locked(st, &owner, true);
            } else {
                self.end_voice_locked(st, &owner, 0, &format!("link closed, reason 0x{:02X}", e[5]));
            }
            return None;
        }
        Some(e)
    }

    /// Our command could not be written to the radio: handled as refused.
    pub fn own_command_failed(&self, opcode: u16) {
        let mut st = self.lock();
        self.own_opcode.store(0, SeqCst);
        // Unspecified Error.
        self.on_own_status_locked(&mut st, opcode as i32, 0x1F);
    }

    fn on_own_status_locked(&self, st: &mut State, opcode: i32, status: u8) {
        let Some(link) = st.voice_link.clone() else { return };
        let Some(v) = st.ls(&link).voice.as_ref() else { return };
        if status == 0 {
            return;
        }
        if opcode == 0x0428 && v.step == VoiceStep::Setting {
            log::info(
                "hfp",
                format!(
                    "{:012X}: codec {}: setup refused at once, status 0x{status:02X}",
                    link.address,
                    v.current().codec
                ),
            );
            self.next_attempt_locked(st, &link, true);
        } else if opcode == 0x0406 && v.step == VoiceStep::Stopping {
            self.raise_voice_link_changed(None);
            self.end_voice_locked(st, &link, 0, &format!("disconnect refused, status 0x{status:02X}"));
        }
    }

    pub(crate) fn end_voice_on_link_loss_locked(&self, st: &mut State, link: &Arc<Link>) {
        let ls = st.ls(link);
        ls.voice_wanted = None;
        let Some(v) = ls.voice.as_ref() else { return };
        if v.handle >= 0 {
            self.raise_voice_link_changed(None);
        }
        self.end_voice_locked(st, link, 0, "ACL link lost");
    }
}

// Other rechecks (HD voice change, Windows' channel closing) wait for the pause too.
fn hold_gateway_locked(st: &mut State, link: &Link, delay: Duration) {
    let ls = st.ls(link);
    ls.gateway_not_before = ls.gateway_not_before.max(tick_ms() + delay.as_millis() as i64);
}

fn add_windows_rfcomm_locked(st: &mut State, link: &Link, cid: u16) {
    st.ls(link).windows_rfcomm.insert(cid);
    log::info("hfp", format!("{:012X}: Windows' RFCOMM channel 0x{cid:04X} open", link.address));
}

fn send_own_command_locked(st: &State, command: &[u8]) {
    if let Some(send) = st.send_command.as_ref() {
        send(command);
    }
}

fn disconnect_voice_locked(st: &mut State, link: &Link) {
    let v = st.ls(link).voice_mut();
    v.step = VoiceStep::Stopping;
    v.generation += 1;
    let mut command = vec![0u8; 3 + 3];
    put_u16(&mut command, 0, 0x0406);
    command[2] = 3;
    put_u16(&mut command, 3, v.handle as u16);
    command[5] = 0x13;
    send_own_command_locked(st, &command);
}
