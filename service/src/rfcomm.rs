//! RFCOMM (TS 07.10 basic mode) frames as the session initiator, with credit-based flow control offered in PN.
//! The initiator sends commands and UIH frames with C/R = 1 and responses with C/R = 0.

// Control field without the P/F bit.
pub const SABM: u8 = 0x2F;
pub const UA: u8 = 0x63;
pub const DM: u8 = 0x0F;
pub const DISC: u8 = 0x43;
pub const UIH: u8 = 0xEF;
/// Multiplexer message type of Parameter Negotiation (first byte of a DLC 0 UIH frame, >> 2).
pub const PN_TYPE: u8 = 0x20;
const POLL_FINAL: u8 = 0x10;
// Credits PN gives the AirPods for the DLC; a Hands-Free session gives more back as their frames arrive.
const INITIAL_CREDITS: u8 = 7;
/// N1 offered in PN: the longest information field a frame may carry.
pub const MAX_FRAME: usize = 127;

/// SABM or DISC with P set.
pub fn command(dlci: u8, control: u8) -> Vec<u8> {
    frame((dlci << 2) | 0x03, control | POLL_FINAL, &[], 3)
}

/// UA or DM with F set.
pub fn response(dlci: u8, control: u8) -> Vec<u8> {
    frame((dlci << 2) | 0x01, control | POLL_FINAL, &[], 3)
}

/// UIH frame; its FCS covers address and control only.
pub fn data(dlci: u8, info: &[u8]) -> Vec<u8> {
    frame((dlci << 2) | 0x03, UIH, info, 2)
}

/// UIH frame with P/F set: a credit byte before the data gives the peer that many more frames.
pub fn data_with_credits(dlci: u8, credits: u8, info: &[u8]) -> Vec<u8> {
    let plain = frame((dlci << 2) | 0x03, UIH | POLL_FINAL, info, 2);
    let header = plain.len() - info.len() - 1;
    let mut frame = vec![0u8; plain.len() + 1];
    frame[..header].copy_from_slice(&plain[..header]);
    frame[header] = credits;
    frame[header + 1..header + 1 + info.len()].copy_from_slice(info);
    let last = frame.len() - 1;
    frame[last] = plain[plain.len() - 1];
    frame
}

/// Credits a UIH frame with P/F set gives (0 for any other frame).
pub fn credits(frame: &[u8]) -> u8 {
    if frame.len() < 4 || (frame[1] & !POLL_FINAL) != UIH || (frame[1] & POLL_FINAL) == 0 {
        return 0;
    }
    frame[if (frame[2] & 1) != 0 { 3 } else { 4 }]
}

/// Modem Status command on DLC 0 for `dlci`: RTC, RTR and DV set.
pub fn modem_status(dlci: u8) -> Vec<u8> {
    data(0, &[0xE3, 0x05, (dlci << 2) | 0x03, 0x8D])
}

/// Parameter Negotiation command on DLC 0 for `dlci`: UIH frames, credit-based flow control (CL 0xF), priority 7,
/// N1 127, `INITIAL_CREDITS` credits for the AirPods.
pub fn parameter_negotiation(dlci: u8) -> Vec<u8> {
    data(0, &[(PN_TYPE << 2) | 0x03, 0x11, dlci, 0xF0, 0x07, 0x00, MAX_FRAME as u8, 0x00, 0x00, INITIAL_CREDITS])
}

/// Splits a frame into (dlci, control, info); control is without the P/F bit. A UIH frame with P/F set starts with a
/// credit byte (credit-based flow control), which is skipped. The FCS is not checked (L2CAP has its own).
pub fn try_parse(frame: &[u8]) -> Option<(u8, u8, &[u8])> {
    if frame.len() < 4 {
        return None;
    }
    let dlci = frame[0] >> 2;
    let control = frame[1] & !POLL_FINAL;
    let mut length = (frame[2] >> 1) as usize;
    let mut header = 3;
    if (frame[2] & 1) == 0 {
        length |= (frame[3] as usize) << 7;
        header = 4;
    }
    if control == UIH && (frame[1] & POLL_FINAL) != 0 {
        header += 1;
    }
    if header + length + 1 > frame.len() {
        return None;
    }
    Some((dlci, control, &frame[header..header + length]))
}

fn frame(address: u8, control: u8, info: &[u8], fcs_length: usize) -> Vec<u8> {
    let header = if info.len() < 128 { 3 } else { 4 };
    let mut frame = vec![0u8; header + info.len() + 1];
    frame[0] = address;
    frame[1] = control;
    if header == 3 {
        frame[2] = ((info.len() << 1) | 1) as u8;
    } else {
        frame[2] = (info.len() << 1) as u8;
        frame[3] = (info.len() >> 7) as u8;
    }
    frame[header..header + info.len()].copy_from_slice(info);
    let last = frame.len() - 1;
    frame[last] = fcs(&frame[..fcs_length]);
    frame
}

// TS 07.10 CRC-8 (reversed polynomial 0xE0), sent as its complement.
fn fcs(bytes: &[u8]) -> u8 {
    let mut crc: i32 = 0xFF;
    for &b in bytes {
        crc ^= b as i32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xE0 } else { crc >> 1 };
        }
    }
    (0xFF - crc) as u8
}
