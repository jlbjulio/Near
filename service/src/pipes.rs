//! The service's named pipes (see `protocol`): message mode, local interactive users only. One accept thread per pipe
//! and one thread per client; I/O is overlapped so the service's stop (and a pipe's close) cancels a pending wait.
use std::{
    io,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, GetLastError, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientSessionId, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE,
                PIPE_UNLIMITED_INSTANCES,
            },
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
        },
    },
    core::HSTRING,
};

use crate::{
    engine::{Cancel, Defer, Engine, Event, lock, wait_any, win32_code},
    hci_proxy::HciProxy,
    log,
    protocol::{self, ServiceState},
};

const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_IO_PENDING: u32 = 997;
const IN_BUFFER: u32 = 1 << 17;

// Deny network logons; SYSTEM and Administrators full control; interactive users read/write + synchronize.
const PIPE_SDDL: &str = "D:(D;;0x1f019f;;;NU)(A;;0x1f019f;;;SY)(A;;0x1f019f;;;BA)(A;;0x12019b;;;IU)";

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "The operation was canceled.")
}

/// One server instance of a named pipe, connected to one client once `wait_for_connection` returned.
pub(crate) struct Pipe {
    handle: HANDLE,
    stop: Arc<Cancel>,
    // Set by close: pending and later I/O on this pipe fails.
    closed: Event,
    read_event: Mutex<Event>,
    write_event: Mutex<Event>,
}

// SAFETY: a pipe handle may be used from any thread; each operation has its own OVERLAPPED and event.
unsafe impl Send for Pipe {}
unsafe impl Sync for Pipe {}

impl Pipe {
    /// Creates an instance of `\\.\pipe\<name>`; Err is the Win32 error.
    fn create(name: &str, max_instances: u32, out_buffer: u32, stop: Arc<Cancel>) -> Result<Pipe, u32> {
        let sddl = HSTRING::from(PIPE_SDDL);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None) }
            .map_err(|e| win32_code(&e))?;
        let _free = Defer::new(|| unsafe {
            LocalFree(Some(HLOCAL(sd.0)));
        });
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        // A single-instance pipe is created with FILE_FLAG_FIRST_PIPE_INSTANCE, so another program that already holds
        // the name makes it fail with access denied instead of sharing it.
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if max_instances == 1 {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(format!(r"\\.\pipe\{name}")),
                open_mode,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE,
                max_instances,
                out_buffer,
                IN_BUFFER,
                0,
                Some(&attributes as *const _),
            )
        };
        if handle.is_invalid() {
            return Err(unsafe { GetLastError() }.0);
        }
        Ok(Pipe {
            handle,
            stop,
            closed: Event::new(true),
            read_event: Mutex::new(Event::new(true)),
            write_event: Mutex::new(Event::new(true)),
        })
    }

    /// Runs one overlapped operation to its end. Returns the bytes moved and whether the message continues
    /// (ERROR_MORE_DATA). Cancelled by the pipe's close, by the service's stop when `on_stop`, or at `deadline`.
    fn io(
        &self,
        event: &Event,
        on_stop: bool,
        deadline: Option<Instant>,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<(u32, bool)> {
        if self.closed.is_set() || (on_stop && self.stop.is_cancelled()) {
            return Err(cancelled());
        }
        let mut ov = OVERLAPPED { hEvent: event.handle(), ..Default::default() };
        if let Err(e) = start(&mut ov) {
            match win32_code(&e) {
                ERROR_IO_PENDING => {
                    let mut waits = vec![event, &self.closed];
                    if on_stop {
                        waits.push(self.stop.event());
                    }
                    let timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                    if wait_any(&waits, timeout) != Some(0) {
                        let mut n = 0;
                        unsafe {
                            let _ = CancelIoEx(self.handle, Some(&ov as *const _));
                            // The OVERLAPPED must outlive the operation.
                            let _ = GetOverlappedResult(self.handle, &ov, &mut n, true);
                        }
                        return Err(cancelled());
                    }
                }
                ERROR_MORE_DATA => {}
                code => return Err(io::Error::from_raw_os_error(code as i32)),
            }
        }
        let mut n = 0;
        match unsafe { GetOverlappedResult(self.handle, &ov, &mut n, false) } {
            Ok(()) => Ok((n, false)),
            Err(e) if win32_code(&e) == ERROR_MORE_DATA => Ok((n, true)),
            Err(e) => Err(io::Error::from_raw_os_error(win32_code(&e) as i32)),
        }
    }

    fn wait_for_connection(&self) -> io::Result<()> {
        let event = lock(&self.read_event);
        match self.io(&event, true, None, |ov| unsafe { ConnectNamedPipe(self.handle, Some(ov)) }) {
            // The client connected between create and connect.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => Ok(()),
            r => r.map(|_| ()),
        }
    }

    /// Reads one whole message into `buffer`; 0 when the client closed. Fails when it does not fit, on stop, on close
    /// or at `deadline`.
    pub fn read_message(&self, buffer: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
        let event = lock(&self.read_event);
        let mut total = 0;
        loop {
            if total == buffer.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
            }
            let part = &mut buffer[total..];
            let (n, more) = match self.io(&event, true, deadline, |ov| unsafe {
                ReadFile(self.handle, Some(part), None, Some(ov))
            }) {
                Ok(r) => r,
                // The client closed its end.
                Err(e)
                    if matches!(e.raw_os_error(), Some(c) if c == ERROR_BROKEN_PIPE as i32 || c == ERROR_PIPE_NOT_CONNECTED as i32) =>
                {
                    return Ok(0);
                }
                Err(e) => return Err(e),
            };
            if n == 0 {
                return Ok(0);
            }
            total += n as usize;
            if !more {
                return Ok(total);
            }
        }
    }

    /// Writes one message; waits while the client's buffer is full, up to `deadline`.
    pub fn write(&self, message: &[u8], deadline: Option<Instant>) -> io::Result<()> {
        let event = lock(&self.write_event);
        self.io(&event, true, deadline, |ov| unsafe { WriteFile(self.handle, Some(message), None, Some(ov)) }).map(|_| ())
    }

    fn client_session(&self) -> Option<u32> {
        let mut session = 0u32;
        unsafe { GetNamedPipeClientSessionId(self.handle, &mut session) }.ok().map(|_| session)
    }

    /// Ends pending and later I/O; the handle closes when the last holder drops the pipe.
    pub fn close(&self) {
        self.closed.set();
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

type Serve = Arc<dyn Fn(&Arc<Pipe>) -> io::Result<()> + Send + Sync>;

// The AAP and mic clients being served, with their session: a switch to another user ends them (the mic pipe has a
// single instance, and the AirPods' channel belongs to the user at the console).
static CONSOLE_CLIENTS: Mutex<Vec<(Weak<Pipe>, u32)>> = Mutex::new(Vec::new());

/// After a session change (Fast User Switching, sign-out, console disconnect): ends the AAP and mic clients that are no
/// longer in the active console session.
pub fn close_outside_console() {
    let closed = close_outside(unsafe { WTSGetActiveConsoleSessionId() });
    if closed > 0 {
        log::info("pipe", format!("the console moved to another session: closed {closed} AAP and mic clients"));
    }
}

fn close_outside(console: u32) -> usize {
    let mut closed = 0;
    lock(&CONSOLE_CLIENTS).retain(|(pipe, session)| {
        let Some(pipe) = pipe.upgrade() else { return false };
        if console_session_allows(Some(*session), console) {
            return true;
        }
        pipe.close();
        closed += 1;
        false
    });
    closed
}

/// Accepts clients until `stop` on a thread of its own; `out_buffer` is what a write may queue before it waits.
/// `console_bound`: the client is closed when the console moves to another session.
fn accept(name: &'static str, max_instances: u32, serve: Serve, stop: &Arc<Cancel>, out_buffer: u32, console_bound: bool) {
    let stop = stop.clone();
    let accept = move || {
        while !stop.is_cancelled() {
            let pipe = match Pipe::create(name, max_instances, out_buffer, stop.clone()) {
                Ok(pipe) => Arc::new(pipe),
                Err(ERROR_ACCESS_DENIED) => {
                    // Another program holds this pipe name with its own access rules: retry until it closes it.
                    log::warn("pipe", format!("{name}: the pipe name is taken by another program; retrying"));
                    if wait_any(&[stop.event()], Some(Duration::from_millis(5000))).is_some() {
                        return;
                    }
                    continue;
                }
                Err(_) => {
                    // All instances busy (the single-instance mic pipe is in use): try again shortly.
                    if wait_any(&[stop.event()], Some(Duration::from_millis(1000))).is_some() {
                        return;
                    }
                    continue;
                }
            };
            if pipe.wait_for_connection().is_err() {
                drop(pipe);
                if stop.is_cancelled() {
                    return;
                }
                continue;
            }
            // Only the active console session's apps may drive the service: other users' and remote sessions are
            // refused.
            let session = pipe.client_session();
            if !console_session_allows(session, unsafe { WTSGetActiveConsoleSessionId() }) {
                log::info("pipe", format!("{name}: client outside the console session refused"));
                continue;
            }
            if console_bound && let Some(session) = session {
                let mut clients = lock(&CONSOLE_CLIENTS);
                clients.retain(|(p, _)| p.strong_count() > 0);
                clients.push((Arc::downgrade(&pipe), session));
            }
            let serve = serve.clone();
            let spawned = thread::Builder::new().name(format!("pipe {name}")).spawn(move || {
                if let Err(e) = serve(&pipe) {
                    log::info("pipe", format!("{name}: client ended: {e}"));
                }
                pipe.close();
            });
            match spawned {
                // A single-instance pipe gets its next instance once this client is gone: created while it is served,
                // FILE_FLAG_FIRST_PIPE_INSTANCE fails it with access denied, which reads as another program's pipe.
                Ok(client) if max_instances == 1 => {
                    let _ = client.join();
                }
                Ok(_) => {}
                Err(e) => log::error("pipe", format!("{name}: client not served"), &e),
            }
        }
    };
    if let Err(e) = thread::Builder::new().name(format!("accept {name}")).spawn(accept) {
        log::error("pipe", format!("{name}: not served"), &e);
    }
}

/// `\\.\pipe\Near.Aap`: one connection = one AAP channel to one AirPods.
pub struct AapPipeServer {
    hci: Arc<HciProxy>,
}

impl AapPipeServer {
    pub fn new(hci: Arc<HciProxy>) -> Arc<Self> {
        Arc::new(Self { hci })
    }

    // A small outgoing buffer (~12 mic packets): an app reading slower than real time makes the writes wait, so the
    // channel's bounded mic queue drops instead of the pipe holding seconds of audio (see AapChannel::deliver).
    pub(crate) fn run(self: &Arc<Self>, stop: &Arc<Cancel>) {
        let me = self.clone();
        accept(protocol::AAP_PIPE, PIPE_UNLIMITED_INSTANCES, Arc::new(move |p| me.serve(p)), stop, 4096, true);
    }

    fn serve(&self, pipe: &Arc<Pipe>) -> io::Result<()> {
        let mut buffer = vec![0u8; protocol::MAX_AAP_PACKET + 16];
        let n = pipe.read_message(&mut buffer, Some(Instant::now() + Duration::from_secs(5)))?;
        if n != 10 || buffer[0] != b'A' || buffer[1] != b'P' {
            log::warn("aap", format!("bad first message ({n} bytes)"));
            return Ok(());
        }
        let address = u64::from_le_bytes(buffer[2..10].try_into().unwrap());
        // Reads on during the open, so an app that goes away cancels it and leaves the channel free.
        let gone = Arc::new(AtomicBool::new(false));
        let (first_tx, first_rx) = mpsc::channel::<io::Result<Vec<u8>>>();
        {
            let (pipe, gone) = (pipe.clone(), gone.clone());
            thread::Builder::new().name("aap pipe read".into()).spawn(move || {
                let mut first = vec![0u8; protocol::MAX_AAP_PACKET + 16];
                let read = pipe.read_message(&mut first, None);
                if !matches!(read, Ok(n) if n > 0) {
                    gone.store(true, Ordering::SeqCst);
                }
                let _ = first_tx.send(read.map(|n| {
                    first.truncate(n);
                    first
                }));
            })?;
        }
        // The channel's messages for the app; it drops its sender when it ends.
        let (messages_tx, messages) = mpsc::channel::<Vec<u8>>();
        let (error, ch) = self.hci.open(address, &gone, messages_tx);
        let mut reply = [0u8; 5];
        reply[0] = protocol::AAP_OPEN_RESULT;
        reply[1..].copy_from_slice(&error.to_le_bytes());
        if let Err(e) = pipe.write(&reply, None) {
            if let Some(ch) = &ch {
                self.hci.close(ch);
            }
            return Err(e);
        }
        let Some(ch) = ch else {
            return Ok(());
        };
        // Inbound packets and the end of the channel go to the app; the pipe closes after the last message. A thread
        // of its own: on the thread pool a mic packet sometimes waited tens of ms for a worker.
        let writer = {
            let (pipe, ch) = (pipe.clone(), ch.clone());
            thread::Builder::new().name("aap pipe".into()).spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                for m in messages {
                    if pipe.write(&m, None).is_err() {
                        // The app closed the pipe.
                        break;
                    }
                    ch.sent(&m);
                }
                pipe.close();
            })
        };
        let writer = match writer {
            Ok(writer) => writer,
            Err(e) => {
                self.hci.close(&ch);
                return Err(e);
            }
        };
        let mut first = Some(first_rx);
        // Errors here mean the pipe closed by either side.
        let _ = (|| -> io::Result<()> {
            loop {
                let n = match first.take() {
                    Some(rx) => match rx.recv() {
                        Ok(read) => {
                            let message = read?;
                            buffer[..message.len()].copy_from_slice(&message);
                            message.len()
                        }
                        Err(_) => 0,
                    },
                    None => pipe.read_message(&mut buffer, None)?,
                };
                if n == 0 || n > protocol::MAX_AAP_PACKET {
                    return Ok(());
                }
                let message = &buffer[..n];
                if matches!(message[0], protocol::VOICE_CONTROL | protocol::VOICE_DOWNLINK | protocol::VOICE_SILENCE) {
                    self.hci.on_voice_message(&ch, message);
                } else if !self.hci.send(&ch, message) {
                    return Ok(());
                }
            }
        })();
        self.hci.close(&ch);
        // The writer sends the channel's last messages, but one blocked on an app that stopped reading would never end:
        // its write is cancelled after a moment.
        let until = Instant::now() + Duration::from_secs(1);
        while !writer.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        pipe.close();
        let _ = writer.join();
        Ok(())
    }
}

/// `\\.\pipe\Near.Mic`: the app's mic PCM and pair, and the capture state back. One client at a time.
pub struct MicPipeServer {
    engine: Weak<Engine>,
    client: Mutex<Option<Arc<Pipe>>>,
}

impl MicPipeServer {
    pub fn new(engine: Weak<Engine>) -> Arc<Self> {
        Arc::new(Self { engine, client: Mutex::new(None) })
    }

    pub(crate) fn run(self: &Arc<Self>, stop: &Arc<Cancel>) {
        let me = self.clone();
        accept(protocol::MIC_PIPE, 1, Arc::new(move |p| me.serve(p)), stop, IN_BUFFER, true);
    }

    /// Tells the connected app whether an app records from the mic.
    pub fn notify_capture(&self, capturing: bool) {
        let client = lock(&self.client).clone();
        if let Some(c) = client {
            try_send(&c, &[protocol::MIC_CAPTURE, capturing as u8]);
        }
    }

    fn serve(&self, pipe: &Arc<Pipe>) -> io::Result<()> {
        let Some(engine) = self.engine.upgrade() else {
            return Ok(());
        };
        {
            let mut client = lock(&self.client);
            *client = Some(pipe.clone());
            try_send(pipe, &[protocol::MIC_CAPTURE, engine.mic_capturing() as u8]);
        }
        log::info("mic", "app connected");
        let _finally = Defer::new(|| {
            let mut client = lock(&self.client);
            if client.as_ref().is_some_and(|c| Arc::ptr_eq(c, pipe)) {
                *client = None;
            }
            drop(client);
            log::info("mic", "app disconnected");
        });
        let mut buffer = vec![0u8; 1 + 8 + protocol::MAX_PCM];
        loop {
            let n = pipe.read_message(&mut buffer, None)?;
            if n == 0 {
                return Ok(());
            }
            if buffer[0] == protocol::MIC_PCM && n >= 9 {
                engine.mic_push(i64::from_le_bytes(buffer[1..9].try_into().unwrap()), &buffer[9..n]);
            } else if buffer[0] == protocol::MIC_DEVICE && n >= 10 {
                engine.set_mic(
                    u64::from_le_bytes(buffer[1..9].try_into().unwrap()),
                    String::from_utf8_lossy(&buffer[10..n]).into_owned(),
                    buffer[9] & protocol::MIC_NAME_REPORTED != 0,
                    buffer[9] & protocol::MIC_HD_VOICE != 0,
                );
            }
        }
    }
}

/// `\\.\pipe\Near.Service`: the service state for the app, and the app's requests.
pub struct StatusPipeServer {
    engine: Weak<Engine>,
    clients: Mutex<Vec<Arc<Pipe>>>,
}

impl StatusPipeServer {
    pub fn new(engine: Weak<Engine>) -> Arc<Self> {
        Arc::new(Self { engine, clients: Mutex::new(Vec::new()) })
    }

    pub(crate) fn run(self: &Arc<Self>, stop: &Arc<Cancel>) {
        let me = self.clone();
        accept(protocol::STATUS_PIPE, PIPE_UNLIMITED_INSTANCES, Arc::new(move |p| me.serve(p)), stop, IN_BUFFER, false);
    }

    pub fn broadcast(&self, state: ServiceState, detail: &str) {
        let m = message(state, detail);
        // Copied: a slow client must not hold the list (and the next broadcast, or a connect) while written to.
        let clients = lock(&self.clients).clone();
        for c in &clients {
            try_send(c, &m);
        }
    }

    fn serve(&self, pipe: &Arc<Pipe>) -> io::Result<()> {
        let Some(engine) = self.engine.upgrade() else {
            return Ok(());
        };
        {
            let mut clients = lock(&self.clients);
            clients.push(pipe.clone());
            let (state, detail) = engine.state();
            try_send(pipe, &message(state, &detail));
        }
        let _finally = Defer::new(|| lock(&self.clients).retain(|c| !Arc::ptr_eq(c, pipe)));
        let mut buffer = [0u8; 64];
        loop {
            let n = pipe.read_message(&mut buffer, None)?;
            if n == 0 {
                return Ok(());
            }
            match buffer[0] {
                protocol::RETRY => engine.retry(),
                // Nothing to do: it served an updater, which Near's service does not have.
                protocol::APP_STARTED => {}
                protocol::SET_HD_VOICE if n >= 10 => {
                    engine.set_hd_voice(u64::from_le_bytes(buffer[1..9].try_into().unwrap()), buffer[9] != 0)
                }
                _ => {}
            }
        }
    }
}

fn message(state: ServiceState, detail: &str) -> Vec<u8> {
    let mut m = vec![protocol::STATUS, state as u8];
    m.extend_from_slice(detail.as_bytes());
    m
}

// A client that does not take a message within a second is dropped: closing its pipe ends its read loop.
fn try_send(pipe: &Pipe, message: &[u8]) {
    if pipe.write(message, Some(Instant::now() + Duration::from_secs(1))).is_err() {
        pipe.close();
    }
}

fn console_session_allows(client: Option<u32>, console: u32) -> bool {
    // 0xFFFFFFFF: no session attached to the console (switching users).
    console != u32::MAX && client == Some(console)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_console_session_is_served() {
        assert!(console_session_allows(Some(1), 1));
        assert!(!console_session_allows(Some(2), 1));
        assert!(!console_session_allows(None, 1));
        assert!(!console_session_allows(Some(u32::MAX), u32::MAX));
    }

    #[test]
    fn a_session_switch_closes_the_other_sessions_clients() {
        let stop = Cancel::new();
        let pipe = |n: u32| {
            Arc::new(Pipe::create(&format!("Near.Test.{}.{n}", std::process::id()), 1, 512, stop.clone()).unwrap())
        };
        let (old, current) = (pipe(1), pipe(2));
        lock(&CONSOLE_CLIENTS).extend([(Arc::downgrade(&old), 7), (Arc::downgrade(&current), 8)]);
        assert_eq!(close_outside(8), 1);
        assert!(old.closed.is_set());
        assert!(!current.closed.is_set());
        // No session at the console (mid-switch): every client goes.
        assert_eq!(close_outside(u32::MAX), 1);
        assert!(current.closed.is_set());
    }
}
