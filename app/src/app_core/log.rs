//! Always-on diagnostic log at %LOCALAPPDATA%\Near\logs\app.log, batched by a background thread and capped at 10 MB.
//! Never panics: entries that cannot be written are dropped.
use std::{
    collections::VecDeque,
    fmt::{Display, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{
        Condvar, Mutex, MutexGuard, Once,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::SYSTEMTIME,
    System::{
        SystemInformation::GetLocalTime,
        Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL},
    },
};

#[derive(Clone, Copy)]
enum Level {
    Info,
    Warn,
    Error,
    Rx,
    Tx,
}

struct Entry {
    time: SYSTEMTIME,
    thread: u32,
    level: Level,
    category: String,
    message: String,
}

const MAX_BYTES: u64 = 10 * 1024 * 1024;
const WRITE_INTERVAL_MS: u64 = 500;
// FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE.
const SHARE_ALL: u32 = 7;

static QUEUE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
// Set after every enqueue; an entry added during a drain leaves it set, so the next round writes it.
static PENDING: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
// The open file, under the write lock.
static WRITER: Mutex<Option<BufWriter<File>>> = Mutex::new(None);
// After a failed cut, when the next may run.
static NEXT_CUT: Mutex<Option<Instant>> = Mutex::new(None);
const CUT_RETRY: Duration = Duration::from_secs(60);
static START: Once = Once::new();
static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);

thread_local! {
    // Small sequential ids, easier to read than OS thread ids.
    static THREAD_ID: u32 = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
}

pub fn info(category: &str, message: impl Into<String>) {
    add(Level::Info, category, message.into());
}

pub fn warn(category: &str, message: impl Into<String>) {
    add(Level::Warn, category, message.into());
}

/// `ex`, when given, is appended after " | ".
pub fn error(category: &str, message: impl Into<String>, ex: Option<&dyn Display>) {
    let mut message = message.into();
    if let Some(ex) = ex {
        let _ = write!(message, " | {ex}");
    }
    add(Level::Error, category, message);
}

pub fn packet(outbound: bool, packet: &[u8]) {
    let mut hex = String::with_capacity(packet.len() * 2);
    for b in packet {
        let _ = write!(hex, "{b:02X}");
    }
    add(if outbound { Level::Tx } else { Level::Rx }, "aap", hex);
}

/// Writes all queued entries now; for exit and fatal errors.
pub fn flush() {
    drain(&mut lock(&WRITER));
}

fn add(level: Level, category: &str, message: String) {
    if cfg!(test) {
        // Unit tests must not write to the user's log.
        return;
    }
    START.call_once(|| {
        let _ = std::thread::Builder::new().name("Near log".into()).spawn(write_loop);
    });
    let entry = Entry {
        time: unsafe { GetLocalTime() },
        thread: THREAD_ID.with(|id| *id),
        level,
        category: category.to_string(),
        message,
    };
    lock(&QUEUE).push_back(entry);
    *lock(&PENDING.0) = true;
    PENDING.1.notify_one();
}

fn write_loop() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    loop {
        {
            let mut pending = lock(&PENDING.0);
            while !*pending {
                pending = PENDING.1.wait(pending).unwrap_or_else(|e| e.into_inner());
            }
            *pending = false;
        }
        std::thread::sleep(Duration::from_millis(WRITE_INTERVAL_MS));
        flush();
    }
}

// Under the write lock.
fn drain(writer: &mut Option<BufWriter<File>>) {
    if lock(&QUEUE).is_empty() {
        return;
    }
    let Some(file) = open(writer) else {
        lock(&QUEUE).clear();
        return;
    };
    let entries: Vec<Entry> = lock(&QUEUE).drain(..).collect();
    let written = (|| -> io::Result<bool> {
        for e in &entries {
            let t = e.time;
            let level = match e.level {
                Level::Info => "INFO ",
                Level::Warn => "WARN ",
                Level::Error => "ERROR ",
                Level::Rx => "RX ",
                Level::Tx => "TX ",
            };
            writeln!(
                file,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{}] {}{}: {}",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds, e.thread, level, e.category,
                e.message
            )?;
        }
        file.flush()?;
        Ok(file.get_ref().metadata()?.len() > MAX_BYTES)
    })();
    match written {
        Ok(false) => {}
        Ok(true) => {
            // A failed cut leaves the file as it is and is tried again only after CUT_RETRY: each try copies
            // MAX_BYTES / 2, too much for every drain.
            let mut next_cut = lock(&NEXT_CUT);
            if next_cut.is_none_or(|at| Instant::now() >= at) {
                *writer = None;
                *next_cut = cut_oldest().err().map(|_| Instant::now() + CUT_RETRY);
            }
        }
        // Disk full or file gone: drop this batch, reopen next time.
        Err(_) => *writer = None,
    }
}

fn folder() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    base.join("Near").join("logs")
}

fn file_path() -> PathBuf {
    folder().join("app.log")
}

// Under the write lock. None when the file cannot be opened now (retried on the next drain).
fn open(writer: &mut Option<BufWriter<File>>) -> Option<&mut BufWriter<File>> {
    if writer.is_none() {
        // Locked or not writable: this batch is dropped.
        let file = fs::create_dir_all(folder())
            .and_then(|_| OpenOptions::new().append(true).create(true).share_mode(SHARE_ALL).open(file_path()));
        if let Ok(file) = file {
            *writer = Some(BufWriter::with_capacity(16 * 1024, file));
        }
    }
    writer.as_mut()
}

// Under the write lock, file closed: keeps the newest half of MAX_BYTES, starting at a line, so the cut runs rarely.
fn cut_oldest() -> io::Result<()> {
    let path = file_path();
    let mut temp = path.clone().into_os_string();
    temp.push(".tmp");
    {
        let mut source = OpenOptions::new().read(true).share_mode(SHARE_ALL).open(&path)?;
        let length = source.metadata()?.len();
        source.seek(SeekFrom::Start(length.saturating_sub(MAX_BYTES / 2)))?;
        let mut reader = BufReader::new(source);
        reader.read_until(b'\n', &mut Vec::new())?;
        io::copy(&mut reader, &mut File::create(&temp)?)?;
    }
    fs::rename(&temp, &path)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
