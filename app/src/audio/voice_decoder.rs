//! HD voice uplink of one voice link to mono 48 kHz float: splits the service's 0x05 data into the codec's units,
//! decodes them, conceals lost ones and makes the downlink's silent unit. Mic thread only.
use super::{ffmpeg::FfmpegDecoder, near_native::{Lc3Decoder, Lc3Encoder}};
use crate::app_core::{aap_session::VoiceLink, log};

pub const OUTPUT_RATE: i32 = super::ffmpeg::OUTPUT_RATE;
// HFP codec IDs. 127: one LC3 unit per 60-byte packet every 7.5 ms; 256: the same units spread over 160-byte packets
// every 20 ms, not aligned to them. 128 and 129 are believed to be AAC-ELD.
pub const CODEC_CVSD: u16 = 1;
pub const CODEC_MSBC: u16 = 2;
pub const CODEC_LC3: u16 = 127;
const CODEC_AAC_ELD: u16 = 128;
const CODEC_AAC_ELD_ALT: u16 = 129;
pub const CODEC_LC3_SPREAD: u16 = 256;

// Units of [u8 sequence][u8 length][frame]; LC3 frames are 7.5 ms, 58 bytes, 24 kHz codec rate (undocumented).
pub const UNIT_HEADER: usize = 2;
pub const LC3_FRAME_US: i32 = 7500;
pub const LC3_RATE: i32 = 24_000;
pub const LC3_FRAME_BYTES: usize = 58;
pub const LC3_FRAME_SAMPLES: usize = (LC3_FRAME_US * OUTPUT_RATE / 1_000_000) as usize;
// mSBC packet: H2 header (0x01 + sequence byte), 57-byte frame (sync 0xAD), 1 pad byte; 120 samples at 16 kHz.
pub const MSBC_RATE: i32 = 16_000;
pub const MSBC_FRAME_BYTES: usize = 57;
pub const MSBC_PACKET_BYTES: usize = UNIT_HEADER + MSBC_FRAME_BYTES + 1;
const MSBC_SAMPLES: usize = (120 * OUTPUT_RATE / MSBC_RATE) as usize;
// CVSD comes as linear s16le 8 kHz PCM (the service has the controller convert it), resampled in chunks.
pub const CVSD_RATE: i32 = 8_000;
const CVSD_CHUNK_BYTES: usize = 320;
// Longer gaps are a stall or dropped backlog, not radio loss: concealing them would only add delay.
const MAX_CONCEAL_UNITS: usize = 8;
// AAC-ELD: core rate; units each candidate config must decode before it is picked; packets logged per link.
const AAC_ELD_RATE: i32 = 24_000;
const PROBE_UNITS: usize = 4;
const LOGGED_PACKETS: usize = 8;
const LOGGED_BYTES: usize = 64;
const MAX_UNIT_BYTES: usize = 512;
// One 0x05 message (the AAP pipe's read buffer) plus a partial unit left from the previous one.
const BUFFER_BYTES: usize = 65536 + MAX_UNIT_BYTES;

// mSBC frame of 16 kHz silence.
const MSBC_SILENCE: [u8; MSBC_FRAME_BYTES] = [
    0xAD, 0x00, 0x00, 0xC5, 0x00, 0x00, 0x00, 0x00, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD,
    0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD,
    0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6C,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Lc3,
    AacEld,
    Msbc,
    Cvsd,
}

pub struct VoiceDecoder {
    link: VoiceLink,
    kind: Kind,
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
    // The unit taken from the buffer (with its header, if any), decoded once the units lost before it are concealed.
    unit: Box<[u8]>,
    unit_length: usize,
    header: usize,
    held: bool,
    conceal: usize,
    next_sequence: i32,
    lc3: Option<Lc3Decoder>,
    ffmpeg: Option<FfmpegDecoder>,
    // Samples of one decoded unit at 48 kHz: the length of a concealed one.
    frame_samples: usize,
    // AAC-ELD: units carry the [sequence][length] header (decided from the first packet); units for the config probe,
    // None once it ran.
    framed: Option<bool>,
    probe: Option<Vec<Vec<u8>>>,
    logged_packets: usize,
    silence: Option<Vec<u8>>,
    silence_changed: bool,
    silence_rms: f64,
    samples: i64,
    units: i64,
    lost: i64,
    concealed: i64,
    errors: i64,
    skipped_bytes: i64,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

impl VoiceDecoder {
    /// None for a codec Near does not decode (logged); Err when the native decoder cannot load.
    pub fn create(link: VoiceLink) -> Result<Option<VoiceDecoder>, String> {
        let kind = match link.codec {
            CODEC_LC3 | CODEC_LC3_SPREAD => Kind::Lc3,
            CODEC_AAC_ELD | CODEC_AAC_ELD_ALT => Kind::AacEld,
            CODEC_MSBC => Kind::Msbc,
            CODEC_CVSD => Kind::Cvsd,
            _ => {
                log::warn("voice", format!("codec {} not handled, its uplink is ignored", link.codec));
                return Ok(None);
            }
        };
        let mut decoder = VoiceDecoder {
            link,
            kind,
            buffer: vec![0; BUFFER_BYTES].into_boxed_slice(),
            start: 0,
            end: 0,
            unit: vec![0; MAX_UNIT_BYTES.max(link.packet_in as usize)].into_boxed_slice(),
            unit_length: 0,
            header: 0,
            held: false,
            conceal: 0,
            next_sequence: -1,
            lc3: None,
            ffmpeg: None,
            frame_samples: 0,
            framed: None,
            probe: Some(Vec::new()),
            logged_packets: 0,
            silence: None,
            silence_changed: false,
            silence_rms: f64::MAX,
            samples: 0,
            units: 0,
            lost: 0,
            concealed: 0,
            errors: 0,
            skipped_bytes: 0,
        };
        match kind {
            Kind::Lc3 => {
                decoder.lc3 = Some(Lc3Decoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE)?);
                decoder.frame_samples = LC3_FRAME_SAMPLES;
                decoder.silence = lc3_silence(decoder.frame_samples);
            }
            Kind::Msbc => {
                decoder.ffmpeg = Some(FfmpegDecoder::new("sbc", &[], MSBC_RATE, MSBC_RATE)?);
                decoder.frame_samples = MSBC_SAMPLES;
                let mut silence = vec![0x01, 0x08];
                silence.extend_from_slice(&MSBC_SILENCE);
                silence.push(0x00);
                decoder.silence = Some(silence);
            }
            Kind::Cvsd => {
                decoder.ffmpeg = Some(FfmpegDecoder::pcm(CVSD_RATE)?);
                decoder.silence = (link.packet_out > 0).then(|| vec![0; link.packet_out as usize]);
            }
            // The config is picked from the first units; the silence is the quietest uplink unit.
            Kind::AacEld => {}
        }
        decoder.silence_changed = decoder.silence.is_some();
        log::info(
            "voice",
            format!(
                "codec {} ({kind:?}{}): interval {} slots, packets {} in / {} out",
                link.codec,
                if kind == Kind::AacEld { ", experimental" } else { "" },
                link.interval,
                link.packet_in,
                link.packet_out
            ),
        );
        Ok(Some(decoder))
    }

    pub fn link(&self) -> VoiceLink {
        self.link
    }

    /// The downlink's silent unit when it changed since the last call (at start; AAC-ELD: a quieter uplink unit).
    pub fn take_silence(&mut self) -> Option<Vec<u8>> {
        if !self.silence_changed {
            return None;
        }
        self.silence_changed = false;
        self.silence.clone()
    }

    /// Appends one 0x05 message; `next` then decodes it unit by unit.
    pub fn push(&mut self, data: &[u8]) {
        if self.kind == Kind::AacEld {
            self.log_packets(data);
            if self.framed.is_none() {
                let first = if self.link.packet_in > 0 { data.len().min(self.link.packet_in as usize) } else { data.len() };
                let framed = units_cover(&data[..first]);
                self.framed = Some(framed);
                log::info(
                    "voice",
                    if framed {
                        "AAC-ELD: packets carry [sequence][length] units, one access unit each"
                    } else {
                        "AAC-ELD: no unit headers, each packet is one access unit"
                    },
                );
            }
        }
        self.buffer.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        if self.end + data.len() > self.buffer.len() {
            // More than one message behind: the leftover partial unit cannot be completed anyway.
            self.skipped_bytes += self.end as i64;
            self.end = 0;
        }
        let data = &data[data.len().saturating_sub(self.buffer.len())..];
        self.buffer[self.end..self.end + data.len()].copy_from_slice(data);
        self.end += data.len();
    }

    /// Decodes or conceals the next unit into `output` (room for 1536 samples); 0 when no whole unit is left.
    pub fn next(&mut self, output: &mut [f32]) -> usize {
        loop {
            let samples = if self.conceal > 0 {
                self.conceal -= 1;
                self.concealed += 1;
                self.conceal_into(output)
            } else if self.held {
                self.held = false;
                self.decode_unit(output)
            } else if self.take_unit() {
                continue;
            } else {
                return 0;
            };
            if samples > 0 {
                self.samples += samples as i64;
                return samples;
            }
        }
    }

    // Moves the next whole unit from the buffer to `unit` (held) and counts the units lost before it (conceal).
    fn take_unit(&mut self) -> bool {
        match self.kind {
            Kind::Lc3 => self.take_framed(LC3_FRAME_BYTES),
            Kind::AacEld if self.framed == Some(true) => self.take_framed(0),
            Kind::AacEld => {
                let length = if self.link.packet_in > 0 { self.link.packet_in as usize } else { self.end - self.start };
                self.take_bytes(length.min(self.unit.len()))
            }
            Kind::Msbc => self.take_msbc(),
            Kind::Cvsd => self.take_bytes((self.end - self.start).min(CVSD_CHUNK_BYTES) & !1),
        }
    }

    // [sequence][length][payload] units; length 0 = any. A byte that cannot start a unit is skipped.
    fn take_framed(&mut self, length: usize) -> bool {
        while self.end - self.start >= UNIT_HEADER {
            let unit_length = self.buffer[self.start + 1] as usize;
            if unit_length == 0 || (length != 0 && unit_length != length) {
                self.start += 1;
                self.skipped_bytes += 1;
                continue;
            }
            if self.end - self.start < UNIT_HEADER + unit_length {
                return false;
            }
            self.count_lost(self.buffer[self.start] as i32, 256, 127);
            self.hold(self.start, UNIT_HEADER + unit_length, UNIT_HEADER + unit_length, UNIT_HEADER);
            return true;
        }
        false
    }

    fn take_bytes(&mut self, length: usize) -> bool {
        if length == 0 || self.end - self.start < length {
            return false;
        }
        self.hold(self.start, length, length, 0);
        true
    }

    // Finds the next H2 header followed by an mSBC sync byte; the 2-bit H2 sequence shows up to 3 lost packets.
    fn take_msbc(&mut self) -> bool {
        while self.end - self.start >= UNIT_HEADER + MSBC_FRAME_BYTES {
            let sequence = match self.buffer[self.start + 1] {
                0x08 => 0,
                0x38 => 1,
                0xC8 => 2,
                0xF8 => 3,
                _ => -1,
            };
            if self.buffer[self.start] != 0x01 || sequence < 0 || self.buffer[self.start + UNIT_HEADER] != 0xAD {
                self.start += 1;
                self.skipped_bytes += 1;
                continue;
            }
            self.count_lost(sequence, 4, 3);
            let consumed = MSBC_PACKET_BYTES.min(self.end - self.start);
            self.hold(self.start + UNIT_HEADER, MSBC_FRAME_BYTES, consumed, 0);
            return true;
        }
        false
    }

    fn hold(&mut self, offset: usize, length: usize, consumed: usize, header: usize) {
        self.unit[..length].copy_from_slice(&self.buffer[offset..offset + length]);
        self.unit_length = length;
        self.header = header;
        self.held = true;
        self.start += consumed;
        self.units += 1;
    }

    // Larger jumps than max_lost are a restart of the sequence, not loss.
    fn count_lost(&mut self, sequence: i32, modulo: i32, max_lost: i32) {
        if self.next_sequence >= 0 {
            let lost = (sequence - self.next_sequence + modulo) % modulo;
            if lost > 0 && lost <= max_lost {
                self.lost += lost as i64;
                self.conceal = (lost as usize).min(MAX_CONCEAL_UNITS);
            }
        }
        self.next_sequence = (sequence + 1) % modulo;
    }

    fn decode_unit(&mut self, output: &mut [f32]) -> usize {
        // Taken out for the call, so no copy is made per unit.
        let unit = std::mem::take(&mut self.unit);
        let (whole, payload) = (&unit[..self.unit_length], &unit[self.header..self.unit_length]);
        let samples = match self.kind {
            Kind::Lc3 => self.lc3.as_mut().map_or(-1, |d| d.decode(Some(payload), output)),
            Kind::AacEld => self.decode_aac(whole, payload, output),
            _ => self.ffmpeg.as_mut().map_or(-1, |d| d.decode(payload, output)),
        };
        self.unit = unit;
        if samples >= 0 {
            return samples as usize;
        }
        self.errors += 1;
        self.conceal_into(output)
    }

    // LC3 conceals in the decoder; mSBC and AAC-ELD repeat silence; CVSD (PCM) has nothing to conceal.
    fn conceal_into(&mut self, output: &mut [f32]) -> usize {
        if let Some(lc3) = self.lc3.as_mut() {
            let samples = lc3.decode(None, output);
            if samples >= 0 {
                return samples as usize;
            }
        }
        output[..self.frame_samples].fill(0.0);
        self.frame_samples
    }

    // The first units pick the config; then the quietest unit of the first second becomes the downlink silence.
    fn decode_aac(&mut self, whole: &[u8], unit: &[u8], output: &mut [f32]) -> i32 {
        let Some(ffmpeg) = self.ffmpeg.as_mut() else {
            let Some(probe) = self.probe.as_mut() else {
                return 0;
            };
            probe.push(unit.to_vec());
            if probe.len() == PROBE_UNITS {
                let units = self.probe.take().unwrap_or_default();
                self.ffmpeg = pick_aac_config(&units, output);
            }
            return 0;
        };
        let samples = ffmpeg.decode(unit, output);
        if samples > 0 {
            self.frame_samples = samples as usize;
            if self.samples < OUTPUT_RATE as i64 {
                self.track_quietest(whole, &output[..samples as usize]);
            }
        }
        samples
    }

    fn track_quietest(&mut self, unit: &[u8], samples: &[f32]) {
        let sum: f64 = samples.iter().map(|&s| (s * s) as f64).sum();
        let rms = (sum / samples.len() as f64).sqrt();
        if rms < self.silence_rms {
            self.silence_rms = rms;
            self.silence = Some(unit.to_vec());
            self.silence_changed = true;
        }
    }

    // The first packets of each AAC-ELD link, to show its framing.
    fn log_packets(&mut self, data: &[u8]) {
        let size = if self.link.packet_in > 0 { self.link.packet_in as usize } else { data.len().max(1) };
        let mut offset = 0;
        while offset < data.len() && self.logged_packets < LOGGED_PACKETS {
            let packet = &data[offset..(offset + size).min(data.len())];
            self.logged_packets += 1;
            log::info(
                "voice",
                format!(
                    "AAC-ELD packet {}: {} bytes (message {}): {}",
                    self.logged_packets,
                    packet.len(),
                    data.len(),
                    hex(&packet[..packet.len().min(LOGGED_BYTES)])
                ),
            );
            offset += size;
        }
    }
}

impl Drop for VoiceDecoder {
    fn drop(&mut self) {
        log::info(
            "voice",
            format!(
                "codec {} ended: {} units, {} lost ({} concealed), {} decode errors, {} bytes skipped, {} ms decoded",
                self.link.codec,
                self.units,
                self.lost,
                self.concealed,
                self.errors,
                self.skipped_bytes,
                self.samples * 1000 / OUTPUT_RATE as i64
            ),
        );
    }
}

// The first candidate that decodes every probe unit without an error wins; the probe's audio is dropped.
fn pick_aac_config(units: &[Vec<u8>], scratch: &mut [f32]) -> Option<FfmpegDecoder> {
    for (name, config, rate) in aac_eld_candidates() {
        let mut decoder = match FfmpegDecoder::new("aac", &config, AAC_ELD_RATE, rate) {
            Ok(d) => d,
            Err(e) => {
                log::info("voice", format!("AAC-ELD {name} ({}) not opened: {e}", hex(&config)));
                continue;
            }
        };
        let mut total = 0;
        let mut failed = None;
        for (i, unit) in units.iter().enumerate() {
            let samples = decoder.decode(unit, scratch);
            if samples < 0 {
                failed = Some(i);
                break;
            }
            total += samples;
        }
        if failed.is_none() && total > 0 {
            log::info("voice", format!("AAC-ELD {name} ({}) decodes the first {} units ({total} samples)", hex(&config), units.len()));
            return Some(decoder);
        }
        let why = failed.map_or_else(|| "no samples".to_string(), |i| format!("unit {} failed", i + 1));
        log::info("voice", format!("AAC-ELD {name} ({}) rejected: {why}", hex(&config)));
    }
    log::warn("voice", format!("AAC-ELD: no config decodes the first {} units, uplink not decoded", units.len()));
    None
}

// Mono 24 kHz AAC-ELD with 480- and 512-sample frames, without and then with LD-SBR (dual rate, 48 kHz out).
fn aac_eld_candidates() -> Vec<(String, Vec<u8>, i32)> {
    let mut candidates = Vec::new();
    for ld_sbr in [false, true] {
        for frame480 in [true, false] {
            candidates.push((
                format!("{}-sample frames{}", if frame480 { 480 } else { 512 }, if ld_sbr { " + LD-SBR" } else { "" }),
                eld_config(frame480, ld_sbr),
                if ld_sbr { 2 * AAC_ELD_RATE } else { AAC_ELD_RATE },
            ));
        }
    }
    candidates
}

// AudioSpecificConfig: AOT 39 (escaped), 24 kHz index, mono, ELDSpecificConfig, epConfig 0. The LD-SBR header holds
// default values: the AirPods' real one is unknown.
fn eld_config(frame480: bool, ld_sbr: bool) -> Vec<u8> {
    let mut bits = 0u64;
    let mut count = 0usize;
    let mut put = |value: u64, width: usize| {
        bits = (bits << width) | value;
        count += width;
    };
    put(31, 5);
    put(39 - 32, 6);
    put(6, 4);
    put(1, 4);
    put(frame480 as u64, 1);
    // Section, scalefactor and spectral data resilience off.
    put(0, 3);
    put(ld_sbr as u64, 1);
    if ld_sbr {
        // ldSbrSamplingRate dual rate, no CRC; sbr_header: amp res 1, start/stop freq 0, xover 0, no extra headers.
        put(1, 1);
        put(0, 1);
        put(1, 1);
        put(0, 4);
        put(0, 4);
        put(0, 3);
        put(0, 2);
        put(0, 2);
    }
    // ELDEXT_TERM, then epConfig.
    put(0, 4);
    put(0, 2);
    let length = count.div_ceil(8);
    bits <<= length * 8 - count;
    (0..length).map(|i| (bits >> (8 * (length - 1 - i))) as u8).collect()
}

fn units_cover(packet: &[u8]) -> bool {
    let mut offset = 0;
    while packet.len() >= offset + UNIT_HEADER && packet[offset + 1] != 0 {
        offset += UNIT_HEADER + packet[offset + 1] as usize;
    }
    offset == packet.len() && offset > 0
}

// [0][58] + 7.5 ms of encoded silence; None when the encoder fails.
fn lc3_silence(frame_samples: usize) -> Option<Vec<u8>> {
    let Ok(mut encoder) = Lc3Encoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE) else {
        log::warn("voice", "LC3 encoder not created: no downlink silence");
        return None;
    };
    let zeros = vec![0.0f32; frame_samples];
    let mut unit = vec![0u8; UNIT_HEADER + LC3_FRAME_BYTES];
    unit[1] = LC3_FRAME_BYTES as u8;
    if encoder.encode(&zeros, &mut unit[UNIT_HEADER..]) != 0 {
        log::warn("voice", "LC3 silence not encoded: no downlink silence");
        return None;
    }
    Some(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_core::aap_session::VoiceLinkState;

    // A decoder without native codecs, for the framing logic.
    fn bare(kind: Kind, packet_in: u16) -> VoiceDecoder {
        let link = VoiceLink { state: VoiceLinkState::Up, codec: 0, interval: 12, packet_in, packet_out: 0 };
        VoiceDecoder {
            link,
            kind,
            buffer: vec![0; BUFFER_BYTES].into_boxed_slice(),
            start: 0,
            end: 0,
            unit: vec![0; MAX_UNIT_BYTES].into_boxed_slice(),
            unit_length: 0,
            header: 0,
            held: false,
            conceal: 0,
            next_sequence: -1,
            lc3: None,
            ffmpeg: None,
            frame_samples: 0,
            framed: None,
            probe: None,
            logged_packets: LOGGED_PACKETS,
            silence: None,
            silence_changed: false,
            silence_rms: f64::MAX,
            samples: 0,
            units: 0,
            lost: 0,
            concealed: 0,
            errors: 0,
            skipped_bytes: 0,
        }
    }

    fn lc3_unit(sequence: u8) -> Vec<u8> {
        let mut unit = vec![sequence, LC3_FRAME_BYTES as u8];
        unit.extend_from_slice(&[0x55; LC3_FRAME_BYTES]);
        unit
    }

    #[test]
    fn framed_units_skip_junk_and_count_lost_ones() {
        let mut decoder = bare(Kind::Lc3, 60);
        let mut data = vec![0xEE, 0x00];
        data.extend(lc3_unit(10));
        data.extend(lc3_unit(13));
        data.extend(&lc3_unit(14)[..20]);
        decoder.push(&data);
        assert!(decoder.take_unit());
        assert_eq!((decoder.unit[0], decoder.skipped_bytes, decoder.conceal), (10, 2, 0));
        assert!(decoder.take_unit());
        assert_eq!((decoder.unit[0], decoder.lost, decoder.conceal), (13, 2, 2));
        // The partial unit waits for the next message.
        assert!(!decoder.take_unit());
        decoder.push(&lc3_unit(14)[20..]);
        assert!(decoder.take_unit());
        assert_eq!(decoder.unit[0], 14);
    }

    #[test]
    fn sequence_restart_is_not_loss() {
        let mut decoder = bare(Kind::Lc3, 60);
        decoder.count_lost(5, 256, 127);
        decoder.count_lost(200, 256, 127);
        assert_eq!((decoder.lost, decoder.conceal), (0, 0));
        // 201 expected, 255 came: 54 lost, concealment capped at MAX_CONCEAL_UNITS.
        decoder.count_lost(255, 256, 127);
        assert_eq!((decoder.lost, decoder.conceal), (54, MAX_CONCEAL_UNITS));
        // Wraps: 0 expected, 2 came.
        decoder.count_lost(2, 256, 127);
        assert_eq!((decoder.lost, decoder.conceal), (56, 2));
    }

    #[test]
    fn msbc_finds_h2_header_and_sync() {
        let mut decoder = bare(Kind::Msbc, 60);
        let mut packet = vec![0x00, 0x01, 0x38, 0xAD];
        packet.extend_from_slice(&[0; MSBC_FRAME_BYTES - 1]);
        packet.push(0);
        decoder.push(&packet);
        assert!(decoder.take_unit());
        assert_eq!((decoder.skipped_bytes, decoder.unit[0], decoder.unit_length), (1, 0xAD, MSBC_FRAME_BYTES));
        assert_eq!(decoder.start, 1 + MSBC_PACKET_BYTES);
    }

    #[test]
    fn eld_config_bits() {
        assert_eq!(eld_config(true, false), [0xF8, 0xEC, 0x30, 0x00]);
        assert_eq!(eld_config(false, false), [0xF8, 0xEC, 0x20, 0x00]);
        assert_eq!(eld_config(true, true).len(), 6);
    }

    // Needs near_native.dll and the FFmpeg DLLs next to the test exe: cargo test -p near-app -- --ignored
    #[test]
    #[ignore]
    fn native_codecs_round_trip() {
        use super::super::ffmpeg::FfmpegEncoder;
        let tone: Vec<f32> = (0..LC3_FRAME_SAMPLES).map(|i| 0.3 * (i as f32 * 0.13).sin()).collect();
        let mut out = vec![0.0f32; 1536];
        assert!(FfmpegDecoder::stereo_mic().is_ok());
        // The LD-SBR candidates' default header may be refused; the plain ones must open.
        for (name, config, rate) in aac_eld_candidates().into_iter().take(2) {
            assert!(FfmpegDecoder::new("aac", &config, AAC_ELD_RATE, rate).is_ok(), "{name}");
        }
        // mSBC: the opened encoder must take 120-sample frames (checked through the frame_size offset).
        let mut encoder = FfmpegEncoder::new("sbc", &[("msbc", "1")], MSBC_RATE, 120).unwrap();
        let mut frame = [0u8; MSBC_FRAME_BYTES];
        let mut encoded = 0;
        for _ in 0..4 {
            assert!(encoder.push(&tone));
            encoded = encoder.next(&mut frame);
            if encoded != 0 {
                break;
            }
        }
        assert_eq!(encoded, MSBC_FRAME_BYTES as i32);
        assert_eq!(frame[0], 0xAD);
        let mut decoder = FfmpegDecoder::new("sbc", &[], MSBC_RATE, MSBC_RATE).unwrap();
        assert!(decoder.decode(&frame, &mut out) > 0);
        assert!(decoder.decode(&MSBC_SILENCE, &mut out) > 0);
        // CVSD: raw 8 kHz PCM both ways.
        let mut encoder = FfmpegEncoder::pcm(CVSD_RATE).unwrap();
        let mut pcm = [0u8; 512];
        assert!(encoder.push(&tone) && encoder.push(&tone));
        let bytes = encoder.next(&mut pcm) as usize;
        assert!(bytes > 0 && bytes % 2 == 0);
        assert!(FfmpegDecoder::pcm(CVSD_RATE).unwrap().decode(&pcm[..bytes], &mut out) > 0);
        // LC3: a frame and a concealed one.
        let mut encoder = Lc3Encoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE).unwrap();
        let mut frame = [0u8; LC3_FRAME_BYTES];
        assert_eq!(encoder.encode(&tone, &mut frame), 0);
        let mut decoder = Lc3Decoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE).unwrap();
        assert_eq!(decoder.decode(Some(&frame), &mut out), LC3_FRAME_SAMPLES as i32);
        assert_eq!(decoder.decode(None, &mut out), LC3_FRAME_SAMPLES as i32);
        assert_eq!(lc3_silence(LC3_FRAME_SAMPLES).map(|s| s.len()), Some(UNIT_HEADER + LC3_FRAME_BYTES));
    }

    #[test]
    fn units_cover_whole_packet() {
        assert!(units_cover(&[0, 2, 9, 9, 1, 1, 9]));
        assert!(!units_cover(&[0, 2, 9, 9, 1]));
        assert!(!units_cover(&[]));
        assert!(!units_cover(&[0, 0, 1]));
    }
}
