//! Pipe contract between the Near service (LocalSystem) and the per-user app. Local only, message mode, ACL'd to
//! SYSTEM, Administrators and interactive users; integers little-endian.
//!
//! `\\.\pipe\Near.Aap` - one connection = one AAP channel (L2CAP PSM 0x1001) to one AirPods.
//!   app -> service, first: "AP" + u64 Bluetooth address.
//!   service -> app: 0x02 + u32 Win32 error (0 open, 1167 no ACL link, 170 already open, 1225 refused, 121 timeout);
//!     the pipe closes after a nonzero reply.
//!   Open: app -> service = one AAP packet per message (max 1691 bytes).
//!         service -> app = 0x00 + inbound AAP packet; 0x01 + u32 error when the channel ended (1167 link lost,
//!         0 closed by the AirPods), then the pipe closes; 0x03 + u8 call audio (Hands-Free) starting or up (1) or
//!         ended (0), sent before the call audio link is up, on change and on open.
//!   Closing the pipe closes the channel.
//!   HD voice (experimental; the service runs Hands-Free with the AirPods itself, see 0x27):
//!     app -> service: 0xF1 + u8 (1 start, 0 stop) the voice link; 0xF2 + bytes = downlink voice data in the link's
//!       framing, queued and sent at the link's pace; 0xF3 + bytes = one framed silent unit, sent whenever the queue
//!       is empty.
//!     service -> app: 0x04 + u8 state (0 down, 1 up, 2 failed) + u16 HFP codec ID + u8 interval in slots (0.625 ms)
//!       + u16 packet length in + u16 packet length out, on change; 0x05 + bytes = uplink voice data as it came over
//!       the air (whole packets, in order).
//!
//! `\\.\pipe\Near.Mic` - the virtual microphone "Headset (A2DP, <AirPods name>)", "Headset (HD, ...)" for HD voice of
//!   a model without the stereo mic. One client at a time.
//!   app -> service: 0x10 + u64 address + u8 flags + UTF-8 name, on connect and on change. Flag 1 = AirPods' name
//!     (else Windows' name, used only while the service has none), flag 2 = HD voice mic. Only that pair's mic is
//!     shown; renaming the mic being recorded from waits until recording stops. Address 0 = no mic.
//!   app -> service: 0x11 + i64 position of the first sample on the AirPods' clock (48 kHz samples) + PCM,
//!     mono 48 kHz s16le, even length, max 65536 bytes.
//!   service -> app: 0x12 + u8 capture state (1 = an app records). After connect and on change.
//!
//! `\\.\pipe\Near.Service` - service state.
//!   service -> app: 0x20 + u8 state + UTF-8 detail. After connect and on change.
//!   app -> service: 0x21 = retry the adapter takeover after the Guard handed it back.
//!   app -> service: 0x26 = app started.
//!   app -> service: 0x27 + u64 address + u8 (1 on, 0 off) = HD voice for that pair (kept across restarts). With it on
//!     and Windows' Hands-Free off for the pair, the service runs Hands-Free itself instead of declining it.
//!
//! Near has no service-side updater, so messages 0x22-0x25 are not served.

pub const AAP_PIPE: &str = "Near.Aap";
pub const MIC_PIPE: &str = "Near.Mic";
pub const STATUS_PIPE: &str = "Near.Service";

pub const AAP_DATA: u8 = 0x00;
pub const AAP_ENDED: u8 = 0x01;
pub const AAP_OPEN_RESULT: u8 = 0x02;
pub const AAP_CALL_AUDIO: u8 = 0x03;
pub const VOICE_STATE: u8 = 0x04;
pub const VOICE_DATA: u8 = 0x05;
pub const VOICE_CONTROL: u8 = 0xF1;
pub const VOICE_DOWNLINK: u8 = 0xF2;
pub const VOICE_SILENCE: u8 = 0xF3;
pub const MIC_DEVICE: u8 = 0x10;
pub const MIC_NAME_REPORTED: u8 = 1;
pub const MIC_HD_VOICE: u8 = 2;
pub const MIC_PCM: u8 = 0x11;
pub const MIC_CAPTURE: u8 = 0x12;
pub const STATUS: u8 = 0x20;
pub const RETRY: u8 = 0x21;
pub const APP_STARTED: u8 = 0x26;
pub const SET_HD_VOICE: u8 = 0x27;

pub const MAX_AAP_PACKET: usize = 1691;
pub const MAX_PCM: usize = 65536;

pub const ERROR_TIMEOUT: u32 = 121;
pub const ERROR_BUSY: u32 = 170;
pub const ERROR_NOT_CONNECTED: u32 = 1167;
pub const ERROR_REFUSED: u32 = 1225;

/// Values of the 0x20 status message.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ServiceState {
    /// Taking over the adapter.
    Starting = 0,
    /// The adapter runs through Near; all features available.
    Running = 1,
    /// The Guard gave the adapter back to Windows' own driver after repeated failures.
    Native = 2,
    /// No adapter to take over. Detail: "not-usb" = only non-USB adapters (UART, SDIO), "none" = no adapter,
    /// "usbip-missing" = usbip-win2 not installed.
    Unsupported = 3,
}
