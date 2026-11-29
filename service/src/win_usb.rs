//! A USB device bound to Windows' in-box WinUSB driver, and its isochronous pipes. Handles (WinUSB interface handles,
//! the device file, OVERLAPPED pointers) are kept as `isize` so the types are `Send + Sync`; 0 means none.
use std::{
    collections::HashMap,
    ffi::c_void,
    fmt,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, RwLock, TryLockError,
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Devices::Usb::*,
        Foundation::{CloseHandle, HANDLE},
        Storage::FileSystem::{CreateFileW, FILE_CREATION_DISPOSITION, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE},
        System::{
            IO::{CancelIoEx, OVERLAPPED},
            Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentThread, INFINITE,
                ResetEvent, SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_HIGHEST, TIMER_ALL_ACCESS,
                WaitForSingleObject,
            },
            WindowsProgramming::QueryInterruptTimePrecise,
        },
    },
    core::{HRESULT, PCWSTR},
};

use crate::{
    log,
    urb::{IsoResult, Urb},
    usb_ip,
};

/// A Win32 error, or a state the operation cannot run in.
#[derive(Clone, Debug)]
pub enum DeviceError {
    Win32(u32),
    InvalidOperation(String),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeviceError::Win32(code) => f.write_str(&win32_message(*code)),
            DeviceError::InvalidOperation(text) => f.write_str(text),
        }
    }
}

/// Windows' text for a Win32 error.
pub fn win32_message(code: u32) -> String {
    let text = windows::core::Error::from_hresult(HRESULT::from_win32(code)).message();
    if text.is_empty() { format!("Win32 error {code}") } else { text }
}

/// The Win32 error behind a failed `windows` crate call.
pub(crate) fn error_code(e: &windows::core::Error) -> u32 {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 { hr & 0xFFFF } else { hr }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn handle(iface: isize) -> WINUSB_INTERFACE_HANDLE {
    WINUSB_INTERFACE_HANDLE(iface as *mut c_void)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

const ERROR_INVALID_HANDLE: u32 = 6;

// (Win32 error, bytes) of a guarded transfer; ERROR_INVALID_HANDLE when it did not run (device disposed).
fn transfer_result(result: Option<windows::core::Result<()>>, got: u32) -> (u32, u32) {
    match result {
        Some(Ok(())) => (0, got),
        Some(Err(e)) => (error_code(&e), got),
        None => (ERROR_INVALID_HANDLE, 0),
    }
}

fn query_interface_settings(iface: isize, alt: u8) -> Option<USB_INTERFACE_DESCRIPTOR> {
    let mut desc = USB_INTERFACE_DESCRIPTOR::default();
    unsafe { WinUsb_QueryInterfaceSettings(handle(iface), alt, &mut desc) }.ok().map(|_| desc)
}

fn current_alternate_setting(iface: isize) -> Option<u8> {
    let mut alt = 0u8;
    unsafe { WinUsb_GetCurrentAlternateSetting(handle(iface), &mut alt) }.ok().map(|_| alt)
}

fn query_pipe(iface: isize, alt: u8, index: u8) -> Option<WINUSB_PIPE_INFORMATION> {
    let mut info = WINUSB_PIPE_INFORMATION::default();
    unsafe { WinUsb_QueryPipe(handle(iface), alt, index, &mut info) }.ok().map(|_| info)
}

/// A USB device bound to Windows' in-box WinUSB driver; transfers return Win32 errors instead of throwing. Shared as
/// `Arc<WinUsbDevice>`; `dispose` may run while others still hold it (Windows removing the adapter).
pub struct WinUsbDevice {
    /// The device file (HANDLE value), 0 once disposed. The lock keeps it open while a cancel uses it.
    file: RwLock<isize>,
    /// Read-locked by every WinUSB call for its whole run (`with_interface`), so `dispose` never frees a handle in use.
    interfaces: RwLock<Vec<isize>>,
    disposing: AtomicBool,
    // Pipe id (endpoint address) -> handle of the interface whose current alternate setting has it. Replaced as a whole.
    pipes: RwLock<HashMap<u8, isize>>,
    device_descriptor: [u8; 18],
    config_descriptor: Vec<u8>,
    is_function: bool,
    serial: String,
}

impl WinUsbDevice {
    pub const ERROR_ABORTED: u32 = 995;

    /// String index of the virtual adapter's serial. Not 0xEE: Windows reads that index on first enumeration for a
    /// Microsoft OS descriptor, and anything else there fails the enumeration.
    pub const SERIAL_INDEX: u8 = 0xE0;

    /// Opens the WinUSB device at `path`. Err is the Win32 error.
    pub fn open(path: &str, function: bool, serial: &str) -> Result<Arc<WinUsbDevice>, u32> {
        let name = wide(path);
        let file = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                0xC000_0000,
                FILE_SHARE_MODE(3),
                None,
                FILE_CREATION_DISPOSITION(3),
                FILE_FLAGS_AND_ATTRIBUTES(0x4000_0000), // FILE_FLAG_OVERLAPPED
                None,
            )
        }
        .map_err(|e| error_code(&e))?;
        let mut dev = WinUsbDevice {
            file: RwLock::new(file.0 as isize),
            interfaces: RwLock::new(Vec::new()),
            disposing: AtomicBool::new(false),
            pipes: RwLock::new(HashMap::new()),
            device_descriptor: [0; 18],
            config_descriptor: Vec::new(),
            is_function: false,
            serial: String::new(),
        };
        // On error `dev` drops here, which disposes it.
        dev.init(path, file, function, serial)?;
        Ok(Arc::new(dev))
    }

    fn init(&mut self, path: &str, file: HANDLE, function: bool, serial: &str) -> Result<(), u32> {
        let mut first = WINUSB_INTERFACE_HANDLE::default();
        unsafe { WinUsb_Initialize(file, &mut first) }.map_err(|e| error_code(&e))?;
        let first = first.0 as isize;
        let interfaces = self.interfaces.get_mut().unwrap_or_else(|e| e.into_inner());
        interfaces.push(first);
        let mut i = 0u8;
        loop {
            let mut assoc = WINUSB_INTERFACE_HANDLE::default();
            if unsafe { WinUsb_GetAssociatedInterface(handle(first), i, &mut assoc) }.is_err() {
                break;
            }
            interfaces.push(assoc.0 as isize);
            i = i.wrapping_add(1);
        }
        let mut got = 0u32;
        unsafe { WinUsb_GetDescriptor(handle(first), 1, 0, 0, Some(&mut self.device_descriptor), &mut got) }
            .map_err(|e| error_code(&e))?;
        let mut head = [0u8; 9];
        unsafe { WinUsb_GetDescriptor(handle(first), 2, 0, 0, Some(&mut head), &mut got) }.map_err(|e| error_code(&e))?;
        let mut config = vec![0u8; u16::from_le_bytes([head[2], head[3]]) as usize];
        let buffer = if config.is_empty() { None } else { Some(&mut config[..]) };
        unsafe { WinUsb_GetDescriptor(handle(first), 2, 0, 0, buffer, &mut got) }.map_err(|e| error_code(&e))?;
        // Shorter than its own 9-byte header: unusable (ERROR_INVALID_DATA).
        if got < 9 {
            return Err(13);
        }
        self.config_descriptor = config;
        log::info(
            "usb",
            format!(
                "opened {path}: device descriptor {}, configuration {}, {} interfaces",
                hex(&self.device_descriptor),
                hex(&self.config_descriptor),
                self.interfaces.get_mut().unwrap_or_else(|e| e.into_inner()).len()
            ),
        );
        // Never suspend the adapter on idle: Bluetooth links stay up while USB is quiet (Linux btusb refuses
        // autosuspend with connections), and some controllers lose their firmware when suspended.
        let off = 0u8;
        if let Err(e) =
            unsafe { WinUsb_SetPowerPolicy(handle(first), WINUSB_POWER_POLICY(0x81) /* AUTO_SUSPEND */, 1, &off as *const u8 as *const c_void) }
        {
            log::warn("usb", format!("auto-suspend not turned off: Win32 error {}", error_code(&e)));
        }
        if function {
            self.show_function_only();
        }
        // USB 2.0 at most: a higher bcdUSB (some Intel adapters report 0x0250) makes Windows' hub driver demand a
        // BOS descriptor and apply stricter rules to the virtual device, which usbip-win2 shows as High-Speed.
        if u16::from_le_bytes([self.device_descriptor[2], self.device_descriptor[3]]) > 0x0200 {
            self.device_descriptor[2..4].copy_from_slice(&0x0200u16.to_le_bytes());
        }
        self.device_descriptor[16] = Self::SERIAL_INDEX;
        self.serial = serial.to_string();
        self.map_pipes();
        Ok(())
    }

    // Rebuilds the device and configuration descriptors for this function alone.
    fn show_function_only(&mut self) {
        // Real interface number of each virtual one (index = virtual number = WinUSB interface order).
        let mut real_interfaces = Vec::new();
        for &h in self.interfaces.get_mut().unwrap_or_else(|e| e.into_inner()).iter() {
            if let Some(desc) = query_interface_settings(h, 0) {
                real_interfaces.push(desc.bInterfaceNumber);
            }
        }
        let composite = real_interfaces.len() > 1;
        self.config_descriptor = function_config(&self.config_descriptor, &real_interfaces);
        if composite {
            self.device_descriptor[4] = 0xEF; // miscellaneous / common class / interface association
            self.device_descriptor[5] = 0x02;
        } else {
            self.device_descriptor[4] = 0xE0; // wireless controller / RF / Bluetooth programming interface
            self.device_descriptor[5] = 0x01;
        }
        self.device_descriptor[6] = 0x01;
        self.device_descriptor[17] = 1;
        self.is_function = true;
        let numbers: Vec<String> = real_interfaces.iter().map(|n| n.to_string()).collect();
        log::info(
            "usb",
            format!(
                "function of a combined device: interfaces {} shown as 0..{}{}",
                numbers.join(","),
                real_interfaces.len() as i32 - 1,
                if composite { ", composite" } else { "" }
            ),
        );
    }

    /// The device file's HANDLE value (0 once disposed), e.g. for `radio_driver::watch_removal`.
    pub fn file(&self) -> isize {
        *self.file.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn device_descriptor(&self) -> &[u8] {
        &self.device_descriptor
    }

    pub fn config_descriptor(&self) -> &[u8] {
        &self.config_descriptor
    }

    /// WinUSB interface handles in WinUSB order (empty once disposed).
    pub fn interfaces(&self) -> Vec<isize> {
        self.interfaces.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The first interface's handle; 0 once disposed (WinUSB then fails with ERROR_INVALID_HANDLE).
    pub fn first_interface(&self) -> isize {
        self.interfaces.read().unwrap_or_else(|e| e.into_inner()).first().copied().unwrap_or(0)
    }

    /// Opened on one function of a combined device: descriptors show only its interfaces, renumbered from 0 in WinUSB
    /// order, as a composite device with one Bluetooth function when it has several, else as a plain Bluetooth device.
    pub fn is_function(&self) -> bool {
        self.is_function
    }

    /// The virtual adapter's serial, never the real one's: many models give every unit the same serial, and the real
    /// adapter stays present with it. Windows names the adapter by it, not by its usbip-win2 port, so its devices,
    /// audio endpoints and their settings keep their IDs on any port.
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Win32 errors that mean the device is gone (unplugged, re-enumerated, or taken by another driver).
    pub fn is_device_lost(error: u32) -> bool {
        matches!(error, 2 | 6 | 22 | 433 | 1167)
    }

    pub fn try_get_pipe_interface(&self, pipe: u8) -> Option<isize> {
        self.pipes.read().unwrap_or_else(|e| e.into_inner()).get(&pipe).copied()
    }

    /// Runs a WinUSB call on `iface` with the interfaces' read lock held; None once disposing or for a handle this device
    /// does not have (callers report ERROR_INVALID_HANDLE).
    fn with_interface<R>(&self, iface: isize, call: impl FnOnce(WINUSB_INTERFACE_HANDLE) -> R) -> Option<R> {
        let interfaces = self.interfaces.read().unwrap_or_else(|e| e.into_inner());
        (!self.disposing.load(Ordering::SeqCst) && iface != 0 && interfaces.contains(&iface)).then(|| call(handle(iface)))
    }

    /// Maps the pipes of every interface's current alternate setting to that interface.
    pub fn map_pipes(&self) {
        let interfaces = self.interfaces.read().unwrap_or_else(|e| e.into_inner());
        if self.disposing.load(Ordering::SeqCst) {
            return;
        }
        let mut map = HashMap::new();
        for &h in interfaces.iter() {
            let Some(alt) = current_alternate_setting(h) else { continue };
            let Some(desc) = query_interface_settings(h, alt) else { continue };
            for p in 0..desc.bNumEndpoints {
                if let Some(info) = query_pipe(h, alt, p) {
                    map.insert(info.PipeId, h);
                }
            }
        }
        // Still under the interfaces' lock: a dispose meanwhile would leave freed handles in the map.
        *self.pipes.write().unwrap_or_else(|e| e.into_inner()) = map;
    }

    /// The isochronous IN and OUT pipes of the interface's current alternate setting (0 when it has none).
    pub fn iso_pipes(&self, interface_index: usize) -> (u8, u8) {
        let mut input = 0u8;
        let mut output = 0u8;
        let interfaces = self.interfaces.read().unwrap_or_else(|e| e.into_inner());
        if self.disposing.load(Ordering::SeqCst) {
            return (0, 0);
        }
        let Some(h) = interfaces.get(interface_index).copied() else { return (0, 0) };
        let Some(alt) = current_alternate_setting(h) else { return (0, 0) };
        let Some(desc) = query_interface_settings(h, alt) else { return (0, 0) };
        for p in 0..desc.bNumEndpoints {
            // WINUSB_PIPE_INFORMATION: PipeType u32 (1 = isochronous), PipeId u8.
            if let Some(info) = query_pipe(h, alt, p)
                && info.PipeType.0 == 1
            {
                if info.PipeId & 0x80 != 0 {
                    input = info.PipeId;
                } else {
                    output = info.PipeId;
                }
            }
        }
        (input, output)
    }

    /// Maximum bytes per interval of `pipe` in the interface's current alternate setting, 0 if none.
    pub fn max_bytes_per_interval(&self, iface: isize, pipe: u8) -> i32 {
        self.with_interface(iface, |_| {
            let Some(alt) = current_alternate_setting(iface) else { return 0 };
            let Some(desc) = query_interface_settings(iface, alt) else { return 0 };
            for p in 0..desc.bNumEndpoints {
                if let Some(info) = query_pipe(iface, alt, p)
                    && info.PipeId == pipe
                {
                    // WINUSB_PIPE_INFORMATION: PipeType u32, PipeId u8, MaximumPacketSize u16 at offset 6, Interval u8.
                    return info.MaximumPacketSize as i32;
                }
            }
            0
        })
        .unwrap_or(0)
    }

    /// Sends a control request; one for an interface goes through that interface's handle, as WinUSB puts the handle's
    /// interface number (the device's own) into wIndex. Returns (Win32 error, bytes transferred).
    pub fn control(&self, setup: u64, buffer: &mut [u8]) -> (u32, u32) {
        let target = (setup >> 32) as u8;
        let iface = {
            let interfaces = self.interfaces.read().unwrap_or_else(|e| e.into_inner());
            if setup & 0x1F == 1 && (target as usize) < interfaces.len() {
                interfaces[target as usize]
            } else {
                interfaces.first().copied().unwrap_or(0)
            }
        };
        let packet = WINUSB_SETUP_PACKET {
            RequestType: setup as u8,
            Request: (setup >> 8) as u8,
            Value: (setup >> 16) as u16,
            Index: (setup >> 32) as u16,
            Length: (setup >> 48) as u16,
        };
        let mut got = 0u32;
        let buffer = if buffer.is_empty() { None } else { Some(buffer) };
        let result = self.with_interface(iface, |h| unsafe { WinUsb_ControlTransfer(h, packet, buffer, Some(&mut got), None) });
        transfer_result(result, got)
    }

    /// Returns (Win32 error, bytes read).
    pub fn read(&self, iface: isize, pipe: u8, buffer: &mut [u8]) -> (u32, u32) {
        let mut got = 0u32;
        let buffer = if buffer.is_empty() { None } else { Some(buffer) };
        let result = self.with_interface(iface, |h| unsafe { WinUsb_ReadPipe(h, pipe, buffer, Some(&mut got), None) });
        transfer_result(result, got)
    }

    /// Returns (Win32 error, bytes written).
    pub fn write(&self, iface: isize, pipe: u8, data: &[u8]) -> (u32, u32) {
        let mut got = 0u32;
        let result = self.with_interface(iface, |h| unsafe { WinUsb_WritePipe(h, pipe, data, Some(&mut got), None) });
        transfer_result(result, got)
    }

    /// USB/IP speed of the device (1 low, 2 full, 3 high), as WinUSB reports it; full speed if unknown.
    pub fn speed(&self) -> u32 {
        let mut speed = 0u8;
        let mut length = 1u32;
        let ok = self.with_interface(self.first_interface(), |h| unsafe {
            WinUsb_QueryDeviceInformation(h, 1 /* DEVICE_SPEED */, &mut length, &mut speed as *mut u8 as *mut c_void)
        });
        if matches!(ok, Some(Ok(()))) && (1..=3).contains(&speed) { speed as u32 } else { 2 }
    }

    pub fn abort(&self, iface: isize, pipe: u8) {
        let _ = self.with_interface(iface, |h| unsafe { WinUsb_AbortPipe(h, pipe) });
    }

    pub fn reset(&self, iface: isize, pipe: u8) {
        let _ = self.with_interface(iface, |h| unsafe { WinUsb_ResetPipe(h, pipe) });
    }

    /// Returns the Win32 error, 87 (ERROR_INVALID_PARAMETER) for an interface the device does not have.
    pub fn set_alternate(&self, interface_index: usize, alt: u8) -> u32 {
        let Some(h) = self.interfaces().get(interface_index).copied() else { return 87 };
        match self.with_interface(h, |h| unsafe { WinUsb_SetCurrentAlternateSetting(h, alt) }) {
            None => return ERROR_INVALID_HANDLE,
            Some(Err(e)) => return error_code(&e),
            Some(Ok(())) => {}
        }
        self.map_pipes();
        0
    }

    // CancelIoEx on the device file, kept open meanwhile; `overlapped` 0 = all of the file's I/O.
    fn cancel_io(&self, overlapped: isize) {
        let file = self.file.read().unwrap_or_else(|e| e.into_inner());
        if *file != 0 {
            let ov = (overlapped != 0).then_some(overlapped as *const OVERLAPPED);
            let _ = unsafe { CancelIoEx(HANDLE(*file as *mut c_void), ov) };
        }
    }

    /// Frees the WinUSB interfaces and closes the device file; runs once (also on drop). Waits until no WinUSB call
    /// runs, cancelling the device's I/O meanwhile (a read can wait for data forever); later calls fail.
    pub fn dispose(&self) {
        self.disposing.store(true, Ordering::SeqCst);
        {
            let mut interfaces = loop {
                self.cancel_io(0);
                match self.interfaces.try_write() {
                    Ok(interfaces) => break interfaces,
                    Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                    Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
                }
            };
            for &h in interfaces.iter().rev() {
                let _ = unsafe { WinUsb_Free(handle(h)) };
            }
            interfaces.clear();
            self.pipes.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        let mut file = self.file.write().unwrap_or_else(|e| e.into_inner());
        if *file != 0 {
            let _ = unsafe { CloseHandle(HANDLE(*file as *mut c_void)) };
            *file = 0;
        }
    }
}

impl Drop for WinUsbDevice {
    fn drop(&mut self) {
        self.dispose();
    }
}

// The configuration descriptor `c` (at least its 9-byte header) with only the interfaces in `real_interfaces`, renumbered
// by their position there.
fn function_config(c: &[u8], real_interfaces: &[u8]) -> Vec<u8> {
    let mut o: Vec<u8> = c[..9].to_vec();
    // usbccgp leaves the interface association out of a function's configuration: one of several interfaces gets a
    // Bluetooth one back, so Windows enumerates it as composite with function MI_00 (as MediaTek's INF expects),
    // and a renumbered one (Apple's MI_02) gets Windows' own driver.
    if real_interfaces.len() > 1 {
        o.extend_from_slice(&[8, 0x0B, 0, real_interfaces.len() as u8, 0xE0, 0x01, 0x01, 0]);
    }
    let mut current: i32 = -1;
    let mut at = c[0] as usize;
    while at + 2 <= c.len() {
        let (here, len) = (at, c[at] as usize);
        // A descriptor shorter than its header or past the device's bytes ends the walk, as does an interface
        // descriptor without its fields.
        if len < 2 || here + len > c.len() || (c[here + 1] == 0x04 && len < 9) {
            break;
        }
        at += len;
        let kind = c[here + 1];
        if kind == 0x0B {
            continue;
        }
        if kind == 0x04 {
            current = real_interfaces.iter().position(|&r| r == c[here + 2]).map_or(-1, |p| p as i32);
        }
        if current < 0 {
            continue;
        }
        let mut d = c[here..here + len].to_vec();
        if kind == 0x04 {
            d[2] = current as u8;
        }
        o.extend_from_slice(&d);
    }
    let total = o.len() as u16;
    o[2..4].copy_from_slice(&total.to_le_bytes());
    o[4] = real_interfaces.len() as u8;
    o[7] &= !0x20; // no remote wakeup over USB/IP
    o
}

/// Completion callback of an isochronous URB: the URB, its USB/IP status, and its result (None on failure and for the
/// service's own OUT URBs).
pub type IsoDone = Arc<dyn Fn(Arc<Urb>, i32, Option<IsoResult>) + Send + Sync>;

const SLOTS: usize = 64;
const SLOT_SIZE: usize = 4096;
const MAX_PACKETS: usize = 256;
// A first start frame further than this from the system time means frame numbers are not milliseconds since
// boot (another usbip-win2 version): OUT URBs then complete back to back instead.
const TIME_FRAME_TOLERANCE_MS: i64 = 1000;

struct Pending {
    urb: Arc<Urb>,
    slot: usize,
    end: i64,
}

// The next slot and which slots WinUSB still uses (taken on submit, released by the completer), whether Windows' start
// frames are milliseconds since boot (None until the first OUT URB), and the frame after the last OUT URB.
struct SubmitState {
    next: usize,
    busy: [bool; SLOTS],
    time_frames: Option<bool>,
    next_frame: i64,
}

impl SubmitState {
    fn new() -> Self {
        SubmitState { next: 0, busy: [false; SLOTS], time_frames: None, next_frame: 0 }
    }

    // The next slot in ring order, or None while it is still in flight (slots complete in order).
    fn take_slot(&mut self) -> Option<usize> {
        let slot = self.next;
        if self.busy[slot] {
            return None;
        }
        self.busy[slot] = true;
        self.next = (slot + 1) % SLOTS;
        Some(slot)
    }
}

/// One isochronous pipe (Bluetooth SCO for Hands-Free). URBs go to WinUSB at once, so several are in flight as on a real
/// host controller, and one thread completes them in order. OUT URBs complete once the frames Windows scheduled them
/// for have passed, as from a host controller: Windows paces call audio by those completions. Must be closed before the
/// alternate setting changes.
pub struct IsoPipe {
    device: Arc<WinUsbDevice>,
    interface: isize,
    pipe: u8,
    bytes_per_interval: i32,
    // Native memory WinUSB writes into: the slot buffer, the packet descriptors, one OVERLAPPED per slot.
    buffer: usize,
    descriptors: usize,
    registration: usize,
    overlapped: [usize; SLOTS],
    freed: AtomicBool,
    sender: Mutex<Option<mpsc::SyncSender<Pending>>>,
    done: IsoDone,
    completer: Mutex<Option<thread::JoinHandle<()>>>,
    completer_ended: (Mutex<bool>, Condvar),
    continuous_out: bool,
    state: Mutex<SubmitState>,
    slot_freed: Condvar,
    urbs: AtomicI64,
    failed: AtomicI64,
    streaming: AtomicBool,
    closing: AtomicBool,
}

impl IsoPipe {
    /// `continuous_out`: OUT writes join the previous one (data in every frame) instead of each starting anew.
    /// Err is InvalidOperation when the pipe has no bandwidth in the current alternate setting, else the Win32 error.
    pub fn new(
        device: Arc<WinUsbDevice>,
        iface: isize,
        pipe: u8,
        done: IsoDone,
        continuous_out: bool,
    ) -> Result<Arc<IsoPipe>, DeviceError> {
        let bytes_per_interval = device.max_bytes_per_interval(iface, pipe);
        if bytes_per_interval == 0 {
            return Err(DeviceError::InvalidOperation(format!(
                "pipe 0x{pipe:02X} has no bandwidth in the current alternate setting"
            )));
        }
        let buffer = Box::into_raw(vec![0u8; SLOTS * SLOT_SIZE].into_boxed_slice()) as *mut u8 as usize;
        let descriptors =
            Box::into_raw(vec![USBD_ISO_PACKET_DESCRIPTOR::default(); SLOTS * MAX_PACKETS].into_boxed_slice())
                as *mut USBD_ISO_PACKET_DESCRIPTOR as usize;
        let mut overlapped = [0usize; SLOTS];
        for ov in overlapped.iter_mut() {
            // OVERLAPPED with a manual-reset event.
            let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap_or_default();
            *ov = Box::into_raw(Box::new(OVERLAPPED { hEvent: event, ..Default::default() })) as usize;
        }
        let (sender, receiver) = mpsc::sync_channel::<Pending>(SLOTS - 1);
        let mut ip = IsoPipe {
            device,
            interface: iface,
            pipe,
            bytes_per_interval,
            buffer,
            descriptors,
            registration: 0,
            overlapped,
            freed: AtomicBool::new(false),
            sender: Mutex::new(Some(sender)),
            done,
            completer: Mutex::new(None),
            completer_ended: (Mutex::new(false), Condvar::new()),
            continuous_out,
            state: Mutex::new(SubmitState::new()),
            slot_freed: Condvar::new(),
            urbs: AtomicI64::new(0),
            failed: AtomicI64::new(0),
            streaming: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        };
        let mut registration: *mut c_void = std::ptr::null_mut();
        let slots = unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, SLOTS * SLOT_SIZE) };
        let registered = ip.device.with_interface(iface, |h| unsafe { WinUsb_RegisterIsochBuffer(h, pipe, slots, &mut registration) });
        if let (error, _) = transfer_result(registered, 0)
            && error != 0
        {
            ip.free();
            return Err(DeviceError::Win32(error));
        }
        ip.registration = registration as usize;
        log::info("usb", format!("iso pipe 0x{pipe:02X} open, {bytes_per_interval} bytes per interval"));
        let ip = Arc::new(ip);
        let worker = ip.clone();
        let spawned = thread::Builder::new().name(format!("iso {pipe:02X}")).spawn(move || {
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            worker.complete(receiver);
            *lock(&worker.completer_ended.0) = true;
            worker.completer_ended.1.notify_all();
        });
        match spawned {
            Ok(t) => *lock(&ip.completer) = Some(t),
            Err(e) => {
                // No completer: nothing can be in flight yet, so the registration and memory go now.
                ip.unregister();
                ip.free();
                return Err(DeviceError::InvalidOperation(format!("iso pipe 0x{pipe:02X} thread not started: {e}")));
            }
        }
        Ok(ip)
    }

    pub fn interface(&self) -> isize {
        self.interface
    }

    /// Called under RadioLink's iso lock (Windows' URBs and the service's own silence).
    pub fn submit(&self, u: Arc<Urb>) {
        let length = if u.is_in { u.packets.wrapping_mul(self.bytes_per_interval) } else { u.data.len() as i32 };
        if length > SLOT_SIZE as i32 || u.packets > MAX_PACKETS as i32 {
            log::warn("usb", format!("iso 0x{:02X} URB too large ({length} bytes, {} packets)", self.pipe, u.packets));
            (self.done)(u, usb_ip::EOVERFLOW, None);
            return;
        }
        // A slot WinUSB still writes into is never reused: wait for its completion (the completer never takes the iso
        // lock this runs under before releasing it).
        let mut st = lock(&self.state);
        let deadline = Instant::now() + Duration::from_secs(1);
        let slot = loop {
            if let Some(slot) = st.take_slot() {
                break Some(slot);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if self.closing.load(Ordering::SeqCst) || left.is_zero() {
                break None;
            }
            st = self.slot_freed.wait_timeout(st, left.min(Duration::from_millis(50))).unwrap_or_else(|e| e.into_inner()).0;
        };
        let Some(slot) = slot else {
            drop(st);
            log::warn("usb", format!("iso 0x{:02X}: no free slot", self.pipe));
            (self.done)(u, usb_ip::ECONNRESET, None);
            return;
        };
        let ov = self.overlapped[slot];
        unsafe {
            let o = ov as *mut OVERLAPPED;
            let _ = ResetEvent((*o).hEvent);
            (*o).Internal = 0;
            (*o).InternalHigh = 0;
        }
        u.overlapped.store(ov as isize, Ordering::SeqCst);
        let offset = (slot * SLOT_SIZE) as u32;
        let mut end = 0i64;
        if !u.is_in {
            unsafe {
                std::ptr::copy_nonoverlapping(u.data.as_ptr(), (self.buffer + offset as usize) as *mut u8, length as usize);
            }
        }
        // The service's own silence completes towards nobody, so it never waits for a frame.
        if !u.is_in && !u.internal {
            end = self.frame_for(&mut st, u.start_frame, Self::now_frame()) + u.packets as i64;
            st.next_frame = end;
        }
        drop(st);
        // Sparse OUT data (one SCO packet every few frames) starts each write at the next possible frame; IN and
        // continuous OUT join the previous transfer.
        let continue_stream = (u.is_in || self.continuous_out) && self.streaming.load(Ordering::SeqCst);
        let mut error = self.start(&u, slot, offset, length as u32, continue_stream);
        if error != 0 && continue_stream {
            // The stream ran dry (a gap): restart it at the next possible frame.
            error = self.start(&u, slot, offset, length as u32, false);
        }
        if error != 0 {
            log::warn("usb", format!("iso 0x{:02X} submit failed, Win32 error {error}", self.pipe));
            self.streaming.store(false, Ordering::SeqCst);
            self.release_slot(slot);
            (self.done)(u, usb_ip::EPROTO, None);
            return;
        }
        self.streaming.store(true, Ordering::SeqCst);
        u.running.store(true, Ordering::SeqCst);
        let sender = lock(&self.sender).clone();
        let sent = sender.is_some_and(|s| s.send(Pending { urb: u.clone(), slot, end }).is_ok());
        if !sent {
            // Submitted after close; the pipe is aborted, so it ends as such. The slot stays taken: WinUSB may still
            // write into it, and nothing reuses a closed pipe.
            u.running.store(false, Ordering::SeqCst);
            (self.done)(u, usb_ip::ECONNRESET, None);
        }
    }

    fn release_slot(&self, slot: usize) {
        lock(&self.state).busy[slot] = false;
        self.slot_freed.notify_all();
    }

    // The frame an OUT URB runs in: the one Windows asked for while frame numbers are milliseconds since boot, else
    // right after the previous URB, as a host controller places an ASAP transfer; never before now.
    fn frame_for(&self, st: &mut SubmitState, asked: u32, now: i64) -> i64 {
        // Frame numbers are 32-bit: take the one nearest to now.
        let nearest = now + asked.wrapping_sub(now as u32) as i32 as i64;
        if st.time_frames.is_none() && asked != 0 {
            let time_frames = (nearest - now).abs() <= TIME_FRAME_TOLERANCE_MS;
            st.time_frames = Some(time_frames);
            if !time_frames {
                log::warn(
                    "usb",
                    format!(
                        "iso pipe 0x{:02X}: start frame {asked} is not system time ({now} ms): URBs complete back to back",
                        self.pipe
                    ),
                );
            }
        }
        if st.time_frames == Some(true) && asked != 0 { nearest } else { st.next_frame.max(now + 1) }
    }

    /// The current USB frame number as usbip-win2 0.9.8.1 numbers frames: KeQueryInterruptTime() / 10000, ms since boot.
    pub fn now_frame() -> i64 {
        (unsafe { QueryInterruptTimePrecise() } / 10_000) as i64
    }

    // Cut short while closing.
    fn wait_for_frame(&self, frame: i64) {
        while !self.closing.load(Ordering::SeqCst) {
            let ms = frame - Self::now_frame();
            if ms <= 0 {
                return;
            }
            sleep_precise(Duration::from_millis(ms.min(50) as u64));
        }
    }

    pub fn cancel(&self, u: &Urb) {
        let ov = u.overlapped.load(Ordering::SeqCst);
        if u.running.load(Ordering::SeqCst) && ov != 0 {
            self.device.cancel_io(ov);
        }
    }

    /// Aborts what is in flight, waits for the completions, then releases the buffer registration.
    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.device.abort(self.interface, self.pipe);
        lock(&self.sender).take();
        let (ended, signal) = &self.completer_ended;
        let finished = *signal
            .wait_timeout_while(lock(ended), Duration::from_millis(2000), |ended| !*ended)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if finished {
            if let Some(t) = lock(&self.completer).take() {
                let _ = t.join();
            }
            if !self.freed.load(Ordering::SeqCst) {
                self.unregister();
                self.free();
            }
        }
        // Else the memory stays allocated: WinUSB may still write into it.
        log::info(
            "usb",
            format!(
                "iso pipe 0x{:02X} closed: {} URBs ok, {} failed",
                self.pipe,
                self.urbs.load(Ordering::SeqCst),
                self.failed.load(Ordering::SeqCst)
            ),
        );
    }

    // The registration belongs to the interface handle: released only while that is not freed.
    fn unregister(&self) {
        let _ = self.device.with_interface(self.interface, |_| unsafe {
            WinUsb_UnregisterIsochBuffer(self.registration as *const c_void)
        });
    }

    fn start(&self, u: &Urb, slot: usize, offset: u32, length: u32, continue_stream: bool) -> u32 {
        let ov = Some(u.overlapped.load(Ordering::SeqCst) as *const OVERLAPPED);
        let registration = self.registration as *const c_void;
        let result = self.device.with_interface(self.interface, |_| {
            if u.is_in {
                let descriptors = unsafe {
                    std::slice::from_raw_parts_mut(
                        (self.descriptors as *mut USBD_ISO_PACKET_DESCRIPTOR).add(slot * MAX_PACKETS),
                        u.packets as usize,
                    )
                };
                unsafe { WinUsb_ReadIsochPipeAsap(registration, offset, length, continue_stream, descriptors, ov) }
            } else {
                unsafe { WinUsb_WriteIsochPipeAsap(registration, offset, length, continue_stream, ov) }
            }
        });
        let (error, _) = transfer_result(result, 0);
        if error == 997 /* ERROR_IO_PENDING */ { 0 } else { error }
    }

    /// Result of an isochronous OUT transfer with every packet counted as sent.
    pub fn out_result(u: &Urb) -> IsoResult {
        let n = u.packets.max(0) as usize;
        let d = u.iso_descriptors.as_deref().unwrap_or(&[]);
        let actual = (0..n)
            .map(|i| u32::from_be_bytes(d[16 * i + 4..16 * i + 8].try_into().unwrap()) as i32)
            .collect();
        IsoResult { data: Vec::new(), offsets: vec![0; n], actual, status: vec![0; n] }
    }

    fn complete(&self, pending: mpsc::Receiver<Pending>) {
        for Pending { urb: u, slot, end } in pending {
            let mut got = 0u32;
            let ov = u.overlapped.load(Ordering::SeqCst) as *const OVERLAPPED;
            let result =
                self.device.with_interface(self.interface, |h| unsafe { WinUsb_GetOverlappedResult(h, ov, &mut got, true) });
            let (error, _) = transfer_result(result, 0);
            u.running.store(false, Ordering::SeqCst);
            if error != 0 {
                if error != WinUsbDevice::ERROR_ABORTED && self.failed.fetch_add(1, Ordering::SeqCst) < 3 {
                    // WinUSB reports one error for the transfer; an IN transfer's packets carry the USBD status of
                    // what went wrong on the bus.
                    let packet = if u.is_in && u.packets > 0 {
                        let first = unsafe {
                            &*(self.descriptors as *const USBD_ISO_PACKET_DESCRIPTOR).add(slot * MAX_PACKETS)
                        };
                        format!(" ({} packets, first packet status 0x{:08X})", u.packets, first.Status as u32)
                    } else {
                        String::new()
                    };
                    log::warn("usb", format!("iso 0x{:02X} transfer failed, Win32 error {error}{packet}", self.pipe));
                }
                self.streaming.store(false, Ordering::SeqCst);
                self.release_slot(slot);
                let status = if error == WinUsbDevice::ERROR_ABORTED { usb_ip::ECONNRESET } else { usb_ip::EPROTO };
                (self.done)(u, status, None);
                continue;
            }
            self.urbs.fetch_add(1, Ordering::SeqCst);
            if !u.is_in {
                self.release_slot(slot);
                self.wait_for_frame(end);
                let result = if u.internal { None } else { Some(Self::out_result(&u)) };
                (self.done)(u, 0, result);
                continue;
            }
            let n = u.packets as usize;
            let mut data = vec![0u8; n * self.bytes_per_interval as usize];
            unsafe {
                std::ptr::copy_nonoverlapping((self.buffer + slot * SLOT_SIZE) as *const u8, data.as_mut_ptr(), data.len());
            }
            // USBD_ISO_PACKET_DESCRIPTOR: Offset u32, Length u32, Status i32.
            let d = unsafe {
                std::slice::from_raw_parts((self.descriptors as *const USBD_ISO_PACKET_DESCRIPTOR).add(slot * MAX_PACKETS), n)
            };
            let offsets = d.iter().map(|p| p.Offset as i32).collect();
            let actual = d.iter().map(|p| p.Length as i32).collect();
            let status = d.iter().map(|p| p.Status).collect();
            self.release_slot(slot);
            (self.done)(u, 0, Some(IsoResult { data, offsets, actual, status }));
        }
    }

    fn free(&self) {
        if self.freed.swap(true, Ordering::SeqCst) {
            return;
        }
        for &ov in &self.overlapped {
            if ov != 0 {
                unsafe {
                    let o = Box::from_raw(ov as *mut OVERLAPPED);
                    let _ = CloseHandle(o.hEvent);
                }
            }
        }
        unsafe {
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.buffer as *mut u8, SLOTS * SLOT_SIZE)));
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                self.descriptors as *mut USBD_ISO_PACKET_DESCRIPTOR,
                SLOTS * MAX_PACKETS,
            )));
        }
    }
}

/// Sleeps with about 1 ms precision for the call audio and mic pacing, without raising the system-wide timer
/// resolution (which costs battery while idle): a high-resolution waitable timer per thread.
pub fn sleep_precise(d: Duration) {
    thread_local! {
        static TIMER: PreciseTimer = PreciseTimer::new();
    }
    TIMER.with(|t| t.sleep(d));
}

struct PreciseTimer(HANDLE);

impl PreciseTimer {
    fn new() -> Self {
        let timer = unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
        };
        Self(timer.unwrap_or_else(|e| {
            log::warn("usb", format!("high-resolution timer not available ({e}): pacing at the system timer resolution"));
            HANDLE::default()
        }))
    }

    fn sleep(&self, d: Duration) {
        // Relative due time in 100 ns units.
        let due = -((d.as_nanos() / 100).min(i64::MAX as u128) as i64);
        if self.0.is_invalid() || unsafe { SetWaitableTimer(self.0, &due, 0, None, None, false) }.is_err() {
            thread::sleep(d);
            return;
        }
        unsafe { WaitForSingleObject(self.0, INFINITE) };
    }
}

impl Drop for PreciseTimer {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precise_sleep_is_close_to_a_millisecond() {
        sleep_precise(Duration::from_millis(1));
        let start = Instant::now();
        for _ in 0..20 {
            sleep_precise(Duration::from_millis(1));
        }
        // At the default 15.6 ms resolution 20 sleeps would take about 300 ms.
        assert!(start.elapsed() < Duration::from_millis(150), "{:?}", start.elapsed());
    }

    const HEADER: [u8; 9] = [9, 0x02, 0, 0, 3, 1, 0, 0xA0, 50];

    #[test]
    fn iso_slots_in_flight_are_never_reused() {
        let mut st = SubmitState::new();
        for i in 0..SLOTS {
            assert_eq!(st.take_slot(), Some(i));
        }
        assert_eq!(st.take_slot(), None);
        st.busy[1] = false;
        // Slot 0 is next in ring order and still in flight.
        assert_eq!(st.take_slot(), None);
        st.busy[0] = false;
        assert_eq!(st.take_slot(), Some(0));
        assert_eq!(st.take_slot(), Some(1));
        assert_eq!(st.take_slot(), None);
    }

    #[test]
    fn function_config_keeps_and_renumbers_its_interfaces() {
        let config = [
            &HEADER[..],
            &[9, 0x04, 0, 0, 1, 0x03, 0, 0, 0], // interface 0 (not ours)
            &[7, 0x05, 0x81, 3, 8, 0, 1],
            &[9, 0x04, 2, 0, 1, 0xE0, 1, 1, 0], // interface 2 -> 0
            &[7, 0x05, 0x82, 3, 16, 0, 1],
        ]
        .concat();
        let o = function_config(&config, &[2]);
        assert_eq!(o, [&[9, 0x02, 25, 0, 1, 1, 0, 0x80, 50][..], &[9, 0x04, 0, 0, 1, 0xE0, 1, 1, 0], &[7, 0x05, 0x82, 3, 16, 0, 1]].concat());
    }

    #[test]
    fn truncated_descriptors_end_the_walk() {
        // A 2-byte interface descriptor whose next byte reads as interface 2, one running past the returned bytes, and
        // a zero length.
        for tail in [&[2u8, 0x04, 2, 0x05][..], &[9, 0x04, 2, 0], &[0, 0x04, 2]] {
            let config = [&HEADER[..], &[9, 0x04, 2, 0, 1, 0xE0, 1, 1, 0], tail].concat();
            let o = function_config(&config, &[2]);
            assert_eq!(&o[9..], &[9, 0x04, 0, 0, 1, 0xE0, 1, 1, 0]);
        }
    }
}
