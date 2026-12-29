//! HD voice: AirPods do not take Windows' A2DP stream and our voice link at once (a voice link setup times out while
//! it streams). While our voice link is up, Windows' A2DP stream to the pair is held: suspended at the AirPods with our
//! own AVDTP SUSPEND, Windows' media packets dropped (their buffers reported completed), and Windows' own START and
//! SUSPEND answered here; afterwards the stream is started again if Windows still plays.
use std::{sync::Arc, time::Duration};

use crate::{
    hci_proxy::{HciProxy, Link, State, for_each_packet, next_object_id, put_u16, u16_at},
    log,
};

const AVDTP_PSM: u16 = 0x0019;
const AVDTP_OPEN: u8 = 0x06;
const AVDTP_START: u8 = 0x07;
const AVDTP_CLOSE: u8 = 0x08;
const AVDTP_SUSPEND: u8 = 0x09;
const AVDTP_SET_CONFIGURATION: u8 = 0x03;
const AVDTP_ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

/// Windows' view and the AirPods' real state of the A2DP stream on one link.
pub(crate) struct AvdtpState {
    pub(crate) id: u64,
    pub(crate) signal_local: u16,
    pub(crate) signal_remote: u16,
    pub(crate) media_remote: u16,
    /// ACP SEID of the stream (the AirPods' sink endpoint).
    pub(crate) seid: u8,
    /// The AirPods stream (Windows' START went through, or ours was accepted).
    pub(crate) streaming: bool,
    /// Windows believes it streams (its START answered, by the AirPods or here).
    pub(crate) windows_streaming: bool,
    pub(crate) last_windows_label: i32,
    /// Transaction label of our command waiting for its answer, -1 when none.
    pub(crate) own_label: i32,
    /// Our commands sent so far, so a timeout only acts for the command it was started for.
    pub(crate) own_sent: i32,
}

impl AvdtpState {
    fn new(signal_local: u16, signal_remote: u16) -> AvdtpState {
        AvdtpState {
            id: next_object_id(),
            signal_local,
            signal_remote,
            media_remote: 0,
            seid: 0,
            streaming: false,
            windows_streaming: false,
            last_windows_label: 0,
            own_label: -1,
            own_sent: 0,
        }
    }
}

fn signal_name(signal: u8) -> &'static str {
    if signal == AVDTP_SUSPEND { "SUSPEND" } else { "START" }
}

impl HciProxy {
    /// Windows' ACL OUT transfer: notes its AVDTP channels and stream state; true when it must not reach the radio (held
    /// media, or a START/SUSPEND answered here), in which case Windows gets it completed as sent.
    pub fn filter_windows_acl(&self, packets: &[u8]) -> bool {
        let mut st = self.lock();
        let st = &mut *st;
        let mut drop = true;
        let mut any = false;
        for_each_packet(packets, |handle, pb, payload| {
            any = true;
            let link = st.links.get(&handle).cloned();
            if !link.is_some_and(|link| self.on_windows_packet_locked(st, &link, pb, payload)) {
                drop = false;
            }
        });
        if !any || !drop {
            return false;
        }
        for_each_packet(packets, |handle, _, _| complete_dropped_locked(st, handle));
        true
    }

    // True when the packet is dropped.
    fn on_windows_packet_locked(&self, st: &mut State, link: &Arc<Link>, pb: i32, payload: &[u8]) -> bool {
        let ls = st.ls(link);
        if pb == 1 {
            return ls.dropping_pdu;
        }
        ls.dropping_pdu = false;
        if payload.len() < 4 {
            return false;
        }
        let cid = u16_at(payload, 2);
        let data = &payload[4..];
        if cid == 0x0001 {
            note_windows_signaling_locked(st, link, data);
            self.note_windows_rfcomm_locked(st, link, data);
            return false;
        }
        let held = ls.a2dp_held;
        let Some(a) = ls.avdtp.as_mut() else { return false };
        if cid == a.media_remote && held {
            ls.dropping_pdu = u16_at(payload, 0) as usize + 4 > payload.len();
            return true;
        }
        if cid == a.signal_remote && data.len() >= 4 && (data[0] & 0x0F) == 0x03 && (data[1] & 0x3F) == AVDTP_SET_CONFIGURATION {
            // AirPods Max set two AAC object types in the configuration they send on a link they made, which Windows
            // rejects (0xD6); Windows opens its own stream some seconds later.
            log::info(
                "a2dp",
                format!("{:012X}: Windows rejected the AirPods' stream configuration, error 0x{:02X}", link.address, data[3]),
            );
        }
        if cid != a.signal_remote || data.len() < 2 || (data[0] & 0x0F) != 0 {
            // Not a single-packet AVDTP command.
            return false;
        }
        let label = data[0] >> 4;
        let signal = data[1] & 0x3F;
        a.last_windows_label = label as i32;
        if matches!(signal, AVDTP_SET_CONFIGURATION | AVDTP_OPEN | AVDTP_START | AVDTP_SUSPEND) && data.len() >= 3 {
            a.seid = data[2] >> 2;
        }
        match signal {
            AVDTP_START => {
                a.windows_streaming = true;
                if held {
                    self.answer_windows_locked(st, link, label, signal);
                    return true;
                }
                a.streaming = true;
            }
            AVDTP_SUSPEND => {
                a.windows_streaming = false;
                if held {
                    self.answer_windows_locked(st, link, label, signal);
                    return true;
                }
                a.streaming = false;
            }
            AVDTP_CLOSE => {
                a.windows_streaming = false;
                a.streaming = false;
            }
            _ => {}
        }
        false
    }

    /// Inbound L2CAP signaling for Windows (start of the PDU): the AirPods' side of AVDTP channels.
    pub(crate) fn note_inbound_signaling_locked(&self, st: &mut State, link: &Arc<Link>, sig: &[u8]) {
        if sig.len() < 8 {
            return;
        }
        let code = sig[0];
        let id = sig[1];
        let d = &sig[4..];
        if code == 0x06 {
            // The AirPods close a channel (DCID, SCID): SCID is their end.
            close_avdtp_channel(st, link, u16_at(d, 2));
        }
        let ls = st.ls(link);
        if code == 0x03 && ls.avdtp_requests.contains_key(&id) {
            // Connection Response to Windows' request: DCID is the AirPods' end. A pending one (result 1) is followed by
            // the final one; a refused one opens no channel.
            // The routed ACL head holds only DCID and SCID: with the result cut off, the channel counts as opened.
            let result = (d.len() >= 6).then(|| u16_at(d, 4));
            if result != Some(1) {
                let local = ls.avdtp_requests.remove(&id).unwrap();
                if result.is_none_or(|r| r == 0) {
                    add_avdtp_channel(st, link, local, u16_at(d, 0));
                }
            }
        } else if code == 0x02 && u16_at(d, 0) == AVDTP_PSM {
            ls.avdtp_incoming.insert(u16_at(d, 2));
        } else {
            self.note_inbound_rfcomm_locked(st, link, code, id, d);
        }
    }

    pub(crate) fn on_own_avdtp_answer_locked(&self, st: &mut State, link: &Arc<Link>, l2data: &[u8]) {
        // Too short for an answer (header and signal): our command still waits for its own.
        if l2data.len() < 2 {
            return;
        }
        let a = st.ls(link).avdtp.as_mut().expect("AVDTP state of the link");
        a.own_label = -1;
        let accepted = (l2data[0] & 0x03) == 0x02;
        let signal = l2data[1] & 0x3F;
        let outcome = if accepted {
            "accepted".to_string()
        } else {
            format!("rejected, error 0x{:02X}", if l2data.len() > 2 { l2data[2] } else { 0 })
        };
        log::info("a2dp", format!("{:012X}: our AVDTP {} {outcome}", link.address, signal_name(signal)));
        if signal == AVDTP_SUSPEND {
            a.streaming = !accepted;
            self.continue_voice_after_suspend_locked(st, link);
            let ls = st.ls(link);
            let windows_streaming = ls.avdtp.as_ref().is_some_and(|a| a.windows_streaming);
            if accepted && !ls.a2dp_held && windows_streaming {
                // The voice link ended while our SUSPEND was on its way: Windows still plays.
                self.send_own_avdtp_locked(st, link, AVDTP_START);
            }
        } else if accepted {
            a.streaming = true;
        }
    }

    /// Holds the pair's A2DP stream for a voice link: true when a SUSPEND went out and the voice link waits for its
    /// answer (`continue_voice_after_suspend_locked`), false when it may start at once.
    pub(crate) fn hold_a2dp_locked(&self, st: &mut State, link: &Arc<Link>) -> bool {
        let ls = st.ls(link);
        ls.a2dp_held = true;
        if !ls.avdtp.as_ref().is_some_and(|a| a.streaming && a.seid > 0) {
            return false;
        }
        self.send_own_avdtp_locked(st, link, AVDTP_SUSPEND);
        true
    }

    // Lets the stream play again after a voice link: started again at the AirPods if Windows still plays.
    pub(crate) fn release_a2dp_locked(&self, st: &mut State, link: &Arc<Link>) {
        let ls = st.ls(link);
        if !ls.a2dp_held {
            return;
        }
        ls.a2dp_held = false;
        ls.dropping_pdu = false;
        if ls.avdtp.as_ref().is_some_and(|a| a.windows_streaming && !a.streaming && a.seid > 0) {
            self.send_own_avdtp_locked(st, link, AVDTP_START);
        }
    }

    fn send_own_avdtp_locked(&self, st: &mut State, link: &Arc<Link>, signal: u8) {
        let a = st.ls(link).avdtp.as_mut().expect("AVDTP state of the link");
        // A label Windows is unlikely to use next, so its answer is told apart from Windows' own.
        a.own_label = (a.last_windows_label + 8) & 0x0F;
        a.own_sent += 1;
        let (sent, label, seid, remote, avdtp) = (a.own_sent, a.own_label, a.seid, a.signal_remote, a.id);
        log::info("a2dp", format!("{:012X}: our AVDTP {} for SEID {seid}", link.address, signal_name(signal)));
        self.send_l2cap_locked(st, link, remote, &[(label << 4) as u8, signal, seid << 2]);
        self.own_avdtp_timeout(link, avdtp, signal, sent);
    }

    // No answer in time: the label is freed (else Windows' answer with it would be taken for ours). A SUSPEND counts as
    // done, so the stream is started again afterwards (a START to a stream that still plays is only refused).
    fn own_avdtp_timeout(&self, link: &Arc<Link>, avdtp: u64, signal: u8, sent: i32) {
        let link = link.clone();
        self.after(AVDTP_ANSWER_TIMEOUT, move |proxy, st| {
            let Some(a) = st.ls(&link).avdtp.as_mut() else { return };
            if a.id != avdtp || a.own_label < 0 || a.own_sent != sent {
                return;
            }
            log::warn("a2dp", format!("{:012X}: no answer to our AVDTP {}", link.address, signal_name(signal)));
            a.own_label = -1;
            if signal == AVDTP_SUSPEND {
                a.streaming = false;
                proxy.continue_voice_after_suspend_locked(st, &link);
            }
        });
    }

    // Answers Windows' START or SUSPEND as accepted while the stream is held.
    fn answer_windows_locked(&self, st: &mut State, link: &Arc<Link>, label: u8, signal: u8) {
        log::info(
            "a2dp",
            format!(
                "{:012X}: Windows' AVDTP {} answered here (stream held for the voice link)",
                link.address,
                if signal == AVDTP_START { "START" } else { "SUSPEND" }
            ),
        );
        let signal_local = st.ls_ref(link).avdtp.as_ref().expect("AVDTP state of the link").signal_local;
        let mut frame = vec![0u8; 4 + 4 + 2];
        put_u16(&mut frame, 0, link.handle as u16 | (0b10 << 12));
        put_u16(&mut frame, 2, 4 + 2);
        put_u16(&mut frame, 4, 2);
        put_u16(&mut frame, 6, signal_local);
        frame[8] = (label << 4) | 0x02;
        frame[9] = signal;
        st.acl_out.add(frame);
        st.acl_out.end();
    }
}

// L2CAP Connection Request / Response from Windows: which channels carry AVDTP (signaling first, then media).
pub(crate) fn note_windows_signaling_locked(st: &mut State, link: &Link, sig: &[u8]) {
    let mut at = 0usize;
    while at + 4 <= sig.len() {
        let code = sig[at];
        let id = sig[at + 1];
        let length = u16_at(sig, at + 2) as usize;
        let d = &sig[at + 4..at + 4 + length.min(sig.len() - at - 4)];
        if code == 0x02 && d.len() >= 4 && u16_at(d, 0) == AVDTP_PSM {
            st.ls(link).avdtp_requests.insert(id, u16_at(d, 2));
        } else if code == 0x03 && d.len() >= 8 && u16_at(d, 4) == 0 && st.ls(link).avdtp_incoming.remove(&u16_at(d, 2)) {
            // Windows accepted the AirPods' AVDTP channel: DCID is Windows' end, SCID theirs.
            add_avdtp_channel(st, link, u16_at(d, 0), u16_at(d, 2));
        } else if code == 0x06 && d.len() >= 4 {
            // Windows closes a channel (DCID, SCID): DCID is the AirPods' end.
            close_avdtp_channel(st, link, u16_at(d, 0));
        }
        at += 4 + length;
    }
}

// A Disconnection Request for an AVDTP channel, from either side. A closed signaling channel ends the stream session and
// a closed media channel leaves it without a stream: otherwise the next channel opened would be taken for the missing
// half of a session that is gone (a signaling channel for its media channel, and the other way round from then on).
fn close_avdtp_channel(st: &mut State, link: &Link, remote: u16) {
    let ls = st.ls(link);
    let Some(a) = ls.avdtp.as_mut() else { return };
    if remote == 0 {
        return;
    }
    if remote == a.signal_remote {
        ls.avdtp = None;
        log::info("a2dp", format!("{:012X}: AVDTP signaling 0x{remote:04X} closed", link.address));
    } else if remote == a.media_remote {
        a.media_remote = 0;
        a.streaming = false;
        a.windows_streaming = false;
        log::info("a2dp", format!("{:012X}: AVDTP media 0x{remote:04X} closed", link.address));
    }
}

fn add_avdtp_channel(st: &mut State, link: &Link, local: u16, remote: u16) {
    let ls = st.ls(link);
    match ls.avdtp.as_mut() {
        Some(a) if a.media_remote == 0 => {
            a.media_remote = remote;
            log::info("a2dp", format!("{:012X}: AVDTP media 0x{local:04X}/0x{remote:04X}", link.address));
        }
        _ => {
            // A new signaling channel starts a new stream session.
            ls.avdtp = Some(AvdtpState::new(local, remote));
            log::info("a2dp", format!("{:012X}: AVDTP signaling 0x{local:04X}/0x{remote:04X}", link.address));
        }
    }
}

// An inbound AVDTP response to our own SUSPEND or START: never reaches Windows.
pub(crate) fn is_own_avdtp_answer(st: &State, link: &Link, cid: u16, l2data: &[u8]) -> bool {
    st.ls_ref(link).avdtp.as_ref().is_some_and(|a| {
        a.own_label >= 0
            && cid == a.signal_local
            && l2data.len() >= 2
            && (l2data[0] >> 4) as i32 == a.own_label
            && matches!(l2data[0] & 0x03, 0x02 | 0x03)
    })
}

// Windows counts every ACL packet it sends until the controller reports it completed: a dropped one is reported here.
fn complete_dropped_locked(st: &mut State, handle: i32) {
    if !st.links.get(&handle).is_some_and(|link| st.counted(link)) {
        return;
    }
    let e = vec![0x13, 5, 1, handle as u8, (handle >> 8) as u8, 1, 0];
    st.events_out.add(e);
    st.events_out.end();
}
