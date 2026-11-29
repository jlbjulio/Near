//! One USB/IP request from Windows (or one of the service's own packets when `internal`). Shared as `Arc<Urb>`
//! between the USB/IP reader, the pipe workers and the HCI proxy.
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicIsize},
};

#[derive(Default)]
pub struct Urb {
    pub seq: u32,
    /// Endpoint address: 0 = control, bit 7 = IN.
    pub pipe: u8,
    pub is_in: bool,
    pub length: u32,
    /// OUT data; for control transfers the 8-byte setup packet first.
    pub data: Vec<u8>,
    pub cancelled: AtomicBool,
    pub running: AtomicBool,
    /// Its RET_SUBMIT was sent (non-isochronous only); the lock is the URB's completion lock.
    pub completed: Mutex<bool>,
    /// Isochronous only: the 16-byte USB/IP packet descriptors and their count.
    pub iso_descriptors: Option<Vec<u8>>,
    pub packets: i32,
    pub start_frame: u32,
    /// The OVERLAPPED of an isochronous transfer in flight (pointer as isize), 0 when none.
    pub overlapped: AtomicIsize,
    /// Control only: an HCI command that waits while `HciProxy::call_audio_held` is true.
    pub held: bool,
    /// The service's own packets (ACL OUT: one L2CAP PDU, already fragmented); no RET goes to Windows.
    pub internal: bool,
    pub fragments: Option<Vec<Vec<u8>>>,
}

/// Result of one isochronous transfer: IN data as the controller placed it, per-packet offset, length, USBD status.
#[derive(Clone, Default)]
pub struct IsoResult {
    pub data: Vec<u8>,
    pub offsets: Vec<i32>,
    pub actual: Vec<i32>,
    pub status: Vec<i32>,
}
