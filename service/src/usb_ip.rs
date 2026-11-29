//! USB/IP wire format (big-endian, 48-byte URB headers) shared by the radio and the mic, and the USB/IP server that
//! usbip-win2 imports them from.
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_CONNECTIONS},
    System::{
        SystemInformation::GetSystemDirectoryW,
        Threading::{CREATE_NO_WINDOW, WaitForSingleObject},
    },
};

use crate::{log, urb::IsoResult};

pub const CMD_SUBMIT: u32 = 1;
pub const CMD_UNLINK: u32 = 2;
pub const RET_SUBMIT: u32 = 3;
pub const RET_UNLINK: u32 = 4;
pub const NO_ISO: u32 = 0xFFFFFFFF;
pub const ECONNRESET: i32 = -104;
pub const EPIPE: i32 = -32;
pub const EPROTO: i32 = -71;
pub const EOVERFLOW: i32 = -75;
pub const EXDEV: i32 = -18;
pub const ETIMEDOUT: i32 = -110;

pub fn u32(b: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(b[offset..offset + 4].try_into().unwrap())
}

pub fn p32(b: &mut [u8], offset: usize, value: u32) {
    b[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn pi32(b: &mut [u8], offset: usize, value: i32) {
    b[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// USB string descriptor 0: the supported languages, English (US) only.
pub const ENGLISH_LANGUAGES: [u8; 4] = [4, 0x03, 0x09, 0x04];

/// A USB string descriptor (UTF-16LE), cut at 126 UTF-16 units so its one-byte length holds it; never inside a
/// character.
pub fn string_descriptor(s: &str) -> Vec<u8> {
    let mut d = vec![0u8, 0x03];
    let mut units = [0u16; 2];
    for c in s.chars() {
        let encoded = c.encode_utf16(&mut units);
        if d.len() + 2 * encoded.len() > 2 + 2 * 126 {
            break;
        }
        for unit in encoded.iter() {
            d.extend_from_slice(&unit.to_le_bytes());
        }
    }
    d[0] = d.len() as u8;
    d
}

/// Bounds of a CMD_SUBMIT, checked before anything is allocated: usbip's own iso packet limit, and a transfer length
/// far above what Windows' Bluetooth and audio drivers ask for.
pub const MAX_ISO_PACKETS: u32 = 1024;
pub const MAX_TRANSFER: u32 = 1 << 20;

/// Whether a CMD_SUBMIT's transfer length and iso packet count are within bounds.
pub fn submit_size_ok(length: u32, packets: u32) -> bool {
    length <= MAX_TRANSFER && (packets == NO_ISO || packets <= MAX_ISO_PACKETS)
}

/// Whether the iso packet descriptors (16 bytes each) lie within the transfer and their lengths add up to at most it.
pub fn iso_descriptors_ok(descriptors: &[u8], length: u32) -> bool {
    let mut total = 0u64;
    descriptors.chunks_exact(16).all(|d| {
        let (offset, packet) = (u32(d, 0) as u64, u32(d, 4) as u64);
        total += packet;
        offset + packet <= length as u64 && total <= length as u64
    })
}

/// Win32 error of a WinUSB transfer -> Linux errno for RET_SUBMIT.
pub fn errno(win32: u32) -> i32 {
    match win32 {
        995 => ECONNRESET,
        31 => EPIPE,
        121 => ETIMEDOUT,
        _ => EPROTO,
    }
}

/// ASCII bytes: chars outside ASCII become '?'.
fn ascii(s: &str) -> Vec<u8> {
    s.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect()
}

/// usbip_usb_device (312 bytes) for an import reply.
pub fn device_info(bus_id: &str, device: &[u8], config: &[u8], speed: u32) -> Vec<u8> {
    let mut b = vec![0u8; 312];
    let path = ascii(&format!("/sys/devices/platform/near/{bus_id}"));
    b[..path.len()].copy_from_slice(&path);
    let bus = ascii(bus_id);
    b[256..256 + bus.len()].copy_from_slice(&bus);
    p32(&mut b, 288, 1);
    p32(&mut b, 292, 1);
    p32(&mut b, 296, speed);
    b[300] = device[9];
    b[301] = device[8];
    b[302] = device[11];
    b[303] = device[10];
    b[304] = device[13];
    b[305] = device[12];
    b[306] = device[4];
    b[307] = device[5];
    b[308] = device[6];
    b[309] = config[5];
    b[310] = device[17];
    b[311] = config[4];
    b
}

/// RET_SUBMIT for a non-isochronous URB.
pub fn ret(seq: u32, status: i32, actual: u32, data: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 48 + data.len()];
    p32(&mut b, 0, RET_SUBMIT);
    p32(&mut b, 4, seq);
    pi32(&mut b, 20, status);
    p32(&mut b, 24, actual);
    p32(&mut b, 32, NO_ISO);
    b[48..].copy_from_slice(data);
    b
}

pub fn ret_unlink_frame(seq: u32, status: i32) -> Vec<u8> {
    let mut b = vec![0u8; 48];
    p32(&mut b, 0, RET_UNLINK);
    p32(&mut b, 4, seq);
    pi32(&mut b, 20, status);
    b
}

/// RET_SUBMIT for an isochronous URB as usbip-win2 expects it: IN data packed back to back, descriptors keep the
/// CMD_SUBMIT offsets and lengths, error_count = packets with nonzero status (all of them fails the whole URB).
/// IN packets that carry data (or failed) go to the first descriptors, in order: usbip-win2 receives the packed data at
/// the buffer's start and moves each packet to its offset, so a packet reported further back leaves a copy at the
/// start that Windows' Bluetooth driver reads as one more SCO packet (every call audio frame twice: slow motion).
pub fn ret_iso(
    seq: u32,
    status: i32,
    start_frame: u32,
    cmd_descriptors: &[u8],
    packets: i32,
    is_in: bool,
    result: Option<&IsoResult>,
) -> Vec<u8> {
    let count = packets.max(0) as usize;
    let mut payload = Vec::new();
    let mut descriptors = vec![0u8; 16 * count];
    let mut total: u32 = 0;
    let mut errors: u32 = 0;
    let mut next = 0usize;
    for i in 0..count {
        let offset = u32(cmd_descriptors, 16 * i);
        let length = u32(cmd_descriptors, (16 * i) + 4);
        let mut actual: u32 = 0;
        let mut packet_status = EXDEV;
        match result {
            Some(r) if is_in => {
                // Descriptor i takes the next packet that has data or failed; the rest stay empty and successful.
                packet_status = 0;
                while next < count && r.actual[next] <= 0 && r.status[next] == 0 {
                    next += 1;
                }
                if next < count {
                    actual = r.actual[next].clamp(0, length as i32) as u32;
                    packet_status = if r.status[next] == 0 { 0 } else { EXDEV };
                    if actual > 0 {
                        let at = r.offsets[next] as usize;
                        payload.extend_from_slice(&r.data[at..at + actual as usize]);
                    }
                    next += 1;
                }
            }
            Some(o) => {
                actual = o.actual[i].clamp(0, length as i32) as u32;
                packet_status = if o.status[i] == 0 { 0 } else { EXDEV };
            }
            None => {}
        }
        if packet_status != 0 {
            errors += 1;
        }
        total = total.wrapping_add(actual);
        p32(&mut descriptors, 16 * i, offset);
        p32(&mut descriptors, (16 * i) + 4, length);
        p32(&mut descriptors, (16 * i) + 8, actual);
        pi32(&mut descriptors, (16 * i) + 12, packet_status);
    }
    let mut b = vec![0u8; 48 + payload.len() + descriptors.len()];
    p32(&mut b, 0, RET_SUBMIT);
    p32(&mut b, 4, seq);
    pi32(&mut b, 20, status);
    p32(&mut b, 24, total);
    p32(&mut b, 28, start_frame);
    p32(&mut b, 32, packets as u32);
    p32(&mut b, 36, errors);
    b[48..48 + payload.len()].copy_from_slice(&payload);
    b[48 + payload.len()..].copy_from_slice(&descriptors);
    b
}

const SHUTDOWN_TASK: &str = r"\USBip Detach All On Reboot Or Shutdown";
const SYSTEM_PROCESS: i32 = 4;

fn usbip_exe() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into()))
        .join("USBip")
        .join("usbip.exe")
}

/// Windows' system32 folder.
fn system_directory() -> PathBuf {
    let mut buffer = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if n == 0 || n > buffer.len() {
        return PathBuf::from(r"C:\Windows\system32");
    }
    PathBuf::from(String::from_utf16_lossy(&buffer[..n]))
}

// The outcome of an attach: set once, by the handshake or by the attach giving up.
enum Done {
    Pending,
    Set(Option<TcpStream>),
    Cancelled,
}

// An attach in progress; usbip_process is 0 until usbip.exe started (written under the armed map's lock).
struct Armed {
    info: Vec<u8>,
    done: Mutex<Done>,
    ready: Condvar,
    usbip_process: AtomicI32,
}

impl Armed {
    // Hands the client over; gives it back when the attach already ended.
    fn try_set_result(&self, client: TcpStream) -> Result<(), TcpStream> {
        let mut done = self.done.lock().unwrap();
        if !matches!(*done, Done::Pending) {
            return Err(client);
        }
        *done = Done::Set(Some(client));
        self.ready.notify_all();
        Ok(())
    }

    fn try_set_canceled(&self) {
        let mut done = self.done.lock().unwrap();
        if matches!(*done, Done::Pending) {
            *done = Done::Cancelled;
            self.ready.notify_all();
        }
    }
}

struct Shared {
    port: u16,
    armed: Mutex<HashMap<String, Arc<Armed>>>,
}

/// USB/IP server on 127.0.0.1 (random port) for usbip-win2's virtual host controller. An import is accepted only while
/// the service itself attaches that bus id; every other connection is refused.
pub struct UsbIpServer {
    shared: Arc<Shared>,
    listener: Mutex<Option<TcpListener>>,
    stop: Arc<AtomicBool>,
}

impl UsbIpServer {
    pub fn new() -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        log::info("usbip", format!("listening on 127.0.0.1:{port}"));
        let accepting = listener.try_clone()?;
        let shared = Arc::new(Shared { port, armed: Mutex::new(HashMap::new()) });
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (shared, stop) = (shared.clone(), stop.clone());
            thread::Builder::new().name("usbip accept".into()).spawn(move || accept_loop(accepting, shared, stop))?;
        }
        Ok(Arc::new(Self { shared, listener: Mutex::new(Some(listener)), stop }))
    }

    pub fn port(&self) -> i32 {
        self.shared.port as i32
    }

    pub fn client_installed() -> bool {
        usbip_exe().is_file()
    }

    /// Turns usbip-win2's shutdown task off or back on. Even if the restart is cancelled, it closes the connections but
    /// leaves the devices plugged in, and devices attached later stay dead. The service unplugs its own devices.
    pub fn set_shutdown_task(enabled: bool) {
        run(
            &system_directory().join("schtasks.exe"),
            &format!("{} usbip-win2's shutdown task", if enabled { "enable" } else { "disable" }),
            &["/Change", "/TN", SHUTDOWN_TASK, if enabled { "/ENABLE" } else { "/DISABLE" }],
        );
    }

    /// Unplugs the virtual device on usbip-win2's `port`; closing the connection alone makes usbip-win2 keep
    /// reconnecting it.
    pub fn detach(port: i32) {
        run(&usbip_exe(), &format!("detach port {port}"), &["detach", "-p", &port.to_string()]);
    }

    /// Cancels usbip-win2's reconnect attempts for `bus_id`: after an attach it retries lost connections on its own
    /// (from 30 s, up to 20 times; `--once` covers only the first attach), even for a device already gone.
    pub fn stop_reconnect(&self, bus_id: &str) {
        run(
            &usbip_exe(),
            &format!("stop reconnecting {bus_id}"),
            &["-t", &self.port().to_string(), "attach", "-r", "127.0.0.1", "-b", bus_id, "--stop"],
        );
    }

    /// Runs usbip-win2's attach for `bus_id`; returns the connection and usbip-win2 port once the import was answered
    /// with `device_info`. Fails on usbip.exe's failure, after 30 s (TimedOut) or once `cancel` is set (Interrupted).
    pub fn attach(&self, bus_id: &str, device_info: &[u8], cancel: &AtomicBool) -> io::Result<(TcpStream, i32)> {
        let armed = Arc::new(Armed {
            info: device_info.to_vec(),
            done: Mutex::new(Done::Pending),
            ready: Condvar::new(),
            usbip_process: AtomicI32::new(0),
        });
        self.shared.armed.lock().unwrap().insert(bus_id.to_string(), armed.clone());
        let result = self.attach_armed(bus_id, &armed, cancel);
        {
            let mut map = self.shared.armed.lock().unwrap();
            if map.get(bus_id).is_some_and(|entry| Arc::ptr_eq(entry, &armed)) {
                map.remove(bus_id);
            }
        }
        armed.try_set_canceled();
        result
    }

    fn attach_armed(&self, bus_id: &str, armed: &Armed, cancel: &AtomicBool) -> io::Result<(TcpStream, i32)> {
        let port = self.port().to_string();
        let mut p = Command::new(usbip_exe())
            .args(["-t", &port, "attach", "-r", "127.0.0.1", "-b", bus_id, "--once"])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| io::Error::other(format!("usbip.exe did not start: {e}")))?;
        {
            let _map = self.shared.armed.lock().unwrap();
            armed.usbip_process.store(p.id() as i32, Ordering::SeqCst);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let (output, errors) = read_outputs(&mut p);
        // Waits for usbip.exe up to 30 s: killed when cancelled or timed out.
        loop {
            if let Some(e) = cancelled(cancel, deadline) {
                let _ = p.kill();
                return Err(e);
            }
            let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
            if unsafe { WaitForSingleObject(HANDLE(p.as_raw_handle()), wait.as_millis() as u32) } == WAIT_OBJECT_0 {
                break;
            }
        }
        let code = p.wait()?.code().unwrap_or(-1);
        let text = format!("{}{}", join_output(output), join_output(errors)).trim().to_string();
        log::info("usbip", format!("attach {bus_id}: exit {code} {text}"));
        if code != 0 {
            if let Done::Set(client) = &mut *armed.done.lock().unwrap() {
                drop(client.take());
            }
            return Err(io::Error::other(format!("usbip attach {bus_id} failed ({code}): {text}")));
        }
        let client = wait_done(armed, cancel, deadline)?;
        // "successfully attached to port N"
        let port = text.rfind("port ").and_then(|at| parse_int(text[at + 5..].trim_end())).unwrap_or(0);
        Ok((client, port))
    }

    pub fn dispose(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if self.listener.lock().unwrap().take().is_some() {
            // The accept thread holds its own handle and blocks in accept: one connection wakes it to see the stop.
            let _ = TcpStream::connect_timeout(
                &SocketAddr::from((Ipv4Addr::LOCALHOST, self.shared.port)),
                Duration::from_secs(1),
            );
        }
    }
}

impl Drop for UsbIpServer {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn cancelled(cancel: &AtomicBool, deadline: Instant) -> Option<io::Error> {
    if cancel.load(Ordering::SeqCst) {
        Some(io::Error::new(io::ErrorKind::Interrupted, "the operation was canceled"))
    } else if Instant::now() >= deadline {
        Some(io::Error::new(io::ErrorKind::TimedOut, "the operation was canceled (timed out)"))
    } else {
        None
    }
}

// The client the handshake handed over, waited for until the deadline or a cancel.
fn wait_done(armed: &Armed, cancel: &AtomicBool, deadline: Instant) -> io::Result<TcpStream> {
    let mut done = armed.done.lock().unwrap();
    loop {
        if let Done::Set(client) = &mut *done {
            return client.take().ok_or_else(|| io::Error::other("the connection was already taken"));
        }
        if let Some(e) = cancelled(cancel, deadline) {
            return Err(e);
        }
        let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
        done = armed.ready.wait_timeout(done, wait).unwrap().0;
    }
}

type Output = Option<thread::JoinHandle<Vec<u8>>>;

// Both streams are read while the process runs, so a full pipe never blocks it.
fn read_outputs(p: &mut Child) -> (Output, Output) {
    fn reader(stream: Option<impl Read + Send + 'static>) -> Output {
        let mut stream = stream?;
        thread::Builder::new()
            .spawn(move || {
                let mut all = Vec::new();
                let _ = stream.read_to_end(&mut all);
                all
            })
            .ok()
    }
    (reader(p.stdout.take()), reader(p.stderr.take()))
}

fn join_output(output: Output) -> String {
    output.and_then(|t| t.join().ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

// A program that does not start is logged, not an error for the caller.
fn run(exe: &Path, what: &str, args: &[&str]) {
    let mut p = match Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(p) => p,
        Err(e) => {
            log::warn("usbip", format!("{what}: {} did not start: {e}", exe.display()));
            return;
        }
    };
    let (output, errors) = read_outputs(&mut p);
    if unsafe { WaitForSingleObject(HANDLE(p.as_raw_handle()), 15000) } != WAIT_OBJECT_0 {
        let _ = p.kill();
    }
    let code = match p.try_wait() {
        Ok(Some(status)) => status.code().unwrap_or(-1),
        _ => -1,
    };
    let text = format!("{}{}", join_output(output), join_output(errors));
    log::info("usbip", format!("{what}: exit {code} {}", text.trim()));
}

/// An integer with optional surrounding white space (tab to CR, space) and a leading sign.
fn parse_int(s: &str) -> Option<i32> {
    s.trim_matches(|c| matches!(c, '\t'..='\r' | ' ')).parse().ok()
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        let Ok((client, _)) = listener.accept() else { return };
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let shared = shared.clone();
        let _ = thread::Builder::new().name("usbip handshake".into()).spawn(move || handshake(&shared, client));
    }
}

// OP_REQ_IMPORT for an armed bus id -> OP_REP_IMPORT + device info, and the connection goes to the attacher.
fn handshake(shared: &Shared, client: TcpStream) {
    let _ = client.set_nodelay(true);
    if let Err(e) = try_handshake(shared, client) {
        log::warn("usbip", format!("handshake failed: {e}"));
    }
}

fn try_handshake(shared: &Shared, mut client: TcpStream) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut op = [0u8; 8];
    read_exact_by(&mut client, &mut op, deadline)?;
    let code = u16::from_be_bytes([op[2], op[3]]);
    if code != 0x8003 {
        log::warn("usbip", format!("refused op 0x{code:04X}"));
        return Ok(());
    }
    let mut bus = [0u8; 32];
    read_exact_by(&mut client, &mut bus, deadline)?;
    let bus_id: String = bus.iter().map(|&b| if b < 0x80 { b as char } else { '?' }).collect();
    let bus_id = bus_id.trim_end_matches('\0').to_string();
    // Only usbip-win2 may import: the usbip.exe this service started, or its driver (System, which no program can be).
    // Other local programs are refused and the attach stays armed.
    let peer = peer_process(shared.port, &client);
    let (entry, armed) = {
        let mut map = shared.armed.lock().unwrap();
        let entry = map.get(&bus_id).cloned();
        let armed = entry
            .as_ref()
            .is_some_and(|e| peer == SYSTEM_PROCESS || peer == e.usbip_process.load(Ordering::SeqCst))
            && map.remove(&bus_id).is_some();
        (entry, armed)
    };
    if !armed && entry.is_some() {
        log::warn("usbip", format!("refused import of {bus_id} by process {peer}: not usbip-win2"));
    }
    let mut reply = [0u8; 8];
    reply[0..2].copy_from_slice(&0x0111u16.to_be_bytes());
    reply[2..4].copy_from_slice(&0x0003u16.to_be_bytes());
    let entry = match entry {
        Some(entry) if armed => entry,
        entry => {
            if entry.is_none() {
                log::warn("usbip", format!("refused import of {bus_id}: no attach in progress"));
            }
            reply[4..8].copy_from_slice(&1u32.to_be_bytes());
            write_all_by(&mut client, &reply, deadline)?;
            return Ok(());
        }
    };
    write_all_by(&mut client, &reply, deadline)?;
    write_all_by(&mut client, &entry.info, deadline)?;
    log::info("usbip", format!("import of {bus_id} accepted (process {peer})"));
    // The attacher reads and writes without timeouts.
    client.set_read_timeout(None)?;
    client.set_write_timeout(None)?;
    // A client the attach no longer waits for is closed as it drops.
    let _ = entry.try_set_result(client);
    Ok(())
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "the operation was canceled (timed out)"));
    }
    Ok(left)
}

// ReadExactly under one 10 s token for the whole handshake.
fn read_exact_by(s: &mut TcpStream, buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
    let mut have = 0;
    while have < buffer.len() {
        s.set_read_timeout(Some(remaining(deadline)?))?;
        match s.read(&mut buffer[have..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the connection closed")),
            Ok(n) => have += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_all_by(s: &mut TcpStream, data: &[u8], deadline: Instant) -> io::Result<()> {
    s.set_write_timeout(Some(remaining(deadline)?))?;
    s.write_all(data)
}

// The process that owns the other end of a loopback connection (-1 when not found).
fn peer_process(port: u16, client: &TcpStream) -> i32 {
    let Ok(remote) = client.peer_addr() else { return -1 };
    const AF_INET: u32 = 2;
    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(None, &mut size, false, AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) };
    // u32 words keep the table aligned; at least size + 1024 bytes.
    let mut table = vec![0u32; (size as usize + 1024).div_ceil(4)];
    size = (table.len() * 4) as u32;
    let error = unsafe {
        GetExtendedTcpTable(Some(table.as_mut_ptr().cast()), &mut size, false, AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS, 0)
    };
    if error != 0 {
        return -1;
    }
    // MIB_TCPTABLE_OWNER_PID: count, then rows of state, local addr, local port, remote addr, remote port, pid (ports
    // in network byte order in the low 16 bits).
    let count = table[0] as usize;
    for row in table[1..].chunks_exact(6).take(count) {
        if net_port(row[2]) == remote.port() && net_port(row[4]) == port {
            return row[5] as i32;
        }
    }
    -1
}

fn net_port(value: u32) -> u16 {
    (((value & 0xFF) << 8) | ((value >> 8) & 0xFF)) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(offset: u32, length: u32) -> Vec<u8> {
        let mut d = vec![0u8; 16];
        p32(&mut d, 0, offset);
        p32(&mut d, 4, length);
        d
    }

    #[test]
    fn string_descriptor_length_fits_its_byte() {
        let d = string_descriptor(&format!("A2DP, {}", "🎧".repeat(100)));
        assert_eq!(d[0] as usize, d.len());
        assert!(d.len() <= 254);
        // Cut between characters: the last unit is a low surrogate.
        assert!((0xDC00..=0xDFFF).contains(&u16::from_le_bytes([d[d.len() - 2], d[d.len() - 1]])));
        assert_eq!(string_descriptor("Near"), [10, 3, b'N', 0, b'e', 0, b'a', 0, b'r', 0]);
    }

    #[test]
    fn oversized_submits_are_refused() {
        assert!(submit_size_ok(96 * 8, 8));
        assert!(submit_size_ok(64, NO_ISO));
        assert!(!submit_size_ok(u32::MAX, NO_ISO));
        assert!(!submit_size_ok(64, 0x1000_0000));
    }

    #[test]
    fn iso_descriptors_must_lie_within_the_transfer() {
        let good = [descriptor(0, 96), descriptor(96, 96)].concat();
        assert!(iso_descriptors_ok(&good, 192));
        assert!(!iso_descriptors_ok(&good, 191));
        // A length that reads negative as i32, and overlapping packets adding up past the transfer.
        assert!(!iso_descriptors_ok(&descriptor(0, 0x8000_0000), 192));
        assert!(!iso_descriptors_ok(&[descriptor(0, 192), descriptor(0, 192)].concat(), 192));
    }
}
