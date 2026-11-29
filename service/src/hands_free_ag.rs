/// What one AT command from the AirPods changed for the Hands-Free gateway.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgEvent {
    None,
    /// Service level connection set up: codecs may be selected now.
    Connected,
    /// The AirPods confirmed the codec of the last `HandsFreeAg::select_codec`.
    CodecConfirmed,
    /// The AirPods confirmed another codec than asked.
    CodecRefused,
}

// Codec negotiation (bit 9) and eSCO S4 settings (bit 11); no calls, no voice recognition.
const FEATURES: i32 = 0x0A00;
const INDICATORS: &str = "(\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),(\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"battchg\",(0-5))";
const OK: &str = "\r\nOK\r\n";
const ERROR: &str = "\r\nERROR\r\n";

/// The Hands-Free audio gateway's side of the AT command exchange (HFP 1.8) as far as a voice link needs it: features,
/// codec list, indicators and codec selection. Calls, Siri and the like are refused or acknowledged without effect.
#[derive(Default)]
pub struct HandsFreeAg {
    line: String,
    asked: i32,
    codecs: Vec<i32>,
    connected: bool,
    codec: i32,
}

impl HandsFreeAg {
    pub fn new() -> Self {
        Self::default()
    }

    /// Codec IDs the AirPods offered with AT+BAC, in their order.
    pub fn codecs(&self) -> &[i32] {
        &self.codecs
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    /// The codec both sides confirmed last; 0 before.
    pub fn codec(&self) -> i32 {
        self.codec
    }

    /// Feeds UIH data; returns the replies, events and commands of every complete command in it.
    pub fn feed(&mut self, data: &[u8]) -> Vec<(Vec<u8>, AgEvent, String)> {
        let mut results = Vec::new();
        for &b in data {
            if b == b'\r' || b == b'\n' {
                if !self.line.is_empty() {
                    let command = self.line.trim().to_string();
                    self.line.clear();
                    let (reply, e) = self.handle(&command);
                    results.push((ascii_bytes(&reply), e, command));
                }
                continue;
            }
            // A line is capped at 256 chars; every byte is one char here.
            if self.line.chars().count() < 256 {
                self.line.push(b as char);
            }
        }
        results
    }

    /// The unsolicited +BCS that asks the AirPods to switch to `codec`.
    pub fn select_codec(&mut self, codec: i32) -> Vec<u8> {
        self.asked = codec;
        ascii_bytes(&format!("\r\n+BCS: {codec}\r\n"))
    }

    fn handle(&mut self, command: &str) -> (String, AgEvent) {
        let upper = to_upper_invariant(command);
        if upper.starts_with("AT+BRSF=") {
            return (format!("\r\n+BRSF: {FEATURES}\r\n{OK}"), AgEvent::None);
        }
        if upper.starts_with("AT+BAC=") {
            self.codecs.clear();
            // The prefix uppercased to ASCII, so its 7 chars are ASCII bytes in `command` too.
            for id in command[7..].split(',') {
                if let Some(codec) = parse_int(id) {
                    self.codecs.push(codec);
                }
            }
            return (OK.into(), AgEvent::None);
        }
        if upper == "AT+CIND=?" {
            return (format!("\r\n+CIND: {INDICATORS}\r\n{OK}"), AgEvent::None);
        }
        if upper == "AT+CIND?" {
            return (format!("\r\n+CIND: 1,0,0,0,5,0,5\r\n{OK}"), AgEvent::None);
        }
        if upper.starts_with("AT+CMER=") {
            // Without three-way calling the service level connection is up once indicator reporting is set.
            self.connected = true;
            return (OK.into(), AgEvent::Connected);
        }
        if upper == "AT+CHLD=?" {
            return (format!("\r\n+CHLD: (0,1,2)\r\n{OK}"), AgEvent::None);
        }
        if upper.starts_with("AT+BCS=") {
            if let Some(codec) = parse_int(&command[7..]).filter(|&c| c == self.asked && self.asked != 0) {
                self.codec = codec;
                return (OK.into(), AgEvent::CodecConfirmed);
            }
            return (ERROR.into(), AgEvent::CodecRefused);
        }
        if upper.starts_with("AT+BVRA") || upper.starts_with("ATD") || upper == "ATA" || upper.starts_with("AT+CHUP") {
            return (ERROR.into(), AgEvent::None);
        }
        if upper == "AT+COPS?" {
            return (format!("\r\n+COPS: 0\r\n{OK}"), AgEvent::None);
        }
        // Volume, NREC, BIA, BCC, CLCC, CNUM, XAPL, IPHONEACCEV and the like: acknowledged.
        (OK.into(), AgEvent::None)
    }
}

/// ASCII bytes: chars outside ASCII become '?'.
fn ascii_bytes(s: &str) -> Vec<u8> {
    s.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect()
}

/// ToUpperInvariant: one char to one char (simple case mapping), so 'ß' stays as it is.
fn to_upper_invariant(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut u = c.to_uppercase();
            match (u.next(), u.next()) {
                (Some(x), None) => x,
                _ => c,
            }
        })
        .collect()
}

/// An integer with optional surrounding white space (tab to CR, space) and a leading sign.
fn parse_int(s: &str) -> Option<i32> {
    s.trim_matches(|c| matches!(c, '\t'..='\r' | ' ')).parse().ok()
}
