//! The service log, one file capped at 20 MB. Callers only enqueue and a background thread writes in batches, so
//! logging never slows the radio; it never fails, an unwritable file drops the entries.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, TryLockError, mpsc},
    time::{Duration, SystemTime},
};

use windows::{
    Win32::{
        Foundation::{HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, WinBuiltinAdministratorsSid,
            WinLocalSystemSid,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, GetFileInformationByHandle, READ_CONTROL,
        },
    },
    core::HSTRING,
};

use crate::engine::{Defer, win32_code};

const MAX_BYTES: u64 = 20 * 1024 * 1024;

// Owner Administrators; protected DACL: SYSTEM and Administrators full control, Users read and execute (0x1200A9,
// with SYNCHRONIZE), each inherited by subfolders and files.
const DATA_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

struct Entry {
    at: SystemTime,
    level: &'static str,
    area: String,
    text: String,
}

static QUEUE: OnceLock<Mutex<mpsc::Sender<Entry>>> = OnceLock::new();
static WRITER: Mutex<Option<File>> = Mutex::new(None);

/// `%ProgramData%\Near`, the service's data folder.
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into())).join("Near")
}

fn path() -> PathBuf {
    data_dir().join("logs").join("service.log")
}

pub fn info(area: &str, text: impl AsRef<str>) {
    add("INFO", area, text.as_ref());
}

pub fn warn(area: &str, text: impl AsRef<str>) {
    add("WARN", area, text.as_ref());
}

pub fn error(area: &str, text: impl AsRef<str>, e: &dyn std::fmt::Display) {
    add("ERROR", area, &format!("{}: {e}", text.as_ref()));
}

fn add(level: &'static str, area: &str, text: &str) {
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Entry>();
        let _ = std::thread::Builder::new().name("service log".into()).spawn(move || {
            while let Ok(first) = rx.recv() {
                std::thread::sleep(Duration::from_millis(200));
                write(std::iter::once(first).chain(rx.try_iter()));
            }
        });
        Mutex::new(tx)
    });
    let entry = Entry { at: SystemTime::now(), level, area: area.into(), text: text.into() };
    if let Ok(tx) = queue.lock() {
        let _ = tx.send(entry);
    }
}

/// Writes what is queued now; for the last lines before the process exits.
// shortcut: waits out the writer's 200 ms batch delay instead of signalling it; fine for exit paths only.
pub fn flush() {
    std::thread::sleep(Duration::from_millis(300));
    let _guard = WRITER.lock();
}

/// The panic hook: release builds abort on panic, so the panic is written at once, on the panicking thread.
pub fn panic(info: &std::panic::PanicHookInfo) {
    let payload = info.payload();
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into());
    let at = info.location().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default();
    let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
    let entry =
        Entry { at: SystemTime::now(), level: "ERROR", area: "panic".into(), text: format!("thread '{thread}': {text}{at}") };
    // try_lock: the panicking thread may be the writer, which holds the lock.
    for _ in 0..100 {
        match WRITER.try_lock() {
            Ok(mut writer) => return write_to(&mut writer, std::iter::once(entry)),
            Err(TryLockError::Poisoned(e)) => return write_to(&mut e.into_inner(), std::iter::once(entry)),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn write(entries: impl Iterator<Item = Entry>) {
    let Ok(mut writer) = WRITER.lock() else { return };
    write_to(&mut writer, entries);
}

fn write_to(writer: &mut Option<File>, entries: impl Iterator<Item = Entry>) {
    if writer.is_none() {
        *writer = open().ok();
    }
    let Some(file) = writer.as_mut() else { return };
    let mut text = String::new();
    for e in entries {
        text.push_str(&format!("{} {:<5} [{}] {}\n", stamp(e.at), e.level, e.area, e.text));
    }
    if file.write_all(text.as_bytes()).is_err() {
        *writer = None;
        return;
    }
    if file.metadata().map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        *writer = None;
        let _ = cut_oldest(&path(), MAX_BYTES);
    }
}

// Nothing reaches the disk before both folders are secured: this runs as SYSTEM under a folder any user could have
// created first.
fn open() -> io::Result<File> {
    let p = path();
    let logs = p.parent().unwrap();
    secure_dir(logs.parent().unwrap(), true)?;
    // Created under the protected folder, or by a user before it was: then theirs.
    secure_dir(logs, false)?;
    // Left from before the folders were secured: a user's file, a link or a hard link to another file.
    if matches!(trusted(&p, false, false), Ok(false)) {
        std::fs::remove_file(&p)?;
    }
    OpenOptions::new().create(true).append(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(&p)
}

// Makes `dir` a plain folder of SYSTEM or Administrators (with a protected DACL when `protected`). Any other one (a
// user's, a link, or one with ProgramData's inherited permissions) is moved aside and created anew, never re-permissioned:
// propagating new permissions could follow a link planted inside it.
fn secure_dir(dir: &Path, protected: bool) -> io::Result<()> {
    for _ in 0..3 {
        match trusted(dir, true, protected) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
                let name = format!("{}.moved-{secs}", dir.file_name().unwrap_or_default().to_string_lossy());
                std::fs::rename(dir, dir.with_file_name(name))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match create_protected(dir) {
            // Created by someone else meanwhile: checked again.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            r => return r,
        }
    }
    Err(io::Error::other(format!("{} keeps being replaced", dir.display())))
}

// Whether `path` itself (a link is not followed) is a plain folder (`dir`) or single-link file owned by SYSTEM or
// Administrators, with a protected DACL when `protected`; NotFound when missing.
fn trusted(path: &Path, dir: bool, protected: bool) -> io::Result<bool> {
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let file = OpenOptions::new()
        .access_mode((READ_CONTROL | FILE_READ_ATTRIBUTES).0)
        .share_mode(7)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(io_error)?;
    let attributes = info.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (attributes & FILE_ATTRIBUTE_DIRECTORY != 0) != dir
        || (!dir && info.nNumberOfLinks != 1)
    {
        return Ok(false);
    }
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    unsafe { GetSecurityInfo(handle, SE_FILE_OBJECT, info, Some(&mut owner), None, None, None, Some(&mut sd)) }
        .ok()
        .map_err(io_error)?;
    let _free = Defer::new(|| unsafe {
        LocalFree(Some(HLOCAL(sd.0)));
    });
    let (mut control, mut revision) = (0u16, 0u32);
    unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }.map_err(io_error)?;
    let owner_ok =
        unsafe { IsWellKnownSid(owner, WinLocalSystemSid).as_bool() || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool() };
    Ok(owner_ok && (!protected || control & SE_DACL_PROTECTED.0 != 0))
}

fn create_protected(dir: &Path) -> io::Result<()> {
    with_descriptor(|sd| {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        unsafe { CreateDirectoryW(&HSTRING::from(dir.as_os_str()), Some(&attributes)) }.map_err(io_error)
    })
}

fn with_descriptor<R>(f: impl FnOnce(PSECURITY_DESCRIPTOR) -> io::Result<R>) -> io::Result<R> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(DATA_SDDL), SDDL_REVISION_1, &mut sd, None) }
        .map_err(io_error)?;
    let _free = Defer::new(|| unsafe {
        LocalFree(Some(HLOCAL(sd.0)));
    });
    f(sd)
}

fn io_error(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(win32_code(&e) as i32)
}

/// Keeps the newest half of `max_bytes` from a line start, so the cut runs rarely; the file must not be open.
pub fn cut_oldest(path: &std::path::Path, max_bytes: u64) -> std::io::Result<()> {
    let mut source = File::open(path)?;
    let len = source.metadata()?.len();
    source.seek(SeekFrom::Start(len.saturating_sub(max_bytes / 2)))?;
    let mut rest = Vec::new();
    source.read_to_end(&mut rest)?;
    drop(source);
    let start = rest.iter().position(|&b| b == b'\n').map_or(rest.len(), |i| i + 1);
    let temp = path.with_extension("log.tmp");
    // A new file, never one already there (a link would redirect the write).
    let _ = std::fs::remove_file(&temp);
    OpenOptions::new().write(true).create_new(true).open(&temp)?.write_all(&rest[start..])?;
    std::fs::rename(temp, path)
}

/// Local time as `yyyy-MM-dd HH:mm:ss.fff`.
fn stamp(at: SystemTime) -> String {
    use windows::Win32::{Foundation::FILETIME, System::Time::*};
    let ticks = at.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = Default::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return format!("{ticks}");
        }
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond, local.wMilliseconds
    )
}
